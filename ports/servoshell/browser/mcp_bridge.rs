/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust bridge wiring [`crate::browser::mcp_server`], [`crate::browser::mcp_auth`],
//! [`servo_passwords::PasswordVault`], and `RunningAppState` without blocking the main
//! browser event loop or exposing credentials.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::fmt;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::Sender;
use image::RgbaImage;
use log::{info, warn};
use rustc_hash::FxHashMap;
use serde_json::{Value, json};
use servo::{WebViewId, is_reg_domain};
use url::{Host, Url};

use crate::browser::mcp_auth::{self, LoginCredentials, RedactedSecret};
use crate::browser::mcp_server::{
    self, DEFAULT_TOOL_CALL_TIMEOUT, ENV_TIMPIM_MCP_DISABLE, LOGIN_TOOL_CALL_TIMEOUT,
    McpReplyGuard, McpServerHandle, McpToolInvocation, McpToolOutcome, default_mcp_socket_path,
};
use crate::browser::timpim_ai_bridge::{encode_bounded_screenshot_jpeg, split_tool_error};
use crate::browser::timpim_tools::{
    is_internal_domain, is_tool_allowed_url, sanitize_origin as sanitize_tool_origin,
};

/// Maximum MCP invocations pumped per `RunningAppState::spin_event_loop` tick.
pub const MAX_MCP_INVOCATIONS_PER_TICK: usize = 16;

/// Minimum settle wait after calling `WebView::load` before probing DOM login state.
pub const MIN_LOAD_SETTLE_DELAY: Duration = Duration::from_millis(200);
/// Maximum wait for an initiated `WebView::load` to reach `LoadStatus::Complete`.
pub const MAX_LOGIN_NAV_WAIT: Duration = Duration::from_millis(3_000);
/// Non-blocking delay between multi-step login actions (username -> password / OTP).
pub const MULTI_STEP_SETTLE_DELAY: Duration = Duration::from_millis(1_800);
/// Non-blocking delay after clicking a UI logout control so in-flight logout
/// requests can fire before clearing local public cookies and storage.
pub const LOGOUT_SETTLE_DELAY: Duration = Duration::from_millis(600);
/// Overall deadline inside `McpBridge` for a single `browser_login` call (just under 60 s).
pub const LOGIN_JOB_DEADLINE: Duration = LOGIN_TOOL_CALL_TIMEOUT;

struct TimerState {
    deadlines: BinaryHeap<Reverse<Instant>>,
    stopped: bool,
}

struct SharedTimer {
    state: Mutex<TimerState>,
    cv: Condvar,
}

impl SharedTimer {
    fn new() -> Self {
        Self {
            state: Mutex::new(TimerState {
                deadlines: BinaryHeap::new(),
                stopped: false,
            }),
            cv: Condvar::new(),
        }
    }

    fn signal_stop(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.stopped = true;
        guard.deadlines.clear();
        self.cv.notify_all();
    }

    fn schedule(&self, target: Instant) -> bool {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.stopped {
            return false;
        }
        guard.deadlines.push(Reverse(target));
        self.cv.notify_one();
        true
    }

    fn run_worker(self: Arc<Self>, wake: Arc<dyn Fn() + Send + Sync>) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if guard.stopped {
                break;
            }
            let now = Instant::now();
            let mut fired = false;
            while let Some(&Reverse(earliest)) = guard.deadlines.peek() {
                if earliest <= now {
                    guard.deadlines.pop();
                    fired = true;
                } else {
                    break;
                }
            }
            if fired {
                drop(guard);
                (wake)();
                guard = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                continue;
            }
            guard = match guard.deadlines.peek().copied() {
                Some(Reverse(next_at)) => {
                    let wait_dur = next_at.saturating_duration_since(now);
                    let (next_guard, _timeout) = self
                        .cv
                        .wait_timeout(guard, wait_dur)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    next_guard
                },
                None => self
                    .cv
                    .wait(guard)
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            };
        }
    }
}

/// Asynchronous JavaScript callback event routed from Servo back into [`McpBridge`]
/// on the next `pump_mcp_invocations()` pass without nested `RefCell` borrows.
pub struct McpJsEvent {
    pub job_id: u64,
    pub step_seq: u64,
    pub result: Result<Value, String>,
}

/// Drop guard ensuring every in-flight login/logout `evaluate_javascript` call delivers
/// exactly one [`McpJsEvent`] even if Servo drops the closure when a tab closes.
pub struct McpJsGuard {
    job_id: u64,
    step_seq: u64,
    completed: bool,
    events: Weak<Mutex<VecDeque<McpJsEvent>>>,
    ui_wake: Arc<dyn Fn() + Send + Sync>,
}

impl McpJsGuard {
    pub fn resolve<E>(mut self, result: Result<servo::JSValue, E>) {
        self.completed = true;
        let parsed = mcp_auth::parse_js_json_result(result);
        if let Some(queue) = self.events.upgrade() {
            queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push_back(McpJsEvent {
                    job_id: self.job_id,
                    step_seq: self.step_seq,
                    result: parsed,
                });
        }
        (self.ui_wake)();
    }
}

impl Drop for McpJsGuard {
    fn drop(&mut self) {
        if !self.completed {
            if let Some(queue) = self.events.upgrade() {
                queue
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push_back(McpJsEvent {
                        job_id: self.job_id,
                        step_seq: self.step_seq,
                        result: Err("js_evaluation_cancelled".to_owned()),
                    });
            }
            (self.ui_wake)();
        }
    }
}

/// Bounded timeout tracker for one-shot async `evaluate_javascript` / `take_screenshot` MCP calls.
pub struct InFlightAsyncMcpOp {
    pub deadline: Instant,
    pub completed: Arc<AtomicBool>,
    pub timeout_tx: Sender<McpToolOutcome>,
}

/// Pending non-blocking `browser_wait` operation.
pub struct PendingWaitJob {
    pub webview_id: Option<WebViewId>,
    pub tab_id: Option<String>,
    pub deadline: Instant,
    pub waited_ms: u64,
    pub reply: Option<McpReplyGuard>,
}

/// State machine phase for an in-flight non-blocking `browser_login` execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginPhase {
    WaitingForLoad {
        saw_started: bool,
        min_wait_until: Instant,
        step_deadline: Instant,
    },
    DetectingInitial,
    FillingCredentials {
        second_step: bool,
    },
    WaitingSecondStep {
        ready_at: Instant,
    },
    DetectingSecondStep,
    WaitingTotpStep {
        ready_at: Instant,
    },
    DetectingTotpStep,
    FillingTotp,
}

/// Pure decision produced after inspecting `build_login_detect_js()` on Step 1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InitialDetectDecision {
    AbortOriginMismatch { origin: String },
    AbortCaptcha { origin: String },
    AlreadyLoggedIn { origin: String },
    NavigateToLoginLink { url: Url },
    ProceedToFill,
    FailNoLoginForm,
}

/// Pure decision produced after inspecting `build_login_fill_js_from_credentials(...)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FillStepDecision {
    AbortCaptcha { origin: String },
    WaitForSecondStep,
    WaitForTotpCheck,
    FinishSuccess,
    Fail { error: String, message: String },
}

/// Pure decision produced after inspecting `build_login_detect_js()` on Step 2
/// (after `username_submitted_awaiting_password`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecondStepDetectDecision {
    AbortOriginMismatch { origin: String },
    AbortCaptcha { origin: String },
    AlreadyLoggedIn { origin: String },
    ProceedToFillPassword,
    ProceedToOtpOnly,
    Fail { error: String, message: String },
}

/// Pure decision produced after inspecting `build_login_detect_js()` while checking
/// for an OTP/2FA challenge following credential submission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TotpDetectDecision {
    AbortOriginMismatch { origin: String },
    AbortCaptcha { origin: String },
    ProceedToFillTotp,
    FinishWithoutOtp,
}

