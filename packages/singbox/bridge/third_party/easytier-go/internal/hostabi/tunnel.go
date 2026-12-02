package hostabi

import (
	"context"
	"errors"
	"net/url"

	"github.com/easytier/easytier/easytier-go/internal/reactor"
	"github.com/metacubex/wazero/api"
)

const (
	statusTunnelClosed int32 = -10

	maxTunnelURLLen = 4096
)

var (
	tunnelConnectParameterTypes = []api.ValueType{
		api.ValueTypeI64,
		api.ValueTypeI32,
		api.ValueTypeI32,
	}
	tunnelSendParameterTypes = []api.ValueType{
		api.ValueTypeI64,
		api.ValueTypeI64,
		api.ValueTypeI32,
		api.ValueTypeI32,
	}
	tunnelReceiveParameterTypes = []api.ValueType{
		api.ValueTypeI64,
		api.ValueTypeI64,
		api.ValueTypeI32,
	}
)

func (adapter *Adapter) startTunnelConnectFunction() api.GoModuleFunction {
	return api.GoModuleFunc(func(ctx context.Context, module api.Module, stack []uint64) {
		stack[0] = api.EncodeI32(adapter.startTunnelConnect(
			ctx,
			module,
			stack[0],
			api.DecodeU32(stack[1]),
			api.DecodeU32(stack[2]),
		))
	})
}

func (adapter *Adapter) takeTunnelConnectFunction() api.GoModuleFunction {
	return api.GoModuleFunc(func(ctx context.Context, module api.Module, stack []uint64) {
		stack[0] = api.EncodeI64(adapter.takeTunnelConnect(
			ctx,
			module,
			stack[0],
		))
	})
}

func (adapter *Adapter) startTunnelReceiveFunction() api.GoModuleFunction {
	return api.GoModuleFunc(func(ctx context.Context, module api.Module, stack []uint64) {
		stack[0] = api.EncodeI32(adapter.startTunnelReceive(
			ctx,
			module,
			stack[0],
			stack[1],
			api.DecodeU32(stack[2]),
		))
	})
}

func (adapter *Adapter) takeTunnelReceiveFunction() api.GoModuleFunction {
	return api.GoModuleFunc(func(ctx context.Context, module api.Module, stack []uint64) {
		stack[0] = api.EncodeI32(adapter.takeTunnelReceive(
			ctx,
			module,
			stack[0],
			api.DecodeU32(stack[1]),
			api.DecodeU32(stack[2]),
		))
	})
}

func (adapter *Adapter) startTunnelSendFunction() api.GoModuleFunction {
	return api.GoModuleFunc(func(ctx context.Context, module api.Module, stack []uint64) {
		stack[0] = api.EncodeI32(adapter.startTunnelSend(
			ctx,
			module,
			stack[0],
			stack[1],
			api.DecodeU32(stack[2]),
			api.DecodeU32(stack[3]),
		))
	})
}

func (adapter *Adapter) takeTunnelSendFunction() api.GoModuleFunction {
	return api.GoModuleFunc(func(ctx context.Context, module api.Module, stack []uint64) {
		stack[0] = api.EncodeI32(adapter.takeTunnelSend(
			ctx,
			module,
			stack[0],
		))
	})
}

func (adapter *Adapter) startTunnelConnect(
	_ context.Context,
	module api.Module,
	operation uint64,
	urlPointer uint32,
	urlLength uint32,
) int32 {
	if urlLength == 0 || urlLength > maxTunnelURLLen {
		return statusInvalid
	}
	encoded, ok := module.Memory().Read(urlPointer, urlLength)
	if !ok {
		return statusMemory
	}
	target, err := url.Parse(string(encoded))
	if err != nil {
		return statusInvalid
	}
	return operationStatus(adapter.reactor.StartTunnelConnect(operation, target))
}

func (adapter *Adapter) takeTunnelConnect(
	_ context.Context,
	_ api.Module,
	operation uint64,
) int64 {
	handle, err := adapter.reactor.TakeTunnelConnect(operation)
	if err == nil {
		return int64(handle)
	}
	switch {
	case errors.Is(err, reactor.ErrPending):
		return int64(statusPending)
	case errors.Is(err, reactor.ErrInvalid):
		return int64(statusInvalid)
	default:
		return int64(statusIOError)
	}
}

func (adapter *Adapter) startTunnelReceive(
	_ context.Context,
	_ api.Module,
	handle uint64,
	operation uint64,
	capacity uint32,
) int32 {
	return operationStatus(adapter.reactor.StartTunnelReceive(handle, operation, capacity))
}

func (adapter *Adapter) takeTunnelReceive(
	_ context.Context,
	module api.Module,
	operation uint64,
	destination uint32,
	capacity uint32,
) int32 {
	probe := destination == 0 && capacity == 0
	data, err := adapter.reactor.TakeTunnelReceive(operation, capacity, probe)
	if err != nil {
		return tunnelStatus(err)
	}
	if probe {
		return int32(len(data))
	}
	if uint32(len(data)) > capacity {
		return statusMemory
	}
	if len(data) > 0 && !module.Memory().Write(destination, data) {
		return statusMemory
	}
	return int32(len(data))
}

func (adapter *Adapter) startTunnelSend(
	_ context.Context,
	module api.Module,
	handle uint64,
	operation uint64,
	source uint32,
	length uint32,
) int32 {
	data, ok := module.Memory().Read(source, length)
	if !ok {
		return statusMemory
	}
	return operationStatus(adapter.reactor.StartTunnelSend(handle, operation, data))
}

func (adapter *Adapter) takeTunnelSend(
	_ context.Context,
	_ api.Module,
	operation uint64,
) int32 {
	if err := adapter.reactor.TakeTunnelSend(operation); err != nil {
		return tunnelStatus(err)
	}
	return 0
}

func tunnelStatus(err error) int32 {
	if errors.Is(err, reactor.ErrTunnelClosed) {
		return statusTunnelClosed
	}
	return operationStatus(err)
}
