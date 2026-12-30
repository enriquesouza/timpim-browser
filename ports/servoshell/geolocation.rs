/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A [`GeolocationDelegate`](servo::GeolocationDelegate) for macOS backed by CoreLocation
//! (`CLLocationManager`).
//!
//! Design notes:
//! - CoreLocation delivers its delegate callbacks on the run loop of the thread that created the
//!   `CLLocationManager`, so everything Objective-C lives on a dedicated "CoreLocation" thread
//!   that runs a `CFRunLoop`. Requests arrive from Servo's event loop through a plain queue and
//!   are injected into that run loop with a `CFRunLoopSource`.
//! - All requests and watches are answered from the CoreLocation thread (or from the timeout
//!   threads, which only hold the shared lock while settling a request). The reply channel
//!   (`GenericCallback`) is `Send`, and the script-side callback only queues a task onto the
//!   geolocation task source, so calling it from a foreign thread is safe.
//! - The engine prompts the user for the "geolocation" permission before this backend is ever
//!   reached; `requestWhenInUseAuthorization` then triggers the macOS system prompt on first use.
//!   An app bundle (or embedded `__TEXT,__info_plist` section) without
//!   `NSLocationWhenInUseUsageDescription` makes that request fail silently, so the packaged app
//!   must carry the key.

use core::ffi::c_void;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use log::error;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, ClassType, define_class, msg_send};
use objc2_core_foundation::{
    CFRetained, CFRunLoop, CFRunLoopSource, CFRunLoopSourceContext, kCFRunLoopDefaultMode,
};
use objc2_core_location::{
    CLAuthorizationStatus, CLError, CLLocation, CLLocationManager, CLLocationManagerDelegate,
    kCLDistanceFilterNone, kCLErrorDomain, kCLLocationAccuracyBest,
    kCLLocationAccuracyHundredMeters,
};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use servo::{
    GeolocationDelegate, GeolocationError, GeolocationPositionData, GeolocationWatchId,
    PositionRequest, PositionWatch, WebView,
};

/// How long a one-shot request may take before the backend gives up. Pages can pass their own
/// shorter timeout, which the engine enforces on top of this one.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// How old a cached fix may be to answer a one-shot request without asking CoreLocation.
const CACHED_POSITION_MAX_AGE_SECS: f64 = 60.0;

/// Work handed to the CoreLocation thread by the delegate.
enum Request {
    /// A one-shot `getCurrentPosition()`, with the ticket used by its timeout.
    Acquire(PositionRequest, u64),
    StartWatch(PositionWatch),
    StopWatch(GeolocationWatchId),
}

/// A request parked while the system authorization status is `NotDetermined`.
enum ParkedRequest {
    Acquire(PositionRequest, u64),
    Watch(PositionWatch),
}

/// A one-shot request waiting for the next fix.
struct OneshotRequest {
    ticket: u64,
    request: PositionRequest,
}

/// The most recent fix, kept so that fresh positions can be served without touching
/// CoreLocation again.
struct CachedPosition {
    position: GeolocationPositionData,
    /// Seconds since the Unix epoch, as reported by CoreLocation for the fix.
    timestamp: f64,
}

/// State shared between the CoreLocation thread, the timeout threads and (via the inbox) the
/// Servo event loop. Everything in here is plain Rust data, so `Mutex` gives us `Sync` for free.
#[derive(Default)]
struct SharedState {
    /// One-shot requests waiting for the next fix.
    oneshots: Vec<OneshotRequest>,
    /// Whether a `requestLocation()` call is still outstanding.
    oneshot_in_flight: bool,
    /// Ongoing `watchPosition()` subscriptions.
    watches: HashMap<GeolocationWatchId, PositionWatch>,
    /// Requests parked while the system authorization status is `NotDetermined`.
    parked: Vec<ParkedRequest>,
    /// Whether the manager is currently running `startUpdatingLocation` for the watches.
    updating: bool,
    cached: Option<CachedPosition>,
}

impl SharedState {
    /// Whether any current consumer asked for high accuracy.
    fn wants_high_accuracy(&self) -> bool {
        self.oneshots
            .iter()
            .any(|oneshot| oneshot.request.options().high_accuracy) ||
            self.watches
                .values()
                .any(|watch| watch.options().high_accuracy)
    }
}

