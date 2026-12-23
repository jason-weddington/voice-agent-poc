//! Private macOS Objective-C/Sparkle 2 ABI wrapper.
//!
//! All `unsafe` FFI code in `voice-agent-updater` is confined strictly to this
//! module via narrowly scoped `#[expect(unsafe_code, reason = "...")]` items.
//! The Objective-C shim (`objc/sparkle_bridge.m`) enforces main-thread
//! ownership for every Sparkle, `NSTimer`, `NSNotificationCenter`, and
//! `NSApplication` call, correlates callbacks by `session_id`, consumes reply
//! blocks at most once, and tears down all timers and observers on `shutdown`
//! or `Drop`.

use std::ffi::{CStr, c_char, c_void};
use std::sync::{Arc, Mutex, PoisonError};

use crate::{
    AppKitTerminateDecision, DriverCallbacks, DriverCheckError, DriverConfig, DriverError,
    QuitCancelStart, SparkleDriver, is_private_network_host,
};
use crate::{UpdateConfig, UpdateFailure};

#[expect(
    unsafe_code,
    reason = "calls the preferences bridge without passing pointers"
)]
pub(crate) fn take_post_update_reopen_flag() -> bool {
    // SAFETY: The shim reads and clears its own defaults and takes no Rust values.
    unsafe { voice_agent_sparkle_take_post_update_reopen_flag() }
}

#[expect(
    unsafe_code,
    reason = "calls the bundle launch bridge without passing pointers"
)]
pub(crate) fn reopen_main_bundle() -> bool {
    // SAFETY: The shim uses the current bundle and takes no Rust values.
    unsafe { voice_agent_sparkle_reopen_main_bundle() }
}

const VOICE_AGENT_SPARKLE_ABI_VERSION: u32 = 1;

const VOICE_AGENT_CHECK_ERR_UNREACHABLE_NETWORK: u32 = 1;
const VOICE_AGENT_CHECK_ERR_TLS: u32 = 2;
const VOICE_AGENT_CHECK_ERR_HTTP: u32 = 3;
const VOICE_AGENT_CHECK_ERR_FEED_OR_SIG: u32 = 4;
const VOICE_AGENT_CHECK_ERR_CANCELLED: u32 = 5;

const VOICE_AGENT_PHASE_ERR_DOWNLOAD: u32 = 1;
const VOICE_AGENT_PHASE_ERR_VERIFY: u32 = 2;
const VOICE_AGENT_PHASE_ERR_SWAP: u32 = 3;
const VOICE_AGENT_PHASE_ERR_RELAUNCH: u32 = 4;

const VOICE_AGENT_QUIT_CANCEL_SAFE_NOW: u32 = 1;
const VOICE_AGENT_QUIT_CANCEL_PENDING: u32 = 2;

const VOICE_AGENT_QUIT_TERMINATE_NOW: u32 = 1;
const VOICE_AGENT_QUIT_TERMINATE_LATER: u32 = 2;
const VOICE_AGENT_QUIT_TERMINATE_CANCEL: u32 = 3;

const VOICE_AGENT_SAFE_EXIT_ALLOW: u32 = 1;
const VOICE_AGENT_SAFE_EXIT_ABORT: u32 = 2;

#[repr(C)]
struct VoiceAgentSparkleProbeResult {
    abi_version: u32,
    configured: u32,
    feed_is_private: u32,
    installed_version: *mut c_char,
    installed_build: *mut c_char,
    feed_host: *mut c_char,
}

#[repr(C)]
struct VoiceAgentSparkleCallbacks {
    abi_version: u32,
    ctx: *mut c_void,
    on_scheduled_check: extern "C" fn(*mut c_void) -> u64,
    on_update_found: extern "C" fn(*mut c_void, u64, *const c_char, *const c_char, *const c_char),
    on_no_update: extern "C" fn(*mut c_void, u64),
    on_check_error: extern "C" fn(*mut c_void, u64, u32),
    on_download_progress: extern "C" fn(*mut c_void, u64, u64, u64, bool),
    on_verifying: extern "C" fn(*mut c_void, u64),
    on_ready_to_install: extern "C" fn(*mut c_void, u64),
    on_install_auth_cancelled: extern "C" fn(*mut c_void, u64, bool),
    on_phase_error: extern "C" fn(*mut c_void, u64, u32),
    on_quit_cancel_confirmed: extern "C" fn(*mut c_void, u64),
    on_quit_cancel_failed: extern "C" fn(*mut c_void, u64),
    on_quit_cancel_timeout: extern "C" fn(*mut c_void, u64),
    on_appkit_should_terminate: extern "C" fn(*mut c_void, bool) -> u32,
}

