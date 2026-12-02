package reactor

import (
	"errors"
	"fmt"
	"io"
	"net/url"

	"github.com/easytier/easytier/easytier-go/platform"
)

// ErrTunnelClosed is returned once the host transport has delivered EOF. The
// guest maps it to HOST_TUNNEL_CLOSED so the core can end the peer session
// instead of retrying a dead handle.
var ErrTunnelClosed = errors.New("host tunnel closed")

type tunnelState struct {
	tunnel platform.MessageTunnel
	closed bool

	readQueue   []*tunnelReadOperation
	readRunning bool
	readReady   bool
	readMessage []byte
	readErr     error

	writeQueue   []*tunnelWriteOperation
	writeRunning bool
	writeActive  *tunnelWriteOperation
}

type tunnelReadOperation struct {
	operation uint64
	capacity  uint32
	tunnel    *tunnelState
}

type tunnelWriteOperation struct {
	operation uint64
	tunnel    *tunnelState
	data      []byte
	done      bool
	err       error
}

type tunnelReadTask struct {
	capacity uint32
	tunnel   *tunnelState
}

func (task tunnelReadTask) launch(reactor *Reactor) {
	if task.tunnel != nil {
		go reactor.runTunnelRead(task.capacity, task.tunnel)
	}
}

func (reactor *Reactor) StartTunnelConnect(operation uint64, target *url.URL) error {
	if reactor.services.Tunnels == nil {
		return fmt.Errorf("tunnel connect: no tunnel connector configured")
	}
	create, ctx, err := reactor.beginCreate(operation, createTunnelConnect)
	if err != nil {
		return err
	}
	go func() {
		defer reactor.workers.Done()
		tunnel, connectErr := reactor.services.Tunnels.Connect(ctx, target)

		reactor.mu.Lock()
		if reactor.creates[operation] != create {
			reactor.mu.Unlock()
			if tunnel != nil {
				_ = tunnel.Close()
			}
			return
		}
		create.tunnel = tunnel
		create.err = connectErr
		create.done = true
		reactor.mu.Unlock()
		reactor.signalCompletion()
	}()
	return nil
}

func (reactor *Reactor) TakeTunnelConnect(operation uint64) (uint64, error) {
	reactor.mu.Lock()
	create, exists := reactor.creates[operation]
	if !exists ||
		create.kind != createTunnelConnect ||
		reactor.operations[operation] != operationCreate {
		reactor.mu.Unlock()
		return 0, ErrInvalid
	}
	if !create.done {
		reactor.mu.Unlock()
		return 0, ErrPending
	}
	delete(reactor.creates, operation)
	reactor.releaseOperationLocked(operation, operationCreate)
	create.cancel()
	if create.err != nil || create.tunnel == nil {
		tunnel := create.tunnel
		err := create.err
		reactor.mu.Unlock()
		if tunnel != nil {
			_ = tunnel.Close()
		}
		if err == nil {
			err = fmt.Errorf("tunnel connector returned no tunnel")
		}
		return 0, err
	}
	handle := reactor.allocateHandleLocked()
	reactor.tunnels[handle] = &tunnelState{tunnel: create.tunnel}
	create.tunnel = nil
	reactor.mu.Unlock()
	return handle, nil
}

func (reactor *Reactor) StartTunnelReceive(handle, operation uint64, capacity uint32) error {
	reactor.mu.Lock()
	tunnel, exists := reactor.tunnels[handle]
	if !exists || capacity == 0 {
		reactor.mu.Unlock()
		return ErrInvalid
	}
	if err := reactor.claimOperationLocked(operation, operationTunnelRead); err != nil {
		reactor.mu.Unlock()
		return err
	}
	waiter := &tunnelReadOperation{
		operation: operation,
		capacity:  capacity,
		tunnel:    tunnel,
	}
	reactor.tunnelReads[operation] = waiter
	tunnel.readQueue = append(tunnel.readQueue, waiter)
	ready := reactor.tunnelReadAvailableLocked(tunnel)
	task := reactor.prepareTunnelReadLocked(tunnel)
	reactor.mu.Unlock()

	task.launch(reactor)
	if ready {
		reactor.signalCompletion()
	}
	return nil
}

func (reactor *Reactor) tunnelReadAvailableLocked(tunnel *tunnelState) bool {
	return tunnel.readReady || tunnel.closed && !tunnel.readRunning
}

