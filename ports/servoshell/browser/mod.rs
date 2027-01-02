/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pure-Rust browser services: bookmarks, browsing history, downloads,
//! extensions, print-to-PDF, session restore, settings, and update checks.

#![allow(dead_code)]

pub mod bookmarks;
pub mod downloads;
pub mod extensions;
pub mod history;
pub mod mcp_auth;
pub mod mcp_bridge;
pub mod mcp_server;
pub mod print;
pub mod session;
pub mod settings;
pub mod timpim_ai_bridge;
pub mod timpim_tools;
pub mod timpim_ws;
pub mod updater;
