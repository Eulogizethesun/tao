use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc;
use std::sync::Arc;

use openharmony_ability::arkui::arkui_input_binding::UIInputToolType;
use openharmony_ability::xcomponent::{
  Action, MouseAction, MouseButton as OhosMouseButton, TouchEvent,
};
use openharmony_ability::{
  ime::KeyboardStatus, ArkUiInputEvent, CursorUntracked, Event as MainEvent, GesturePhase,
  ImeEvent, InputEvent, MouseInputData, OpenHarmonyApp, OpenHarmonyWaker, XComponentInputEvent,
};
use openharmony_ability_plugin_app_control::AppControlExt;

use crate::dpi::{PhysicalPosition, PhysicalSize};
use crate::error;
use crate::event::{self, ElementState, Force, StartCause};
use crate::event_loop::{self, ControlFlow, ThemeReceipt};
use crate::keyboard::{Key, KeyCode, KeyLocation, ModifiersState};
use crate::monitor;
use crate::window::{self, Theme};

use super::keycodes::{to_location, to_logical, to_physical};
use super::monitor::MonitorHandle;
use super::window::{
  drain_destroy_confirmations, drain_ready_pending_window_ops, WindowId, WINDOW_MIRRORS,
};

pub(crate) static HAS_FOCUS: AtomicBool = AtomicBool::new(true);

/// App-level theme override (issue 5, 5.2 theme backfill).
/// `set_theme(Some)` writes an explicit override; `set_theme(None)` writes FOLLOW (follow system).
/// `theme()` reads this override: on FOLLOW it falls back to `app.config().color_mode`
/// (continuously refreshed by the ConfigChanged event, reflecting system truth, no
/// manual backfill needed). Global rather than per-window, because OHOS setColorMode
/// is itself global (not window-level).
pub(crate) const THEME_OVERRIDE_LIGHT: u8 = 0;
pub(crate) const THEME_OVERRIDE_DARK: u8 = 1;
pub(crate) const THEME_OVERRIDE_FOLLOW: u8 = 2;
pub(crate) static APP_THEME_OVERRIDE: AtomicU8 = AtomicU8::new(THEME_OVERRIDE_FOLLOW);

/// Effective theme (override if set, else system color_mode) encoded for the
/// ThemeChanged dispatch guard (issue Eulogizethesun/tauri#108). u8 pairs with
/// the THEME_OVERRIDE_* constants' Light=0/Dark=1 encoding.
const EFFECTIVE_THEME_LIGHT: u8 = 0;
const EFFECTIVE_THEME_DARK: u8 = 1;
const EFFECTIVE_THEME_UNSEEDED: u8 = 2;
static LAST_EFFECTIVE_THEME: AtomicU8 = AtomicU8::new(EFFECTIVE_THEME_UNSEEDED);

/// #180(a) (design D7): the window id currently recorded as focused -- the
/// shared change-edge snapshot read by both focus sources (the per-window
/// `MainEvent::WindowFocusChanged` edges emitted by ArkTS
/// `WindowManager.registerFocusTracking`, and the per-UIAbility stage
/// GainedFocus/LostFocus arms). [`NO_FOCUSED_WINDOW_ID`] = none. Scope note
/// (review R20): the
/// edge rules built on this snapshot -- a gain edge (focused=true, last!=W)
/// pairs-clears the previous holder before the gain, a loss edge only
/// applies when W is the recorded holder, and same-state duplicate edges are
/// swallowed (zero WindowEvents) -- are implemented by the per-window path
/// only (`EventLoop::handle_pending_window_focus`), with the stage arms
/// participating through the same record so cross-path duplicate edges dedup
/// against it (`EventLoop::handle_gained_focus` stores gain -> window id;
/// `EventLoop::handle_lost_focus` clears the snapshot ->
/// [`NO_FOCUSED_WINDOW_ID`] only when the window is the recorded holder (and
/// blurs it only while its mirror focused bit is still set, so a missing
/// mirror entry still clears the snapshot), blurs an already-cleared
/// snapshot's still-focused mirror bit without touching the snapshot, and
/// leaves another holder's snapshot and HAS_FOCUS alone for a duplicate/stale
/// stage LostFocus (still blurring that window's own still-focused mirror
/// bit) -- except when the holder was gained through per-window focus tracking
/// ([`LAST_FOCUS_FROM_WINDOW_TRACKING`]) and is a SubWindow (or its mirror is
/// gone): a sub-window holder outlives the stage loss of the main instance, so
/// a stage LostFocus is then the app-level loss that must blur that holder and
/// clear HAS_FOCUS as well. An independent UIAbility holder has its own stage
/// and focus lifetime, so another instance's stage LostFocus does not release
/// it. A destroyed holder is released by `EventLoop::forget_destroyed_focus`.
/// Their semantics
/// remain asymmetric in one place: a stage GainedFocus over a
/// callback-focused holder does NOT pair-clear the old holder's focused bit.
/// A duplicate stage GainedFocus for the already-recorded holder is swallowed
/// like the other same-state duplicate edges (no second `Focused(true)`).
/// Read and written from the single-threaded run_loop dispatch only
/// -- Relaxed matches the HAS_FOCUS discipline.
///
/// The "none" sentinel is -1 rather than 0: 0 is the primary window's real
/// id, so 0 cannot double as "nothing focused" without conflating "main
/// window focused" with "nothing focused" (the stage gain/pair gate and the
/// same-state duplicate check compare against this snapshot, so a main-window
/// gain would look like a duplicate and a main-window loss like no holder).
const NO_FOCUSED_WINDOW_ID: i64 = -1;
static LAST_FOCUSED_WINDOW_ID: AtomicI64 = AtomicI64::new(NO_FOCUSED_WINDOW_ID);

/// Whether [`LAST_FOCUSED_WINDOW_ID`] was recorded by the per-window focus
/// tracking path (ArkTS `WindowManager.registerFocusTracking`) rather than by
/// a stage GainedFocus. A tracked SubWindow holder can remain recorded after
/// the primary instance's stage goes inactive, so a stage LostFocus for a
/// different window must then release it and clear HAS_FOCUS instead of leaving
/// the app-level bit stuck on. A tracked independent UIAbility holder has its
/// own stage/focus lifetime, so another instance's stage LostFocus leaves it
/// recorded (only that losing window's mirror bit is blurred if focused).
/// Reset to `false` whenever the snapshot is reset to [`NO_FOCUSED_WINDOW_ID`]
/// or written by `handle_gained_focus`. Relaxed, single-threaded run_loop
/// discipline like the snapshot itself.
static LAST_FOCUS_FROM_WINDOW_TRACKING: AtomicBool = AtomicBool::new(false);

/// Whether a freshly created window should seed its per-window focused mirror
/// bit: the app-level [`HAS_FOCUS`] is set and the shared focus snapshot names
/// this window, or names nothing and this is the primary window (id 0, which is
/// what stage focus events target today). A sub-window created while another
/// window holds focus therefore starts unfocused instead of inheriting
/// HAS_FOCUS.
pub(crate) fn window_seeds_focused(window_id: i64) -> bool {
  if !HAS_FOCUS.load(Ordering::Relaxed) {
    return false;
  }
  let last = LAST_FOCUSED_WINDOW_ID.load(Ordering::Relaxed);
  last == window_id || (last == NO_FOCUSED_WINDOW_ID && window_id == 0)
}

/// #180 (design D8): the last scale factor forwarded as
/// `ScaleFactorChanged`, stored as `f64::to_bits` (NaN-safe bitwise
/// comparison). Bitwise-equal repeats are swallowed; the first event forwards
/// (0-bits is not a representable scale, so the initial value reads as
/// unseeded). Mirrors the ThemeChanged edge detection
/// ([`LAST_EFFECTIVE_THEME`]) -- the two guards are independent and must not
/// interact.
static LAST_EFFECTIVE_SCALE: AtomicU64 = AtomicU64::new(0);

/// #180 (design D8): the ThemeChanged-style edge detector for scale factors --
/// returns `true` when the event must forward (first event or a real bitwise
/// change) and updates the snapshot; `false` swallows the repeat. Extracted
/// so the UT can drive the exact production guard.
fn scale_should_forward(new_scale: f64) -> bool {
  let bits = new_scale.to_bits();
  let prev = LAST_EFFECTIVE_SCALE.swap(bits, Ordering::Relaxed);
  prev != bits
}

/// Last dispatched rect per OHOS window id — (outer left, outer top, INNER
/// width, inner height; review R11) — used to split windowRectChange events
/// into Moved/Resized (issue Eulogizethesun/tauri#107). Mutex (not
/// thread_local) because lifecycle callbacks and the run_loop may dispatch
/// from different threads.
pub(crate) static LAST_DISPATCHED_RECTS: std::sync::LazyLock<
  std::sync::Mutex<std::collections::HashMap<i64, (i32, i32, i32, i32)>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Currently active keyboard modifiers, tracked from modifier key Down/Up
/// events (the NDK KeyEventData carries no modifier state; issue
/// Eulogizethesun/tauri#109). Read by the mouse/wheel handlers to populate the
/// deprecated `modifiers` field, and diffed on every key event to dispatch
/// `WindowEvent::ModifiersChanged`, and cleared (with ModifiersChanged) on
/// focus regain (issue Eulogizethesun/tauri#137). Mutex: XComponent input
/// callbacks and the run_loop focus handlers run on different threads.
static KEYBOARD_MODIFIERS: std::sync::Mutex<ModifiersState> =
  std::sync::Mutex::new(ModifiersState::empty());

/// Effective theme for the whole app: the explicit override when set, else the
/// system color_mode (Light for NoSet — matches `Window::theme`'s fallback).
/// Shared by `Window::theme()` and the ConfigChanged ThemeChanged dispatch.
pub(crate) fn effective_theme(app: &OpenHarmonyApp) -> Theme {
  use openharmony_ability::ColorMode;
  match APP_THEME_OVERRIDE.load(Ordering::Relaxed) {
    THEME_OVERRIDE_DARK => Theme::Dark,
    THEME_OVERRIDE_LIGHT => Theme::Light,
    _ => match app.config().color_mode {
      ColorMode::Dark => Theme::Dark,
      // Light or NoSet (no ConfigChanged received before startup) → Light.
      _ => Theme::Light,
    },
  }
}

/// Last known cursor position lives in the process-level cursor statics inside
/// openharmony-ability (screen-global vp, fed by the ArkTS `onMouse` handlers
/// of MainPage AND SubWindowPage via the `update_cursor_position` NAPI function --
/// ohos-cursor-passthrough D1/D2) and is read back through
/// `OpenHarmonyApp::cursor_position()` (physical px). Never-fed reads fail
/// with the typed untracked error -> `ExternalError::NotSupported` (D3/R5);
/// the NDK XComponent mouse path never fires while the cursor is over the
/// WebView (which covers the window), so it cannot be the tracking source.

/// Background tokio runtime for spawning async bridge calls (fire-and-forget).
///
/// `WindowClient` methods are `async` and return `Result<()>`. tao's window
/// operation APIs (e.g. `set_inner_size`) are synchronous and return `()` — they
/// cannot `.await`. `BridgeExecutor` wraps a `tokio::runtime::Handle` from a
/// dedicated background thread (`ohos-bridge-rt`) that drives a current-thread
/// runtime. Calling `spawn(future)` sends the future to that background thread
/// to be polled. The TSFN NonBlocking call inside `WindowClient` returns
/// immediately; the ArkTS callback runs on the main thread → no deadlock.
///
/// `tokio::runtime::Handle` is `Clone + Send + Sync`, so `BridgeExecutor` is
/// safely cloneable and can be stored in both `EventLoop` and `Window`.
#[derive(Clone)]
pub(crate) struct BridgeExecutor {
  handle: tokio::runtime::Handle,
}

impl BridgeExecutor {
  // pub(crate) (PR review fix T1): the deferred-seed UT in window.rs builds
  // its own executor to drive the enqueue/replay mechanic without a bridge
  // session.
  pub(crate) fn new() -> Self {
    // Panics here are acceptable: this runs exactly once during EventLoop
    // construction, before the app is functional or any recovery path
    // exists. A failure to build the tokio runtime or spawn its driver
    // thread leaves the bridge (and thus all async window operations)
    // unusable, so aborting is the only sane option.
    let runtime = tokio::runtime::Builder::new_current_thread()
      .enable_all()
      .build()
      .expect("Failed to create OHOS bridge runtime");
    let handle = runtime.handle().clone();
    std::thread::Builder::new()
      .name("ohos-bridge-rt".into())
      .spawn(move || runtime.block_on(std::future::pending::<()>()))
      .expect("Failed to spawn bridge runtime thread");
    Self { handle }
  }

  /// Spawn a fire-and-forget bridge call. The result is ignored.
  pub(crate) fn spawn<F>(&self, future: F)
  where
    F: std::future::Future<Output = ()> + Send + 'static,
  {
    self.handle.spawn(future);
  }
}

// Tracks currently pressed keys for repeat detection.
// When a Down event arrives for a key already in this set, it's a repeat.
thread_local! {
    static PRESSED_KEYS: RefCell<HashSet<i32>> = RefCell::new(HashSet::new());
}

thread_local! {
    // Last emitted cumulative pinch scale per window id. The platform reports
    // the scale relative to the gesture start (1.0), not a per-event delta, so
    // tao keeps the last emitted baseline for each window to derive the zoom
    // direction without dropping slow pinches or perturbing other windows.
    static PINCH_LAST_SCALE: RefCell<HashMap<i64, f64>> = RefCell::new(HashMap::new());
}

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct KeyEventExtra {}

/// Map an OHOS modifier keycode to its tao modifier bit (issue
/// Eulogizethesun/tauri#109). `None` for non-modifier keys. Both left/right
/// variants map to the same bit; `KeyLocation` still disambiguates them in
/// the key event itself.
fn keycode_as_modifier(
  keycode: openharmony_ability::xcomponent::KeyCode,
) -> Option<ModifiersState> {
  use openharmony_ability::xcomponent::KeyCode::*;

  let bit = match keycode {
    ShiftLeft | ShiftRight => ModifiersState::SHIFT,
    CtrlLeft | CtrlRight => ModifiersState::CONTROL,
    AltLeft | AltRight => ModifiersState::ALT,
    MetaLeft | MetaRight => ModifiersState::SUPER,
    _ => return None,
  };
  Some(bit)
}

/// Snapshot of the tracked keyboard modifiers (empty when the lock is
/// poisoned), used to populate the deprecated `modifiers` field on mouse and
/// wheel events (issue Eulogizethesun/tauri#109).
fn current_modifiers() -> ModifiersState {
  KEYBOARD_MODIFIERS
    .lock()
    .map(|modifiers| *modifiers)
    .unwrap_or_else(|poisoned| *poisoned.into_inner())
}

/// Live window ids from the mirror registry, with a window-0 fallback for
/// the pre-first-window phase. Dead mirrors (window dropped without
/// running `Drop`) are skipped — their events would only be dropped by
/// the runtime-wry id lookup anyway, and the entries themselves are
/// reaped lazily by the `MainEvent::WindowStatusChanged` arm. Shared by the
/// app-level broadcast arms (ConfigChanged's ScaleFactorChanged /
/// ThemeChanged).
fn live_window_ids() -> Vec<i64> {
  let ids: Vec<i64> = WINDOW_MIRRORS
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner())
    .iter()
    .filter(|(_, weak)| weak.strong_count() > 0)
    .map(|(id, _)| *id)
    .collect();
  if ids.is_empty() {
    vec![0]
  } else {
    ids
  }
}

/// Map an OHOS NDK MouseButton to tao's MouseButton.
///
/// Returns `None` for `NoneButton` (no meaningful button to report).
fn ohos_mouse_button_to_tao(button: OhosMouseButton) -> Option<event::MouseButton> {
  match button {
    OhosMouseButton::LeftButton => Some(event::MouseButton::Left),
    OhosMouseButton::RightButton => Some(event::MouseButton::Right),
    OhosMouseButton::MiddleButton => Some(event::MouseButton::Middle),
    OhosMouseButton::BackButton => Some(event::MouseButton::Other(4)),
    OhosMouseButton::ForwardButton => Some(event::MouseButton::Other(5)),
    OhosMouseButton::NoneButton => None,
  }
}

/// Dispatch `event` to the user handler stored in `cell`, if one is installed.
/// The `if let Some(ref mut h) = *cell.borrow_mut() { h(event) }` dance
/// appeared ~27 times across the input handlers and the `run_loop` dispatch —
/// this keeps it in one place (mirrors upstream android's
/// `call_event_handler!`).
macro_rules! call_event_handler {
  ($cell:expr, $event:expr) => {
    if let Some(ref mut handler) = *$cell.borrow_mut() {
      handler($event);
    }
  };
}

/// Emit a synthesized press+release key pair on `window_id`.
///
/// The IME handlers use this to mock physical key events where OHOS only
/// reports IME-level facts: Backspace/Enter edits arrive as IME events (no
/// key events at all), and keyboard Hide needs a synthetic Enter so web
/// engines commit their composition / fire blur.
fn emit_synthetic_key<T: 'static>(
  event_loop_cell: &Arc<RefCell<Option<Box<dyn FnMut(event::Event<T>) + 'static>>>>,
  window_id: window::WindowId,
  logical_key: Key<'static>,
  physical_key: KeyCode,
) {
  let _ = [ElementState::Pressed, ElementState::Released].map(|state| {
    call_event_handler!(
      event_loop_cell,
      event::Event::WindowEvent {
        window_id,
        event: event::WindowEvent::KeyboardInput {
          device_id: event::DeviceId(DeviceId(0)),
          event: event::KeyEvent {
            state,
            logical_key: logical_key.clone(),
            physical_key,
            platform_specific: KeyEventExtra {},
            repeat: false,
            location: KeyLocation::Standard,
            text: None,
          },
          is_synthetic: false,
        },
      }
    );
  });
}

/// Shared cursor-position read (physical px), used by both
/// `EventLoopWindowTarget::cursor_position` and `Window::cursor_position`.
/// Fed by the ArkTS `onMouse` handlers (MainPage AND SubWindowPage --
/// ohos-cursor-passthrough D2) via the `update_cursor_position` NAPI
/// function; the vp->physical conversion and the bit-unpacking of the process
/// statics live inside `OpenHarmonyApp::cursor_position` (issue #87 major-10)
/// -- see the CURSOR_POSITION note near the top of this file.
///
/// Untracked fail-safe contract (ohos-cursor-passthrough D3, R5 -- behavior
/// change): when no feed was ever recorded the read is the typed
/// `CursorUntracked` error, mapped here onto `ExternalError::NotSupported`
/// (the section 1.5 error-conversion constraint: single variant, no wrapping) --
/// NOT swallowed into `Ok((0,0))`, which was indistinguishable from a real
/// screen-origin feed. runtime-wry maps `NotSupported` to
/// `FailedToGetCursorPosition`, so the tauri command and the JS
/// `cursorPosition()` promise reject; app-side discipline (spec): catch ->
/// keep `set_ignore_cursor_events(true)`, only a hit-test match may set
/// touchable.
/// PR#28 review T28-10 (gate F11): process-global warn-once latch for the
/// untracked-cursor fail-safe below. Hoisted from a fn-local static to module
/// scope so the F11 UT can re-arm it -- device UTs share one process and
/// #[test]s run in parallel. In production the latch only "clears" by the
/// first feed arriving (after which the read succeeds and this branch never
/// fires again), so a single latch is sufficient; a UT reset merely re-opens
/// the one warn slot.
static UNTRACKED_CURSOR_WARNED: AtomicBool = AtomicBool::new(false);

pub(crate) fn cursor_position_from_app(
  app: &OpenHarmonyApp,
) -> Result<PhysicalPosition<f64>, error::ExternalError> {
  app
    .cursor_position()
    .map(|(x, y)| PhysicalPosition::new(x, y))
    .map_err(|CursorUntracked| {
      // PR#28 review T28-10: a polling caller hits this branch on every read
      // while no mouse feed has ever arrived -- warn once, then drop to debug,
      // so the hilog cannot be flooded. See UNTRACKED_CURSOR_WARNED (gate F11
      // hoisted the state to module scope for UT re-armability).
      if !UNTRACKED_CURSOR_WARNED.swap(true, Ordering::Relaxed) {
        log::warn!("cursor_position: untracked (no mouse feed ever recorded) → NotSupported");
      } else {
        log::debug!("cursor_position: untracked (no mouse feed ever recorded) → NotSupported");
      }
      error::ExternalError::NotSupported(error::NotSupportedError::new())
    })
}

/// Maps a tao theme to the OHOS color-mode request: (override mirror bits,
/// bridge color mode). Bridge contract: Dark=0, Light=1, NoSet=2.
fn theme_color_mode(theme: Option<Theme>) -> (u8, i32) {
  match theme {
    Some(Theme::Dark) => (THEME_OVERRIDE_DARK, 0),
    Some(Theme::Light) => (THEME_OVERRIDE_LIGHT, 1),
    None => (THEME_OVERRIDE_FOLLOW, 2),
  }
}

/// Shared set_theme (#145 shape): write the global override immediately (so
/// `theme()` reflects the intent), then submit the color-mode change through
/// the worker-safe [`openharmony_ability_plugin_app_control::AppControlClient`]
/// on the bridge executor. The client correlates the deferred ArkTS
/// `applicationContext.setColorMode` tick by request id, so late platform
/// failures roll [`APP_THEME_OVERRIDE`] back to FOLLOW and fire the optional
/// receipt `false`; a successful tick fires it `true`. No event-loop drain or
/// arrival-order queue is involved.
///
/// Returns `Err(reason)` only when no bridge client can be created at all
/// (no active session). With a receipt, that is a synchronous rejection:
/// the override is rolled back and the receipt fires `false` before the
/// return. A bare call keeps its legacy contract (intent mirror stands,
/// reason logged by the caller).
pub(crate) fn spawn_set_app_theme(
  app: &OpenHarmonyApp,
  executor: &BridgeExecutor,
  theme: Option<Theme>,
  receipt: Option<ThemeReceipt>,
) -> Result<(), String> {
  let (override_bits, mode_i32) = theme_color_mode(theme);
  APP_THEME_OVERRIDE.store(override_bits, Ordering::Relaxed);
  let client = match openharmony_ability_plugin_app_control::AppControlClient::new(app) {
    Ok(client) => client,
    Err(e) => {
      let reason = format!("app-control client unavailable: {:?}", e);
      if let Some(receipt) = receipt {
        APP_THEME_OVERRIDE.store(THEME_OVERRIDE_FOLLOW, Ordering::Relaxed);
        receipt(false);
      }
      return Err(reason);
    }
  };
  executor.spawn(async move {
    match client.set_color_mode(mode_i32).await {
      Ok(()) => {
        if let Some(receipt) = receipt {
          receipt(true);
        }
      }
      Err(e) => {
        log::error!(
          "[tao-ohos] setColorMode failed on the deferred ArkTS tick — rolling the theme override back to follow-system: {:?}",
          e
        );
        APP_THEME_OVERRIDE.store(THEME_OVERRIDE_FOLLOW, Ordering::Relaxed);
        if let Some(receipt) = receipt {
          receipt(false);
        }
      }
    }
  });
  Ok(())
}

