//! Text helpers that are safe on any input.

use std::cell::Cell;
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

thread_local! {
    static IN_SDK_FORMATTING: Cell<usize> = const { Cell::new(0) };
}

/// True while the SDK is inside an internal `catch_unwind` (such as capture or formatting).
pub(crate) fn in_sdk_formatting() -> bool {
    IN_SDK_FORMATTING.try_with(Cell::get).unwrap_or(0) > 0
}

/// Run `f` while marking the current thread as inside an internal SDK `catch_unwind`,
/// so the global panic hook ignores panics that the SDK catches itself.
pub(crate) fn with_sdk_formatting<R>(f: impl FnOnce() -> R) -> R {
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = IN_SDK_FORMATTING.try_with(|depth| depth.set(depth.get().saturating_sub(1)));
        }
    }
    let _ = IN_SDK_FORMATTING.try_with(|depth| depth.set(depth.get() + 1));
    let _guard = Guard;
    f()
}

/// The `Display` text of `value`, or a placeholder when printing it panics.
pub(crate) fn display_text<T: Display + ?Sized>(value: &T) -> String {
    with_sdk_formatting(|| {
        panic::catch_unwind(AssertUnwindSafe(|| value.to_string()))
            .unwrap_or_else(|_| format!("<unprintable {}>", std::any::type_name::<T>()))
    })
}

/// The alternate (`{:#}`) text of `value` when it is `text`, then `: ` and
/// more: the form in which `anyhow::Error` and `eyre::Report` print their
/// causes. `None` for every other alternate form, such as the pretty-printed
/// `Debug` of a type whose `Display` forwards to it.
pub(crate) fn causes_text<T: Display + ?Sized>(value: &T, text: &str) -> Option<String> {
    let alternate =
        with_sdk_formatting(|| panic::catch_unwind(AssertUnwindSafe(|| format!("{value:#}"))))
            .ok()?;
    alternate
        .strip_prefix(text)
        .is_some_and(|more| more.starts_with(": "))
        .then_some(alternate)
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
    fn the_alternate_text_is_used_only_when_it_adds_causes() {
        struct Chain;
        impl Display for Chain {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(if f.alternate() { "a: b: c" } else { "a" })
            }
        }
        struct Pretty;
        impl Display for Pretty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(if f.alternate() { "a {\n}" } else { "a {}" })
            }
        }
        struct Panics;
        impl Display for Panics {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                assert!(!f.alternate(), "no alternate form");
                f.write_str("a")
            }
        }
        assert_eq!(causes_text(&Chain, "a").as_deref(), Some("a: b: c"));
        assert_eq!(causes_text(&Pretty, "a {}"), None);
        assert_eq!(causes_text("a: b", "a: b"), None);
        assert_eq!(causes_text(&7, "7"), None);
        assert_eq!(causes_text(&Panics, "a"), None);
    }

    #[test]
    fn truncate_counts_characters_not_bytes() {
        assert_eq!(truncate("h\u{e9}llo", 2), "h\u{e9}");
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(truncate("", 0), "");
    }
}
