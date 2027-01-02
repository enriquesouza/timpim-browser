/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::borrow::Cow;

use script_bindings::root::DomRoot;
use smallvec::SmallVec;

use crate::dom::html::htmlheadelement::HTMLHeadElement;
use crate::dom::node::NodeTraits;
use crate::dom::window::Window;
use crate::realms::enter_auto_realm;

pub(crate) fn load_script(head: &HTMLHeadElement) {
    let doc = head.owner_document();
    let window = doc.window();
    let userscripts = window.userscripts();
    if userscripts.is_empty() {
        return;
    }

    let doc_url = doc.url();
    let mut matching_indices: SmallVec<[usize; 8]> = userscripts
        .iter()
        .enumerate()
        .filter_map(|(index, user_script)| {
            user_script.matches_url(doc_url.as_url()).then_some(index)
        })
        .collect();
    if matching_indices.is_empty() {
        return;
    }

    let win = DomRoot::from_ref(window);
    doc.add_delayed_task(task!(UserScriptExecute: |cx, win: DomRoot<Window>| {
        let current_url = win.get_url();
        let userscripts = win.userscripts();
        if current_url != doc_url {
            matching_indices.retain(|index| {
                let index = *index;
                userscripts
                    .get(index)
                    .is_some_and(|user_script| user_script.matches_url(current_url.as_url()))
            });
            if matching_indices.is_empty() {
                return;
            }
        }

        let global_scope = win.as_global_scope();
        let mut realm = enter_auto_realm(cx, global_scope);
        let cx = &mut realm.current_realm();

        for index in matching_indices {
            let Some(user_script) = userscripts.get(index) else {
                continue;
            };
            let source_file = user_script.source_file().map(|path| path.to_string_lossy());
            _ = global_scope.evaluate_js_on_global(
                cx,
                Cow::Borrowed(user_script.script()),
                source_file.as_deref().unwrap_or(""),
                None,
                None,
            );
        }
    }));
}
