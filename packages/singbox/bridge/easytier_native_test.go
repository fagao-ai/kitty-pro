//go:build easytier_native

package main

// The native engine's end-to-end check needs a live EasyTier network, so it
// is opt-in: KITTY_EASYTIER_TEST_CONFIG points at a TOML the way renderTOML
// produces (instance_name = "kitty-pro"), KITTY_EASYTIER_TEST_URL at an HTTP
// URL on the overlay. Without them the test skips; CI keeps building both
// cores but only runs this one on a developer machine with a network.

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/netip"
	"os"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

func TestEasyTierNativeOverlayRoundTrip(t *testing.T) {
	configPath := os.Getenv("KITTY_EASYTIER_TEST_CONFIG")
	targetURL := os.Getenv("KITTY_EASYTIER_TEST_URL")
	if configPath == "" || targetURL == "" {
		t.Skip("set KITTY_EASYTIER_TEST_CONFIG and KITTY_EASYTIER_TEST_URL to run against a live overlay")
	}
	config, err := os.ReadFile(configPath)
	if err != nil {
		t.Fatalf("read test config: %v", err)
	}
	if !strings.Contains(string(config), `instance_name = "`+easyTierInstanceName+`"`) {
		t.Fatalf("test config must use instance_name = %q", easyTierInstanceName)
	}

	if err := easyTierNative.start(string(config)); err != nil {
		t.Fatalf("start native core: %v", err)
	}
	defer easyTierNative.stop()
	// Two starts in a row prove the reload path: the second must replace
	// the first instance instead of failing on a duplicate name or racing
	// the old instance's asynchronous removal hook.
	if err := easyTierNative.start(string(config)); err != nil {
		t.Fatalf("restart native core: %v", err)
	}

	host := overlayTestHost(t, targetURL)
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	if os.Getenv("KITTY_EASYTIER_TEST_SETTLE") != "" {
		settle, _ := time.ParseDuration(os.Getenv("KITTY_EASYTIER_TEST_SETTLE"))
		time.Sleep(settle)
	}
	address, err := waitForOverlayHost(ctx, host)
	if err != nil {
		t.Fatalf("resolve overlay host %q: %v", host, err)
	}
	t.Logf("overlay host %s resolved to %s", host, address)

	client := &http.Client{
		Timeout: 20 * time.Second,
		Transport: &http.Transport{
			DialContext: func(ctx context.Context, network, addr string) (net.Conn, error) {
				_, port, err := net.SplitHostPort(addr)
				if err != nil {
					return nil, err
				}
				return easyTierNative.dialTCP(ctx, net.JoinHostPort(address.String(), port))
			},
		},
	}
	response, err := client.Get(targetURL)
	if err != nil {
		t.Fatalf("overlay HTTP request: %v", err)
	}
	defer response.Body.Close()
	body, err := io.ReadAll(io.LimitReader(response.Body, 1<<20))
	if err != nil {
		t.Fatalf("read overlay response: %v", err)
	}
	if response.StatusCode != http.StatusOK {
		t.Fatalf("overlay HTTP status = %d, body %q", response.StatusCode, body)
	}

	logOverlayRoutes(t)
	info, _ := easyTierNative.runningInfo()
	if info != nil {
		t.Logf("my hostname=%q ipv4=%s", info.MyNodeInfo.Hostname, easyTierIPv4FromUint32(info.MyNodeInfo.VirtualIPv4.Address.Addr))
	}

	// A read deadline must surface as a timeout, not hang: the test server
	// answers once per connection, so a second read parks until deadline.
	conn, err := easyTierNative.dialTCP(context.Background(), address.String()+overlayTestPort(t, targetURL))
	if err != nil {
		t.Fatalf("dial for deadline check: %v", err)
	}
	defer conn.Close()
	if err := conn.SetReadDeadline(time.Now().Add(300 * time.Millisecond)); err != nil {
		t.Fatalf("set read deadline: %v", err)
	}
	buffer := make([]byte, 1)
	if _, err := conn.Read(buffer); err == nil {
		t.Fatal("read past deadline unexpectedly succeeded")
	}

	// The session must survive the timed-out read: another request works.
	response2, err := client.Get(targetURL)
	if err != nil {
		t.Fatalf("overlay request after deadline: %v", err)
	}
	response2.Body.Close()
	if response2.StatusCode != http.StatusOK {
		t.Fatalf("post-deadline status = %d", response2.StatusCode)
	}
}

