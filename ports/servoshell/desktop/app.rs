/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Application entry point, runs the event loop.

use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use std::{env, fs};

use servo::{
    EventLoopWaker, Opts, Preferences, ServoBuilder, ServoUrl, UserContentManager, UserScript,
};
use url::Url;
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::window::WindowId;

use super::event_loop::AppEvent;
use crate::browser::settings::StartupBehavior;
use crate::desktop::event_loop::ServoShellEventLoop;
use crate::desktop::headed_window::HeadedWindow;
use crate::desktop::headless_window::HeadlessWindow;
use crate::desktop::tracing::trace_winit_event;
use crate::parser::get_default_url;
use crate::prefs::ServoShellPreferences;
use crate::running_app_state::RunningAppState;
#[cfg(feature = "gamepad")]
use crate::running_app_state::ServoshellGamepadDelegate;
use crate::window::{PlatformWindow, ServoShellWindowId, TopLevelWebViewCreationRequest};

pub(crate) enum AppState {
    Initializing,
    Running(Rc<RunningAppState>),
    /// A state were we are in the process of shutting down but still need the reference to the [`RunningAppState`].
    Teardown(Rc<RunningAppState>),
    ShuttingDown,
}

pub struct App {
    opts: Opts,
    preferences: Preferences,
    servoshell_preferences: ServoShellPreferences,
    waker: Box<dyn EventLoopWaker>,
    wake_pending: Option<Arc<AtomicBool>>,
    event_loop_proxy: Option<EventLoopProxy<AppEvent>>,
    initial_url: ServoUrl,
    pending_open_urls: Vec<Url>,
    t_start: Instant,
    t: Instant,
    state: AppState,
}

impl App {
    pub fn new(
        opts: Opts,
        preferences: Preferences,
        servo_shell_preferences: ServoShellPreferences,
        event_loop: &ServoShellEventLoop,
    ) -> Self {
        let initial_url = get_default_url(
            servo_shell_preferences.url.as_deref(),
            env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from(".")),
            |path| fs::metadata(path).is_ok(),
            &servo_shell_preferences,
        );