/// In-flight zero-secret `browser_login` state machine job.
///
/// Custom [`fmt::Debug`] and [`Drop`] ensure `username`, `password`, and `totp_uri`
/// are never logged and are scrubbed from memory as soon as the job ends or times out.
pub struct PendingLoginJob {
    pub job_id: u64,
    pub step_seq: u64,
    pub webview_id: WebViewId,
    pub tab_id: String,
    pub target_url: Url,
    pub cred_origin: Url,
    pub username: String,
    pub password: RedactedSecret,
    pub totp_uri: Option<RedactedSecret>,
    pub submit: bool,
    pub use_totp: bool,
    pub phase: LoginPhase,
    pub navigated_to_target: bool,
    pub followed_login_link: bool,
    pub filled_username: bool,
    pub filled_password: bool,
    pub filled_totp: bool,
    pub submitted: bool,
    pub last_step: String,
    pub overall_deadline: Instant,
    pub reply: Option<McpReplyGuard>,
}

impl PendingLoginJob {
    /// Advance `step_seq` so any stale JS callback from a prior step is ignored.
    pub fn next_step_seq(&mut self) -> u64 {
        self.step_seq = self.step_seq.wrapping_add(1);
        self.step_seq
    }

    /// Generate the current RFC 6238 TOTP code strictly in memory if `use_totp` is enabled
    /// and a TOTP URI/secret is present on the job.
    pub fn generate_live_totp(&self, now_unix_secs: u64) -> Option<RedactedSecret> {
        if !self.use_totp {
            return None;
        }
        let uri = self.totp_uri.as_ref()?;
        servo_passwords::totp::generate_totp_from_uri(uri.expose(), now_unix_secs)
            .map(RedactedSecret::from_string)
    }

    /// Build a short-lived [`LoginCredentials`] bundle for `mcp_auth::build_login_fill_js_from_credentials`.
    pub fn to_login_credentials(&self, now_unix_secs: u64) -> LoginCredentials {
        LoginCredentials::new(
            self.username.clone(),
            self.password.clone(),
            self.generate_live_totp(now_unix_secs),
        )
    }

    /// Update cumulative non-secret progress flags from a fill JS response object.
    pub fn record_fill_outcome(&mut self, val: &Value) {
        if val.get("filled_username").and_then(Value::as_bool) == Some(true) {
            self.filled_username = true;
        }
        if val.get("filled_password").and_then(Value::as_bool) == Some(true) {
            self.filled_password = true;
        }
        if val.get("filled_totp").and_then(Value::as_bool) == Some(true) {
            self.filled_totp = true;
        }
        if val.get("submitted").and_then(Value::as_bool) == Some(true) {
            self.submitted = true;
        }
        if let Some(step) = val.get("step").and_then(Value::as_str)
            && !step.trim().is_empty()
        {
            self.last_step = step.to_owned();
        }
    }

    /// Send a final zero-secret outcome and disarm `reply`.
    pub fn finish(&mut self, outcome: McpToolOutcome) {
        if let Some(guard) = self.reply.take() {
            guard.send(outcome);
        }
    }
}

impl fmt::Debug for PendingLoginJob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingLoginJob")
            .field("job_id", &self.job_id)
            .field("tab_id", &self.tab_id)
            .field("origin", &sanitize_tool_origin(&self.target_url))
            .field("cred_origin", &sanitize_tool_origin(&self.cred_origin))
            .field("username", &"[REDACTED]")
            .field("password", &"[REDACTED]")
            .field("has_totp", &self.totp_uri.as_ref().map(|_| "[REDACTED]"))
            .field("phase", &self.phase)
            .field("last_step", &self.last_step)
            .finish()
    }
}

impl Drop for PendingLoginJob {
    fn drop(&mut self) {
        mcp_auth::zeroize_string(&mut self.username);
    }
}

/// Phase for an asynchronous `browser_logout` execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogoutPhase {
    RunningUiLogout,
    WaitingBeforeSessionClear {
        ready_at: Instant,
        ui_logout_clicked: bool,
    },
    ClearingOriginStorage {
        ui_logout_clicked: bool,
    },
}

/// In-flight `browser_logout` job combining UI logout click, web storage cleanup,
/// and `SiteDataManager::clear_site_data`.
pub struct PendingLogoutJob {
    pub job_id: u64,
    pub step_seq: u64,
    pub webview_id: WebViewId,
    pub tab_id: String,
    pub origin: String,
    pub tab_url: Url,
    pub clear_session: bool,
    pub phase: LogoutPhase,
    pub deadline: Instant,
    pub reply: Option<McpReplyGuard>,
}

impl PendingLogoutJob {
    pub fn next_step_seq(&mut self) -> u64 {
        self.step_seq = self.step_seq.wrapping_add(1);
        self.step_seq
    }

    pub fn finish(&mut self, outcome: McpToolOutcome) {
        if let Some(guard) = self.reply.take() {
            guard.send(outcome);
        }
    }
}

/// Main-thread state container for the native Timpim Browser MCP server (`stdio`
/// and/or always-on Unix domain socket) and its non-blocking async tool jobs.
pub struct McpBridge {
    stdio_server: Option<McpServerHandle>,
    unix_server: Option<McpServerHandle>,
    unix_socket_path: PathBuf,
    ui_wake: Arc<dyn Fn() + Send + Sync>,
    pub pending_waits: Vec<PendingWaitJob>,
    pub pending_logins: FxHashMap<u64, PendingLoginJob>,
    pub pending_logouts: FxHashMap<u64, PendingLogoutJob>,
    pub in_flight_ops: Vec<InFlightAsyncMcpOp>,
    js_events: Arc<Mutex<VecDeque<McpJsEvent>>>,
    shared_timer: Arc<SharedTimer>,
    timer_thread: Option<JoinHandle<()>>,
    next_job_seq: u64,
    shut_down: bool,
}

impl McpBridge {
    /// Create and optionally start native MCP transports according to CLI/settings flags.
    pub fn new(
        mcp_mode: bool,
        explicit_socket: Option<PathBuf>,
        settings_mcp_enabled: bool,
        ui_wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let unix_socket_path = explicit_socket
            .clone()
            .unwrap_or_else(default_mcp_socket_path);
        let env_disabled = std::env::var_os(ENV_TIMPIM_MCP_DISABLE).is_some();

        let mut stdio_server = None;
        let mut unix_server = None;

        if mcp_mode {
            match McpServerHandle::start_stdio(Arc::clone(&ui_wake)) {
                Ok(handle) => {
                    stdio_server = Some(handle);
                },
                Err(err) => {
                    warn!("Could not start standalone MCP stdio server: {err}");
                },
            }

            if explicit_socket.is_some() && !cfg!(test) && !env_disabled {
                match McpServerHandle::start_unix_socket(
                    unix_socket_path.clone(),
                    Arc::clone(&ui_wake),
                ) {
                    Ok(handle) => {
                        unix_server = Some(handle);
                    },
                    Err(err) => {
                        info!("Native MCP Unix socket server not started: {err}");
                    },
                }
            }
        } else if !cfg!(test) && settings_mcp_enabled && !env_disabled {
            match McpServerHandle::start_unix_socket(unix_socket_path.clone(), Arc::clone(&ui_wake))
            {
                Ok(handle) => {
                    unix_server = Some(handle);
                },
                Err(err) => {
                    info!("Native MCP Unix socket server not started: {err}");
                },
            }
        }

        Self {
            stdio_server,
            unix_server,
            unix_socket_path,
            ui_wake,
            pending_waits: Vec::new(),
            pending_logins: FxHashMap::default(),
            pending_logouts: FxHashMap::default(),
            in_flight_ops: Vec::new(),
            js_events: Arc::new(Mutex::new(VecDeque::new())),
            shared_timer: Arc::new(SharedTimer::new()),
            timer_thread: None,
            next_job_seq: 1,
            shut_down: false,
        }
    }

