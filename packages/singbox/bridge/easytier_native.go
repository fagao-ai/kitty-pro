//go:build easytier_native

package main

/*
#cgo LDFLAGS: -lkitty_easytier_ffi
#include <stdlib.h>
#include "easytier_native.h"
*/
import "C"

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"net"
	"net/netip"
	"os"
	"strings"
	"sync"
	"time"
	"unsafe"
)

// The native core runs one instance and one data-plane session per process.
// easytier-ffi keeps its own tokio runtime; every call here is either
// non-blocking (submit/drain) or bounded (completion_wait), so a stuck core
// can never pin a Go thread forever.
type easyTierNativeCore struct {
	mu      sync.Mutex
	session uint64
	name    string
	logOnce sync.Once

	// completions fans drained descriptors out to whoever submitted the
	// operation. One goroutine owns wait+drain while the session is open.
	pumpOnce sync.Once
	pumpDone chan struct{}
	waiters  map[easyTierOperationKey]chan easyTierCompletion
	waitMu   sync.Mutex
}

// easyTierOperationKey scopes an operation id to the session that issued it.
// Operation ids restart at 1 in every data-plane session, so the id alone is not
// unique across a reload: an old connection releasing its last read after the
// replacement session has started would otherwise delete the new operation's
// waiter and leave its reader waiting forever.
type easyTierOperationKey struct {
	session uint64
	id      uint64
}

type easyTierCompletion struct {
	kind   uint16
	status uint16
}

var easyTierNative = &easyTierNativeCore{
	waiters: make(map[easyTierOperationKey]chan easyTierCompletion),
}

func easyTierNativeLastError() string {
	var message *C.char
	C.get_error_msg(&message)
	if message == nil {
		return ""
	}
	defer C.free_string(message)
	return C.GoString(message)
}

func easyTierNativeError(op string) error {
	if message := easyTierNativeLastError(); message != "" {
		return fmt.Errorf("easytier: %s: %s", op, message)
	}
	return fmt.Errorf("easytier: %s failed", op)
}

// start stops any previous instance (a reload keeps the process alive) and
// runs the new TOML. The instance name is fixed; the instance id inside the
// TOML keeps the peer identity stable across restarts.
func (c *easyTierNativeCore) start(toml string) error {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.installLogOnce()
	c.stopLocked()

	config := C.CString(toml)
	defer C.free(unsafe.Pointer(config))
	if C.parse_config(config) != 0 {
		return easyTierNativeError("parse config")
	}
	if C.run_network_instance(config) != 0 {
		return easyTierNativeError("run instance")
	}
	// run_network_instance returns before the core's asynchronous start
	// finishes: the instance is listed immediately, but its data-plane
	// runtime only accepts operations once start_components has run, and
	// session_open succeeds against a still-starting instance. Wait for
	// the running info (virtual IPv4 assigned) before opening the session.
	if err := c.waitRunningLocked(); err != nil {
		c.deleteInstanceLocked()
		return err
	}
	name := C.CString(easyTierInstanceName)
	defer C.free(unsafe.Pointer(name))
	var session C.uint64_t
	if C.data_plane_session_open(name, &session) != 0 {
		c.deleteInstanceLocked()
		return easyTierNativeError("open data-plane session")
	}
	c.session = uint64(session)
	c.name = easyTierInstanceName
	c.pumpDone = make(chan struct{})
	done := c.pumpDone
	sessionHandle := c.session
	go c.pump(sessionHandle, done)
	easyTierDebugLog("native instance running")
	return nil
}

// waitRunningLocked polls until the instance reports its overlay IPv4.
// A start that fails (port conflict, cancelled) never reports one; the
// caller then deletes the half-started instance and the outbound's retry
// loop takes over.
func (c *easyTierNativeCore) waitRunningLocked() error {
	deadline := time.Now().Add(30 * time.Second)
	var lastErr error
	for time.Now().Before(deadline) {
		info, err := c.runningInfo()
		if err == nil && info.MyNodeInfo.VirtualIPv4.Address.Addr != 0 {
			return nil
		}
		if err != nil {
			lastErr = err
		}
		time.Sleep(100 * time.Millisecond)
	}
	if lastErr != nil {
		return fmt.Errorf("easytier: instance did not start: %w", lastErr)
	}
	return errors.New("easytier: instance did not start within 30s")
}

// The core's tracing output reaches the same debug channel as the wasm
// guest's log writer. Info level: enough to see peer and path changes on
// the phone without drowning the state-dir log in per-packet traces.
func (c *easyTierNativeCore) installLogOnce() {
	c.logOnce.Do(func() {
		C.kitty_easytier_install_log(2)
	})
}

//export easyTierNativeLog
func easyTierNativeLog(level C.int, message *C.char) {
	easyTierDebugLog("core: " + C.GoString(message))
}

func (c *easyTierNativeCore) stopLocked() {
	if c.session != 0 {
		C.data_plane_session_close(C.uint64_t(c.session))
		if c.pumpDone != nil {
			<-c.pumpDone
			c.pumpDone = nil
		}
		// A read parked without a deadline waits forever core-side;
		// closing the session does not wake it (discard_all drops the
		// completion). Fail every parked awaiter before the session goes.
		c.failWaitersLocked()
		c.session = 0
	}
	c.deleteInstanceLocked()
}

// failWaitersLocked wakes everyone still waiting when the session goes away.
//
// The sends happen under waitMu and cannot block, which is worth spelling out
// because a blocked send here would hold the routing lock forever and hang every
// connection in the process. A registered waiter's channel is empty: the pump
// removes the entry under waitMu before it sends, so while an entry is present no
// completion has been delivered to it, and a submit registers exactly one channel
// for one operation. Each channel is therefore buffered by one and receives one
// value, from either the pump or this loop, never both.
func (c *easyTierNativeCore) failWaitersLocked() {
	c.waitMu.Lock()
	for key, waiter := range c.waiters {
		waiter <- easyTierCompletion{status: easyTierStatusInstanceStopped}
		delete(c.waiters, key)
	}
	c.waitMu.Unlock()
}