        let t = Instant::now();
        App {
            opts,
            preferences,
            servoshell_preferences: servo_shell_preferences,
            waker: event_loop.create_event_loop_waker(),
            wake_pending: event_loop.wake_pending_flag(),
            event_loop_proxy: event_loop.event_loop_proxy(),
            initial_url,
            pending_open_urls: Vec::new(),
            t_start: t,
            t,
            state: AppState::Initializing,
        }
    }

    /// Initialize Application once event loop start running.
    pub fn init(&mut self, active_event_loop: Option<&ActiveEventLoop>) {
        if !matches!(self.state, AppState::Initializing) {
            return;
        }

        #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
        let mut cold_start_urls = std::mem::take(&mut self.pending_open_urls);
        #[cfg(target_os = "macos")]
        if active_event_loop.is_some() &&
            let Some(proxy) = self.event_loop_proxy.clone()
        {
            let macos_urls = crate::platform::macos::url_handler::set_url_callback_and_drain(
                std::sync::Arc::new(move |url| {
                    let _ = proxy.send_event(AppEvent::OpenUrl(url));
                }),
            );
            cold_start_urls.extend(macos_urls);
        }

        let servo_builder = ServoBuilder::default()
            .opts(self.opts.clone())
            .preferences(self.preferences.clone())
            .protocol_registry(crate::protocols::protocol_registry())
            .event_loop_waker(self.waker.clone());

        let initial_url = self.initial_url.as_url().clone();
        let has_cli_url = self.servoshell_preferences.url.is_some();
        let first_window_url = if !has_cli_url && !cold_start_urls.is_empty() {
            cold_start_urls[0].clone()
        } else {
            initial_url.clone()
        };

        let servo = servo_builder.build();
        let platform_window = self.create_platform_window(first_window_url, active_event_loop);

        #[cfg(feature = "webxr")]
        servo.register_webxr_registry(super::webxr::XrDiscoveryWebXrRegistry::new_boxed(
            platform_window.clone(),
            active_event_loop,
            &self.preferences,
        ));

        servo.setup_logging();

        let user_content_manager = Rc::new(UserContentManager::new(&servo));
        for script in load_userscripts(self.servoshell_preferences.userscripts_directory.as_deref())
            .expect("Loading userscripts failed")
        {
            user_content_manager.add_script(Rc::new(script));
        }

        for user_stylesheet in &self.servoshell_preferences.user_stylesheets {
            user_content_manager.add_stylesheet(user_stylesheet.clone());
        }

        let running_state = Rc::new(RunningAppState::new(
            servo,
            self.servoshell_preferences.clone(),
            self.waker.clone(),
            user_content_manager,
            self.preferences.clone(),
            #[cfg(feature = "gamepad")]
            self.event_loop_proxy
                .clone()
                .map(ServoshellGamepadDelegate::new)
                .map(Rc::new),
        ));

        let interactive_desktop = !self.servoshell_preferences.headless &&
            self.servoshell_preferences.webdriver_port.get().is_none() &&
            !self.servoshell_preferences.exit_after_stable_image;

        if !cold_start_urls.is_empty() {
            let mut urls_iter = cold_start_urls.into_iter();
            let window = if has_cli_url {
                let win = running_state.open_window(
                    platform_window,
                    TopLevelWebViewCreationRequest::WithUrl(initial_url),
                );
                for url in urls_iter {
                    win.create_and_activate_toplevel_webview(
                        running_state.clone(),
                        TopLevelWebViewCreationRequest::WithUrl(url),
                    );
                }
                win
            } else {
                let first = urls_iter.next().expect("checked non-empty");
                let win = running_state.open_window(
                    platform_window,
                    TopLevelWebViewCreationRequest::WithUrl(first),
                );
                for url in urls_iter {
                    win.create_and_activate_toplevel_webview(
                        running_state.clone(),
                        TopLevelWebViewCreationRequest::WithUrl(url),
                    );
                }
                win
            };
            let _ = window;
            running_state.persist_session_if_non_empty();
        } else if !has_cli_url && interactive_desktop {
            let settings = running_state.browser_settings();
            match settings.startup_behavior {
                StartupBehavior::RestoreSession => {
                    let restored: Vec<(Vec<Url>, usize)> = running_state
                        .session_restore_windows()
                        .into_iter()
                        .filter_map(|saved_win| {
                            let urls: Vec<Url> = saved_win
                                .tabs
                                .iter()
                                .filter_map(|tab| Url::parse(&tab.url).ok())
                                .collect();
                            (!urls.is_empty()).then_some((urls, saved_win.active_tab_index))
                        })
                        .collect();
                    if restored.is_empty() {
                        running_state.open_window(
                            platform_window,
                            TopLevelWebViewCreationRequest::WithUrl(initial_url),
                        );
                    } else {
                        running_state.set_restoring_session(true);
                        let mut first_platform_window = Some(platform_window);
                        for (tab_urls, active_tab_index) in restored {
                            let mut tab_iter = tab_urls.into_iter();
                            let Some(first_tab_url) = tab_iter.next() else {
                                continue;
                            };
                            let pw = first_platform_window.take().unwrap_or_else(|| {
                                self.create_platform_window(
                                    first_tab_url.clone(),
                                    active_event_loop,
                                )
                            });
                            let window = running_state.open_window(
                                pw,
                                TopLevelWebViewCreationRequest::WithUrl(first_tab_url),
                            );
                            let mut total_tabs = 1usize;
                            for extra_url in tab_iter {
                                window.create_toplevel_webview(
                                    running_state.clone(),
                                    TopLevelWebViewCreationRequest::WithUrl(extra_url),
                                );
                                total_tabs += 1;
                            }
                            window.activate_webview_by_index(
                                active_tab_index.min(total_tabs.saturating_sub(1)),
                            );
                        }
                        running_state.set_restoring_session(false);
                        running_state.persist_session_if_non_empty();
                    }
                },
                StartupBehavior::HomePage => {
                    let home_url = running_state.resolve_omnibox_url(&settings.home_page);
                    running_state.open_window(
                        platform_window,
                        TopLevelWebViewCreationRequest::WithUrl(home_url),
                    );
                },
                StartupBehavior::BlankPage => {
                    let blank_url = Url::parse("servo:newtab").unwrap_or(initial_url);
                    running_state.open_window(
                        platform_window,
                        TopLevelWebViewCreationRequest::WithUrl(blank_url),
                    );
                },
            }
        } else {
            running_state.open_window(
                platform_window,
                TopLevelWebViewCreationRequest::WithUrl(initial_url),
            );
        }

        if interactive_desktop && running_state.browser_settings().auto_check_updates {
            running_state.trigger_update_check();
        }

        self.state = AppState::Running(running_state);
    }

    #[servo::servo_tracing::instrument(level = "debug", skip_all)]
    fn create_platform_window(
        &self,
        url: Url,
        active_event_loop: Option<&ActiveEventLoop>,
    ) -> Rc<dyn PlatformWindow> {
        assert_eq!(
            self.servoshell_preferences.headless,
            active_event_loop.is_none()
        );

        let Some(active_event_loop) = active_event_loop else {
            return HeadlessWindow::new(&self.servoshell_preferences);
        };

        HeadedWindow::new(
            &self.servoshell_preferences,
            active_event_loop,
            self.event_loop_proxy
                .clone()
                .expect("Should always have event loop proxy in headed mode."),
            url,
        )
    }

    pub(crate) fn next_discard_deadline(&self) -> Option<Instant> {
        let AppState::Running(state) = &self.state else {
            return None;
        };
        state.next_discard_or_purge_deadline()
    }

    pub fn pump_servo_event_loop(&mut self, active_event_loop: Option<&ActiveEventLoop>) -> bool {
        if let Some(flag) = &self.wake_pending {
            flag.store(false, Ordering::Release);
        }
        let AppState::Running(state) = &self.state else {
            return false;
        };

        // Discard hidden WebViews whose timeout has elapsed. This runs here as well as in
        // `about_to_wait`, so that headless mode (which does not dispatch winit callbacks)
        // discards hidden WebViews too.
        if let Some(deadline) = state.maybe_discard_hidden_webviews() &&
            let Some(event_loop) = active_event_loop
        {
            event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
        }

        let create_platform_window = |url: Url| self.create_platform_window(url, active_event_loop);
        if !state.spin_event_loop(Some(&create_platform_window)) {
            self.state = AppState::Teardown(state.clone());
            return false;
        }
        true
    }
}