/// Shared monitor_from_point: hit-test the point against every display's
/// bounds in the global coordinate space (positions from ArkTS Display.x/y,
/// issue Eulogizethesun/tauri#106 — previously only the default display's
/// bounds at (0,0) were tested). Used by both
/// `EventLoopWindowTarget::monitor_from_point` and `Window::monitor_from_point`.
pub(crate) fn monitor_from_point_for_app(
  app: &OpenHarmonyApp,
  x: f64,
  y: f64,
) -> Option<MonitorHandle> {
  MonitorHandle::from_point(app, x, y)
}

pub struct EventLoop<T: 'static> {
  pub(crate) openharmony_app: OpenHarmonyApp,
  window_target: Arc<event_loop::EventLoopWindowTarget<T>>,
  user_events_sender: mpsc::Sender<T>,
  user_events_receiver: Arc<RefCell<mpsc::Receiver<T>>>,
  event_loop: Arc<RefCell<Option<Box<dyn FnMut(event::Event<T>) + 'static>>>>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct PlatformSpecificEventLoopAttributes {
  pub(crate) openharmony_app: Option<OpenHarmonyApp>,
}

impl Default for PlatformSpecificEventLoopAttributes {
  fn default() -> Self {
    Self {
      openharmony_app: Default::default(),
    }
  }
}

/// Outcome of one exit-chain terminate attempt (design D9 / task 2.9).
#[derive(Debug, PartialEq, Eq)]
enum TerminateAttempt {
  /// `app.terminate` returned `Ok` -- stop retrying.
  Done,
  /// The bridge session was released before this `MainEvent` dispatch ran
  /// (e.g. the last Ability was destroyed by the system first). `app.terminate`
  /// goes through `with_main_thread_bridge`, whose endpoint is cleared on
  /// session release, so it cannot succeed right now -- but this is not
  /// terminal for the process: a new Ability can be created in the same
  /// process and attach a fresh session, whose next `MainEvent` completes the
  /// pending exit. Keep `p.exit` set; do not latch `terminated`. The
  /// process-global main-thread Env is left untouched too (the fresh session
  /// publishes its own Env from `tauri_init_plugins` once it is ready).
  SessionGone,
  /// `app.terminate` failed transiently -- retry on the next `MainEvent`
  /// while the per-session retry budget lasts.
  Retry,
  /// The retry budget (`MAX_TERMINATE_RETRIES`) for the current bridge
  /// session generation is spent: `app.terminate` is not invoked on this
  /// `MainEvent`. Not terminal either -- `p.exit` stays set and `terminated`
  /// is not latched, so a later session generation (fresh budget) or a
  /// released session (`SessionGone`) is still handled.
  RetriesExhausted,
}

/// Upper bound for `TerminateAttempt::Retry` per bridge session generation so
/// a persistent terminate error cannot re-run on every `MainEvent` forever
/// (review finding: unbounded retry). The budget resets when a new session
/// generation attaches (or the session is observed gone), so an exhausted
/// generation never blocks the exit chain of a later session.
const MAX_TERMINATE_RETRIES: u32 = 10;

