/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![cfg_attr(crown, expect(crown::unrooted_must_root))]

use std::cell::Cell;

use markup5ever::TokenizerResult;
use script_bindings::trace::CustomTraceable;
use servo_url::ServoUrl;
use xml5ever::buffer_queue::BufferQueue;
use xml5ever::tokenizer::XmlTokenizer;
use xml5ever::tree_builder::XmlTreeBuilder;

use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::document::Document;
use crate::dom::html::htmlscriptelement::HTMLScriptElement;
use crate::dom::node::Node;
use crate::dom::servoparser::{ParsingAlgorithm, Sink};

#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct Tokenizer {
    #[ignore_malloc_size_of = "Defined in xml5ever"]
    inner: XmlTokenizer<XmlTreeBuilder<Dom<Node>, Sink>>,
}

impl Tokenizer {
    pub(crate) fn new(document: &Document, url: ServoUrl) -> Self {
        let sink = Sink {
            base_url: url,
            document: Dom::from_ref(document),
            current_line: Cell::new(1),
            script: Default::default(),
            parsing_algorithm: ParsingAlgorithm::Normal,
            custom_element_reaction_stack: document.custom_element_reaction_stack(),
        };

        let tb = XmlTreeBuilder::new(sink, Default::default());
        let tok = XmlTokenizer::new(tb, Default::default());

        Tokenizer { inner: tok }
    }

    pub(crate) fn feed(&self, input: &BufferQueue) -> TokenizerResult<DomRoot<HTMLScriptElement>> {
        loop {
            match self.inner.run(input) {
                TokenizerResult::Done => return TokenizerResult::Done,
                TokenizerResult::Script(handle) => {
                    // Apparently the parser can sometimes create <script> elements without a namespace, resulting
                    // in them not being HTMLScriptElements.
                    if let Some(script) = handle.downcast::<HTMLScriptElement>() {
                        return TokenizerResult::Script(DomRoot::from_ref(script));
                    }
                },
                TokenizerResult::EncodingIndicator(encoding) => {
                    return TokenizerResult::EncodingIndicator(encoding);
                },
            }
        }
    }

    pub(crate) fn end(&self) {
        self.inner.end()
    }

    pub(crate) fn url(&self) -> &ServoUrl {
        &self.inner.sink.sink.base_url
    }

    pub(crate) fn get_current_line(&self) -> u32 {
        self.inner.sink.sink.current_line.get() as u32
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use markup5ever::TokenizerResult;
    use xml5ever::buffer_queue::BufferQueue;
    use xml5ever::local_name;
    use xml5ever::tendril::StrTendril;
    use xml5ever::tokenizer::{ProcessResult, Tag, Token, TokenSink, XmlTokenizer};

    /// Records the tags and parse errors the tokenizer delivers.
    struct RecordingSink {
        tags: RefCell<Vec<Tag>>,
        errors: RefCell<Vec<String>>,
    }

    impl TokenSink for RecordingSink {
        type Handle = ();

        fn process_token(&self, token: Token) -> ProcessResult<()> {
            match token {
                Token::Tag(tag) => self.tags.borrow_mut().push(tag),
                Token::ParseError(error) => self.errors.borrow_mut().push(error.to_string()),
                _ => {},
            }
            ProcessResult::Continue
        }
    }

    fn tokenize(input: &str) -> (Vec<Tag>, Vec<String>) {
        let sink = RecordingSink {
            tags: RefCell::new(Vec::new()),
            errors: RefCell::new(Vec::new()),
        };
        let queue = BufferQueue::default();
        queue.push_back(StrTendril::from(input));
        let tokenizer = XmlTokenizer::new(sink, Default::default());
        assert!(matches!(tokenizer.feed(&queue), TokenizerResult::Done));
        tokenizer.end();

        let tags = tokenizer.sink.tags.into_inner();
        let errors = tokenizer.sink.errors.into_inner();
        (tags, errors)
    }

    // A duplicated attribute must keep the first value, keep the element, and
    // only surface as a parse error, so the rest of the document is still
    // parsed. This is the recovery Chromium applies to duplicated attributes
    // and to SVGs (the "duplicate-attribute" parse error in the HTML spec).
    #[test]
    fn duplicate_attributes_keep_first_value_and_continue_parsing() {
        let (tags, errors) = tokenize(
            r#"<svg aria-label="first" aria-label="ignored" fill="red" fill="blue"><circle r="4"/></svg>"#,
        );

        // One recoverable parse error per duplicated attribute.
        assert_eq!(
            errors,
            ["Duplicate attribute", "Duplicate attribute"].map(String::from)
        );

        // First occurrence wins: the duplicated values are dropped, the
        // element keeps the remaining attributes in order.
        let svg = tags
            .iter()
            .find(|tag| tag.name.local == local_name!("svg"))
            .expect("the svg start tag should still be parsed");
        let attributes: Vec<_> = svg
            .attrs
            .iter()
            .map(|attribute| (&**attribute.name.local, &**attribute.value))
            .collect();
        assert_eq!(attributes, vec![("aria-label", "first"), ("fill", "red")]);

        // The tokenizer recovered from the error: the circle inside the SVG
        // still made it through.
        assert!(
            tags.iter()
                .any(|tag| tag.name.local == local_name!("circle"))
        );
    }
}