#[expect(
    unsafe_code,
    reason = "FFI declarations for the compiled macOS Objective-C Sparkle runtime bridge"
)]
unsafe extern "C" {
    fn voice_agent_sparkle_take_post_update_reopen_flag() -> bool;
    fn voice_agent_sparkle_reopen_main_bundle() -> bool;
    fn voice_agent_sparkle_probe() -> VoiceAgentSparkleProbeResult;
    fn voice_agent_sparkle_probe_free(res: VoiceAgentSparkleProbeResult);
    fn voice_agent_sparkle_create_and_start(callbacks: VoiceAgentSparkleCallbacks) -> *mut c_void;
    fn voice_agent_sparkle_get_auto_check(handle: *mut c_void) -> bool;
    fn voice_agent_sparkle_set_auto_check(handle: *mut c_void, enabled: bool);
    fn voice_agent_sparkle_last_check_date(handle: *mut c_void, out_secs: *mut u64) -> bool;
    fn voice_agent_sparkle_start_check(handle: *mut c_void, session_id: u64) -> bool;
    fn voice_agent_sparkle_reply_offer(
        handle: *mut c_void,
        session_id: u64,
        download: bool,
    ) -> bool;
    fn voice_agent_sparkle_reply_install(handle: *mut c_void, session_id: u64) -> bool;
    fn voice_agent_sparkle_cancel_for_quit(handle: *mut c_void, session_id: u64) -> u32;
    fn voice_agent_sparkle_arm_quit_timeout(handle: *mut c_void, session_id: u64, delay_secs: u64);
    fn voice_agent_sparkle_disarm_quit_timeout(handle: *mut c_void);
    fn voice_agent_sparkle_reply_appkit_terminate(handle: *mut c_void, safe_exit_signal: u32);
    fn voice_agent_sparkle_teardown(handle: *mut c_void);
    fn voice_agent_sparkle_destroy(handle: *mut c_void);
}

struct CallbackBox {
    callbacks: Arc<dyn DriverCallbacks>,
}

/// Owned handle to the live Objective-C `VoiceAgentSparkleBridge` and its Rust
/// callback context. `MacosDriver` clones `Arc<NativeHandle>` under a short
/// mutex critical section and drops the lock before every FFI call so
/// re-entrant or main-thread callbacks never deadlock on `MacosDriver::state`.
/// `teardown()` idempotently stops timers, observers, and pending blocks on
/// `shutdown()`, while `Drop` calls `voice_agent_sparkle_destroy` and reclaims
/// `CallbackBox` only after every in-flight FFI call has dropped its clone.
struct NativeHandle {
    handle: *mut c_void,
    ctx: *mut CallbackBox,
}

#[expect(
    unsafe_code,
    reason = "Objective-C bridge methods marshal all AppKit/Sparkle work onto the main thread"
)]
unsafe impl Send for NativeHandle {}

#[expect(
    unsafe_code,
    reason = "Objective-C bridge methods serialize all mutable state on the main queue and teardown is idempotent"
)]
unsafe impl Sync for NativeHandle {}

impl NativeHandle {
    fn teardown(&self) {
        if !self.handle.is_null() {
            #[expect(
                unsafe_code,
                reason = "idempotently tears down timers, observers, and pending blocks on main thread"
            )]
            unsafe {
                voice_agent_sparkle_teardown(self.handle);
            }
        }
    }
}

impl Drop for NativeHandle {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            #[expect(
                unsafe_code,
                reason = "releases retained Objective-C bridge synchronously on main thread after last handle clone drops"
            )]
            unsafe {
                voice_agent_sparkle_destroy(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
        if !self.ctx.is_null() {
            #[expect(
                unsafe_code,
                reason = "reclaims CallbackBox only after Obj-C bridge destroy guarantees no more callbacks"
            )]
            unsafe {
                drop(Box::from_raw(self.ctx));
            }
            self.ctx = std::ptr::null_mut();
        }
    }
}

