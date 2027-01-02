/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::{env, panic};

use crate::desktop::app::App;
use crate::desktop::event_loop::ServoShellEventLoop;
use crate::panic_hook;
use crate::prefs::{ArgumentParsingResult, parse_command_line_arguments};

pub fn main() {
    crate::crash_handler::install();
    crate::init_crypto();

    // TODO: once log-panics is released, can this be replaced by
    // log_panics::init()?
    panic::set_hook(Box::new(panic_hook::panic_hook));

    // Skip the first argument, which is the binary name.
    let args: Vec<String> = env::args().skip(1).collect();
    let (opts, preferences, mut servoshell_preferences) = match parse_command_line_arguments(&*args)
    {
        #[cfg(not(feature = "multiprocess"))]
        ArgumentParsingResult::ContentProcess(_) => {
            log::error!("IPC not enabled, cannot use contentprocesses");
            return;
        },
        #[cfg(feature = "multiprocess")]
        ArgumentParsingResult::ContentProcess(token) => {
            return servo::run_content_process(token, servo::ContentProcessParameters::default());
        },
        ArgumentParsingResult::ChromeProcess(opts, preferences, servoshell_preferences) => {
            (opts, preferences, servoshell_preferences)
        },
        ArgumentParsingResult::Exit => {
            std::process::exit(0);
        },
        ArgumentParsingResult::ErrorParsing => {
            std::process::exit(1);
        },
    };

    if let Some(csv_path) = servoshell_preferences.import_passwords.as_ref() {
        match crate::running_app_state::RunningAppState::open_password_vault_with_config_dir(
            servoshell_preferences.config_dir.as_deref(),
        ) {
            Ok(vault) => match vault.import_csv_file(csv_path) {
                Ok(summary) => {
                    println!(
                        "Imported {}, updated {}, TOTP {}, skipped {}",
                        summary.imported, summary.updated, summary.totp_imported, summary.skipped
                    );
                    std::process::exit(0);
                },
                Err(error) => {
                    eprintln!("Failed to import passwords CSV: {error}");
                    std::process::exit(1);
                },
            },
            Err(error) => {
                eprintln!("Failed to open Timpim password vault: {error}");
                std::process::exit(1);
            },
        }
    }

    if servoshell_preferences.mcp_mode {
        let socket_path = servoshell_preferences
            .mcp_socket
            .clone()
            .unwrap_or_else(crate::browser::mcp_server::default_mcp_socket_path);
        match crate::browser::mcp_server::try_run_stdio_proxy(&socket_path) {
            Ok(true) => {
                std::process::exit(0);
            },
            Ok(false) => {
                servoshell_preferences.headless = !servoshell_preferences.mcp_headed;
            },
            Err(error) => {
                eprintln!("Failed to connect MCP stdio proxy to live Timpim socket: {error}");
                std::process::exit(1);
            },
        }
    }

    crate::init_tracing(servoshell_preferences.tracing_filter.as_deref());

    #[cfg(target_os = "macos")]
    if !servoshell_preferences.headless {
        crate::platform::macos::url_handler::install_url_event_handler();
    }

    let clean_shutdown = servoshell_preferences.clean_shutdown;
    let event_loop = match servoshell_preferences.headless {
        true => ServoShellEventLoop::headless(),
        false => ServoShellEventLoop::headed(),
    };

    {
        let mut app = App::new(opts, preferences, servoshell_preferences, &event_loop);
        event_loop.run_app(&mut app);
    }

    crate::platform::deinit(clean_shutdown)
}
