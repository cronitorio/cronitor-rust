//! Stack frames read from the text form of `std::backtrace::Backtrace`.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::collections::HashMap;
use std::fs;

use serde_json::{json, Map, Value};

use crate::util::truncate;

const MAX_FRAMES: usize = 100;
const CONTEXT_LINES: usize = 5;
const MAX_LINE_LENGTH: usize = 1000;
/// Source files larger than this are not read for context lines.
const MAX_SOURCE_BYTES: u64 = 2 * 1024 * 1024;

/// Functions that carry a panic from `panic!` to the panic hook.
const PANIC_MACHINERY: [&str; 8] = [
    "rust_begin_unwind",
    "__rust_end_short_backtrace",
    "core::panicking::",
    "std::panic::panic_any",
    "std::panicking::begin_panic",
    "std::panicking::panic_handler",
    "std::panicking::panic_with_hook",
    "std::panicking::rust_panic_with_hook",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct RawFrame {
    function: String,
    file: Option<String>,
    line: Option<u64>,
}

/// The frames of `backtrace` as event JSON, oldest call first, without this
/// crate's own frames. With `panic`, the frames between the panic and the
/// panic hook are left out too.
pub(crate) fn frames(backtrace: &Backtrace, panic: bool) -> Vec<Value> {
    if backtrace.status() != BacktraceStatus::Captured {
        return Vec::new();
    }
    let mut sources = HashMap::new();
    select(parse(&backtrace.to_string()), panic)
        .iter()
        .map(|frame| frame_json(frame, &mut sources))
        .collect()
}

/// The frames of an `anyhow::Error` backtrace as event JSON, oldest call
/// first, dropping `anyhow`, `std::backtrace`, and `?`/`From` conversion
/// frames on top so the user site that created or contexted the error is first.
#[cfg(feature = "anyhow")]
pub(crate) fn anyhow_frames(backtrace: &Backtrace) -> Vec<Value> {
    if backtrace.status() != BacktraceStatus::Captured {
        return Vec::new();
    }
    let mut sources = HashMap::new();
    select_anyhow(parse(&backtrace.to_string()))
        .iter()
        .map(|frame| frame_json(frame, &mut sources))
        .collect()
}

/// The frames of a `tracing` event capture as event JSON, oldest call first,
/// dropping `cronitor`, `tracing`, `tracing_core`, and `tracing_subscriber`
/// frames on top so the function that emitted the event is first.
#[cfg(feature = "tracing")]
pub(crate) fn tracing_frames(backtrace: &Backtrace) -> Vec<Value> {
    if backtrace.status() != BacktraceStatus::Captured {
        return Vec::new();
    }
    let mut sources = HashMap::new();
    select_tracing(parse(&backtrace.to_string()))
        .iter()
        .map(|frame| frame_json(frame, &mut sources))
        .collect()
}

/// Parse the frames `Backtrace` prints, newest call first:
///
/// ```text
///    4: myapp::jobs::run
///              at ./src/jobs.rs:12:5
/// ```
///
/// An inlined function has no index, and a frame without debug information
/// has no `at` line.
fn parse(text: &str) -> Vec<RawFrame> {
    let mut frames: Vec<RawFrame> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(location) = line.strip_prefix("at ") {
            if let Some(frame) = frames.last_mut().filter(|f| f.file.is_none()) {
                let (file, line) = split_location(location);
                frame.file = Some(file.to_string());
                frame.line = line;
            }
            continue;
        }
        let name = match line.split_once(": ") {
            Some((index, name))
                if !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()) =>
            {
                name
            }
            _ => line,
        };
        if !name.is_empty() {
            frames.push(RawFrame {
                function: strip_hash(name).to_string(),
                file: None,
                line: None,
            });
        }
    }
    frames
}

/// Split `path:line:column` or `path:line`.
fn split_location(location: &str) -> (&str, Option<u64>) {
    match split_number(location) {
        Some((rest, last)) => match split_number(rest) {
            Some((path, line)) => (path, Some(line)),
            None => (rest, Some(last)),
        },
        None => (location, None),
    }
}

