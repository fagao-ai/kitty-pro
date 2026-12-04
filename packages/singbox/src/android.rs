//! Android `VpnService` bridge for the embedded sing-box core.

use crate::{ffi, CoreError, CoreState, CoreStatus, LogBatch, ProbeResult, TrafficStats};
use jni::{
    objects::{JClass, JObject, JString, JValue},
    sys::{jint, jstring},
    JNIEnv, JavaVM,
};
use std::{ffi::c_char, path::PathBuf, ptr};

const BRIDGE_CLASS: &str = "com.kitty.pro.KittyVpnBridge";
const DNS_BRIDGE_CLASS: &str = "com.kitty.pro.AndroidDnsBridge";
const UPDATE_BRIDGE_CLASS: &str = "com.kitty.pro.KittyUpdateBridge";

/// The largest updater config asset this reads. It is a few hundred bytes of
/// JSON; the cap only stops a corrupt or hostile asset from allocating freely.
const MAX_UPDATE_CONFIG_BYTES: usize = 256 * 1024;

/// Kept for the Kotlin `attach` call, but NSH 0.7 owns `ndk-context`.
///
/// Its Android host sets the Application context when the first `NshView` is
/// created. Initializing it here in `Application.onCreate` as well makes that
/// later call abort, because `ndk-context` permits exactly one initialization
/// per process. Every function in this module still reaches Java through
/// `ndk_context::android_context()`, which NSH has filled in by the time the
/// UI can ask the core for anything.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_kitty_pro_KittyVpnBridge_nativeInit(
    _env: JNIEnv,
    _class: JClass,
    context: JObject,
) {
    if context.is_null() {
        android_log("KittyVpnBridge.attach received a null context");
    }
}

/// Write to logcat under the tag the Kotlin half already uses.
fn android_log(message: &str) {
    // `__android_log_print` is in liblog, which `build.rs` links on Android.
    unsafe extern "C" {
        fn __android_log_print(prio: i32, tag: *const c_char, fmt: *const c_char, ...) -> i32;
    }
    let tag = match std::ffi::CString::new("KittyVpnBridge") {
        Ok(tag) => tag,
        Err(_) => return,
    };
    let message = message.replace('%', "%%");
    let Ok(message) = std::ffi::CString::new(message) else {
        return;
    };
    // SAFETY: three NUL-terminated strings, and varargs matching the format.
    unsafe { __android_log_print(4, tag.as_ptr(), c"%s".as_ptr(), message.as_ptr()) };
}

pub fn start(config: &str) -> Result<(), CoreError> {
    let config = prepare_android_config(config)?;
    let result = with_env(|env, context| {
        let config = env.new_string(&config).map_err(jni_error)?;
        let bridge = bridge_class(env, &context)?;
        env.call_static_method(
            &bridge,
            "start",
            // `Context`, not `Activity`: the object this is called with is the
            // application, registered once at startup (see `nativeInit`), and the
            // Kotlin `start` asks only what an application can answer —
            // `VpnService.prepare` and `startActivity` with NEW_TASK. An activity
            // would be wrong here as well as unavailable: the one on screen belongs
            // to NSH and can outlive, or predate, this call.
            "(Landroid/content/Context;Ljava/lang/String;)I",
            &[
                JValue::Object(&context),
                JValue::Object(&JObject::from(config)),
            ],
        )
        .and_then(|value| value.i())
        .map_err(jni_error)
    })?;

    match result {
        0 | 1 => Ok(()),
        _ => Err(CoreError::AndroidVpn(
            "无法请求 Android VPN 授权".to_string(),
        )),
    }
}

pub fn stop() -> Result<(), CoreError> {
    with_env(|env, context| {
        let bridge = bridge_class(env, &context)?;
        env.call_static_method(
            &bridge,
            "stop",
            "(Landroid/content/Context;)V",
            &[JValue::Object(&context)],
        )
        .map_err(jni_error)
        .map(|_| ())
    })
}

