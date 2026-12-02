# Kitty fork of easytier-go

Base: `github.com/easytier/easytier/easytier-go v0.0.0-20261129143443-dbd665d247bf`
(upstream EasyTier commit `99db92a3aeb3109efe1ace5a4a3e2a1bf3840ed7` for the
embedded core schema; the module cache copy shipped a core built from
`5f1eaa7c` with the same proto schema).

## Why this fork exists

The published module cannot reach `wss://` peers. Its embedded core was built
without `wasm-host-tunnel-outbound`, so the guest has no
`start_tunnel_connect` import and manual `wss://` connectors fail with
`unsupported client protocol upgrader: wss`. The Go host also never implemented
the tunnel side of the WASI ABI.

## Changes

- `platform`: new `TunnelConnector` / `MessageTunnel` interfaces and a
  `Services.Tunnels` field.
- `internal/reactor`: message-preserving tunnel operations
  (`StartTunnelConnect`, `TakeTunnelConnect`, `StartTunnelReceive`,
  `TakeTunnelReceive`, `StartTunnelSend`, `TakeTunnelSend`), tunnel handle
  lifecycle in `CloseHandle` / `Close` / `CancelOperation`, and a nil-guard on
  the cancel read-task launch.
  `TakeTunnelReceive` honours the guest's two-phase contract: a call with a
  null destination and zero capacity is a length probe that must not consume
  the queued message; only the follow-up copy call does. The first
  implementation consumed on the probe and every handshake failed with -4.
- `internal/hostabi`: exports the six `*_tunnel_*` imports the core declares
  under `wasm-host-tunnel-outbound`, mapping `ErrTunnelClosed` to the guest's
  `HOST_TUNNEL_CLOSED` (-10).
- `internal/artifact/easytier_core.wasm`: rebuilt from upstream
  `99db92a3aeb3109efe1ace5a4a3e2a1bf3840ed7` with
  `management,proxy-smoltcp-stack,wasi-crypto-offload,aes-gcm,tcp-hole-punch,wasm-host-tunnel-outbound`
  and `--no-default-features`. `wasi-crypto-offload` was detached from
  `ring-crypto` in that checkout's `easytier-core/Cargo.toml` so ring's C
  shims never enter the wasm32-wasip1 build (the Go host cannot provide
  `env.ring_core_*` imports); AES-GCM falls back to the pure-Rust `aes-gcm`
  crate, which the host AEAD offload normally supersedes anyway.
- Trimmed `examples/`, `cmd/`, `tests/`, and docs that only serve upstream
  development; kept `testdata/` for the ABI conformance tests.

## Rebuilding the core

```sh
git clone https://github.com/EasyTier/easytier.git
cd easytier && git checkout 99db92a3aeb3109efe1ace5a4a3e2a1bf3840ed7
# detach wasi-crypto-offload from ring-crypto (see above)
sed -i.bak 's/^wasi-crypto-offload = \["ring-crypto"\]/wasi-crypto-offload = []/' easytier-core/Cargo.toml
# add wasm-host-tunnel-outbound to core_features and --no-default-features to the cargo build
./script/build-wasi-core.sh
cp target/wasm32-wasip1/release/easytier_core_go_host.wasm \
   <kitty>/packages/singbox/bridge/third_party/easytier-go/internal/artifact/easytier_core.wasm
```

Update both `internal/artifact/provenance.go` (Commit + SHA256) and
`proto/provenance.go` (EasyTierCommit) afterwards; `internal/host.New`
refuses to start when they disagree.