func (reactor *Reactor) prepareTunnelReadLocked(tunnel *tunnelState) tunnelReadTask {
	if reactor.closed ||
		tunnel.closed ||
		tunnel.readRunning ||
		tunnel.readReady ||
		len(tunnel.readQueue) == 0 {
		return tunnelReadTask{}
	}
	tunnel.readRunning = true
	reactor.workers.Add(1)
	return tunnelReadTask{
		capacity: tunnel.readQueue[0].capacity,
		tunnel:   tunnel,
	}
}

func (reactor *Reactor) runTunnelRead(_ uint32, tunnel *tunnelState) {
	defer reactor.workers.Done()
	message, err := tunnel.tunnel.Receive(reactor.ctx)

	reactor.mu.Lock()
	tunnel.readRunning = false
	if err != nil {
		tunnel.readErr = tunnelClosedError(err)
		tunnel.closed = true
	} else {
		tunnel.readMessage = message
		tunnel.readReady = true
	}
	ready := len(tunnel.readQueue) > 0
	reactor.mu.Unlock()
	if ready {
		reactor.signalCompletion()
	}
}

// A zero capacity is a length probe: the guest calls take_tunnel_receive
// with a null destination first to size its buffer, then calls again to
// copy. The probe must report the payload length without consuming the
// operation, matching the upstream JS runtime's two-phase contract.
func (reactor *Reactor) TakeTunnelReceive(operation uint64, capacity uint32, probe bool) ([]byte, error) {
	reactor.mu.Lock()
	waiter, exists := reactor.tunnelReads[operation]
	if !exists || reactor.operations[operation] != operationTunnelRead {
		reactor.mu.Unlock()
		return nil, ErrInvalid
	}
	tunnel := waiter.tunnel
	if len(tunnel.readQueue) == 0 || tunnel.readQueue[0] != waiter {
		reactor.mu.Unlock()
		return nil, ErrPending
	}
	if !reactor.tunnelReadAvailableLocked(tunnel) {
		reactor.mu.Unlock()
		return nil, ErrPending
	}

	if probe {
		if tunnel.readReady {
			length := len(tunnel.readMessage)
			reactor.mu.Unlock()
			return make([]byte, length), nil
		}
		err := tunnel.readErr
		reactor.mu.Unlock()
		if err == nil {
			err = ErrTunnelClosed
		}
		return nil, err
	}

	var message []byte
	var err error
	if tunnel.readReady {
		message = tunnel.readMessage
		tunnel.readMessage = nil
		tunnel.readReady = false
		if uint32(len(message)) > waiter.capacity || uint32(len(message)) > capacity {
			err = fmt.Errorf("%w: tunnel payload exceeds submitted capacity", ErrInvalid)
		}
	} else {
		err = tunnel.readErr
		if err == nil {
			err = ErrTunnelClosed
		}
	}

	tunnel.readQueue[0] = nil
	tunnel.readQueue = tunnel.readQueue[1:]
	if len(tunnel.readQueue) == 0 {
		tunnel.readQueue = nil
	}
	delete(reactor.tunnelReads, operation)
	reactor.releaseOperationLocked(operation, operationTunnelRead)
	ready := len(tunnel.readQueue) > 0 && reactor.tunnelReadAvailableLocked(tunnel)
	task := reactor.prepareTunnelReadLocked(tunnel)
	reactor.mu.Unlock()

	task.launch(reactor)
	if ready {
		reactor.signalCompletion()
	}
	return message, err
}

func (reactor *Reactor) cancelTunnelReadLocked(
	operation uint64,
) (tunnelReadTask, bool) {
	waiter := reactor.tunnelReads[operation]
	delete(reactor.tunnelReads, operation)
	if waiter == nil {
		return tunnelReadTask{}, false
	}
	tunnel := waiter.tunnel
	wasFirst := len(tunnel.readQueue) > 0 && tunnel.readQueue[0] == waiter
	tunnel.readQueue = removeTunnelReadOperation(tunnel.readQueue, waiter)
	ready := wasFirst && len(tunnel.readQueue) > 0 && reactor.tunnelReadAvailableLocked(tunnel)
	task := reactor.prepareTunnelReadLocked(tunnel)
	return task, ready
}

func removeTunnelReadOperation(
	queue []*tunnelReadOperation,
	operation *tunnelReadOperation,
) []*tunnelReadOperation {
	for index, queued := range queue {
		if queued != operation {
			continue
		}
		copy(queue[index:], queue[index+1:])
		queue[len(queue)-1] = nil
		queue = queue[:len(queue)-1]
		if len(queue) == 0 {
			return nil
		}
		return queue
	}
	return queue
}