/// The shared state, created on first use.
fn shared() -> MutexGuard<'static, SharedState> {
    static SHARED: OnceLock<Mutex<SharedState>> = OnceLock::new();
    SHARED
        .get_or_init(|| Mutex::new(SharedState::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Requests waiting for the CoreLocation thread to pick them up.
fn inbox() -> MutexGuard<'static, Vec<Request>> {
    static INBOX: OnceLock<Mutex<Vec<Request>>> = OnceLock::new();
    INBOX
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Tickets handed to one-shot requests so their detached timeout threads can find them again.
static NEXT_TICKET: AtomicU64 = AtomicU64::new(0);

/// Guards against calling `requestWhenInUseAuthorization` more than once.
static AUTHORIZATION_REQUESTED: AtomicBool = AtomicBool::new(false);

/// The `CLLocationManager` and the Objective-C delegate object that CoreLocation calls back
/// into. Both are created on (and confined to) the CoreLocation thread.
struct CoreLocationThreadState {
    manager: Retained<CLLocationManager>,
    /// Only kept so that the delegate lives as long as the manager: CoreLocation holds it weakly.
    #[allow(dead_code)]
    delegate: Retained<LocationDelegate>,
}

thread_local! {
    static CORE_LOCATION: RefCell<Option<CoreLocationThreadState>> = const { RefCell::new(None) };
}

/// The handles used to wake the CoreLocation run loop from another thread.
struct Wakeup {
    source: CFRetained<CFRunLoopSource>,
    run_loop: CFRetained<CFRunLoop>,
}

// SAFETY: `CFRunLoopSource::signal()`, `CFRunLoop::wake_up()` and `CFRunLoop::stop()` are
// documented as thread-safe, and nothing else touches these objects. The Rust bindings do not
// know that, hence this manual implementation.
unsafe impl Send for Wakeup {}
unsafe impl Sync for Wakeup {}

/// The run loop wakeup handles of every CoreLocation thread that has started.
static WAKEUPS: Mutex<Vec<Arc<Wakeup>>> = Mutex::new(Vec::new());

define_class!(
    // SAFETY:
    // - NSObject does not have any subclassing requirements.
    // - `LocationDelegate` does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = AnyThread]
    // No ivars: all state lives in the module-level shared state and the CoreLocation thread's
    // locals, so the callbacks can access it without crossing threads.
    #[name = "ServoshellCLLocationDelegate"]
    struct LocationDelegate;

    unsafe impl NSObjectProtocol for LocationDelegate {}

    #[allow(non_snake_case)]
    unsafe impl CLLocationManagerDelegate for LocationDelegate {
        #[unsafe(method(locationManager:didUpdateLocations:))]
        unsafe fn locationManager_didUpdateLocations(
            &self,
            manager: &CLLocationManager,
            locations: &NSArray<CLLocation>,
        ) {
            let Some(latest) = locations.lastObject() else {
                return;
            };
            // An invalid horizontal accuracy means CoreLocation does not know where we are.
            let Some(position) = position_from_core_location(&latest) else {
                return;
            };
            let timestamp = unsafe { latest.timestamp() }.timeIntervalSince1970();

            let mut state = shared();
            state.cached = Some(CachedPosition {
                position: position.clone(),
                timestamp,
            });

            // Every one-shot request is settled by this fix.
            state.oneshot_in_flight = false;
            for oneshot in state.oneshots.drain(..) {
                oneshot.request.success(position.clone());
            }
            for watch in state.watches.values() {
                watch.update(position.clone());
            }

            // Without watches, continuous updates have nobody to feed anymore.
            if state.updating && state.watches.is_empty() {
                state.updating = false;
                unsafe { manager.stopUpdatingLocation() };
            }
        }

        #[unsafe(method(locationManager:didFailWithError:))]
        unsafe fn locationManager_didFailWithError(
            &self,
            manager: &CLLocationManager,
            error: &NSError,
        ) {
            let mut state = shared();
            let code = CLError(error.code() as isize);
            let is_core_location_domain = *error.domain() == *unsafe { kCLErrorDomain };
            if is_core_location_domain && code == CLError::LocationUnknown {
                // CoreLocation is still working on a fix. The per-request timeout bounds how
                // long we are willing to wait.
                return;
            }
            let error = if is_core_location_domain && code == CLError::Denied {
                GeolocationError::permission_denied(
                    "Access to the location service was denied by the operating system.",
                )
            } else {
                GeolocationError::position_unavailable(format!(
                    "The location service failed ({code:?})."
                ))
            };

            // Settled one-shots are done for good; watches stay registered and keep listening,
            // as the engine does not end a watch until the page clears it or it terminates.
            state.oneshot_in_flight = false;
            for oneshot in state.oneshots.drain(..) {
                oneshot.request.failure(error.clone());
            }
            for watch in state.watches.values() {
                watch.error(error.clone());
            }

            if state.updating && state.watches.is_empty() {
                state.updating = false;
                unsafe { manager.stopUpdatingLocation() };
            }
        }

        #[unsafe(method(locationManagerDidChangeAuthorization:))]
        unsafe fn locationManagerDidChangeAuthorization(&self, manager: &CLLocationManager) {
            let status = unsafe { manager.authorizationStatus() };
            let parked = std::mem::take(&mut shared().parked);
            if parked.is_empty() {
                return;
            }
            // `CLAuthorizationStatus` is a plain integer, so the known values are compared
            // rather than matched.
            let authorized = status == CLAuthorizationStatus::AuthorizedWhenInUse ||
                status == CLAuthorizationStatus::AuthorizedAlways;
            let refused = status == CLAuthorizationStatus::Denied ||
                status == CLAuthorizationStatus::Restricted;
            if authorized {
                for parked_request in parked {
                    match parked_request {
                        ParkedRequest::Acquire(request, ticket) => acquire_granted(request, ticket),
                        ParkedRequest::Watch(watch) => start_watch_granted(watch),
                    }
                }
            } else if refused {
                let error = GeolocationError::permission_denied(
                    "Access to the location service was denied by the operating system.",
                );
                for parked_request in parked {
                    match parked_request {
                        ParkedRequest::Acquire(request, _) => request.failure(error.clone()),
                        ParkedRequest::Watch(watch) => watch.error(error.clone()),
                    }
                }
            } else {
                // Still waiting for the user to answer the system prompt. Put everything back
                // where it was.
                shared().parked = parked;
            }
        }
    }
);

/// Convert a CoreLocation fix into the map the spec's "positionData" expects, mapping
/// CoreLocation's negative "unknown" values to `None`. Returns `None` for fixes whose
/// horizontal accuracy is invalid.
fn position_from_core_location(location: &CLLocation) -> Option<GeolocationPositionData> {
    let coordinate = unsafe { location.coordinate() };
    let accuracy = unsafe { location.horizontalAccuracy() };
    if !accuracy.is_finite() || accuracy < 0.0 {
        return None;
    }
    let vertical_accuracy = unsafe { location.verticalAccuracy() };
    let altitude = unsafe { location.altitude() };
    let course = unsafe { location.course() };
    let speed = unsafe { location.speed() };

    Some(GeolocationPositionData {
        accuracy,
        latitude: coordinate.latitude,
        longitude: coordinate.longitude,
        altitude: (vertical_accuracy.is_finite() && vertical_accuracy >= 0.0).then_some(altitude),
        altitude_accuracy: (vertical_accuracy.is_finite() && vertical_accuracy >= 0.0)
            .then_some(vertical_accuracy),
        // CoreLocation reports an invalid course (including "stationary") as a negative value.
        heading: (course.is_finite() && course >= 0.0).then_some(course),
        speed: (speed.is_finite() && speed >= 0.0).then_some(speed),
    })
}

fn now_epoch_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or_default()
}

/// Make sure the manager and its delegate object exist on this thread, and return the current
/// system authorization status.
fn ensure_manager_and_status() -> Option<CLAuthorizationStatus> {
    CORE_LOCATION.with_borrow_mut(|slot| {
        if slot.is_none() {
            // SAFETY: `CLLocationManager` and `LocationDelegate` are both any-thread objects,
            // and the delegate is retained locally so that the manager's weak reference stays
            // valid for as long as the thread lives.
            let manager = unsafe { CLLocationManager::new() };
            let delegate: Retained<LocationDelegate> =
                unsafe { msg_send![LocationDelegate::class(), new] };
            unsafe {
                manager.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
                manager.setDistanceFilter(kCLDistanceFilterNone);
            }
            *slot = Some(CoreLocationThreadState { manager, delegate });
        }
        let thread_state = slot.as_ref()?;
        Some(unsafe { thread_state.manager.authorizationStatus() })
    })
}

fn request_authorization_once() {
    if !AUTHORIZATION_REQUESTED.swap(true, Ordering::SeqCst) {
        CORE_LOCATION.with_borrow(|slot| {
            if let Some(thread_state) = slot.as_ref() {
                // SAFETY: Requires the `NSLocationWhenInUseUsageDescription` key to be present,
                // which the embedded `Info.plist` provides.
                unsafe { thread_state.manager.requestWhenInUseAuthorization() };
            }
        });
    }
}

/// The accuracy to request: the most any current consumer asked for.
fn set_desired_accuracy(high_accuracy: bool) {
    CORE_LOCATION.with_borrow(|slot| {
        if let Some(thread_state) = slot.as_ref() {
            let accuracy = if high_accuracy {
                unsafe { kCLLocationAccuracyBest }
            } else {
                unsafe { kCLLocationAccuracyHundredMeters }
            };
            // SAFETY: Plain property setter.
            unsafe { thread_state.manager.setDesiredAccuracy(accuracy) };
        }
    });
}

/// The `CFRunLoop` entry point of the CoreLocation thread: set up a wakeup source, publish the
/// handles, and then run the loop forever (or until `shutdown()`).
fn core_location_thread(ready: Sender<Arc<Wakeup>>) {
    let Some(run_loop) = CFRunLoop::current() else {
        error!("CoreLocation thread has no run loop; geolocation is unavailable.");
        return;
    };
    let mut context = CFRunLoopSourceContext {
        version: 0,
        info: core::ptr::null_mut(),
        retain: None,
        release: None,
        copyDescription: None,
        equal: None,
        hash: None,
        schedule: None,
        cancel: None,
        perform: Some(perform),
    };
    // SAFETY: `CFRunLoopSourceCreate` copies the context synchronously, so the stack-local
    // value is fine, and the `perform` callback only touches process-global state.
    let Some(source) = (unsafe { CFRunLoopSource::new(None, 0, &mut context) }) else {
        error!("Could not create the CoreLocation wakeup source; geolocation is unavailable.");
        return;
    };
    let default_mode = unsafe { kCFRunLoopDefaultMode };
    run_loop.add_source(Some(&source), default_mode);

    let wakeup = Arc::new(Wakeup { source, run_loop });
    WAKEUPS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(wakeup.clone());
    let _ = ready.send(wakeup);

    CFRunLoop::run();
}

/// The `CFRunLoopSource` perform callback: drain the inbox and act on every request. Always
/// called on the CoreLocation thread.
unsafe extern "C-unwind" fn perform(_info: *mut c_void) {
    let requests = std::mem::take(&mut *inbox());
    for request in requests {
        dispatch(request);
    }
}

/// Route one request according to the current system authorization status. Always called on the
/// CoreLocation thread.
fn dispatch(request: Request) {
    let Some(status) = ensure_manager_and_status() else {
        answer_position_unavailable(request, "CoreLocation could not be initialized.");
        return;
    };

    let authorized = status == CLAuthorizationStatus::AuthorizedWhenInUse ||
        status == CLAuthorizationStatus::AuthorizedAlways;
    if authorized {
        match request {
            Request::Acquire(request, ticket) => acquire_granted(request, ticket),
            Request::StartWatch(watch) => start_watch_granted(watch),
            Request::StopWatch(id) => stop_watch(id),
        }
    } else if status == CLAuthorizationStatus::NotDetermined {
        {
            let mut state = shared();
            match request {
                Request::Acquire(request, ticket) => {
                    state.parked.push(ParkedRequest::Acquire(request, ticket));
                    arm_timeout(ticket);
                },
                Request::StartWatch(watch) => state.parked.push(ParkedRequest::Watch(watch)),
                Request::StopWatch(id) => {
                    state.parked.retain(
                        |parked| !matches!(parked, ParkedRequest::Watch(watch) if watch.id() == id),
                    );
                },
            }
        }
        // This triggers the macOS system prompt on first use. Without the
        // `NSLocationWhenInUseUsageDescription` key the request is rejected silently and
        // every parked request times out.
        request_authorization_once();
    } else if status == CLAuthorizationStatus::Denied || status == CLAuthorizationStatus::Restricted
    {
        answer_permission_denied(request);
    } else {
        answer_position_unavailable(
            request,
            "The system location authorization status is unknown.",
        );
    }
}

/// Run a one-shot request that already has permission.
fn acquire_granted(request: PositionRequest, ticket: u64) {
    let mut state = shared();
    // Serve the cached fix if it is still fresh enough.
    if let Some(cached) = state.cached.as_ref() &&
        now_epoch_seconds() - cached.timestamp <= CACHED_POSITION_MAX_AGE_SECS
    {
        request.success(cached.position.clone());
        return;
    }

    let high_accuracy = state.wants_high_accuracy() || request.options().high_accuracy;
    let already_updating = state.updating;
    let already_in_flight = state.oneshot_in_flight;
    state.oneshots.push(OneshotRequest { ticket, request });
    drop(state);

    // The page may have passed an infinite timeout, so the backend always bounds the wait
    // itself, even when the fix is expected to come from a watch's updates.
    arm_timeout(ticket);

    if !already_updating && !already_in_flight {
        // If the watches are already feeding us updates, the next fix settles this request.
        // Otherwise ask for exactly one fix.
        set_desired_accuracy(high_accuracy);
        start_oneshot_request();
    }
}

/// Run a new watch that already has permission.
fn start_watch_granted(watch: PositionWatch) {
    let mut state = shared();
    let was_empty = state.watches.is_empty();
    let high_accuracy = state.wants_high_accuracy() || watch.options().high_accuracy;
    state.watches.insert(watch.id(), watch);
    if was_empty && !state.updating {
        state.updating = true;
        drop(state);
        set_desired_accuracy(high_accuracy);
        CORE_LOCATION.with_borrow(|slot| {
            if let Some(thread_state) = slot.as_ref() {
                // SAFETY: Plain CoreLocation API, called on the thread that created the manager.
                unsafe { thread_state.manager.startUpdatingLocation() };
            }
        });
    }
}

/// Forget a watch, and stop the manager if nothing is left that wants updates.
fn stop_watch(id: GeolocationWatchId) {
    let mut state = shared();
    state.watches.remove(&id);
    if state.updating && state.watches.is_empty() {
        state.updating = false;
        state.oneshot_in_flight = false;
        drop(state);
        CORE_LOCATION.with_borrow(|slot| {
            if let Some(thread_state) = slot.as_ref() {
                // SAFETY: Plain CoreLocation API, called on the thread that created the manager.
                unsafe { thread_state.manager.stopUpdatingLocation() };
            }
        });
    }
}

fn start_oneshot_request() {
    {
        let mut state = shared();
        state.oneshot_in_flight = true;
    }
    CORE_LOCATION.with_borrow(|slot| {
        if let Some(thread_state) = slot.as_ref() {
            // SAFETY: Plain CoreLocation API, called on the thread that created the manager.
            unsafe { thread_state.manager.requestLocation() };
        }
    });
}

/// Answer a request that reached us while the system refuses the location service entirely.
fn answer_permission_denied(request: Request) {
    let error = GeolocationError::permission_denied(
        "Access to the location service was denied by the operating system.",
    );
    match request {
        Request::Acquire(request, _) => request.failure(error),
        Request::StartWatch(watch) => watch.error(error),
        Request::StopWatch(_) => {},
    }
}

fn answer_position_unavailable(request: Request, message: &str) {
    let error = GeolocationError::position_unavailable(message);
    match request {
        Request::Acquire(request, _) => request.failure(error),
        Request::StartWatch(watch) => watch.error(error),
        Request::StopWatch(_) => {},
    }
}

/// Give a one-shot request 15 seconds to produce a fix, wherever it currently lives (waiting
/// for a fix, or parked behind the system authorization prompt).
fn arm_timeout(ticket: u64) {
    let spawned = thread::Builder::new()
        .name("servoshell-geolocation-timeout".to_owned())
        .spawn(move || {
            thread::sleep(REQUEST_TIMEOUT);
            let mut state = shared();
            if let Some(index) = state.oneshots.iter().position(|r| r.ticket == ticket) {
                let oneshot = state.oneshots.remove(index);
                oneshot
                    .request
                    .failure(GeolocationError::timeout("Acquiring the position timed out."));
            } else if let Some(index) = state.parked.iter().position(|p| {
                matches!(p, ParkedRequest::Acquire(_, parked_ticket) if *parked_ticket == ticket)
            }) {
                if let ParkedRequest::Acquire(request, _) = state.parked.remove(index) {
                    request.failure(GeolocationError::timeout(
                        "Acquiring the position timed out.",
                    ));
                }
            }
        });
    if let Err(spawn_error) = spawned {
        error!("Could not spawn the geolocation timeout thread: {spawn_error}");
    }
}

/// A [`GeolocationDelegate`] that answers position requests from macOS CoreLocation. All
/// WebViews can share one instance; the expensive parts are set up on first use.
pub struct CoreLocationDelegate {
    wakeup: Option<Arc<Wakeup>>,
}

impl CoreLocationDelegate {
    fn new() -> Self {
        let (ready_sender, ready_receiver) = channel::<Arc<Wakeup>>();
        let spawned = thread::Builder::new()
            .name("CoreLocation".to_owned())
            .spawn(move || core_location_thread(ready_sender));
        // Wait for the run loop handles so that the very first request cannot be signaled
        // before its wakeup source exists. If the thread could not start, geolocation stays
        // unavailable and requests fail below.
        let wakeup = if spawned.is_ok() {
            ready_receiver.recv().ok()
        } else {
            None
        };
        if wakeup.is_none() {
            error!("The CoreLocation thread did not start; geolocation is unavailable.");
        }
        Self { wakeup }
    }

    /// The delegate of the calling thread, shared by every WebView created on it. A `Rc` cannot
    /// live in a process-wide static, and the WebViews of an application are all created on the
    /// thread of its event loop.
    pub fn shared() -> Rc<CoreLocationDelegate> {
        thread_local! {
            static DELEGATE: Rc<CoreLocationDelegate> = Rc::new(CoreLocationDelegate::new());
        }
        DELEGATE.with(Rc::clone)
    }

    fn wake(&self) {
        if let Some(wakeup) = &self.wakeup {
            wakeup.source.signal();
            wakeup.run_loop.wake_up();
        }
    }
}

impl GeolocationDelegate for CoreLocationDelegate {
    /// A request for a single position fix. The engine only calls this after the servoshell
    /// permission dialog was answered with "Allow", so the embedder prompt always precedes any
    /// CoreLocation (and therefore any system prompt) activity.
    fn request_position(&self, _webview: WebView, request: PositionRequest) {
        let ticket = NEXT_TICKET.fetch_add(1, Ordering::Relaxed);
        inbox().push(Request::Acquire(request, ticket));
        self.wake();
    }

    fn start_watch(&self, _webview: WebView, watch: PositionWatch) {
        inbox().push(Request::StartWatch(watch));
        self.wake();
    }

    fn stop_watch(&self, _webview: WebView, id: &GeolocationWatchId) {
        inbox().push(Request::StopWatch(id.clone()));
        self.wake();
    }
}

/// Stop the CoreLocation run loop so that servoshell's clean shutdown, which waits for all
/// non-main threads to exit, is not held up forever.
pub fn shutdown() {
    let wakeups = std::mem::take(
        &mut *WAKEUPS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    );
    for wakeup in wakeups {
        wakeup.run_loop.stop();
    }
}