pub fn status() -> Result<CoreStatus, CoreError> {
    let value = call_string("status")?;
    let version = Some(ffi::version());
    match value.as_str() {
        "running" => Ok(CoreStatus {
            state: CoreState::Running,
            version,
            platform_note: Some("Android VPN 已连接".to_string()),
        }),
        "authorization" => Ok(CoreStatus {
            state: CoreState::Stopped,
            version,
            platform_note: Some("请在系统对话框中允许 Kitty Pro 创建 VPN".to_string()),
        }),
        "starting" => Ok(CoreStatus {
            state: CoreState::Stopped,
            version,
            platform_note: Some("Android VPN 正在启动".to_string()),
        }),
        "stopped" => Ok(CoreStatus {
            state: CoreState::Stopped,
            version,
            platform_note: Some("Android VPN 未连接".to_string()),
        }),
        error => Ok(CoreStatus {
            state: CoreState::Stopped,
            version,
            platform_note: Some(error.to_string()),
        }),
    }
}

pub fn traffic() -> Result<TrafficStats, CoreError> {
    let payload = call_string("traffic")?;
    if payload.is_empty() {
        return Ok(TrafficStats::default());
    }
    serde_json::from_str(&payload).map_err(|error| CoreError::TrafficUnavailable(error.to_string()))
}

pub fn logs(cursor: u64) -> Result<LogBatch, CoreError> {
    let payload = ffi::android_logs(cursor)?;
    serde_json::from_str(&payload).map_err(|error| CoreError::LogsUnavailable(error.to_string()))
}

pub fn set_log_enabled(enabled: bool) -> Result<(), CoreError> {
    ffi::android_set_log_enabled(enabled);
    Ok(())
}

pub fn select_outbound(group: &str, outbound: &str) -> Result<(), CoreError> {
    ffi::android_select_outbound(group, outbound)
}

pub fn probe(
    config: &str,
    node_tags: &[String],
    probe_url: &str,
) -> Result<Vec<ProbeResult>, CoreError> {
    let config = prepare_android_config(config)?;
    let data_path = files_dir()?;
    let data_path = data_path
        .to_str()
        .ok_or_else(|| CoreError::AndroidVpn("应用数据目录不是有效 UTF-8".to_string()))?;
    let node_tags = serde_json::to_string(node_tags)?;
    let payload = ffi::android_probe(&config, &node_tags, probe_url, data_path)?;
    serde_json::from_str(&payload).map_err(|error| CoreError::AndroidVpn(error.to_string()))
}

pub fn files_dir() -> Result<PathBuf, CoreError> {
    with_env(|env, context| {
        let directory = env
            .call_method(&context, "getFilesDir", "()Ljava/io/File;", &[])
            .and_then(|value| value.l())
            .map_err(jni_error)?;
        let path = env
            .call_method(&directory, "getAbsolutePath", "()Ljava/lang/String;", &[])
            .and_then(|value| value.l())
            .map_err(jni_error)?;
        let path = JString::from(path);
        env.get_string(&path)
            .map(|value| PathBuf::from(String::from(value)))
            .map_err(jni_error)
    })
}

/// The package name this process is installed under.
///
/// The updater config inside the APK names the release package; a coexist
/// build installs under another name, and downloading the release APK there
/// would install or replace a different app. The caller compares the two
/// before offering the in-app install.
pub fn package_name() -> Result<String, CoreError> {
    with_env(|env, context| {
        let name = env
            .call_method(&context, "getPackageName", "()Ljava/lang/String;", &[])
            .and_then(|value| value.l())
            .map_err(jni_error)?;
        let name = JString::from(name);
        env.get_string(&name).map(String::from).map_err(jni_error)
    })
}