// DataPlaneErrorKind::InstanceStopped (easytier-ffi data_plane ABI).
const easyTierStatusInstanceStopped = 3

func (c *easyTierNativeCore) deleteInstanceLocked() {
	name := C.CString(easyTierInstanceName)
	defer C.free(unsafe.Pointer(name))
	C.delete_network_instance(&name, 1)
	c.waitInstanceGoneLocked()
}

// delete_network_instance returns before the core's asynchronous removal
// hook runs, and that hook closes data-plane sessions by instance id. A
// reload that reuses the instance id (renderTOML keeps it stable) would
// otherwise open the replacement session just in time for the old hook to
// close it. Wait until the manager really lists no instance before any
// caller can run a new one.
func (c *easyTierNativeCore) waitInstanceGoneLocked() {
	deadline := time.Now().Add(5 * time.Second)
	for time.Now().Before(deadline) {
		var infos [4]C.KittyEasyTierKV
		count := C.list_instance(&infos[0], 4)
		if count <= 0 {
			return
		}
		for index := 0; index < int(count) && index < 4; index++ {
			C.free_string(infos[index].key)
			C.free_string(infos[index].value)
		}
		time.Sleep(20 * time.Millisecond)
	}
	easyTierDebugLog("instance removal did not settle within 5s")
}

func (c *easyTierNativeCore) stop() {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.stopLocked()
}

func (c *easyTierNativeCore) handle() (uint64, error) {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.session == 0 {
		return 0, errors.New("easytier: native core is not running")
	}
	return c.session, nil
}

// pump is the single waiter/drainer. easytier-ffi allows any number of
// waiters, but one owner keeps descriptor routing simple: each drained
// descriptor goes to the channel its submitter registered.
func (c *easyTierNativeCore) pump(session uint64, done chan struct{}) {
	defer close(done)
	var completions [32]C.KittyEasyTierCompletion
	for {
		ready := C.data_plane_completion_wait(C.uint64_t(session), 500)
		if ready < 0 {
			return
		}
		count := C.data_plane_completion_drain(
			C.uint64_t(session), &completions[0], 32)
		if count < 0 {
			return
		}
		if count == 0 {
			// Session closed (wait returns 0 on close too).
			c.mu.Lock()
			closed := c.session != session
			c.mu.Unlock()
			if closed {
				return
			}
			continue
		}
		for index := 0; index < int(count); index++ {
			descriptor := completions[index]
			c.routeCompletion(
				session,
				uint64(descriptor.operation_id),
				easyTierCompletion{
					kind:   uint16(descriptor.operation_kind),
					status: uint16(descriptor.status),
				})
		}
	}
}

// routeCompletion hands one drained descriptor to whoever submitted it.
//
// The registration is removed under waitMu before the send, so a waiter cannot be
// added twice for one operation and the send cannot block: the channel is
// buffered and its slot is reserved by the submit that registered it. The pump is
// shared by every connection in the session and must never wait on one of them.
//
// An operation with no registration has been given up on by its submitter.
// Freeing it here stops the result from holding an operation slot and reserved
// bytes in the session, which is what keeps an abandoned connect or a closed
// stream from leaking session capacity. free is a no-op on an operation that has
// already been taken or freed, so the paths that free defensively after a take
// cannot double-release.
func (c *easyTierNativeCore) routeCompletion(session, operation uint64, completion easyTierCompletion) {
	key := easyTierOperationKey{session: session, id: operation}
	c.waitMu.Lock()
	waiter, registered := c.waiters[key]
	delete(c.waiters, key)
	c.waitMu.Unlock()
	if !registered {
		C.data_plane_operation_free(C.uint64_t(session), C.uint64_t(operation))
		return
	}
	waiter <- completion
}

// easyTierOperation is a submitted data-plane operation together with the
// channel its completion descriptor is delivered on. The channel is registered
// while the routing lock is held across submit, so the pump can never see an
// operation that completed without its waiter in place, and can never hand a
// descriptor to a caller that has already given up.
type easyTierOperation struct {
	core    *easyTierNativeCore
	session uint64
	id      uint64
	done    chan easyTierCompletion
}

// easyTierSubmitError marks a failure of the submit call itself, as opposed to
// an operation that submitted and then completed with an error. dialTCP retries
// only the former: a submit the core refuses while it is still starting means
// "not yet", where a completed connect failure is the destination's answer.
type easyTierSubmitError struct {
	message string
}

func (e *easyTierSubmitError) Error() string { return e.message }

// submit calls one of the data_plane_*_submit entry points and registers the
// caller's waiter for the operation it returns, under one hold of the routing
// lock. The core serialises submits per session on its own gate, so holding
// waitMu across the call adds no queueing of its own.
func (c *easyTierNativeCore) submit(
	session uint64,
	op string,
	call func(operation *C.uint64_t) C.int,
) (*easyTierOperation, error) {
	c.waitMu.Lock()
	defer c.waitMu.Unlock()
	var operation C.uint64_t
	if call(&operation) != 0 {
		// The core's last message is thread-local and per call, so it is read
		// here, before the routing lock is released and this thread can pick up
		// another submit's failure.
		message := easyTierNativeLastError()
		if message == "" {
			message = op + " failed"
		}
		return nil, &easyTierSubmitError{
			message: fmt.Sprintf("easytier: %s: %s", op, message)}
	}
	entry := &easyTierOperation{
		core:    c,
		session: session,
		id:      uint64(operation),
		done:    make(chan easyTierCompletion, 1),
	}
	c.waiters[entry.key()] = entry.done
	return entry, nil
}

