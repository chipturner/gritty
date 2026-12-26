//! OS-level network path change notifications.
//!
//! On macOS this wraps `nw_path_monitor` from Network.framework, which fires
//! whenever the default network path changes -- wifi join/leave, ethernet
//! plug/unplug, VPN up/down, or a wake-from-sleep route restore. On every
//! other platform it is a no-op whose [`NetWatcher::changed`] future never
//! resolves.
//!
//! The watcher is purely advisory: callers use it to short-circuit a backoff
//! sleep or trigger an immediate liveness probe. All correctness still rests
//! on the existing wall-clock heartbeat / probe machinery.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use tokio::sync::Notify;

/// Current usability of the default network path as reported by the OS.
///
/// Only `Unsatisfied` is treated as a hard "don't bother trying" signal by
/// callers; `Unknown` (non-macOS, or monitor not yet primed) means behave as
/// before this type existed.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum PathStatus {
    /// No information -- platform has no monitor, or it hasn't reported yet.
    Unknown,
    /// OS reports a usable route exists.
    Satisfied,
    /// OS reports no usable route. Connection attempts will fail locally.
    Unsatisfied,
}

impl PathStatus {
    fn from_raw(raw: u8) -> Self {
        // nw_path_status_t: invalid=0, satisfied=1, unsatisfied=2,
        // satisfiable=3. Satisfiable ("could become satisfied on attempt",
        // e.g. on-demand VPN / cellular) is deliberately NOT mapped to
        // Unsatisfied so callers still try -- the attempt itself may bring
        // the path up.
        match raw {
            1 => Self::Satisfied,
            2 => Self::Unsatisfied,
            _ => Self::Unknown,
        }
    }
}

/// Handle to a background OS network-path monitor.
///
/// Construct with [`NetWatcher::spawn`]; await [`NetWatcher::changed`] inside
/// a `select!` to be woken on the next path-change edge. On non-macOS this is
/// an inert stub.
pub struct NetWatcher {
    path: Arc<PathState>,
    _imp: imp::Monitor,
}

/// What the OS has reported so far, shared with the platform monitor.
struct PathState {
    notify: Notify,
    status: AtomicU8,
    /// See [`NetWatcher::saw_outage`].
    saw_outage: AtomicBool,
}

impl PathState {
    /// Record a status report. Changes are latched here and not where they
    /// are read, because reports coalesce: a reader that was busy while the
    /// path went down and came back only ever sees the final status.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn record(&self, raw: u8) {
        self.status.store(raw, Ordering::SeqCst);
        if PathStatus::from_raw(raw) == PathStatus::Unsatisfied {
            self.saw_outage.store(true, Ordering::SeqCst);
        }
    }
}

impl NetWatcher {
    /// Start the platform monitor. Never fails: on error (or on platforms
    /// without an implementation) the returned watcher is inert.
    pub fn spawn() -> Self {
        let path = Arc::new(PathState {
            notify: Notify::new(),
            status: AtomicU8::new(0),
            saw_outage: AtomicBool::new(false),
        });
        let _imp = imp::Monitor::start(path.clone());
        Self { path, _imp }
    }

    /// Resolve on the next network path change.
    ///
    /// Uses `Notify::notify_one`, so at most one change is latched while no
    /// one is waiting; bursts coalesce into a single wakeup.
    pub async fn changed(&self) {
        self.path.notify.notified().await;
    }

    /// Latest path status reported by the OS. `Unknown` until the monitor's
    /// first callback fires (and permanently on non-macOS).
    pub fn status(&self) -> PathStatus {
        PathStatus::from_raw(self.path.status.load(Ordering::SeqCst))
    }

    /// Whether the path has been `Unsatisfied` since the last
    /// [`Self::forget_past_outage`]. A change report without an outage is
    /// interface noise.
    pub fn saw_outage(&self) -> bool {
        self.path.saw_outage.load(Ordering::SeqCst)
    }

    /// Forget an outage that is over. One that is still going on stays
    /// recorded, so its end is recognized as a recovery.
    pub fn forget_past_outage(&self) {
        // Clear before reading the status, so that an outage reported in
        // between is not lost.
        self.path.saw_outage.store(false, Ordering::SeqCst);
        if self.status() == PathStatus::Unsatisfied {
            self.path.saw_outage.store(true, Ordering::SeqCst);
        }
    }

