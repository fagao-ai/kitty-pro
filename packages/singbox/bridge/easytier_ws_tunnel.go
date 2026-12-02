//go:build !easytier_native

package main

import (
	"context"
	"crypto/tls"
	"encoding/base64"
	"fmt"
	"net"
	"net/http"
	"net/netip"
	"net/url"
	"time"

	"github.com/coder/websocket"
	"github.com/easytier/easytier/easytier-go/platform"
	M "github.com/sagernet/sing/common/metadata"
	N "github.com/sagernet/sing/common/network"
)

// easyTierWebSocketTunnels lets the embedded core reach peers behind a
// WebSocket reverse proxy. The core delegates ws:// and wss:// to the host,
// and this adapter keeps the TCP hop on the sing-box dialer so the connection
// leaves through the same interface the rest of EasyTier uses.
type easyTierWebSocketTunnels struct {
	dialer N.Dialer
	dns    easyTierDNS
}

func (easyTierWebSocketTunnels) SupportsScheme(scheme string) bool {
	return scheme == "ws" || scheme == "wss"
}

func (t easyTierWebSocketTunnels) Connect(
	ctx context.Context,
	target *url.URL,
) (platform.MessageTunnel, error) {
	if !t.SupportsScheme(target.Scheme) {
		return nil, fmt.Errorf("easytier: unsupported tunnel scheme %q", target.Scheme)
	}
	host := target.Hostname()
	if host == "" {
		return nil, fmt.Errorf("easytier: tunnel URL is missing a host")
	}
	header := http.Header{}
	if target.User != nil {
		password, _ := target.User.Password()
		header.Set("Authorization", "Basic "+base64.StdEncoding.EncodeToString(
			[]byte(target.User.Username()+":"+password),
		))
	}
	transport := &http.Transport{
		DialContext: func(ctx context.Context, network, address string) (net.Conn, error) {
			connection, err := t.dialResolved(ctx, network, address, false)
			if err != nil {
				easyTierDebugLog("tunnel dial " + address + " failed: " + err.Error())
			}
			return connection, err
		},
		DialTLSContext: func(ctx context.Context, network, address string) (net.Conn, error) {
			connection, err := t.dialResolved(ctx, network, address, true)
			if err != nil {
				easyTierDebugLog("tunnel tls dial " + address + " failed: " + err.Error())
			}
			return connection, err
		},
	}
	defer transport.CloseIdleConnections()
	socket, _, err := websocket.Dial(ctx, target.String(), &websocket.DialOptions{
		HTTPClient: &http.Client{Transport: transport},
		HTTPHeader: header,
	})
	if err != nil {
		easyTierDebugLog("tunnel upgrade " + target.String() + " failed: " + err.Error())
		return nil, fmt.Errorf("easytier: tunnel websocket upgrade with %s: %w", target.Host, err)
	}
	easyTierDebugLog("tunnel established " + target.String())
	// EasyTier frames its own packets, so the transport must not impose a
	// message ceiling; coder/websocket defaults to 32 KiB and would drop the
	// handshake. The upstream JS runtime reads with unlimited limits too.
	socket.SetReadLimit(-1)
	return &easyTierWebSocketTunnel{socket: socket}, nil
}

// The easytier outbound's dialer has no domain_resolver: sing-box expects the
// router to resolve before dialing, and the WASI connector bypasses the
// router. Resolve the tunnel host through the same bootstrap DNS the guest
// uses, then dial the literal address so no resolver is needed on the path.
func (t easyTierWebSocketTunnels) dialResolved(
	ctx context.Context,
	_ string,
	address string,
	useTLS bool,
) (net.Conn, error) {
	host, port, splitErr := net.SplitHostPort(address)
	if splitErr != nil {
		return nil, splitErr
	}
	if _, err := netip.ParseAddr(host); err != nil {
		addresses, lookupErr := t.dns.LookupIP(ctx, platform.DNSQuery{Host: host, IPVersion: 4})
		if lookupErr != nil {
			return nil, lookupErr
		}
		if len(addresses) == 0 {
			return nil, fmt.Errorf("easytier: tunnel host %s has no IPv4 address", host)
		}
		address = net.JoinHostPort(addresses[0].String(), port)
	}
	remote := M.ParseSocksaddr(address)
	connection, err := t.dialer.DialContext(ctx, N.NetworkTCP, remote)
	if err != nil || !useTLS {
		return connection, err
	}
	tlsConnection := tls.Client(connection, &tls.Config{ServerName: host})
	if err := tlsConnection.HandshakeContext(ctx); err != nil {
		_ = connection.Close()
		return nil, err
	}
	return tlsConnection, nil
}

type easyTierWebSocketTunnel struct {
	socket *websocket.Conn
}

func (t *easyTierWebSocketTunnel) Send(ctx context.Context, message []byte) error {
	ctx, cancel := context.WithTimeout(ctx, easyTierWebSocketWriteTimeout)
	defer cancel()
	return t.socket.Write(ctx, websocket.MessageBinary, message)
}

func (t *easyTierWebSocketTunnel) Receive(ctx context.Context) ([]byte, error) {
	_, message, err := t.socket.Read(ctx)
	if err != nil {
		easyTierDebugLog(fmt.Sprintf("tunnel receive failed: %v (message %d bytes)", err, len(message)))
	}
	return message, err
}

func (t *easyTierWebSocketTunnel) Close() error {
	return t.socket.Close(websocket.StatusNormalClosure, "")
}

const easyTierWebSocketWriteTimeout = 30 * time.Second