func (o *easyTierOperation) key() easyTierOperationKey {
	return easyTierOperationKey{session: o.session, id: o.id}
}

// await blocks until the operation's descriptor arrives or ctx ends. Giving up
// on a wait cancels and frees the operation core-side while still holding the
// routing lock: a cancelled operation never queues a descriptor, and a freed
// one absorbs a completion that was already drained — without the free, every
// timeout would leak a broker slot until the session hit its operation cap.
func (o *easyTierOperation) await(ctx context.Context) (easyTierCompletion, error) {
	select {
	case completion := <-o.done:
		if completion.status != 0 {
			// The failed result stays queued until taken; free drops it.
			o.free()
			return completion, fmt.Errorf(
				"easytier: operation failed (kind %d status %d): %s",
				completion.kind, completion.status, easyTierNativeLastError())
		}
		return completion, nil
	case <-ctx.Done():
		o.abandon()
		return easyTierCompletion{}, ctx.Err()
	}
}

// abandon gives up on an operation that will never be taken: it stops the pump
// from delivering into a channel nobody reads and releases the operation slot
// and reserved result bytes the result was holding. Safe to call on an
// operation that has already completed, been taken, or been freed.
func (o *easyTierOperation) abandon() {
	o.core.waitMu.Lock()
	defer o.core.waitMu.Unlock()
	delete(o.core.waiters, o.key())
	C.data_plane_operation_cancel(C.uint64_t(o.session), C.uint64_t(o.id))
	o.free()
}

// free releases the operation's slot without cancelling it. Callers use it
// after a result has been taken (a no-op then) or after a completion carrying
// an error, whose result is still queued.
func (o *easyTierOperation) free() {
	C.data_plane_operation_free(C.uint64_t(o.session), C.uint64_t(o.id))
}

// awaitOrClose waits for the operation, but gives up as soon as closed is
// closed. Giving up abandons the operation, so its slot and reserved bytes go
// back to the session instead of waiting out the core-side deadline.
func (c *easyTierNativeCore) awaitOrClose(
	o *easyTierOperation,
	closed <-chan struct{},
) (easyTierCompletion, error) {
	select {
	case completion := <-o.done:
		if completion.status != 0 {
			o.free()
			return completion, fmt.Errorf(
				"easytier: operation failed (kind %d status %d): %s",
				completion.kind, completion.status, easyTierNativeLastError())
		}
		return completion, nil
	case <-closed:
		o.abandon()
		return easyTierCompletion{}, net.ErrClosed
	}
}

// retire releases the operation and forgets its routing entry. It is the
// counterpart of a wait that will never happen: without the delete, every
// connection closed with a read still in flight would leave a map entry behind.
// Both halves are idempotent — the pump deletes the entry when it delivers, and
// free is a no-op once the result has been taken — and the free happens under
// the routing lock so a completion cannot be delivered between the two.
func (o *easyTierOperation) retire() {
	o.core.waitMu.Lock()
	defer o.core.waitMu.Unlock()
	delete(o.core.waiters, o.key())
	o.free()
}

func easyTierNativeAddr(address string) (C.KittyEasyTierAddr, error) {
	var out C.KittyEasyTierAddr
	endpoint, err := netip.ParseAddrPort(address)
	if err != nil {
		return out, err
	}
	addr := endpoint.Addr().Unmap()
	if !addr.Is4() {
		return out, errors.New("easytier: overlay supports IPv4 destinations only")
	}
	out.family = 4
	out.port = C.uint16_t(endpoint.Port())
	bytes := addr.As4()
	for index, value := range bytes {
		out.address[index] = C.uint8_t(value)
	}
	return out, nil
}

func easyTierNativeAddrString(addr C.KittyEasyTierAddr) string {
	if addr.family != 4 {
		return ""
	}
	return netip.AddrPortFrom(
		netip.AddrFrom4([4]byte{
			byte(addr.address[0]), byte(addr.address[1]),
			byte(addr.address[2]), byte(addr.address[3]),
		}),
		uint16(addr.port),
	).String()
}

// dialTCP connects through the overlay and returns a stream handle.
func (c *easyTierNativeCore) dialTCP(ctx context.Context, address string) (net.Conn, error) {
	session, err := c.handle()
	if err != nil {
		return nil, err
	}
	peer, err := easyTierNativeAddr(address)
	if err != nil {
		return nil, err
	}
	// Right after start (or a reload) the instance can be listed with an
	// overlay IPv4 while its data-plane runtime is still coming up, and a
	// submit then fails with InstanceStopped/PathNotReady. Those are the
	// core saying "not yet", not "this destination is unreachable" — retry
	// briefly instead of surfacing them as connection failures.
	deadline := time.Now().Add(easyTierNativeConnectTimeout)
	if ctxDeadline, ok := ctx.Deadline(); ok && ctxDeadline.Before(deadline) {
		deadline = ctxDeadline
	}
	var stream C.uint64_t
	var local, remote C.KittyEasyTierAddr
	for {
		remaining := time.Until(deadline)
		if remaining <= 0 {
			return nil, fmt.Errorf("easytier: tcp connect to %s timed out", address)
		}
		timeout := C.uint64_t(remaining.Milliseconds())
		operation, err := c.submit(session, "tcp connect submit",
			func(out *C.uint64_t) C.int {
				return C.data_plane_tcp_connect_submit(
					C.uint64_t(session), peer, timeout, out)
			})
		if err != nil {
			if easyTierErrorNotReady(err) && time.Now().Before(deadline) {
				time.Sleep(200 * time.Millisecond)
				continue
			}
			return nil, err
		}
		completion, err := operation.await(ctx)
		if err != nil {
			if ctx.Err() != nil {
				return nil, err
			}
			if easyTierCompletionNotReady(completion) && time.Now().Before(deadline) {
				time.Sleep(200 * time.Millisecond)
				continue
			}
			return nil, err
		}
		if C.data_plane_tcp_connect_result_take(
			C.uint64_t(session), C.uint64_t(operation.id), &stream, &local, &remote,
		) != 0 {
			return nil, easyTierNativeError("tcp connect take")
		}
		break
	}
	return &easyTierNativeConn{
		core:    c,
		session: session,
		stream:  uint64(stream),
		local:   easyTierNativeAddrString(local),
		remote:  easyTierNativeAddrString(remote),
		closed:  make(chan struct{}),
	}, nil
}