enum DriverState {
    Idle,
    Starting,
    Running(Arc<NativeHandle>),
}

/// Native macOS [`SparkleDriver`] backed by `objc/sparkle_bridge.m`.
pub(crate) struct MacosDriver {
    state: Mutex<DriverState>,
}

impl MacosDriver {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(DriverState::Idle),
        }
    }

    fn running_handle(&self) -> Option<Arc<NativeHandle>> {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match &*guard {
            DriverState::Running(native) => Some(Arc::clone(native)),
            DriverState::Idle | DriverState::Starting => None,
        }
    }
}

#[expect(
    unsafe_code,
    reason = "reads a NUL-terminated UTF-8 C string returned by objc/sparkle_bridge.m"
)]
unsafe fn read_opt_cstr(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let bytes = unsafe { CStr::from_ptr(ptr) }.to_bytes();
    std::str::from_utf8(bytes).ok().map(str::to_owned)
}

#[expect(
    unsafe_code,
    reason = "borrows pinned CallbackBox pointer during an active Obj-C bridge callback"
)]
unsafe fn callbacks_from_ctx<'a>(ctx: *mut c_void) -> Option<&'a Arc<dyn DriverCallbacks>> {
    if ctx.is_null() {
        return None;
    }
    let boxed = unsafe { &*ctx.cast::<CallbackBox>() };
    Some(&boxed.callbacks)
}

extern "C" fn cb_on_scheduled_check(ctx: *mut c_void) -> u64 {
    #[expect(
        unsafe_code,
        reason = "valid CallbackBox for lifetime of live Obj-C bridge"
    )]
    let Some(cb) = (unsafe { callbacks_from_ctx(ctx) }) else {
        return 0;
    };
    cb.on_scheduled_check().unwrap_or(0)
}

extern "C" fn cb_on_update_found(
    ctx: *mut c_void,
    session_id: u64,
    version: *const c_char,
    build: *const c_char,
    release_notes: *const c_char,
) {
    #[expect(
        unsafe_code,
        reason = "valid CallbackBox and C strings from Obj-C bridge"
    )]
    let (Some(cb), version_str, build_str, notes) = (unsafe {
        (
            callbacks_from_ctx(ctx),
            read_opt_cstr(version).unwrap_or_default(),
            read_opt_cstr(build).unwrap_or_default(),
            read_opt_cstr(release_notes),
        )
    }) else {
        return;
    };
    cb.on_update_found(session_id, version_str, build_str, notes);
}

extern "C" fn cb_on_no_update(ctx: *mut c_void, session_id: u64) {
    #[expect(
        unsafe_code,
        reason = "valid CallbackBox for lifetime of live Obj-C bridge"
    )]
    let Some(cb) = (unsafe { callbacks_from_ctx(ctx) }) else {
        return;
    };
    cb.on_no_update(session_id);
}

extern "C" fn cb_on_check_error(ctx: *mut c_void, session_id: u64, err_kind: u32) {
    #[expect(
        unsafe_code,
        reason = "valid CallbackBox for lifetime of live Obj-C bridge"
    )]
    let Some(cb) = (unsafe { callbacks_from_ctx(ctx) }) else {
        return;
    };
    let parsed = match err_kind {
        VOICE_AGENT_CHECK_ERR_UNREACHABLE_NETWORK => DriverCheckError::UnreachableNetwork,
        VOICE_AGENT_CHECK_ERR_TLS => DriverCheckError::Tls,
        VOICE_AGENT_CHECK_ERR_HTTP => DriverCheckError::HttpStatus,
        VOICE_AGENT_CHECK_ERR_FEED_OR_SIG => DriverCheckError::FeedOrSignature,
        VOICE_AGENT_CHECK_ERR_CANCELLED => DriverCheckError::Cancelled,
        _ => DriverCheckError::Other,
    };
    cb.on_check_error(session_id, parsed);
}

extern "C" fn cb_on_download_progress(
    ctx: *mut c_void,
    session_id: u64,
    downloaded: u64,
    total: u64,
    has_total: bool,
) {
    #[expect(
        unsafe_code,
        reason = "valid CallbackBox for lifetime of live Obj-C bridge"
    )]
    let Some(cb) = (unsafe { callbacks_from_ctx(ctx) }) else {
        return;
    };
    cb.on_download_progress(session_id, downloaded, has_total.then_some(total));
}