    pub fn next_job_id(&mut self) -> u64 {
        let id = self.next_job_seq;
        self.next_job_seq = self.next_job_seq.wrapping_add(1).max(1);
        id
    }

    pub fn ui_wake(&self) -> Arc<dyn Fn() + Send + Sync> {
        Arc::clone(&self.ui_wake)
    }

    pub fn spawn_js_guard(&self, job_id: u64, step_seq: u64) -> McpJsGuard {
        McpJsGuard {
            job_id,
            step_seq,
            completed: false,
            events: Arc::downgrade(&self.js_events),
            ui_wake: Arc::clone(&self.ui_wake),
        }
    }

    pub fn drain_js_events(&self) -> Vec<McpJsEvent> {
        let mut guard = self
            .js_events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.drain(..).collect()
    }

    /// Pop up to `limit` queued MCP tool invocations from active transports.
    pub fn pop_invocations(&self, limit: usize) -> Vec<McpToolInvocation> {
        let mut out = Vec::new();
        while out.len() < limit {
            let mut progressed = false;
            if let Some(stdio) = &self.stdio_server
                && let Some(inv) = stdio.try_recv_invocation()
            {
                out.push(inv);
                progressed = true;
                if out.len() >= limit {
                    break;
                }
            }
            if let Some(unix) = &self.unix_server
                && let Some(inv) = unix.try_recv_invocation()
            {
                out.push(inv);
                progressed = true;
            }
            if !progressed {
                break;
            }
        }
        if out.len() >= limit {
            (self.ui_wake)();
        }
        out
    }

    /// Track a one-shot async JS/screenshot MCP operation for bounded 45 s timeout enforcement.
    pub fn register_in_flight_op(
        &mut self,
        completed: Arc<AtomicBool>,
        timeout_tx: Sender<McpToolOutcome>,
    ) {
        self.in_flight_ops
            .retain(|entry| !entry.completed.load(Ordering::Acquire));
        self.in_flight_ops.push(InFlightAsyncMcpOp {
            deadline: Instant::now() + DEFAULT_TOOL_CALL_TIMEOUT,
            completed,
            timeout_tx,
        });
    }

    /// Sweep expired one-shot async JS/screenshot operations and fail them cleanly.
    pub fn sweep_expired_in_flight_ops(&mut self, now: Instant) {
        self.in_flight_ops.retain(|entry| {
            if entry.completed.load(Ordering::Acquire) {
                return false;
            }
            if now >= entry.deadline {
                if !entry.completed.swap(true, Ordering::AcqRel) {
                    let _ = entry.timeout_tx.try_send(McpToolOutcome::error_code(
                        "tool_timeout",
                        "Browser MCP tool execution exceeded timeout",
                    ));
                }
                return false;
            }
            true
        });
    }

    /// Schedule a wakeup on the single lazily-started reusable `timpim-mcp-timer`
    /// thread once `delay` elapses (unblocks immediately on shutdown).
    pub fn schedule_wakeup(&mut self, delay: Duration) {
        if self.shut_down {
            return;
        }
        if self
            .timer_thread
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
            && let Some(finished) = self.timer_thread.take()
        {
            let _ = finished.join();
        }
        if self.timer_thread.is_none() {
            let shared = Arc::clone(&self.shared_timer);
            let wake = Arc::clone(&self.ui_wake);
            match thread::Builder::new()
                .name("timpim-mcp-timer".to_owned())
                .spawn(move || shared.run_worker(wake))
            {
                Ok(handle) => {
                    self.timer_thread = Some(handle);
                },
                Err(err) => {
                    warn!("Failed to spawn MCP wakeup timer thread: {err}");
                    return;
                },
            }
        }
        self.shared_timer.schedule(Instant::now() + delay);
    }

    /// Earliest instant at which a pending `Wait`, `Login` step, `Logout`, or async op
    /// needs attention on the event loop.
    pub fn next_deadline(&self) -> Option<Instant> {
        let now = Instant::now();
        let mut min_deadline: Option<Instant> = None;
        let mut bump = |candidate: Instant| {
            min_deadline = Some(min_deadline.map_or(candidate, |cur| cur.min(candidate)));
        };

        for wait in &self.pending_waits {
            bump(wait.deadline);
        }
        for op in &self.in_flight_ops {
            if !op.completed.load(Ordering::Acquire) {
                bump(op.deadline);
            }
        }
        for login in self.pending_logins.values() {
            bump(login.overall_deadline);
            match login.phase {
                LoginPhase::WaitingForLoad {
                    min_wait_until,
                    step_deadline,
                    ..
                } => {
                    if now < min_wait_until {
                        bump(min_wait_until.min(step_deadline));
                    } else {
                        bump(step_deadline);
                    }
                },
                LoginPhase::WaitingSecondStep { ready_at }
                | LoginPhase::WaitingTotpStep { ready_at } => {
                    bump(ready_at);
                },
                LoginPhase::DetectingInitial
                | LoginPhase::FillingCredentials { .. }
                | LoginPhase::DetectingSecondStep
                | LoginPhase::DetectingTotpStep
                | LoginPhase::FillingTotp => {},
            }
        }
        for logout in self.pending_logouts.values() {
            bump(logout.deadline);
            if let LogoutPhase::WaitingBeforeSessionClear { ready_at, .. } = logout.phase {
                bump(ready_at);
            }
        }
        min_deadline
    }

    pub fn is_stdio_eof(&self) -> bool {
        self.stdio_server
            .as_ref()
            .is_some_and(McpServerHandle::is_stdio_eof)
    }

    pub fn is_running(&self) -> bool {
        self.unix_server
            .as_ref()
            .is_some_and(McpServerHandle::is_running)
            || self
                .stdio_server
                .as_ref()
                .is_some_and(McpServerHandle::is_running)
    }

    pub fn socket_display_path(&self) -> String {
        self.unix_server
            .as_ref()
            .and_then(McpServerHandle::socket_path)
            .unwrap_or(&self.unix_socket_path)
            .display()
            .to_string()
    }

    /// Start or stop the live local Unix domain socket server dynamically when the user
    /// toggles `mcp_server_enabled` in Settings.
    pub fn set_unix_socket_enabled(&mut self, enabled: bool) {
        if self.shut_down {
            return;
        }
        if !enabled {
            if let Some(handle) = self.unix_server.take() {
                handle.shutdown();
            }
            return;
        }
        if self
            .unix_server
            .as_ref()
            .is_some_and(McpServerHandle::is_running)
        {
            return;
        }
        if cfg!(test) || std::env::var_os(ENV_TIMPIM_MCP_DISABLE).is_some() {
            return;
        }
        match McpServerHandle::start_unix_socket(
            self.unix_socket_path.clone(),
            Arc::clone(&self.ui_wake),
        ) {
            Ok(handle) => {
                self.unix_server = Some(handle);
            },
            Err(err) => {
                info!("Native MCP Unix socket server not started: {err}");
            },
        }
    }

    /// Shut down all MCP servers, cancel pending jobs/timers, and join the timer thread cleanly.
    pub fn shutdown(&mut self) {
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        self.shared_timer.signal_stop();

        for wait in self.pending_waits.drain(..) {
            if let Some(guard) = wait.reply {
                guard.send_error_code("server_shutting_down", "Browser is shutting down");
            }
        }
        for (_, mut login) in self.pending_logins.drain() {
            login.finish(McpToolOutcome::error_code(
                "server_shutting_down",
                "Browser is shutting down",
            ));
        }
        for (_, mut logout) in self.pending_logouts.drain() {
            logout.finish(McpToolOutcome::error_code(
                "server_shutting_down",
                "Browser is shutting down",
            ));
        }
        for op in self.in_flight_ops.drain(..) {
            if !op.completed.swap(true, Ordering::AcqRel) {
                let _ = op.timeout_tx.try_send(McpToolOutcome::error_code(
                    "server_shutting_down",
                    "Browser is shutting down",
                ));
            }
        }

        if let Some(stdio) = self.stdio_server.take() {
            stdio.shutdown();
        }
        if let Some(unix) = self.unix_server.take() {
            unix.shutdown();
        }

        if let Some(handle) = self.timer_thread.take() {
            let _ = handle.join();
        }
        mcp_server::shutdown();
    }
}

