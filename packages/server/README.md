# kitty-server

The web control surface: this process runs the proxy, and a browser page drives it.

A browser cannot load a Go archive or raise a TUN interface, so `api` compiled to
WebAssembly can parse a profile and nothing else — every backend function is a stub
under `wasm32`. This binary is where those functions actually run.

```sh
cargo run -p kitty-server -- --port 7897
KITTY_WEB_DIR=/tmp/site ./target/debug/kitty-pro-web-server --daemon
./kitty-pro-web-server --system-proxy
```

`KITTY_WEB_DIR` is the development escape hatch. A release build has no site
beside it: the release job packages the page first and then builds this crate
with `KITTY_WEB_EMBED_DIR` pointing at it, so `build.rs` turns every file into an
`include_bytes!` table. The resulting executable is the whole web product.

`--system-proxy` is for the headless launch: it reads the saved profile, starts
the core in mixed-proxy mode if it is not already running, waits for the core to
report running, then points the operating system's proxy at it. A profile with
TUN enabled is refused because a service launch has nobody to answer the
privileged authorization prompt; a failure is logged and leaves the HTTP page
usable for repair. Under `--daemon`, readiness means the listener is up — this
startup work continues in the child and is reported in its log.
SIGTERM is a normal stop: the listener drains, then the managed system proxy is
disabled and the core is stopped, so `kill <PID>` does not leave a dead proxy.

## Layout

| File | What |
| --- | --- |
| `routes.rs` | The 32 endpoints, and the wire format both halves must agree on |
| `guard.rs` | Session token, `Host`/`Origin`/`Sec-Fetch-Site` checks. Ported verbatim |
| `cli.rs` | `--port`/`--daemon`/`--allow-lan`/`--system-proxy`, and the listener address |
| `boot.rs` | `--system-proxy`: profile to connection request, then core and OS proxy |
| `site.rs` | The embedded site, its compression negotiation, and the directory fallback |
| `build.rs` | Turns `KITTY_WEB_EMBED_DIR` into the embedded file table |
| `main.rs` | Process start, the TUN helper, listener, router, shutdown |

`guard.rs` and `cli.rs` came out of the deleted `packages/web` unchanged apart from
module paths, and they carry their own 27 tests — 19 from the old `main.rs`, 8 from
the old `cli.rs`. Treat edits there as security
changes, not refactors: the exact-host matching, the strict same-origin comparison
and the constant-time token compare each close a hole an earlier revision had, and
the reason is in the comment above the line that fixes it.

## Wire format

`POST` bodies are one JSON object keyed by parameter name. A reply is the `Ok`
value directly, or `{"error":{"code":"E1002","message":"…"}}` with the status taken
from `ApiErrorCode::http_status`. `Ok(())` is the JSON literal `null`, never an
empty body — an empty body is not valid JSON and would fail every client that parses
unconditionally.

## Two things that are easy to get wrong

**Same origin is load-bearing.** The guard rejects a request whose `Origin` does not
equal its `Host`, so the site must be served by this process. Adding a `CorsLayer`
to let a page on another port call the API would not be a configuration change; it
would remove the defence the guard is the second half of.

**The router's fallback is ServeDir's own.** `Router::fallback_service(assets)`
followed by `Router::fallback(shell)` silently discards `assets` — both assign
`catch_all_fallback`, and the later call wins. `a_real_asset_is_served_from_disk…`
is the test that would notice, and it is the only one: every other response still
looks correct when the asset server stops running.

The embedded site has its own `an_embedded_site_answers_the_shell_and_its_assets…`
test, so the release shape is exercised without depending on a packaged directory
in the test environment.
