//! Kitty's static shim over easytier-ffi.
//!
//! Two jobs:
//!  1. Force every easytier-ffi C symbol into the static archive. rlib
//!     objects are only pulled in when referenced, and the Go bridge is the
//!     only caller — the linker would otherwise drop the whole facade.
//!  2. Bridge Android's VpnService.protect and logcat into the Rust core
//!     through plain C callbacks the Go side can export.

use std::ffi::{c_char, c_int, c_uchar, c_void};
use std::io;
use std::sync::mpsc;
use std::sync::OnceLock;

use async_trait::async_trait;
use easytier::socket_protector::{set_native_socket_protector, NativeSocketProtector};

pub use easytier_ffi::*;

/// Referencing each exported symbol keeps its rlib member in the archive.
/// The array is never read; taking addresses is the point.
#[used]
static KEEP: &[unsafe extern "C" fn()] = &[
    unsafe { std::mem::transmute(parse_config as unsafe extern "C" fn(*const c_char) -> c_int) },
    unsafe { std::mem::transmute(run_network_instance as unsafe extern "C" fn(*const c_char) -> c_int) },
    unsafe { std::mem::transmute(delete_network_instance as unsafe extern "C" fn(*const *const c_char, usize) -> c_int) },
    unsafe { std::mem::transmute(list_instance as unsafe extern "C" fn(*mut KeyValuePair, usize) -> c_int) },
    unsafe { std::mem::transmute(collect_network_infos as unsafe extern "C" fn(*mut KeyValuePair, usize) -> c_int) },
    unsafe { std::mem::transmute(get_error_msg as unsafe extern "C" fn(*mut *const c_char)) },
    unsafe { std::mem::transmute(free_string as unsafe extern "C" fn(*const c_char)) },
    unsafe { std::mem::transmute(data_plane_session_open as unsafe extern "C" fn(*const c_char, *mut u64) -> c_int) },
    unsafe { std::mem::transmute(data_plane_session_close as extern "C" fn(u64) -> c_int) },
    unsafe { std::mem::transmute(data_plane_tcp_connect_submit as unsafe extern "C" fn(u64, DataPlaneSocketAddr, u64, *mut u64) -> c_int) },
    unsafe { std::mem::transmute(data_plane_tcp_bind_submit as unsafe extern "C" fn(u64, u16, u64, *mut u64) -> c_int) },
    unsafe { std::mem::transmute(data_plane_tcp_accept_submit as unsafe extern "C" fn(u64, u64, u64, *mut u64) -> c_int) },
    unsafe { std::mem::transmute(data_plane_tcp_read_submit as unsafe extern "C" fn(u64, u64, u32, *mut u64) -> c_int) },
    unsafe { std::mem::transmute(data_plane_tcp_write_submit as unsafe extern "C" fn(u64, u64, *const c_uchar, u32, *mut u64) -> c_int) },
    unsafe { std::mem::transmute(data_plane_udp_bind_submit as unsafe extern "C" fn(u64, u16, u64, *mut u64) -> c_int) },
    unsafe { std::mem::transmute(data_plane_udp_receive_submit as unsafe extern "C" fn(u64, u64, u32, *mut u64) -> c_int) },
    unsafe { std::mem::transmute(data_plane_udp_send_submit as unsafe extern "C" fn(u64, u64, DataPlaneSocketAddr, *const c_uchar, u32, *mut u64) -> c_int) },
    unsafe { std::mem::transmute(data_plane_resource_deadline_set as extern "C" fn(u64, u64, u32, u64) -> c_int) },
    unsafe { std::mem::transmute(data_plane_operation_cancel as extern "C" fn(u64, u64) -> c_int) },
    unsafe { std::mem::transmute(data_plane_operation_free as extern "C" fn(u64, u64) -> c_int) },
    unsafe { std::mem::transmute(data_plane_resource_close as extern "C" fn(u64, u64) -> c_int) },
    unsafe { std::mem::transmute(data_plane_completion_wait as extern "C" fn(u64, u64) -> c_int) },
    unsafe { std::mem::transmute(data_plane_completion_drain as unsafe extern "C" fn(u64, *mut DataPlaneCompletion, u32) -> c_int) },
    unsafe { std::mem::transmute(data_plane_result_size as unsafe extern "C" fn(u64, u64, *mut u32) -> c_int) },
    unsafe { std::mem::transmute(data_plane_tcp_connect_result_take as unsafe extern "C" fn(u64, u64, *mut u64, *mut DataPlaneSocketAddr, *mut DataPlaneSocketAddr) -> c_int) },
    unsafe { std::mem::transmute(data_plane_tcp_bind_result_take as unsafe extern "C" fn(u64, u64, *mut u64, *mut DataPlaneSocketAddr) -> c_int) },
    unsafe { std::mem::transmute(data_plane_tcp_accept_result_take as unsafe extern "C" fn(u64, u64, *mut u64, *mut DataPlaneSocketAddr, *mut DataPlaneSocketAddr) -> c_int) },
    unsafe { std::mem::transmute(data_plane_tcp_read_result_take as unsafe extern "C" fn(u64, u64, *mut c_uchar, u32, *mut u32, *mut bool) -> c_int) },
    unsafe { std::mem::transmute(data_plane_tcp_write_result_take as unsafe extern "C" fn(u64, u64, *mut u32) -> c_int) },
    unsafe { std::mem::transmute(data_plane_udp_bind_result_take as unsafe extern "C" fn(u64, u64, *mut u64, *mut DataPlaneSocketAddr) -> c_int) },
    unsafe { std::mem::transmute(data_plane_udp_receive_result_take as unsafe extern "C" fn(u64, u64, *mut c_uchar, u32, *mut u32, *mut DataPlaneSocketAddr, *mut bool) -> c_int) },
    unsafe { std::mem::transmute(data_plane_udp_send_result_take as unsafe extern "C" fn(u64, u64, *mut u32) -> c_int) },
];

