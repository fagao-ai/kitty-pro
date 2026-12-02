package reactor

import (
	"context"
	"errors"
	"io"
	"net/url"
	"testing"
	"time"

	"github.com/easytier/easytier/easytier-go/platform"
)

type channelTunnel struct {
	incoming chan []byte
	outgoing chan []byte
	closed   chan struct{}
}

func newChannelTunnel() *channelTunnel {
	return &channelTunnel{
		incoming: make(chan []byte, 4),
		outgoing: make(chan []byte, 4),
		closed:   make(chan struct{}),
	}
}

func (tunnel *channelTunnel) Send(ctx context.Context, message []byte) error {
	select {
	case tunnel.outgoing <- append([]byte(nil), message...):
		return nil
	case <-tunnel.closed:
		return io.ErrClosedPipe
	case <-ctx.Done():
		return ctx.Err()
	}
}

func (tunnel *channelTunnel) Receive(ctx context.Context) ([]byte, error) {
	select {
	case message := <-tunnel.incoming:
		return message, nil
	case <-tunnel.closed:
		return nil, io.EOF
	case <-ctx.Done():
		return nil, ctx.Err()
	}
}

func (tunnel *channelTunnel) Close() error {
	select {
	case <-tunnel.closed:
	default:
		close(tunnel.closed)
	}
	return nil
}

type channelConnector struct {
	tunnel *channelTunnel
}

func (connector *channelConnector) SupportsScheme(scheme string) bool {
	return scheme == "wss" || scheme == "ws"
}

func (connector *channelConnector) Connect(
	_ context.Context,
	_ *url.URL,
) (platform.MessageTunnel, error) {
	return connector.tunnel, nil
}

func newTunnelReactor(t *testing.T) (*Reactor, *channelTunnel) {
	t.Helper()
	tunnel := newChannelTunnel()
	runtime := New(context.Background(), Options{
		Services: platform.Services{
			Tunnels: &channelConnector{tunnel: tunnel},
		},
	})
	t.Cleanup(runtime.Close)
	return runtime, tunnel
}

func openTunnel(t *testing.T, runtime *Reactor) uint64 {
	t.Helper()
	target, err := url.Parse("wss://tier.example.com/")
	if err != nil {
		t.Fatal(err)
	}
	if err := runtime.StartTunnelConnect(10, target); err != nil {
		t.Fatalf("start tunnel connect: %v", err)
	}
	deadline := time.Now().Add(2 * time.Second)
	for {
		handle, err := runtime.TakeTunnelConnect(10)
		if err == nil {
			return handle
		}
		if !errors.Is(err, ErrPending) {
			t.Fatalf("take tunnel connect: %v", err)
		}
		if time.Now().After(deadline) {
			t.Fatal("tunnel connect did not finish")
		}
		<-runtime.Completions()
	}
}

func TestTunnelPreservesMessageBoundaries(t *testing.T) {
	runtime, tunnel := newTunnelReactor(t)
	handle := openTunnel(t, runtime)

	tunnel.incoming <- []byte{1, 2}
	tunnel.incoming <- []byte{3, 4, 5}

	if err := runtime.StartTunnelReceive(handle, 20, 1024); err != nil {
		t.Fatalf("start receive: %v", err)
	}
	message, err := runtime.TakeTunnelReceive(20, 1024, false)
	for errors.Is(err, ErrPending) {
		<-runtime.Completions()
		message, err = runtime.TakeTunnelReceive(20, 1024, false)
	}
	if err != nil {
		t.Fatalf("take receive: %v", err)
	}
	if string(message) != string([]byte{1, 2}) {
		t.Fatalf("first message = %v, want frame boundary preserved", message)
	}

	if err := runtime.StartTunnelReceive(handle, 21, 1024); err != nil {
		t.Fatalf("start second receive: %v", err)
	}
	message, err = runtime.TakeTunnelReceive(21, 1024, false)
	for errors.Is(err, ErrPending) {
		<-runtime.Completions()
		message, err = runtime.TakeTunnelReceive(21, 1024, false)
	}
	if err != nil {
		t.Fatalf("take second receive: %v", err)
	}
	if string(message) != string([]byte{3, 4, 5}) {
		t.Fatalf("second message = %v", message)
	}
}