impl<T: 'static> EventLoop<T> {
  pub(crate) fn new(attributes: &PlatformSpecificEventLoopAttributes) -> Self {
    let (user_events_sender, user_events_receiver) = mpsc::channel();

    let openharmony_app = attributes.openharmony_app.as_ref().expect(
      "An `OpenHarmonyApp` as passed to lib is required to create an `EventLoop` on \
             OpenHarmony or HarmonyNext",
    );

    let bridge_executor = BridgeExecutor::new();

    Self {
      openharmony_app: openharmony_app.clone(),
      window_target: Arc::new(event_loop::EventLoopWindowTarget {
        p: EventLoopWindowTarget {
          app: openharmony_app.clone(),
          bridge_executor,
          exit: Cell::new(false),
          terminated: Cell::new(false),
          loop_destroyed_sent: Cell::new(false),
          terminate_retries: Cell::new(0),
          terminate_generation: Cell::new(None),
          session_gone_logged: Cell::new(false),
          _marker: PhantomData,
        },
        _marker: PhantomData,
      }),
      user_events_sender,
      user_events_receiver: Arc::new(RefCell::new(user_events_receiver)),
      event_loop: Arc::new(RefCell::new(None)),
    }
  }

  pub(crate) fn window_target(&self) -> &event_loop::EventLoopWindowTarget<T> {
    &*self.window_target
  }

  // TODO: For input event, we need some real examples to test it
  // Phase 4 (design.md D5): input events carry the window id of the render
  // surface that produced them (from render()'s `window_id` param). Only the
  // primary instance owns an XComponent (spawned UIAbility windows mount
  // their webview through the WindowManager multi-root path and their content
  // input is consumed by ArkWeb), so in practice this is 0 — the routing is
  // plumbed from the source instead of hardcoded.
  fn handle_input_event(
    event_loop_cell: &Arc<RefCell<Option<Box<dyn FnMut(event::Event<T>) + 'static>>>>,
    window_id: i64,
    event: &InputEvent,
  ) {
    let window_id = window::WindowId(WindowId(window_id));
    #[allow(unreachable_patterns)]
    match event {
      InputEvent::XComponent(XComponentInputEvent::Touch(motion_event)) => {
        let device_id = event::DeviceId(DeviceId(motion_event.device_id as _));
        let action = motion_event.event_type;

        let phase = match motion_event.event_type {
          TouchEvent::Down => Some(event::TouchPhase::Started),
          TouchEvent::Up => Some(event::TouchPhase::Ended),
          TouchEvent::Move => Some(event::TouchPhase::Moved),
          TouchEvent::Cancel => Some(event::TouchPhase::Cancelled),
          _ => None,
        };

        if let Some(phase) = phase {
          for pointer in motion_event.touch_points.iter() {
            let position = PhysicalPosition {
              x: pointer.x as _,
              y: pointer.y as _,
            };
            trace!(
              "Input event {device_id:?}, {action:?}, loc={position:?}, \
                                 pointer={pointer:?}"
            );

            call_event_handler!(
              event_loop_cell,
              event::Event::WindowEvent {
                window_id,
                event: event::WindowEvent::Touch(event::Touch {
                  device_id,
                  phase,
                  location: position,
                  id: pointer.id as u64,
                  force: Some(Force::Normalized(pointer.force as f64)),
                }),
              }
            );
          }
        }
      }
      InputEvent::XComponent(XComponentInputEvent::Mouse(mouse_event)) => {
        Self::handle_mouse_event(event_loop_cell, window_id, mouse_event);
      }
      InputEvent::XComponent(XComponentInputEvent::Hover(hovered)) => {
        // #145 upgraded ohos-xcomponent-binding (0.6.3), whose MouseAction
        // dropped HoverEnter/HoverLeave; pointer enter/leave now arrives on
        // the dedicated hover stream. Map it to the same CursorEntered /
        // CursorLeft events the old hover mouse actions produced.
        let device_id = event::DeviceId(DeviceId(0));
        let hover_event = if *hovered {
          event::WindowEvent::CursorEntered { device_id }
        } else {
          event::WindowEvent::CursorLeft { device_id }
        };
        call_event_handler!(
          event_loop_cell,
          event::Event::WindowEvent {
            window_id,
            event: hover_event,
          }
        );
      }
      InputEvent::ArkUi(ArkUiInputEvent::Axis(axis_event)) => {
        // #145 input surface: axis data is the owned snapshot in
        // AxisEventData (pointer + deltas + scroll_step), and the type is
        // #[non_exhaustive] without a public constructor, so pass the
        // decomposed fields to the handler (also keeps it unit-testable).
        Self::handle_axis_event(
          event_loop_cell,
          window_id,
          axis_event.pointer.tool_type,
          axis_event.delta_x,
          axis_event.delta_y,
          axis_event.pinch_scale,
          axis_event.phase,
        );
      }
      InputEvent::XComponent(XComponentInputEvent::Key(key)) => {
        let keycode = key.code;
        {
          let state = match key.action {
            Action::Down => event::ElementState::Pressed,
            Action::Up => event::ElementState::Released,
            _ => event::ElementState::Released,
          };

          // Detect key repeat: if a Down event arrives for a key already
          // in the pressed set, it's an auto-repeat from holding the key.
          let key_raw = keycode as i32;
          let repeat = PRESSED_KEYS.with(|keys| {
            let mut keys = keys.borrow_mut();
            match key.action {
              Action::Down => !keys.insert(key_raw), // false if already present → repeat
              Action::Up => {
                keys.remove(&key_raw);
                false
              }
              _ => false,
            }
          });

          // Modifier tracking (issue Eulogizethesun/tauri#109): the NDK
          // KeyEventData carries no modifier state, so derive it from the
          // modifier keycodes themselves and dispatch ModifiersChanged on
          // transitions (before the key event, matching other backends).
          // Transition-gated: pressing the pair's other side (ShiftLeft then
          // ShiftRight) does not change the modifier set — no redundant
          // ModifiersChanged is dispatched, only the key event.
          if let Some(modifier) = keycode_as_modifier(keycode) {
            if let Ok(mut modifiers) = KEYBOARD_MODIFIERS.lock() {
              // ModifiersState is bitflags: insert/remove return (), so probe
              // membership first to detect an actual state transition.
              let changed = match state {
                event::ElementState::Pressed => {
                  let newly_held = !modifiers.contains(modifier);
                  modifiers.insert(modifier);
                  newly_held
                }
                event::ElementState::Released => {
                  let was_held = modifiers.contains(modifier);
                  modifiers.remove(modifier);
                  was_held
                }
              };
              if changed {
                // Route by the same event source's window id as the
                // KeyboardInput dispatch below (Phase 4 design.md D5): the
                // modifier state itself is app-level, but the transition
                // notification belongs to the window that received the key,
                // so a spawned UIAbility's modifier press must not land on
                // the main window (O10-1).
                call_event_handler!(
                  event_loop_cell,
                  event::Event::WindowEvent {
                    window_id,
                    event: event::WindowEvent::ModifiersChanged(*modifiers),
                  }
                );
              }
            }
          }

          let physical_key = to_physical(keycode);
          let logical_key = to_logical(keycode);

          call_event_handler!(
            event_loop_cell,
            event::Event::WindowEvent {
              window_id,
              event: event::WindowEvent::KeyboardInput {
                device_id: event::DeviceId(DeviceId(key.device_id as _)),
                event: event::KeyEvent {
                  state,
                  physical_key,
                  logical_key,
                  location: to_location(keycode),
                  repeat,
                  text: None,
                  platform_specific: KeyEventExtra {},
                },
                is_synthetic: false,
              },
            }
          );
        }
      }
      InputEvent::Ime(data) => match data {
        ImeEvent::TextInputEvent(s) => {
          call_event_handler!(
            event_loop_cell,
            event::Event::WindowEvent {
              window_id,
              event: event::WindowEvent::ReceivedImeText(s.text.clone()),
            }
          );
        }
        ImeEvent::BackspaceEvent(_) => {
          // No physical key events exist for IME edits — mock Backspace so
          // web engines / GUI toolkits can react to the deletion.
          emit_synthetic_key(
            event_loop_cell,
            window_id,
            Key::Backspace,
            KeyCode::Backspace,
          );
        }
        ImeEvent::EnterEvent(_) => {
          // Same as Backspace: mock an Enter key press.
          emit_synthetic_key(event_loop_cell, window_id, Key::Enter, KeyCode::Enter);
        }
        ImeEvent::ImeStatusEvent(s) => match s {
          KeyboardStatus::Hide => {
            // Mock an Enter key press so egui/web engines receive a key event
            // and trigger their onblur/commit behavior on keyboard hide.
            emit_synthetic_key(event_loop_cell, window_id, Key::Enter, KeyCode::Enter);
          }
          _ => {
            warn!("Unknown openharmony_ability ime status event {s:?}")
          }
        },
        // #145 IME surface extras (preview composition, forward delete,
        // cursor/selection/extend actions). tao has no matching WindowEvent
        // for these; the committed text still arrives via TextInputEvent and
        // backspace/enter keep their synthetic-key mapping above.
        ImeEvent::PreviewTextEvent { .. }
        | ImeEvent::FinishPreviewEvent
        | ImeEvent::DeleteForwardEvent(_)
        | ImeEvent::MoveCursorEvent(_)
        | ImeEvent::SelectionEvent { .. }
        | ImeEvent::ExtendActionEvent(_) => {}
      },
      _ => {
        warn!("Unknown openharmony_ability input event {event:?}")
      }
    }
  }

  /// Handle mouse events from the OHOS NDK, converting them to tao WindowEvents.
  /// `window_id` is the routed window (from the originating input event,
  /// Phase 4 design.md D5).
  fn handle_mouse_event(
    event_loop_cell: &Arc<RefCell<Option<Box<dyn FnMut(event::Event<T>) + 'static>>>>,
    window_id: window::WindowId,
    mouse_event: &MouseInputData,
  ) {
    // Use device_id 0 for mouse, consistent across events.
    let device_id = event::DeviceId(DeviceId(0));

    match mouse_event.action {
      MouseAction::Move => {
        // Cursor tracking is NOT done here: the NDK mouse callback never fires
        // while the cursor is over the WebView. See the CURSOR_POSITION note
        // near the top of this file.
        let position = PhysicalPosition {
          x: mouse_event.x as f64,
          y: mouse_event.y as f64,
        };
        call_event_handler!(
          event_loop_cell,
          event::Event::WindowEvent {
            window_id,
            event: event::WindowEvent::CursorMoved {
              device_id,
              position,
              modifiers: current_modifiers(),
            },
          }
        );
      }
      MouseAction::Press => {
        if let Some(button) = ohos_mouse_button_to_tao(mouse_event.button) {
          call_event_handler!(
            event_loop_cell,
            event::Event::WindowEvent {
              window_id,
              event: event::WindowEvent::MouseInput {
                device_id,
                state: ElementState::Pressed,
                button,
                modifiers: current_modifiers(),
              },
            }
          );
        }
      }
      MouseAction::Release => {
        if let Some(button) = ohos_mouse_button_to_tao(mouse_event.button) {
          call_event_handler!(
            event_loop_cell,
            event::Event::WindowEvent {
              window_id,
              event: event::WindowEvent::MouseInput {
                device_id,
                state: ElementState::Released,
                button,
                modifiers: current_modifiers(),
              },
            }
          );
        }
      }
      MouseAction::None => {
        // Ignore None events
      }
      // ohos-xcomponent-binding 0.6.3: hover transitions moved to the
      // dedicated XComponentInputEvent::Hover stream; Cancel (behind the
      // binding's api-18 feature, not enabled here) has no tao event.
      #[allow(unreachable_patterns)]
      _ => {}
    }
  }

  /// Handle axis (scroll wheel) events from the OHOS ArkUI runtime.
  /// `window_id` is the routed window (from the originating input event,
  /// Phase 4 design.md D5). `pinch_scale` is the touchpad two-finger pinch
  /// factor (`None` when the axis event carries no pinch axis) and
  /// `pinch_phase` its gesture lifecycle phase when the system reports one.
  fn handle_axis_event(
    event_loop_cell: &Arc<RefCell<Option<Box<dyn FnMut(event::Event<T>) + 'static>>>>,
    window_id: window::WindowId,
    tool_type: UIInputToolType,
    delta_x: f64,
    delta_y: f64,
    pinch_scale: Option<f64>,
    pinch_phase: Option<GesturePhase>,
  ) {
    // Since #145 the source enum moved: the ANI/ArkUI runtime reports a
    // touchpad as the input *tool* type (UIInputSourceType only carries
    // Mouse/TouchScreen/Key/Joystick), so the pixel-vs-line decision keys off
    // the tool type.
    let device_id = event::DeviceId(DeviceId(0));
    let is_touchpad = tool_type == UIInputToolType::Touchpad;

    // Emit scroll wheel event.
    // Use PixelDelta for touchpad (pixel-based), LineDelta for mouse wheel (line-based).
    if delta_x != 0.0 || delta_y != 0.0 {
      let delta = if is_touchpad {
        event::MouseScrollDelta::PixelDelta(PhysicalPosition {
          x: delta_x,
          y: delta_y,
        })
      } else {
        event::MouseScrollDelta::LineDelta(delta_x as f32, delta_y as f32)
      };

      call_event_handler!(
        event_loop_cell,
        event::Event::WindowEvent {
          window_id,
          event: event::WindowEvent::MouseWheel {
            device_id,
            delta,
            phase: event::TouchPhase::Moved,
            modifiers: current_modifiers(),
          },
        }
      );
    }

    // Pinch zoom synthesis: a touchpad pinch axis carries a cumulative
    // `pinch_scale` (1.0 = no change relative to the gesture start, >1.0 = zoom
    // in, <1.0 = zoom out). Emit the per-event direction as a Ctrl+MouseWheel
    // line delta so web engines interpret the pinch as zoom, matching the
    // desktop Ctrl+wheel convention. The ArkUI gesture stream
    // (set_touch_input_delivery) is never enabled by tao, so the pinch axis
    // in AxisEventData is the only pinch source. Axis events without a pinch
    // scale (e.g. a plain two-finger scroll in the same window) return below
    // before any pinch-phase processing, leaving any pinch baseline untouched
    // rather than treating the scroll as the end of the pinch (the ability
    // populates a gesture phase on any continuous axis event, so the phase
    // alone cannot distinguish scroll from pinch).
    let Some(pinch_scale) = pinch_scale else {
      return;
    };
    if let Some(zoom_delta) = Self::pinch_zoom_delta(window_id.0 .0, pinch_scale, pinch_phase) {
      call_event_handler!(
        event_loop_cell,
        event::Event::WindowEvent {
          window_id,
          event: event::WindowEvent::MouseWheel {
            device_id,
            delta: event::MouseScrollDelta::LineDelta(0.0, zoom_delta),
            phase: event::TouchPhase::Moved,
            modifiers: current_modifiers() | ModifiersState::CONTROL,
          },
        }
      );
    }
  }

  /// Derive one zoom-wheel tick from the cumulative pinch scale reported by
  /// the system. Returns `None` when the event carries no pinch scale (the
  /// caller returns before reaching here), when the gesture Start/End/Cancel
  /// is processed without a tick, when the scale is not finite/positive on a
  /// non-Start event, or when the ratio against the per-window baseline has
  /// not moved past the 0.001 noise threshold. The baseline is kept per
  /// window and is advanced only when a tick is emitted (or by a new-gesture
  /// reset below), so slow pinches accumulate until they cross the threshold
  /// and other windows' events never reset it.
  /// - Start: records the reported scale as baseline, or 1.0 when the scale
  ///   is not finite/positive; emits no tick.
  /// - End/Cancel: clears the window's baseline; emits no tick.
  /// - Phase-less events (no Start/End bracket): when a non-1.0 baseline
  ///   (>0.001 away from 1.0) is held and the event returns to 1.0, it is
  ///   treated as the start of a new gesture when the platform omitted
  ///   Start/End (baseline resets to 1.0, no tick). A phase-less event that
  ///   moves toward 1.0 on the same side of 1.0 as a non-1.0 baseline is also
  ///   treated as a new-gesture start (baseline resets to the reported scale,
  ///   no tick): a new gesture's first report is often above/below 1.0 rather
  ///   than exactly 1.0, and comparing it with the old baseline would emit a
  ///   tick with the wrong direction. A genuine direction reversal within one
  ///   phase-less gesture therefore resumes emitting once the scale crosses
  ///   1.0; reverse ticks on the same side are skipped.
  /// - Update: a bracketed gesture's Update reports always compare against
  ///   the previous scale through the ratio below, so a same-side direction
  ///   reversal inside one gesture emits reverse ticks normally.
  /// Otherwise a ratio above 1.001 emits +1, below 0.999 emits -1 (advancing
  /// the baseline to the reported scale), and anything in between emits None
  /// with the baseline unchanged.
  fn pinch_zoom_delta(window_id: i64, scale: f64, phase: Option<GesturePhase>) -> Option<f32> {
    match phase {
      Some(GesturePhase::Start) => {
        let baseline = if scale.is_finite() && scale > 0.0 {
          scale
        } else {
          1.0
        };
        PINCH_LAST_SCALE.with(|last| {
          last.borrow_mut().insert(window_id, baseline);
        });
        None
      }
      Some(GesturePhase::End | GesturePhase::Cancel) => {
        PINCH_LAST_SCALE.with(|last| {
          last.borrow_mut().remove(&window_id);
        });
        None
      }
      _ => {
        if !(scale.is_finite() && scale > 0.0) {
          return None;
        }
        // Only phase-less reports use the update stream as a new-gesture
        // probe: a gesture whose Start/End was omitted shows up as a report
        // snapping back toward 1.0 (or moving toward 1.0 on the same side).
        // A real Update belongs to a bracketed gesture whose cumulative scale
        // can legitimately reverse direction, so it always uses the ratio.
        let can_restart_gesture = phase.is_none();
        PINCH_LAST_SCALE.with(|last| {
          let mut baselines = last.borrow_mut();
          let previous = baselines.get(&window_id).copied().unwrap_or(1.0);
          if can_restart_gesture
            && (previous - 1.0).abs() > 0.001
            && (scale - 1.0).abs() <= 0.001
          {
            baselines.insert(window_id, 1.0);
            return None;
          }
          if can_restart_gesture
            && (previous - 1.0).abs() > 0.001
            && (scale - 1.0).abs() > 0.001
            && (previous > 1.0) == (scale > 1.0)
            && (scale - 1.0).abs() < (previous - 1.0).abs()
          {
            baselines.insert(window_id, scale);
            return None;
          }
          let ratio = scale / previous;
          if ratio > 1.0 + 0.001 {
            baselines.insert(window_id, scale);
            Some(1.0)
          } else if ratio < 1.0 - 0.001 {
            baselines.insert(window_id, scale);
            Some(-1.0)
          } else {
            None
          }
        })
      }
    }
  }

  /// Drop the per-window pinch baseline when a window is destroyed so the
  /// thread-local table does not retain dead window ids.
  fn clear_pinch_baseline(window_id: i64) {
    PINCH_LAST_SCALE.with(|last| {
      last.borrow_mut().remove(&window_id);
    });
  }

  /// Destroy-time cleanup for a window that is gone (system `WindowDestroy`):
  /// dispatches `CloseRequested`, clears the window's pinch baseline and focus
  /// snapshot/blur, then dispatches `Destroyed`. Extracted so tests exercise
  /// the real destroy path instead of calling the cleanup helpers directly.
  fn handle_window_destroy(
    event_loop_cell: &Arc<RefCell<Option<Box<dyn FnMut(event::Event<T>) + 'static>>>>,
    window_id: i64,
  ) {
    call_event_handler!(
      event_loop_cell,
      event::Event::WindowEvent {
        window_id: window::WindowId(WindowId(window_id)),
        event: event::WindowEvent::CloseRequested,
      }
    );
    Self::clear_pinch_baseline(window_id);
    Self::forget_destroyed_focus(event_loop_cell, window_id);
    call_event_handler!(
      event_loop_cell,
      event::Event::WindowEvent {
        window_id: window::WindowId(WindowId(window_id)),
        event: event::WindowEvent::Destroyed,
      }
    );
  }

  /// Handle `MainEvent::PrepareToTerminate` (the 2in1/tablet Ability
  /// pre-termination probe — `UIAbility.onPrepareToTerminate` on API 12-14 /
  /// `onPrepareToTerminateAsync` on API 15+): forward the cancellable probe to
  /// the embedder so it can record its decision on `answer` before any
  /// teardown. Extracted so tests exercise the real probe dispatch (including
  /// the PC/2in1 `onPrepareToTerminate` path) without a live ability.
  fn handle_prepare_to_terminate(
    event_loop_cell: &Arc<RefCell<Option<Box<dyn FnMut(event::Event<T>) + 'static>>>>,
    answer: &openharmony_ability::TerminateAnswer,
  ) {
    call_event_handler!(event_loop_cell, event::Event::PrepareToTerminate { answer });
  }

  /// Handle `MainEvent::WindowCloseRequested` (the deferred close path:
  /// title-bar ✕ on API 15+ via `windowWillClose`, and the ability's
  /// `requestWindowClose` interceptor chain — including the close handoff
  /// after an accepted `PrepareToTerminate` probe on PC/2in1): route by the
  /// real OHOS window id so downstream runtimes see a normal tao close.
  fn handle_window_close_requested(
    event_loop_cell: &Arc<RefCell<Option<Box<dyn FnMut(event::Event<T>) + 'static>>>>,
    window_id: i64,
  ) {
    call_event_handler!(
      event_loop_cell,
      event::Event::WindowEvent {
        window_id: window::WindowId(WindowId(window_id)),
        event: event::WindowEvent::CloseRequested,
      }
    );
  }

  /// Dispatches `LoopDestroyed` at most once, returning `true` when this call
  /// delivered it. Shared by `MainEvent::Destroy` and the `ControlFlow::Exit`
  /// path so an Exit retry after a failed terminate never delivers
  /// `LoopDestroyed` twice, and a Destroy after Exit is swallowed.
  fn dispatch_loop_destroyed_once(
    loop_destroyed_sent: &Cell<bool>,
    event_loop_cell: &Arc<RefCell<Option<Box<dyn FnMut(event::Event<T>) + 'static>>>>,
  ) -> bool {
    if loop_destroyed_sent.replace(true) {
      return false;
    }
    call_event_handler!(event_loop_cell, event::Event::LoopDestroyed);
    true
  }

  /// Runs one exit-chain terminate attempt with the session terminal check
  /// (design D9 / task 2.9): when the bridge session has already been released
  /// the synchronous bridge endpoint is gone, so `terminate` can never succeed
  /// right now and the attempt reports `SessionGone` (the loop keeps `p.exit`
  /// set and retries once a fresh session is active again).
  ///
  /// The retry budget is tracked per bridge session generation: when the
  /// active session's generation differs from `generation` (a new session
  /// attached, possibly without any `MainEvent` observing the gap), the
  /// counter starts from 0 for that session. Once `retries` reaches
  /// `MAX_TERMINATE_RETRIES` the `terminate` closure is not invoked and
  /// `RetriesExhausted` is returned until a new generation attaches.
  fn terminate_attempt(
    app: &OpenHarmonyApp,
    retries: &Cell<u32>,
    generation: &Cell<Option<u64>>,
    terminate: impl FnOnce() -> openharmony_ability::napi_ohos::Result<()>,
  ) -> TerminateAttempt {
    let current = app
      .with_active_bridge_session(|bridge| Ok(bridge.session_generation()))
      .ok();
    Self::terminate_attempt_with_generation(retries, generation, current, terminate)
  }

  /// Pure retry-budget state machine behind `terminate_attempt`: `current` is
  /// the active bridge session generation (`None` when no session is active,
  /// which reports `SessionGone` without touching the budget). The dispatch
  /// layer (not this pure function) resets `retries` / `generation` and emits
  /// the one-shot deferred-terminate debug log on `SessionGone`. Kept separate
  /// so host tests can exercise `Retry` / `RetriesExhausted` and the
  /// per-generation reset without a live N-API bridge session.
  fn terminate_attempt_with_generation(
    retries: &Cell<u32>,
    generation: &Cell<Option<u64>>,
    current: Option<u64>,
    terminate: impl FnOnce() -> openharmony_ability::napi_ohos::Result<()>,
  ) -> TerminateAttempt {
    let current = match current {
      Some(value) => value,
      None => return TerminateAttempt::SessionGone,
    };
    if generation.get() != Some(current) {
      generation.set(Some(current));
      retries.set(0);
    }
    if retries.get() >= MAX_TERMINATE_RETRIES {
      return TerminateAttempt::RetriesExhausted;
    }
    match terminate() {
      Ok(()) => TerminateAttempt::Done,
      Err(e) => {
        log::warn!("[tao-ohos] terminate failed: {:?}", e);
        retries.set(retries.get().saturating_add(1));
        TerminateAttempt::Retry
      }
    }
  }

  /// Handle `MainEvent::LostFocus` (a per-UIAbility stage event,
  /// StageEventType::INACTIVE -- the ability currently emits `window_id` 0 for
  /// the primary instance). Routes the blur write through the shared focus
  /// snapshot so a cross-path duplicate does not emit a second `Focused(false)`,
  /// and keeps the app-level HAS_FOCUS bit consistent:
  /// - recorded holder (`last == window_id`): blur only while its mirror bit
  ///   still reports focused, clear the snapshot (cleared even if the mirror
  ///   entry is missing so a missed mirror write cannot leave the snapshot
  ///   stuck), and clear HAS_FOCUS;
  /// - empty snapshot (`last == NO_FOCUSED_WINDOW_ID`): clear HAS_FOCUS (the
  ///   app-level loss edge, including a duplicate of an already-handled
  ///   per-window blur), and blur the mirror bit without touching the
  ///   snapshot when a gain never reached the snapshot;
  /// - another holder (`last` is some other window): leave the snapshot and
  ///   HAS_FOCUS alone -- the other window still holds focus and its duplicate
  ///   gain edge would be swallowed -- but still blur `window_id` when its own
  ///   mirror bit is focused, so a stale stage LostFocus does not leave that
  ///   window's mirror/focused events out of sync. Exception: when the holder
  ///   was gained through per-window focus tracking
  ///   ([`LAST_FOCUS_FROM_WINDOW_TRACKING`]) and the tracked holder is a
  ///   SubWindow (or its mirror is gone): a sub-window holder can outlive the
  ///   primary stage's inactive report, so this stage loss IS the app-level
  ///   loss: clear HAS_FOCUS, blur the tracked holder (when its mirror bit
  ///   still reports focused), blur `window_id` when its own mirror bit is
  ///   focused, and reset the snapshot and its source flag. A tracked
  ///   independent UIAbility holder has its own stage/focus lifetime and is
  ///   left recorded (only `window_id` is blurred when stale).
  fn handle_lost_focus(
    event_loop_cell: &Arc<RefCell<Option<Box<dyn FnMut(event::Event<T>) + 'static>>>>,
    window_id: i64,
  ) {
    let last = LAST_FOCUSED_WINDOW_ID.load(Ordering::Relaxed);
    let focused = super::window::mirror_focused_bit(window_id);
    if last == window_id {
      HAS_FOCUS.store(false, Ordering::Relaxed);
      if focused {
        Self::apply_blur(event_loop_cell, window_id);
      }
      LAST_FOCUSED_WINDOW_ID.store(NO_FOCUSED_WINDOW_ID, Ordering::Relaxed);
      LAST_FOCUS_FROM_WINDOW_TRACKING.store(false, Ordering::Relaxed);
    } else if last == NO_FOCUSED_WINDOW_ID {
      HAS_FOCUS.store(false, Ordering::Relaxed);
      if focused {
        Self::apply_blur(event_loop_cell, window_id);
      }
      LAST_FOCUS_FROM_WINDOW_TRACKING.store(false, Ordering::Relaxed);
    } else if LAST_FOCUS_FROM_WINDOW_TRACKING.load(Ordering::Relaxed)
      && super::window::mirror_window_kind(last) != Some(super::window::OHOSWindowKind::UIAbility)
    {
      HAS_FOCUS.store(false, Ordering::Relaxed);
      if super::window::mirror_focused_bit(last) {
        Self::apply_blur(event_loop_cell, last);
      }
      if focused {
        Self::apply_blur(event_loop_cell, window_id);
      }
      LAST_FOCUSED_WINDOW_ID.store(NO_FOCUSED_WINDOW_ID, Ordering::Relaxed);
      LAST_FOCUS_FROM_WINDOW_TRACKING.store(false, Ordering::Relaxed);
    } else if focused {
      Self::apply_blur(event_loop_cell, window_id);
    }
  }

  /// Handle MainEvent::GainedFocus (a per-UIAbility-instance stage event,
  /// StageEventType::ACTIVE — the ability currently always emits
  /// `window_id` 0 for stage events; Phase 4 design.md D5): mark focus, clear
  /// the tracked modifier set, and dispatch Focused(true) routed to that
  /// window id. Extracted from the run_loop arm for direct testing (Review R21
  /// / issue Eulogizethesun/tauri#137).
  fn handle_gained_focus(
    event_loop_cell: &Arc<RefCell<Option<Box<dyn FnMut(event::Event<T>) + 'static>>>>,
    window_id: i64,
  ) {
    // Deduplicate the two focus sources: the main window (id 0) receives a
    // stage ACTIVE from the UIAbility and a per-window WINDOW_ACTIVE from
    // `registerFocusTracking`. Whichever edge lands first records the window
    // as the focused holder with HAS_FOCUS set; a duplicate gain for that
    // same window from the other source is swallowed (no second
    // Focused(true)). A gain for a different window still forwards.
    if LAST_FOCUSED_WINDOW_ID.load(Ordering::Relaxed) == window_id
      && HAS_FOCUS.load(Ordering::Relaxed)
    {
      return;
    }
    HAS_FOCUS.store(true, Ordering::Relaxed);
    // #173: mirror the per-window focused bit through WINDOW_MIRRORS (miss
    // tolerated -- the window may have dropped between event and write).
    super::window::set_mirror_focused(window_id, true);
    // #180(a) (design D7): sync the shared change-edge snapshot so the sub-window
    // drain path and this stage path dedup duplicate edges against the same
    // record (cross-path repeats are swallowed the same way).
    LAST_FOCUSED_WINDOW_ID.store(window_id, Ordering::Relaxed);
    LAST_FOCUS_FROM_WINDOW_TRACKING.store(false, Ordering::Relaxed);
    // Modifier state is tracked from key events (issue #109); a window
    // that regained focus may have missed modifier releases while
    // unfocused — start clean rather than trust a stale set.
    // Review R21 (issue #137): the clear must be observable — when the
    // tracked set was non-empty, dispatch ModifiersChanged(empty)
    // BEFORE Focused(true) (same ordering as the Windows backend's
    // gain_active_focus: update_modifiers precedes Focused; and as
    // this file's key path: ModifiersChanged precedes the key event).
    // Without it, event listeners keep the stale set while the
    // deprecated `modifiers` field on mouse events reads empty.
    //
    // The LOST-focus edge deliberately does NOT clear/dispatch
    // (unlike Windows lose_active_focus / macOS windowDidResignKey):
    // the reset must be observable by the regaining window to restore
    // listener/tao consistency, and this regain-side notification
    // alone achieves that. Note (tao#26 review, second round): this is
    // NOT justified by "an unfocused window receives no input" —
    // mouse/axis pointer events are routed by SOURCE window with no
    // focus filter and read the process-global current_modifiers(),
    // so an unfocused window can still observe the stale set through
    // the deprecated `modifiers` field (e.g. hover-delivered
    // CursorMoved/scroll); only key events are focus-bound.
    //
    // Cross-window sticky-modifier limitation (tao#26 review follow-up):
    // KEYBOARD_MODIFIERS is process-global, so the set tracked under the
    // previously focused window stays live after it loses focus. When a
    // (possibly different) window regains focus, that stale set is what it
    // inherits — and if non-empty, this empty ModifiersChanged is the very
    // first event on the focus path, before Focused(true), whether or not
    // it ever held those modifiers. Residual exposure until that reset:
    // pointer events landing on any window — focused or not — between the
    // stale set's last update and the next GainedFocus report the stale
    // set in their deprecated `modifiers` field. ModifiersChanged
    // LISTENERS are unaffected (they only ever saw the events that built
    // the set); the next GainedFocus's reset is the single correction
    // point.
    let had_modifiers = {
      let mut prev = ModifiersState::empty();
      if let Ok(mut modifiers) = KEYBOARD_MODIFIERS.lock() {
        prev = *modifiers;
        *modifiers = ModifiersState::empty();
      }
      !prev.is_empty()
    };
    if had_modifiers {
      call_event_handler!(
        event_loop_cell,
        event::Event::WindowEvent {
          window_id: window::WindowId(WindowId(window_id)),
          event: event::WindowEvent::ModifiersChanged(ModifiersState::empty()),
        }
      );
    }
    call_event_handler!(
      event_loop_cell,
      event::Event::WindowEvent {
        window_id: window::WindowId(WindowId(window_id)),
        event: event::WindowEvent::Focused(true),
      }
    );
  }

  /// #180(a) (design D7): the single blur write face -- per-window mirror bit
  /// (#173 write face) + the `Focused(false)` event. Shared by the stage
  /// LostFocus arm (which additionally clears the app-level HAS_FOCUS bit)
  /// and the sub-window drain's paired-blur synthesis (which must NOT touch
  /// HAS_FOCUS -- the ability may still hold focus, and the pair is completed
  /// by the immediately following gain on the new window). Extracted so the
  /// two callers cannot drift.
  fn apply_blur(
    event_loop_cell: &Arc<RefCell<Option<Box<dyn FnMut(event::Event<T>) + 'static>>>>,
    window_id: i64,
  ) {
    // #173: mirror the per-window focused bit (miss tolerated -- same
    // unregister-vs-backfill timing as the other mirror bits).
    super::window::set_mirror_focused(window_id, false);
    call_event_handler!(
      event_loop_cell,
      event::Event::WindowEvent {
        window_id: window::WindowId(WindowId(window_id)),
        event: event::WindowEvent::Focused(false),
      }
    );
  }

  /// #180(a) (design D7): consume one drained `notify_window_focus` edge
  /// (SubWindowPage windowEvent WINDOW_ACTIVE/WINDOW_INACTIVE) with change-edge
  /// dedup against [`LAST_FOCUSED_WINDOW_ID`] plus paired-blur synthesis:
  ///
  /// - gain edge (`focused=true`, last!=W): first pair-clear the previous
  ///   holder P=last (mirror bit + `Focused(false)`) -- ONLY when P still
  ///   reports `focused=true` (a holder already blurred by a real stage event
  ///   must not be double-blurred) -- then the regular gain path
  ///   ([`Self::handle_gained_focus`], which also syncs the snapshot), then
  ///   mark the snapshot as window-tracking-owned
  ///   ([`LAST_FOCUS_FROM_WINDOW_TRACKING`]).
  /// - loss edge (`focused=false`, last==W): the blur write face (only while
  ///   the mirror bit still reports focused) + snapshot ->
  ///   [`NO_FOCUSED_WINDOW_ID`] and app-level `HAS_FOCUS` -> false. An
  ///   independent UIAbility window (NativeWindowAbility, no stage events)
  ///   reports focus only through this per-window path, so its loss edge is
  ///   the only place that can clear `HAS_FOCUS`; clearing it here is also
  ///   correct for the primary window because a loss edge for the recorded
  ///   holder means no window holds focus (a subsequent gain sets it again).
  ///   The snapshot clears even when the mirror entry is missing so a missed
  ///   mirror write cannot leave it stuck.
  /// - same-state edges (`focused=true` && last==W; `focused=false` &&
  ///   last!=W): swallowed -- zero WindowEvents, zero mirror writes.
  fn handle_pending_window_focus(
    event_loop_cell: &Arc<RefCell<Option<Box<dyn FnMut(event::Event<T>) + 'static>>>>,
    window_id: i64,
    focused: bool,
  ) {
    let last = LAST_FOCUSED_WINDOW_ID.load(Ordering::Relaxed);
    if focused {
      if last == window_id {
        // Duplicate gain edge (e.g. ArkTS re-reporting WINDOW_ACTIVE for the
        // window it already recorded as focused) -- swallow.
        return;
      }
      // Pair semantics: the previous holder must not keep a stale focused bit
      // when ArkTS fast-switches and only reports the new ACTIVE (no
      // INACTIVE for P). Gate on the mirror bit so an already-blurred holder
      // is not double-blurred.
      if last != NO_FOCUSED_WINDOW_ID && super::window::mirror_focused_bit(last) {
        Self::apply_blur(event_loop_cell, last);
      }
      Self::handle_gained_focus(event_loop_cell, window_id);
      LAST_FOCUS_FROM_WINDOW_TRACKING.store(true, Ordering::Relaxed);
    } else {
      if last != window_id {
        // Stale/unknown blur edge: the recorded holder is someone else (or
        // nothing) -- swallow so a replayed INACTIVE cannot double-blur.
        return;
      }
      // Only blur while the holder still reports focused; clear the snapshot
      // regardless so a missing mirror entry cannot leave it stuck.
      if super::window::mirror_focused_bit(window_id) {
        Self::apply_blur(event_loop_cell, window_id);
      }
      HAS_FOCUS.store(false, Ordering::Relaxed);
      LAST_FOCUSED_WINDOW_ID.store(NO_FOCUSED_WINDOW_ID, Ordering::Relaxed);
      LAST_FOCUS_FROM_WINDOW_TRACKING.store(false, Ordering::Relaxed);
    }
  }

  /// Release the shared focus snapshot when a window is destroyed: if
  /// `window_id` is the recorded holder, blur it (only while its mirror bit
  /// still reports focused, matching [`Self::apply_blur`]'s callers), clear
  /// the app-level [`HAS_FOCUS`] bit, and reset the snapshot and its source
  /// flag so a recycled or surviving id cannot inherit stale focus state.
  fn forget_destroyed_focus(
    event_loop_cell: &Arc<RefCell<Option<Box<dyn FnMut(event::Event<T>) + 'static>>>>,
    window_id: i64,
  ) {
    if LAST_FOCUSED_WINDOW_ID.load(Ordering::Relaxed) != window_id {
      return;
    }
    if super::window::mirror_focused_bit(window_id) {
      Self::apply_blur(event_loop_cell, window_id);
    }
    HAS_FOCUS.store(false, Ordering::Relaxed);
    LAST_FOCUSED_WINDOW_ID.store(NO_FOCUSED_WINDOW_ID, Ordering::Relaxed);
    LAST_FOCUS_FROM_WINDOW_TRACKING.store(false, Ordering::Relaxed);
  }

  pub fn run<F>(self, event_handler: F) -> ()
  where
    F: 'static + FnMut(event::Event<T>, &event_loop::EventLoopWindowTarget<T>, &mut ControlFlow),
  {
    // Leak the EventLoop on purpose: OHOS is callback-driven — `run` returns
    // immediately after registering the handler (the main thread must be
    // handed back to ArkTS), but the stored handler stays reachable from the
    // ArkTS lifecycle callbacks for the entire lifetime of the ability, i.e.
    // long after the caller's stack frame is gone. This is a singleton
    // semantic: exactly one EventLoop per process, never dropped (tao issue
    // #84, item 4).
    let event_looper = Box::leak(Box::new(self));
    event_looper.run_return(event_handler);
  }

  /// Registers `event_handle` and returns immediately — OHOS is callback
  /// driven, so unlike other platforms this neither pumps events nor returns
  /// on `ControlFlow::Exit` (which instead terminates the ability; see the
  /// exit check at the end of the `run_loop` dispatch below). The shared
  /// `EventLoopExtRunReturn` trait is cfg'd out on OHOS, so this is only
  /// reached through `run` — hence the `'static` bound.
  pub fn run_return<F>(&mut self, mut event_handle: F) -> i32
  where
    F: 'static + FnMut(event::Event<T>, &event_loop::EventLoopWindowTarget<T>, &mut ControlFlow),
  {
    let mut control_flow = ControlFlow::default();
    let target = self.window_target.clone();

    // `event_handle` is `'static` (the only caller is `run`, and OHOS is
    // excluded from the shared `EventLoopExtRunReturn` trait), so the boxed
    // closure satisfies the `'static` handler slot directly. The transmute
    // this used to rely on was unsound: that trait permits non-`'static`
    // closures, whose captures could be freed while the permanently stored
    // handler is still reachable (tao issue #84, item 1).
    let handle: Box<dyn FnMut(event::Event<T>)> = Box::new(move |e| {
      event_handle(e, &*target, &mut control_flow);
      // We need to dispatch it after every event callbacks.
      event_handle(event::Event::MainEventsCleared, &*target, &mut control_flow);
      // Propagate a handler-set `ControlFlow::Exit` to the platform
      // exit check at the end of each MainEvent dispatch. Without this
      // the check is dead code: nothing else ever writes `exit`, so the
      // terminate branch below was unreachable (tao issue #84).
      if control_flow == ControlFlow::Exit {
        target.p.exit.set(true);
      }
    });
    self.event_loop.replace(Some(handle));

    // Snapshot the shared cells as `'static` clones so the dispatch closure passed
    // to `run_loop` (which requires `F: FnMut(MainEvent) + 'static`) captures no
    // borrows of `self`.
    let event_loop_cell = self.event_loop.clone();
    let user_events_rx = self.user_events_receiver.clone();
    let window_target = self.window_target.clone();
    let app = self.openharmony_app.clone();

    app.clone().run_loop(move |event| {
      // Design D2 confirmation channel (a): destroy requests issued through
      // `Window::close` that resolved Ok (including the idempotent
      // already-gone ack) come back here as synthesized Destroyed events, so
      // the embedding runtime's confirmation executor also runs for paths
      // where the ArkTS `WindowDestroy` event loopback (channel (b)) cannot
      // fire (window already destroyed on the ArkTS side -> nothing left to
      // report). Idempotent downstream: a `WindowDestroy` for the same window
      // is absorbed by the executor's remove-or-early-exit.
      for confirmed_id in drain_destroy_confirmations() {
        Self::clear_pinch_baseline(confirmed_id);
        Self::forget_destroyed_focus(&event_loop_cell, confirmed_id);
        call_event_handler!(
          event_loop_cell,
          event::Event::WindowEvent {
            window_id: window::WindowId(WindowId(confirmed_id)),
            event: event::WindowEvent::Destroyed,
          }
        );
      }

      // Issue 7: replay window ops queued against independent/sub windows,
      // and surface any creation handshake that settled with a failure. The
      // failed window never exists on the ArkTS side, so queued ops were
      // discarded by the drain; dispatch the same cleanup/Destroyed signal the
      // embedding runtime uses to drop its window record instead of leaving a
      // wrapper whose creation can never complete.
      for failed_id in drain_ready_pending_window_ops(&app) {
        log::warn!(
          "[tao-ohos] window {} creation failed (registered = false); dropping window",
          failed_id
        );
        Self::clear_pinch_baseline(failed_id);
        Self::forget_destroyed_focus(&event_loop_cell, failed_id);
        call_event_handler!(
          event_loop_cell,
          event::Event::WindowEvent {
            window_id: window::WindowId(WindowId(failed_id)),
            event: event::WindowEvent::Destroyed,
          }
        );
      }

      match event {
        MainEvent::SurfaceCreate { .. } => {
          call_event_handler!(event_loop_cell, event::Event::NewEvents(StartCause::Init));
          call_event_handler!(event_loop_cell, event::Event::Resumed);
        }
        MainEvent::SurfaceDestroy { .. } => {
          call_event_handler!(event_loop_cell, event::Event::Suspended);
        }
        MainEvent::WindowResize { .. } => {
          // Consumed without dispatch (review R19 follow-up, issue
          // Eulogizethesun/tauri#135). This event has two sources with
          // different metrics, and neither is a trustworthy Resized source:
          //
          // - windowSizeChange measures the OUTER rect on decorated
          //   windows — the wrong metric for tao's client-area Resized
          //   contract — and every physical resize pairs it with a
          //   windowRectChange, so the inner-sized ContentRectChange
          //   Resized (review R11) already covers it.
          // - XComponent on_surface_changed measures the component's OWN
          //   surface, which equals the window's drawable area only when
          //   the component fills the page. Its window_id is plumbed from
          //   the ArkTS component's windowId prop (DefaultXComponent
          //   defaults it to 0), so the ability demo's SubWindowPage (a
          //   non-fullscreen second XComponent in its own window, mounted
          //   with the default id) had its surface changes dispatched as
          //   main-window Resized — the misroute this drop eliminates. On
          //   resizes it is redundant
          //   with the paired ContentRectChange Resized (same drawable
          //   metric) — dispatching it adds at best a duplicate.
          //
          // The main window's initial rect arrives via the ArkTS post-load
          // seed (NativeAbility / BridgeHost both seed windowId 0), Float
          // sub-windows' via their own post-load seed (they register no
          // windowSizeChange at all).
          //
          // RESIDUAL GAP (tao#27 review; device-probed 2026-10-12 on the
          // pre-#27 installed build — its event chain is byte-identical
          // to this arm's parent and still dispatched Resized here
          // unconditionally): a drawable-only change such as
          // setDecorations(false) on the main window
          // (setWindowDecorVisible extends the page into the title-bar
          // area; the window rect itself is unchanged) delivers NOTHING
          // on the webview stack — zero Resized, and the inner-rect
          // cache (inner_rect_for; production writers are the
          // windowRectChange closure plus the one-time post-load seed)
          // stays stale until the next rect-changing event. Probe (2in1
          // HAD-W32, CDP + hilog): the toggle executed (WMSDecor) and
          // the webview area grew by exactly the decor-chrome height
          // within ~20ms (WebviewSurface onAreaChange), while
          // innerSize() kept the stale value and no Resized fired; the
          // in-run setSize control fired exactly one inner-metric
          // Resized per round, so the pipeline was live, and a post-
          // toggle setSize healed the cache — the source of the missing
          // signal is that the XComponent surface source produced no
          // Event::WindowResize there (architecturally dormant in
          // webview apps: the Web overlays the render node,
          // MainPage.ets) and windowRectChange never fired (outer rect
          // unchanged). So for tauri/webview apps this drop removed no
          // decor-toggle signal; XComponent-rendering consumers (where
          // the surface source is live — the misroute above) may lose a
          // decor-toggle Resized there — unprobed. The stale-cache
          // defect predates and is independent of this drop: restoring
          // the surface-source dispatch would not heal it
          // (tauri-runtime-wry discards the Resized payload and re-reads
          // inner_size) and would reintroduce the misroute. Correct fix
          // (follow-up, not blocking): push a synthetic rect change from
          // the ArkTS side when the drawable actually changes — e.g. the
          // setDecorations path or the WebviewSurface onAreaChange hook
          // — carrying a fresh getWindowProperties().drawableRect
          // through the existing windowRectChange channel, which feeds
          // both the cache and this loop's ContentRectChange dedup (the
          // resize-inner bridge already reads live decor state: its
          // chrome arithmetic was 0 while decor was hidden, probe
          // round 4).
        }
        MainEvent::WindowRedraw(_interval) => {
          // #145: the redraw event carries no window id — it is the primary
          // XComponent frame callback (the id-0 bootstrap UIAbility window's
          // render surface). Native XComponents in every other window (Float
          // sub-windows, spawned UIAbility windows) emit SubWindowRedraw with
          // their own window id (arm below).
          call_event_handler!(
            event_loop_cell,
            event::Event::RedrawRequested(window::WindowId(WindowId(0)))
          );
        }
        MainEvent::SubWindowRedraw { window_id, .. } => {
          // Native XComponent frame callbacks from any window other than the
          // id-0 bootstrap window carry the owning window id; route the redraw
          // request to that window.
          call_event_handler!(
            event_loop_cell,
            event::Event::RedrawRequested(window::WindowId(WindowId(window_id)))
          );
        }
        MainEvent::ContentRectChange(content_rect) => {
          // Propagate as Resized so tauri's resize handler fires and calls
          // webview.set_bounds() with the new window dimensions.
          // Phase 3 (design.md D6): route by content_rect.window_id (populated by the
          // window_rect_change lifecycle closure from the ArkTS-wrapped windowId).
          //
          // Issue Eulogizethesun/tauri#107: windowRectChange covers position AND
          // size, but this arm only ever dispatched Resized, so WindowEvent::Moved
          // never fired. Diff against the last dispatched rect per window:
          // - position change → Moved, size change → Resized (both when both);
          // - first rect for a window seeds the cache and still dispatches the
          //   legacy Resized (sub-windows have no XComponent surface, so
          //   this event is their only initial-size signal);
          // - degenerate rects (minimize/hide collapse to 0×0) only update the
          //   cache — dispatching Resized(0,0) would corrupt downstream bounds.
          //
          // Review R11 (issue #97 follow-up): Resized now carries the INNER
          // (drawable) size, matching tao's cross-platform contract ("the
          // client area's new dimensions", event.rs — Windows reads the WM_SIZE
          // client rect, macOS the NSView frame) while Moved keeps the OUTER
          // window position (macOS likewise uses the NSWindow frame for Moved).
          // The size comes from the app's inner-rect cache: the
          // window_rect_change closure stores this same event's drawableRect
          // BEFORE dispatching ContentRectChange (same closure, same thread),
          // so this always reads the current event's inner size. It falls back
          // to the outer rect only while no readable drawable has ever
          // arrived; the pair-in/pair-out cache contract plus the ArkTS
          // post-load seed keep that fallback consistent.
          let window_id = content_rect.window_id;
          let (left, top) = (content_rect.rect.left, content_rect.rect.top);
          // Degeneracy (minimize/hide) is checked on the OUTER rect — the
          // inner cache may still hold the last non-degenerate drawable.
          let outer_degenerate = content_rect.rect.width <= 0 || content_rect.rect.height <= 0;
          let inner = app.inner_rect_for(window_id);
          let (width, height) = (inner.width, inner.height);
          let degenerate = outer_degenerate || width <= 0 || height <= 0;
          // Review R19 follow-up (issue Eulogizethesun/tauri#135): recover
          // from a poisoned lock instead of skipping the insert — skipping
          // made prev=None read as "first event" and re-dispatched a
          // duplicate Resized, the exact bug this dedup cache exists to
          // prevent. into_inner is sound: the map itself is still valid
          // memory; the poisoning panic (if any) happened elsewhere.
          let prev = LAST_DISPATCHED_RECTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(window_id, (left, top, width, height));
          match prev {
            None => {
              if !degenerate {
                let size = PhysicalSize::new(width as _, height as _);
                call_event_handler!(
                  event_loop_cell,
                  event::Event::WindowEvent {
                    window_id: window::WindowId(WindowId(window_id)),
                    event: event::WindowEvent::Resized(size),
                  }
                );
              }
            }
            Some((prev_left, prev_top, prev_width, prev_height)) if !degenerate => {
              if (prev_left, prev_top) != (left, top) {
                call_event_handler!(
                  event_loop_cell,
                  event::Event::WindowEvent {
                    window_id: window::WindowId(WindowId(window_id)),
                    event: event::WindowEvent::Moved(PhysicalPosition::new(left, top)),
                  }
                );
              }
              if (prev_width, prev_height) != (width, height) {
                let size = PhysicalSize::new(width as _, height as _);
                call_event_handler!(
                  event_loop_cell,
                  event::Event::WindowEvent {
                    window_id: window::WindowId(WindowId(window_id)),
                    event: event::WindowEvent::Resized(size),
                  }
                );
              }
            }
            _ => {}
          }
        }
        // Phase 4 (design.md D5): focus is a per-UIAbility-instance stage
        // event, and the ability currently emits `window_id` 0 for stage
        // events, so this arm addresses the primary window. Per-window focus
        // for sub-windows and independent UIAbility windows arrives through
        // `MainEvent::WindowFocusChanged` below. HAS_FOCUS stays a single
        // app-level bit: both focus sources set it on a forwarded gain and
        // clear it on the recorded holder's loss (stage LostFocus or the
        // per-window loss edge), so independent UIAbility windows that never
        // receive stage events still keep it accurate. The helper also
        // performs the R21 stale-modifier reset (issue #137) before
        // Focused(true).
        MainEvent::GainedFocus { window_id } => {
          Self::handle_gained_focus(&event_loop_cell, window_id)
        }
        // #145: per-window focus (0 = main window) reported by ArkTS
        // `WindowManager.registerFocusTracking` -> `onWindowFocusChange`.
        // Independent NativeWindowAbility windows share the main stage's
        // run loop, so this is the only per-window focus source that keeps
        // working while the main stage is alive. It runs through the same
        // change-edge dedup + paired-blur synthesis as the stage arms.
        MainEvent::WindowFocusChanged { window_id, focused } => {
          Self::handle_pending_window_focus(&event_loop_cell, window_id, focused)
        }
        MainEvent::LostFocus { window_id } => {
          // Phase 4 (design.md D5): mirror of GainedFocus — the ability
          // currently emits `window_id` 0 for stage events (the primary
          // window's id). HAS_FOCUS is the shared app-level bit cleared here
          // when this stage held focus (see handle_lost_focus).
          //
          // The modifier set is deliberately NOT cleared or dispatched here
          // (rationale at handle_gained_focus): the process-global
          // KEYBOARD_MODIFIERS keeps the losing window's set until the next
          // GainedFocus dispatches the empty ModifiersChanged reset.
          // Cross-window sticky-modifier limitation (tao#26 review
          // follow-up, second round): until that reset, pointer events
          // routed by source window (hover/move/scroll, no focus filter)
          // still report the stale set via the deprecated `modifiers`
          // field — including on not-yet-refocused windows; the next
          // focus gainer is the correction point.
          //
          // #180(a) (design D7): blur/snapshot updates go through the shared
          // focus edge record so a stage LostFocus duplicate of an already
          // handled per-window blur (or a stale loss for a non-holder) does
          // not dispatch a second Focused(false) or clobber the live holder.
          Self::handle_lost_focus(&event_loop_cell, window_id);
        }
        MainEvent::ConfigChanged(config) => {
          // Configuration changes are app-level (EnvironmentCallback), not tied to a
          // specific window. Broadcast to every live window like ThemeChanged
          // below (scale is app-global on OHOS; WINDOW_MIRRORS covers main +
          // spawned UIAbility + sub-windows, with a window-0 fallback
          // before any window exists). Each window gets its own
          // `new_inner_size` slot so one handler's adjustment cannot leak
          // into the next window's event. The size is the window's OWN inner
          // rect (`inner_rect_for`, the same source as the Resized dispatch
          // in the ContentRectChange arm above — issue Eulogizethesun/tauri#97),
          // not the primary's geometry broadcast to everyone: a spawned window or a
          // sub-window must be offered its own drawable size to resize to.
          // Degradation: `inner_rect_for` returns (0,0,0,0) before a window's
          // first readable windowRectChange, so fall back to the app-level
          // content rect then (the same pre-geometry degradation the Resized
          // path tolerates).
          // #180 (design D8): the broadcast is edge-guarded -- a bitwise-equal
          // repeat (ConfigChanged storms that leave the effective scale
          // untouched) forwards nothing, first event forwards (0-bits reads
          // as unseeded). Mirrors the ThemeChanged guard below; the two edge
          // detectors are independent.
          //
          // S1-061 fix wave (config-driven edge + composite payload): the
          // pre-fix guard keyed on `app.scale()` alone -- the live NDK
          // `GetDefaultDisplayScaledDensity` display value -- which no
          // user-reachable setting moves (round-4..7 device evidence: the
          // `显示大小` setting changes VPR only; the `字体大小` setting
          // changes this event's Configuration only), so the guard swallowed
          // every real change and `onScaleChanged` never fired. The edge key
          // and the payload are now the composite
          // `app.scale() * config.font_size_scale`: the density leg keeps
          // the original payload source, the font-scale leg reads the
          // ARRIVED Configuration (not re-queried), so font-size changes
          // forward. Divergence disclosed: `Window::scale_factor()` keeps
          // returning the bare display density (upstream tao contract keeps
          // font size out of scale_factor, and flipping the getter would
          // couple every LogicalSize conversion to the font setting), so
          // the event reports the composite while later reads report the
          // density. Still not covered (remains disclosed): `显示大小` /
          // VPR changes forward nothing -- neither leg moves. The debug
          // line below is the fix-wave probe: one line per dispatched
          // ConfigChanged carrying both legs plus the decision,
          // separating the "NDK source value never moves" / "NAPI
          // callback never arrived" hypotheses the round-7 zero-probe
          // could not.
          let font_scale = config.font_size_scale;
          let density = app.scale() as f64;
          let composite = density * font_scale;
          let forward = scale_should_forward(composite);
          debug!(
            "ConfigChanged: font_size_scale={}, app.scale()={}, composite={}, forward={}",
            font_scale, density, composite, forward
          );
          if forward {
            let app_rect = app.content_rect();
            for wid in live_window_ids() {
              let inner = app.inner_rect_for(wid);
              let (width, height) = if inner.width > 0 && inner.height > 0 {
                (inner.width, inner.height)
              } else {
                (app_rect.width, app_rect.height)
              };
              let mut size = PhysicalSize::new(width as _, height as _);
              call_event_handler!(
                event_loop_cell,
                event::Event::WindowEvent {
                  window_id: window::WindowId(WindowId(wid)),
                  event: event::WindowEvent::ScaleFactorChanged {
                    new_inner_size: &mut size,
                    scale_factor: composite,
                  },
                }
              );
            }
          }
          // Issue Eulogizethesun/tauri#108: onConfigurationUpdate → ConfigChanged
          // carries the new colorMode (app.config() is already updated by the
          // lifecycle closure before dispatch), but ThemeChanged was never
          // dispatched — apps had to poll theme(). Emit ThemeChanged when the
          // EFFECTIVE theme (override-aware, same source as `Window::theme`)
          // changed. First event seeds the baseline (theme is unknowable before
          // any ConfigChanged — initial color_mode is NoSet), so it also emits;
          // apps re-applying the current theme on that first event is harmless.
          // Dispatched to every live window (theme is app-global on OHOS; the
          // registry covers main + sub-windows).
          let theme = effective_theme(&app);
          let theme_bits = match theme {
            Theme::Dark => EFFECTIVE_THEME_DARK,
            Theme::Light => EFFECTIVE_THEME_LIGHT,
          };
          let prev_bits = LAST_EFFECTIVE_THEME.swap(theme_bits, Ordering::Relaxed);
          if prev_bits != theme_bits {
            // Live mirrors only — same filter as the ScaleFactorChanged
            // broadcast above (`live_window_ids`).
            for wid in live_window_ids() {
              call_event_handler!(
                event_loop_cell,
                event::Event::WindowEvent {
                  window_id: window::WindowId(WindowId(wid)),
                  event: event::WindowEvent::ThemeChanged(theme),
                }
              );
            }
          }
        }
        MainEvent::Start => {
          // WindowStageEventType::SHOWN (window visible to user). Forwarded as
          // Event::Resumed — tao's closest lifecycle signal to OHOS "window-shown".
          // Double Resumed (alongside SurfaceCreate/Resume) is acceptable; downstream
          // tauri RunEvent::Resumed handlers must be idempotent.
          // See openspec ohos-event-lifecycle-forward.
          call_event_handler!(event_loop_cell, event::Event::Resumed);
        }
        MainEvent::Resume { .. } => {
          call_event_handler!(event_loop_cell, event::Event::Resumed);
        }
        MainEvent::SaveState { .. } => {
          // onAbilitySaveState has no tao Event/StartCause equivalent (no Autosave
          // variant). Degraded: dropped with debug log. Apps must persist state via
          // tauri RunEvent::Exit/ExitRequested or custom logic.
          // See openspec ohos-event-lifecycle-forward.
          debug!(
            "SaveState has no tao Event equivalent; dropped (see ohos-event-lifecycle-forward)"
          );
        }
        MainEvent::Pause => {
          debug!("App Paused - stopped running");
          // TODO: This is incorrect - will be solved in https://github.com/rust-windowing/winit/pull/3897
          // self.running = false;
        }
        MainEvent::WindowCloseRequested { window_id } => {
          // #146: close requests are first-class events (the legacy
          // notifyWindowClose() queue and its drain are gone). Route by the
          // real OHOS window id so downstream runtimes see a normal tao
          // close.
          Self::handle_window_close_requested(&event_loop_cell, window_id);
        }
        MainEvent::WindowStatusChanged { window_id, status } => {
          // #146: system window status arrives as a first-class event; apply
          // it straight to the registered window mirror.
          let mirror = {
            let mut mirrors = WINDOW_MIRRORS
              .lock()
              .unwrap_or_else(|poisoned| poisoned.into_inner());
            match mirrors.get(&window_id) {
              Some(weak) => match weak.upgrade() {
                Some(mirror) => Some(mirror),
                // Dead entry: the window was dropped without running Drop
                // (e.g. leaked) — lazily remove it so the map does not grow.
                None => {
                  mirrors.remove(&window_id);
                  None
                }
              },
              None => None,
            }
          };
          match mirror {
            Some(mirror) => mirror.apply_window_status(status),
            None => {
              // G6 / cross-cutting: a failed sub-window has window_id=None
              // (never registered, produces no status events), so an
              // unmatched status means a real window was destroyed before
              // the event was dispatched (stale id). Non-zero ids are
              // diagnosable stale ids → warn; id 0 (main window before
              // registration) stays at debug to avoid noise.
              if window_id != 0 {
                log::warn!(
                  "[tao-ohos] window status for id {} (status={}) matched no live window \
                   (stale id: window destroyed before the status event)",
                  window_id,
                  status
                );
              } else {
                log::debug!(
                  "[tao-ohos] window status for id 0 (status={}) matched no live window",
                  status
                );
              }
            }
          }
        }
        MainEvent::WindowDestroy { window_id } => {
          // This fires from the UIAbility `onWindowStageDestroy` lifecycle
          // callback, which corresponds to a UIAbility window stage being torn
          // down. Under multi-UIAbility (openspec multi-uiability-windows)
          // every UIAbility instance's destroy routes here with its own window
          // id (Phase 4 design.md D5): the primary (0) keeps the historical
          // close+destroy pair, a spawned instance's teardown reaches its own
          // window so tauri-runtime-wry removes the store entry (D13 cleanup;
          // its close path is idempotent against the already-terminating
          // ability). Sub-window close requests arrive separately as
          // MainEvent::WindowCloseRequested, and destroy confirmations for
          // tao-initiated closes are synthesized by drain_destroy_confirmations().
          // Dispatches CloseRequested, drops the pinch baseline, releases the
          // focus snapshot, and dispatches Destroyed so tauri-runtime-wry can
          // clean up the window.
          Self::handle_window_destroy(&event_loop_cell, window_id);
        }
        MainEvent::Destroy => {
          Self::dispatch_loop_destroyed_once(
            &window_target.p.loop_destroyed_sent,
            &event_loop_cell,
          );
        }
        MainEvent::PrepareToTerminate { answer } => {
          // 2in1/tablet Ability pre-termination probe
          // (UIAbility.onPrepareToTerminate on API 12-14 /
          // onPrepareToTerminateAsync on API 15+, issue Eulogizethesun/tauri#103):
          // the cancellable counterpart of the
          // MainEvent::Destroy → LoopDestroyed path above. Forwarded as a
          // dedicated Event so tauri-runtime-wry runs its ExitRequested
          // dispatch BEFORE any teardown and records the decision on `answer`
          // — prevent_exit() here genuinely keeps the app alive (ArkTS cancels
          // the termination) instead of firing into an unstoppable destroy.
          // The reference lives on the ability-side NAPI closure's stack for
          // the duration of this synchronous dispatch.
          Self::handle_prepare_to_terminate(&event_loop_cell, answer);
        }
        MainEvent::Input(input) => {
          Self::handle_input_event(&event_loop_cell, 0, &input);
        }
        MainEvent::SubWindowInput { window_id, event } => {
          // #145 routes XComponent input per window: the primary surface
          // delivers Event::Input, Float sub-windows deliver SubWindowInput
          // with their own id.
          Self::handle_input_event(&event_loop_cell, window_id, &event);
        }
        // OHOS: intentionally diverges from Android/iOS — always emit Event::Opened
        // even when urls is empty.
        //
        // On Android/iOS, Event::Opened is a pure "open URL" signal and is skipped
        // when urls is empty. On OHOS, `onNewWant` serves as the "re-launch" signal
        // (the OS prevents creating a second instance), so we emit Event::Opened on
        // every re-launch to allow the single-instance plugin to trigger its callback.
        // The want.parameters from the global Mutex carries system-injected fields
        // even when no URI is provided.
        //
        // Impact on other consumers:
        // - deep-link plugin: has an OHOS arm — its on_event handler writes the
        //   app-level current URL here (empty urls are ignored on OHOS), which
        //   is the warm re-entry refresh path for get_current()
        // - other consumers: typically just log the urls, no functional side effects
        MainEvent::NewWant { uri } => {
          let urls = if uri.is_empty() {
            vec![]
          } else {
            match url::Url::parse(&uri) {
              Ok(url) => vec![url],
              Err(e) => {
                log::error!("failed to parse NewWant URI '{uri}': {e}");
                vec![]
              }
            }
          };
          call_event_handler!(event_loop_cell, event::Event::Opened { urls });
        }
        MainEvent::UserEvent { .. } => {
          // Drain ALL pending user events on each wake, not just one.
          //
          // Async plugin commands (window/webview/event — all `async fn`)
          // resolve on tokio worker threads and send their response
          // `EvaluateScript` ("runCallback(...)") via `proxy.send_event` →
          // waker TSFN. The TSFN NonBlocking wake can be coalesced: N queued
          // events may produce only ONE `MainEvent::UserEvent`. A single
          // `try_recv` would fetch just one and leave the rest stranded until
          // the next wake (which may never come promptly), so `runCallback`
          // never runs → the JS Promise never settles → 5000ms test timeout.
          // Custom (sync) commands don't hit this: they resolve on the main
          // thread and go through `send_user_message`'s synchronous
          // main-thread branch (direct `handle_user_message`), bypassing the
          // waker/drain path entirely.
          while let Ok(event) = user_events_rx.borrow_mut().try_recv() {
            call_event_handler!(event_loop_cell, event::Event::UserEvent(event));
          }
        }
        unknown => {
          trace!("Unknown MainEvent {unknown:?} (ignored)");
        }
      };

      if window_target.p.exit.get() && !window_target.p.terminated.get() {
        Self::dispatch_loop_destroyed_once(
          &window_target.p.loop_destroyed_sent,
          &event_loop_cell,
        );
        // Migrate from OpenHarmonyApp::exit(0) (removed) to
        // AppControlExt::terminate(env, 0) (MainThreadSync bridge call).
        // run_loop callbacks execute on the N-API main thread; the embedding
        // runtime captures the main-thread Env from its NAPI init entry and
        // publishes it via set_ohos_main_thread_env.
        // The 0 is hardcoded: the OHOS exit path collapses
        // `ControlFlow::Exit` (= `ExitWithCode(0)`) into a boolean
        // pending-exit flag, so any exit code requested by the app is
        // dropped here and the process always exits with 0.
        if let Some(env) = super::ohos_main_thread_env() {
          match Self::terminate_attempt(
            &app,
            &window_target.p.terminate_retries,
            &window_target.p.terminate_generation,
            || app.terminate(&env, 0),
          ) {
            TerminateAttempt::Done => {
              window_target.p.terminated.set(true);
              super::clear_ohos_main_thread_env();
            }
            TerminateAttempt::SessionGone => {
              // The bridge session is already gone (the last Ability was
              // destroyed by the system before this dispatch ran). Do not latch
              // `terminated` and do not clear the process-global main-thread
              // Env: a new Ability created in the same process attaches a fresh
              // session, publishes its own Env from `tauri_init_plugins`, and
              // the next MainEvent then completes the pending exit (p.exit
              // stays set).
              //
              // Clear the retry generation as well so the next attempt always
              // starts from a fresh budget (generation values are monotonic,
              // but clearing keeps the "no active session" state explicit).
              window_target.p.terminate_retries.set(0);
              window_target.p.terminate_generation.set(None);
              if !window_target.p.session_gone_logged.replace(true) {
                log::debug!(
                  "[tao-ohos] terminate deferred: bridge session already released; will retry when a session is active again"
                );
              }
            }
            TerminateAttempt::Retry => {
              // Keep the env and retry on the next MainEvent instead of
              // turning a transient terminate error into a permanent one
              // (p.exit stays set). The budget is per bridge session
              // generation (`terminate_attempt` resets it when a new session
              // attaches), so an exhausted generation does not block a later
              // session from completing the exit.
              //
              // Retry means a live session is attached again: re-arm the
              // one-shot deferred log so a later session-gone episode is
              // reported again (without repeating it on every MainEvent while
              // the session stays gone).
              window_target.p.session_gone_logged.set(false);
              let retries = window_target.p.terminate_retries.get();
              if retries >= MAX_TERMINATE_RETRIES {
                log::warn!(
                  "[tao-ohos] terminate failed {} times for this bridge session; giving up until a new session attaches (p.exit stays set)",
                  retries
                );
              }
            }
            TerminateAttempt::RetriesExhausted => {
              // Budget for the current session generation is spent and the
              // terminate closure was skipped. Not terminal: keep `p.exit` and
              // the Env, do not latch `terminated` -- a new session generation
              // resets the budget and the next MainEvent retries, and a
              // released session still reports `SessionGone`.
            }
          }
        } else {
          // The env is published once from the NAPI init entry; once missing
          // nothing in run_loop can supply it, so treat as terminal.
          window_target.p.terminated.set(true);
          log::warn!(
            "[tao-ohos] terminate failed: main thread Env not available (set_ohos_main_thread_env must be called from the NAPI init entry)"
          );
        }
      }
    });
    0
  }

  pub fn create_proxy(&self) -> EventLoopProxy<T> {
    EventLoopProxy {
      user_events_sender: self.user_events_sender.clone(),
      waker: self.openharmony_app.create_waker(),
    }
  }
}