impl Drop for McpBridge {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------------------
// Pure Helpers: Login State Transitions, Target Resolution, Output Formatting
// ---------------------------------------------------------------------------

/// Return current Unix epoch seconds for RFC 6238 TOTP code generation.
pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Resolve a `site` hint (shorthand like `"facebook"`, domain like `"github.com"`,
/// localhost/IP, or explicit `http(s)://` URL) into a valid login target [`Url`].
pub fn resolve_login_target_url(site: &str) -> Option<Url> {
    let trimmed = site.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) || trimmed.contains('@') {
        return None;
    }

    if trimmed.contains("://") {
        let parsed = Url::parse(trimmed).ok()?;
        if !is_tool_allowed_url(&parsed) {
            return None;
        }
        let host = parsed.host_str()?;
        if is_internal_domain(host) {
            return None;
        }
        let is_local_or_ip = host.eq_ignore_ascii_case("localhost") || parsed_host_is_ip(&parsed);
        let has_specific_path_or_query =
            (!parsed.path().is_empty() && parsed.path() != "/") || parsed.query().is_some();
        if is_local_or_ip || has_specific_path_or_query {
            return Some(parsed);
        }
        if let Some(known) = mcp_auth::known_login_url_for_site(trimmed)
            && let Ok(known_url) = Url::parse(&known)
            && is_tool_allowed_url(&known_url)
        {
            return Some(known_url);
        }
        return Some(parsed);
    }

    if let Some(known) = mcp_auth::known_login_url_for_site(trimmed)
        && let Ok(known_url) = Url::parse(&known)
        && is_tool_allowed_url(&known_url)
    {
        return Some(known_url);
    }

    // Fallback for bare localhost or IP literals (with optional port/path), e.g. `127.0.0.1:8080/login`.
    let candidate = format!("http://{trimmed}");
    let parsed = Url::parse(&candidate).ok()?;
    if !is_tool_allowed_url(&parsed) {
        return None;
    }
    let host = parsed.host_str()?.trim_end_matches('.');
    if host.eq_ignore_ascii_case("localhost") || parsed_host_is_ip(&parsed) {
        return Some(parsed);
    }
    None
}

fn parsed_host_is_ip(url: &Url) -> bool {
    matches!(url.host(), Some(Host::Ipv4(_) | Host::Ipv6(_)))
}

/// Strip any embedded userinfo from `url` before returning it in MCP tool JSON.
pub fn sanitize_url_without_credentials(url: &Url) -> String {
    if !is_tool_allowed_url(url) {
        return String::new();
    }
    url.to_string()
}

/// Return `true` when `a` and `b` share the same registrable site (or exact IP/localhost)
/// and scheme for safe login link navigation and current-tab reuse.
pub fn is_same_site_for_login(a: &Url, b: &Url) -> bool {
    if !is_tool_allowed_url(a) || !is_tool_allowed_url(b) {
        return false;
    }
    let Some(key_a) = url_site_key(a) else {
        return false;
    };
    let Some(key_b) = url_site_key(b) else {
        return false;
    };
    key_a == key_b && a.scheme() == b.scheme()
}

/// Return `true` when `current_url` is authorized to receive credentials stored for
/// `cred_origin`: must pass [`is_tool_allowed_url`], share the same registrable site
/// (or exact IP/localhost + port), and MUST NEVER downgrade `https` to `http`.
pub fn is_login_origin_authorized(current_url: &Url, cred_origin: &Url) -> bool {
    if !is_tool_allowed_url(current_url) || !is_tool_allowed_url(cred_origin) {
        return false;
    }
    // Never downgrade HTTPS credentials onto an HTTP origin.
    if cred_origin.scheme() == "https" && current_url.scheme() != "https" {
        return false;
    }
    let Some(key_cur) = url_site_key(current_url) else {
        return false;
    };
    let Some(key_cred) = url_site_key(cred_origin) else {
        return false;
    };
    if key_cur != key_cred {
        return false;
    }
    if current_url.scheme() == cred_origin.scheme() {
        current_url.port_or_known_default() == cred_origin.port_or_known_default()
    } else {
        cred_origin.scheme() == "http"
            && current_url.scheme() == "https"
            && cred_origin.port_or_known_default() == Some(80)
            && current_url.port_or_known_default() == Some(443)
    }
}

/// Return `true` when an existing tab on `tab_url` is on the same site as `site_hint_url`
/// (allowing HTTP/HTTPS matches when searching open tabs for logout).
pub fn url_matches_site_for_logout(tab_url: &Url, site_hint_url: &Url) -> bool {
    if !is_tool_allowed_url(tab_url) || !is_tool_allowed_url(site_hint_url) {
        return false;
    }
    let Some(key_a) = url_site_key(tab_url) else {
        return false;
    };
    let Some(key_b) = url_site_key(site_hint_url) else {
        return false;
    };
    key_a == key_b
}

fn url_site_key(url: &Url) -> Option<String> {
    match url.host()? {
        Host::Ipv4(ip) => Some(ip.to_string()),
        Host::Ipv6(ip) => Some(format!("[{ip}]")),
        Host::Domain(domain) => {
            let clean = domain.trim_end_matches('.').to_ascii_lowercase();
            if clean.is_empty() || is_bare_multitenant_or_public_suffix(&clean) {
                return None;
            }
            Some(extract_registrable_site(&clean).unwrap_or(clean))
        },
    }
}

/// Extract site descriptor keys suitable for `SiteDataManager::clear_public_site_data(&[&str], StorageType::all())`
/// without ever emitting bare public suffixes (`com`, `com.br`, `com.uy`, `com.pe`, `github.io`, `supabase.co`)
/// or `*.internal` names.
pub fn extract_site_descriptors_for_url(url: &Url) -> Vec<String> {
    if !is_tool_allowed_url(url) {
        return Vec::new();
    }
    let Some(host) = url.host() else {
        return Vec::new();
    };
    match host {
        Host::Ipv4(ip) => vec![ip.to_string()],
        Host::Ipv6(ip) => {
            let bare = ip.to_string();
            let bracketed = format!("[{bare}]");
            vec![bare, bracketed]
        },
        Host::Domain(domain) => {
            let clean = domain.trim_end_matches('.').to_ascii_lowercase();
            if clean.is_empty() || is_bare_multitenant_or_public_suffix(&clean) {
                return Vec::new();
            }
            let mut out = Vec::new();
            if let Some(registrable) = extract_registrable_site(&clean) {
                out.push(registrable.clone());
                if clean != registrable {
                    out.push(clean);
                }
            } else {
                out.push(clean);
            }
            out
        },
    }
}

/// Return `true` when `descriptor` is a safe concrete site descriptor (not empty,
/// not `*.internal`, not a bare public suffix or shared multi-tenant suffix).
pub fn is_allowed_site_descriptor(descriptor: &str) -> bool {
    let clean = descriptor.trim().trim_end_matches('.').to_ascii_lowercase();
    !clean.is_empty() && !is_bare_multitenant_or_public_suffix(&clean)
}

/// Check whether `host` belongs to `site_descriptor` (either exact match or subdomain match).
pub fn host_matches_site_descriptor(host: &str, site_descriptor: &str) -> bool {
    let clean_host = host.trim_end_matches('.').to_ascii_lowercase();
    let clean_site = site_descriptor.trim_end_matches('.').to_ascii_lowercase();
    if clean_host.is_empty() || clean_site.is_empty() {
        return false;
    }
    clean_host == clean_site || clean_host.ends_with(&format!(".{clean_site}"))
}

fn reported_origin_is_authorized(
    json_payload: &Value,
    cred_origin: &Url,
    target_url: Option<&Url>,
) -> bool {
    let raw_reported = json_payload
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            json_payload
                .get("origin")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    let Some(raw) = raw_reported else {
        return false;
    };
    let Ok(reported_url) = Url::parse(raw) else {
        return false;
    };
    if let Some(target) = target_url
        && target.scheme() == "https"
        && reported_url.scheme() != "https"
    {
        return false;
    }
    is_login_origin_authorized(&reported_url, cred_origin)
}

/// Decide the next action after running `mcp_auth::build_login_detect_js()` initially.
pub fn decide_initial_detect_action(
    detect_json: &Value,
    target_url: &Url,
    cred_origin: &Url,
    followed_login_link: bool,
) -> InitialDetectDecision {
    let origin = detect_json
        .get("origin")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| sanitize_tool_origin(target_url).unwrap_or_default());

