package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/netip"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"time"

	corehost "github.com/easytier/easytier/easytier-go"
	"github.com/easytier/easytier/easytier-go/platform"
	"github.com/easytier/easytier/easytier-go/proto/common"
	box "github.com/sagernet/sing-box"
	"github.com/sagernet/sing-box/adapter"
	"github.com/sagernet/sing-box/adapter/outbound"
	boxdialer "github.com/sagernet/sing-box/common/dialer"
	"github.com/sagernet/sing-box/include"
	boxlog "github.com/sagernet/sing-box/log"
	"github.com/sagernet/sing-box/option"
	M "github.com/sagernet/sing/common/metadata"
	N "github.com/sagernet/sing/common/network"
)

const (
	easyTierOutboundType = "easytier"

	easyTierDefaultZone     = "et.net"
	easyTierMinBackoff      = time.Second
	easyTierMaxBackoff      = 30 * time.Second
	easyTierCloseTimeout    = 10 * time.Second
	easyTierInstanceName    = "kitty-pro"
	easyTierInstanceIDFile  = "instance_id"
	easyTierDefaultStateDir = "easytier"
)

// sing-box's fakeip range (see build_dns_config in proxy-core). An address
// inside it is a placeholder for a domain, never a real destination.
var easyTierFakeIPv4 = netip.MustParsePrefix("198.18.0.0/15")

type easyTierOutboundOptions struct {
	option.DialerOptions
	NetworkName    string   `json:"network_name"`
	NetworkSecret  string   `json:"network_secret,omitempty"`
	Hostname       string   `json:"hostname,omitempty"`
	IPv4           string   `json:"ipv4,omitempty"`
	Peers          []string `json:"peers,omitempty"`
	StateDir       string   `json:"state_dir,omitempty"`
	TLDDNSZone     string   `json:"tld_dns_zone,omitempty"`
	InstanceID     string   `json:"instance_id,omitempty"`
	ConnectTimeout int      `json:"connect_timeout_ms,omitempty"`
}

type easyTierOutbound struct {
	outbound.Adapter
	ctx    context.Context
	cancel context.CancelFunc
	logger boxlog.ContextLogger
	opts   easyTierOutboundOptions
	dialer N.Dialer

	loopOnce sync.Once
	mu       sync.Mutex
	changed  chan struct{}
	host     *corehost.Host
	instance *corehost.Instance
	lastErr  error
	closed   bool
}

func registerEasyTierOutbound(registry *outbound.Registry) {
	outbound.Register[easyTierOutboundOptions](
		registry,
		easyTierOutboundType,
		newEasyTierOutbound,
	)
}

// contextWithEasyTier mirrors include.Context, then adds the outbound this
// build needs before sing-box parses its config. The registry has to exist
// before UnmarshalContext sees an `easytier` outbound.
func contextWithEasyTier(ctx context.Context) context.Context {
	registry := includeOutboundRegistryWithEasyTier()
	return box.Context(
		ctx,
		include.InboundRegistry(),
		registry,
		include.EndpointRegistry(),
		include.DNSTransportRegistry(),
		include.ServiceRegistry(),
	)
}

func includeOutboundRegistryWithEasyTier() *outbound.Registry {
	registry := include.OutboundRegistry()
	registerEasyTierOutbound(registry)
	return registry
}

func newEasyTierOutbound(
	ctx context.Context,
	_ adapter.Router,
	logger boxlog.ContextLogger,
	tag string,
	options easyTierOutboundOptions,
) (adapter.Outbound, error) {
	if strings.TrimSpace(options.NetworkName) == "" {
		return nil, errors.New("easytier: network_name is required")
	}
	if len(options.Peers) == 0 {
		return nil, errors.New("easytier: at least one peer is required")
	}
	outboundDialer, err := boxdialer.New(ctx, options.DialerOptions, false)
	if err != nil {
		return nil, fmt.Errorf("easytier: create dialer: %w", err)
	}
	ctx, cancel := context.WithCancel(ctx)
	return &easyTierOutbound{
		Adapter: outbound.NewAdapter(
			easyTierOutboundType,
			tag,
			[]string{N.NetworkTCP, N.NetworkUDP},
			nil,
		),
		ctx:     ctx,
		cancel:  cancel,
		logger:  logger,
		opts:    options,
		dialer:  outboundDialer,
		changed: make(chan struct{}),
	}, nil
}