/// The packaged app's own `nsh-updater.json`, read from the APK's assets.
///
/// `nsh package` writes it beside `app.json`; Android has no `resources/nsh`
/// directory on disk, so the same asset tree is read through `AssetManager`.
/// `None` when the asset is absent (a development run); a JVM or I/O failure is
/// an error, and the caller treats either as "no in-app update configuration".
pub fn read_update_config() -> Result<Option<Vec<u8>>, CoreError> {
    with_env(|env, context| {
        let result = (|| {
            let assets = env
                .call_method(
                    &context,
                    "getAssets",
                    "()Landroid/content/res/AssetManager;",
                    &[],
                )
                .and_then(|value| value.l())
                .map_err(jni_error)?;
            let name = env
                .new_string("nsh/assets/nsh-updater.json")
                .map_err(jni_error)?;
            // `open` throws FileNotFoundException when the asset is absent; a pending
            // exception is cleared and reported as None, not as a failed read.
            let stream = match env.call_method(
                &assets,
                "open",
                "(Ljava/lang/String;)Ljava/io/InputStream;",
                &[JValue::Object(&name)],
            ) {
                Ok(value) => value.l().map_err(jni_error)?,
                Err(_) => {
                    if env.exception_check().unwrap_or(false) {
                        let _ = env.exception_clear();
                    }
                    return Ok(None);
                }
            };
            if stream.is_null() {
                return Ok(None);
            }
            let buffer = env.new_byte_array(8192).map_err(jni_error)?;
            let mut bytes: Vec<u8> = Vec::new();
            loop {
                let count = env
                    .call_method(&stream, "read", "([B)I", &[JValue::Object(&buffer)])
                    .and_then(|value| value.i())
                    .map_err(jni_error)?;
                if count <= 0 {
                    break;
                }
                let count = count as usize;
                if bytes.len() + count > MAX_UPDATE_CONFIG_BYTES {
                    let _ = env.call_method(&stream, "close", "()V", &[]);
                    return Err(CoreError::AndroidVpn("更新配置超过大小限制".to_string()));
                }
                let mut chunk = vec![0i8; count];
                env.get_byte_array_region(&buffer, 0, &mut chunk)
                    .map_err(jni_error)?;
                bytes.extend(chunk.iter().map(|byte| *byte as u8));
            }
            let _ = env.call_method(&stream, "close", "()V", &[]);
            Ok(Some(bytes))
        })();
        // A Java exception only exists in this thread's JNI environment. Returning
        // with it pending would make the next call through `with_env` fail with an
        // error that names this one, so clear it once the failure is in Rust.
        if result.is_err() && env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        result
    })
}

/// Hand a verified APK to Android's package installer.
///
/// Returns the bridge's status: `installed` once the system installer is showing,
/// `settings` when the user must first allow installs from this app, or an
/// `error: …` string. The Kotlin half owns the intent, the FileProvider URI and
/// the unknown-sources settings screen, none of which the core can raise itself.
pub fn launch_apk_installer(path: &str) -> Result<String, CoreError> {
    with_env(|env, context| {
        let bridge = load_class(env, &context, UPDATE_BRIDGE_CLASS)?;
        let path = env.new_string(path).map_err(jni_error)?;
        let value = env
            .call_static_method(
                &bridge,
                "install",
                "(Landroid/content/Context;Ljava/lang/String;)Ljava/lang/String;",
                &[JValue::Object(&context), JValue::Object(&path)],
            )
            .and_then(|value| value.l())
            .map_err(jni_error)?;
        let value = JString::from(value);
        env.get_string(&value)
            .map(|value| value.into())
            .map_err(jni_error)
    })
}

#[no_mangle]
pub extern "system" fn Java_com_kitty_pro_KittyVpnService_nativeStart(
    mut env: JNIEnv,
    _service: JObject,
    config: JString,
    tun_fd: jint,
    data_path: JString,
) -> jstring {
    let result = (|| {
        let config: String = env.get_string(&config).map_err(jni_error)?.into();
        let data_path: String = env.get_string(&data_path).map_err(jni_error)?.into();
        ffi::android_start(&config, tun_fd, &data_path)
    })();
    jni_result_string(&mut env, result)
}

#[no_mangle]
pub extern "system" fn Java_com_kitty_pro_KittyVpnService_nativeStop(
    mut env: JNIEnv,
    _service: JObject,
) -> jstring {
    jni_result_string(&mut env, ffi::android_stop())
}

#[no_mangle]
pub extern "system" fn Java_com_kitty_pro_KittyVpnService_nativeTraffic(
    mut env: JNIEnv,
    _service: JObject,
) -> jstring {
    match ffi::android_traffic() {
        Ok(value) => env
            .new_string(value)
            .map(|value| value.into_raw())
            .unwrap_or(ptr::null_mut()),
        Err(error) => jni_result_string(&mut env, Err(error)),
    }
}

fn call_string(method: &str) -> Result<String, CoreError> {
    with_env(|env, context| {
        let bridge = bridge_class(env, &context)?;
        let value = env
            .call_static_method(&bridge, method, "()Ljava/lang/String;", &[])
            .and_then(|value| value.l())
            .map_err(jni_error)?;
        let value = JString::from(value);
        env.get_string(&value)
            .map(|value| value.into())
            .map_err(jni_error)
    })
}

fn bridge_class<'local>(
    env: &mut JNIEnv<'local>,
    context: &JObject<'local>,
) -> Result<JClass<'local>, CoreError> {
    load_class(env, context, BRIDGE_CLASS)
}