extern "C" fn cb_on_verifying(ctx: *mut c_void, session_id: u64) {
    #[expect(
        unsafe_code,
        reason = "valid CallbackBox for lifetime of live Obj-C bridge"
    )]
    let Some(cb) = (unsafe { callbacks_from_ctx(ctx) }) else {
        return;
    };
    cb.on_verifying(session_id);
}

extern "C" fn cb_on_ready_to_install(ctx: *mut c_void, session_id: u64) {
    #[expect(
        unsafe_code,
        reason = "valid CallbackBox for lifetime of live Obj-C bridge"
    )]
    let Some(cb) = (unsafe { callbacks_from_ctx(ctx) }) else {
        return;
    };
    cb.on_ready_to_install(session_id);
}

extern "C" fn cb_on_install_auth_cancelled(ctx: *mut c_void, session_id: u64, can_retry: bool) {
    #[expect(
        unsafe_code,
        reason = "valid CallbackBox for lifetime of live Obj-C bridge"
    )]
    let Some(cb) = (unsafe { callbacks_from_ctx(ctx) }) else {
        return;
    };
    cb.on_install_auth_cancelled(session_id, can_retry);
}

extern "C" fn cb_on_phase_error(ctx: *mut c_void, session_id: u64, phase_err: u32) {
    #[expect(
        unsafe_code,
        reason = "valid CallbackBox for lifetime of live Obj-C bridge"
    )]
    let Some(cb) = (unsafe { callbacks_from_ctx(ctx) }) else {
        return;
    };
    let failure = match phase_err {
        VOICE_AGENT_PHASE_ERR_DOWNLOAD => UpdateFailure::Download,
        VOICE_AGENT_PHASE_ERR_VERIFY => UpdateFailure::Verify,
        VOICE_AGENT_PHASE_ERR_SWAP => UpdateFailure::Swap,
        VOICE_AGENT_PHASE_ERR_RELAUNCH => UpdateFailure::Relaunch,
        _ => return,
    };
    cb.on_phase_error(session_id, failure);
}

extern "C" fn cb_on_quit_cancel_confirmed(ctx: *mut c_void, session_id: u64) {
    #[expect(
        unsafe_code,
        reason = "valid CallbackBox for lifetime of live Obj-C bridge"
    )]
    let Some(cb) = (unsafe { callbacks_from_ctx(ctx) }) else {
        return;
    };
    cb.on_quit_cancel_confirmed(session_id);
}

extern "C" fn cb_on_quit_cancel_failed(ctx: *mut c_void, session_id: u64) {
    #[expect(
        unsafe_code,
        reason = "valid CallbackBox for lifetime of live Obj-C bridge"
    )]
    let Some(cb) = (unsafe { callbacks_from_ctx(ctx) }) else {
        return;
    };
    cb.on_quit_cancel_failed(session_id);
}

extern "C" fn cb_on_quit_cancel_timeout(ctx: *mut c_void, session_id: u64) {
    #[expect(
        unsafe_code,
        reason = "valid CallbackBox for lifetime of live Obj-C bridge"
    )]
    let Some(cb) = (unsafe { callbacks_from_ctx(ctx) }) else {
        return;
    };
    cb.on_quit_cancel_timeout(session_id);
}

extern "C" fn cb_on_appkit_should_terminate(ctx: *mut c_void, sparkle_authorized: bool) -> u32 {
    #[expect(
        unsafe_code,
        reason = "valid CallbackBox for lifetime of live Obj-C bridge"
    )]
    let Some(cb) = (unsafe { callbacks_from_ctx(ctx) }) else {
        return VOICE_AGENT_QUIT_TERMINATE_CANCEL;
    };
    match cb.on_appkit_should_terminate(sparkle_authorized) {
        AppKitTerminateDecision::TerminateNow => VOICE_AGENT_QUIT_TERMINATE_NOW,
        AppKitTerminateDecision::TerminateLater => VOICE_AGENT_QUIT_TERMINATE_LATER,
        AppKitTerminateDecision::TerminateCancel => VOICE_AGENT_QUIT_TERMINATE_CANCEL,
    }
}

