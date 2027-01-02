/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! An event loop implementation that works in headless mode.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::Wake;
use std::time::Instant;

use gilrs::Event;
use log::warn;
use servo::EventLoopWaker;
#[cfg(feature = "gamepad")]
use servo::GamepadIndex;
use url::Url;
use winit::event_loop::{EventLoop, EventLoop as WinitEventLoop, EventLoopProxy};

use super::app::App;
use crate::window::ServoShellWindowId;

#[derive(Debug)]
pub enum AppEvent {
    /// Another process or thread has kicked the OS event loop with EventLoopWaker.
    Waker,
    Accessibility(egui_winit::accesskit_winit::Event),
    RequestRepaint(ServoShellWindowId),
    /// An external URL delivered by the OS (e.g. macOS `kAEGetURL` AppleEvent).
    OpenUrl(Url),
    #[cfg(feature = "gamepad")]
    Gamepad(Event, String, GamepadIndex),
}

impl From<egui_winit::accesskit_winit::Event> for AppEvent {
    fn from(event: egui_winit::accesskit_winit::Event) -> AppEvent {
        AppEvent::Accessibility(event)
    }
}

/// A headed or headless event loop. Headless event loops are necessary for environments without a
/// display server. Ideally, we could use the headed winit event loop in both modes, but on Linux,
/// the event loop requires a display server, which prevents running servoshell in a console.
#[allow(clippy::large_enum_variant)]
pub(crate) enum ServoShellEventLoop {
    /// A real Winit windowing event loop paired with an atomic wake-coalescing flag.
    Winit(EventLoop<AppEvent>, Arc<AtomicBool>),
    /// A fake event loop which contains a signalling flag used to ensure
    /// that pending events get processed in a timely fashion, and a condition
    /// variable to allow waiting on that flag changing state.
    Headless(Arc<HeadlessEventLoop>),
}

impl ServoShellEventLoop {
    pub(crate) fn headless() -> ServoShellEventLoop {
        ServoShellEventLoop::Headless(Arc::new(HeadlessEventLoop::new()))
    }

    pub(crate) fn headed() -> ServoShellEventLoop {
        ServoShellEventLoop::Winit(
            WinitEventLoop::with_user_event()
                .build()
                .expect("Could not start winit event loop"),
            Arc::new(AtomicBool::new(false)),
        )
    }
}

impl ServoShellEventLoop {
    pub(crate) fn event_loop_proxy(&self) -> Option<EventLoopProxy<AppEvent>> {
        match self {
            ServoShellEventLoop::Winit(event_loop, _) => Some(event_loop.create_proxy()),
            ServoShellEventLoop::Headless(..) => None,
        }
    }

    pub(crate) fn wake_pending_flag(&self) -> Option<Arc<AtomicBool>> {
        match self {
            ServoShellEventLoop::Winit(_, flag) => Some(flag.clone()),
            ServoShellEventLoop::Headless(..) => None,
        }
    }

    pub fn create_event_loop_waker(&self) -> Box<dyn EventLoopWaker> {
        match self {
            ServoShellEventLoop::Winit(event_loop, wake_pending) => {
                Box::new(HeadedEventLoopWaker::new(event_loop, wake_pending.clone()))
            },
            ServoShellEventLoop::Headless(data) => Box::new(HeadlessEventLoopWaker(data.clone())),
        }
    }

    pub fn run_app(self, app: &mut App) {
        match self {
            ServoShellEventLoop::Winit(event_loop, _) => {
                event_loop
                    .run_app(app)
                    .expect("Failed while running events loop");
            },
            ServoShellEventLoop::Headless(event_loop) => event_loop.run_app(app),
        }
    }
}

#[derive(Clone)]
struct HeadedEventLoopWaker {
    proxy: EventLoopProxy<AppEvent>,
    wake_pending: Arc<AtomicBool>,
}

impl HeadedEventLoopWaker {
    fn new(event_loop: &EventLoop<AppEvent>, wake_pending: Arc<AtomicBool>) -> Self {
        Self {
            proxy: event_loop.create_proxy(),
            wake_pending,
        }
    }
}

impl EventLoopWaker for HeadedEventLoopWaker {
    fn wake(&self) {
        // Coalesce concurrent background wakes so worker threads never contend on a global
        // Mutex or flood the OS runloop queue with duplicate `AppEvent::Waker` messages.
        if !self.wake_pending.swap(true, Ordering::AcqRel) &&
            let Err(err) = self.proxy.send_event(AppEvent::Waker)
        {
            self.wake_pending.store(false, Ordering::Release);
            warn!("Failed to wake up event loop ({}).", err);
        }
    }

    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }
}

/// The [`HeadlessEventLoop`] is used when running in headless mode. The event
/// loop blocks on a condvar (with zero busy-polling) to simulate a windowing event loop.
pub(crate) struct HeadlessEventLoop {
    guard: Mutex<bool>,
    condvar: Condvar,
}

impl Default for HeadlessEventLoop {
    fn default() -> Self {
        Self::new()
    }
}

impl HeadlessEventLoop {
    fn new() -> Self {
        Self {
            guard: Mutex::new(true),
            condvar: Condvar::new(),
        }
    }

    fn run_app(&self, app: &mut App) {
        app.init(None);

        loop {
            let next_deadline = app.next_discard_deadline();
            self.sleep(next_deadline);
            // Clear the signal flag BEFORE spinning Servo so any `wake()` arriving while
            // `pump_servo_event_loop` is running re-arms `guard = true` and is never lost.
            *self
                .guard
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = false;
            if !app.pump_servo_event_loop(None) {
                break;
            }
        }
    }

    fn sleep(&self, next_deadline: Option<Instant>) {
        let guard = self
            .guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *guard {
            return;
        }
        match next_deadline {
            Some(deadline) => {
                let now = Instant::now();
                if deadline > now {
                    let _ = self.condvar.wait_timeout(guard, deadline - now);
                }
            },
            None => {
                let _ = self.condvar.wait(guard);
            },
        }
    }
}

#[derive(Clone)]
struct HeadlessEventLoopWaker(Arc<HeadlessEventLoop>);

impl EventLoopWaker for HeadlessEventLoopWaker {
    fn wake(&self) {
        // Set the signalling flag and notify the condition variable.
        let mut flag = self
            .0
            .guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !*flag {
            *flag = true;
            self.0.condvar.notify_all();
        }
    }

    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }
}

pub(crate) struct RepaintEventLoopWaker {
    proxy: EventLoopProxy<AppEvent>,
    window_id: ServoShellWindowId,
}

impl RepaintEventLoopWaker {
    pub(crate) fn new(proxy: EventLoopProxy<AppEvent>, window_id: ServoShellWindowId) -> Self {
        Self { proxy, window_id }
    }
}

impl Wake for RepaintEventLoopWaker {
    fn wake(self: Arc<Self>) {
        let _ = self
            .proxy
            .send_event(AppEvent::RequestRepaint(self.window_id));
    }
}
