//! Text helpers that are safe on any input.

use std::cell::Cell;
#[cfg(feature = "tracing")]
use std::fmt::Debug;
use std::fmt::Display;
#[cfg(any(feature = "tracing", feature = "log"))]
use std::fmt::{self, Write};
use std::panic::{self, AssertUnwindSafe};

#[cfg(feature = "tracing")]
pub(crate) const MAX_LOG_FIELD_BYTES: usize = 8 * 1024;
#[cfg(any(feature = "tracing", feature = "log"))]
const TRUNCATION_SUFFIX: &str = "...";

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

/// True when `target` belongs to this crate (`cronitor` or `cronitor::*`).
#[cfg(any(feature = "tracing", feature = "log"))]
pub(crate) fn is_sdk_target(target: &str) -> bool {
    target == "cronitor" || target.starts_with("cronitor::")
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
        assert!(is_sdk_target("cronitor"));
        assert!(is_sdk_target("cronitor::ingest"));
        assert!(!is_sdk_target("cronitor_worker"));
        assert!(!is_sdk_target("cronitor_worker::jobs"));
        assert!(!is_sdk_target("cronitorapp"));
    }
}