impl ApplicationHandler<AppEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.init(Some(event_loop));
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        window_event: WindowEvent,
    ) {
        let now = Instant::now();
        trace_winit_event!(
            window_event,
            "@{:?} (+{:?}) {window_event:?}",
            now - self.t_start,
            now - self.t
        );
        self.t = now;

        let AppState::Running(state) = &self.state else {
            return;
        };

        if let Some(window) = state.window(ServoShellWindowId::from(u64::from(window_id))) &&
            let Some(headed_window) = window.platform_window().as_headed_window()
        {
            headed_window.handle_winit_window_event(
                state.clone(),
                event_loop,
                window,
                window_event,
            );
        } else {
            #[cfg(feature = "webxr")]
            for window in state.windows().iter() {
                if let Some(headed) = window.platform_window().as_headed_window() &&
                    headed.handle_xr_window_event(window_id, &window_event)
                {
                    break;
                }
            }
        }

        if !self.pump_servo_event_loop(event_loop.into()) {
            event_loop.exit();
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, app_event: AppEvent) {
        if matches!(app_event, AppEvent::Waker) &&
            let Some(flag) = &self.wake_pending
        {
            flag.store(false, Ordering::Release);
        }

        let state = match &self.state {
            AppState::Running(state) => state.clone(),
            AppState::Initializing => {
                if let AppEvent::OpenUrl(url) = app_event {
                    self.pending_open_urls.push(url);
                }
                return;
            },
            AppState::Teardown(_) | AppState::ShuttingDown => return,
        };

        match app_event {
            AppEvent::Waker => (),
            AppEvent::Accessibility(ref event) => {
                if let Some(window) =
                    state.window(ServoShellWindowId::from(u64::from(event.window_id))) &&
                    let Some(headed_window) = window.platform_window().as_headed_window()
                {
                    headed_window.handle_winit_app_event(state.clone(), app_event);
                }
            },
            AppEvent::RequestRepaint(window_id) => {
                if let Some(window) = state.window(window_id) {
                    window.set_needs_repaint();
                }
            },
            AppEvent::OpenUrl(url) => {
                let create_platform_window =
                    |window_url: Url| self.create_platform_window(window_url, Some(event_loop));
                state.open_external_url(url, &create_platform_window);
            },
            #[cfg(feature = "gamepad")]
            AppEvent::Gamepad(event, gamepad_name, gamepad_index) => {
                state.handle_gamepad_events(event, gamepad_name, gamepad_index);
            },
        }

        if !self.pump_servo_event_loop(event_loop.into()) {
            event_loop.exit();
        }
    }

    fn memory_warning(&mut self, _event_loop: &ActiveEventLoop) {
        if let AppState::Running(state) | AppState::Teardown(state) = &self.state {
            state.handle_memory_warning();
        } else {
            let _ = servo_allocator::purge_freed_pages();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // This callback runs both after processing each batch of events and when a
        // `WaitUntil` deadline expires, which is what drives the hidden WebView discard
        // timer: the check below runs even when the user is not interacting with the app.
        let AppState::Running(state) = &self.state else {
            return;
        };
        match state.maybe_discard_hidden_webviews() {
            Some(deadline) => event_loop.set_control_flow(ControlFlow::WaitUntil(deadline)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        #[cfg(target_os = "macos")]
        crate::platform::macos::url_handler::set_url_callback(None);

        let previous_state = std::mem::replace(&mut self.state, AppState::ShuttingDown);
        match previous_state {
            AppState::Running(state) | AppState::Teardown(state) => {
                state.teardown_for_exit(self.preferences.network_http_disk_cache_enabled);
            },
            AppState::Initializing | AppState::ShuttingDown => {
                crate::browser::timpim_ws::shutdown();
                crate::browser::updater::shutdown();
                crate::browser::downloads::shutdown();
                crate::flush_perfetto_trace();
            },
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if let AppState::Running(state) | AppState::Teardown(state) = &self.state {
            state.shutdown_timpim_ai();
            state.shutdown_mcp();
        } else if !matches!(self.state, AppState::ShuttingDown) {
            crate::browser::timpim_ws::shutdown();
            crate::browser::mcp_server::shutdown();
        }
    }
}

fn load_userscripts(userscripts_directory: Option<&Path>) -> std::io::Result<Vec<UserScript>> {
    let mut userscripts = Vec::new();
    if let Some(userscripts_directory) = &userscripts_directory {
        let mut files = std::fs::read_dir(userscripts_directory)?
            .map(|e| e.map(|entry| entry.path()))
            .collect::<Result<Vec<_>, _>>()?;
        files.sort_unstable();
        for file in files {
            let script = std::fs::read_to_string(&file)?;
            userscripts.push(UserScript::new(script, Some(file)));
        }
    }
    Ok(userscripts)
}