pub struct EventLoopProxy<T: 'static> {
  user_events_sender: mpsc::Sender<T>,
  waker: OpenHarmonyWaker,
}

impl<T: 'static> EventLoopProxy<T> {
  pub fn send_event(&self, event: T) -> Result<(), event_loop::EventLoopClosed<T>> {
    self
      .user_events_sender
      .send(event)
      .map_err(|err| event_loop::EventLoopClosed(err.0))?;
    self.waker.wake();
    Ok(())
  }
}

impl<T: 'static> Clone for EventLoopProxy<T> {
  fn clone(&self) -> Self {
    EventLoopProxy {
      user_events_sender: self.user_events_sender.clone(),
      waker: self.waker.clone(),
    }
  }
}

#[derive(Clone)]
pub struct EventLoopWindowTarget<T: 'static> {
  pub(crate) app: OpenHarmonyApp,
  pub(crate) bridge_executor: BridgeExecutor,
  exit: Cell<bool>,
  /// Set once termination has been delivered (successfully terminated, or
  /// terminally unavailable main-thread Env) so later MainEvents do not
  /// re-dispatch LoopDestroyed or repeat the warning while p.exit stays set.
  /// Never latched when the retry budget is exhausted: an exhausted session
  /// generation only skips `app.terminate` (`RetriesExhausted`), so a later
  /// session generation can still complete the pending exit.
  terminated: Cell<bool>,
  /// Set once the exit check dispatched LoopDestroyed, so when terminate()
  /// fails and a later MainEvent retries it, LoopDestroyed is not delivered
  /// a second time.
  loop_destroyed_sent: Cell<bool>,
  /// Number of failed `app.terminate` attempts for the bridge session
  /// generation in `terminate_generation` (bounded by
  /// `MAX_TERMINATE_RETRIES`). Reset to 0 when a new session generation
  /// attaches or when the session is observed gone (`SessionGone`); once
  /// `app.terminate` succeeds `terminated` is latched so the counter is no
  /// longer consulted.
  terminate_retries: Cell<u32>,
  /// Bridge session generation (`BridgeRuntime::session_generation`) that
  /// `terminate_retries` is counting for; `None` until a session is observed
  /// or after `SessionGone`. A different active generation resets the budget.
  terminate_generation: Cell<Option<u64>>,
  /// Whether the deferred-terminate debug log (session already released) has
  /// been emitted, so it is not repeated on every MainEvent.
  session_gone_logged: Cell<bool>,
  _marker: std::marker::PhantomData<T>,
}

