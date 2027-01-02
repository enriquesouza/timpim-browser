/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use script_bindings::root::DomRoot;

use crate::dom::html::htmlheadelement::HTMLHeadElement;
use crate::dom::node::NodeTraits;
use crate::dom::window::Window;
use crate::realms::enter_auto_realm;

pub(crate) fn load_script(head: &HTMLHeadElement) {
    let doc = head.owner_document();
    let doc_url = doc.url();
    let userscripts: Vec<_> = doc
        .window()
        .userscripts()
        .iter()
        .filter(|user_script| user_script.matches_url(doc_url.as_url()))
        .cloned()
        .collect();
    if userscripts.is_empty() {
        return;
    }
    let win = DomRoot::from_ref(doc.window());
    doc.add_delayed_task(task!(UserScriptExecute: |cx, win: DomRoot<Window>| {
        let current_url = win.get_url();
        let matching_scripts: Vec<_> = userscripts
            .into_iter()
            .filter(|user_script| user_script.matches_url(current_url.as_url()))
            .collect();
        if matching_scripts.is_empty() {
            return;
        }

        let global_scope = win.as_global_scope();
        let mut realm = enter_auto_realm(cx, global_scope);
        let cx = &mut realm.current_realm();

        for user_script in matching_scripts {
            _ = global_scope.evaluate_js_on_global(
                cx,
                user_script.script().into(),
                &user_script
                    .source_file()
                    .map(|path| path.to_string_lossy().to_string())
                    .unwrap_or_default(),
                None,
                None,
            );
        }
    }));
}