pub type ProtectFn = extern "C" fn(fd: c_int) -> c_int;
pub type LogFn = extern "C" fn(level: c_int, message: *const c_char);

static PROTECT: OnceLock<ProtectFn> = OnceLock::new();

struct CallbackProtector;

#[async_trait]
impl NativeSocketProtector for CallbackProtector {
    async fn protect(&self, socket_handle: u64) -> io::Result<()> {
        let Some(protect) = PROTECT.get() else {
            return Ok(());
        };
        let fd = c_int::try_from(socket_handle)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid socket fd"))?;
        let (tx, rx) = mpsc::channel();
        let protect = *protect;
        tokio::task::spawn_blocking(move || {
            let _ = tx.send(protect(fd));
        });
        let result = rx
            .recv()
            .map_err(|_| io::Error::new(io::ErrorKind::Other, "protect callback dropped"))?;
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "socket protect failed"))
        }
    }
}

/// # Safety
/// `protect` must remain valid for the process lifetime.
#[no_mangle]
pub unsafe extern "C" fn kitty_easytier_set_protect(protect: ProtectFn) {
    let _ = PROTECT.set(protect);
    set_native_socket_protector(Some(std::sync::Arc::new(CallbackProtector)));
}

struct CallbackLogger;

static LOGGER: OnceLock<LogFn> = OnceLock::new();
static LOGGER_INSTALLED: OnceLock<()> = OnceLock::new();

impl log::Log for CallbackLogger {
    fn enabled(&self, _: &log::Metadata) -> bool {
        LOGGER.get().is_some()
    }
    fn log(&self, record: &log::Record) {
        let Some(callback) = LOGGER.get() else { return };
        let Ok(message) = std::ffi::CString::new(format!("{}", record.args())) else { return };
        let level = match record.level() {
            log::Level::Error => 0,
            log::Level::Warn => 1,
            log::Level::Info => 2,
            log::Level::Debug => 3,
            log::Level::Trace => 4,
        };
        callback(level, message.as_ptr());
    }
    fn flush(&self) {}
}

/// # Safety
/// `callback` must remain valid for the process lifetime.
#[no_mangle]
pub unsafe extern "C" fn kitty_easytier_set_log(callback: LogFn, max_level: c_int) {
    let _ = LOGGER.set(callback);
    LOGGER_INSTALLED.get_or_init(|| {
        let level = match max_level {
            0 => log::LevelFilter::Error,
            1 => log::LevelFilter::Warn,
            2 => log::LevelFilter::Info,
            3 => log::LevelFilter::Debug,
            _ => log::LevelFilter::Trace,
        };
        let _ = log::set_logger(&CallbackLogger);
        log::set_max_level(level);
    });
}

#[allow(dead_code)]
fn _unused(_: *mut c_void) {}