impl<T: 'static> EventLoopWindowTarget<T> {
  pub fn available_monitors(&self) -> VecDeque<MonitorHandle> {
    // One handle per connected display (issue Eulogizethesun/tauri#106).
    MonitorHandle::all_for_app(&self.app).into_iter().collect()
  }

  pub fn primary_monitor(&self) -> Option<monitor::MonitorHandle> {
    Some(monitor::MonitorHandle {
      inner: MonitorHandle::primary_for_app(&self.app),
    })
  }

  #[inline]
  pub fn monitor_from_point(&self, x: f64, y: f64) -> Option<MonitorHandle> {
    monitor_from_point_for_app(&self.app, x, y)
  }

  #[cfg(feature = "rwh_05")]
  #[inline]
  pub fn raw_display_handle_rwh_05(&self) -> rwh_05::RawDisplayHandle {
    unreachable!("rwh_05 is not supported on OpenHarmony");
  }

  #[cfg(feature = "rwh_06")]
  #[inline]
  pub fn raw_display_handle_rwh_06(&self) -> Result<rwh_06::RawDisplayHandle, rwh_06::HandleError> {
    Ok(rwh_06::RawDisplayHandle::Ohos(
      rwh_06::OhosDisplayHandle::new(),
    ))
  }

  pub fn cursor_position(&self) -> Result<PhysicalPosition<f64>, error::ExternalError> {
    cursor_position_from_app(&self.app)
  }

  pub fn set_theme(&self, theme: Option<Theme>) {
    // Bare call (no receipt): keep the legacy contract — the intent mirror
    // stands even when no bridge client is available; log the reason only.
    if let Err(reason) = spawn_set_app_theme(&self.app, &self.bridge_executor, theme, None) {
      log::warn!(
        "[tao-ohos] set_theme: bridge client not available (bare, intent kept): {}",
        reason
      );
    }
  }

  /// Issue Eulogizethesun/tauri#264: [`Self::set_theme`] plus a receipt for
  /// the deferred completion. The color-mode request is submitted through
  /// the worker-safe `AppControlClient` (request-id correlated), so the
  /// receipt fires exactly once with the real platform verdict: `true` when
  /// the deferred ArkTS `setColorMode` succeeded, `false` when it failed
  /// (override rolled back to FOLLOW first) or when no bridge client could
  /// be created (override rolled back before the return). The bare
  /// [`Self::set_theme`] keeps its no-receipt contract.
  pub fn set_theme_with_receipt(&self, theme: Option<Theme>, receipt: ThemeReceipt) {
    // The receipt fires from the bridge executor when the deferred ArkTS
    // setColorMode tick completes (or immediately with `false` when no
    // bridge client exists).
    if let Err(reason) = spawn_set_app_theme(&self.app, &self.bridge_executor, theme, Some(receipt))
    {
      log::warn!(
        "[tao-ohos] set_theme_with_receipt: bridge client not available: {}",
        reason
      );
    }
  }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct DeviceId(i32);

impl DeviceId {
  pub const fn dummy() -> Self {
    DeviceId(0)
  }
}

/// Direct unit tests for the input-event handlers. These handlers are pure
/// transforms (OHOS input data -> tao events via an injected callback cell);
/// the app autotest never triggers them because no user input occurs, so we
/// exercise them directly with synthetic events.
#[cfg(test)]
mod input_tests {
  use super::*;
  use openharmony_ability::xcomponent::{
    EventSource, KeyCode as OhosKeyCode, KeyEventData, TouchEventData, TouchPointData,
  };
  use openharmony_ability::{GesturePhase, TextInputEventData, TouchInputData};
  use std::sync::Mutex;

  /// Since openharmony-ability #150 `XComponentInputEvent::Touch` carries the
  /// owned `TouchInputData`; these tests build the raw binding struct and
  /// convert it here (mirrors `TouchInputData::from_xcomponent` without a
  /// screen origin).
  fn touch_input(data: TouchEventData) -> TouchInputData {
    TouchInputData {
      source: data.source,
      id: data.id,
      screen_x: data.screen_x,
      screen_y: data.screen_y,
      x: data.x,
      y: data.y,
      event_type: data.event_type,
      size: data.size,
      force: data.force,
      device_id: data.device_id,
      timestamp: data.timestamp,
      touch_points: data.touch_points,
      num_points: data.num_points,
      stylus: None,
    }
  }

  type LoopCell<T> = Arc<RefCell<Option<Box<dyn FnMut(event::Event<T>) + 'static>>>>;