func (o *easyTierOutbound) Start(stage adapter.StartStage) error {
	if stage == adapter.StartStatePostStart || stage == adapter.StartStateStarted {
		o.loopOnce.Do(func() {
			go o.loop()
		})
	}
	return nil
}

func (o *easyTierOutbound) DialContext(
	ctx context.Context,
	network string,
	destination M.Socksaddr,
) (net.Conn, error) {
	ctx, metadata := adapter.ExtendContext(ctx)
	metadata.Outbound = o.Tag()
	metadata.Destination = destination
	address, fallback, err := o.resolveDialTarget(ctx, destination)
	if err != nil {
		easyTierDebugLog("resolve failed for " + destination.String() + ": " + err.Error())
		return nil, err
	}
	networkName := N.NetworkName(network)
	if fallback {
		// A bare LAN name the overlay does not know: dial it on the
		// physical network instead of swallowing it into the overlay.
		return o.dialer.DialContext(ctx, networkName, M.ParseSocksaddr(address))
	}
	instance, err := o.runningInstance(ctx)
	if err != nil {
		easyTierDebugLog("dial unavailable: " + err.Error())
		return nil, err
	}
	switch networkName {
	case N.NetworkTCP:
		o.logger.InfoContext(ctx, "outbound connection to ", destination)
		connection, err := instance.Dial(ctx, "tcp4", address)
		if err != nil {
			easyTierDebugLog("tcp dial " + address + " failed: " + err.Error())
		}
		return connection, err
	case N.NetworkUDP:
		o.logger.InfoContext(ctx, "outbound packet connection to ", destination)
		return instance.Dial(ctx, "udp4", address)
	default:
		return nil, fmt.Errorf("easytier: unsupported network %q", network)
	}
}

func (o *easyTierOutbound) ListenPacket(
	ctx context.Context,
	destination M.Socksaddr,
) (net.PacketConn, error) {
	ctx, metadata := adapter.ExtendContext(ctx)
	metadata.Outbound = o.Tag()
	metadata.Destination = destination
	instance, err := o.runningInstance(ctx)
	if err != nil {
		return nil, err
	}
	packetConn, err := instance.ListenPacket("udp4", ":0")
	if err != nil {
		return nil, err
	}
	o.logger.InfoContext(ctx, "outbound packet connection")
	return &easyTierPacketConn{
		outbound:   o,
		conn:       packetConn,
		completion: destination,
	}, nil
}

func (o *easyTierOutbound) Close() error {
	o.mu.Lock()
	if o.closed {
		o.mu.Unlock()
		return nil
	}
	o.closed = true
	o.notifyLocked()
	o.mu.Unlock()
	o.cancel()
	return o.shutdown()
}

func (o *easyTierOutbound) loopOnceStart() {
	o.loopOnce.Do(func() {
		go o.loop()
	})
}

func (o *easyTierOutbound) loop() {
	backoff := easyTierMinBackoff
	for {
		if o.ctx.Err() != nil {
			return
		}
		err := o.init()
		if err != nil {
			o.setError(err)
			easyTierDebugLog("start failed: " + err.Error())
			o.logger.Warn("easytier start failed: ", err, "; retry in ", backoff)
			_ = o.shutdown()
			if !o.waitRetry(backoff) {
				return
			}
			backoff = nextEasyTierBackoff(backoff)
			continue
		}
		backoff = easyTierMinBackoff
		easyTierDebugLog("instance running")
		o.logger.Info("easytier instance is running")
		o.serve()
		_ = o.shutdown()
		o.setError(errors.New("easytier instance stopped"))
		if o.ctx.Err() != nil {
			return
		}
		if !o.waitRetry(backoff) {
			return
		}
		backoff = nextEasyTierBackoff(backoff)
	}
}

