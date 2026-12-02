use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=bridge/go.mod");
    println!("cargo:rerun-if-changed=bridge/go.sum");
    println!("cargo:rerun-if-changed=bridge/main.go");
    println!("cargo:rerun-if-changed=bridge/file_owner_unix.go");
    println!("cargo:rerun-if-changed=bridge/file_owner_windows.go");
    println!("cargo:rerun-if-changed=bridge/file_owner_unix_test.go");
    println!("cargo:rerun-if-changed=bridge/android_bridge.go");
    println!("cargo:rerun-if-changed=bridge/easytier_debug_android.go");
    println!("cargo:rerun-if-changed=bridge/easytier_debug_other.go");
    println!("cargo:rerun-if-changed=bridge/easytier_dns_android.go");
    println!("cargo:rerun-if-changed=bridge/easytier_dns_other.go");
    println!("cargo:rerun-if-changed=bridge/easytier_common.go");
    println!("cargo:rerun-if-changed=bridge/easytier_native.go");
    println!("cargo:rerun-if-changed=bridge/easytier_native.h");
    println!("cargo:rerun-if-changed=bridge/easytier_native_log.go");
    println!("cargo:rerun-if-changed=bridge/easytier_native_outbound.go");
    println!("cargo:rerun-if-changed=bridge/easytier_outbound.go");
    println!("cargo:rerun-if-changed=bridge/easytier_platform.go");
    println!("cargo:rerun-if-changed=bridge/easytier_ws_tunnel.go");
    println!("cargo:rerun-if-changed=bridge/third_party/easytier-go/go.mod");
    println!("cargo:rerun-if-changed=bridge/third_party/easytier-go/internal/artifact/easytier_core.wasm");
    println!(
        "cargo:rerun-if-changed=bridge/third_party/easytier-go/internal/artifact/provenance.go"
    );
    println!("cargo:rerun-if-changed=bridge/third_party/easytier-go/internal/hostabi/adapter.go");
    println!("cargo:rerun-if-changed=bridge/third_party/easytier-go/internal/hostabi/tunnel.go");
    println!("cargo:rerun-if-changed=bridge/third_party/easytier-go/internal/reactor/reactor.go");
    println!("cargo:rerun-if-changed=bridge/third_party/easytier-go/internal/reactor/factory.go");
    println!("cargo:rerun-if-changed=bridge/third_party/easytier-go/internal/reactor/tunnel.go");
    println!("cargo:rerun-if-changed=bridge/third_party/easytier-go/internal/host/host.go");
    println!("cargo:rerun-if-changed=bridge/third_party/easytier-go/platform/tunnel.go");
    println!("cargo:rerun-if-changed=bridge/third_party/easytier-go/platform/environment.go");
    println!("cargo:rerun-if-changed=bridge/unified_urltest.go");
    println!("cargo:rerun-if-env-changed=HTTP_PROXY");
    println!("cargo:rerun-if-env-changed=HTTPS_PROXY");
    println!("cargo:rerun-if-env-changed=ALL_PROXY");
    println!("cargo:rerun-if-env-changed=NO_PROXY");
    println!("cargo:rerun-if-env-changed=GOPROXY");
    println!("cargo:rerun-if-env-changed=KITTY_BUILD_PROXY");
    println!("cargo:rerun-if-env-changed=SINGBOX_GO");
    println!("cargo:rerun-if-env-changed=SINGBOX_CC");

    if env::var_os("CARGO_FEATURE_EMBEDDED_CORE").is_none() {
        return;
    }
    let target_os = env::var("CARGO_CFG_TARGET_OS").expect("missing Cargo target OS");
    if target_os == "wasm" {
        return;
    }
    if !matches!(
        target_os.as_str(),
        "android" | "macos" | "linux" | "windows"
    ) {
        panic!("embedded sing-box is not supported for target OS: {target_os}");
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("missing manifest dir"));
    let bridge_dir = manifest_dir.join("bridge");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("missing output dir"));
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let windows_msvc = target_os == "windows" && target_env == "msvc";
    let artifact = if target_os == "windows" && target_env == "gnu" {
        // The GNU linker used by x86_64-pc-windows-gnu does not discover
        // MSVC-style .lib files when Cargo links `static=kitty_singbox`.
        out_dir.join("libkitty_singbox.a")
    } else if windows_msvc {
        // Go's Windows c-archive contains GNU unwind metadata that link.exe
        // cannot consume. Keep the Go runtime behind a stable C DLL boundary.
        out_dir.join("kitty_singbox.dll")
    } else if target_os == "android" {
        out_dir.join("libkitty_singbox.so")
    } else {
        out_dir.join("libkitty_singbox.a")
    };
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").expect("missing Cargo target arch");
    let go_arch = match target_arch.as_str() {
        "aarch64" => "arm64",
        "arm" => "arm",
        "x86_64" => "amd64",
        "x86" => "386",
        other => panic!("unsupported embedded sing-box architecture: {other}"),
    };
    let go_os = match target_os.as_str() {
        "android" => "android",
        "macos" => "darwin",
        "windows" => "windows",
        "linux" => "linux",
        _ => unreachable!(),
    };

    let go = go_executable();
    let mut command = Command::new(&go);
    command
        .current_dir(&bridge_dir)
        .env("GOOS", go_os)
        .env("GOARCH", go_arch);

    if let Some(compiler) = env::var_os("SINGBOX_CC") {
        command.env("CC", compiler);
    }

    if target_os == "android" {
        command
            .env("CGO_ENABLED", "1")
            .env("CC", android_clang(&target_arch));
        if target_arch == "arm" {
            command.env("GOARM", "7");
        }
        // Android carries the native EasyTier core (P2P, listeners, real
        // sockets); the wasm guest stays the default everywhere else until
        // it is retired. The static library is prebuilt per ABI by
        // scripts/build-easytier-native.sh and committed under
        // bridge/native/prebuilt so APK builds need no extra toolchain.
        let abi = match target_arch.as_str() {
            "aarch64" => "arm64-v8a",
            "arm" => "armeabi-v7a",
            other => panic!(
                "native EasyTier has no prebuilt library for {other}; \
                            build it with scripts/build-easytier-native.sh"
            ),
        };
        let easytier_dir = bridge_dir.join("native").join("prebuilt").join(abi);
        let easytier_lib = easytier_dir.join("libkitty_easytier_ffi.a");
        if !easytier_lib.is_file() {
            panic!(
                "missing {} — run scripts/build-easytier-native.sh {abi}",
                easytier_lib.display()
            );
        }
        println!("cargo:rerun-if-changed={}", easytier_lib.display());
        let mut ldflags = format!("-L{}", easytier_dir.display());
        if let Some(existing) = env::var_os("CGO_LDFLAGS") {
            ldflags = format!("{} {}", existing.to_string_lossy(), ldflags);
        }
        command.env("CGO_LDFLAGS", ldflags);
    }

    // Which proxy to reach the Go module mirror is a developer/network concern,
    // so no address is baked into the build. Export `HTTP_PROXY`,
    // `HTTPS_PROXY`, and `ALL_PROXY` as usual, or set `KITTY_BUILD_PROXY` once
    // to apply a single proxy to all three when they are unset.
    if let Some(proxy) = env::var_os("KITTY_BUILD_PROXY") {
        for variable in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
            if env::var_os(variable).is_none() {
                command.env(variable, &proxy);
            }
        }
    }
    if env::var_os("GOPROXY").is_none() {
        command.env("GOPROXY", "https://proxy.golang.org,direct");
    }
    if target_os == "macos" && env::var_os("MACOSX_DEPLOYMENT_TARGET").is_none() {
        command.env("MACOSX_DEPLOYMENT_TARGET", "11.0");
    }

    let build_mode = if target_os == "android" || windows_msvc {
        "c-shared"
    } else {
        "c-archive"
    };
    let mut go_tags =
        "with_dhcp,with_gvisor,with_quic,with_wireguard,with_utls,with_clash_api,badlinkname,tfogo_checklinkname0"
            .to_string();
    if target_os == "android" {
        go_tags.push_str(",easytier_native");
    }
    let status = command
        .args([
            "build",
            "-buildmode",
            build_mode,
            "-tags",
        ])
        .arg(&go_tags)
        .args([
            "-ldflags",
            // `-s -w` drop the symbol table and the DWARF, on every target. On
            // the arm64 Android library those sections were 16,710,716 of the
            // 55,982,528 bytes the APK carried — 29.7% of the largest file in
            // it, and nothing the core reads at run time. A Go panic's stack
            // comes from the pclntab, which `-w` leaves alone, so a crash still
            // reports where it was; `scripts/build-android.sh` checks the
            // sections stay gone. sing-box builds its own binary the same way —
            // line 10 of sagernet/sing-box@v1.13.14/Makefile.
            "-checklinkname=0 -s -w -X internal/godebug.defaultGODEBUG=multipathtcp=0 -X github.com/sagernet/sing-box/constant.Version=kitty-pro-embedded/1.13.14",
            "-o",
        ])
        .arg(&artifact)
        .arg(".")
        .status()
        .expect("Go 1.24.x is required to build the embedded sing-box core");
    if !status.success() {
        panic!("failed to build the embedded sing-box core");
    }

    if windows_msvc {
        println!(
            "cargo:rustc-env=KITTY_SINGBOX_BUILD_DLL={}",
            artifact.display()
        );
    } else {
        println!("cargo:rustc-link-search=native={}", out_dir.display());
    }
    if target_os == "android" {
        println!("cargo:rustc-link-lib=dylib=kitty_singbox");
    } else if !windows_msvc {
        println!("cargo:rustc-link-lib=static=kitty_singbox");
    }
    if target_os == "macos" {
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
        println!("cargo:rustc-link-lib=framework=Security");
        println!("cargo:rustc-link-lib=framework=SystemConfiguration");
        println!("cargo:rustc-link-lib=resolv");
    }
    if target_os == "linux" {
        println!("cargo:rustc-link-lib=dl");
        println!("cargo:rustc-link-lib=pthread");
        println!("cargo:rustc-link-lib=resolv");
    }
    if target_os == "android" {
        println!("cargo:rustc-link-lib=android");
        println!("cargo:rustc-link-lib=log");
    }
}