func overlayTestHost(t *testing.T, targetURL string) string {
	t.Helper()
	trimmed := strings.TrimPrefix(strings.TrimPrefix(targetURL, "http://"), "https://")
	host, _, err := net.SplitHostPort(trimmed)
	if err != nil {
		host = strings.SplitN(trimmed, "/", 2)[0]
	}
	return host
}

func overlayTestPort(t *testing.T, targetURL string) string {
	t.Helper()
	trimmed := strings.TrimPrefix(strings.TrimPrefix(targetURL, "http://"), "https://")
	_, port, err := net.SplitHostPort(strings.SplitN(trimmed, "/", 2)[0])
	if err != nil {
		return ":80"
	}
	return ":" + port
}

func waitForOverlayHost(ctx context.Context, host string) (netip.Addr, error) {
	if address, err := netip.ParseAddr(host); err == nil {
		return address, nil
	}
	engine := &easyTierNativeEngine{}
	for {
		address, err := engine.overlayHost(ctx, host, easyTierDefaultZone)
		if err == nil {
			return address, nil
		}
		select {
		case <-ctx.Done():
			return netip.Addr{}, fmt.Errorf("last resolve error: %w", err)
		case <-time.After(time.Second):
		}
	}
}

func logOverlayRoutes(t *testing.T) {
	t.Helper()
	info, err := easyTierNative.runningInfo()
	if err != nil {
		t.Logf("collect routes: %v", err)
		return
	}
	for _, route := range info.Routes {
		t.Logf("route %s (%s) cost %d", route.Hostname,
			easyTierIPv4FromUint32(route.IPv4Addr.Address.Addr), route.Cost)
	}
}

// The read-ahead is why a single stream reaches the overlay's window instead of
// one buffer per round trip, so the bookkeeping around it is pinned here: which
// deadline is worth a cross-FFI call, and how a read reacts to a deadline and a
// close while an operation is outstanding.

func TestEasyTierArmedDeadlineSkipsUnchangedInstant(t *testing.T) {
	var armed easyTierArmedDeadline
	now := time.Now()
	if !armed.shouldArm(now) {
		t.Fatal("the first deadline must reach the core")
	}
	if armed.shouldArm(now) {
		t.Fatal("re-arming the same instant crosses FFI for nothing")
	}
	if !armed.shouldArm(now.Add(time.Minute)) {
		t.Fatal("a new deadline must reach the core")
	}
	// Clearing the deadline is a change of state, not a no-op: the core has to
	// be told once, and only once.
	if !armed.shouldArm(time.Time{}) {
		t.Fatal("clearing the deadline must reach the core")
	}
	if armed.shouldArm(time.Time{}) {
		t.Fatal("an unchanged clear must not reach the core")
	}
}

func TestEasyTierArmedDeadlinePastInstantStillExpires(t *testing.T) {
	// Skipping a repeat relies on the core's deadline being absolute, so a
	// deadline already in the past has to behave the same the second time round.
	var armed easyTierArmedDeadline
	past := time.Now().Add(-time.Hour)
	if !armed.shouldArm(past) {
		t.Fatal("the first deadline must reach the core")
	}
	if armed.shouldArm(past) {
		t.Fatal("re-sent, the same past instant cannot expire differently")
	}
	// An epoch-encoded instant must not be mistaken for "never armed": that
	// would skip the call the first time and leave the operation waiting forever.
	var fresh easyTierArmedDeadline
	if !fresh.shouldArm(time.Unix(0, 0)) {
		t.Fatal("a zero-encoded deadline would never be armed")
	}
}