func (o *easyTierOutbound) init() error {
	stateDir := o.stateDir()
	if err := os.MkdirAll(stateDir, 0o700); err != nil {
		return fmt.Errorf("easytier: create state directory: %w", err)
	}
	easyTierDebugSetFile(stateDir)
	host, err := corehost.New(o.ctx, corehost.Options{
		Platform: easyTierPlatformServices(o.dialer),
		LogWriter: easyTierLogWriter{
			logger: o.logger,
		},
	})
	if err != nil {
		return fmt.Errorf("easytier: create host: %w", err)
	}
	instanceID := o.opts.InstanceID
	if instanceID == "" {
		instanceID = loadEasyTierInstanceID(stateDir)
	}
	instance, err := host.CreateInstanceTOML(
		o.ctx,
		easyTierInstanceName,
		instanceID,
		o.renderTOML(),
	)
	if err != nil {
		closeCtx, cancel := easyTierCloseContext()
		defer cancel()
		_ = host.Close(closeCtx)
		return fmt.Errorf("easytier: create instance: %w", err)
	}
	if instance.ID() != "" {
		if err := writeEasyTierInstanceID(stateDir, instance.ID()); err != nil {
			o.logger.Warn("easytier: save instance id: ", err)
		}
	}
	if err := instance.Start(o.ctx); err != nil {
		closeCtx, cancel := easyTierCloseContext()
		defer cancel()
		_ = instance.Close(closeCtx)
		_ = host.Close(closeCtx)
		return fmt.Errorf("easytier: start instance: %w", err)
	}
	o.mu.Lock()
	if o.closed {
		o.mu.Unlock()
		closeCtx, cancel := easyTierCloseContext()
		defer cancel()
		_ = instance.Close(closeCtx)
		_ = host.Close(closeCtx)
		return errors.New("easytier outbound is closed")
	}
	o.host = host
	o.instance = instance
	o.lastErr = nil
	o.notifyLocked()
	o.mu.Unlock()
	go o.drainHostPackets(instance)
	return nil
}

func (o *easyTierOutbound) serve() {
	o.mu.Lock()
	instance := o.instance
	o.mu.Unlock()
	if instance == nil {
		return
	}
	events := instance.Events()
	if events == nil {
		_ = instance.Wait(o.ctx)
		return
	}
	for {
		select {
		case <-o.ctx.Done():
			return
		case event, ok := <-events:
			if !ok {
				return
			}
			easyTierDebugLog("event " + event.Kind + ": " + event.Message)
			if event.Kind == "peer_added" || event.Kind == "peer_removed" {
				o.logger.Info("easytier ", event.Kind, ": ", event.Message)
			} else {
				o.logger.Debug("easytier ", event.Kind, ": ", event.Message)
			}
		}
	}
}

func (o *easyTierOutbound) drainHostPackets(instance *corehost.Instance) {
	for {
		if _, err := instance.ReceivePacket(o.ctx); err != nil {
			return
		}
	}
}

func (o *easyTierOutbound) runningInstance(ctx context.Context) (*corehost.Instance, error) {
	o.loopOnceStart()
	for {
		o.mu.Lock()
		instance := o.instance
		lastErr := o.lastErr
		closed := o.closed
		changed := o.changed
		o.mu.Unlock()
		if closed {
			return nil, errors.New("easytier outbound is closed")
		}
		if instance != nil && instance.State() == corehost.StateRunning {
			return instance, nil
		}
		select {
		case <-ctx.Done():
			return nil, ctx.Err()
		case <-o.ctx.Done():
			return nil, errors.New("easytier outbound is closed")
		case <-changed:
			if lastErr != nil {
				o.logger.Warn("easytier is not ready yet: ", lastErr)
			}
		}
	}
}

