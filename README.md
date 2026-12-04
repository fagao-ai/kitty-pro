# Kitty Pro

Kitty Pro is a native proxy client: an [NSH](https://nsh.dev) app in Rust,
with a shared subscription and configuration layer. The native core is a
statically linked sing-box Go archive exposed through the `singbox` Rust crate;
the application does not discover, start, or require a `sing-box` executable at
runtime.

The desktop app is one process: interface, backend and core, with no server and
no HTTP hop. The interface is `packages/nsh-app`. (The optional EasyTier
integration runs its upstream core's WebAssembly module in-process through
wazero; that is a library embedded in the binary, not a browser runtime.)

A browser can drive the same core instead. A page cannot load a Go archive or
raise a TUN interface, so that build is two halves: `packages/server` is a native
process that owns the proxy and answers `/api/*`, and it serves the NSH site next
to the API. See [Run as a web control surface](#run-as-a-web-control-surface).

The Dioxus shells that used to sit here (`packages/ui`, `web`, `desktop`,
`mobile`) have been deleted.

## Supported subscription inputs

- Base64 and unpadded Base64 share-link subscriptions
- Clash YAML `proxies` subscriptions
- Hysteria2, VMess, VLESS, Trojan, Shadowsocks, HTTP/HTTPS proxy, and SOCKS5 nodes

HTTP and SOCKS upstream proxies can be imported as a single-node source. Use
the actual upstream protocol in the URL. For a corporate endpoint that exposes
SOCKS5, prefer `socks5://`; Kitty Pro's local mixed inbound still accepts HTTP,
HTTPS, and SOCKS5 clients. Add a fragment to give the node a useful display
name:

```text
socks5://198.51.100.20:11080#Company
http://proxy.example.com:8080#HTTP
https://user:password@proxy.example.com:8443#Secure
```

Select the upstream node and use Rule mode to route matching traffic either to
the selected proxy, directly, or to the block outbound. System proxy mode
covers proxy-aware desktop applications. Android VpnService captures system
traffic; desktop TUN additionally requires the platform's network privileges.
Literal IP proxy endpoints are excluded from desktop TUN routes to prevent the
upstream connection from looping back into the tunnel.

### EasyTier overlay

Settings has an **EasyTier 组网** card for joining an EasyTier network without
starting a second VPN. This matters on Android, which permits only one active
`VpnService`: if EasyTier raises its own tunnel, Android revokes Kitty Pro's
tunnel and the proxy stops working. Kitty therefore keeps the only VPN and runs
EasyTier inside the embedded core as a sing-box `easytier` outbound.

- The outbound accepts an IPv4 overlay address or `dhcp = true`, the network
  name and secret, a hostname, and one or more peers.
- **Android runs EasyTier's native Rust core** (`easytier-ffi`, vendored
  under `packages/singbox/bridge/native`), not the wasm guest: full
  connectivity mode with wildcard TCP/UDP listeners, STUN and hole punching,
  so peers on the same LAN connect directly (P2P) and can dial in. The
  prebuilt static libraries live in `native/prebuilt/<abi>/`;
  `scripts/build-easytier-native.sh` rebuilds them. Desktop builds keep the
  wasm engine below until it is retired.
- Only the configured overlay CIDRs are routed into EasyTier; everything else
  still follows the normal proxy rules. An empty route list uses the network
  prefix of the configured IPv4 address.
- Literal peer IPs are excluded from the TUN routes, so the control connection
  cannot loop back into Kitty's own tunnel. EasyTier's TCP and UDP control
  sockets and its hostname DNS queries all use sing-box's dialer for the same
  reason. (The native core opens its own sockets; the VPN process is excluded
  from its own tunnel with `addDisallowedApplication`, which keeps them on
  the physical network too.)
- On the wasm engine, `ws://` and `wss://` peers work through a host-owned WebSocket tunnel. The
  published `easytier-go` module cannot reach them — its embedded core is
  built without the host-tunnel ABI — so the bridge vendors a fork under
  `packages/singbox/bridge/third_party/easytier-go` that rebuilds the core
  with `wasm-host-tunnel-outbound` and implements the six tunnel imports.
  See `KITTY_FORK.md` there for the exact provenance and rebuild recipe. The
  native core speaks `wss://` itself.
- A proxy node whose own server is a literal IP inside those CIDRs, or a
  `*.et.net` name, gets `detour: easyTier`. That is what lets a company SOCKS5
  at an overlay address be the exit while EasyTier supplies the path to it;
  nodes outside the overlay keep dialing over the physical network.
- `*.et.net` MagicDNS destinations are matched after protocol sniffing and
  resolve through the TUN DNS path. When TUN is off, use a literal overlay IP;
  the overlay data plane is IPv4-only and has no IPv6 EasyTier route.
- EasyTier settings, including the network secret and state directory, stay in
  the local profile and are not included in cloud sync.

The `easytier-go` dependency and the embedded EasyTier WebAssembly module are
LGPL-3.0; the module adds roughly 6 MB to the binary. Release notices and the
distribution's license inventory must carry that dependency before shipping.
The vendored native EasyTier workspace is LGPL-3.0 as well and adds roughly
20 MB per Android ABI; the same inventory duty applies.

### IPv6 behavior

Domains routed DIRECT (geosite-cn plus custom direct rules) are answered
IPv4-only, so applications never receive AAAA records for them. This avoids
the classic failure where WeChat and other Tencent apps prefer IPv6 for media
uploads and get stuck when the host has no real IPv6 connectivity (text
traffic over IPv4 keeps working while image uploads fail). Clients with
built-in IPv6 server lists (WeChat's Tencent endpoints) still attempt IPv6
connections; those fail immediately with `no route to host` and fall back to
IPv4.

Proxied domains keep the fake-ip IPv6 range (`fc00::/18`), but the client
only ever talks to a fake address that the TUN restores to the original
domain before dialing through the proxy tunnel, so no real IPv6 packets leave
the host on the proxied path either. IPv6-only destinations remain reachable
because the remote proxy server performs the IPv6 dial.

`proxy-core` owns parsing and sing-box JSON generation, so the interface and
the engine work from the same Rust types and configuration logic.

## Go toolchain

sing-box `1.13.14` requires Go 1.24 and currently does not link with Go 1.26.
On macOS the build script automatically selects Homebrew's keg-only
`go@1.24`; a different toolchain can be supplied with `SINGBOX_GO`.

```sh
HTTP_PROXY=http://proxy.example.com:11080 \
HTTPS_PROXY=http://proxy.example.com:11080 \
ALL_PROXY=http://proxy.example.com:11080 \
brew install go@1.24
```

The build never assumes a proxy. Set `HTTP_PROXY`, `HTTPS_PROXY`, and
`ALL_PROXY` as usual, or export `KITTY_BUILD_PROXY=http://host:port` to apply
one proxy to the Go build when those three are unset.

## Run locally

From the repository root:

```sh
cargo run -p kitty-pro --features desktop   # a real window
nsh run                                        # hot reload, every target (needs the nsh CLI)
cargo test -p kitty-pro                    # the screens, headless under NSH's engine
```

`desktop` is a Cargo feature because the Linux host needs GTK 4.14 and
GStreamer development packages. The quality gate runs `cargo check --workspace`
without them, so it stays green on a plain runner; the release workflow's Linux
job installs what the shipped binary actually links.

The app links and calls the same `singbox` Rust API in its own process.

## Run as a web control surface

A browser cannot load a Go archive or raise a TUN interface, so the web build is
two halves: a native process that owns the proxy and answers `/api/*`, and the
NSH site served next to it from the same listener. Serving both from one port is
required, not a preference — the request guard rejects any call whose `Origin`
does not equal its `Host`.

```sh
# 1. the interface
bash scripts/build-web.sh -o /tmp/kitty-web

# 2. the process that runs the proxy, pointed at the site just built
KITTY_WEB_DIR="/tmp/kitty-web/Kitty Pro" ./target/debug/kitty-pro-web-server
# → Kitty Pro 控制面: http://127.0.0.1:7897
```

`--port`, `--daemon`, `--log-file` and `--allow-lan` behave as the deleted Dioxus
web server had them: binding a non-loopback address needs `--allow-lan` (or
`KITTY_PRO_ALLOW_LAN=1`), and hostnames beyond IP-literal access need
`KITTY_PRO_ALLOWED_HOSTS` as an exact-match list. The session cookie is generated
per process, so restarting the server signs out every page; a page that is still
open renews the cookie and retries once, rather than needing a manual reload.
Behind a reverse proxy, preserve the incoming `Host` header and list the public
hostname in `KITTY_PRO_ALLOWED_HOSTS`, or `/api/*` will answer 403.

The page reaches this process through `packages/nsh-app/src/backend.rs`: one table
of endpoints with two arms, so a native build calls `api` directly and a browser
build posts to `/api/*`. No screen knows which side it is on — the signatures,
including the error type, are the same on both.

`scripts/e2e-web.sh` proves it in a real browser rather than only by unit test:
it packages the site, starts a server on a scratch `KITTY_PROFILE_DIR`, drives
Chrome over the DevTools protocol (Node's own `WebSocket`, so nothing to
install), and fails unless the overview shows the server's own answers — the
core's `EMBEDDED · 1.13.14`, this machine's actual system-proxy setting — unless
a write made inside the page round-trips through `POST /api/profile` with the
session cookie attached, and unless the resulting `profile.json` on disk holds
what the page saved. No console errors.

## Run on a phone

```sh
scripts/build-android.sh   # → dist/android/Kitty-Pro-arm64-v8a-armeabi-v7a-<version>.apk
```

The ABIs are in the file name because that is all the in-app update check has to
go on: it reads the CPU groups out of the asset name and declines one whose
groups do not include the device's.

To install a test build beside the release app instead of replacing it:

```sh
scripts/build-android.sh --coexist
# → dist/android/Kitty-Pro-test-arm64-v8a-armeabi-v7a-<version>.apk
```

It packages the same code as `com.kitty.pro.test` with the label
`Kitty Pro 测试`. Android identifies an app by package name, so a debug-signed
test APK no longer collides with the release-signed `com.kitty.pro`
(`INSTALL_FAILED_UPDATE_INCOMPATIBLE`). The Kotlin classes and JNI symbols stay
in `com.kitty.pro`; only the manifest package, the NSH app id and the label
change, and the two packages keep separate data directories.

The phone runs the whole proxy on the device, in one process, the same as the
desktop: no server, no `/api/*`, no `backend.rs` HTTP. It reaches the core
through Android's `VpnService` rather than through a TUN device or the system
proxy, so the overview's 系统代理 switch is parked with the reason
(`Android 由 VPN 接管，无需系统代理`) instead of offering a setting the platform
has no way to honour.

The script wraps `nsh package --target android` rather than replacing it: NSH
builds this crate into `libnsh.so` and assembles a signed APK with `aapt2` and
`apksigner`, no Gradle. What it adds is the `VpnService` NSH's manifest template
cannot declare, the Go core (`libkitty_singbox.so`, which `libnsh.so` needs and
which `nsh package` does not copy), and NSH's asset tree and generated
`app.json`, which `aapt2`'s output does not carry. See
`packages/nsh-app/README.md` for what was verified on an emulator and what was
not.

Needs the Android SDK, an NDK, a JDK 17+, Rust's android targets, and a Kotlin
compiler; the script names the `sdkmanager` packages when one is missing.

On desktop systems, enabling TUN performs configuration validation and asks
for network privileges immediately. Starting the core then reuses that
authorized helper instead of prompting a second time. The GUI itself remains
unprivileged:

- Windows starts a separate elevated core through the standard UAC prompt.
- Linux starts a separate root core through `pkexec`; a working polkit agent
  and `/dev/net/tun` are required.
- macOS keeps using its separately authorized helper and session-scoped DNS.

The helper accepts commands only through a random local session and holds a
lifecycle lease from the GUI. Closing Kitty Pro releases the lease, stops the
embedded core, and removes TUN routes even if the normal shutdown request
cannot complete. AppImage/portable builds do not install a persistent root
service; Linux desktops without polkit should install the distribution's
polkit package and agent before using TUN.

## Remote rule and subscription sync

The Settings page can synchronize custom rules and subscriptions, including
their last parsed nodes, through WebDAV or an S3-compatible object store. TUN,
system proxy, LAN exposure, appearance settings, and EasyTier network settings
remain device-local.

- WebDAV accepts an HTTP/HTTPS base URL, optional Basic Auth credentials, and
  creates missing collections in the configured remote path.
- S3 uses AWS Signature Version 4. Leave the endpoint empty for AWS S3; custom
  MinIO, R2, NAS, and other compatible endpoints use path-style object URLs.
- Each provider keeps its own address field, so switching between WebDAV and S3
  never reuses or overwrites the address saved for the other provider.
- Normal uploads use the remote ETag with conditional writes, so another
  device cannot overwrite the object between the version check and upload.
  Changing the provider, endpoint, bucket/account, or object path resets the
  local sync baseline. Stores that do not expose ETags require the separate,
  two-step confirmed remote overwrite action.
- Downloads persist the merged local profile before advancing the remote
  revision. The UI provides a separate two-step confirmation before replacing
  local rules and subscriptions.

Remote snapshots contain subscription URLs and proxy credentials. Use a
trusted server and HTTPS. Storage credentials stay in Kitty Pro's private
local `sync.json` and are never included in the remote snapshot.

## GitHub Actions packages

The `Build release packages` workflow publishes three channels, all from the one
NSH crate, each with a `.sha256` sidecar:

- **Desktop**, built on that operating system's own runner:
  `Kitty-Pro-<version>-macos-aarch64.dmg` and
  `Kitty-Pro-<version>-macos-aarch64.zip` — the same ad hoc signed `Kitty Pro.app`,
  in a drag-to-Applications image for a person and a zip for a script — plus the
  updater's `Kitty-Pro-<version>-macos-aarch64.tar.gz`,
  `Kitty-Pro-<version>-windows-x86_64.zip`, its `.msi`, and
  `Kitty-Pro-<version>-linux-x86_64.tar.gz`. The version in every desktop name is
  what `nsh update-manifest` reads when it writes `latest.json`. The macOS tar is
  the in-app update archive; the zip is written without resource forks so
  `unzip` also leaves a valid signature. The dmg comes from
  `scripts/build-dmg.sh`, which mounts what it wrote and verifies the bundle's
  signature inside it before the release sees it. The MSI installs the same
  updater metadata as the portable zip under `nsh/`, plus a marker file that
  tells the app Windows owns the installation. The manifest keeps
  `windows-x86_64` for the portable ZIP and adds `windows-x86_64-msi` for the MSI;
  each installation selects the matching entry.
- **Android**: `Kitty-Pro-arm64-v8a-armeabi-v7a-<version>.apk`, one archive
  carrying both ARM ABIs, built by `scripts/build-android.sh` and signed with the
  release keystore in the repository's `ANDROID_KEYSTORE_*` secrets. The release
  workflow adds it to `latest.json` under the `android` key, which is what
  `nsh_updater::platform()` asks for on a phone, so the in-app updater can
  download it even though `nsh update-manifest` only sees the desktop archives.
- **Web server**: `Kitty-Pro-web-linux-x86_64.tar.gz` and
  `Kitty-Pro-web-macos-aarch64.tar.gz`, each holding the browser page beside the
  native process that runs the core for it — a browser cannot load a Go archive,
  so the two halves ship together and are built on the machine that runs them.
  Each archive stamps the page version beside its static assets. When a newer
  site is deployed beside an already-running server, open pages can detect it and
  reload the browser assets; this does not replace or upgrade the server process.

Run the workflow manually from the repository's **Actions** page, or push a tag
such as `v1.0.14`; a `v*` tag also creates the GitHub Release and attaches the
archives. A manual run is not a release, so it has to be given a `test_version`
rather than inheriting the newest published one: an unsigned throwaway that
reports a real version tells its installer there is nothing to update, forever.

Every asset name is load-bearing. `proxy_core::update` chooses the one package a
device may install out of the file name alone — its channel, its operating system,
and the CPU groups it lists — so a name that drops a token silently stops that
platform being updatable. Where a platform publishes two, it prefers an installer
to an archive, which is why a Mac is sent the dmg while `latest.json` names the
macOS tar for in-app installation.
`the_published_asset_set_answers_every_platform` in
`packages/proxy-core/src/update.rs` pins the whole set against that matcher; an
edit to a name in the workflow is an edit to that test.

iOS has no build, for the reason recorded in `packages/nsh-app/README.md`.

The macOS app is ad hoc signed and the Windows and Linux builds are unsigned.
Apple notarization and Windows Authenticode signing require developer
certificates and should be added before public distribution.

## Checking for updates

The Settings page asks GitHub for the newest release of the repository and
compares it against the running shell's package version. Checks run at startup
and at most once a day, remembered in `<data dir>/update.json` beside
`profile.json`, and can be switched off; the button on the card ignores the
throttle.

`bash scripts/build-web.sh` packages the Web page and writes its version marker;
CI and local builds use the same command. The Web page checks that marker at
startup and every five minutes while automatic checks are enabled. If a newer
site has been deployed to the server, the card announces it and offers **刷新到新版**.
Reloading fetches the deployed HTML and hashed assets again; proxy settings and
other server-side data remain on the server. A browser cannot replace the Web
server executable, so updating that process still requires deploying the new
server package separately.

An absent or invalid page version marker is reported as an unknown version;
the server never substitutes its own binary version for the page's version.
`scripts/e2e-web.sh --site OLD_OUTPUT --upgrade-site NEW_OUTPUT` tests two real
versioned Web builds: it deploys the newer assets while the old page stays open,
then checks the refresh action, the new running page version and Wasm asset,
the cleared update prompt, and the preserved server profile.

On a packaged desktop app or a published Android APK the card can download and
install the release. The step does not read the GitHub API response: it reads the
`latest.json` that `nsh update-manifest` publishes beside the archives, verifies
the selected package's declared size and SHA-256, and then either lets NSH's
installer replace the app directory, launches the MSI for an installer-owned
Windows install, or hands the APK to Android's package installer. Android asks
the user to allow "install unknown apps" the first time; after that the system
installer performs the upgrade over the existing package and keeps its data. A
downloaded APK is cached by SHA-256 and rechecked before reuse, including after
the permission detour. Startup and download checks remove updater-owned files
older than 24 hours while retaining the selected package during a download retry.
A development run still ends at the release page, as does an old portable install
in a directory the user cannot write and 1.0.19, whose bundle predates the
updater config. The 1.0.19 binary itself has no install code either: moving to
the first release with this feature is one manual download. The Web browser can
reload newer page assets as described above, but it cannot install the server
binary.

The release page remains where the `.sha256` files published next to every
asset stay useful, and it is the fallback whenever the self-updater declines.

Which asset belongs to which install is decided from the file names the release
workflow produces, so a renamed package breaks the match and shows up in the
ignored live test rather than as a silent wrong download:

```sh
cargo test -p api --lib live_release -- --ignored
```

Anything the check cannot classify - a malformed tag, an asset that names no
operating system, a CPU with no published build - is reported as "nothing to
install", never as an invitation to fetch a binary that cannot run. The card
shows the target it matched against (`桌面版 · macos · aarch64`) so "no package
for you" is a specific answer.

A check the user did not start only ever announces a release worth installing.
Failure belongs to the card, which reads "检查失败" with the reason, and to the
manual button's toast; a startup check that cannot reach GitHub stays quiet,
because a red banner over an app the user is busy opening, on every launch, is
nagging about a fault that is already written on the card.

A fork checks its own releases by building with
`KITTY_UPDATE_REPO=acme/kitty-pro`, which stops it from prompting users to
install someone else's binaries.

## Verification

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo test -p singbox --features embedded-core
cargo check -p api -p proxy-core -p kitty-pro --target wasm32-unknown-unknown
```

The embedded-core test starts a VLESS configuration through the static bridge
and proves that no external executable is required.

Layout and dialog behaviour are covered by the crate's own headless tests,
which run the real NSH engine:

```sh
cargo test -p kitty-pro
```

`nsh test` does the same from the app's directory and adds NSH's own build
diagnostics.

The last check is the one no host build covers: `kitty-pro` splits into two
arms per backend call, and only the wasm target compiles the browser's. Deleting
the Dioxus server-function macro once broke exactly that while every other gate
stayed green.

```sh
scripts/e2e-web.sh      # a real Chrome drives a real server, on a scratch profile
```

The screens themselves are compiled native views, so there is no page for a suite
to drive — what this covers is the transport between the wasm build and
`packages/server`. Android's equivalent is `scripts/build-android.sh`, which
produces an installable APK; what was checked on an emulator, and what was not,
is in `packages/nsh-app/README.md`.

## Platform boundary

The native C archive bridge is validated on macOS and is structured for Linux
and Windows targets. Android passes its `VpnService` TUN descriptor through a
thin `experimental/libbox` platform layer. iOS still requires the equivalent
NetworkExtension integration. This is a platform integration requirement, not
a second proxy implementation; parsing, configuration, and the Rust lifecycle
facade remain shared.
