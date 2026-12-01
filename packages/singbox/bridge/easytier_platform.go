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

func (d easyTierDNS) resolver() *net.Resolver {
	return &net.Resolver{
		PreferGo: true,
		Dial: func(ctx context.Context, network, address string) (net.Conn, error) {
			destination := M.ParseSocksaddr(address)
			if !destination.IsValid() {
				return nil, fmt.Errorf("easytier: invalid DNS resolver address %q", address)
			}
			return d.dialer.DialContext(ctx, network, destination)
		},
	}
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
	addresses, err := d.resolver().LookupIP(ctx, network, query.Host)
	if err != nil {
		return nil, err
	}
	result := make([]netip.Addr, 0, len(addresses))
	for _, address := range addresses {
		if parsed, ok := netip.AddrFromSlice(address); ok {
			result = append(result, parsed.Unmap())
		}
	}
	return result, nil
}

func (d easyTierDNS) LookupTXT(ctx context.Context, query platform.DNSQuery) (string, error) {
	records, err := d.resolver().LookupTXT(ctx, strings.TrimSuffix(query.Host, "."))
	if err != nil {
		return "", err
	}
	return strings.Join(records, ""), nil
}

func (d easyTierDNS) LookupSRV(ctx context.Context, query platform.DNSQuery) ([]*net.SRV, error) {
	_, records, err := d.resolver().LookupSRV(
		ctx,
		"",
		"",
		strings.TrimSuffix(query.Host, "."),
	)
	if err != nil {
		return nil, err
	}
	return records, nil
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