fn android_clang(target_arch: &str) -> PathBuf {
    let target = match target_arch {
        "aarch64" => "aarch64-linux-android",
        "arm" => "armv7a-linux-androideabi",
        "x86_64" => "x86_64-linux-android",
        "x86" => "i686-linux-android",
        other => panic!("unsupported Android architecture: {other}"),
    };
    let target_key = target.replace('-', "_");
    for variable in [
        format!("CC_{target_key}"),
        format!(
            "CARGO_TARGET_{}_LINKER",
            target.to_ascii_uppercase().replace('-', "_")
        ),
    ] {
        if let Some(path) = env::var_os(&variable) {
            return PathBuf::from(path);
        }
    }

    // Homebrew's NDK keg only exists on macOS. Spelled as a value rather than
    // `.or_else(|| ...)` because clippy 1.97 rejects a lazy closure whose body
    // is a plain cfg-selected constant.
    #[cfg(target_os = "macos")]
    let default_ndk_root = Some(PathBuf::from("/opt/homebrew/share/android-ndk"));
    #[cfg(not(target_os = "macos"))]
    let default_ndk_root: Option<PathBuf> = None;

    let ndk_root = [
        "ANDROID_NDK_HOME",
        "ANDROID_NDK_ROOT",
        "NDK_HOME",
        "DX_ANDROID_NDK_HOME",
    ]
    .into_iter()
    .find_map(|variable| env::var_os(variable).map(PathBuf::from))
    .or(default_ndk_root)
    .expect("set ANDROID_NDK_HOME to build the embedded Android sing-box core");
    let host_tag = if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            "darwin-arm64"
        } else {
            "darwin-x86_64"
        }
    } else if cfg!(target_os = "linux") {
        "linux-x86_64"
    } else {
        panic!("set a target-specific C compiler when building Android from this host")
    };
    let api_level = env::var("ANDROID_NATIVE_API_LEVEL").unwrap_or_else(|_| "24".to_string());
    let compiler = ndk_root
        .join("toolchains")
        .join("llvm")
        .join("prebuilt")
        .join(host_tag)
        .join("bin")
        .join(format!("{target}{api_level}-clang"));
    if compiler.is_file() {
        return compiler;
    }

    #[cfg(target_os = "macos")]
    {
        let rosetta_compiler = ndk_root
            .join("toolchains")
            .join("llvm")
            .join("prebuilt")
            .join("darwin-x86_64")
            .join("bin")
            .join(format!("{target}{api_level}-clang"));
        if rosetta_compiler.is_file() {
            return rosetta_compiler;
        }
    }

    panic!("Android NDK compiler was not found: {}", compiler.display());
}

fn go_executable() -> PathBuf {
    if let Some(path) = env::var_os("SINGBOX_GO") {
        return PathBuf::from(path);
    }

    // sing-box 1.13 currently targets Go 1.24. Later Go releases can reject
    // its TLS linkname bridge, so use Homebrew's keg-only Go 1.24 when present.
    #[cfg(target_os = "macos")]
    {
        let homebrew_go = PathBuf::from("/opt/homebrew/opt/go@1.24/bin/go");
        if homebrew_go.is_file() {
            return homebrew_go;
        }
    }

    PathBuf::from("go")
}
