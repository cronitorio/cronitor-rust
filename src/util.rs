//! Text helpers that are safe on any input.

use std::fmt::{self, Debug, Display};
use std::ops::Deref;
use std::panic::{self, AssertUnwindSafe};

/// An API key or an ingest key. Its `Debug` form does not print it, so the
/// derived `Debug` of a type that holds one is safe to log.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Secret(String);

impl Secret {
    pub(crate) fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }
}

impl Deref for Secret {
    type Target = str;

    fn deref(&self) -> &str {
        &self.0
    }
}

impl Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Debug::fmt("[redacted]", f)
    }
}

/// The `Display` text of `value`, or a placeholder when printing it panics.
pub(crate) fn display_text<T: Display + ?Sized>(value: &T) -> String {
    panic::catch_unwind(AssertUnwindSafe(|| value.to_string()))
        .unwrap_or_else(|_| format!("<unprintable {}>", std::any::type_name::<T>()))
}

/// `text` cut to at most `max` characters.
pub(crate) fn truncate(text: &str, max: usize) -> &str {
    match text.char_indices().nth(max) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_counts_characters_not_bytes() {
        assert_eq!(truncate("h\u{e9}llo", 2), "h\u{e9}");
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(truncate("", 0), "");
    }
}