fn split_number(text: &str) -> Option<(&str, u64)> {
    let (rest, digits) = text.rsplit_once(':')?;
    Some((rest, digits.parse().ok()?))
}

/// Remove the `::h0123456789abcdef` suffix of a legacy mangled symbol.
fn strip_hash(name: &str) -> &str {
    match name.rsplit_once("::h") {
        Some((rest, hash)) if hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()) => {
            rest
        }
        _ => name,
    }
}

fn is_sdk_frame(function: &str) -> bool {
    function.starts_with("cronitor::") || function.starts_with("<cronitor::")
}

/// The frames to send, oldest call first. Very deep stacks keep both ends.
fn select(mut frames: Vec<RawFrame>, panic: bool) -> Vec<RawFrame> {
    if panic {
        let machinery = |frame: &RawFrame| {
            PANIC_MACHINERY
                .iter()
                .any(|name| frame.function.starts_with(name) || frame.function.ends_with(name))
        };
        if let Some(last) = frames.iter().rposition(machinery) {
            frames.drain(..=last);
        }
    }
    // The newest frames of a capture are this crate's, with standard library
    // frames such as `catch_unwind::<cronitor::..>` and `__rust_try` between them.
    let mut own = None;
    for (index, frame) in frames.iter().enumerate() {
        let app = in_app(&frame.function, frame.file.as_deref());
        if is_sdk_frame(&frame.function) || (!app && frame.function.contains("cronitor::")) {
            own = Some(index);
        } else if app {
            break;
        }
    }
    if let Some(last) = own {
        frames.drain(..=last);
    }
    frames.retain(|frame| !is_sdk_frame(&frame.function) && frame.function != "<unknown>");
    frames.reverse();
    if frames.len() > MAX_FRAMES {
        let half = MAX_FRAMES / 2;
        frames.drain(half..frames.len() - half);
    }
    frames
}

