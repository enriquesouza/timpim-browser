/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::borrow::Cow;

use script_bindings::root::DomRoot;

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
    if !userscripts
        .iter()
        .any(|user_script| user_script.matches_url(doc_url.as_url()))
    {
        return;
    }

    let win = DomRoot::from_ref(window);
    doc.add_delayed_task(task!(UserScriptExecute: |cx, win: DomRoot<Window>| {
        let current_url = win.get_url();
        let userscripts = win.userscripts();
        if !userscripts
            .iter()
            .any(|user_script| user_script.matches_url(current_url.as_url()))
        {
            return;
        }

        let global_scope = win.as_global_scope();
        let mut realm = enter_auto_realm(cx, global_scope);
        let cx = &mut realm.current_realm();

        for user_script in userscripts.iter() {
            if !user_script.matches_url(current_url.as_url()) {
                continue;
            }
            let source_file = user_script.source_file();
            let source_file_str = source_file.as_ref().map(|path| path.to_string_lossy());
            _ = global_scope.evaluate_js_on_global(
                cx,
                Cow::Borrowed(user_script.script()),
                source_file_str.as_deref().unwrap_or(""),
                None,
                None,
            );
        }
    }));
}