// resolveDialTarget maps a destination to a literal IPv4 endpoint. The
// fallback flag marks a name the overlay does not know: it was answered by
// the system resolver and must be dialed on the physical network, not
// through the overlay.
func (o *easyTierOutbound) resolveDialTarget(ctx context.Context, destination M.Socksaddr) (string, bool, error) {
	host := strings.TrimSuffix(destination.Fqdn, ".")
	if host == "" && destination.Addr.IsValid() {
		host = destination.Addr.String()
	}
	if address, err := netip.ParseAddr(host); err == nil {
		address = address.Unmap()
		if !address.Is4() {
			return "", false, errors.New("easytier: overlay supports IPv4 destinations only")
		}
		return net.JoinHostPort(address.String(), strconv.Itoa(int(destination.Port))), false, nil
	}
	address, err := o.resolveOverlayHost(ctx, host)
	if err == nil {
		return net.JoinHostPort(address.String(), strconv.Itoa(int(destination.Port))), false, nil
	}
	if easyTierIsMagicDNS(host, o.zone()) {
		return "", false, err
	}
	addresses, lookupErr := net.DefaultResolver.LookupIP(ctx, "ip4", host)
	if lookupErr != nil {
		return "", false, fmt.Errorf("easytier: resolve %q: %w", host, lookupErr)
	}
	if len(addresses) == 0 {
		return "", false, fmt.Errorf("easytier: resolve %q: no IPv4 address", host)
	}
	// Under TUN the system resolver is sing-box's own fakeip DNS. Dialing a
	// fake address would re-enter the router with the same domain and loop,
	// so a fake answer means the name exists nowhere we can reach.
	for _, address := range addresses {
		bytes := address.To4()
		if bytes != nil && easyTierFakeIPv4.Contains(netip.AddrFrom4([4]byte(bytes))) {
			return "", false, fmt.Errorf("easytier: resolve %q returned a fakeip address", host)
		}
	}
	return net.JoinHostPort(addresses[0].String(), strconv.Itoa(int(destination.Port))), true, nil
}

func (o *easyTierOutbound) resolveOverlayHost(ctx context.Context, host string) (netip.Addr, error) {
	instance, err := o.runningInstance(ctx)
	if err != nil {
		return netip.Addr{}, err
	}
	info, infoErr := instance.ShowNodeInfo(ctx)
	if infoErr == nil && info != nil {
		address, _ := easyTierParseNodeIPv4(info.GetIpv4Addr())
		if address, ok := easyTierHostnameMatch(
			host,
			info.GetHostname(),
			o.zone(),
			address,
		); ok {
			return address, nil
		}
	}
	routes, err := instance.ListRoute(ctx)
	if err != nil {
		return netip.Addr{}, fmt.Errorf("easytier: list routes: %w", err)
	}
	for _, route := range routes {
		if route == nil {
			continue
		}
		inet := route.GetIpv4Addr()
		if inet == nil || inet.GetAddress() == nil {
			continue
		}
		if address, ok := easyTierHostnameMatch(
			host,
			route.GetHostname(),
			o.zone(),
			easyTierIPv4FromInet(inet),
		); ok {
			return address, nil
		}
	}
	return netip.Addr{}, fmt.Errorf("easytier: overlay hostname %q was not found", host)
}

func easyTierHostnameMatch(host, hostname, zone string, address netip.Addr) (netip.Addr, bool) {
	host = normalizeEasyTierDNSName(host)
	hostname = normalizeEasyTierDNSName(hostname)
	if host == "" || hostname == "" || !address.IsValid() {
		return netip.Addr{}, false
	}
	for _, candidate := range []string{
		hostname,
		hostname + "." + zone,
	} {
		if host == candidate {
			return address, true
		}
	}
	return netip.Addr{}, false
}

func easyTierIsMagicDNS(host, zone string) bool {
	host = normalizeEasyTierDNSName(host)
	return host == zone || strings.HasSuffix(host, "."+zone)
}

func normalizeEasyTierDNSName(name string) string {
	return strings.ToLower(strings.TrimSuffix(strings.TrimSpace(name), "."))
}