  /// Runs `invoke` with a collector installed in a fresh event-loop cell and
  /// returns compact descriptors of every event the handler emitted.
  fn run_collected<T: 'static>(invoke: impl FnOnce(&LoopCell<T>)) -> Vec<String> {
    let out: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = out.clone();
    let cell: LoopCell<T> = Arc::new(RefCell::new(Some(Box::new(move |e: event::Event<T>| {
      let desc = match e {
        event::Event::WindowEvent { event: we, .. } => match we {
          event::WindowEvent::CursorMoved { position, .. } => {
            format!("CursorMoved({},{})", position.x, position.y)
          }
          event::WindowEvent::MouseInput { state, button, .. } => {
            format!("MouseInput({:?},{:?})", state, button)
          }
          event::WindowEvent::CursorEntered { .. } => "CursorEntered".to_string(),
          event::WindowEvent::CursorLeft { .. } => "CursorLeft".to_string(),
          // `modifiers` is deprecated in favor of ModifiersChanged, but the
          // synthetic wheel events still carry it — fine for a test matcher.
          #[allow(deprecated)]
          event::WindowEvent::MouseWheel {
            delta, modifiers, ..
          } => format!(
            "MouseWheel({:?},ctrl={})",
            delta,
            modifiers.contains(ModifiersState::CONTROL)
          ),
          event::WindowEvent::Touch(t) => format!(
            "Touch({:?},{},{},id={})",
            t.phase, t.location.x, t.location.y, t.id
          ),
          event::WindowEvent::KeyboardInput { event: ke, .. } => format!(
            "Key({:?},{:?},loc={:?},repeat={})",
            ke.state, ke.logical_key, ke.location, ke.repeat
          ),
          event::WindowEvent::ModifiersChanged(m) => format!(
            "ModifiersChanged(ctrl={},shift={},alt={},logo={})",
            m.contains(ModifiersState::CONTROL),
            m.contains(ModifiersState::SHIFT),
            m.contains(ModifiersState::ALT),
            m.contains(ModifiersState::SUPER)
          ),
          event::WindowEvent::ReceivedImeText(s) => format!("ImeText({s})"),
          event::WindowEvent::Focused(f) => format!("Focused({f})"),
          _ => "Other".to_string(),
        },
        _ => "NonWindow".to_string(),
      };
      sink.lock().unwrap().push(desc);
    }))));
    invoke(&cell);
    let x = out.lock().unwrap().clone();
    x
  }

  fn mouse(action: MouseAction, button: OhosMouseButton) -> MouseInputData {
    MouseInputData {
      x: 10.5,
      y: 20.25,
      window_x: None,
      window_y: None,
      screen_x: 10.5,
      screen_y: 20.25,
      timestamp: 0,
      action,
      button,
      pointer_id: None,
      device_id: None,
      buttons_pressed: None,
      raw_delta_x: None,
      raw_delta_y: None,
    }
  }

  // ─── handle_mouse_event ──────────────────────────────────────────────

  #[test]
  fn mouse_move_emits_cursor_moved() {
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_mouse_event(
        cell,
        window::WindowId(WindowId(0)),
        &mouse(MouseAction::Move, OhosMouseButton::NoneButton),
      );
    });
    assert_eq!(evs, vec!["CursorMoved(10.5,20.25)".to_string()]);
  }

  #[test]
  fn mouse_press_release_left() {
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_mouse_event(
        cell,
        window::WindowId(WindowId(0)),
        &mouse(MouseAction::Press, OhosMouseButton::LeftButton),
      );
      EventLoop::<()>::handle_mouse_event(
        cell,
        window::WindowId(WindowId(0)),
        &mouse(MouseAction::Release, OhosMouseButton::LeftButton),
      );
    });
    assert_eq!(
      evs,
      vec![
        "MouseInput(Pressed,Left)".to_string(),
        "MouseInput(Released,Left)".to_string(),
      ]
    );
  }

  #[test]
  fn mouse_press_back_button_maps_to_other4() {
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_mouse_event(
        cell,
        window::WindowId(WindowId(0)),
        &mouse(MouseAction::Press, OhosMouseButton::BackButton),
      );
      EventLoop::<()>::handle_mouse_event(
        cell,
        window::WindowId(WindowId(0)),
        &mouse(MouseAction::Release, OhosMouseButton::ForwardButton),
      );
    });
    assert_eq!(
      evs,
      vec![
        "MouseInput(Pressed,Other(4))".to_string(),
        "MouseInput(Released,Other(5))".to_string(),
      ]
    );
  }

  #[test]
  fn mouse_press_none_button_emits_nothing() {
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_mouse_event(
        cell,
        window::WindowId(WindowId(0)),
        &mouse(MouseAction::Press, OhosMouseButton::NoneButton),
      );
    });
    assert!(evs.is_empty());
  }

  #[test]
  fn hover_stream_emits_cursor_entered_left() {
    // ohos-xcomponent-binding 0.6.3 (pulled in by #145) delivers hover as a
    // boolean stream instead of MouseAction::HoverEnter/HoverLeave.
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_input_event(
        cell,
        0,
        &InputEvent::XComponent(XComponentInputEvent::Hover(true)),
      );
      EventLoop::<()>::handle_input_event(
        cell,
        0,
        &InputEvent::XComponent(XComponentInputEvent::Hover(false)),
      );
    });
    assert_eq!(
      evs,
      vec!["CursorEntered".to_string(), "CursorLeft".to_string()]
    );
  }

  #[test]
  fn mouse_none_action_emits_nothing() {
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_mouse_event(
        cell,
        window::WindowId(WindowId(0)),
        &mouse(MouseAction::None, OhosMouseButton::NoneButton),
      );
    });
    assert!(evs.is_empty());
  }

  // ─── handle_axis_event ───────────────────────────────────────────────

  #[test]
  fn axis_mouse_wheel_uses_line_delta() {
    // The ctrl= assertion reads the process-level KEYBOARD_MODIFIERS static;
    // hold the shared input/focus test lock so a parallel test's CONTROL
    // write (gained_focus_clears_stale_modifiers_before_focus) cannot land
    // between the read and the assert (PR review fix: device-UT flake).
    let _guard = super::super::window::WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner());
    set_modifiers(ModifiersState::empty());
    let evs = run_collected(|cell| {
      // #145: AxisEventData is #[non_exhaustive] with no public constructor,
      // so the handler takes the decomposed fields directly.
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Mouse,
        0.0,
        3.0,
        None,
        None,
      );
    });
    assert_eq!(
      evs,
      vec!["MouseWheel(LineDelta(0.0, 3.0),ctrl=false)".to_string()]
    );
    set_modifiers(ModifiersState::empty());
  }

  #[test]
  fn axis_touchpad_uses_pixel_delta() {
    // Same process-global discipline as axis_mouse_wheel_uses_line_delta.
    let _guard = super::super::window::WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner());
    set_modifiers(ModifiersState::empty());
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        10.0,
        20.0,
        None,
        None,
      );
    });
    assert_eq!(
      evs,
      vec!["MouseWheel(PixelDelta(PhysicalPosition { x: 10.0, y: 20.0 }),ctrl=false)".to_string()]
    );
    set_modifiers(ModifiersState::empty());
  }

  #[test]
  fn axis_idle_event_emits_nothing() {
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Mouse,
        0.0,
        0.0,
        None,
        None,
      );
    });
    assert!(evs.is_empty());
  }

  #[test]
  fn axis_pinch_zoom_in_and_out_emit_ctrl_wheel() {
    // Same process-global discipline as axis_mouse_wheel_uses_line_delta.
    let _guard = super::super::window::WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner());
    set_modifiers(ModifiersState::empty());
    let evs = run_collected(|cell| {
      // Start itself carries the baseline scale (1.0) and emits nothing.
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.0),
        Some(GesturePhase::Start),
      );
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.5),
        Some(GesturePhase::Update),
      );
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(0.5),
        Some(GesturePhase::Update),
      );
      // End must not synthesize a zoom wheel event even if it repeats a scale.
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(0.5),
        Some(GesturePhase::End),
      );
    });
    assert_eq!(
      evs,
      vec![
        "MouseWheel(LineDelta(0.0, 1.0),ctrl=true)".to_string(),
        "MouseWheel(LineDelta(0.0, -1.0),ctrl=true)".to_string(),
      ]
    );
    set_modifiers(ModifiersState::empty());
  }

  #[test]
  fn axis_pinch_cumulative_scale_emits_only_on_direction_change() {
    // Cumulative scale (relative to gesture start) must be compared against
    // the previous event, not against 1.0: a pinch that stays above 1.0 but
    // shrinks between events is zooming out.
    let _guard = super::super::window::WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner());
    set_modifiers(ModifiersState::empty());
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.0),
        Some(GesturePhase::Start),
      );
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.5),
        Some(GesturePhase::Update),
      );
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.3),
        Some(GesturePhase::Update),
      );
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.1),
        Some(GesturePhase::Update),
      );
      // An unchanged scale must not emit.
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.1),
        Some(GesturePhase::Update),
      );
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.1),
        Some(GesturePhase::End),
      );
      // After End the baseline resets to 1.0, so this phase-less event is
      // measured from 1.0 and zooms in. A stale 1.1 baseline would instead
      // report zoom-out (1.05 < 1.1), making a missing reset fail the vector.
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.05),
        None,
      );
      // Clear that phase-less baseline too so the test leaves no state behind.
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.05),
        Some(GesturePhase::End),
      );
    });
    assert_eq!(
      evs,
      vec![
        "MouseWheel(LineDelta(0.0, 1.0),ctrl=true)".to_string(),
        "MouseWheel(LineDelta(0.0, -1.0),ctrl=true)".to_string(),
        "MouseWheel(LineDelta(0.0, -1.0),ctrl=true)".to_string(),
        "MouseWheel(LineDelta(0.0, 1.0),ctrl=true)".to_string(),
      ]
    );
    set_modifiers(ModifiersState::empty());
  }

  #[test]
  fn axis_pinch_baselines_are_per_window() {
    let _guard = super::super::window::WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner());
    set_modifiers(ModifiersState::empty());
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.0),
        Some(GesturePhase::Start),
      );
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.5),
        Some(GesturePhase::Update),
      );
      // A non-pinch axis event in another window never touches pinch
      // baselines (window 0's stays intact).
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(1)),
        UIInputToolType::Mouse,
        0.0,
        0.0,
        None,
        None,
      );
      // Unchanged cumulative scale: still no tick for window 0.
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.5),
        Some(GesturePhase::Update),
      );
      // Start/End in window 1 must leave window 0's baseline intact.
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(1)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.0),
        Some(GesturePhase::Start),
      );
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(1)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.0),
        Some(GesturePhase::End),
      );
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.6),
        Some(GesturePhase::Update),
      );
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.6),
        Some(GesturePhase::End),
      );
    });
    assert_eq!(
      evs,
      vec![
        "MouseWheel(LineDelta(0.0, 1.0),ctrl=true)".to_string(),
        "MouseWheel(LineDelta(0.0, 1.0),ctrl=true)".to_string(),
      ]
    );
    set_modifiers(ModifiersState::empty());
  }

  #[test]
  fn axis_pinch_slow_scale_accumulates_until_threshold() {
    let _guard = super::super::window::WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner());
    set_modifiers(ModifiersState::empty());
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.0),
        Some(GesturePhase::Start),
      );
      for scale in [1.0004_f64, 1.0008, 1.0012, 1.0016, 1.0024] {
        EventLoop::<()>::handle_axis_event(
          cell,
          window::WindowId(WindowId(0)),
          UIInputToolType::Touchpad,
          0.0,
          0.0,
          Some(scale),
          Some(GesturePhase::Update),
        );
      }
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.0024),
        Some(GesturePhase::End),
      );
    });
    assert_eq!(
      evs,
      vec![
        "MouseWheel(LineDelta(0.0, 1.0),ctrl=true)".to_string(),
        "MouseWheel(LineDelta(0.0, 1.0),ctrl=true)".to_string(),
      ]
    );
    set_modifiers(ModifiersState::empty());
  }

  #[test]
  fn axis_pinch_start_scale_sets_baseline() {
    let _guard = super::super::window::WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner());
    set_modifiers(ModifiersState::empty());
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.08),
        Some(GesturePhase::Start),
      );
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.09),
        Some(GesturePhase::Update),
      );
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.08),
        Some(GesturePhase::Update),
      );
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.08),
        Some(GesturePhase::End),
      );
    });
    assert_eq!(
      evs,
      vec![
        "MouseWheel(LineDelta(0.0, 1.0),ctrl=true)".to_string(),
        "MouseWheel(LineDelta(0.0, -1.0),ctrl=true)".to_string(),
      ]
    );
    set_modifiers(ModifiersState::empty());
  }

  #[test]
  fn axis_non_pinch_event_does_not_clear_same_window_baseline() {
    let _guard = super::super::window::WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner());
    set_modifiers(ModifiersState::empty());
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.0),
        Some(GesturePhase::Start),
      );
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.5),
        Some(GesturePhase::Update),
      );
      // A plain axis event in the SAME window with no pinch axis arrives
      // between pinch updates: it must not reset the pinch baseline.
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        None,
        None,
      );
      // Unchanged cumulative scale: no tick (baseline survived).
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.5),
        Some(GesturePhase::Update),
      );
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.6),
        Some(GesturePhase::Update),
      );
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.6),
        Some(GesturePhase::End),
      );
    });
    assert_eq!(
      evs,
      vec![
        "MouseWheel(LineDelta(0.0, 1.0),ctrl=true)".to_string(),
        "MouseWheel(LineDelta(0.0, 1.0),ctrl=true)".to_string(),
      ]
    );
    set_modifiers(ModifiersState::empty());
  }

  #[test]
  fn axis_pinch_phaseless_gesture_reset_clears_stale_baseline() {
    let _guard = super::super::window::WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner());
    set_modifiers(ModifiersState::empty());
    PINCH_LAST_SCALE.with(|last| {
      last.borrow_mut().remove(&0);
    });
    let evs = run_collected(|cell| {
      // Gesture without Start/End phases (platform omitted them): baseline
      // advances from 1.0 to 1.5 and emits one zoom-in tick.
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.0),
        None,
      );
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.5),
        None,
      );
      // The next gesture resets the cumulative scale to 1.0 without a Start
      // phase: the stale 1.5 baseline is discarded silently instead of being
      // read as a 1.5 -> 1.0 zoom-out tick.
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.0),
        None,
      );
      // A pinch-in after the reset compares against the fresh 1.0 baseline.
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.2),
        None,
      );
    });
    assert_eq!(
      evs,
      vec![
        "MouseWheel(LineDelta(0.0, 1.0),ctrl=true)".to_string(),
        "MouseWheel(LineDelta(0.0, 1.0),ctrl=true)".to_string(),
      ]
    );
    set_modifiers(ModifiersState::empty());
    PINCH_LAST_SCALE.with(|last| {
      last.borrow_mut().remove(&0);
    });
  }

  #[test]
  fn axis_pinch_phaseless_reset_away_from_one_keeps_tick_direction() {
    let _guard = super::super::window::WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner());
    set_modifiers(ModifiersState::empty());
    PINCH_LAST_SCALE.with(|last| {
      last.borrow_mut().remove(&0);
    });
    let evs = run_collected(|cell| {
      // First phase-less gesture zooms in from 1.0 to 1.5.
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.0),
        None,
      );
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.5),
        None,
      );
      // Next gesture's first report is 1.1 (not 1.0): treat it as a fresh
      // baseline instead of emitting a spurious 1.5 -> 1.1 zoom-out.
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.1),
        None,
      );
      // Continuing the new gesture zooms in from the fresh 1.1 baseline.
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.2),
        None,
      );
    });
    assert_eq!(
      evs,
      vec![
        "MouseWheel(LineDelta(0.0, 1.0),ctrl=true)".to_string(),
        "MouseWheel(LineDelta(0.0, 1.0),ctrl=true)".to_string(),
      ]
    );
    set_modifiers(ModifiersState::empty());
    PINCH_LAST_SCALE.with(|last| {
      last.borrow_mut().remove(&0);
    });
  }

  /// Update-phase reports belong to a bracketed gesture and always use the
  /// ratio against the previous scale: a direction reversal within the same
  /// side emits reverse ticks instead of resetting the baseline silently.
  #[test]
  fn axis_pinch_update_phase_uses_cumulative_ratio_for_reversals() {
    const W: i64 = 4242;
    PINCH_LAST_SCALE.with(|last| {
      last.borrow_mut().remove(&W);
    });
    assert_eq!(
      EventLoop::<()>::pinch_zoom_delta(W, 1.5, Some(GesturePhase::Update)),
      Some(1.0)
    );
    // Update back at 1.0: ratio 0.667 emits zoom-out, baseline moves to 1.0.
    assert_eq!(
      EventLoop::<()>::pinch_zoom_delta(W, 1.0, Some(GesturePhase::Update)),
      Some(-1.0)
    );
    // Moving up again emits zoom-in from the new baseline.
    assert_eq!(
      EventLoop::<()>::pinch_zoom_delta(W, 1.2, Some(GesturePhase::Update)),
      Some(1.0)
    );
    // Same-side move toward 1.0 in Update also emits the reverse tick.
    PINCH_LAST_SCALE.with(|last| {
      last.borrow_mut().insert(W, 1.5);
    });
    assert_eq!(
      EventLoop::<()>::pinch_zoom_delta(W, 1.2, Some(GesturePhase::Update)),
      Some(-1.0)
    );
    PINCH_LAST_SCALE.with(|last| {
      last.borrow_mut().remove(&W);
    });
  }

  #[test]
  fn axis_pinch_destroy_cleanup_drops_window_baseline() {
    let _guard = super::super::window::WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner());
    set_modifiers(ModifiersState::empty());
    PINCH_LAST_SCALE.with(|last| {
      last.borrow_mut().remove(&0);
    });
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.0),
        Some(GesturePhase::Start),
      );
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.5),
        Some(GesturePhase::Update),
      );
      // Window destroyed mid-gesture: the real destroy path drops the
      // per-window baseline.
      EventLoop::<()>::handle_window_destroy(cell, 0);
      // A later phase-less event at 1.0 must not compare against the stale
      // 1.5 baseline (no zoom-out tick).
      EventLoop::<()>::handle_axis_event(
        cell,
        window::WindowId(WindowId(0)),
        UIInputToolType::Touchpad,
        0.0,
        0.0,
        Some(1.0),
        None,
      );
    });
    assert_eq!(
      evs,
      vec![
        "MouseWheel(LineDelta(0.0, 1.0),ctrl=true)".to_string(),
        "Other".to_string(),
        "Other".to_string(),
      ]
    );
    assert!(PINCH_LAST_SCALE.with(|last| !last.borrow().contains_key(&0)));
    set_modifiers(ModifiersState::empty());
    PINCH_LAST_SCALE.with(|last| {
      last.borrow_mut().remove(&0);
    });
  }

  // ─── handle_input_event dispatch ─────────────────────────────────────

  #[test]
  fn input_event_routes_mouse() {
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_input_event(
        cell,
        0,
        &InputEvent::XComponent(XComponentInputEvent::Mouse(mouse(
          MouseAction::Move,
          OhosMouseButton::NoneButton,
        ))),
      );
    });
    assert_eq!(evs, vec!["CursorMoved(10.5,20.25)".to_string()]);
  }

  // The axis routing case (InputEvent::ArkUi(ArkUiInputEvent::Axis(..))) has
  // no unit test since #145: AxisEventData is #[non_exhaustive] without a
  // public constructor, so a synthetic event cannot be built downstream. The
  // axis-to-MouseWheel mapping itself stays covered by axis_* above, which
  // exercise the decomposed-field handler the dispatch arm forwards to.

  #[test]
  fn touch_down_emits_started_per_pointer() {
    let mut touch = TouchEventData {
      event_type: TouchEvent::Down,
      ..Default::default()
    };
    touch.touch_points = vec![
      TouchPointData {
        id: 7,
        x: 1.5,
        y: 2.5,
        force: 0.5,
        event_type: TouchEvent::Down,
        ..Default::default()
      },
      TouchPointData {
        id: 9,
        x: 3.5,
        y: 4.5,
        force: 0.25,
        event_type: TouchEvent::Down,
        ..Default::default()
      },
    ];
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_input_event(
        cell,
        0,
        &InputEvent::XComponent(XComponentInputEvent::Touch(touch_input(touch))),
      );
    });
    assert_eq!(
      evs,
      vec![
        "Touch(Started,1.5,2.5,id=7)".to_string(),
        "Touch(Started,3.5,4.5,id=9)".to_string(),
      ]
    );
  }

  #[test]
  fn touch_move_up_cancel_phases() {
    for (ty, phase) in [
      (TouchEvent::Move, "Moved"),
      (TouchEvent::Up, "Ended"),
      (TouchEvent::Cancel, "Cancelled"),
    ] {
      let mut touch = TouchEventData {
        event_type: ty,
        ..Default::default()
      };
      touch.touch_points = vec![TouchPointData {
        id: 1,
        event_type: ty,
        ..Default::default()
      }];
      let evs = run_collected(|cell| {
        EventLoop::<()>::handle_input_event(
          cell,
          0,
          &InputEvent::XComponent(XComponentInputEvent::Touch(touch_input(touch.clone()))),
        );
      });
      assert_eq!(
        evs,
        vec![format!("Touch({phase},0,0,id=1)")],
        "phase {phase}"
      );
    }
  }

  #[test]
  fn touch_unknown_event_type_emits_nothing() {
    let mut touch = TouchEventData {
      event_type: TouchEvent::Unknown,
      ..Default::default()
    };
    touch.touch_points = vec![TouchPointData {
      id: 1,
      event_type: TouchEvent::Unknown,
      ..Default::default()
    }];
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_input_event(
        cell,
        0,
        &InputEvent::XComponent(XComponentInputEvent::Touch(touch_input(touch))),
      );
    });
    assert!(evs.is_empty());
  }

  fn key(code: OhosKeyCode, action: Action) -> InputEvent {
    InputEvent::XComponent(XComponentInputEvent::Key(KeyEventData {
      code,
      action,
      device_id: 3,
      source: EventSource::Keyboard,
      timestamp: 0,
    }))
  }

  /// Set the process-level KEYBOARD_MODIFIERS static directly (a poisoned
  /// lock is ignored — no test panics while holding it).
  fn set_modifiers(modifiers: ModifiersState) {
    if let Ok(mut m) = KEYBOARD_MODIFIERS.lock() {
      *m = modifiers;
    }
  }

  #[test]
  fn key_down_up_and_autorepeat() {
    PRESSED_KEYS.with(|k| k.borrow_mut().clear());
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_input_event(cell, 0, &key(OhosKeyCode::A, Action::Down));
      EventLoop::<()>::handle_input_event(cell, 0, &key(OhosKeyCode::A, Action::Down));
      EventLoop::<()>::handle_input_event(cell, 0, &key(OhosKeyCode::A, Action::Up));
    });
    assert_eq!(evs.len(), 3);
    assert!(
      evs[0].starts_with("Key(Pressed,") && evs[0].ends_with(",repeat=false)"),
      "{}",
      evs[0]
    );
    assert!(evs[1].ends_with(",repeat=true)"), "{}", evs[1]);
    assert!(evs[2].starts_with("Key(Released,"), "{}", evs[2]);
    PRESSED_KEYS.with(|k| k.borrow_mut().clear());
  }

  #[test]
  fn key_location_for_modifier_pairs() {
    PRESSED_KEYS.with(|k| k.borrow_mut().clear());
    // KEYBOARD_MODIFIERS is a process-level static shared with the parallel
    // gained-focus test: reset before (no assumed initial state) and after
    // (this test leaves SHIFT held) so neither test flakes the other. The
    // shared WINDOW_MIRRORS_TEST_LOCK serializes those resets against the
    // other readers/writers of the static (PR review fix: device-UT flake --
    // an unlocked empty-reset landing between the gained-focus test's
    // CONTROL seed and its read suppressed the expected ModifiersChanged).
    let _guard = super::super::window::WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner());
    set_modifiers(ModifiersState::empty());
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_input_event(cell, 0, &key(OhosKeyCode::ShiftLeft, Action::Down));
      EventLoop::<()>::handle_input_event(cell, 0, &key(OhosKeyCode::ShiftRight, Action::Down));
      EventLoop::<()>::handle_input_event(cell, 0, &key(OhosKeyCode::Numpad5, Action::Down));
    });
    // #109 modifier tracking: the first Shift Down transitions the modifier
    // set (none → SHIFT) and dispatches ModifiersChanged BEFORE the key
    // event; ShiftRight adds no new modifier (SHIFT already held), so no
    // redundant ModifiersChanged — just its key event; Numpad5 is not a
    // modifier. 4 events total.
    assert_eq!(evs.len(), 4, "{:?}", evs);
    assert!(evs[0].contains("ModifiersChanged"), "{}", evs[0]);
    assert!(evs[1].contains("loc=Left"), "{}", evs[1]);
    assert!(evs[2].contains("loc=Right"), "{}", evs[2]);
    assert!(evs[3].contains("loc=Numpad"), "{}", evs[3]);
    // Routing (review F8): a modifier transition at a non-primary window id
    // must dispatch both the ModifiersChanged and the key event to that id.
    // Lives here — not in input_events_dispatch_with_originating_window_id —
    // because this test already owns the KEYBOARD_MODIFIERS write discipline
    // (a third parallel writer would flake the process-level static).
    set_modifiers(ModifiersState::empty());
    let route_ids: Arc<Mutex<Vec<window::WindowId>>> = Arc::new(Mutex::new(Vec::new()));
    let route_sink = route_ids.clone();
    let route_cell: LoopCell<()> =
      Arc::new(RefCell::new(Some(Box::new(move |e: event::Event<()>| {
        if let event::Event::WindowEvent { window_id, .. } = e {
          route_sink.lock().unwrap().push(window_id);
        }
      }))));
    EventLoop::<()>::handle_input_event(&route_cell, 5, &key(OhosKeyCode::ShiftLeft, Action::Down));
    assert_eq!(
      route_ids.lock().unwrap().clone(),
      vec![window::WindowId(WindowId(5)), window::WindowId(WindowId(5)),]
    );
    PRESSED_KEYS.with(|k| k.borrow_mut().clear());
    set_modifiers(ModifiersState::empty());
  }

  // ─── handle_gained_focus ─────────────────────────────────────────────

  #[test]
  fn gained_focus_clears_stale_modifiers_before_focus() {
    // KEYBOARD_MODIFIERS is a process-level static Mutex and #[test]s run in
    // parallel — the two cases must stay serialized inside this one fn, and
    // the static is reset at both ends so neither case observes another
    // test's residue. The WINDOW_MIRRORS_TEST_LOCK additionally serializes
    // this test's GLOBAL writes (handle_gained_focus stores HAS_FOCUS /
    // LAST_FOCUSED_WINDOW_ID / WINDOW_MIRRORS and clears
    // KEYBOARD_MODIFIERS) against the focus_scale_tests family -- which hold
    // the same lock -- and against the axis tests that assert ctrl=false off
    // the process-level modifier static (PR review fix: device-UT flake,
    // ~1-2 parallel runs in 10 observed a cross-test residue).
    let _guard = super::super::window::WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner());
    let last_focus_before = LAST_FOCUSED_WINDOW_ID.load(Ordering::Relaxed);
    let tracking_before = LAST_FOCUS_FROM_WINDOW_TRACKING.load(Ordering::Relaxed);
    let has_focus_before = HAS_FOCUS.load(Ordering::Relaxed);
    set_modifiers(ModifiersState::empty());
    // Stale modifiers (e.g. CONTROL held when focus was lost) are cleared
    // with an observable ModifiersChanged dispatched BEFORE Focused(true)
    // (Review R21 / issue Eulogizethesun/tauri#137).
    set_modifiers(ModifiersState::CONTROL);
    let evs = run_collected(|cell| EventLoop::<()>::handle_gained_focus(cell, 0));
    assert_eq!(
      evs,
      vec![
        "ModifiersChanged(ctrl=false,shift=false,alt=false,logo=false)".to_string(),
        "Focused(true)".to_string(),
      ]
    );
    // A duplicate gain for the already-focused holder (the other focus
    // source reporting the same edge) is swallowed entirely.
    let evs = run_collected(|cell| EventLoop::<()>::handle_gained_focus(cell, 0));
    assert!(evs.is_empty(), "duplicate gain for the focused holder must be swallowed");
    set_modifiers(ModifiersState::empty());
    LAST_FOCUSED_WINDOW_ID.store(last_focus_before, Ordering::Relaxed);
    LAST_FOCUS_FROM_WINDOW_TRACKING.store(tracking_before, Ordering::Relaxed);
    HAS_FOCUS.store(has_focus_before, Ordering::Relaxed);
  }

  // ─── IME events ──────────────────────────────────────────────────────

  #[test]
  fn ime_text_input_emits_received_ime_text() {
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_input_event(
        cell,
        0,
        &InputEvent::Ime(ImeEvent::TextInputEvent(TextInputEventData {
          text: "hello".to_string(),
        })),
      );
    });
    assert_eq!(evs, vec!["ImeText(hello)".to_string()]);
  }

  #[test]
  fn ime_backspace_and_enter_mock_press_release_pairs() {
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_input_event(cell, 0, &InputEvent::Ime(ImeEvent::BackspaceEvent(1)));
      EventLoop::<()>::handle_input_event(cell, 0, &InputEvent::Ime(ImeEvent::EnterEvent(1)));
    });
    assert_eq!(evs.len(), 4);
    assert!(evs[0].starts_with("Key(Pressed,Backspace"), "{}", evs[0]);
    assert!(evs[1].starts_with("Key(Released,Backspace"), "{}", evs[1]);
    assert!(evs[2].starts_with("Key(Pressed,Enter"), "{}", evs[2]);
    assert!(evs[3].starts_with("Key(Released,Enter"), "{}", evs[3]);
  }

  #[test]
  fn ime_status_hide_mocks_enter_show_is_ignored() {
    let evs = run_collected(|cell| {
      EventLoop::<()>::handle_input_event(
        cell,
        0,
        &InputEvent::Ime(ImeEvent::ImeStatusEvent(KeyboardStatus::Hide)),
      );
      EventLoop::<()>::handle_input_event(
        cell,
        0,
        &InputEvent::Ime(ImeEvent::ImeStatusEvent(KeyboardStatus::Show)),
      );
    });
    assert_eq!(evs.len(), 2);
    assert!(
      evs
        .iter()
        .all(|e| e.starts_with("Key(") && e.contains("Enter")),
      "{evs:?}"
    );
  }

  // ─── window_id routing (Phase 4, design.md D5) ─────────────────────

  #[test]
  fn input_events_dispatch_with_originating_window_id() {
    // Input dispatch must key the emitted WindowEvent by the window id the
    // input event carries (0 = primary, >0 = another render surface), not
    // the historical hardcoded primary.
    let ids: Arc<Mutex<Vec<window::WindowId>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = ids.clone();
    let cell: LoopCell<()> = Arc::new(RefCell::new(Some(Box::new(move |e: event::Event<()>| {
      if let event::Event::WindowEvent { window_id, .. } = e {
        sink.lock().unwrap().push(window_id);
      }
    }))));
    EventLoop::<()>::handle_input_event(
      &cell,
      7,
      &InputEvent::XComponent(XComponentInputEvent::Mouse(mouse(
        MouseAction::Move,
        OhosMouseButton::NoneButton,
      ))),
    );
    EventLoop::<()>::handle_input_event(
      &cell,
      7,
      &InputEvent::Ime(ImeEvent::TextInputEvent(TextInputEventData {
        text: "x".to_string(),
      })),
    );
    // Axis cannot be synthesized downstream (#145 AxisEventData is
    // #[non_exhaustive] without a constructor); the hover stream covers the
    // same per-window routing arm for a third window id.
    EventLoop::<()>::handle_input_event(
      &cell,
      3,
      &InputEvent::XComponent(XComponentInputEvent::Hover(true)),
    );
    // Review F8: cover the touch and key paths too (pointer id 2 ≠ window id
    // 5, proving routing keys on the window id the event carries). Modifier
    // keys route in key_location_for_modifier_pairs (serialized there for the
    // KEYBOARD_MODIFIERS static); focus/close/destroy need a running loop and
    // stay with the device suite.
    let mut touch = TouchEventData {
      event_type: TouchEvent::Down,
      ..Default::default()
    };
    touch.touch_points = vec![TouchPointData {
      id: 2,
      x: 10.0,
      y: 20.0,
      force: 0.5,
      event_type: TouchEvent::Down,
      ..Default::default()
    }];
    EventLoop::<()>::handle_input_event(
      &cell,
      5,
      &InputEvent::XComponent(XComponentInputEvent::Touch(touch_input(touch))),
    );
    EventLoop::<()>::handle_input_event(&cell, 5, &key(OhosKeyCode::A, Action::Down));
    assert_eq!(
      ids.lock().unwrap().clone(),
      vec![
        window::WindowId(WindowId(7)),
        window::WindowId(WindowId(7)),
        window::WindowId(WindowId(3)),
        window::WindowId(WindowId(5)),
        window::WindowId(WindowId(5)),
      ]
    );
  }
}

/// T26-N4 companion coverage for `live_window_ids`, the mirror filter
/// shared by the app-level broadcast arms (ScaleFactorChanged /
/// ThemeChanged): dead mirrors are skipped and an all-dead/empty registry
/// falls back to the main window (id 0). One test function covers all
/// scenarios because they share the process-global WINDOW_MIRRORS registry
/// and #[test]s run in parallel; the sentinel ids sit far above any real
/// OHOS window id / NEXT_WINDOW_ID value (same discipline as the
/// pending_window_ops tests in window.rs).
#[cfg(test)]
mod live_window_ids_tests {
  use super::*;
  // The ohos directory is mounted as `platform_impl::platform`
  // (`#[path = "ohos/mod.rs"]` in platform_impl/mod.rs), so from this
  // module the sibling window module is two `super`s up.
  use super::super::window::{OHOSWindowKind, WindowStateMirror};

  #[test]
  fn live_window_ids_filters_dead_mirrors_and_falls_back_to_window_zero() {
    // Exact-contents coexistence with window.rs's set_mirror_focused test.
    let _guard = super::super::window::WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|poisoned| poisoned.into_inner());
    const LIVE: i64 = i64::MAX - 11;
    const DEAD: i64 = i64::MAX - 12;
    // The strong ref keeps LIVE's mirror alive; DEAD is a Weak with no
    // strong ref anywhere (a window dropped without running `Drop`).
    let live_state = Arc::new(WindowStateMirror {
      visible: std::sync::atomic::AtomicBool::new(true),
      fullscreen: std::sync::atomic::AtomicBool::new(false),
      maximized: std::sync::atomic::AtomicBool::new(false),
      minimized: std::sync::atomic::AtomicBool::new(false),
      focused: std::sync::atomic::AtomicBool::new(false),
      kind: OHOSWindowKind::SubWindow,
    });
    {
      // Keyed removal, not a whole-registry clear: window.rs's mirror test
      // registers its own sentinel entry in WINDOW_MIRRORS, and these tests
      // run in parallel -- only this test's own keys may be touched.
      let mut mirrors = WINDOW_MIRRORS.lock().expect("WINDOW_MIRRORS poisoned");
      mirrors.remove(&LIVE);
      mirrors.remove(&DEAD);
      mirrors.insert(LIVE, Arc::downgrade(&live_state));
      mirrors.insert(DEAD, std::sync::Weak::new());
    }
    // Only the live mirror's id is broadcast.
    assert_eq!(live_window_ids(), vec![LIVE]);
    // Drop the strong ref: LIVE's entry goes dead too, and with no live
    // mirrors left the broadcast falls back to the main window.
    drop(live_state);
    assert_eq!(live_window_ids(), vec![0]);
    // Empty registry (pre-first-window phase): same fallback. Keyed removal
    // again -- foreign sentinel entries (window.rs mirror test) stay put.
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .remove(&LIVE);
    assert_eq!(live_window_ids(), vec![0]);
  }
}