fn is_anyhow_frame(function: &str) -> bool {
    let Some(rest) = function.strip_prefix('<') else {
        return function.starts_with("anyhow::");
    };
    let bytes = rest.as_bytes();
    let mut depth = 1usize;
    let mut as_start = None;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'<' => depth += 1,
            b'>' if i == 0 || bytes[i - 1] != b'-' => {
                depth -= 1;
                if depth == 0 {
                    let owner = match as_start {
                        Some(start) => &rest[start..i],
                        None => &rest[..i],
                    };
                    return owner.starts_with("anyhow::");
                }
            }
            b' ' if depth == 1 && as_start.is_none() && rest[i..].starts_with(" as ") => {
                as_start = Some(i + 4);
                i += 4;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

#[cfg(feature = "anyhow")]
fn is_anyhow_machinery(function: &str) -> bool {
    let path = function.trim_start_matches('<');
    is_anyhow_frame(function)
        || path.starts_with("std::backtrace::")
        || path.starts_with("std::sys::backtrace::")
        || path.starts_with("std::sys_common::backtrace::")
        || path.starts_with("std::backtrace_rs::")
        || function.contains("core::ops::try_trait::")
        || function.contains(" as core::convert::From<")
        || function.contains(" as core::convert::Into<")
        || path.starts_with("core::convert::From::")
        || path.starts_with("core::convert::Into::")
}

#[cfg(feature = "anyhow")]
fn select_anyhow(mut frames: Vec<RawFrame>) -> Vec<RawFrame> {
    let mut skip = None;
    for (index, frame) in frames.iter().enumerate() {
        let app = in_app(&frame.function, frame.file.as_deref());
        if is_sdk_frame(&frame.function)
            || is_anyhow_frame(&frame.function)
            || (!app && is_anyhow_machinery(&frame.function))
        {
            skip = Some(index);
        } else if app {
            break;
        }
    }
    if let Some(last) = skip {
        frames.drain(..=last);
    }
    frames.retain(|frame| !is_sdk_frame(&frame.function) && frame.function != "<unknown>");
    frames.reverse();
    if frames.len() > MAX_FRAMES {
        let half = MAX_FRAMES / 2;
        frames.drain(half..frames.len() - half);
    }
    frames
}

#[cfg(feature = "tracing")]
fn is_tracing_frame(function: &str) -> bool {
    let path = function
        .trim_start_matches(['<', '&'])
        .trim_start_matches("dyn ")
        .trim_start_matches("mut ");
    path.starts_with("tracing::")
        || path.starts_with("tracing_core::")
        || path.starts_with("tracing_subscriber::")
}

#[cfg(feature = "tracing")]
fn is_tracing_machinery(function: &str) -> bool {
    is_tracing_frame(function)
        || function.contains("tracing::")
        || function.contains("tracing_core::")
        || function.contains("tracing_subscriber::")
        || function.contains("cronitor::")
}

#[cfg(feature = "tracing")]
fn select_tracing(mut frames: Vec<RawFrame>) -> Vec<RawFrame> {
    let mut skip = None;
    for (index, frame) in frames.iter().enumerate() {
        let app = in_app(&frame.function, frame.file.as_deref());
        if is_sdk_frame(&frame.function)
            || is_tracing_frame(&frame.function)
            || (!app && is_tracing_machinery(&frame.function))
        {
            skip = Some(index);
        } else if app {
            break;
        }
    }
    if let Some(last) = skip {
        frames.drain(..=last);
    }
    frames.retain(|frame| !is_sdk_frame(&frame.function) && frame.function != "<unknown>");
    frames.reverse();
    if frames.len() > MAX_FRAMES {
        let half = MAX_FRAMES / 2;
        frames.drain(half..frames.len() - half);
    }
    frames
}

/// False for the standard library, for crates from the cargo registry and
/// for symbols that are not Rust paths, such as the C `main`.
fn in_app(function: &str, file: Option<&str>) -> bool {
    if let Some(file) = file {
        let file = file.replace('\\', "/");
        let library = [
            "/rustc/",
            "/.cargo/registry/",
            "/.cargo/git/",
            "/cargo/registry/",
            "/cargo/git/",
            "/registry/src/index.crates.io-",
            "/rustlib/src/rust/",
        ];
        if library.iter().any(|part| file.contains(part)) {
            return false;
        }
    }
    if is_anyhow_frame(function) {
        return false;
    }
    let path = function
        .trim_start_matches(['<', '&'])
        .trim_start_matches("dyn ")
        .trim_start_matches("mut ");
    let std_path = ["std::", "core::", "alloc::", "__rustc::"];
    function.contains("::")
        && !std_path.iter().any(|prefix| path.starts_with(prefix))
        && !function.contains(" as core::ops::function::")
}

/// A short form of a source path: the part after the toolchain or registry
/// directory, or the path itself.
fn short_filename(path: &str) -> &str {
    if let Some(rest) = path.strip_prefix("/rustc/") {
        return rest.split_once('/').map_or(path, |(_, library)| library);
    }
    for marker in [
        "/.cargo/registry/src/",
        "\\.cargo\\registry\\src\\",
        "/cargo/registry/src/",
        "\\cargo\\registry\\src\\",
    ] {
        if let Some((_, rest)) = path.split_once(marker) {
            return rest
                .split_once(['/', '\\'])
                .map_or(rest, |(_, krate)| krate);
        }
    }
    path
}

fn frame_json(frame: &RawFrame, sources: &mut HashMap<String, Option<Vec<String>>>) -> Value {
    let mut out = Map::new();
    out.insert(
        "function".into(),
        json!(truncate(&frame.function, MAX_LINE_LENGTH)),
    );
    out.insert(
        "in_app".into(),
        json!(in_app(&frame.function, frame.file.as_deref())),
    );
    let Some(file) = frame.file.as_deref() else {
        return Value::Object(out);
    };
    let path = file.strip_prefix("./").unwrap_or(file);
    out.insert(
        "filename".into(),
        json!(truncate(short_filename(path), MAX_LINE_LENGTH)),
    );
    out.insert("abs_path".into(), json!(truncate(path, MAX_LINE_LENGTH)));
    let Some(line) = frame.line else {
        return Value::Object(out);
    };
    out.insert("lineno".into(), json!(line));
    let lines = sources
        .entry(file.to_string())
        .or_insert_with(|| read_source(file));
    if let Some((before, at, after)) = lines.as_deref().and_then(|l| context(l, line)) {
        out.insert("pre_context".into(), json!(before));
        out.insert("context_line".into(), json!(at));
        out.insert("post_context".into(), json!(after));
    }
    Value::Object(out)
}

fn read_source(path: &str) -> Option<Vec<String>> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SOURCE_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    Some(
        String::from_utf8_lossy(&bytes)
            .lines()
            .map(str::to_string)
            .collect(),
    )
}

/// The line numbered `line` (from 1) and up to five lines on each side.
fn context<'a>(lines: &'a [String], line: u64) -> Option<(Vec<&'a str>, &'a str, Vec<&'a str>)> {
    let index = usize::try_from(line).ok()?.checked_sub(1)?;
    let at = lines.get(index)?;
    let clean = |text: &'a String| truncate(text, MAX_LINE_LENGTH);
    let start = index.saturating_sub(CONTEXT_LINES);
    let end = lines.len().min(index + 1 + CONTEXT_LINES);
    Some((
        lines[start..index].iter().map(clean).collect(),
        clean(at),
        lines[index + 1..end].iter().map(clean).collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PANIC: &str = "\
   0: cronitor::job::record_panic
             at /home/dev/.cargo/registry/src/index.crates.io-6f17d22bba15001f/cronitor-sdk-2.1.0/src/job.rs:10:5
   1: <alloc::boxed::Box<dyn for<'a, 'b> core::ops::function::Fn<(&'a std::panic::PanicHookInfo<'b>,), Output = ()> + core::marker::Sync + core::marker::Send> as core::ops::function::Fn<(&std::panic::PanicHookInfo,)>>::call
             at /rustc/2d8144b7880597b6e6d3dfd63a9a9efae3f533d3/library/alloc/src/boxed.rs:2289:9
   2: std::panicking::panic_with_hook
             at /rustc/2d8144b7880597b6e6d3dfd63a9a9efae3f533d3/library/std/src/panicking.rs:833:13
   3: std::sys::backtrace::__rust_end_short_backtrace::<std::panicking::panic_handler::{closure#0}, !>
   4: __rustc::rust_begin_unwind
   5: core::panicking::panic_fmt
             at /rustc/2d8144b7880597b6e6d3dfd63a9a9efae3f533d3/library/core/src/panicking.rs:80:14
   6: core::option::unwrap_failed
             at /rustc/2d8144b7880597b6e6d3dfd63a9a9efae3f533d3/library/core/src/option.rs:2248:5
   7: myapp::jobs::import::{{closure}}::h0123456789abcdef
             at ./src/jobs.rs:12:5
      myapp::jobs::parse
             at C:\\work\\myapp\\src\\parse.rs:7
   8: serde_json::de::from_str
             at /home/dev/.cargo/registry/src/index.crates.io-6f17d22bba15001f/serde_json-1.0.140/src/de.rs:2612:5
   9: std::panicking::catch_unwind::do_call::<myapp::main::{closure#0}, ()>
             at /rustc/2d8144b7880597b6e6d3dfd63a9a9efae3f533d3/library/std/src/panicking.rs:581:40
  10: <cronitor::client::Client>::job_with::<(), alloc::string::String, myapp::main::{closure#0}>
             at /home/dev/.cargo/registry/src/index.crates.io-6f17d22bba15001f/cronitor-sdk-2.1.0/src/job.rs:99:23
  11: myapp::main
  12: <unknown>
  13: main
  14: __libc_start_call_main
             at ./csu/../sysdeps/nptl/libc_start_call_main.h:58:16
";

    #[test]
    fn parses_functions_files_and_lines() {
        let frames = parse(PANIC);
        assert_eq!(frames.len(), 16);
        assert_eq!(
            frames[7],
            RawFrame {
                function: "myapp::jobs::import::{{closure}}".into(),
                file: Some("./src/jobs.rs".into()),
                line: Some(12),
            }
        );
        assert_eq!(
            frames[8],
            RawFrame {
                function: "myapp::jobs::parse".into(),
                file: Some("C:\\work\\myapp\\src\\parse.rs".into()),
                line: Some(7),
            }
        );
        assert_eq!(
            frames[12],
            RawFrame {
                function: "myapp::main".into(),
                file: None,
                line: None
            }
        );
    }

    #[test]
    fn a_panic_stack_starts_at_the_panic_and_has_no_sdk_frames() {
        let functions: Vec<String> = select(parse(PANIC), true)
            .into_iter()
            .map(|f| f.function)
            .collect();
        assert_eq!(
            functions,
            [
                "__libc_start_call_main",
                "main",
                "myapp::main",
                "std::panicking::catch_unwind::do_call::<myapp::main::{closure#0}, ()>",
                "serde_json::de::from_str",
                "myapp::jobs::parse",
                "myapp::jobs::import::{{closure}}",
                "core::option::unwrap_failed",
            ]
        );
    }

    #[test]
    fn frames_of_this_crate_are_left_out_wherever_they_are() {
        let frames = select(parse(PANIC), false);
        assert_eq!(frames.len(), 13);
        assert_eq!(frames.last().unwrap().function, parse(PANIC)[1].function);
    }

    #[test]
    fn a_capture_stack_starts_at_the_caller() {
        let text = "\
   0: <cronitor::client::Client>::send_error::<myapp::Failed>
   1: <cronitor::client::Client>::capture_error::<myapp::Failed>::{closure#0}
   2: <core::panic::unwind_safe::AssertUnwindSafe<<cronitor::client::Client>::capture_error<myapp::Failed>::{closure#0}> as core::ops::function::FnOnce<()>>::call_once
   3: __rust_try
   4: std::panic::catch_unwind::<core::panic::unwind_safe::AssertUnwindSafe<<cronitor::client::Client>::capture_error<myapp::Failed>::{closure#0}>, core::option::Option<alloc::string::String>>
   5: cronitor::capture::guarded
   6: <cronitor::client::Client>::capture_error::<myapp::Failed>
   7: myapp::report::<cronitor::client::Client>
   8: <cronitor::client::Client>::job_with::<(), myapp::Failed, myapp::main::{closure#0}>
   9: myapp::main
";
        let functions: Vec<String> = select(parse(text), false)
            .into_iter()
            .map(|f| f.function)
            .collect();
        assert_eq!(
            functions,
            ["myapp::main", "myapp::report::<cronitor::client::Client>"]
        );
    }

    #[test]
    fn a_very_deep_stack_keeps_both_ends() {
        let deep: Vec<RawFrame> = (0..250)
            .map(|i| RawFrame {
                function: format!("myapp::f{i}"),
                file: None,
                line: None,
            })
            .collect();
        let kept = select(deep, false);
        assert_eq!(kept.len(), 100);
        assert_eq!(kept[0].function, "myapp::f249");
        assert_eq!(kept[49].function, "myapp::f200");
        assert_eq!(kept[50].function, "myapp::f49");
        assert_eq!(kept[99].function, "myapp::f0");
    }

    #[test]
    fn in_app_is_false_for_std_registry_crates_and_c_symbols() {
        let registry = "/home/dev/.cargo/registry/src/index.crates.io-6f17d22bba15001f/serde_json-1.0.140/src/de.rs";
        let rustc = "/rustc/2d8144b7880597b6e6d3dfd63a9a9efae3f533d3/library/core/src/option.rs";
        assert!(in_app("myapp::jobs::run", Some("./src/jobs.rs")));
        assert!(in_app("myapp::jobs::run", None));
        assert!(in_app(
            "<myapp::Job as core::fmt::Display>::fmt",
            Some("src/job.rs")
        ));
        assert!(!in_app("serde_json::de::from_str", Some(registry)));
        assert!(!in_app(
            "anyhow::error::<impl anyhow::Error>::msg",
            Some("/usr/local/cargo/registry/src/index.crates.io-6f17d22bba15001f/anyhow-1.0.105/src/error.rs")
        ));
        assert!(!in_app("anyhow::error::<impl anyhow::Error>::msg", None));
        assert!(!in_app(
            "<E as anyhow::context::ext::StdError>::ext_context",
            None
        ));
        assert!(!in_app(
            "<E as anyhow::context::ext::StdError>::ext_context",
            Some("/build/vendor/anyhow-1.0.105/src/context.rs")
        ));
        assert!(in_app(
            "<anyhow::Error as myapp::Report>::report",
            Some("src/report.rs")
        ));
        assert!(in_app("<anyhow::Error as myapp::Report>::report", None));
        assert!(!in_app(
            "dep::f",
            Some("/usr/local/cargo/git/checkouts/dep-123/src/lib.rs")
        ));
        assert!(!in_app("core::option::unwrap_failed", Some(rustc)));
        assert!(!in_app("<core::option::Option<u8>>::unwrap", None));
        assert!(!in_app(
            "<&dyn core::ops::function::Fn<()> as core::ops::function::FnOnce<()>>::call_once",
            None
        ));
        assert!(!in_app(
            "<fn() as core::ops::function::FnOnce<()>>::call_once",
            None
        ));
        assert!(!in_app("std::rt::lang_start::<()>", None));
        assert!(!in_app("main", None));
        assert!(!in_app(
            "__libc_start_call_main",
            Some("./csu/../sysdeps/nptl/libc_start_call_main.h")
        ));
    }

    #[test]
    fn frame_json_has_short_filenames_and_omits_what_is_unknown() {
        let mut sources = HashMap::new();
        let frames = parse(PANIC);
        assert_eq!(
            frame_json(&frames[9], &mut sources),
            json!({
                "function": "serde_json::de::from_str",
                "filename": "serde_json-1.0.140/src/de.rs",
                "abs_path": "/home/dev/.cargo/registry/src/index.crates.io-6f17d22bba15001f/serde_json-1.0.140/src/de.rs",
                "lineno": 2612,
                "in_app": false,
            })
        );
        assert_eq!(
            frame_json(&frames[6], &mut sources)["filename"],
            "library/core/src/option.rs"
        );
        assert_eq!(
            frame_json(&frames[12], &mut sources),
            json!({"function": "myapp::main", "in_app": true})
        );
    }

    #[test]
    fn context_lines_are_cut_at_the_file_ends_and_at_1000_characters() {
        let lines: Vec<String> = (1..=8)
            .map(|n| {
                if n == 2 {
                    "x".repeat(3000)
                } else {
                    format!("line {n}")
                }
            })
            .collect();
        let (before, at, after) = context(&lines, 2).unwrap();
        assert_eq!(before, ["line 1"]);
        assert_eq!(at.len(), 1000);
        assert_eq!(after, ["line 3", "line 4", "line 5", "line 6", "line 7"]);
        assert_eq!(context(&lines, 8).unwrap().2, Vec::<&str>::new());
        assert!(context(&lines, 0).is_none());
        assert!(context(&lines, 9).is_none());
    }

    #[cfg(feature = "anyhow")]
    #[test]
    fn select_anyhow_trims_backtrace_and_anyhow_frames_without_debuginfo() {
        let text = "\
   0: <std::backtrace::Backtrace>::create
   1: anyhow::error::<impl core::convert::From<E> for anyhow::Error>::from
   2: <E as anyhow::context::ext::StdError>::ext_context
   3: <anyhow::Error as myapp::Report>::report
   4: myapp::load_orders
   5: myapp::main
";
        let functions: Vec<String> = select_anyhow(parse(text))
            .into_iter()
            .map(|f| f.function)
            .collect();
        assert_eq!(
            functions,
            [
                "myapp::main",
                "myapp::load_orders",
                "<anyhow::Error as myapp::Report>::report",
            ]
        );
    }
}