fn load_class<'local>(
    env: &mut JNIEnv<'local>,
    context: &JObject<'local>,
    class_name: &str,
) -> Result<JClass<'local>, CoreError> {
    let loader = env
        .call_method(context, "getClassLoader", "()Ljava/lang/ClassLoader;", &[])
        .and_then(|value| value.l())
        .map_err(jni_error)?;
    let class_name = env.new_string(class_name).map_err(jni_error)?;
    let class_name = JObject::from(class_name);
    let class = env
        .call_method(
            &loader,
            "loadClass",
            "(Ljava/lang/String;)Ljava/lang/Class;",
            &[JValue::Object(&class_name)],
        )
        .and_then(|value| value.l())
        .map_err(jni_error)?;
    Ok(JClass::from(class))
}

fn prepare_android_config(config: &str) -> Result<String, CoreError> {
    let mut value: serde_json::Value = serde_json::from_str(config)?;
    let Some(servers) = value
        .get_mut("dns")
        .and_then(|dns| dns.get_mut("servers"))
        .and_then(serde_json::Value::as_array_mut)
    else {
        return Ok(config.to_string());
    };
    if !servers
        .iter()
        .any(|server| server.get("type").and_then(|value| value.as_str()) == Some("local"))
    {
        return Ok(config.to_string());
    }

    let port = android_local_dns_port()?;
    for server in servers
        .iter_mut()
        .filter(|server| server.get("type").and_then(|value| value.as_str()) == Some("local"))
    {
        let Some(server) = server.as_object_mut() else {
            continue;
        };
        server.insert("type".to_string(), serde_json::json!("udp"));
        server.insert("server".to_string(), serde_json::json!("127.0.0.1"));
        server.insert("server_port".to_string(), serde_json::json!(port));
        // A loopback DNS transport already uses sing-box's direct dialer.
        // sing-box 1.13 rejects detouring it through an empty direct outbound.
        server.remove("detour");
        server.remove("prefer_go");
    }
    serde_json::to_string(&value).map_err(CoreError::from)
}

fn android_local_dns_port() -> Result<u16, CoreError> {
    with_env(|env, context| {
        let dns_bridge = load_class(env, &context, DNS_BRIDGE_CLASS)?;
        let port = env
            .call_static_method(
                &dns_bridge,
                "localDnsPort",
                "(Landroid/content/Context;)I",
                &[JValue::Object(&context)],
            )
            .and_then(|value| value.i())
            .map_err(jni_error)?;
        if let Some(port) = u16::try_from(port).ok().filter(|port| *port > 0) {
            return Ok(port);
        }

        let error = env
            .call_static_method(&dns_bridge, "lastError", "()Ljava/lang/String;", &[])
            .and_then(|value| value.l())
            .map_err(jni_error)?;
        let error = if error.is_null() {
            "未知错误".to_string()
        } else {
            let error = JString::from(error);
            env.get_string(&error)
                .map(String::from)
                .map_err(jni_error)?
        };
        Err(CoreError::AndroidVpn(format!(
            "启动 Android 系统 DNS 适配器失败: {error}"
        )))
    })
}

fn with_env<T>(
    operation: impl for<'local> FnOnce(&mut JNIEnv<'local>, JObject<'local>) -> Result<T, CoreError>,
) -> Result<T, CoreError> {
    let context = ndk_context::android_context();
    let vm = unsafe { JavaVM::from_raw(context.vm().cast()) }.map_err(jni_error)?;
    vm.attach_current_thread()
        .map_err(jni_error)
        .and_then(|mut env| {
            // The application context, registered by `KittyVpnBridge.attach`. It is
            // only ever used as a `Context` — a class loader, `getFilesDir`, an
            // argument to the bridge — and nothing here may treat it as an
            // `Activity`, because it is not one and would fail the call.
            let app_context = unsafe { JObject::from_raw(context.context().cast()) };
            operation(&mut env, app_context)
        })
}

fn jni_result_string(env: &mut JNIEnv, result: Result<(), CoreError>) -> jstring {
    match result {
        Ok(()) => ptr::null_mut(),
        Err(error) => env
            .new_string(error.to_string())
            .map(|value| value.into_raw())
            .unwrap_or(ptr::null_mut()),
    }
}

fn jni_error(error: jni::errors::Error) -> CoreError {
    CoreError::AndroidVpn(error.to_string())
}
