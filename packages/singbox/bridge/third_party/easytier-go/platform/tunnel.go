package platform

import (
	"context"
	"net/url"
)

// MessageTunnel is a frame-preserving byte channel. One Send or Receive
// carries exactly one EasyTier tunnel message, so a WebSocket or QUIC
// transport can stand in for the core's own connector without a framing
// layer on top.
type MessageTunnel interface {
	Send(context.Context, []byte) error
	Receive(context.Context) ([]byte, error)
	Close() error
}

// TunnelConnector opens host-owned message tunnels for the URL schemes the
// embedded core delegates to its host (for example ws:// and wss://).
type TunnelConnector interface {
	SupportsScheme(scheme string) bool
	Connect(ctx context.Context, target *url.URL) (MessageTunnel, error)
}