    /// Report a path change as the OS monitor would.
    #[cfg(test)]
    pub(crate) fn report(&self, raw: u8) {
        self.path.record(raw);
        self.path.notify.notify_one();
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::PathState;
    use block2::{Block, RcBlock};
    use std::ffi::{c_int, c_void};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    // Network.framework (nw_*) -- opaque object pointers.
    #[link(name = "Network", kind = "framework")]
    unsafe extern "C" {
        fn nw_path_monitor_create() -> *mut c_void;
        fn nw_path_monitor_set_update_handler(
            monitor: *mut c_void,
            handler: &Block<dyn Fn(*mut c_void)>,
        );
        fn nw_path_monitor_set_queue(monitor: *mut c_void, queue: *mut c_void);
        fn nw_path_monitor_start(monitor: *mut c_void);
        fn nw_path_monitor_cancel(monitor: *mut c_void);
        fn nw_path_get_status(path: *mut c_void) -> c_int;
        fn nw_release(obj: *mut c_void);
    }

    // libdispatch lives in libSystem; no explicit #[link] needed on macOS.
    unsafe extern "C" {
        fn dispatch_queue_create(label: *const i8, attr: *mut c_void) -> *mut c_void;
        fn dispatch_release(obj: *mut c_void);
    }

    /// Live handle: `Some` only when the monitor actually started. The
    /// framework retains its own copy of the block, but we keep the
    /// `RcBlock` here so its lifetime is visibly tied to the monitor.
    pub(super) struct Monitor(Option<Inner>);

    struct Inner {
        monitor: *mut c_void,
        queue: *mut c_void,
        _handler: RcBlock<dyn Fn(*mut c_void)>,
    }

    // SAFETY: the raw pointers are nw/dispatch objects that are safe to cancel
    // and release from any thread; we only touch them in Drop.
    unsafe impl Send for Monitor {}
    unsafe impl Sync for Monitor {}

    impl Monitor {
        pub(super) fn start(path_state: Arc<PathState>) -> Self {
            // SAFETY: straightforward FFI -- all pointers are produced by the
            // framework and only passed back to it. Null returns are handled.
            unsafe {
                let monitor = nw_path_monitor_create();
                if monitor.is_null() {
                    return Self(None);
                }
                let queue =
                    dispatch_queue_create(c"gritty.netwatch".as_ptr(), std::ptr::null_mut());
                if queue.is_null() {
                    nw_release(monitor);
                    return Self(None);
                }
                // nw_path_monitor fires once with the initial path right after
                // start(); record that status (so .status() is accurate
                // immediately) but swallow the notify so the first
                // changed().await reflects an actual transition, not startup.
                let primed = AtomicBool::new(false);
                let handler = RcBlock::new(move |path: *mut c_void| {
                    let raw = nw_path_get_status(path);
                    path_state.record(raw as u8);
                    if primed.swap(true, Ordering::Relaxed) {
                        path_state.notify.notify_one();
                    }
                });
                nw_path_monitor_set_update_handler(monitor, &handler);
                nw_path_monitor_set_queue(monitor, queue);
                nw_path_monitor_start(monitor);
                Self(Some(Inner { monitor, queue, _handler: handler }))
            }
        }
    }

    impl Drop for Monitor {
        fn drop(&mut self) {
            if let Some(inner) = self.0.take() {
                // SAFETY: pointers came from the create calls above and are
                // released exactly once here.
                unsafe {
                    nw_path_monitor_cancel(inner.monitor);
                    nw_release(inner.monitor);
                    dispatch_release(inner.queue);
                }
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::PathState;
    use std::sync::Arc;

    pub(super) struct Monitor;

    impl Monitor {
        pub(super) fn start(_path_state: Arc<PathState>) -> Self {
            Self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn spawn_and_drop_does_not_panic() {
        let w = NetWatcher::spawn();
        drop(w);
    }

    #[tokio::test]
    async fn changed_does_not_fire_spuriously_at_startup() {
        let w = NetWatcher::spawn();
        let fired = tokio::time::timeout(Duration::from_millis(200), w.changed()).await;
        assert!(fired.is_err(), "changed() resolved without a real path change");
    }

    #[tokio::test]
    async fn an_outage_is_remembered_after_the_path_is_back() {
        let w = NetWatcher::spawn();
        w.report(2);
        w.report(1);
        assert_eq!(w.status(), PathStatus::Satisfied);
        assert!(w.saw_outage());
        w.forget_past_outage();
        assert!(!w.saw_outage());
    }

    #[tokio::test]
    async fn an_ongoing_outage_is_not_forgotten() {
        let w = NetWatcher::spawn();
        w.report(2);
        w.forget_past_outage();
        assert!(w.saw_outage());
    }

    #[test]
    fn path_status_from_raw_maps_nw_values() {
        assert_eq!(PathStatus::from_raw(0), PathStatus::Unknown); // invalid
        assert_eq!(PathStatus::from_raw(1), PathStatus::Satisfied);
        assert_eq!(PathStatus::from_raw(2), PathStatus::Unsatisfied);
        // satisfiable: deliberately Unknown so callers still attempt
        assert_eq!(PathStatus::from_raw(3), PathStatus::Unknown);
        assert_eq!(PathStatus::from_raw(99), PathStatus::Unknown);
    }
}
