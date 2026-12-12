//! Text helpers that are safe on any input.

use std::cell::Cell;
#[cfg(any(feature = "tracing", feature = "log"))]
use std::fmt::Write;
use std::fmt::{self, Debug, Display};
use std::ops::Deref;
use std::panic::{self, AssertUnwindSafe};

#[cfg(feature = "tracing")]
pub(crate) const MAX_LOG_FIELD_BYTES: usize = 8 * 1024;
#[cfg(any(feature = "tracing", feature = "log"))]
const TRUNCATION_SUFFIX: &str = "...";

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
    static IN_SDK: Cell<usize> = const { Cell::new(0) };
}

/// True while the SDK is inside an internal `catch_unwind` (such as capture or formatting).
pub(crate) fn in_sdk_formatting() -> bool {
    IN_SDK_FORMATTING.try_with(Cell::get).unwrap_or(0) > 0
}

/// True while the current thread is inside the SDK's capture or ingest path.
#[cfg(any(feature = "tracing", feature = "log"))]
pub(crate) fn in_sdk() -> bool {
    IN_SDK.try_with(Cell::get).unwrap_or(0) > 0
}

/// Run `f` while marking the current thread as inside SDK code so logging
/// integrations ignore SDK and transport logs emitted on this thread.
pub(crate) fn with_in_sdk<R>(f: impl FnOnce() -> R) -> R {
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = IN_SDK.try_with(|depth| depth.set(depth.get().saturating_sub(1)));
        }
    }
    let _ = IN_SDK.try_with(|depth| depth.set(depth.get() + 1));
    let _guard = Guard;
    f()
}

/// True when `target` belongs to this crate (`monitorio` or `monitorio::*`,
/// plus legacy `cronitor` / `cronitor::*`) or to its HTTP client (`ureq`,
/// `ureq::*`), whose debug lines hold the request URL, and a ping URL holds
/// the API key or the ingest key.
#[cfg(any(feature = "tracing", feature = "log"))]
pub(crate) fn is_sdk_target(target: &str) -> bool {
    ["monitorio", "cronitor", "ureq"].iter().any(|name| {
        target
            .strip_prefix(name)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
    })
}

/// Run `f` while marking the current thread as inside internal SDK formatting,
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

/// `text` cut to at most `max_bytes` UTF-8 bytes, appending `...` when truncated.
#[cfg(feature = "tracing")]
pub(crate) fn truncate_bytes_with_ellipsis(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let body_limit = max_bytes.saturating_sub(TRUNCATION_SUFFIX.len());
    let mut end = body_limit.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + TRUNCATION_SUFFIX.len());
    out.push_str(&text[..end]);
    out.push_str(TRUNCATION_SUFFIX);
    out
}

/// Format `args` into at most `max_bytes` UTF-8 bytes, appending `...` when truncated.
#[cfg(any(feature = "tracing", feature = "log"))]
fn format_bounded(args: fmt::Arguments<'_>, max_bytes: usize) -> String {
    struct Bounded {
        buf: String,
        max_bytes: usize,
        truncated: bool,
    }

    impl Write for Bounded {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            if self.truncated {
                return Ok(());
            }
            let remaining = self.max_bytes.saturating_sub(self.buf.len());
            if text.len() > remaining {
                let mut end = remaining;
                while end > 0 && !text.is_char_boundary(end) {
                    end -= 1;
                }
                self.buf.push_str(&text[..end]);
                self.truncated = true;
                return Ok(());
            }
            self.buf.push_str(text);
            Ok(())
        }
    }

    let mut writer = Bounded {
        buf: String::new(),
        max_bytes,
        truncated: false,
    };
    let _ = writer.write_fmt(args);
    if writer.truncated {
        let body_limit = max_bytes.saturating_sub(TRUNCATION_SUFFIX.len());
        let mut end = body_limit.min(writer.buf.len());
        while end > 0 && !writer.buf.is_char_boundary(end) {
            end -= 1;
        }
        writer.buf.truncate(end);
        writer.buf.push_str(TRUNCATION_SUFFIX);
    }
    writer.buf
}

/// Bounded `Display` formatting that catches panics.
#[cfg(any(feature = "tracing", feature = "log"))]
pub(crate) fn display_text_bounded<T: Display + ?Sized>(value: &T, max_bytes: usize) -> String {
    with_sdk_formatting(|| {
        panic::catch_unwind(AssertUnwindSafe(|| {
            format_bounded(format_args!("{value}"), max_bytes)
        }))
        .unwrap_or_else(|_| format!("<unprintable {}>", std::any::type_name::<T>()))
    })
}

/// Bounded `Debug` formatting that catches panics.
#[cfg(feature = "tracing")]
pub(crate) fn debug_text_bounded<T: Debug + ?Sized>(value: &T, max_bytes: usize) -> String {
    with_sdk_formatting(|| {
        panic::catch_unwind(AssertUnwindSafe(|| {
            format_bounded(format_args!("{value:?}"), max_bytes)
        }))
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

    #[cfg(feature = "tracing")]
    #[test]
    fn bounded_truncation_respects_utf8_boundaries() {
        assert_eq!(truncate_bytes_with_ellipsis("hello", 5), "hello");
        assert_eq!(truncate_bytes_with_ellipsis("hello!", 5), "he...");
        // "é" is 2 bytes: body_limit = 6 - 3 = 3 -> backs up to 2 bytes ("é") + "..."
        assert_eq!(
            truncate_bytes_with_ellipsis("\u{e9}\u{e9}\u{e9}\u{e9}", 6),
            "\u{e9}..."
        );
    }

    #[cfg(any(feature = "tracing", feature = "log"))]
    #[test]
    fn format_bounded_respects_utf8_boundaries() {
        assert_eq!(
            format_bounded(format_args!("{}", "\u{e9}".repeat(10)), 6),
            "\u{e9}..."
        );
        assert_eq!(format_bounded(format_args!("exact"), 5), "exact");

        struct UnwrapWrites;
        impl Display for UnwrapWrites {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                for _ in 0..4 {
                    f.write_str("abcd").unwrap();
                }
                Ok(())
            }
        }
        assert_eq!(
            format_bounded(format_args!("{UnwrapWrites}"), 8),
            "abcda..."
        );

        struct PanickingDisplay;
        impl Display for PanickingDisplay {
            fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
                panic!("display boom");
            }
        }
        assert!(display_text_bounded(&PanickingDisplay, 16).starts_with("<unprintable "));
    }

    #[cfg(any(feature = "tracing", feature = "log"))]
    #[test]
    fn sdk_target_matches_crate_only() {
        assert!(is_sdk_target("monitorio"));
        assert!(is_sdk_target("monitorio::ingest"));
        assert!(!is_sdk_target("monitorio_worker"));
        assert!(!is_sdk_target("monitorio_worker::jobs"));
        assert!(!is_sdk_target("monitorioapp"));
        assert!(is_sdk_target("cronitor"));
        assert!(is_sdk_target("cronitor::ingest"));
        assert!(!is_sdk_target("cronitor_worker"));
        assert!(!is_sdk_target("cronitor_worker::jobs"));
        assert!(!is_sdk_target("cronitorapp"));
        assert!(is_sdk_target("ureq"));
        assert!(is_sdk_target("ureq::unit"));
        assert!(!is_sdk_target("ureqapp"));
    }
}