/// #180(a)/#180 coverage for the focus edge consumption (`design D7`) and the
/// scale broadcast dedup (`design D8`). The sentinel ids sit far above any
/// real OHOS window id and above the other test modules' sentinels; the
/// WINDOW_MIRRORS_TEST_LOCK serializes with the mirror-registry tests, and
/// every global the tests touch (HAS_FOCUS / LAST_FOCUSED_WINDOW_ID /
/// LAST_EFFECTIVE_SCALE / the mirrors) is saved and restored so a parallel
/// test cannot inherit our state.
#[cfg(test)]
mod focus_scale_tests {
  use super::super::window::{OHOSWindowKind, WindowStateMirror, WINDOW_MIRRORS_TEST_LOCK};
  use super::*;

  type LoopCell<T> = Arc<RefCell<Option<Box<dyn FnMut(event::Event<T>) + 'static>>>>;

  /// Compact descriptor of the focus-relevant events one handler invocation
  /// emitted: `"focus:<window id>:<bool>"` per Focused event.
  fn run_collected<T: 'static>(invoke: impl FnOnce(&LoopCell<T>)) -> Vec<String> {
    let out: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = out.clone();
    let cell: LoopCell<T> = Arc::new(RefCell::new(Some(Box::new(move |e: event::Event<T>| {
      if let event::Event::WindowEvent {
        window_id: window::WindowId(WindowId(id)),
        event: event::WindowEvent::Focused(focused),
      } = e
      {
        sink
          .lock()
          .expect("focus sink poisoned")
          .push(format!("focus:{id}:{focused}"));
      }
    }))));
    invoke(&cell);
    let collected = out.lock().expect("focus sink poisoned").clone();
    collected
  }

  /// Registers a live mirror for `window_id` with the given focused seed and
  /// returns the strong ref that keeps it alive.
  fn register_mirror(window_id: i64, focused: bool) -> Arc<WindowStateMirror> {
    register_mirror_kind(window_id, OHOSWindowKind::SubWindow, focused)
  }

  fn register_mirror_kind(
    window_id: i64,
    kind: OHOSWindowKind,
    focused: bool,
  ) -> Arc<WindowStateMirror> {
    let mirror = Arc::new(WindowStateMirror::new(kind, focused));
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .insert(window_id, Arc::downgrade(&mirror));
    mirror
  }

  fn set_last_focused(window_id: i64) {
    LAST_FOCUSED_WINDOW_ID.store(window_id, Ordering::Relaxed);
    LAST_FOCUS_FROM_WINDOW_TRACKING.store(false, Ordering::Relaxed);
  }

  fn set_last_focused_tracking(window_id: i64) {
    LAST_FOCUSED_WINDOW_ID.store(window_id, Ordering::Relaxed);
    LAST_FOCUS_FROM_WINDOW_TRACKING.store(true, Ordering::Relaxed);
  }

  fn last_focused() -> i64 {
    LAST_FOCUSED_WINDOW_ID.load(Ordering::Relaxed)
  }

  /// UT for #180(a) step 1 (design D7): a first sub-window gain edge forwards
  /// Focused(true); a gain edge over a still-focused previous holder
  /// pair-clears it first (mirror bit + synthesized Focused(false)) -- the
  /// paired semantics that keep ArkTS fast-switches (ACTIVE without a
  /// matching INACTIVE) from leaving a stale focused bit.
  #[test]
  fn ut_focus_drain_gain_edge_forwards_and_pairs_blur() {
    let _guard = WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|p| p.into_inner());
    const PREV: i64 = i64::MAX - 21;
    const NEW: i64 = i64::MAX - 22;
    let has_focus_before = HAS_FOCUS.load(Ordering::Relaxed);
    let prev_mirror = register_mirror(PREV, true);
    let new_mirror = register_mirror(NEW, false);
    set_last_focused(PREV);
    if let Ok(mut m) = KEYBOARD_MODIFIERS.lock() {
      *m = ModifiersState::empty();
    }

    // First gain for NEW over the still-focused PREV: paired blur on PREV,
    // then the regular gain on NEW.
    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_pending_window_focus(cell, NEW, true);
    });
    assert_eq!(
      events,
      vec![format!("focus:{PREV}:false"), format!("focus:{NEW}:true")],
      "gain edge must pair-clear the previous holder before the gain"
    );
    assert!(
      !prev_mirror.focused.load(Ordering::SeqCst),
      "paired blur did not clear PREV's focused bit"
    );
    assert!(
      new_mirror.focused.load(Ordering::SeqCst),
      "gain did not set NEW's focused bit"
    );
    assert_eq!(
      last_focused(),
      NEW,
      "gain edge must sync the shared snapshot"
    );

    HAS_FOCUS.store(has_focus_before, Ordering::Relaxed);
    set_last_focused(NO_FOCUSED_WINDOW_ID);
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .remove(&PREV);
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .remove(&NEW);
  }

  /// UT for #180(a) step 2 (design D7): a same-window same-state gain edge is
  /// swallowed -- zero WindowEvents, zero mirror writes, snapshot unchanged.
  #[test]
  fn ut_focus_drain_duplicate_gain_edge_is_swallowed() {
    let _guard = WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|p| p.into_inner());
    const W: i64 = i64::MAX - 22;
    let has_focus_before = HAS_FOCUS.load(Ordering::Relaxed);
    let mirror = register_mirror(W, true);
    set_last_focused(W);
    if let Ok(mut m) = KEYBOARD_MODIFIERS.lock() {
      *m = ModifiersState::empty();
    }

    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_pending_window_focus(cell, W, true);
    });
    assert!(events.is_empty(), "duplicate gain edge must emit nothing");
    assert!(
      mirror.focused.load(Ordering::SeqCst),
      "swallowed edge must not touch the mirror"
    );
    assert_eq!(
      last_focused(),
      W,
      "swallowed edge must not move the snapshot"
    );

    HAS_FOCUS.store(has_focus_before, Ordering::Relaxed);
    set_last_focused(NO_FOCUSED_WINDOW_ID);
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .remove(&W);
  }

  /// UT for #180(a) (design D7 loss edge): a loss edge applies only when the
  /// window is the recorded holder (blur write face + snapshot -> sentinel); a
  /// repeat loss edge for a window that is no longer the holder is
  /// swallowed. The holder blur clears the app-level HAS_FOCUS bit (the
  /// per-window path is the only focus source for independent UIAbility
  /// windows).
  #[test]
  fn ut_focus_drain_loss_edge_applies_only_to_recorded_holder() {
    let _guard = WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|p| p.into_inner());
    const W: i64 = i64::MAX - 23;
    const OTHER: i64 = i64::MAX - 24;
    let has_focus_before = HAS_FOCUS.load(Ordering::Relaxed);
    let mirror = register_mirror(W, true);
    let other_mirror = register_mirror(OTHER, false);
    set_last_focused(W);
    HAS_FOCUS.store(true, Ordering::Relaxed);

    // Stale blur for a non-holder: swallowed.
    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_pending_window_focus(cell, OTHER, false);
    });
    assert!(events.is_empty(), "blur for a non-holder must be swallowed");
    assert!(
      mirror.focused.load(Ordering::SeqCst),
      "swallowed blur must not touch the holder"
    );
    assert_eq!(
      last_focused(),
      W,
      "swallowed blur must not clear the snapshot"
    );

    // Holder blur: the blur write face + snapshot -> NO_FOCUSED_WINDOW_ID
    // and HAS_FOCUS cleared.
    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_pending_window_focus(cell, W, false);
    });
    assert_eq!(
      events,
      vec![format!("focus:{W}:false")],
      "holder blur must dispatch Focused(false)"
    );
    assert!(
      !mirror.focused.load(Ordering::SeqCst),
      "holder blur did not clear the focused bit"
    );
    assert_eq!(
      last_focused(),
      NO_FOCUSED_WINDOW_ID,
      "holder blur must clear the snapshot"
    );
    assert!(
      !HAS_FOCUS.load(Ordering::Relaxed),
      "holder blur must clear the app-level HAS_FOCUS"
    );

    // Repeat blur now finds no holder: swallowed.
    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_pending_window_focus(cell, W, false);
    });
    assert!(
      events.is_empty(),
      "repeat blur with no holder must be swallowed"
    );
    assert!(!other_mirror.focused.load(Ordering::SeqCst));

    HAS_FOCUS.store(has_focus_before, Ordering::Relaxed);
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .remove(&W);
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .remove(&OTHER);
  }

  /// UT for #180(a) step 3 (design D7): the stage path and the sub-window drain share
  /// LAST_FOCUSED_WINDOW_ID -- a stage gain (handle_gained_focus) syncs the
  /// snapshot the drain dedups against, so a cross-path duplicate gain edge
  /// for the same window is swallowed, while a sub-window gain over the
  /// stage-focused window still pair-clears it.
  #[test]
  fn ut_focus_stage_and_float_share_edge_snapshot() {
    let _guard = WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|p| p.into_inner());
    const STAGE: i64 = i64::MAX - 21;
    const FLOAT: i64 = i64::MAX - 22;
    let has_focus_before = HAS_FOCUS.load(Ordering::Relaxed);
    let stage_mirror = register_mirror(STAGE, false);
    let float_mirror = register_mirror(FLOAT, false);
    if let Ok(mut m) = KEYBOARD_MODIFIERS.lock() {
      *m = ModifiersState::empty();
    }

    // Stage gain (UIAbility ACTIVE): forwards and syncs the snapshot.
    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_gained_focus(cell, STAGE);
    });
    assert_eq!(
      events,
      vec![format!("focus:{STAGE}:true")],
      "stage gain must forward Focused(true)"
    );
    assert_eq!(
      last_focused(),
      STAGE,
      "stage gain must sync the shared snapshot"
    );
    assert!(stage_mirror.focused.load(Ordering::SeqCst));

    // Cross-path duplicate: a sub-window drain gain for the same window (already
    // recorded by the stage path) is swallowed.
    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_pending_window_focus(cell, STAGE, true);
    });
    assert!(
      events.is_empty(),
      "cross-path duplicate gain must be swallowed"
    );

    // Sub-window gain over the stage-focused window: paired blur on STAGE first.
    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_pending_window_focus(cell, FLOAT, true);
    });
    assert_eq!(
      events,
      vec![
        format!("focus:{STAGE}:false"),
        format!("focus:{FLOAT}:true")
      ],
      "sub-window gain over the stage holder must pair-clear it first"
    );
    assert!(!stage_mirror.focused.load(Ordering::SeqCst));
    assert!(float_mirror.focused.load(Ordering::SeqCst));

    HAS_FOCUS.store(has_focus_before, Ordering::Relaxed);
    set_last_focused(NO_FOCUSED_WINDOW_ID);
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .remove(&STAGE);
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .remove(&FLOAT);
  }

  /// The "none" sentinel must be distinct from the primary window's id 0:
  /// a gain edge for window 0 is forwarded (not swallowed as a duplicate of
  /// "none") and a loss edge for window 0 matches the holder and resets to
  /// the sentinel.
  #[test]
  fn ut_focus_main_window_zero_edges_use_sentinel_distinct_from_none() {
    let _guard = WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|p| p.into_inner());
    const MAIN: i64 = 0;
    let has_focus_before = HAS_FOCUS.load(Ordering::Relaxed);
    let mirror = register_mirror(MAIN, false);
    set_last_focused(NO_FOCUSED_WINDOW_ID);
    if let Ok(mut m) = KEYBOARD_MODIFIERS.lock() {
      *m = ModifiersState::empty();
    }

    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_pending_window_focus(cell, MAIN, true);
    });
    assert_eq!(
      events,
      vec![format!("focus:{MAIN}:true")],
      "primary window gain must not be swallowed as a duplicate of none"
    );
    assert!(mirror.focused.load(Ordering::SeqCst));
    assert_eq!(last_focused(), MAIN);

    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_pending_window_focus(cell, MAIN, false);
    });
    assert_eq!(events, vec![format!("focus:{MAIN}:false")]);
    assert!(!mirror.focused.load(Ordering::SeqCst));
    assert_eq!(
      last_focused(),
      NO_FOCUSED_WINDOW_ID,
      "primary window loss must clear the snapshot to the none sentinel"
    );

    HAS_FOCUS.store(has_focus_before, Ordering::Relaxed);
    set_last_focused(NO_FOCUSED_WINDOW_ID);
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .remove(&MAIN);
  }

  #[test]
  fn ut_focus_loss_with_missing_mirror_clears_snapshot() {
    let _guard = WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|p| p.into_inner());
    const W: i64 = i64::MAX - 25;
    let has_focus_before = HAS_FOCUS.load(Ordering::Relaxed);
    set_last_focused(W);
    // No mirror entry for W: the recorded holder's write was missed.
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .remove(&W);

    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_pending_window_focus(cell, W, false);
    });
    assert!(
      events.is_empty(),
      "missing mirror must not dispatch a blur that was never paired"
    );
    assert_eq!(
      last_focused(),
      NO_FOCUSED_WINDOW_ID,
      "loss edge must clear the snapshot even when the mirror entry is missing"
    );

    // A later gain for the same window is not swallowed as a duplicate.
    let mirror = register_mirror(W, false);
    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_pending_window_focus(cell, W, true);
    });
    assert_eq!(events, vec![format!("focus:{W}:true")]);
    assert!(mirror.focused.load(Ordering::SeqCst));

    HAS_FOCUS.store(has_focus_before, Ordering::Relaxed);
    set_last_focused(NO_FOCUSED_WINDOW_ID);
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .remove(&W);
  }

  #[test]
  fn ut_focus_stage_lost_focus_dedups_against_drain_blur_and_stale_holder() {
    let _guard = WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|p| p.into_inner());
    const W: i64 = i64::MAX - 26;
    const OTHER: i64 = i64::MAX - 27;
    let has_focus_before = HAS_FOCUS.load(Ordering::Relaxed);
    let mirror = register_mirror(W, true);
    let other_mirror = register_mirror(OTHER, true);
    set_last_focused(W);
    HAS_FOCUS.store(true, Ordering::Relaxed);

    // Per-window loss arrives first: emits the single Focused(false).
    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_pending_window_focus(cell, W, false);
    });
    assert_eq!(events, vec![format!("focus:{W}:false")]);
    assert_eq!(last_focused(), NO_FOCUSED_WINDOW_ID);

    // Stage LostFocus for the same window is a duplicate: no second blur,
    // HAS_FOCUS still clears.
    HAS_FOCUS.store(true, Ordering::Relaxed);
    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_lost_focus(cell, W);
    });
    assert!(
      events.is_empty(),
      "duplicate stage LostFocus must not emit a second Focused(false)"
    );
    assert!(!HAS_FOCUS.load(Ordering::Relaxed));
    assert_eq!(last_focused(), NO_FOCUSED_WINDOW_ID);

    // Stale stage LostFocus for a non-holder while OTHER holds focus: W's own
    // still-focused mirror bit must blur, while OTHER's mirror bit, snapshot,
    // and HAS_FOCUS stay intact.
    mirror.focused.store(true, Ordering::SeqCst);
    set_last_focused(OTHER);
    HAS_FOCUS.store(true, Ordering::Relaxed);
    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_lost_focus(cell, W);
    });
    assert_eq!(events, vec![format!("focus:{W}:false")]);
    assert!(
      HAS_FOCUS.load(Ordering::Relaxed),
      "stale stage LostFocus must not clear HAS_FOCUS while another window holds focus"
    );
    assert_eq!(
      last_focused(),
      OTHER,
      "stale stage LostFocus must not clobber another holder"
    );
    assert!(other_mirror.focused.load(Ordering::SeqCst));
    assert!(!mirror.focused.load(Ordering::SeqCst));

    // A second stale stage LostFocus for W with its mirror already cleared is
    // swallowed: no duplicate blur, OTHER still holds.
    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_lost_focus(cell, W);
    });
    assert!(events.is_empty());
    assert!(HAS_FOCUS.load(Ordering::Relaxed));
    assert_eq!(last_focused(), OTHER);

    HAS_FOCUS.store(has_focus_before, Ordering::Relaxed);
    set_last_focused(NO_FOCUSED_WINDOW_ID);
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .remove(&W);
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .remove(&OTHER);
  }

  /// A stage LostFocus for another window while a per-window-tracked sub-window
  /// holds focus is the app-level loss: the tracked holder is blurred, its
  /// snapshot cleared, and HAS_FOCUS cleared instead of staying stuck on.
  #[test]
  fn ut_focus_stage_lost_focus_releases_tracking_holder() {
    let _guard = WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|p| p.into_inner());
    const FLOAT: i64 = i64::MAX - 28;
    const STAGE: i64 = i64::MAX - 29;
    let has_focus_before = HAS_FOCUS.load(Ordering::Relaxed);
    let float_mirror = register_mirror(FLOAT, false);
    let stage_mirror = register_mirror(STAGE, false);
    set_last_focused(NO_FOCUSED_WINDOW_ID);
    HAS_FOCUS.store(true, Ordering::Relaxed);
    if let Ok(mut m) = KEYBOARD_MODIFIERS.lock() {
      *m = ModifiersState::empty();
    }

    // Sub-window gains via the per-window tracking path.
    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_pending_window_focus(cell, FLOAT, true);
    });
    assert_eq!(events, vec![format!("focus:{FLOAT}:true")]);
    assert_eq!(last_focused(), FLOAT);
    assert!(LAST_FOCUS_FROM_WINDOW_TRACKING.load(Ordering::Relaxed));
    assert!(float_mirror.focused.load(Ordering::SeqCst));

    // Stage inactive for the primary instance (another window): app-level
    // loss releases the tracked holder.
    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_lost_focus(cell, STAGE);
    });
    assert_eq!(events, vec![format!("focus:{FLOAT}:false")]);
    assert!(!HAS_FOCUS.load(Ordering::Relaxed));
    assert_eq!(last_focused(), NO_FOCUSED_WINDOW_ID);
    assert!(!LAST_FOCUS_FROM_WINDOW_TRACKING.load(Ordering::Relaxed));
    assert!(!float_mirror.focused.load(Ordering::SeqCst));
    assert!(!stage_mirror.focused.load(Ordering::SeqCst));

    // A repeat stage loss is a no-op (nothing left focused).
    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_lost_focus(cell, STAGE);
    });
    assert!(events.is_empty());
    assert!(!HAS_FOCUS.load(Ordering::Relaxed));

    HAS_FOCUS.store(has_focus_before, Ordering::Relaxed);
    set_last_focused(NO_FOCUSED_WINDOW_ID);
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .remove(&FLOAT);
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .remove(&STAGE);
  }

  /// A stage LostFocus for another instance while a per-window-tracked
  /// independent UIAbility window holds focus must not release that holder:
  /// it has its own stage/focus lifetime. Only the losing window's focused
  /// mirror bit is cleared when stale.
  #[test]
  fn ut_focus_stage_lost_focus_keeps_independent_uiability_holder() {
    let _guard = WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|p| p.into_inner());
    const HOLDER: i64 = i64::MAX - 32;
    const STAGE: i64 = i64::MAX - 33;
    let has_focus_before = HAS_FOCUS.load(Ordering::Relaxed);
    let last_before = LAST_FOCUSED_WINDOW_ID.load(Ordering::Relaxed);
    let tracking_before = LAST_FOCUS_FROM_WINDOW_TRACKING.load(Ordering::Relaxed);
    let holder_mirror = register_mirror_kind(HOLDER, OHOSWindowKind::UIAbility, false);
    let stage_mirror = register_mirror(STAGE, true);
    set_last_focused(NO_FOCUSED_WINDOW_ID);
    HAS_FOCUS.store(true, Ordering::Relaxed);

    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_pending_window_focus(cell, HOLDER, true);
    });
    assert_eq!(events, vec![format!("focus:{HOLDER}:true")]);
    assert_eq!(last_focused(), HOLDER);
    assert!(LAST_FOCUS_FROM_WINDOW_TRACKING.load(Ordering::Relaxed));

    // Another window's stage goes inactive (STAGE mirror is still focused):
    // the independent holder stays focused/recorded, HAS_FOCUS stays set,
    // and only STAGE is blurred.
    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_lost_focus(cell, STAGE);
    });
    assert_eq!(events, vec![format!("focus:{STAGE}:false")]);
    assert!(holder_mirror.focused.load(Ordering::SeqCst));
    assert!(!stage_mirror.focused.load(Ordering::SeqCst));
    assert_eq!(last_focused(), HOLDER);
    assert!(LAST_FOCUS_FROM_WINDOW_TRACKING.load(Ordering::Relaxed));
    assert!(HAS_FOCUS.load(Ordering::Relaxed));

    HAS_FOCUS.store(has_focus_before, Ordering::Relaxed);
    LAST_FOCUSED_WINDOW_ID.store(last_before, Ordering::Relaxed);
    LAST_FOCUS_FROM_WINDOW_TRACKING.store(tracking_before, Ordering::Relaxed);
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .remove(&HOLDER);
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .remove(&STAGE);
  }

  /// Destroying the recorded focus holder blurs it (while its mirror bit is
  /// still focused) and resets the snapshot and source flag.
  #[test]
  fn ut_focus_destroyed_holder_clears_snapshot() {
    let _guard = WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|p| p.into_inner());
    const HOLDER: i64 = i64::MAX - 30;
    const OTHER: i64 = i64::MAX - 31;
    let has_focus_before = HAS_FOCUS.load(Ordering::Relaxed);
    let holder_mirror = register_mirror(HOLDER, true);
    let other_mirror = register_mirror(OTHER, true);
    set_last_focused_tracking(HOLDER);
    HAS_FOCUS.store(true, Ordering::Relaxed);

    // Destroying a non-holder leaves the holder and HAS_FOCUS untouched.
    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_window_destroy(cell, OTHER);
    });
    assert!(events.is_empty());
    assert_eq!(last_focused(), HOLDER);
    assert!(LAST_FOCUS_FROM_WINDOW_TRACKING.load(Ordering::Relaxed));
    assert!(holder_mirror.focused.load(Ordering::SeqCst));
    assert!(HAS_FOCUS.load(Ordering::Relaxed));

    // Destroying the holder blurs it and clears the snapshot, source, and
    // app-level HAS_FOCUS bit.
    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_window_destroy(cell, HOLDER);
    });
    assert_eq!(events, vec![format!("focus:{HOLDER}:false")]);
    assert!(!holder_mirror.focused.load(Ordering::SeqCst));
    assert_eq!(last_focused(), NO_FOCUSED_WINDOW_ID);
    assert!(!LAST_FOCUS_FROM_WINDOW_TRACKING.load(Ordering::Relaxed));
    assert!(!HAS_FOCUS.load(Ordering::Relaxed));

    HAS_FOCUS.store(has_focus_before, Ordering::Relaxed);
    set_last_focused(NO_FOCUSED_WINDOW_ID);
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .remove(&HOLDER);
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .remove(&OTHER);
    let _ = other_mirror;
  }

  /// A new window seeds its focused mirror bit only when the app-level focus
  /// snapshot names it (or names nothing and it is the primary window id 0);
  /// a sub-window created while another window holds focus stays unfocused.
  #[test]
  fn ut_window_seeds_focused_follows_focus_snapshot() {
    let _guard = WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|p| p.into_inner());
    let has_focus_before = HAS_FOCUS.load(Ordering::Relaxed);
    let last_before = LAST_FOCUSED_WINDOW_ID.load(Ordering::Relaxed);
    let tracking_before = LAST_FOCUS_FROM_WINDOW_TRACKING.load(Ordering::Relaxed);

    HAS_FOCUS.store(true, Ordering::Relaxed);
    set_last_focused(0);
    assert!(window_seeds_focused(0));
    assert!(!window_seeds_focused(7));

    set_last_focused(7);
    assert!(window_seeds_focused(7));
    assert!(!window_seeds_focused(0));

    set_last_focused(NO_FOCUSED_WINDOW_ID);
    assert!(window_seeds_focused(0));
    assert!(!window_seeds_focused(7));

    HAS_FOCUS.store(false, Ordering::Relaxed);
    set_last_focused(7);
    assert!(!window_seeds_focused(7));

    HAS_FOCUS.store(has_focus_before, Ordering::Relaxed);
    LAST_FOCUSED_WINDOW_ID.store(last_before, Ordering::Relaxed);
    LAST_FOCUS_FROM_WINDOW_TRACKING.store(tracking_before, Ordering::Relaxed);
  }

  /// The shared idempotency helper behind loop teardown delivers
  /// `LoopDestroyed` once per flag: both the `MainEvent::Destroy` path and
  /// the `ControlFlow::Exit` retry path call it with their own flag cell, and
  /// a repeated call on the same cell is a no-op.
  #[test]
  fn ut_loop_destroyed_once_flag_is_shared() {
    let flag = Cell::new(false);
    let out: Arc<std::sync::Mutex<usize>> = Arc::new(std::sync::Mutex::new(0));
    let sink = out.clone();
    let cell: LoopCell<()> = Arc::new(RefCell::new(Some(Box::new(move |e: event::Event<()>| {
      if matches!(e, event::Event::LoopDestroyed) {
        *sink.lock().expect("loop sink poisoned") += 1;
      }
    }))));
    assert!(EventLoop::<()>::dispatch_loop_destroyed_once(&flag, &cell));
    assert!(!EventLoop::<()>::dispatch_loop_destroyed_once(&flag, &cell));
    assert!(!EventLoop::<()>::dispatch_loop_destroyed_once(&flag, &cell));
    assert_eq!(*out.lock().expect("loop sink poisoned"), 1);

    // A pre-set flag skips delivery.
    let pre_set = Cell::new(true);
    assert!(!EventLoop::<()>::dispatch_loop_destroyed_once(&pre_set, &cell));
    assert_eq!(*out.lock().expect("loop sink poisoned"), 1);
  }

  /// The real window-destroy helper drops the pinch baseline and releases the
  /// focus snapshot in one path.
  #[test]
  fn ut_window_destroy_clears_baseline_and_focus() {
    let _guard = WINDOW_MIRRORS_TEST_LOCK
      .lock()
      .unwrap_or_else(|p| p.into_inner());
    const W: i64 = i64::MAX - 34;
    let has_focus_before = HAS_FOCUS.load(Ordering::Relaxed);
    let last_before = LAST_FOCUSED_WINDOW_ID.load(Ordering::Relaxed);
    let tracking_before = LAST_FOCUS_FROM_WINDOW_TRACKING.load(Ordering::Relaxed);
    PINCH_LAST_SCALE.with(|last| {
      last.borrow_mut().insert(W, 1.5);
    });
    let mirror = register_mirror(W, true);
    set_last_focused_tracking(W);
    HAS_FOCUS.store(true, Ordering::Relaxed);

    let events = run_collected::<()>(|cell| {
      EventLoop::<()>::handle_window_destroy(cell, W);
    });
    assert_eq!(events, vec![format!("focus:{W}:false")]);
    assert!(!mirror.focused.load(Ordering::SeqCst));
    assert_eq!(last_focused(), NO_FOCUSED_WINDOW_ID);
    assert!(!LAST_FOCUS_FROM_WINDOW_TRACKING.load(Ordering::Relaxed));
    assert!(!HAS_FOCUS.load(Ordering::Relaxed));
    assert!(PINCH_LAST_SCALE.with(|last| !last.borrow().contains_key(&W)));

    HAS_FOCUS.store(has_focus_before, Ordering::Relaxed);
    LAST_FOCUSED_WINDOW_ID.store(last_before, Ordering::Relaxed);
    LAST_FOCUS_FROM_WINDOW_TRACKING.store(tracking_before, Ordering::Relaxed);
    WINDOW_MIRRORS
      .lock()
      .expect("WINDOW_MIRRORS poisoned")
      .remove(&W);
  }

  /// UT for #180 (design D8): the same scale value forwarded repeatedly
  /// forwards exactly once -- the first event seeds/forwards, bitwise-equal
  /// repeats are swallowed, and a real change forwards again. Also asserts
  /// the ThemeChanged guard's independence: deduping scale never touches
  /// LAST_EFFECTIVE_THEME and vice versa.
  #[test]
  fn ut_scale_dedup_forwards_change_once_and_swallows_repeats() {
    let scale_before = LAST_EFFECTIVE_SCALE.swap(0, Ordering::Relaxed);
    let theme_before = LAST_EFFECTIVE_THEME.load(Ordering::Relaxed);

    // First event (unseeded 0-bits) forwards.
    assert!(scale_should_forward(1.5), "first scale event must forward");
    // Three repeats of the same value: one repeat would be the "same value 3
    // sends" -- all three are swallowed (the single forward above is the one).
    assert!(!scale_should_forward(1.5), "repeat #1 must be swallowed");
    assert!(!scale_should_forward(1.5), "repeat #2 must be swallowed");
    assert!(!scale_should_forward(1.5), "repeat #3 must be swallowed");
    // A real change forwards again.
    assert!(scale_should_forward(2.0), "a changed scale must forward");
    assert!(
      !scale_should_forward(2.0),
      "repeat after the change must be swallowed"
    );
    // A different value whose f64 bits differ forwards. NOTE: `2.0 +
    // f64::EPSILON` is NOT a bitwise change -- EPSILON (2^-52) is half the ULP
    // at 2.0 (ULP = 2^-51 there), so the sum rounds back to exactly 2.0. Step
    // one bit instead.
    assert!(
      scale_should_forward(f64::from_bits(2.0f64.to_bits() + 1)),
      "bitwise change must forward"
    );

    // Theme independence: scale dedup left the theme snapshot untouched, and
    // a theme value still passes through its own guard.
    assert_eq!(
      LAST_EFFECTIVE_THEME.load(Ordering::Relaxed),
      theme_before,
      "scale dedup must not touch the theme snapshot"
    );

    LAST_EFFECTIVE_SCALE.store(scale_before, Ordering::Relaxed);
  }
}