func easyTierIPv4FromUint32(value uint32) netip.Addr {
	var bytes [4]byte
	bytes[0] = byte(value >> 24)
	bytes[1] = byte(value >> 16)
	bytes[2] = byte(value >> 8)
	bytes[3] = byte(value)
	return netip.AddrFrom4(bytes)
}

func easyTierIPv4FromInet(inet *common.Ipv4Inet) netip.Addr {
	if inet == nil || inet.GetAddress() == nil {
		return netip.Addr{}
	}
	return easyTierIPv4FromUint32(inet.GetAddress().GetAddr())
}

func easyTierParseNodeIPv4(value string) (netip.Addr, error) {
	value = strings.TrimSpace(value)
	if value == "" {
		return netip.Addr{}, errors.New("easytier: empty overlay IPv4 address")
	}
	if prefix, err := netip.ParsePrefix(value); err == nil {
		return prefix.Addr().Unmap(), nil
	}
	address, err := netip.ParseAddr(value)
	if err != nil {
		return netip.Addr{}, err
	}
	return address.Unmap(), nil
}

func (o *easyTierOutbound) zone() string {
	zone := normalizeEasyTierDNSName(o.opts.TLDDNSZone)
	if zone == "" {
		return easyTierDefaultZone
	}
	return zone
}

func (o *easyTierOutbound) stateDir() string {
	if strings.TrimSpace(o.opts.StateDir) != "" {
		return o.opts.StateDir
	}
	root, err := os.UserCacheDir()
	if err != nil || root == "" {
		root = os.TempDir()
	}
	return filepath.Join(root, "kitty-pro", easyTierDefaultStateDir)
}

func (o *easyTierOutbound) renderTOML() string {
	var builder strings.Builder
	if o.opts.Hostname != "" {
		writeEasyTierTOMLString(&builder, "hostname", o.opts.Hostname)
	}
	if o.opts.IPv4 != "" {
		writeEasyTierTOMLString(&builder, "ipv4", o.opts.IPv4)
	} else {
		builder.WriteString("dhcp = true\n")
	}
	builder.WriteString("listeners = []\n")
	builder.WriteString("\n[flags]\n")
	builder.WriteString("no_tun = true\n")
	builder.WriteString("bind_device = false\n")
	builder.WriteString("\n")
	builder.WriteString("[network_identity]\n")
	writeEasyTierTOMLString(&builder, "network_name", o.opts.NetworkName)
	writeEasyTierTOMLString(&builder, "network_secret", o.opts.NetworkSecret)
	for _, peer := range o.opts.Peers {
		peer = strings.TrimSpace(peer)
		if peer == "" {
			continue
		}
		builder.WriteString("\n[[peer]]\n")
		writeEasyTierTOMLString(&builder, "uri", peer)
	}
	return builder.String()
}

func writeEasyTierTOMLString(builder *strings.Builder, key, value string) {
	encoded, _ := json.Marshal(value)
	builder.WriteString(key)
	builder.WriteString(" = ")
	builder.Write(encoded)
	builder.WriteByte('\n')
}

func loadEasyTierInstanceID(stateDir string) string {
	contents, err := os.ReadFile(filepath.Join(stateDir, easyTierInstanceIDFile))
	if err != nil {
		return ""
	}
	return strings.TrimSpace(string(contents))
}

func writeEasyTierInstanceID(stateDir, id string) error {
	if id == "" {
		return nil
	}
	return os.WriteFile(
		filepath.Join(stateDir, easyTierInstanceIDFile),
		[]byte(id+"\n"),
		0o600,
	)
}

func nextEasyTierBackoff(current time.Duration) time.Duration {
	current *= 2
	if current > easyTierMaxBackoff {
		return easyTierMaxBackoff
	}
	return current
}

func (o *easyTierOutbound) waitRetry(delay time.Duration) bool {
	timer := time.NewTimer(delay)
	defer timer.Stop()
	select {
	case <-o.ctx.Done():
		return false
	case <-timer.C:
		return true
	}
}

