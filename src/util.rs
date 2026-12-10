//! Text helpers that are safe on any input.

use std::cell::Cell;
use std::fmt::Display;
use std::panic::{self, AssertUnwindSafe};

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
