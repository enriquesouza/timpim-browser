/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![deny(unsafe_code)]

mod font;
mod font_context;
pub mod font_feature_values;
mod font_store;
mod glyph;
#[expect(unsafe_code)]
pub mod platform; // Public because integration tests need this
mod shapers;
mod system_font_service;
mod system_font_service_proxy;

// These items are not meant to be part of the public API but are used for integration tests
use std::hash::Hash;
use std::ops::{Deref, DerefMut};

pub use font::{
    BaselineSet, Font, FontFamilyDescriptor, FontGroup, FontMetrics, FontRef, FontSearchScope,
    LAST_RESORT_GLYPH_ADVANCE, PlatformFontMethods, ShapingFlags, ShapingOptions, TypographicMode,
};
pub use font_context::{
    CspViolationHandler, FinishedWebFontLoad, FontContext, FontContextWebFontMethods,
    NetworkTimingHandler, WebFontDocumentContext,
};
pub use font_store::FontTemplates;
pub use fonts_traits::*;
pub use glyph::{GlyphInfo, ShapedText, ShapedTextSlice, ShapedTextSlicer, TrailingWhiteSpace};
use hashlink::LruCache;
use icu_locale_core::subtags::Language;
use malloc_size_of::{MallocConditionalSizeOf, MallocSizeOf, MallocSizeOfOps};
use malloc_size_of_derive::MallocSizeOf;
pub use platform::font_list::fallback_font_families;
use rustc_hash::FxBuildHasher;
pub(crate) use shapers::*;
pub use system_font_service::SystemFontService;
pub use system_font_service_proxy::SystemFontServiceProxy;
use unicode_properties::{EmojiStatus, UnicodeEmoji, emoji};

/// A bounded `hashlink::LruCache` backed by `FxBuildHasher`, with
/// `MallocSizeOf` / `MallocConditionalSizeOf` implementations matching
/// `malloc_size_of`'s default-hasher `LruCache` and `HashMap` bounds.
pub(crate) struct FxLruCache<K, V>(LruCache<K, V, FxBuildHasher>);

impl<K: Eq + Hash, V> FxLruCache<K, V> {
    pub(crate) fn new(capacity: usize) -> Self {
        Self(LruCache::with_hasher(capacity, FxBuildHasher))
    }
}

impl<K, V> Deref for FxLruCache<K, V> {
    type Target = LruCache<K, V, FxBuildHasher>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<K, V> DerefMut for FxLruCache<K, V> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<K, V> MallocSizeOf for FxLruCache<K, V>
where
    K: Eq + Hash + MallocSizeOf,
    V: MallocSizeOf,
{
    fn size_of(&self, ops: &mut MallocSizeOfOps) -> usize {
        let pointer_size = size_of::<*const ()>();
        self.iter()
            .map(|(key, value)| {
                (3 * pointer_size) + size_of::<(K, V)>() + key.size_of(ops) + value.size_of(ops)
            })
            .sum()
    }
}

impl<K, V> MallocConditionalSizeOf for FxLruCache<K, V>
where
    K: Eq + Hash + MallocSizeOf,
    V: MallocConditionalSizeOf,
{
    fn conditional_size_of(&self, ops: &mut MallocSizeOfOps) -> usize {
        let pointer_size = size_of::<*const ()>();
        self.iter()
            .map(|(key, value)| {
                (3 * pointer_size) +
                    size_of::<(K, V)>() +
                    key.size_of(ops) +
                    value.conditional_size_of(ops)
            })
            .sum()
    }
}

/// Whether or not font fallback selection prefers the emoji or text representation
/// of a character. If `None` then either presentation is acceptable.
#[derive(Clone, Copy, Debug, Eq, Hash, MallocSizeOf, PartialEq)]
pub(crate) enum EmojiPresentationPreference {
    None,
    Text,
    Emoji,
}

#[derive(Clone, Debug)]
pub struct FallbackFontSelectionOptions {
    pub(crate) character: char,
    pub(crate) presentation_preference: EmojiPresentationPreference,
    pub(crate) language: Language,
}

impl Default for FallbackFontSelectionOptions {
    fn default() -> Self {
        Self {
            character: ' ',
            presentation_preference: EmojiPresentationPreference::None,
            language: Language::UNKNOWN,
        }
    }
}

impl FallbackFontSelectionOptions {
    pub fn new(character: char, next_character: Option<char>, language: Language) -> Self {
        let presentation_preference = match next_character {
            Some(next_character) if emoji::is_emoji_presentation_selector(next_character) => {
                EmojiPresentationPreference::Emoji
            },
            Some(next_character) if emoji::is_text_presentation_selector(next_character) => {
                EmojiPresentationPreference::Text
            },
            // We don't want to select emoji prsentation for any possible character that might be an emoji, because
            // that includes characters such as '0' that are also used outside of emoji clusters. Instead, only
            // select the emoji font for characters that explicitly have an emoji presentation (in the absence
            // of the emoji presentation selectors above).
            _ if matches!(
                character.emoji_status(),
                EmojiStatus::EmojiPresentation |
                    EmojiStatus::EmojiPresentationAndModifierBase |
                    EmojiStatus::EmojiPresentationAndEmojiComponent |
                    EmojiStatus::EmojiPresentationAndModifierAndEmojiComponent
            ) =>
            {
                EmojiPresentationPreference::Emoji
            },
            _ if character.is_emoji_char() => EmojiPresentationPreference::Text,
            _ => EmojiPresentationPreference::None,
        };
        Self {
            character,
            presentation_preference,
            language,
        }
    }
}

pub(crate) fn float_to_fixed(before: usize, f: f64) -> i32 {
    ((1i32 << before) as f64 * f) as i32
}

pub(crate) fn fixed_to_float(before: usize, f: i32) -> f64 {
    f as f64 * 1.0f64 / ((1i32 << before) as f64)
}
