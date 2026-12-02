//go:build !easytier_native

package main

import (
	"context"
	"fmt"
	"net"
	"net/netip"
	"strings"

	"github.com/easytier/easytier/easytier-go/platform"
	M "github.com/sagernet/sing/common/metadata"
	N "github.com/sagernet/sing/common/network"
)

type easyTierPlatform struct {
	dialer N.Dialer
}

func easyTierPlatformServices(dialer N.Dialer) platform.Services {
	return platform.Services{
		Sockets:     easyTierPlatform{dialer: dialer},
		DNS:         easyTierDNS{dialer: dialer},
		Environment: easyTierEnvironment{dialer: dialer},
		Tunnels:     easyTierWebSocketTunnels{dialer: dialer, dns: easyTierDNS{dialer: dialer}},
	}
}

func (p easyTierPlatform) ConnectTCP(
	ctx context.Context,
	options platform.TCPConnectOptions,
) (net.Conn, error) {
	if options.Purpose == platform.TCPConnectFake {
		return nil, fmt.Errorf("easytier: FakeTCP is not supported")
	}
	if options.RemoteAddr == nil {
		return nil, fmt.Errorf("easytier: TCP connect is missing a remote address")
	}
	return p.dialer.DialContext(
		ctx,
		easyTierTCPNetwork(options.RemoteAddr),
		M.SocksaddrFromNet(options.RemoteAddr),
	)
}

func (p easyTierPlatform) BindUDP(
	ctx context.Context,
	options platform.UDPBindOptions,
) (net.PacketConn, error) {
	return p.dialer.ListenPacket(ctx, easyTierUDPDestination(options))
}

func (easyTierPlatform) ListenTCP(
	ctx context.Context,
	options platform.TCPListenOptions,
) (net.Listener, error) {
	address := ":0"
	if options.Bind.LocalAddr != nil {
		address = options.Bind.LocalAddr.String()
	}
	var listener net.ListenConfig
	return listener.Listen(ctx, "tcp", address)
}

func easyTierTCPNetwork(remote *net.TCPAddr) string {
	if remote != nil && remote.IP.To4() != nil {
		return "tcp4"
	}
	return "tcp6"
}

// BindUDP goes through the same dialer as every other EasyTier socket. The
// destination is only how sing-box chooses the address family; an unspecified
// one asks for the dual-stack wildcard.
func easyTierUDPDestination(options platform.UDPBindOptions) M.Socksaddr {
	if options.LocalAddr != nil {
		return M.SocksaddrFromNet(options.LocalAddr)
	}
	if options.OnlyV6 || options.Context.IPVersion == platform.IPVersionV6 {
		return M.SocksaddrFrom(netip.IPv6Unspecified(), 0)
	}
	if options.Context.IPVersion == platform.IPVersionV4 {
		return M.SocksaddrFrom(netip.IPv4Unspecified(), 0)
	}
	return M.Socksaddr{}
}

// easyTierDNS resolves through the same dialer as the overlay sockets. The
// default resolver would dial the desktop TUN and loop back into sing-box.
type easyTierDNS struct {
	dialer N.Dialer
}

// Android has no /etc/resolv.conf. The Go resolver used by the EasyTier guest
// therefore starts with no server at all, which is what made every peer URL
// fail with `take_dns_resolve failed with code -3`. These are bootstrap
// resolvers for EasyTier's own peer/STUN hostnames only; application DNS keeps
// using sing-box's DNS. Two addresses are tried in order because one may be
// blocked on a given mobile network.
var easyTierBootstrapDNS = []string{"223.5.5.5:53", "119.29.29.29:53"}

func (d easyTierDNS) resolver(server string) *net.Resolver {
	return &net.Resolver{
		PreferGo: true,
		Dial: func(ctx context.Context, network, address string) (net.Conn, error) {
			return easyTierBootstrapDial(d.dialer, ctx, network, server)
		},
	}
}

func (d easyTierDNS) resolvers() []*net.Resolver {
	resolvers := make([]*net.Resolver, 0, len(easyTierBootstrapDNS))
	for _, server := range easyTierBootstrapDNS {
		resolvers = append(resolvers, d.resolver(server))
	}
	return resolvers
}

func (d easyTierDNS) LookupIP(ctx context.Context, query platform.DNSQuery) ([]netip.Addr, error) {
	if address, err := netip.ParseAddr(query.Host); err == nil {
		return []netip.Addr{address.Unmap()}, nil
	}
	network := "ip"
	switch query.IPVersion {
	case 4:
		network = "ip4"
	case 6:
		network = "ip6"
	}
	var lastErr error
	for index, resolver := range d.resolvers() {
		server := easyTierBootstrapDNS[index]
		easyTierDebugLog("resolve " + query.Host + " via " + server)
		addresses, err := resolver.LookupIP(ctx, network, query.Host)
		if err != nil {
			easyTierDebugLog("resolve " + query.Host + " via " + server + " failed: " + err.Error())
			lastErr = err
			continue
		}
		result := make([]netip.Addr, 0, len(addresses))
		for _, address := range addresses {
			if parsed, ok := netip.AddrFromSlice(address); ok {
				result = append(result, parsed.Unmap())
			}
		}
		easyTierDebugLog(fmt.Sprintf("resolve %s -> %v", query.Host, result))
		return result, nil
	}
	return nil, lastErr
}

func (d easyTierDNS) LookupTXT(ctx context.Context, query platform.DNSQuery) (string, error) {
	var lastErr error
	for _, resolver := range d.resolvers() {
		records, err := resolver.LookupTXT(ctx, strings.TrimSuffix(query.Host, "."))
		if err != nil {
			lastErr = err
			continue
		}
		return strings.Join(records, ""), nil
	}
	return "", lastErr
}

func (d easyTierDNS) LookupSRV(ctx context.Context, query platform.DNSQuery) ([]*net.SRV, error) {
	var lastErr error
	for _, resolver := range d.resolvers() {
		_, records, err := resolver.LookupSRV(
			ctx,
			"",
			"",
			strings.TrimSuffix(query.Host, "."),
		)
		if err != nil {
			lastErr = err
			continue
		}
		return records, nil
	}
	return nil, lastErr
}

type easyTierEnvironment struct {
	dialer N.Dialer
}

func (e easyTierEnvironment) LocalAddrForRemote(
	ctx context.Context,
	remote *net.UDPAddr,
	_ platform.SocketContext,
) (net.Addr, error) {
	if remote == nil {
		return nil, fmt.Errorf("easytier: missing remote address")
	}
	network := "udp"
	if remote.IP.To4() != nil {
		network = "udp4"
	} else if remote.IP.To16() != nil {
		network = "udp6"
	}
	conn, err := e.dialer.DialContext(ctx, network, M.SocksaddrFromNet(remote))
	if err != nil {
		return nil, err
	}
	defer conn.Close()
	return conn.LocalAddr(), nil
}

var _ platform.SocketFactory = easyTierPlatform{}
var _ platform.DNSResolver = easyTierDNS{}
var _ platform.ConnectorEnvironment = easyTierEnvironment{}