    if !reported_origin_is_authorized(detect_json, cred_origin, Some(target_url)) {
        return InitialDetectDecision::AbortOriginMismatch { origin };
    }

    let state = detect_json
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("no_login_form");
    let has_captcha = detect_json.get("has_captcha").and_then(Value::as_bool) == Some(true);

    if has_captcha || state == "captcha_or_mfa_gate" {
        return InitialDetectDecision::AbortCaptcha { origin };
    }

    if state == "logged_in_likely" {
        return InitialDetectDecision::AlreadyLoggedIn { origin };
    }

    if state == "no_login_form" {
        if !followed_login_link
            && let Some(raw_href) = detect_json.get("login_link_href").and_then(Value::as_str)
            && !raw_href.trim().is_empty()
            && let Ok(link_url) = Url::parse(raw_href.trim())
            && is_same_site_for_login(target_url, &link_url)
            && is_login_origin_authorized(&link_url, cred_origin)
        {
            return InitialDetectDecision::NavigateToLoginLink { url: link_url };
        }
        return InitialDetectDecision::FailNoLoginForm;
    }

    InitialDetectDecision::ProceedToFill
}

/// Decide the next action after running `mcp_auth::build_login_fill_js_from_credentials(...)`.
pub fn decide_fill_action(
    fill_json: &Value,
    submit: bool,
    use_totp: bool,
    has_totp_uri: bool,
    second_step: bool,
    cred_origin: &Url,
    default_origin: &str,
) -> FillStepDecision {
    let origin = fill_json
        .get("origin")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_origin)
        .to_owned();

    if fill_json
        .get("origin")
        .and_then(Value::as_str)
        .is_some_and(|raw| {
            !raw.trim().is_empty()
                && !Url::parse(raw.trim())
                    .is_ok_and(|u| is_login_origin_authorized(&u, cred_origin))
        })
    {
        return FillStepDecision::Fail {
            error: "origin_mismatch".to_owned(),
            message: "Page origin does not match authorized credential origin".to_owned(),
        };
    }

    if let Some(blocked) = fill_json.get("blocked").and_then(Value::as_str) {
        if blocked == "captcha_detected" {
            return FillStepDecision::AbortCaptcha { origin };
        }
        let msg = fill_json
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Login blocked pending required factor")
            .to_owned();
        return FillStepDecision::Fail {
            error: blocked.to_owned(),
            message: msg,
        };
    }

    let step = fill_json.get("step").and_then(Value::as_str).unwrap_or("");
    if step == "username_submitted_awaiting_password" && !second_step {
        return FillStepDecision::WaitForSecondStep;
    }

    let ok = fill_json.get("ok").and_then(Value::as_bool) == Some(true);
    if !ok {
        let error = fill_json
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("login_fill_failed")
            .to_owned();
        let message = fill_json
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Could not fill login credentials on page")
            .to_owned();
        return FillStepDecision::Fail { error, message };
    }

    let filled_totp = fill_json.get("filled_totp").and_then(Value::as_bool) == Some(true);
    let submitted = fill_json.get("submitted").and_then(Value::as_bool) == Some(true);
    if submit && submitted && use_totp && has_totp_uri && !filled_totp {
        return FillStepDecision::WaitForTotpCheck;
    }

    FillStepDecision::FinishSuccess
}

/// Decide the next action on Step 2 after submitting a username-first form.
pub fn decide_second_step_detect_action(
    detect_json: &Value,
    cred_origin: &Url,
    default_origin: &str,
) -> SecondStepDetectDecision {
    let origin = detect_json
        .get("origin")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_origin)
        .to_owned();

    if !reported_origin_is_authorized(detect_json, cred_origin, None) {
        return SecondStepDetectDecision::AbortOriginMismatch { origin };
    }

    let state = detect_json
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("no_login_form");
    let has_captcha = detect_json.get("has_captcha").and_then(Value::as_bool) == Some(true);
    let has_password = detect_json
        .get("has_password_input")
        .and_then(Value::as_bool)
        == Some(true);
    let has_otp = detect_json.get("has_otp_input").and_then(Value::as_bool) == Some(true);

    if has_captcha || state == "captcha_or_mfa_gate" {
        return SecondStepDetectDecision::AbortCaptcha { origin };
    }
    if state == "logged_in_likely" {
        return SecondStepDetectDecision::AlreadyLoggedIn { origin };
    }
    if has_password || matches!(state, "login_form_password_only" | "login_form_full") {
        return SecondStepDetectDecision::ProceedToFillPassword;
    }
    if has_otp || state == "otp_challenge" {
        return SecondStepDetectDecision::ProceedToOtpOnly;
    }
    SecondStepDetectDecision::Fail {
        error: "password_step_not_found".to_owned(),
        message: "Password input did not appear after submitting username".to_owned(),
    }
}

/// Decide whether to fill TOTP after credential submission.
pub fn decide_totp_detect_action(
    detect_json: &Value,
    cred_origin: &Url,
    default_origin: &str,
) -> TotpDetectDecision {
    let origin = detect_json
        .get("origin")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_origin)
        .to_owned();

    if !reported_origin_is_authorized(detect_json, cred_origin, None) {
        return TotpDetectDecision::AbortOriginMismatch { origin };
    }

    let state = detect_json
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("");
    let has_captcha = detect_json.get("has_captcha").and_then(Value::as_bool) == Some(true);
    let has_otp = detect_json.get("has_otp_input").and_then(Value::as_bool) == Some(true);
    let has_password = detect_json
        .get("has_password_input")
        .and_then(Value::as_bool)
        == Some(true);

    if has_captcha || state == "captcha_or_mfa_gate" {
        return TotpDetectDecision::AbortCaptcha { origin };
    }
    if state == "otp_challenge" || (has_otp && !has_password) {
        return TotpDetectDecision::ProceedToFillTotp;
    }
    TotpDetectDecision::FinishWithoutOtp
}

/// Build the standard zero-secret origin mismatch abort outcome.
pub fn origin_mismatch_abort_outcome(origin: &str, tab_id: &str) -> McpToolOutcome {
    McpToolOutcome::error(
        json!({
            "ok": false,
            "error": "origin_mismatch",
            "origin": origin,
            "tab_id": tab_id,
            "message": "Page origin does not match authorized credential origin",
        })
        .to_string(),
    )
}

/// Build the standard zero-secret CAPTCHA abort outcome.
pub fn captcha_abort_outcome(origin: &str, tab_id: &str) -> McpToolOutcome {
    McpToolOutcome::error(
        json!({
            "ok": false,
            "blocked": "captcha_detected",
            "origin": origin,
            "tab_id": tab_id,
            "message": "CAPTCHA detected — complete manually in Timpim Browser",
        })
        .to_string(),
    )
}

