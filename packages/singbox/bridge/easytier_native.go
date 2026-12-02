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
	"net"
	"net/netip"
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
	waiters  map[uint64]chan easyTierCompletion
	waitMu   sync.Mutex
}

type easyTierCompletion struct {
	kind   uint16
	status uint16
}

var easyTierNative = &easyTierNativeCore{
	waiters: make(map[uint64]chan easyTierCompletion),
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

func (c *easyTierNativeCore) failWaitersLocked() {
	c.waitMu.Lock()
	for operation, waiter := range c.waiters {
		waiter <- easyTierCompletion{status: easyTierStatusInstanceStopped}
		delete(c.waiters, operation)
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
			c.waitMu.Lock()
			waiter := c.waiters[uint64(descriptor.operation_id)]
			delete(c.waiters, uint64(descriptor.operation_id))
			c.waitMu.Unlock()
			if waiter != nil {
				waiter <- easyTierCompletion{
					kind:   uint16(descriptor.operation_kind),
					status: uint16(descriptor.status),
				}
			}
		}
	}
}

// await registers the operation and blocks until its descriptor arrives or
// the context ends. A cancelled wait cancels the operation core-side and
// frees it: a cancelled operation never queues a descriptor, and a freed
// one absorbs the late completion — without the free, every timeout would
// leak a broker slot until the session hits its operation cap.
func (c *easyTierNativeCore) await(
	ctx context.Context,
	session, operation uint64,
) (easyTierCompletion, error) {
	waiter := make(chan easyTierCompletion, 1)
	c.waitMu.Lock()
	c.waiters[operation] = waiter
	c.waitMu.Unlock()
	select {
	case completion := <-waiter:
		if completion.status != 0 {
			// The failed result stays queued until taken; free drops it.
			C.data_plane_operation_free(C.uint64_t(session), C.uint64_t(operation))
			return completion, fmt.Errorf(
				"easytier: operation failed (kind %d status %d): %s",
				completion.kind, completion.status, easyTierNativeLastError())
		}
		return completion, nil
	case <-ctx.Done():
		c.waitMu.Lock()
		delete(c.waiters, operation)
		c.waitMu.Unlock()
		C.data_plane_operation_cancel(C.uint64_t(session), C.uint64_t(operation))
		C.data_plane_operation_free(C.uint64_t(session), C.uint64_t(operation))
		return easyTierCompletion{}, ctx.Err()
	}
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
	var operation C.uint64_t
	var stream C.uint64_t
	var local, remote C.KittyEasyTierAddr
	for {
		remaining := time.Until(deadline)
		if remaining <= 0 {
			return nil, fmt.Errorf("easytier: tcp connect to %s timed out", address)
		}
		if C.data_plane_tcp_connect_submit(
			C.uint64_t(session), peer, C.uint64_t(remaining.Milliseconds()), &operation,
		) != 0 {
			if easyTierNativeNotReady() && time.Now().Before(deadline) {
				time.Sleep(200 * time.Millisecond)
				continue
			}
			return nil, easyTierNativeError("tcp connect submit")
		}
		completion, err := c.await(ctx, session, uint64(operation))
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
			C.uint64_t(session), operation, &stream, &local, &remote,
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

func easyTierNativeNotReady() bool {
	message := easyTierNativeLastError()
	return strings.Contains(message, "not running") ||
		strings.Contains(message, "not ready") ||
		strings.Contains(message, "session is closed") ||
		strings.Contains(message, "no longer available") ||
		strings.Contains(message, "stopped while acquiring")
}

// easyTierNativeConn adapts one overlay TCP stream to net.Conn. Reads and
// writes are one outstanding operation per direction, which is exactly what
// net.Conn's contract allows.
type easyTierNativeConn struct {
	core    *easyTierNativeCore
	session uint64
	stream  uint64
	local   string
	remote  string

	readMu        sync.Mutex
	writeMu       sync.Mutex
	closeOnce     sync.Once
	readDeadline  easyTierNativeDeadline
	writeDeadline easyTierNativeDeadline
}

type easyTierNativeDeadline struct {
	mu    sync.Mutex
	timer *time.Timer
	at    time.Time
}

func (c *easyTierNativeConn) Read(buffer []byte) (int, error) {
	c.readMu.Lock()
	defer c.readMu.Unlock()
	if len(buffer) == 0 {
		return 0, nil
	}
	// The deadline runs core-side so a timed-out read completes normally
	// and frees its own slot. A Go-side cancel racing the completion could
	// orphan the drained result inside the session's operation cap.
	c.applyDeadline(easyTierDeadlineRead, c.readDeadline.load())
	var operation C.uint64_t
	if C.data_plane_tcp_read_submit(
		C.uint64_t(c.session), C.uint64_t(c.stream),
		C.uint32_t(len(buffer)), &operation,
	) != 0 {
		return 0, easyTierNativeError("tcp read submit")
	}
	if _, err := c.core.await(context.Background(), c.session, uint64(operation)); err != nil {
		return 0, err
	}
	var length C.uint32_t
	var eof C.bool
	if C.data_plane_tcp_read_result_take(
		C.uint64_t(c.session), operation,
		(*C.uint8_t)(unsafe.Pointer(&buffer[0])), C.uint32_t(len(buffer)),
		&length, &eof,
	) != 0 {
		return 0, easyTierNativeError("tcp read take")
	}
	if length == 0 && bool(eof) {
		return 0, io.EOF
	}
	return int(length), nil
}

func (c *easyTierNativeConn) Write(buffer []byte) (int, error) {
	c.writeMu.Lock()
	defer c.writeMu.Unlock()
	written := 0
	for written < len(buffer) {
		c.applyDeadline(easyTierDeadlineWrite, c.writeDeadline.load())
		chunk := buffer[written:]
		var operation C.uint64_t
		if C.data_plane_tcp_write_submit(
			C.uint64_t(c.session), C.uint64_t(c.stream),
			(*C.uint8_t)(unsafe.Pointer(&chunk[0])), C.uint32_t(len(chunk)),
			&operation,
		) != 0 {
			return written, easyTierNativeError("tcp write submit")
		}
		if _, err := c.core.await(context.Background(), c.session, uint64(operation)); err != nil {
			return written, err
		}
		var length C.uint32_t
		if C.data_plane_tcp_write_result_take(
			C.uint64_t(c.session), operation, &length,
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

func (c *easyTierNativeConn) applyDeadline(direction uint32, at time.Time) {
	easyTierApplyDeadline(c.session, c.stream, direction, at)
}

func (c *easyTierNativeConn) Close() error {
	var err error
	c.closeOnce.Do(func() {
		if C.data_plane_resource_close(
			C.uint64_t(c.session), C.uint64_t(c.stream),
		) != 0 {
			err = easyTierNativeError("resource close")
		}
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
	return nil
}

func (d *easyTierNativeDeadline) store(at time.Time) {
	d.mu.Lock()
	d.at = at
	d.mu.Unlock()
}

func (d *easyTierNativeDeadline) load() time.Time {
	d.mu.Lock()
	defer d.mu.Unlock()
	return d.at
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
	deadline  easyTierNativeDeadline
}

func (c *easyTierNativeCore) listenUDP() (net.PacketConn, error) {
	session, err := c.handle()
	if err != nil {
		return nil, err
	}
	var operation C.uint64_t
	if C.data_plane_udp_bind_submit(
		C.uint64_t(session), 0, 5000, &operation,
	) != 0 {
		return nil, easyTierNativeError("udp bind submit")
	}
	if _, err := c.await(context.Background(), session, uint64(operation)); err != nil {
		return nil, err
	}
	var socket C.uint64_t
	var local C.KittyEasyTierAddr
	if C.data_plane_udp_bind_result_take(
		C.uint64_t(session), operation, &socket, &local,
	) != 0 {
		return nil, easyTierNativeError("udp bind take")
	}
	return &easyTierNativePacketConn{
		core:    c,
		session: session,
		socket:  uint64(socket),
		local:   easyTierNativeAddrString(local),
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
	easyTierApplyDeadline(c.session, c.socket, easyTierDeadlineRead, c.deadline.load())
	var operation C.uint64_t
	if C.data_plane_udp_receive_submit(
		C.uint64_t(c.session), C.uint64_t(c.socket),
		C.uint32_t(len(buffer)), &operation,
	) != 0 {
		return 0, nil, easyTierNativeError("udp receive submit")
	}
	if _, err := c.core.await(context.Background(), c.session, uint64(operation)); err != nil {
		return 0, nil, err
	}
	var length C.uint32_t
	var peer C.KittyEasyTierAddr
	var truncated C.bool
	if C.data_plane_udp_receive_result_take(
		C.uint64_t(c.session), operation,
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
	easyTierApplyDeadline(c.session, c.socket, easyTierDeadlineWrite, c.deadline.load())
	var operation C.uint64_t
	if C.data_plane_udp_send_submit(
		C.uint64_t(c.session), C.uint64_t(c.socket), peer,
		(*C.uint8_t)(unsafe.Pointer(&buffer[0])), C.uint32_t(len(buffer)),
		&operation,
	) != 0 {
		return 0, easyTierNativeError("udp send submit")
	}
	if _, err := c.core.await(context.Background(), c.session, uint64(operation)); err != nil {
		return 0, err
	}
	var length C.uint32_t
	if C.data_plane_udp_send_result_take(
		C.uint64_t(c.session), operation, &length,
	) != 0 {
		return 0, easyTierNativeError("udp send take")
	}
	return int(length), nil
}

func (c *easyTierNativePacketConn) Close() error {
	var err error
	c.closeOnce.Do(func() {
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
	return c.SetReadDeadline(at)
}

func (c *easyTierNativePacketConn) SetReadDeadline(at time.Time) error {
	c.deadline.store(at)
	return nil
}

func (c *easyTierNativePacketConn) SetWriteDeadline(at time.Time) error {
	c.deadline.store(at)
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
