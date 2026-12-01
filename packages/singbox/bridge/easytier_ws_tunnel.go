package main

import (
	"context"
	"crypto/tls"
	"encoding/base64"
	"fmt"
	"net"
	"net/http"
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
			return t.dialContext(ctx, network, address)
		},
		DialTLSContext: func(ctx context.Context, network, address string) (net.Conn, error) {
			return t.dialTLSContext(ctx, network, address)
		},
	}
	defer transport.CloseIdleConnections()
	socket, _, err := websocket.Dial(ctx, target.String(), &websocket.DialOptions{
		HTTPClient: &http.Client{Transport: transport},
		HTTPHeader: header,
	})
	if err != nil {
		return nil, fmt.Errorf("easytier: tunnel websocket upgrade with %s: %w", target.Host, err)
	}
	return &easyTierWebSocketTunnel{socket: socket}, nil
}

func (t easyTierWebSocketTunnels) dialContext(
	ctx context.Context,
	_ string,
	address string,
) (net.Conn, error) {
	remote := M.ParseSocksaddr(address)
	return t.dialer.DialContext(ctx, N.NetworkTCP, remote)
}

func (t easyTierWebSocketTunnels) dialTLSContext(
	ctx context.Context,
	_ string,
	address string,
) (net.Conn, error) {
	remote := M.ParseSocksaddr(address)
	connection, err := t.dialer.DialContext(ctx, N.NetworkTCP, remote)
	if err != nil {
		return nil, err
	}
	host, _, splitErr := net.SplitHostPort(address)
	if splitErr != nil {
		_ = connection.Close()
		return nil, splitErr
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
	return message, err
}

func (t *easyTierWebSocketTunnel) Close() error {
	return t.socket.Close(websocket.StatusNormalClosure, "")
}

const easyTierWebSocketWriteTimeout = 30 * time.Second
