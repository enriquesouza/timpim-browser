/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use embedder_traits::{JSValue, JavaScriptEvaluationError, JavaScriptEvaluationId};
use rustc_hash::FxHashMap;
use servo_base::id::WebViewId;
use servo_constellation_traits::EmbedderToConstellationMessage;

use crate::proxies::ConstellationProxy;

type JavaScriptEvaluationCallback = Box<dyn FnOnce(Result<JSValue, JavaScriptEvaluationError>)>;

struct PendingEvaluation {
    webview_id: WebViewId,
    callback: JavaScriptEvaluationCallback,
}

pub(crate) struct JavaScriptEvaluator {
    current_id: JavaScriptEvaluationId,
    constellation_proxy: ConstellationProxy,
    pending_evaluations: FxHashMap<JavaScriptEvaluationId, PendingEvaluation>,
}

impl JavaScriptEvaluator {
    pub(crate) fn new(constellation_proxy: ConstellationProxy) -> Self {
        Self {
            current_id: JavaScriptEvaluationId(0),
            constellation_proxy,
            pending_evaluations: Default::default(),
        }
    }

    fn generate_id(&mut self) -> JavaScriptEvaluationId {
        let next_id = JavaScriptEvaluationId(self.current_id.0 + 1);
        std::mem::replace(&mut self.current_id, next_id)
    }

    pub(crate) fn evaluate(
        &mut self,
        webview_id: WebViewId,
        script: String,
        callback: JavaScriptEvaluationCallback,
    ) {
        let evaluation_id = self.generate_id();
        self.constellation_proxy
            .send(EmbedderToConstellationMessage::EvaluateJavaScript(
                webview_id,
                evaluation_id,
                script,
            ));
        self.pending_evaluations.insert(
            evaluation_id,
            PendingEvaluation {
                webview_id,
                callback,
            },
        );
    }

    pub(crate) fn take_evaluation(
        &mut self,
        evaluation_id: JavaScriptEvaluationId,
    ) -> Option<JavaScriptEvaluationCallback> {
        self.pending_evaluations
            .remove(&evaluation_id)
            .map(|pending| pending.callback)
    }

    pub(crate) fn take_evaluations_for_webview(
        &mut self,
        webview_id: WebViewId,
    ) -> Vec<JavaScriptEvaluationCallback> {
        if self.pending_evaluations.is_empty() {
            return Vec::new();
        }
        let cancelled: Vec<_> = self
            .pending_evaluations
            .extract_if(|_, pending| pending.webview_id == webview_id)
            .map(|(_, pending)| pending.callback)
            .collect();
        if self.pending_evaluations.capacity() > 32
            && self.pending_evaluations.len() * 4 < self.pending_evaluations.capacity()
        {
            self.pending_evaluations.shrink_to_fit();
        }
        cancelled
    }
}