impl SparkleDriver for MacosDriver {
    fn probe_config(&self) -> Option<DriverConfig> {
        #[expect(
            unsafe_code,
            reason = "probes Info.plist and embedded Sparkle.framework on the caller thread"
        )]
        let raw = unsafe { voice_agent_sparkle_probe() };
        let parsed = if raw.abi_version == VOICE_AGENT_SPARKLE_ABI_VERSION && raw.configured == 1 {
            #[expect(
                unsafe_code,
                reason = "copies owned C strings before freeing probe result"
            )]
            let (version, build, host) = unsafe {
                (
                    read_opt_cstr(raw.installed_version),
                    read_opt_cstr(raw.installed_build),
                    read_opt_cstr(raw.feed_host),
                )
            };
            match (version, build) {
                (Some(installed_version), Some(installed_build)) => {
                    let feed_is_private = raw.feed_is_private == 1
                        || host.as_deref().is_some_and(is_private_network_host);
                    Some(DriverConfig {
                        config: UpdateConfig {
                            installed_version,
                            installed_build,
                        },
                        feed_is_private,
                    })
                }
                _ => None,
            }
        } else {
            None
        };
        #[expect(
            unsafe_code,
            reason = "frees C strings allocated by voice_agent_sparkle_probe"
        )]
        unsafe {
            voice_agent_sparkle_probe_free(raw);
        }
        parsed
    }

    fn start(&self, callbacks: Arc<dyn DriverCallbacks>) -> Result<(), DriverError> {
        {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            match *guard {
                DriverState::Running(_) => return Ok(()),
                DriverState::Starting => return Err(DriverError),
                DriverState::Idle => *guard = DriverState::Starting,
            }
        }
        let ctx_ptr = Box::into_raw(Box::new(CallbackBox { callbacks }));
        let vtable = VoiceAgentSparkleCallbacks {
            abi_version: VOICE_AGENT_SPARKLE_ABI_VERSION,
            ctx: ctx_ptr.cast::<c_void>(),
            on_scheduled_check: cb_on_scheduled_check,
            on_update_found: cb_on_update_found,
            on_no_update: cb_on_no_update,
            on_check_error: cb_on_check_error,
            on_download_progress: cb_on_download_progress,
            on_verifying: cb_on_verifying,
            on_ready_to_install: cb_on_ready_to_install,
            on_install_auth_cancelled: cb_on_install_auth_cancelled,
            on_phase_error: cb_on_phase_error,
            on_quit_cancel_confirmed: cb_on_quit_cancel_confirmed,
            on_quit_cancel_failed: cb_on_quit_cancel_failed,
            on_quit_cancel_timeout: cb_on_quit_cancel_timeout,
            on_appkit_should_terminate: cb_on_appkit_should_terminate,
        };
        #[expect(
            unsafe_code,
            reason = "initializes validated embedded Sparkle SPUUpdater on main thread"
        )]
        let handle = unsafe { voice_agent_sparkle_create_and_start(vtable) };
        if handle.is_null() {
            #[expect(
                unsafe_code,
                reason = "reclaims CallbackBox immediately when Obj-C bridge startup fails"
            )]
            unsafe {
                drop(Box::from_raw(ctx_ptr));
            }
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if matches!(*guard, DriverState::Starting) {
                *guard = DriverState::Idle;
            }
            return Err(DriverError);
        }
        let native = Arc::new(NativeHandle {
            handle,
            ctx: ctx_ptr,
        });
        let installed = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if matches!(*guard, DriverState::Starting) {
                *guard = DriverState::Running(Arc::clone(&native));
                true
            } else {
                false
            }
        };
        if installed {
            Ok(())
        } else {
            native.teardown();
            Err(DriverError)
        }
    }

    fn auto_check(&self) -> bool {
        let Some(native) = self.running_handle() else {
            return false;
        };
        #[expect(
            unsafe_code,
            reason = "reads SPUUpdater.automaticallyChecksForUpdates on the main thread"
        )]
        unsafe {
            voice_agent_sparkle_get_auto_check(native.handle)
        }
    }

    fn set_auto_check(&self, enabled: bool) {
        if let Some(native) = self.running_handle() {
            #[expect(
                unsafe_code,
                reason = "sets SPUUpdater.automaticallyChecksForUpdates, persisted by Sparkle, on the main thread"
            )]
            unsafe {
                voice_agent_sparkle_set_auto_check(native.handle, enabled);
            }
        }
    }

    fn last_check_date(&self) -> Option<u64> {
        let native = self.running_handle()?;
        let mut secs = 0_u64;
        #[expect(
            unsafe_code,
            reason = "reads SPUUpdater.lastUpdateCheckDate into a local out parameter on the main thread"
        )]
        let present = unsafe { voice_agent_sparkle_last_check_date(native.handle, &raw mut secs) };
        present.then_some(secs)
    }

    fn start_check(&self, session_id: u64) -> Result<(), DriverError> {
        let Some(native) = self.running_handle() else {
            return Err(DriverError);
        };
        #[expect(
            unsafe_code,
            reason = "invokes SPUUpdater checkForUpdates on main thread"
        )]
        let started = unsafe { voice_agent_sparkle_start_check(native.handle, session_id) };
        if started { Ok(()) } else { Err(DriverError) }
    }

    fn reply_offer(&self, session_id: u64, download: bool) -> Result<(), DriverError> {
        let Some(native) = self.running_handle() else {
            return Err(DriverError);
        };
        #[expect(
            unsafe_code,
            reason = "invokes correlated one-shot offer reply block on main thread"
        )]
        let ok = unsafe { voice_agent_sparkle_reply_offer(native.handle, session_id, download) };
        if ok { Ok(()) } else { Err(DriverError) }
    }

    fn reply_install(&self, session_id: u64) -> Result<(), DriverError> {
        let Some(native) = self.running_handle() else {
            return Err(DriverError);
        };
        #[expect(
            unsafe_code,
            reason = "invokes correlated one-shot install reply block on main thread"
        )]
        let ok = unsafe { voice_agent_sparkle_reply_install(native.handle, session_id) };
        if ok { Ok(()) } else { Err(DriverError) }
    }

    fn cancel_for_ordinary_quit(&self, session_id: u64) -> QuitCancelStart {
        let Some(native) = self.running_handle() else {
            return QuitCancelStart::SafeNow;
        };
        #[expect(
            unsafe_code,
            reason = "cancels active Sparkle session for ordinary quit on main thread"
        )]
        let code = unsafe { voice_agent_sparkle_cancel_for_quit(native.handle, session_id) };
        match code {
            VOICE_AGENT_QUIT_CANCEL_SAFE_NOW => QuitCancelStart::SafeNow,
            VOICE_AGENT_QUIT_CANCEL_PENDING => QuitCancelStart::Pending,
            _ => QuitCancelStart::Failed,
        }
    }

    fn arm_quit_timeout(&self, session_id: u64, delay_secs: u64) {
        if let Some(native) = self.running_handle() {
            #[expect(
                unsafe_code,
                reason = "arms one-shot quit-cancel timeout timer on main thread"
            )]
            unsafe {
                voice_agent_sparkle_arm_quit_timeout(native.handle, session_id, delay_secs);
            }
        }
    }

    fn disarm_quit_timeout(&self) {
        if let Some(native) = self.running_handle() {
            #[expect(
                unsafe_code,
                reason = "disarms quit-cancel timeout timer on main thread"
            )]
            unsafe {
                voice_agent_sparkle_disarm_quit_timeout(native.handle);
            }
        }
    }

    fn reply_appkit_terminate(&self, allow: bool) {
        if let Some(native) = self.running_handle() {
            let signal = if allow {
                VOICE_AGENT_SAFE_EXIT_ALLOW
            } else {
                VOICE_AGENT_SAFE_EXIT_ABORT
            };
            #[expect(
                unsafe_code,
                reason = "delivers pinned ABI safe-exit signal to AppKit replyToApplicationShouldTerminate"
            )]
            unsafe {
                voice_agent_sparkle_reply_appkit_terminate(native.handle, signal);
            }
        }
    }

    fn shutdown(&self) {
        let prev = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::replace(&mut *guard, DriverState::Idle)
        };
        if let DriverState::Running(native) = prev {
            native.teardown();
        }
    }
}