func easyTierCloseContext() (context.Context, context.CancelFunc) {
	return context.WithTimeout(context.Background(), easyTierCloseTimeout)
}

func (o *easyTierOutbound) shutdown() error {
	o.mu.Lock()
	instance := o.instance
	host := o.host
	o.instance = nil
	o.host = nil
	o.notifyLocked()
	o.mu.Unlock()
	if instance == nil && host == nil {
		return nil
	}
	ctx, cancel := context.WithTimeout(context.Background(), easyTierCloseTimeout)
	defer cancel()
	var err error
	if instance != nil {
		err = instance.Close(ctx)
	}
	if host != nil {
		err = errors.Join(err, host.Close(ctx))
	}
	return err
}

func (o *easyTierOutbound) setError(err error) {
	o.mu.Lock()
	o.lastErr = err
	o.notifyLocked()
	o.mu.Unlock()
}

func (o *easyTierOutbound) notifyLocked() {
	close(o.changed)
	o.changed = make(chan struct{})
}

type easyTierPacketConn struct {
	outbound   *easyTierOutbound
	conn       net.PacketConn
	completion M.Socksaddr
}

func (c *easyTierPacketConn) ReadFrom(buffer []byte) (int, net.Addr, error) {
	return c.conn.ReadFrom(buffer)
}

func (c *easyTierPacketConn) WriteTo(buffer []byte, address net.Addr) (int, error) {
	host, port, err := easyTierAddressParts(address)
	if err != nil {
		return 0, err
	}
	destination := M.ParseSocksaddrHostPort(host, port)
	resolved, fallback, err := c.outbound.resolveDialTarget(context.Background(), destination)
	if err != nil {
		return 0, err
	}
	if fallback {
		connection, dialErr := c.outbound.dialer.DialContext(
			context.Background(),
			N.NetworkUDP,
			M.ParseSocksaddr(resolved),
		)
		if dialErr != nil {
			return 0, dialErr
		}
		defer connection.Close()
		return connection.Write(buffer)
	}
	target, err := net.ResolveUDPAddr("udp4", resolved)
	if err != nil {
		return 0, err
	}
	return c.conn.WriteTo(buffer, target)
}

func easyTierAddressParts(address net.Addr) (string, uint16, error) {
	switch value := address.(type) {
	case *net.UDPAddr:
		return value.IP.String(), uint16(value.Port), nil
	case M.Socksaddr:
		if value.IsFqdn() {
			return value.Fqdn, value.Port, nil
		}
		return value.Addr.String(), value.Port, nil
	}
	host, portText, err := net.SplitHostPort(address.String())
	if err != nil {
		return "", 0, err
	}
	port, err := strconv.ParseUint(portText, 10, 16)
	if err != nil {
		return "", 0, err
	}
	return host, uint16(port), nil
}

func (c *easyTierPacketConn) Close() error                       { return c.conn.Close() }
func (c *easyTierPacketConn) LocalAddr() net.Addr                { return c.conn.LocalAddr() }
func (c *easyTierPacketConn) SetDeadline(t time.Time) error      { return c.conn.SetDeadline(t) }
func (c *easyTierPacketConn) SetReadDeadline(t time.Time) error  { return c.conn.SetReadDeadline(t) }
func (c *easyTierPacketConn) SetWriteDeadline(t time.Time) error { return c.conn.SetWriteDeadline(t) }

type easyTierLogWriter struct {
	logger boxlog.ContextLogger
}

func (w easyTierLogWriter) Write(payload []byte) (int, error) {
	message := strings.TrimSpace(string(payload))
	if message != "" {
		easyTierDebugLog("core: " + message)
		w.logger.Info("easytier core: ", message)
	}
	return len(payload), nil
}

var _ io.Writer = easyTierLogWriter{}
var _ net.PacketConn = (*easyTierPacketConn)(nil)
var _ adapter.Outbound = (*easyTierOutbound)(nil)
var _ platform.SocketFactory = easyTierPlatform{}