/// Format an `evaluate_javascript` result for MCP DOM/inspection tools, setting
/// `isError: true` when evaluation failed or the JSON payload reports an error/block.
pub fn format_mcp_js_outcome<E: fmt::Debug>(
    result: Result<servo::JSValue, E>,
    tab_id: Option<&str>,
    origin: Option<&str>,
) -> McpToolOutcome {
    let eval_failed = result.is_err();
    let json_text = mcp_auth::finalize_auth_js_result(result, tab_id, origin);
    if eval_failed {
        return McpToolOutcome::error(json_text);
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(&json_text) {
        let is_err = parsed.get("error").is_some()
            || parsed.get("blocked").is_some()
            || parsed.get("ok") == Some(&Value::Bool(false))
            || parsed.get("clicked") == Some(&Value::Bool(false));
        if is_err {
            return McpToolOutcome::error(json_text);
        }
    }
    McpToolOutcome::text(json_text)
}

/// Encode a `take_screenshot` result into an MCP outcome containing BOTH compact
/// metadata JSON and a real `image/jpeg` MCP image content block.
pub fn encode_screenshot_outcome(
    result: Result<RgbaImage, servo::ScreenshotCaptureError>,
    max_width: u32,
    tab_id: &str,
    origin: &str,
) -> McpToolOutcome {
    let rgba = match result {
        Ok(img) => img,
        Err(err) => {
            return McpToolOutcome::error_code("screenshot_failed", &format!("{err:?}"));
        },
    };
    let encoded_json = match encode_bounded_screenshot_jpeg(&rgba, max_width, tab_id, origin) {
        Ok(s) => s,
        Err(err) => return McpToolOutcome::error_code("screenshot_failed", &err),
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&encoded_json) else {
        return McpToolOutcome::error_code(
            "screenshot_failed",
            "Failed to parse encoded screenshot metadata",
        );
    };
    let Some(data_url) = parsed.get("data_url").and_then(Value::as_str) else {
        return McpToolOutcome::error_code("screenshot_failed", "Missing encoded image data");
    };
    let base64_jpeg = data_url
        .strip_prefix("data:image/jpeg;base64,")
        .unwrap_or(data_url);
    let summary = json!({
        "ok": true,
        "tab_id": tab_id,
        "origin": origin,
        "width": parsed.get("width").and_then(Value::as_u64).unwrap_or(0),
        "height": parsed.get("height").and_then(Value::as_u64).unwrap_or(0),
        "mime": "image/jpeg",
        "base64_bytes": base64_jpeg.len(),
    })
    .to_string();

    McpToolOutcome::text_with_image(summary, base64_jpeg, "image/jpeg")
}

/// Convert a `(code, message)` pair from `timpim_tools` / tab lookup into [`McpToolOutcome`].
pub fn error_tuple_to_outcome(code: &str, msg: &str) -> McpToolOutcome {
    McpToolOutcome::error_code(code, msg)
}

/// Split an error string produced by `timpim_tools` into an [`McpToolOutcome`].
pub fn outcome_from_tool_err(raw: &str, fallback_code: &str) -> McpToolOutcome {
    let (code, msg) = split_tool_error(raw, fallback_code);
    McpToolOutcome::error_code(&code, &msg)
}

const MULTI_TENANT_HOSTING_SUFFIXES: &[&str] = &[
    "amazonaws.com",
    "amazonaws.com.cn",
    "appspot.com",
    "azurestaticapps.net",
    "azurewebsites.net",
    "backblazeb2.com",
    "b-cdn.net",
    "blogspot.com",
    "bubbleapps.io",
    "carrd.co",
    "cloudapp.azure.com",
    "cloudfront.net",
    "cloudflareaccess.com",
    "cloudwaysapps.com",
    "compute.amazonaws.com",
    "compute-1.amazonaws.com",
    "deno.dev",
    "digitaloceanspaces.com",
    "duckdns.org",
    "dynu.net",
    "elasticbeanstalk.com",
    "execute-api.amazonaws.com",
    "firebaseapp.com",
    "fly.dev",
    "framer.app",
    "framer.website",
    "github.io",
    "gitlab.io",
    "glitch.me",
    "herokuapp.com",
    "herokuapp.ssl.com",
    "koyeb.app",
    "myshopify.com",
    "netlify.app",
    "netlify.com",
    "ngrok-free.app",
    "ngrok-free.dev",
    "ngrok.io",
    "now.sh",
    "ondigitalocean.app",
    "onrender.com",
    "pages.dev",
    "pythonanywhere.com",
    "r2.dev",
    "railway.app",
    "render.com",
    "repl.co",
    "replit.app",
    "s3.amazonaws.com",
    "squarespace.com",
    "storage.googleapis.com",
    "supabase.co",
    "supabase.in",
    "surge.sh",
    "trycloudflare.com",
    "tumblr.com",
    "up.railway.app",
    "vercel.app",
    "web.app",
    "webflow.io",
    "wixsite.com",
    "wordpress.com",
    "workers.dev",
];

fn is_multitenant_hosting_domain(normalized: &str) -> bool {
    MULTI_TENANT_HOSTING_SUFFIXES.iter().any(|suffix| {
        normalized == *suffix
            || (normalized.len() > suffix.len()
                && normalized.ends_with(suffix)
                && normalized.as_bytes()[normalized.len() - suffix.len() - 1] == b'.')
    })
}

fn is_bare_multitenant_suffix(normalized: &str) -> bool {
    if MULTI_TENANT_HOSTING_SUFFIXES.contains(&normalized) {
        return true;
    }
    if normalized.ends_with(".amazonaws.com")
        && (normalized.split('.').count() <= 3
            || (normalized.starts_with("s3.") && normalized.split('.').count() == 4)
            || (normalized.starts_with("s3.dualstack.") && normalized.split('.').count() == 5))
    {
        return true;
    }
    if let Some(prefix) = normalized.strip_suffix(".azurestaticapps.net")
        && !prefix.contains('.')
        && !prefix.is_empty()
        && prefix.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    false
}

fn is_bare_multitenant_or_public_suffix(domain: &str) -> bool {
    let clean = domain.trim_end_matches('.').to_ascii_lowercase();
    if clean.is_empty() || is_internal_domain(&clean) {
        return true;
    }
    let host_for_ip = clean
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&clean);
    if host_for_ip.parse::<IpAddr>().is_ok() {
        return false;
    }
    if !clean.contains('.') {
        return clean != "localhost";
    }
    if is_bare_multitenant_suffix(&clean) {
        return true;
    }
    is_reg_domain(&format!("timpim-probe.{clean}"))
}

