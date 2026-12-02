//go:build !easytier_native

package main

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net"
	"net/netip"
	"strings"
	"sync"

	corehost "github.com/easytier/easytier/easytier-go"
	"github.com/easytier/easytier/easytier-go/platform"
	"github.com/easytier/easytier/easytier-go/proto/common"
	boxlog "github.com/sagernet/sing-box/log"
	N "github.com/sagernet/sing/common/network"
)

// The wasm engine: the published easytier-go core rebuilt for
// wasm-host-tunnel-outbound (see third_party/easytier-go/KITTY_FORK.md).
// Outbound-only by construction; the native engine adds P2P and inbound.

// The wasm guest has no listener ABI; advertising one would only fail.
const easyTierListenersTOML = "listeners = []\n"

func newEasyTierEngine(
	ctx context.Context,
	logger boxlog.ContextLogger,
	dialer N.Dialer,
) easyTierEngine {
	return &easyTierWasmEngine{ctx: ctx, logger: logger, dialer: dialer}
}

type easyTierWasmEngine struct {
	ctx    context.Context
	logger boxlog.ContextLogger
	dialer N.Dialer

	mu       sync.Mutex
	host     *corehost.Host
	instance *corehost.Instance
}

func (e *easyTierWasmEngine) start(toml string) error {
	e.stop()
	host, err := corehost.New(e.ctx, corehost.Options{
		Platform: easyTierPlatformServices(e.dialer),
		LogWriter: easyTierLogWriter{
			logger: e.logger,
		},
	})
	if err != nil {
		return fmt.Errorf("easytier: create host: %w", err)
	}
	instance, err := host.CreateInstanceTOML(e.ctx, easyTierInstanceName, "", toml)
	if err != nil {
		closeCtx, cancel := easyTierCloseContext()
		defer cancel()
		_ = host.Close(closeCtx)
		return fmt.Errorf("easytier: create instance: %w", err)
	}
	if err := instance.Start(e.ctx); err != nil {
		closeCtx, cancel := easyTierCloseContext()
		defer cancel()
		_ = instance.Close(closeCtx)
		_ = host.Close(closeCtx)
		return fmt.Errorf("easytier: start instance: %w", err)
	}
	e.mu.Lock()
	e.host = host
	e.instance = instance
	e.mu.Unlock()
	go e.drainHostPackets(instance)
	go e.serve(instance)
	return nil
}

func (e *easyTierWasmEngine) running() (*corehost.Instance, error) {
	e.mu.Lock()
	defer e.mu.Unlock()
	if e.instance == nil || e.instance.State() != corehost.StateRunning {
		return nil, errors.New("easytier: instance is not running")
	}
	return e.instance, nil
}

func (e *easyTierWasmEngine) dial(ctx context.Context, network string, address string) (easyTierConn, error) {
	instance, err := e.running()
	if err != nil {
		return nil, err
	}
	return instance.Dial(ctx, network+"4", address)
}

func (e *easyTierWasmEngine) listenUDP() (net.PacketConn, error) {
	instance, err := e.running()
	if err != nil {
		return nil, err
	}
	return instance.ListenPacket("udp4", ":0")
}

func (e *easyTierWasmEngine) overlayHost(ctx context.Context, host string, zone string) (netip.Addr, error) {
	instance, err := e.running()
	if err != nil {
		return netip.Addr{}, err
	}
	info, infoErr := instance.ShowNodeInfo(ctx)
	if infoErr == nil && info != nil {
		address, _ := easyTierParseNodeIPv4(info.GetIpv4Addr())
		if address, ok := easyTierHostnameMatch(host, info.GetHostname(), zone, address); ok {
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
		if address, ok := easyTierHostnameMatch(host, route.GetHostname(), zone, easyTierIPv4FromInet(inet)); ok {
			return address, nil
		}
	}
	return netip.Addr{}, fmt.Errorf("easytier: overlay hostname %q was not found", host)
}

func (e *easyTierWasmEngine) stop() {
	e.mu.Lock()
	instance := e.instance
	host := e.host
	e.instance = nil
	e.host = nil
	e.mu.Unlock()
	ctx, cancel := easyTierCloseContext()
	defer cancel()
	if instance != nil {
		_ = instance.Close(ctx)
	}
	if host != nil {
		_ = host.Close(ctx)
	}
}

func (e *easyTierWasmEngine) serve(instance *corehost.Instance) {
	events := instance.Events()
	if events == nil {
		_ = instance.Wait(e.ctx)
		return
	}
	for {
		select {
		case <-e.ctx.Done():
			return
		case event, ok := <-events:
			if !ok {
				return
			}
			easyTierDebugLog("event " + event.Kind + ": " + event.Message)
			if event.Kind == "peer_added" || event.Kind == "peer_removed" {
				e.logger.Info("easytier ", event.Kind, ": ", event.Message)
			} else {
				e.logger.Debug("easytier ", event.Kind, ": ", event.Message)
			}
		}
	}
}

func (e *easyTierWasmEngine) drainHostPackets(instance *corehost.Instance) {
	for {
		if _, err := instance.ReceivePacket(e.ctx); err != nil {
			return
		}
	}
}

func easyTierIPv4FromInet(inet *common.Ipv4Inet) netip.Addr {
	if inet == nil || inet.GetAddress() == nil {
		return netip.Addr{}
	}
	return easyTierIPv4FromUint32(inet.GetAddress().GetAddr())
}

func easyTierCloseContext() (context.Context, context.CancelFunc) {
	return context.WithTimeout(context.Background(), easyTierCloseTimeout)
}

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
var _ easyTierEngine = (*easyTierWasmEngine)(nil)
var _ platform.SocketFactory = easyTierPlatform{}