const easyTierNativeConnectTimeout = 10 * time.Second

// DataPlaneErrorKind values that mean "the core is not ready yet" rather
// than a real connection failure (easytier-ffi data_plane ABI).
// NoOverlayRoute included: right after (re)start the route table lags the
// peer connections, so a known destination can briefly look unroutable.
const (
	easyTierStatusNoOverlayRoute = 5
	easyTierStatusPathNotReady   = 6
)

func easyTierCompletionNotReady(completion easyTierCompletion) bool {
	return completion.status == easyTierStatusInstanceStopped ||
		completion.status == easyTierStatusPathNotReady ||
		completion.status == easyTierStatusNoOverlayRoute
}

// easyTierMessageNotReady reports whether a submit rejection said the core is
// still coming up. The message comes from the core's thread-local last error,
// captured by easyTierNativeCore.submit before the routing lock is released —
// reading it later would race another call on the same thread.
func easyTierMessageNotReady(message string) bool {
	return strings.Contains(message, "not running") ||
		strings.Contains(message, "not ready") ||
		strings.Contains(message, "session is closed") ||
		strings.Contains(message, "no longer available") ||
		strings.Contains(message, "stopped while acquiring")
}

func easyTierErrorNotReady(err error) bool {
	var submit *easyTierSubmitError
	if errors.As(err, &submit) {
		return easyTierMessageNotReady(submit.message)
	}
	return false
}

// easyTierNativeConn adapts one overlay TCP stream to net.Conn.
//
// Reads ask the core for easyTierNativeReadSize bytes instead of the size of the
// caller's buffer, and keep whatever the application has not taken, so one
// completion carries a whole burst of segments instead of one buffer's worth and
// the next Read is often served without touching the core at all.
//
// Only one read is ever in flight per stream. That is a deliberate limit rather
// than an oversight: the core hands bytes to a read when that read takes the
// stream's read lock, and two reads submitted together race for that lock, so
// their completions can arrive in an order that does not match the order of the
// bytes they carry. Nothing in the ABI tells the caller which read won, so
// running two at once would splice the stream. The size, not the depth, is what
// has to cover the cost of the submit -> completion round trip.
type easyTierNativeConn struct {
	core    *easyTierNativeCore
	session uint64
	stream  uint64
	local   string
	remote  string

	readMu  sync.Mutex
	writeMu sync.Mutex

	// outstanding is the one read submitted to the core and not yet delivered,
	// nil when none is.
	outstanding *easyTierOperation
	// scratch is the array this stream copies results into, and pending the
	// part of it the application has not taken. One array serves the stream for
	// its whole life: a take only happens once pending is empty, so the bytes a
	// previous Read returned are never overwritten. It is never the caller's
	// buffer — a Read's caller keeps ownership and may reuse it at once.
	scratch []byte
	pending []byte
	eof     bool

	// closed is closed by Close before it touches the queue, so a Read parked
	// on a completion wakes up and releases readMu for Close to take.
	closed chan struct{}

	closeOnce sync.Once

	readDeadline  easyTierNativeDeadline
	writeDeadline easyTierNativeDeadline
	// armedWrite records what the core was last told about the write direction.
	armedWrite easyTierArmedDeadline
}

// easyTierNativeReadSize is what one read asks the core for: two of the buffers
// sing-box hands over (buf.BufferSize, 32 KiB standard and 16 KiB on the
// low-memory build), where a Read used to ask for exactly one.
//
// Two effects, in order of size. sing-box fills one buffer by calling Read until
// it is full, so what limits a stream is the number of submit -> completion round
// trips; asking for twice a buffer halves that count, and the Read that drains
// the remainder is served from c.pending without crossing into Rust at all.
// Second, because the next burst is submitted before the current bytes are handed
// back, that submit overlaps the memcpy of the following Read. With one operation
// per stream the overlap is that one copy, not a full pipeline: the size is doing
// most of the work, and depth is unavailable for the ordering reason below.
//
// The cost is buffering: the core allocates and reserves max_len per operation
// against the session's 64 MiB retained-result budget, and this stream needs a
// scratch array of its own to receive the bytes, so a stream holds 128 KiB while
// a read is outstanding instead of 32 KiB. An idle keep-alive connection keeps
// its pre-submitted read, so the 64 MiB result budget admits about a thousand
// such streams; that is still far more than a phone's overlay usually carries,
// but it is a ceiling to keep in mind.
const easyTierNativeReadSize = 64 * 1024

type easyTierNativeDeadline struct {
	mu      sync.Mutex
	at      time.Time
	changed chan struct{}
}

