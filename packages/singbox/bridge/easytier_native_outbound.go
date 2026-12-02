//go:build easytier_native

package main

import (
	"context"
	"fmt"
	"net"
	"net/netip"

	boxlog "github.com/sagernet/sing-box/log"
	N "github.com/sagernet/sing/common/network"
)

// The native engine: EasyTier's own Rust core through easytier-ffi
// (native/third_party/easytier). Full connectivity mode — listeners, STUN,
// hole punching and P2P come with it; the wasm guest cannot do any of that.

// Wildcard listeners let peers reach us directly: UDP for hole punching and
// LAN paths, TCP for peers that can dial in. Port 0 asks the OS to pick.
const easyTierListenersTOML = "listeners = [\"udp://0.0.0.0:0\", \"tcp://0.0.0.0:0\"]\n"

func newEasyTierEngine(
	ctx context.Context,
	logger boxlog.ContextLogger,
	dialer N.Dialer,
) easyTierEngine {
	return &easyTierNativeEngine{logger: logger}
}

type easyTierNativeEngine struct {
	logger boxlog.ContextLogger
}

func (e *easyTierNativeEngine) start(toml string) error {
	return easyTierNative.start(toml)
}

func (e *easyTierNativeEngine) dial(ctx context.Context, network string, address string) (easyTierConn, error) {
	switch network {
	case N.NetworkTCP:
		return easyTierNative.dialTCP(ctx, address)
	case N.NetworkUDP:
		packetConn, err := easyTierNative.dialUDP(ctx, address)
		if err != nil {
			return nil, err
		}
		return packetConn, nil
	default:
		return nil, fmt.Errorf("easytier: unsupported network %q", network)
	}
}

func (e *easyTierNativeEngine) listenUDP() (net.PacketConn, error) {
	return easyTierNative.listenUDP()
}

func (e *easyTierNativeEngine) overlayHost(_ context.Context, host string, zone string) (netip.Addr, error) {
	info, err := easyTierNative.runningInfo()
	if err != nil {
		return netip.Addr{}, err
	}
	self := easyTierIPv4FromUint32(info.MyNodeInfo.VirtualIPv4.Address.Addr)
	if address, ok := easyTierHostnameMatch(host, info.MyNodeInfo.Hostname, zone, self); ok {
		return address, nil
	}
	for _, route := range info.Routes {
		if route.IPv4Addr.Address.Addr == 0 {
			continue
		}
		address := easyTierIPv4FromUint32(route.IPv4Addr.Address.Addr)
		if matched, ok := easyTierHostnameMatch(host, route.Hostname, zone, address); ok {
			return matched, nil
		}
	}
	return netip.Addr{}, fmt.Errorf("easytier: overlay hostname %q was not found", host)
}

func (e *easyTierNativeEngine) stop() {
	easyTierNative.stop()
}

var _ easyTierEngine = (*easyTierNativeEngine)(nil)