func TestEasyTierPacketConnKeepsDeadlineDirectionsSeparate(t *testing.T) {
	conn := &easyTierNativePacketConn{closed: make(chan struct{})}
	readDeadline := time.Now().Add(time.Minute)
	writeDeadline := time.Now().Add(2 * time.Minute)

	if err := conn.SetReadDeadline(readDeadline); err != nil {
		t.Fatalf("set read deadline: %v", err)
	}
	if !conn.readDeadline.load().Equal(readDeadline) {
		t.Fatal("read deadline was not recorded")
	}
	if !conn.writeDeadline.load().IsZero() {
		t.Fatal("SetReadDeadline imposed a write deadline")
	}

	if err := conn.SetWriteDeadline(writeDeadline); err != nil {
		t.Fatalf("set write deadline: %v", err)
	}
	if !conn.readDeadline.load().Equal(readDeadline) {
		t.Fatal("SetWriteDeadline changed the read deadline")
	}
	if !conn.writeDeadline.load().Equal(writeDeadline) {
		t.Fatal("write deadline was not recorded")
	}
}

func TestEasyTierReadDeadlineWinsAndPreservesCompletion(t *testing.T) {
	// A deadline follows net.Conn: once it has passed, Read reports the timeout
	// even if a completion is already waiting. The bytes stay drained for the
	// next Read, which is what lets a deadline bound the wait without losing
	// data the overlay already read.
	conn, read := newPipelineConn()
	conn.readDeadline.store(time.Now().Add(-time.Second))
	read.core.routeCompletion(read.session, read.id, easyTierCompletion{})

	if _, err := conn.awaitReadLocked(); !errors.Is(err, os.ErrDeadlineExceeded) {
		t.Fatalf("expected the expired deadline to win, got %v", err)
	}
	conn.readDeadline.store(time.Time{})
	completion, err := conn.awaitReadLocked()
	if err != nil {
		t.Fatalf("renewed deadline lost the waiting completion: %v", err)
	}
	if completion.status != 0 {
		t.Fatalf("unexpected completion status %d", completion.status)
	}
}

func TestEasyTierReadPendingWaitsForRenewedDeadline(t *testing.T) {
	conn := &easyTierNativeConn{
		closed:  make(chan struct{}),
		pending: []byte("abc"),
		eof:     true,
	}
	conn.readDeadline.store(time.Now().Add(-time.Second))

	buffer := make([]byte, 8)
	if n, err := conn.Read(buffer); n != 0 || !errors.Is(err, os.ErrDeadlineExceeded) {
		t.Fatalf("expired deadline served buffered bytes: n=%d err=%v", n, err)
	}
	if string(conn.pending) != "abc" {
		t.Fatalf("buffered bytes were consumed or changed: %q", conn.pending)
	}

	conn.readDeadline.store(time.Time{})
	n, err := conn.Read(buffer)
	if err != nil || n != 3 || string(buffer[:n]) != "abc" {
		t.Fatalf("renewed deadline did not serve pending bytes: n=%d err=%v", n, err)
	}
}