// snapshot returns the current deadline together with a channel that closes when
// a deadline is stored. A waiter keeps the channel it read while it
// blocks, so a SetDeadline racing the wait either lands before the snapshot or
// closes the channel the waiter is selecting on — neither can be lost.
func (d *easyTierNativeDeadline) snapshot() (time.Time, <-chan struct{}) {
	d.mu.Lock()
	defer d.mu.Unlock()
	if d.changed == nil {
		d.changed = make(chan struct{})
	}
	return d.at, d.changed
}

func (d *easyTierNativeDeadline) store(at time.Time) {
	d.mu.Lock()
	d.at = at
	if d.changed != nil {
		close(d.changed)
	}
	d.changed = make(chan struct{})
	d.mu.Unlock()
}

func (d *easyTierNativeDeadline) load() time.Time {
	d.mu.Lock()
	defer d.mu.Unlock()
	return d.at
}

// easyTierDeadlineExpired reports whether a deadline is set and has passed.
func easyTierDeadlineExpired(at time.Time) bool {
	return !at.IsZero() && !time.Now().Before(at)
}

func (c *easyTierNativeConn) Read(buffer []byte) (int, error) {
	c.readMu.Lock()
	defer c.readMu.Unlock()
	if len(buffer) == 0 {
		return 0, nil
	}
	select {
	case <-c.closed:
		return 0, net.ErrClosed
	default:
	}
	// The read deadline is enforced here rather than core-side. A core-side
	// expiry drops the operation's result, which would discard bytes the overlay
	// has already read; giving up on the wait here leaves the operation
	// outstanding so the next Read still gets them.
	for {
		if easyTierDeadlineExpired(c.readDeadline.load()) {
			return 0, os.ErrDeadlineExceeded
		}
		if len(c.pending) > 0 {
			count := copy(buffer, c.pending)
			c.pending = c.pending[count:]
			// Ask for the next burst before handing these bytes back, so the
			// core reads while the application works. One operation is ever
			// outstanding, which is what keeps the stream in order.
			//
			// A failed resubmit is not reported here: these bytes have already
			// been taken out of c.pending, and a Read that returns an error must
			// not also swallow them. The next Read finds nothing outstanding,
			// retries the submit, and reports it then.
			_ = c.submitReadLocked()
			return count, nil
		}
		if c.eof {
			return 0, io.EOF
		}
		if err := c.submitReadLocked(); err != nil {
			return 0, err
		}
		completion, err := c.awaitReadLocked()
		if err != nil {
			return 0, err
		}
		if completion.status != 0 {
			c.releaseReadLocked()
			return 0, fmt.Errorf(
				"easytier: read failed (kind %d status %d): %s",
				completion.kind, completion.status, easyTierNativeLastError())
		}
		if err := c.takeReadLocked(); err != nil {
			c.releaseReadLocked()
			return 0, err
		}
	}
}

// submitReadLocked asks the core for one burst when no read is outstanding.
func (c *easyTierNativeConn) submitReadLocked() error {
	if c.outstanding != nil || c.eof {
		return nil
	}
	if c.scratch == nil {
		c.scratch = make([]byte, easyTierNativeReadSize)
	}
	session, stream := c.session, C.uint64_t(c.stream)
	operation, err := c.core.submit(session, "tcp read submit",
		func(out *C.uint64_t) C.int {
			return C.data_plane_tcp_read_submit(
				C.uint64_t(session), stream, C.uint32_t(easyTierNativeReadSize), out)
		})
	if err != nil {
		return err
	}
	c.outstanding = operation
	return nil
}

// awaitReadLocked waits for the outstanding read. Only the wait is bounded: on
// timeout or close the operation stays outstanding, so its result is taken by
// the next Read after the deadline is renewed, or released by Close.
//
// The deadline is re-read whenever SetReadDeadline stores a new value, which is
// what lets SetReadDeadline interrupt a Read that is already parked. A
// completion is only consumed while the deadline is unexpired; if the timer
// wins, the drained bytes stay in the core for the next Read.
func (c *easyTierNativeConn) awaitReadLocked() (easyTierCompletion, error) {
	if c.outstanding == nil {
		// Unreachable today — Read only waits after a submit that left an
		// operation outstanding — but the dereference below is not recoverable,
		// and this file runs inside the VPN process.
		return easyTierCompletion{}, errors.New("easytier: no read is outstanding")
	}
	outstanding := c.outstanding.done
	for {
		at, changed := c.readDeadline.snapshot()
		if easyTierDeadlineExpired(at) {
			return easyTierCompletion{}, os.ErrDeadlineExceeded
		}
		// Check before starting a timer so a completion that is already waiting
		// is delivered without a scheduling race against the deadline.
		select {
		case completion := <-outstanding:
			return completion, nil
		default:
		}
		var timer *time.Timer
		var expired <-chan time.Time
		if !at.IsZero() {
			remaining := time.Until(at)
			if remaining <= 0 {
				return easyTierCompletion{}, os.ErrDeadlineExceeded
			}
			timer = time.NewTimer(remaining)
			expired = timer.C
		}
		select {
		case completion := <-outstanding:
			stopEasyTierTimer(timer)
			return completion, nil
		case <-expired:
			return easyTierCompletion{}, os.ErrDeadlineExceeded
		case <-changed:
			stopEasyTierTimer(timer)
		case <-c.closed:
			stopEasyTierTimer(timer)
			return easyTierCompletion{}, net.ErrClosed
		}
	}
}

func stopEasyTierTimer(timer *time.Timer) {
	if timer != nil {
		timer.Stop()
	}
}

