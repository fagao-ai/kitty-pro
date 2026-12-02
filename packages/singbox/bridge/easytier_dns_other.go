//go:build !android && !easytier_native

package main

import (
	"context"
	"net"

	M "github.com/sagernet/sing/common/metadata"
	N "github.com/sagernet/sing/common/network"
)

func easyTierBootstrapDial(
	dialer N.Dialer,
	ctx context.Context,
	network string,
	server string,
) (net.Conn, error) {
	return dialer.DialContext(ctx, network, M.ParseSocksaddr(server))
}
