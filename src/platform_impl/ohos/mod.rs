// OHOS backend. Formerly a single ~3200-line mod.rs; split by concern
// (tao issue #84, item 6), with this module kept as a re-export facade so all
// `crate::platform_impl::ohos::*` / `crate::platform_impl::*` paths are
// unchanged:
//
// - `event_loop`: EventLoop/Proxy/WindowTarget, input-event translation,
//   run_loop dispatch, theme/cursor/monitor shared helpers.
// - `window`: Window (builder attrs → setters → drop), WindowId, the
//   windowStatusChange state mirror registry, scancode stubs.
// - `monitor`: MonitorHandle/VideoMode — per-display handles over the
//   openharmony-ability display enumeration (multi-display, issue #106).
// - `keycodes`: OHOS keycode → tao Key/KeyLocation mapping.
//
// NOTE: the former `decor_watch` module (per-window set_inner_size decor
// self-correction) was removed by issue Eulogizethesun/tauri#97 — set_inner_size
// now dispatches through the precise ArkTS-side `resize-inner` bridge call
// (getWindowProperties snapshot) and needs no post-hoc correction.

/// N-API main-thread `Env` captured from a NAPI entry point (see
/// [`set_ohos_main_thread_env`]). `openharmony-ability` #150 removed the
/// process-global thread-local env helper; the embedding runtime captures the
/// `Env` it receives in its NAPI init function and hands it to tao here so the
/// exit chain can issue synchronous bridge calls (`terminate`).
static OHOS_MAIN_THREAD_ENV: std::sync::atomic::AtomicPtr<std::ffi::c_void> =
  std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// Records the N-API main-thread `Env` for later synchronous bridge calls.
/// Called once by the embedding runtime from its NAPI initialization entry.
/// tao clears it through [`clear_ohos_main_thread_env`] after terminating the
/// app on exit; if it was never set, the exit chain still emits
/// `Event::LoopDestroyed` but skips `terminate` with a warning.
pub fn set_ohos_main_thread_env(env: &openharmony_ability::napi_ohos::Env) {
  OHOS_MAIN_THREAD_ENV.store(
    env.raw() as *mut std::ffi::c_void,
    std::sync::atomic::Ordering::Release,
  );
}

/// Clears the recorded N-API main-thread `Env`. Called by tao after the exit
/// chain terminates the app so a stale pointer cannot outlive the N-API
/// environment; idempotent.
pub fn clear_ohos_main_thread_env() {
  OHOS_MAIN_THREAD_ENV.store(std::ptr::null_mut(), std::sync::atomic::Ordering::Release);
}

/// Returns the recorded N-API main-thread `Env`, if one has been captured.
pub(crate) fn ohos_main_thread_env() -> Option<openharmony_ability::napi_ohos::Env> {
  let raw = OHOS_MAIN_THREAD_ENV.load(std::sync::atomic::Ordering::Acquire);
  if raw.is_null() {
    None
  } else {
    Some(openharmony_ability::napi_ohos::Env::from_raw(raw as *mut _))
  }
}

mod event_loop;
mod keycodes;
mod monitor;
mod window;

pub use event_loop::{DeviceId, EventLoop, EventLoopProxy, EventLoopWindowTarget, KeyEventExtra};
pub use monitor::{MonitorHandle, VideoMode};
pub use window::{
  drain_destroy_failures, keycode_from_scancode, keycode_to_scancode, OHOSWindowKind, OsError,
  PlatformSpecificWindowBuilderAttributes,
};

pub(crate) use event_loop::PlatformSpecificEventLoopAttributes;
pub(crate) use window::{Window, WindowId};

pub(crate) use crate::icon::NoIcon as PlatformIcon;