// takeReadLocked moves the outstanding read's bytes into the stream's own array
// and retires the operation. The capacity passed to result_take only has to
// cover the payload the core reports (take_tcp_read checks the bytes actually
// read), but the array is kept at easyTierNativeReadSize: it is the same array
// the next read receives into, and resizing it per short read would turn every
// completion into an allocation.
func (c *easyTierNativeConn) takeReadLocked() error {
	head := c.outstanding
	target := c.scratch
	if cap(target) < easyTierNativeReadSize {
		target = make([]byte, easyTierNativeReadSize)
	} else {
		target = target[:easyTierNativeReadSize]
	}
	c.scratch = target
	var length C.uint32_t
	var eof C.bool
	if C.data_plane_tcp_read_result_take(
		C.uint64_t(c.session), C.uint64_t(head.id),
		(*C.uint8_t)(unsafe.Pointer(&target[0])), C.uint32_t(len(target)),
		&length, &eof,
	) != 0 {
		return easyTierNativeError("tcp read take")
	}
	c.releaseReadLocked()
	c.pending = target[:int(length)]
	if length == 0 {
		c.pending = nil
		if !bool(eof) {
			return fmt.Errorf("easytier: read returned no bytes and no EOF")
		}
		c.eof = true
	}
	return nil
}

// releaseReadLocked forgets the outstanding read and releases its operation,
// which is what returns the slot and the reserved bytes to the session. Forgetting
// it is what keeps a long-lived connection from growing the session's routing
// table: both halves are idempotent — the pump has already removed the entry once
// it delivered, and free is a no-op after a take.
func (c *easyTierNativeConn) releaseReadLocked() {
	head := c.outstanding
	if head == nil {
		return
	}
	c.outstanding = nil
	head.retire()
}

func (c *easyTierNativeConn) Write(buffer []byte) (int, error) {
	c.writeMu.Lock()
	defer c.writeMu.Unlock()
	written := 0
	for written < len(buffer) {
		c.armWriteDeadlineLocked()
		chunk := buffer[written:]
		session, stream := c.session, C.uint64_t(c.stream)
		base := unsafe.Pointer(&chunk[0])
		operation, err := c.core.submit(session, "tcp write submit",
			func(out *C.uint64_t) C.int {
				return C.data_plane_tcp_write_submit(
					C.uint64_t(session), stream,
					(*C.uint8_t)(base), C.uint32_t(len(chunk)), out)
			})
		if err != nil {
			return written, err
		}
		if _, err := operation.await(context.Background()); err != nil {
			return written, err
		}
		var length C.uint32_t
		if C.data_plane_tcp_write_result_take(
			C.uint64_t(c.session), C.uint64_t(operation.id), &length,
		) != 0 {
			return written, easyTierNativeError("tcp write take")
		}
		if length == 0 {
			return written, io.ErrClosedPipe
		}
		written += int(length)
	}
	return written, nil
}

// armWriteDeadlineLocked keeps the core's write deadline in step with the one
// the application set. The old code made this call on every chunk of every
// stream: it crosses into Rust, takes the session's submit gate, and aborts plus
// respawns a timer task.
func (c *easyTierNativeConn) armWriteDeadlineLocked() {
	c.armedWrite.apply(c.session, c.stream, easyTierDeadlineWrite, c.writeDeadline.load())
}

// Deadline directions and the "no deadline" sentinel of the data-plane ABI:
// timeout_ms == u64::MAX clears the timer core-side.
const (
	easyTierDeadlineRead  = 1
	easyTierDeadlineWrite = 2
	easyTierNoDeadline    = ^uint64(0)
)

// applyDeadline arms the resource's core-side timer. A past deadline maps
// to zero, which the core expires immediately (status DeadlineExceeded).
func easyTierApplyDeadline(session, resource uint64, direction uint32, at time.Time) {
	timeout := uint64(easyTierNoDeadline)
	if !at.IsZero() {
		remaining := time.Until(at)
		if remaining <= 0 {
			timeout = 0
		} else {
			timeout = uint64(remaining.Milliseconds())
			if timeout == 0 {
				timeout = 1
			}
		}
	}
	C.data_plane_resource_deadline_set(
		C.uint64_t(session), C.uint64_t(resource),
		C.uint32_t(direction), C.uint64_t(timeout))
}

// easyTierArmedDeadline remembers the instant a resource's core-side timer was
// last set to, so re-applying the deadline the core already has costs no
// cross-FFI call. The old code re-armed it on every write and datagram: each
// call crosses into Rust, takes the session's submit gate, and aborts plus
// respawns a timer task.
//
// Skipping a repeat is sound because the core's deadline is an absolute instant:
// arming the same instant cannot expire at a different time. Once that instant
// has passed the core has cancelled the generation's token, so an operation
// submitted now expires on it just as it did when a past deadline was re-sent as
// "expire immediately".
//
// A mutex covers the check and the FFI call together. The old atomic swap let two
// goroutines with different deadlines swap in one order and reach the core in
// the other, leaving the cache pointing at a deadline the core never received.
// Holding the lock across the call costs nothing in the common case, where the
// deadline has not changed and no FFI call follows.
type easyTierArmedDeadline struct {
	mu    sync.Mutex
	state int64
}

// The state holds the armed instant as Unix nanoseconds, or one of two
// sentinels: the zero value of the field means nothing has been armed yet, and
// easyTierArmedNoTimeout means the resource was deliberately left without one.
// A real instant is biased off the zero value so the two cannot be confused:
// nanosecond 0 (the epoch, like any other pre-set deadline already in the past)
// is stored as 1, which the core treats identically.
const (
	easyTierArmedNotYet    = int64(0)
	easyTierArmedNoTimeout = int64(math.MinInt64)
)

func (a *easyTierArmedDeadline) apply(
	session, resource uint64,
	direction uint32,
	at time.Time,
) {
	a.mu.Lock()
	defer a.mu.Unlock()
	if !a.shouldArmLocked(at) {
		return
	}
	easyTierApplyDeadline(session, resource, direction, at)
}