func TestTunnelReceiveProbeReportsLengthWithoutConsuming(t *testing.T) {
	runtime, tunnel := newTunnelReactor(t)
	handle := openTunnel(t, runtime)

	tunnel.incoming <- []byte{7, 8, 9}
	if err := runtime.StartTunnelReceive(handle, 60, 1024); err != nil {
		t.Fatalf("start receive: %v", err)
	}
	var probed []byte
	var err error
	for {
		probed, err = runtime.TakeTunnelReceive(60, 0, true)
		if !errors.Is(err, ErrPending) {
			break
		}
		<-runtime.Completions()
	}
	if err != nil {
		t.Fatalf("probe receive: %v", err)
	}
	if len(probed) != 3 {
		t.Fatalf("probe length = %d, want 3", len(probed))
	}
	message, err := runtime.TakeTunnelReceive(60, 3, false)
	if err != nil {
		t.Fatalf("copy receive after probe: %v", err)
	}
	if string(message) != string([]byte{7, 8, 9}) {
		t.Fatalf("copied message = %v", message)
	}
	if _, err := runtime.TakeTunnelReceive(60, 0, true); !errors.Is(err, ErrInvalid) {
		t.Fatalf("probe after copy = %v, want invalid", err)
	}
}

func TestTunnelReceiveRejectsOversizedPayload(t *testing.T) {
	runtime, tunnel := newTunnelReactor(t)
	handle := openTunnel(t, runtime)

	tunnel.incoming <- []byte{1, 2, 3, 4}
	if err := runtime.StartTunnelReceive(handle, 30, 2); err != nil {
		t.Fatalf("start receive: %v", err)
	}
	var err error
	for {
		_, err = runtime.TakeTunnelReceive(30, 1024, false)
		if !errors.Is(err, ErrPending) {
			break
		}
		<-runtime.Completions()
	}
	if !errors.Is(err, ErrInvalid) {
		t.Fatalf("oversized payload error = %v, want invalid", err)
	}
}

func TestTunnelSendDeliversWholeMessages(t *testing.T) {
	runtime, tunnel := newTunnelReactor(t)
	handle := openTunnel(t, runtime)

	if err := runtime.StartTunnelSend(handle, 40, []byte{9, 8, 7}); err != nil {
		t.Fatalf("start send: %v", err)
	}
	err := runtime.TakeTunnelSend(40)
	for errors.Is(err, ErrPending) {
		<-runtime.Completions()
		err = runtime.TakeTunnelSend(40)
	}
	if err != nil {
		t.Fatalf("take send: %v", err)
	}
	select {
	case message := <-tunnel.outgoing:
		if string(message) != string([]byte{9, 8, 7}) {
			t.Fatalf("sent message = %v", message)
		}
	case <-time.After(time.Second):
		t.Fatal("message never reached the tunnel")
	}
}

func TestTunnelCloseWakesPendingReceive(t *testing.T) {
	runtime, tunnel := newTunnelReactor(t)
	handle := openTunnel(t, runtime)

	if err := runtime.StartTunnelReceive(handle, 50, 1024); err != nil {
		t.Fatalf("start receive: %v", err)
	}
	_ = tunnel.Close()
	deadline := time.Now().Add(2 * time.Second)
	for {
		_, err := runtime.TakeTunnelReceive(50, 1024, false)
		if errors.Is(err, ErrTunnelClosed) {
			break
		}
		if time.Now().After(deadline) {
			t.Fatalf("pending receive error = %v, want closed", err)
		}
		<-runtime.Completions()
	}
	if err := runtime.CloseHandle(handle); err != nil {
		t.Fatalf("close handle: %v", err)
	}
}

func TestCancelTunnelReceiveFreesOperationID(t *testing.T) {
	runtime, _ := newTunnelReactor(t)
	handle := openTunnel(t, runtime)

	if err := runtime.StartTunnelReceive(handle, 60, 1024); err != nil {
		t.Fatalf("start receive: %v", err)
	}
	if err := runtime.CancelOperation(60); err != nil {
		t.Fatalf("cancel receive: %v", err)
	}
	if err := runtime.StartTunnelSend(handle, 60, []byte{1}); err != nil {
		t.Fatalf("reuse released operation ID: %v", err)
	}
}