/// PR#28 review gate F11: the T28-10 cursor warn-once latch had zero UT. A
/// capturing logger is required because the ONLY observable difference
/// between the first untracked read and the follow-ups is the log level --
/// the mapped error is the same NotSupported every time. The logger is
/// installed once per process (log::set_boxed_logger is one-shot) and
/// records (level, message) pairs; other #[test]s may log concurrently, so
/// the assertions filter on the exact untracked-cursor message.
///
/// PR#28 round-2 gate F6 (precondition note): this UT relies on the
/// CONVENTION that no other tao UT feeds the process cursor statics - there
/// is no mechanical lock enforcing it. The `CAPTURED_LOGS` capture buffer
/// and openharmony-ability's `EVER_FED` cursor static are shared across
/// every test in the process, so any future feed-side UT must be serialized
/// or isolated against this module, otherwise the shared state turns these
/// assertions randomly red.
#[cfg(test)]
mod cursor_untracked_tests {
  use super::*;

  // std::sync::LazyLock requires Rust 1.80. That does not conflict with
  // Cargo.toml's `rust-version = "1.74"`: 1.74 is the MSRV of consumers
  // building for standard (non-ohos) targets, and ohos-gated code - this
  // module tree is `#[cfg(target_env = "ohos")]` - is compiled out of
  // their build surface entirely. The ohos target - test and non-test code
  // alike - is built with the OHOS toolchain, and non-test ohos code already
  // relies on LazyLock (WINDOW_MIRRORS and PENDING_WINDOW_OPS in window.rs,
  // LAST_DISPATCHED_RECTS above), so that toolchain's version must already
  // be >= 1.80. That floor is a derived fact, not a mechanism: the repo has
  // no carrier that pins the OHOS toolchain (no rust-toolchain.toml, no
  // .cargo toolchain pin); the only toolchain version pin anywhere in the
  // repo is CI's dtolnay/rust-toolchain@1.74, which serves the standard
  // target matrix and neither records 1.80 nor contains an ohos target. The
  // floor is therefore inferred from the existing LazyLock use sites, and no
  // file enforces it for the ohos target. This test-only static adds no new
  // requirement beyond that derived floor.
  static CAPTURED_LOGS: std::sync::LazyLock<std::sync::Mutex<Vec<(log::Level, String)>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

  struct CaptureLogger;

  impl log::Log for CaptureLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
      metadata.level() <= log::Level::Debug
    }
    fn log(&self, record: &log::Record) {
      if let Ok(mut logs) = CAPTURED_LOGS.lock() {
        logs.push((record.level(), record.args().to_string()));
      }
    }
    fn flush(&self) {}
  }

  fn ensure_capture_logger() {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
      // One-shot per process; if a logger is somehow already installed the
      // Err is ignored and its records simply do not reach CAPTURED_LOGS
      // (the asserts below would then fail loudly instead of passing
      // vacuously).
      let _ = log::set_boxed_logger(Box::new(CaptureLogger));
      // The runtime max level starts gated: open it to Debug so the latch's
      // degraded leg (log::debug!) is actually observable.
      log::set_max_level(log::LevelFilter::Debug);
    });
  }

  fn count_untracked_records(level: log::Level) -> usize {
    CAPTURED_LOGS
      .lock()
      .unwrap_or_else(|p| p.into_inner())
      .iter()
      .filter(|(l, msg)| *l == level && msg.starts_with("cursor_position: untracked"))
      .count()
  }

  /// Gate F11: the T28-10 warn-once latch. The first untracked read in the
  /// process logs at WARN, every later one degrades to DEBUG (hilog flood
  /// guard); the mapped error is NotSupported in both legs. Precondition:
  /// the process cursor statics (openharmony-ability EVER_FED) must still be
  /// unfed -- no other tao UT feeds the cursor, so the pristine state holds;
  /// a feed from a future UT would fail the first assert below instead of
  /// producing a false green.
  #[test]
  fn ut_cursor_untracked_warns_once_then_degrades_to_debug() {
    ensure_capture_logger();
    // Re-arm the latch: device UTs share one process, so the first-warn slot
    // must be owned by THIS test regardless of execution order.
    UNTRACKED_CURSOR_WARNED.store(false, Ordering::Relaxed);
    let app = OpenHarmonyApp::new();
    CAPTURED_LOGS
      .lock()
      .unwrap_or_else(|p| p.into_inner())
      .clear();

    // First read: NotSupported + exactly one WARN record.
    let first = cursor_position_from_app(&app);
    assert!(
      matches!(first, Err(error::ExternalError::NotSupported(_))),
      "an unfed cursor must map CursorUntracked onto NotSupported (got {first:?}) — if this reads Ok, another test fed the cursor statics and this UT lost its precondition"
    );
    assert_eq!(
      count_untracked_records(log::Level::Warn),
      1,
      "the first untracked read must log exactly one WARN record (T28-10)"
    );
    assert_eq!(
      count_untracked_records(log::Level::Debug),
      0,
      "the first untracked read must not log at DEBUG"
    );

    // Second read: the same NotSupported error, but the record degrades to
    // DEBUG.
    let second = cursor_position_from_app(&app);
    assert!(
      matches!(second, Err(error::ExternalError::NotSupported(_))),
      "the latch must not change the mapped error"
    );
    assert_eq!(
      count_untracked_records(log::Level::Warn),
      1,
      "follow-up untracked reads must not warn again"
    );
    assert_eq!(
      count_untracked_records(log::Level::Debug),
      1,
      "follow-up untracked reads must degrade to DEBUG (hilog flood guard)"
    );
    // Steady state: the latch stays tripped (the production steady state
    // after any untracked read).
  }
}

#[cfg(test)]
mod terminate_close_tests {
  use super::*;
  use openharmony_ability::TerminateAnswer;

  type LoopCell<T> = Arc<RefCell<Option<Box<dyn FnMut(event::Event<T>) + 'static>>>>;

  fn loop_cell<T: 'static>(handler: impl FnMut(event::Event<T>) + 'static) -> LoopCell<T> {
    Arc::new(RefCell::new(Some(Box::new(handler))))
  }

  /// PC/2in1 `onPrepareToTerminate` path, vetoed: the probe reaches the
  /// embedder as `Event::PrepareToTerminate`, its `answer.prevent()` is
  /// observed by the ability-side `TerminateAnswer` (so the ArkTS caller
  /// cancels the termination), and the probe arm itself synthesizes no close
  /// request.
  #[test]
  fn ut_prepare_to_terminate_veto_records_answer_and_skips_close() {
    let answer = TerminateAnswer::new();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = seen.clone();
    let cell: LoopCell<()> = loop_cell(move |e| match e {
      event::Event::PrepareToTerminate { answer } => {
        sink
          .lock()
          .expect("terminate sink poisoned")
          .push("PrepareToTerminate".to_string());
        answer.prevent();
      }
      event::Event::WindowEvent {
        window_id: window::WindowId(WindowId(id)),
        event: event::WindowEvent::CloseRequested,
      } => {
        sink
          .lock()
          .expect("terminate sink poisoned")
          .push(format!("CloseRequested({id})"));
      }
      _ => {}
    });

    EventLoop::<()>::handle_prepare_to_terminate(&cell, &answer);

    assert!(
      answer.is_prevented(),
      "answer.prevent() in the handler must be visible to the ArkTS caller"
    );
    assert_eq!(
      *seen.lock().expect("terminate sink poisoned"),
      vec!["PrepareToTerminate".to_string()],
      "a vetoed probe must not synthesize a close request"
    );
  }

  /// PC/2in1 `onPrepareToTerminate` path, accepted: a probe that does not call
  /// `prevent()` leaves the answer false; the ability then calls
  /// `requestWindowClose(0, mainWindow)`, whose close interceptor dispatches
  /// `MainEvent::WindowCloseRequested { window_id: 0 }`, which surfaces as
  /// `WindowEvent::CloseRequested` on the primary window (the runtime's
  /// CloseRequested / ExitRequested workflow owns the decision).
  #[test]
  fn ut_prepare_to_terminate_accepted_then_close_requested_reaches_primary_window() {
    let answer = TerminateAnswer::new();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = seen.clone();
    let cell: LoopCell<()> = loop_cell(move |e| match e {
      event::Event::PrepareToTerminate { .. } => {
        sink
          .lock()
          .expect("terminate sink poisoned")
          .push("PrepareToTerminate".to_string());
      }
      event::Event::WindowEvent {
        window_id: window::WindowId(WindowId(id)),
        event: event::WindowEvent::CloseRequested,
      } => {
        sink
          .lock()
          .expect("terminate sink poisoned")
          .push(format!("CloseRequested({id})"));
      }
      _ => {}
    });

    EventLoop::<()>::handle_prepare_to_terminate(&cell, &answer);
    assert!(
      !answer.is_prevented(),
      "a probe that does not call prevent() must leave the termination allowed"
    );
    assert_eq!(
      *seen.lock().expect("terminate sink poisoned"),
      vec!["PrepareToTerminate".to_string()],
      "the probe arm itself must not synthesize a close request; the ability hands off separately"
    );

    EventLoop::<()>::handle_window_close_requested(&cell, 0);
    assert_eq!(
      *seen.lock().expect("terminate sink poisoned"),
      vec![
        "PrepareToTerminate".to_string(),
        "CloseRequested(0)".to_string(),
      ],
      "the PC/2in1 accepted-probe handoff must route requestWindowClose's WindowCloseRequested to the primary window's CloseRequested"
    );
  }

  /// The per-window close path (API 15+ title-bar ✕ via `windowWillClose`,
  /// and `NativeWindowAbility.onPrepareToTerminate`'s `requestWindowClose`):
  /// `WindowCloseRequested` routes by the real OHOS window id, not id 0.
  #[test]
  fn ut_window_close_requested_routes_by_window_id() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = seen.clone();
    let cell: LoopCell<()> = loop_cell(move |e| {
      if let event::Event::WindowEvent {
        window_id: window::WindowId(WindowId(id)),
        event: event::WindowEvent::CloseRequested,
      } = e
      {
        sink.lock().expect("terminate sink poisoned").push(id);
      }
    });

    EventLoop::<()>::handle_window_close_requested(&cell, 7);

    assert_eq!(*seen.lock().expect("terminate sink poisoned"), vec![7]);
  }

  /// Task 2.9 session check: without an active bridge session (a fresh
  /// `OpenHarmonyApp` has none) the exit-chain attempt reports `SessionGone`
  /// and the terminate closure is not invoked, because `with_main_thread_bridge`
  /// could never succeed; the loop keeps `p.exit` set so a fresh session's
  /// next MainEvent completes the exit.
  #[test]
  fn ut_terminate_attempt_reports_session_gone_without_active_session() {
    let app = OpenHarmonyApp::new();
    let retries = Cell::new(0);
    let generation = Cell::new(None);
    let called = Cell::new(false);
    let outcome = EventLoop::<()>::terminate_attempt(&app, &retries, &generation, || {
      called.set(true);
      Ok(())
    });
    assert_eq!(outcome, TerminateAttempt::SessionGone);
    assert!(
      !called.get(),
      "terminate must not run without an active bridge session"
    );
    assert_eq!(retries.get(), 0, "SessionGone must not spend retry budget");
    assert_eq!(
      generation.get(),
      None,
      "SessionGone must not record a retry generation"
    );
  }

  fn terminate_err() -> openharmony_ability::napi_ohos::Result<()> {
    Err(openharmony_ability::napi_ohos::Error::from_reason(
      "transient terminate failure",
    ))
  }

  /// Transient terminate errors spend the per-generation retry budget and
  /// report `Retry`; a later success reports `Done`.
  #[test]
  fn ut_terminate_attempt_retries_transient_failure_then_done() {
    let retries = Cell::new(0);
    let generation = Cell::new(None);
    let outcome = EventLoop::<()>::terminate_attempt_with_generation(
      &retries,
      &generation,
      Some(7),
      terminate_err,
    );
    assert_eq!(outcome, TerminateAttempt::Retry);
    assert_eq!(retries.get(), 1, "a failed terminate spends one retry");
    assert_eq!(generation.get(), Some(7), "generation is recorded");

    let outcome =
      EventLoop::<()>::terminate_attempt_with_generation(&retries, &generation, Some(7), || Ok(()));
    assert_eq!(outcome, TerminateAttempt::Done);
    assert_eq!(
      generation.get(),
      Some(7),
      "a successful attempt keeps the generation"
    );
  }

  /// Once the budget is spent for the current generation, `terminate` is not
  /// invoked and `RetriesExhausted` is returned on every subsequent attempt.
  #[test]
  fn ut_terminate_attempt_exhausts_retry_budget_without_invoking_terminate() {
    let retries = Cell::new(0);
    let generation = Cell::new(None);
    for attempt in 1..=MAX_TERMINATE_RETRIES {
      let outcome = EventLoop::<()>::terminate_attempt_with_generation(
        &retries,
        &generation,
        Some(3),
        terminate_err,
      );
      assert_eq!(outcome, TerminateAttempt::Retry);
      assert_eq!(retries.get(), attempt);
    }
    assert_eq!(retries.get(), MAX_TERMINATE_RETRIES);

    let called = Cell::new(false);
    let outcome =
      EventLoop::<()>::terminate_attempt_with_generation(&retries, &generation, Some(3), || {
        called.set(true);
        Ok(())
      });
    assert_eq!(outcome, TerminateAttempt::RetriesExhausted);
    assert!(
      !called.get(),
      "an exhausted generation must not invoke terminate again"
    );
    assert_eq!(
      retries.get(),
      MAX_TERMINATE_RETRIES,
      "RetriesExhausted must not change the spent budget"
    );
  }

  /// A new bridge session generation resets the exhausted budget so the exit
  /// chain can complete after a fresh session attaches.
  #[test]
  fn ut_terminate_attempt_generation_change_resets_retry_budget() {
    let retries = Cell::new(MAX_TERMINATE_RETRIES);
    let generation = Cell::new(Some(7));
    let outcome =
      EventLoop::<()>::terminate_attempt_with_generation(&retries, &generation, Some(8), || Ok(()));
    assert_eq!(outcome, TerminateAttempt::Done);
    assert_eq!(
      retries.get(),
      0,
      "a new session generation resets the retry budget"
    );
    assert_eq!(generation.get(), Some(8));

    // A fresh generation that also fails starts its own budget at 1.
    let retries = Cell::new(MAX_TERMINATE_RETRIES);
    let generation = Cell::new(Some(9));
    let outcome = EventLoop::<()>::terminate_attempt_with_generation(
      &retries,
      &generation,
      Some(10),
      terminate_err,
    );
    assert_eq!(outcome, TerminateAttempt::Retry);
    assert_eq!(retries.get(), 1);
    assert_eq!(generation.get(), Some(10));
  }

  /// A released session (`None` current generation) reports `SessionGone` even
  /// when the previous generation had spent its whole budget, and does not
  /// record or reset the generation/budget state.
  #[test]
  fn ut_terminate_attempt_session_gone_preserves_exhausted_budget() {
    let retries = Cell::new(MAX_TERMINATE_RETRIES);
    let generation = Cell::new(Some(4));
    let called = Cell::new(false);
    let outcome =
      EventLoop::<()>::terminate_attempt_with_generation(&retries, &generation, None, || {
        called.set(true);
        Ok(())
      });
    assert_eq!(outcome, TerminateAttempt::SessionGone);
    assert!(!called.get());
    assert_eq!(retries.get(), MAX_TERMINATE_RETRIES);
    assert_eq!(generation.get(), Some(4));
  }
}