// shouldArm is the testable form of the check used by apply.
func (a *easyTierArmedDeadline) shouldArm(at time.Time) bool {
	a.mu.Lock()
	defer a.mu.Unlock()
	return a.shouldArmLocked(at)
}

func (a *easyTierArmedDeadline) shouldArmLocked(at time.Time) bool {
	want := easyTierArmedNoTimeout
	if !at.IsZero() {
		want = at.UnixNano()
		if want == easyTierArmedNotYet {
			want = 1
		}
	}
	if a.state == want {
		return false
	}
	a.state = want
	return true
}

func (c *easyTierNativeConn) Close() error {
	var err error
	c.closeOnce.Do(func() {
		// Wake any parked Read before touching readMu: a Read waiting on a
		// completion holds the lock, and closing the resource only wakes it once
		// the core has queued the HandleClosed completion. Closing the channel
		// first lets the Read return on its own, then the drain below runs.
		close(c.closed)
		if C.data_plane_resource_close(
			C.uint64_t(c.session), C.uint64_t(c.stream),
		) != 0 {
			err = easyTierNativeError("resource close")
		}
		c.readMu.Lock()
		c.releaseReadLocked()
		c.pending = nil
		c.scratch = nil
		c.readMu.Unlock()
	})
	return err
}

func (c *easyTierNativeConn) LocalAddr() net.Addr {
	address, _ := net.ResolveTCPAddr("tcp4", c.local)
	return address
}

func (c *easyTierNativeConn) RemoteAddr() net.Addr {
	address, _ := net.ResolveTCPAddr("tcp4", c.remote)
	return address
}

func (c *easyTierNativeConn) SetDeadline(at time.Time) error {
	_ = c.SetReadDeadline(at)
	return c.SetWriteDeadline(at)
}

func (c *easyTierNativeConn) SetReadDeadline(at time.Time) error {
	c.readDeadline.store(at)
	return nil
}

func (c *easyTierNativeConn) SetWriteDeadline(at time.Time) error {
	c.writeDeadline.store(at)
	// Apply immediately as well as recording it: a Write already parked on a
	// completion has to observe the new deadline. The armed cache makes the
	// next Write's arm a no-op.
	c.armedWrite.apply(c.session, c.stream, easyTierDeadlineWrite, at)
	return nil
}

var _ net.Conn = (*easyTierNativeConn)(nil)

// easyTierNativePacketConn adapts one overlay UDP socket. The data-plane
// socket is unconnected; sing-box's packet adapter completes it towards one
// destination, so WriteTo checks the peer and ReadFrom reports it back.
type easyTierNativePacketConn struct {
	core    *easyTierNativeCore
	session uint64
	socket  uint64
	local   string

	readMu    sync.Mutex
	closeOnce sync.Once
	// The core tracks the two directions separately, so the packet conn does
	// too: SetReadDeadline must not impose a deadline on a write, and vice versa.
	readDeadline  easyTierNativeDeadline
	writeDeadline easyTierNativeDeadline
	// closed wakes a parked ReadFrom when Close runs, so Close never waits for a
	// receive the peer has no answer for.
	closed chan struct{}
	// Each direction remembers what the core was last told.
	armedRead  easyTierArmedDeadline
	armedWrite easyTierArmedDeadline
}

func (c *easyTierNativeCore) listenUDP() (net.PacketConn, error) {
	session, err := c.handle()
	if err != nil {
		return nil, err
	}
	operation, err := c.submit(session, "udp bind submit",
		func(out *C.uint64_t) C.int {
			return C.data_plane_udp_bind_submit(C.uint64_t(session), 0, 5000, out)
		})
	if err != nil {
		return nil, err
	}
	if _, err := operation.await(context.Background()); err != nil {
		return nil, err
	}
	var socket C.uint64_t
	var local C.KittyEasyTierAddr
	if C.data_plane_udp_bind_result_take(
		C.uint64_t(session), C.uint64_t(operation.id), &socket, &local,
	) != 0 {
		return nil, easyTierNativeError("udp bind take")
	}
	return &easyTierNativePacketConn{
		core:    c,
		session: session,
		socket:  uint64(socket),
		local:   easyTierNativeAddrString(local),
		closed:  make(chan struct{}),
	}, nil
}

// dialUDP opens an overlay socket and pins it to one peer. net.Conn's Write
// goes to that peer; ReadFrom still reports whoever answered.
func (c *easyTierNativeCore) dialUDP(ctx context.Context, address string) (*easyTierNativeDialConn, error) {
	packetConn, err := c.listenUDP()
	if err != nil {
		return nil, err
	}
	peer, err := net.ResolveUDPAddr("udp4", address)
	if err != nil {
		_ = packetConn.Close()
		return nil, err
	}
	return &easyTierNativeDialConn{
		easyTierNativePacketConn: packetConn.(*easyTierNativePacketConn),
		peer:                     peer,
	}, nil
}

type easyTierNativeDialConn struct {
	*easyTierNativePacketConn
	peer *net.UDPAddr
}

func (c *easyTierNativeDialConn) Read(buffer []byte) (int, error) {
	count, _, err := c.ReadFrom(buffer)
	return count, err
}

func (c *easyTierNativeDialConn) Write(buffer []byte) (int, error) {
	return c.WriteTo(buffer, c.peer)
}

func (c *easyTierNativeDialConn) RemoteAddr() net.Addr { return c.peer }

var _ net.Conn = (*easyTierNativeDialConn)(nil)
var _ net.PacketConn = (*easyTierNativeDialConn)(nil)