func TestEasyTierReadWakesOnClose(t *testing.T) {
	conn, _ := newPipelineConn()
	conn.readDeadline.store(time.Now().Add(time.Minute))
	parked := make(chan error, 1)
	go func() {
		_, err := conn.awaitReadLocked()
		parked <- err
	}()
	time.Sleep(20 * time.Millisecond)
	close(conn.closed)
	select {
	case err := <-parked:
		if !errors.Is(err, net.ErrClosed) {
			t.Fatalf("expected net.ErrClosed from a closed stream, got %v", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("Close did not wake a parked read")
	}
}

func TestEasyTierSetReadDeadlineWakesParkedRead(t *testing.T) {
	conn, _ := newPipelineConn()
	conn.readDeadline.store(time.Now().Add(time.Minute))
	parked := make(chan error, 1)
	go func() {
		_, err := conn.awaitReadLocked()
		parked <- err
	}()
	time.Sleep(20 * time.Millisecond)
	conn.readDeadline.store(time.Now().Add(-time.Second))
	select {
	case err := <-parked:
		if !errors.Is(err, os.ErrDeadlineExceeded) {
			t.Fatalf("expected the renewed past deadline to wake the read, got %v", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("SetReadDeadline did not wake a parked read")
	}
}

func TestEasyTierReadDeadlineStillFires(t *testing.T) {
	conn, _ := newPipelineConn()
	conn.readDeadline.store(time.Now().Add(-time.Second))
	if _, err := conn.awaitReadLocked(); !errors.Is(err, os.ErrDeadlineExceeded) {
		t.Fatalf("expected a deadline error with nothing completed, got %v", err)
	}
	empty, _ := newPipelineConn()
	empty.outstanding = nil
	if _, err := empty.awaitReadLocked(); err == nil {
		t.Fatal("waiting with no outstanding read must fail rather than block forever")
	}
}

func TestEasyTierReadKeepsOneOperationOutstanding(t *testing.T) {
	// One operation per stream is the whole ordering story. The core assigns
	// bytes to a read when that read takes the stream's read lock, so two reads
	// in flight can have their completions arrive in an order that does not
	// match the order of the bytes they carry, and nothing in the ABI says which
	// read won. So submitReadLocked must do nothing while one is pending.
	conn, outstanding := newPipelineConn()
	conn.core.waitMu.Lock()
	registered := len(conn.core.waiters)
	conn.core.waitMu.Unlock()

	if err := conn.submitReadLocked(); err != nil {
		t.Fatalf("an already-filled pipeline must be a no-op, not an error: %v", err)
	}
	if conn.outstanding != outstanding {
		t.Fatal("a second read was submitted while one was outstanding")
	}
	conn.core.waitMu.Lock()
	defer conn.core.waitMu.Unlock()
	if len(conn.core.waiters) != registered {
		t.Fatal("submitting a second read registered a new operation")
	}
}

func TestEasyTierOldOperationCleanupKeepsNextSessionsWaiter(t *testing.T) {
	// Operation ids restart at 1 in every session. A connection from the old
	// session can release its last read after the replacement session has
	// registered an operation with the same numeric id; cleanup must not delete
	// that new waiter.
	cases := map[string]func(*easyTierNativeConn){
		"retire":  func(conn *easyTierNativeConn) { conn.releaseReadLocked() },
		"abandon": func(conn *easyTierNativeConn) { conn.outstanding.abandon() },
	}
	for name, release := range cases {
		t.Run(name, func(t *testing.T) {
			conn, old := newPipelineConn()
			old.core.failWaitersLocked()

			next := &easyTierOperation{
				core:    old.core,
				session: old.session + 1,
				id:      old.id,
				done:    make(chan easyTierCompletion, 1),
			}
			old.core.waitMu.Lock()
			old.core.waiters[next.key()] = next.done
			old.core.waitMu.Unlock()

			release(conn)

			old.core.waitMu.Lock()
			defer old.core.waitMu.Unlock()
			if old.core.waiters[next.key()] != next.done {
				t.Fatal("old session cleanup deleted the replacement session's waiter")
			}
		})
	}
}

// newPipelineConn builds a connection with one outstanding read and no stream
// behind it: enough state for the read bookkeeping these tests pin. Each helper
// call gets its own routing table, so fake operation ids cannot collide with a
// live core in another test.
func newPipelineConn() (*easyTierNativeConn, *easyTierOperation) {
	core := &easyTierNativeCore{
		waiters: make(map[easyTierOperationKey]chan easyTierCompletion),
	}
	operation := &easyTierOperation{
		core: core,
		// Session 0 makes the C free/cancel helpers reject the operation
		// harmlessly: tests must never touch a real data-plane session.
		id:   nextPipelineOperationID.Add(1),
		done: make(chan easyTierCompletion, 1),
	}
	conn := &easyTierNativeConn{
		core:        core,
		closed:      make(chan struct{}),
		outstanding: operation,
	}
	core.waiters[operation.key()] = operation.done
	return conn, operation
}

var nextPipelineOperationID atomic.Uint64