func (reactor *Reactor) StartTunnelSend(handle, operation uint64, data []byte) error {
	data = append([]byte(nil), data...)
	reactor.mu.Lock()
	tunnel, exists := reactor.tunnels[handle]
	if !exists {
		reactor.mu.Unlock()
		return ErrInvalid
	}
	if err := reactor.claimOperationLocked(operation, operationTunnelWrite); err != nil {
		reactor.mu.Unlock()
		return err
	}
	request := &tunnelWriteOperation{
		operation: operation,
		tunnel:    tunnel,
		data:      data,
	}
	reactor.tunnelWrites[operation] = request
	tunnel.writeQueue = append(tunnel.writeQueue, request)
	startWorker := !tunnel.writeRunning
	if startWorker {
		tunnel.writeRunning = true
		reactor.workers.Add(1)
	}
	reactor.mu.Unlock()

	if startWorker {
		go reactor.runTunnelWrites(tunnel)
	}
	return nil
}

func (reactor *Reactor) runTunnelWrites(tunnel *tunnelState) {
	defer reactor.workers.Done()
	for {
		reactor.mu.Lock()
		if reactor.closed || tunnel.closed || len(tunnel.writeQueue) == 0 {
			tunnel.writeQueue = nil
			tunnel.writeRunning = false
			reactor.mu.Unlock()
			return
		}
		request := tunnel.writeQueue[0]
		tunnel.writeQueue[0] = nil
		tunnel.writeQueue = tunnel.writeQueue[1:]
		if len(tunnel.writeQueue) == 0 {
			tunnel.writeQueue = nil
		}
		tunnel.writeActive = request
		data := request.data
		reactor.mu.Unlock()

		writeErr := tunnel.tunnel.Send(reactor.ctx, data)

		reactor.mu.Lock()
		tunnel.writeActive = nil
		request.data = nil
		if writeErr != nil {
			tunnel.closed = true
		}
		ready := reactor.tunnelWrites[request.operation] == request &&
			reactor.operations[request.operation] == operationTunnelWrite
		if ready {
			request.err = writeErr
			request.done = true
		}
		reactor.mu.Unlock()
		if ready {
			reactor.signalCompletion()
		}
		if writeErr != nil {
			reactor.mu.Lock()
			tunnel.writeQueue = nil
			tunnel.writeRunning = false
			reactor.mu.Unlock()
			return
		}
	}
}

func (reactor *Reactor) TakeTunnelSend(operation uint64) error {
	reactor.mu.Lock()
	result, exists := reactor.tunnelWrites[operation]
	if !exists || reactor.operations[operation] != operationTunnelWrite {
		reactor.mu.Unlock()
		return ErrInvalid
	}
	if !result.done {
		reactor.mu.Unlock()
		return ErrPending
	}
	delete(reactor.tunnelWrites, operation)
	reactor.releaseOperationLocked(operation, operationTunnelWrite)
	err := result.err
	reactor.mu.Unlock()
	return err
}

func (reactor *Reactor) cancelTunnelWriteLocked(operation uint64) {
	request := reactor.tunnelWrites[operation]
	delete(reactor.tunnelWrites, operation)
	if request == nil || request.tunnel.writeActive == request {
		return
	}
	request.tunnel.writeQueue = removeTunnelWriteOperation(request.tunnel.writeQueue, request)
	request.data = nil
}

func removeTunnelWriteOperation(
	queue []*tunnelWriteOperation,
	operation *tunnelWriteOperation,
) []*tunnelWriteOperation {
	for index, queued := range queue {
		if queued != operation {
			continue
		}
		copy(queue[index:], queue[index+1:])
		queue[len(queue)-1] = nil
		queue = queue[:len(queue)-1]
		if len(queue) == 0 {
			return nil
		}
		return queue
	}
	return queue
}

// closeTunnelLocked marks the tunnel dead and returns whether a pending read
// must be woken so the guest observes HOST_TUNNEL_CLOSED.
func (reactor *Reactor) closeTunnelLocked(tunnel *tunnelState) bool {
	if tunnel.closed {
		return false
	}
	tunnel.closed = true
	return len(tunnel.readQueue) > 0 && !tunnel.readRunning
}

func tunnelClosedError(err error) error {
	if err == nil {
		return nil
	}
	if errors.Is(err, io.EOF) || errors.Is(err, io.ErrUnexpectedEOF) {
		return ErrTunnelClosed
	}
	return err
}