func (c *easyTierNativePacketConn) ReadFrom(buffer []byte) (int, net.Addr, error) {
	c.readMu.Lock()
	defer c.readMu.Unlock()
	session, socket := c.session, C.uint64_t(c.socket)
	c.armedRead.apply(session, c.socket, easyTierDeadlineRead, c.readDeadline.load())
	operation, err := c.core.submit(session, "udp receive submit",
		func(out *C.uint64_t) C.int {
			return C.data_plane_udp_receive_submit(
				C.uint64_t(session), socket, C.uint32_t(len(buffer)), out)
		})
	if err != nil {
		return 0, nil, err
	}
	// The read deadline stays core-side here: losing a datagram that arrived
	// after a timeout is correct for UDP, and it keeps the receive bounded
	// without a Go timer per call.
	if _, err := c.core.awaitOrClose(operation, c.closed); err != nil {
		return 0, nil, err
	}
	var length C.uint32_t
	var peer C.KittyEasyTierAddr
	var truncated C.bool
	if C.data_plane_udp_receive_result_take(
		C.uint64_t(c.session), C.uint64_t(operation.id),
		(*C.uint8_t)(unsafe.Pointer(&buffer[0])), C.uint32_t(len(buffer)),
		&length, &peer, &truncated,
	) != 0 {
		return 0, nil, easyTierNativeError("udp receive take")
	}
	address, _ := net.ResolveUDPAddr("udp4", easyTierNativeAddrString(peer))
	return int(length), address, nil
}

func (c *easyTierNativePacketConn) WriteTo(buffer []byte, address net.Addr) (int, error) {
	if len(buffer) == 0 {
		return 0, nil
	}
	peer, err := easyTierNativeAddr(address.String())
	if err != nil {
		return 0, err
	}
	peerAddress := peer
	session, socket := c.session, C.uint64_t(c.socket)
	base := unsafe.Pointer(&buffer[0])
	c.armedWrite.apply(session, c.socket, easyTierDeadlineWrite, c.writeDeadline.load())
	operation, err := c.core.submit(session, "udp send submit",
		func(out *C.uint64_t) C.int {
			return C.data_plane_udp_send_submit(
				C.uint64_t(session), socket, peerAddress,
				(*C.uint8_t)(base), C.uint32_t(len(buffer)), out)
		})
	if err != nil {
		return 0, err
	}
	if _, err := operation.await(context.Background()); err != nil {
		return 0, err
	}
	var length C.uint32_t
	if C.data_plane_udp_send_result_take(
		C.uint64_t(c.session), C.uint64_t(operation.id), &length,
	) != 0 {
		return 0, easyTierNativeError("udp send take")
	}
	return int(length), nil
}

func (c *easyTierNativePacketConn) Close() error {
	var err error
	c.closeOnce.Do(func() {
		// Wake a parked ReadFrom before the core queues this socket's
		// HandleClosed completions, so Close does not wait on a receive the
		// peer will never answer.
		close(c.closed)
		if C.data_plane_resource_close(
			C.uint64_t(c.session), C.uint64_t(c.socket),
		) != 0 {
			err = easyTierNativeError("resource close")
		}
	})
	return err
}

func (c *easyTierNativePacketConn) LocalAddr() net.Addr {
	address, _ := net.ResolveUDPAddr("udp4", c.local)
	return address
}

func (c *easyTierNativePacketConn) SetDeadline(at time.Time) error {
	_ = c.SetReadDeadline(at)
	return c.SetWriteDeadline(at)
}

func (c *easyTierNativePacketConn) SetReadDeadline(at time.Time) error {
	c.readDeadline.store(at)
	c.armedRead.apply(c.session, c.socket, easyTierDeadlineRead, at)
	return nil
}

func (c *easyTierNativePacketConn) SetWriteDeadline(at time.Time) error {
	c.writeDeadline.store(at)
	c.armedWrite.apply(c.session, c.socket, easyTierDeadlineWrite, at)
	return nil
}

var _ net.PacketConn = (*easyTierNativePacketConn)(nil)

// easyTierNativeRunningInfo mirrors the JSON collect_network_infos returns
// (pbjson with preserve_proto_field_names, so the keys are snake_case).
type easyTierNativeRunningInfo struct {
	MyNodeInfo struct {
		VirtualIPv4 easyTierNativeInet `json:"virtual_ipv4"`
		Hostname    string             `json:"hostname"`
		PeerID      uint32             `json:"peer_id"`
	} `json:"my_node_info"`
	Routes []easyTierNativeRoute `json:"routes"`
}

type easyTierNativeRoute struct {
	PeerID   uint32             `json:"peer_id"`
	IPv4Addr easyTierNativeInet `json:"ipv4_addr"`
	Hostname string             `json:"hostname"`
	Cost     int32              `json:"cost"`
}

type easyTierNativeInet struct {
	Address struct {
		Addr uint32 `json:"addr"`
	} `json:"address"`
	NetworkLength uint32 `json:"network_length"`
}

func (c *easyTierNativeCore) runningInfo() (*easyTierNativeRunningInfo, error) {
	var infos [4]C.KittyEasyTierKV
	count := C.collect_network_infos(&infos[0], 4)
	if count < 0 {
		return nil, easyTierNativeError("collect network infos")
	}
	for index := 0; index < int(count) && index < 4; index++ {
		key := C.GoString(infos[index].key)
		value := C.GoString(infos[index].value)
		C.free_string(infos[index].key)
		C.free_string(infos[index].value)
		if key != easyTierInstanceName {
			continue
		}
		var info easyTierNativeRunningInfo
		if err := json.Unmarshal([]byte(value), &info); err != nil {
			return nil, fmt.Errorf("easytier: parse running info: %w", err)
		}
		return &info, nil
	}
	return nil, errors.New("easytier: instance is not running")
}