/// Extract the registrable domain (`eTLD+1`) using Servo's real Public Suffix List
/// (`servo::is_reg_domain`), failing closed (`None`) for bare public suffixes,
/// `*.internal`, IP literals, and multi-tenant hosting suffixes so callers never
/// cross-match or bulk-clear distinct tenants.
fn extract_registrable_site(domain: &str) -> Option<String> {
    let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty() || is_internal_domain(&normalized) {
        return None;
    }
    let host_for_ip = normalized
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&normalized);
    if host_for_ip.parse::<IpAddr>().is_ok() {
        return None;
    }
    let labels: Vec<&str> = normalized.split('.').collect();
    if labels.len() < 2 || labels.iter().any(|label| label.is_empty()) {
        return None;
    }
    if labels
        .last()
        .is_some_and(|tld| *tld == "localhost" || tld.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    if is_multitenant_hosting_domain(&normalized) {
        return None;
    }

    let mut suffix = normalized.as_str();
    loop {
        if !suffix.contains('.') {
            return None;
        }
        if is_reg_domain(suffix) {
            return Some(suffix.to_owned());
        }
        if is_reg_domain(&format!("timpim-probe.{suffix}")) {
            return None;
        }
        let Some((_, rest)) = suffix.split_once('.') else {
            return None;
        };
        suffix = rest;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_state_transitions_cover_normal_two_step_totp_and_captcha_abort() {
        let target = Url::parse("https://accounts.google.com/").unwrap();
        let cred_origin = Url::parse("https://google.com").unwrap();

        // 0. Origin mismatch / scheme downgrade must abort immediately.
        let attacker_detect = json!({
            "origin": "https://evil.example.com",
            "state": "login_form_full",
            "has_captcha": false
        });
        assert_eq!(
            decide_initial_detect_action(&attacker_detect, &target, &cred_origin, false),
            InitialDetectDecision::AbortOriginMismatch {
                origin: "https://evil.example.com".to_owned(),
            }
        );
        let downgrade_detect = json!({
            "origin": "http://accounts.google.com",
            "state": "login_form_full",
            "has_captcha": false
        });
        assert_eq!(
            decide_initial_detect_action(&downgrade_detect, &target, &cred_origin, false),
            InitialDetectDecision::AbortOriginMismatch {
                origin: "http://accounts.google.com".to_owned(),
            }
        );

        // 1. CAPTCHA detected at initial probe -> immediate abort.
        let captcha_detect = json!({
            "origin": "https://accounts.google.com",
            "state": "captcha_or_mfa_gate",
            "has_captcha": true
        });
        assert_eq!(
            decide_initial_detect_action(&captcha_detect, &target, &cred_origin, false),
            InitialDetectDecision::AbortCaptcha {
                origin: "https://accounts.google.com".to_owned(),
            }
        );

        // 2. Already logged in -> immediate success shortcut.
        let logged_in = json!({
            "origin": "https://accounts.google.com",
            "state": "logged_in_likely",
            "has_captcha": false
        });
        assert_eq!(
            decide_initial_detect_action(&logged_in, &target, &cred_origin, false),
            InitialDetectDecision::AlreadyLoggedIn {
                origin: "https://accounts.google.com".to_owned(),
            }
        );

        // 3. No login form + same-site login link -> navigate once, but never loop or jump cross-site.
        let landing = json!({
            "origin": "https://accounts.google.com",
            "state": "no_login_form",
            "has_captcha": false,
            "login_link_href": "https://myaccount.google.com/signin"
        });
        assert_eq!(
            decide_initial_detect_action(&landing, &target, &cred_origin, false),
            InitialDetectDecision::NavigateToLoginLink {
                url: Url::parse("https://myaccount.google.com/signin").unwrap(),
            }
        );
        assert_eq!(
            decide_initial_detect_action(&landing, &target, &cred_origin, true),
            InitialDetectDecision::FailNoLoginForm
        );

        let cross_site_landing = json!({
            "origin": "https://accounts.google.com",
            "state": "no_login_form",
            "has_captcha": false,
            "login_link_href": "https://evil.example.com/phish"
        });
        assert_eq!(
            decide_initial_detect_action(&cross_site_landing, &target, &cred_origin, false),
            InitialDetectDecision::FailNoLoginForm
        );

        // 4. Two-step username -> password -> TOTP state transitions.
        let step1_fill = json!({
            "ok": true,
            "step": "username_submitted_awaiting_password",
            "filled_username": true,
            "filled_password": false,
            "filled_totp": false,
            "submitted": true
        });
        assert_eq!(
            decide_fill_action(
                &step1_fill,
                true,
                true,
                true,
                false,
                &cred_origin,
                "https://accounts.google.com"
            ),
            FillStepDecision::WaitForSecondStep
        );

        let step2_detect_captcha = json!({
            "origin": "https://accounts.google.com",
            "state": "login_form_password_only",
            "has_password_input": true,
            "has_captcha": true
        });
        assert_eq!(
            decide_second_step_detect_action(
                &step2_detect_captcha,
                &cred_origin,
                "https://accounts.google.com"
            ),
            SecondStepDetectDecision::AbortCaptcha {
                origin: "https://accounts.google.com".to_owned(),
            }
        );

        assert_eq!(
            decide_second_step_detect_action(
                &attacker_detect,
                &cred_origin,
                "https://accounts.google.com"
            ),
            SecondStepDetectDecision::AbortOriginMismatch {
                origin: "https://evil.example.com".to_owned(),
            }
        );

        let step2_detect_pw = json!({
            "origin": "https://accounts.google.com",
            "state": "login_form_password_only",
            "has_password_input": true,
            "has_captcha": false
        });
        assert_eq!(
            decide_second_step_detect_action(
                &step2_detect_pw,
                &cred_origin,
                "https://accounts.google.com"
            ),
            SecondStepDetectDecision::ProceedToFillPassword
        );

        let step2_fill = json!({
            "ok": true,
            "step": "password_submitted",
            "filled_username": false,
            "filled_password": true,
            "filled_totp": false,
            "submitted": true
        });
        assert_eq!(
            decide_fill_action(
                &step2_fill,
                true,
                true,
                true,
                true,
                &cred_origin,
                "https://accounts.google.com"
            ),
            FillStepDecision::WaitForTotpCheck
        );

        let totp_detect = json!({
            "origin": "https://accounts.google.com",
            "state": "otp_challenge",
            "has_otp_input": true,
            "has_password_input": false,
            "has_captcha": false
        });
        assert_eq!(
            decide_totp_detect_action(&totp_detect, &cred_origin, "https://accounts.google.com"),
            TotpDetectDecision::ProceedToFillTotp
        );
        assert_eq!(
            decide_totp_detect_action(
                &attacker_detect,
                &cred_origin,
                "https://accounts.google.com"
            ),
            TotpDetectDecision::AbortOriginMismatch {
                origin: "https://evil.example.com".to_owned(),
            }
        );

        let fill_captcha_abort = json!({
            "ok": false,
            "blocked": "captcha_detected"
        });
        assert_eq!(
            decide_fill_action(
                &fill_captcha_abort,
                true,
                true,
                false,
                false,
                &cred_origin,
                "https://accounts.google.com"
            ),
            FillStepDecision::AbortCaptcha {
                origin: "https://accounts.google.com".to_owned(),
            }
        );
    }

    #[test]
    fn pending_login_job_debug_and_drop_never_leak_secrets() {
        let (tx, _rx) = crossbeam_channel::bounded(1);
        let (guard, _completed) = McpReplyGuard::new(tx);
        let mut job = PendingLoginJob {
            job_id: 1,
            step_seq: 1,
            webview_id: servo_base::id::TEST_WEBVIEW_ID,
            tab_id: "tab-1-1".to_owned(),
            target_url: Url::parse("https://github.com/login").unwrap(),
            cred_origin: Url::parse("https://github.com").unwrap(),
            username: "secret-alice@example.com".to_owned(),
            password: RedactedSecret::new("TopSecretPassword!42"),
            totp_uri: Some(RedactedSecret::new(
                "otpauth://totp/GitHub:alice?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ",
            )),
            submit: true,
            use_totp: true,
            phase: LoginPhase::DetectingInitial,
            navigated_to_target: true,
            followed_login_link: false,
            filled_username: false,
            filled_password: false,
            filled_totp: false,
            submitted: false,
            last_step: String::new(),
            overall_deadline: Instant::now() + LOGIN_JOB_DEADLINE,
            reply: Some(guard),
        };

        let dbg = format!("{job:?}");
        assert!(!dbg.contains("secret-alice@example.com"));
        assert!(!dbg.contains("TopSecretPassword!42"));
        assert!(!dbg.contains("GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ"));
        assert!(dbg.contains("[REDACTED]"));

        // RFC 6238 test vector check at t=59 without leaking the secret.
        let creds = job.to_login_credentials(59);
        assert_eq!(creds.totp_code.as_ref().map(|c| c.expose()), Some("287082"));
        let creds_dbg = format!("{creds:?}");
        assert!(!creds_dbg.contains("287082"));
        assert!(!creds_dbg.contains("TopSecretPassword!42"));

        job.finish(McpToolOutcome::text("{\"ok\":true}"));
        assert!(job.reply.is_none());
    }

    #[test]
    fn site_descriptor_host_extraction_handles_subdomains_multipart_tlds_ips_and_blocks_internal() {
        assert_eq!(
            extract_site_descriptors_for_url(
                &Url::parse("https://www.instagram.com/accounts/login/").unwrap()
            ),
            vec!["instagram.com".to_owned(), "www.instagram.com".to_owned()]
        );
        assert_eq!(
            extract_site_descriptors_for_url(
                &Url::parse("https://app.alugue.com.br/login").unwrap()
            ),
            vec!["alugue.com.br".to_owned(), "app.alugue.com.br".to_owned()]
        );
        assert_eq!(
            extract_site_descriptors_for_url(&Url::parse("https://portal.company.co.uk/").unwrap()),
            vec![
                "company.co.uk".to_owned(),
                "portal.company.co.uk".to_owned()
            ]
        );
        assert_eq!(
            extract_site_descriptors_for_url(&Url::parse("https://alice.github.io/admin").unwrap()),
            vec!["alice.github.io".to_owned()]
        );
        assert_eq!(
            extract_site_descriptors_for_url(&Url::parse("https://proj.supabase.co/auth").unwrap()),
            vec!["proj.supabase.co".to_owned()]
        );
        assert_eq!(
            extract_site_descriptors_for_url(
                &Url::parse("https://sub.empresa.com.uy/login").unwrap()
            ),
            vec!["empresa.com.uy".to_owned(), "sub.empresa.com.uy".to_owned()]
        );
        assert_eq!(
            extract_site_descriptors_for_url(&Url::parse("http://127.0.0.1:8080/login").unwrap()),
            vec!["127.0.0.1".to_owned()]
        );
        assert_eq!(
            extract_site_descriptors_for_url(&Url::parse("http://[::1]:8000/").unwrap()),
            vec!["::1".to_owned(), "[::1]".to_owned()]
        );
        assert_eq!(
            extract_site_descriptors_for_url(&Url::parse("http://localhost:3000/").unwrap()),
            vec!["localhost".to_owned()]
        );

        // Bare public/multi-tenant suffixes and internal/non-http origins must yield empty descriptors.
        assert!(
            extract_site_descriptors_for_url(&Url::parse("https://com.br/").unwrap()).is_empty()
        );
        assert!(
            extract_site_descriptors_for_url(&Url::parse("https://com.uy/").unwrap()).is_empty()
        );
        assert!(
            extract_site_descriptors_for_url(&Url::parse("https://com.pe/").unwrap()).is_empty()
        );
        assert!(
            extract_site_descriptors_for_url(&Url::parse("https://supabase.co/").unwrap())
                .is_empty()
        );
        assert!(
            extract_site_descriptors_for_url(
                &Url::parse("https://s3.eu-west-1.amazonaws.com/").unwrap()
            )
            .is_empty()
        );
        assert!(
            extract_site_descriptors_for_url(&Url::parse("https://timpim-ai.internal/").unwrap())
                .is_empty()
        );
        assert!(
            extract_site_descriptors_for_url(&Url::parse("about:passwords").unwrap()).is_empty()
        );

        assert!(host_matches_site_descriptor(
            "accounts.google.com",
            "google.com"
        ));
        assert!(host_matches_site_descriptor("google.com", "google.com"));
        assert!(!host_matches_site_descriptor(
            "evilgoogle.com",
            "google.com"
        ));

        assert!(!is_login_origin_authorized(
            &Url::parse("http://github.com/login").unwrap(),
            &Url::parse("https://github.com").unwrap()
        ));
        assert!(!is_login_origin_authorized(
            &Url::parse("https://bob.supabase.co/login").unwrap(),
            &Url::parse("https://alice.supabase.co").unwrap()
        ));
        assert!(is_login_origin_authorized(
            &Url::parse("https://accounts.google.com/signin").unwrap(),
            &Url::parse("https://google.com").unwrap()
        ));
    }

    #[test]
    fn resolve_login_target_url_supports_aliases_and_local_servers() {
        assert_eq!(
            resolve_login_target_url("facebook")
                .as_ref()
                .map(Url::as_str),
            Some("https://www.facebook.com/login")
        );
        assert_eq!(
            resolve_login_target_url("http://127.0.0.1:9999/login")
                .as_ref()
                .map(Url::as_str),
            Some("http://127.0.0.1:9999/login")
        );
        assert_eq!(
            resolve_login_target_url("http://localhost:3000/auth")
                .as_ref()
                .map(Url::as_str),
            Some("http://localhost:3000/auth")
        );
        assert!(resolve_login_target_url("javascript:alert(1)").is_none());
        assert!(resolve_login_target_url("https://user:pass@github.com").is_none());
        assert!(resolve_login_target_url("timpim-ai.internal.").is_none());
        assert!(resolve_login_target_url("timpim-ai.internal:443").is_none());
        assert!(resolve_login_target_url("timpim-ai.internal?x=1").is_none());
        assert!(resolve_login_target_url("http://169.254.169.254/latest").is_none());
        assert!(resolve_login_target_url("http://0.0.0.0:8080/").is_none());
    }

    #[test]
    fn waiting_for_load_next_deadline_does_not_spin_past_min_wait_and_single_timer_reused() {
        use std::sync::atomic::AtomicUsize;

        let wake_count = Arc::new(AtomicUsize::new(0));
        let wake_clone = Arc::clone(&wake_count);
        let mut bridge = McpBridge::new(
            false,
            None,
            false,
            Arc::new(move || {
                wake_clone.fetch_add(1, Ordering::SeqCst);
            }),
        );

        let now = Instant::now();
        let past_min_wait = now - Duration::from_millis(50);
        let future_step = now + Duration::from_secs(2);
        let overall = now + Duration::from_secs(30);
        let (tx, _rx) = crossbeam_channel::bounded(1);
        let (guard, _done) = McpReplyGuard::new(tx);
        bridge.pending_logins.insert(
            7,
            PendingLoginJob {
                job_id: 7,
                step_seq: 1,
                webview_id: servo_base::id::TEST_WEBVIEW_ID,
                tab_id: "tab-1".to_owned(),
                target_url: Url::parse("https://example.com/login").unwrap(),
                cred_origin: Url::parse("https://example.com").unwrap(),
                username: "u".to_owned(),
                password: RedactedSecret::new("p"),
                totp_uri: None,
                submit: true,
                use_totp: false,
                phase: LoginPhase::WaitingForLoad {
                    saw_started: true,
                    min_wait_until: past_min_wait,
                    step_deadline: future_step,
                },
                navigated_to_target: true,
                followed_login_link: false,
                filled_username: false,
                filled_password: false,
                filled_totp: false,
                submitted: false,
                last_step: String::new(),
                overall_deadline: overall,
                reply: Some(guard),
            },
        );

        let deadline = bridge.next_deadline().expect("expected step deadline");
        assert!(
            deadline >= future_step - Duration::from_millis(10),
            "next_deadline must return future step_deadline once min_wait_until has elapsed"
        );

        // Multiple schedule_wakeup calls reuse ONE single timer thread!
        assert!(bridge.timer_thread.is_none());
        let first_tid = {
            bridge.schedule_wakeup(Duration::from_millis(20));
            bridge
                .timer_thread
                .as_ref()
                .expect("timer thread lazily started")
                .thread()
                .id()
        };
        for _ in 0..10 {
            bridge.schedule_wakeup(Duration::from_millis(20));
            let cur_tid = bridge
                .timer_thread
                .as_ref()
                .expect("timer thread stays alive")
                .thread()
                .id();
            assert_eq!(cur_tid, first_tid);
        }

        std::thread::sleep(Duration::from_millis(60));
        assert!(wake_count.load(Ordering::SeqCst) >= 1);
        bridge.shutdown();
        assert!(bridge.timer_thread.is_none());
    }
}
