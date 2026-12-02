//go:build android && !easytier_native

package main

import (
	"context"
	"net"

	N "github.com/sagernet/sing/common/network"
)

// Android excludes the VPN process from its own tunnel, so a direct socket is
// the physical-network path. Using sing-box's outbound dialer here made the
// bootstrap DNS query disappear before it reached the resolver.
func easyTierBootstrapDial(
	_ N.Dialer,
	ctx context.Context,
	network string,
	server string,
) (net.Conn, error) {
	var dialer net.Dialer
	return dialer.DialContext(ctx, network, server)
}
