//! Stack frames read from the text form of `std::backtrace::Backtrace`.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::collections::HashMap;
use std::fs;

use serde_json::{json, Map, Value};

use crate::util::truncate;

const MAX_FRAMES: usize = 100;
const CONTEXT_LINES: usize = 5;
const MAX_LINE_LENGTH: usize = 1000;
const MAX_MODULE_LENGTH: usize = 255;
/// Source files larger than this are not read for context lines.
const MAX_SOURCE_BYTES: u64 = 2 * 1024 * 1024;

/// Functions that carry a panic from `panic!` to the panic hook.
const PANIC_MACHINERY: [&str; 7] = [
    "rust_begin_unwind",
    "__rust_end_short_backtrace",
    "core::panicking::",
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
    let cwd = std::env::current_dir().ok();
    let cwd = cwd.as_deref().and_then(|dir| dir.to_str());
    let mut sources = HashMap::new();
    select(parse(&backtrace.to_string()), panic)
        .iter()
        .map(|frame| frame_json(frame, cwd, &mut sources))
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
                function: name.to_string(),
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
            let function = strip_hash(&frame.function);
            PANIC_MACHINERY
                .iter()
                .any(|name| function.starts_with(name) || function.ends_with(name))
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

/// False for the standard library, for crates from the cargo registry and
/// for symbols that are not Rust paths, such as the C `main`.
fn in_app(function: &str, file: Option<&str>) -> bool {
    if let Some(file) = file {
        let file = file.replace('\\', "/");
        let library = [
            "/rustc/",
            "/.cargo/registry/",
            "/.cargo/git/",
            "/rustlib/src/rust/",
        ];
        if library.iter().any(|part| file.contains(part)) {
            return false;
        }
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

/// The absolute form of a source path as `Backtrace` prints it: a file under
/// the working directory `cwd` is printed as `./src/main.rs`. Other relative
/// paths, such as those of the C library, lose only a leading `./`.
fn absolute_path(path: &str, cwd: Option<&str>) -> String {
    for (prefix, separator) in [("./", '/'), (".\\", '\\')] {
        let Some(rest) = path.strip_prefix(prefix) else {
            continue;
        };
        return match cwd.filter(|_| rest.ends_with(".rs")) {
            Some(cwd) => format!("{}{separator}{rest}", cwd.trim_end_matches(['/', '\\'])),
            None => rest.to_string(),
        };
    }
    path.to_string()
}

/// Directories that hold the source files of a cargo package.
const SOURCE_DIRECTORIES: [&str; 4] = ["src", "tests", "examples", "benches"];

/// A short form of a source path that is the same wherever the code was
/// built and wherever the process runs: `library/core/src/option.rs` for the
/// toolchain, `serde_json-1.0.140/src/de.rs` for a crate of the cargo
/// registry, and for other Rust files the part from the last `src`, `tests`,
/// `examples` or `benches` directory on, such as `src/jobs/import.rs`.
fn short_filename(path: &str) -> String {
    let path = path.replace('\\', "/");
    let after_first = |rest: &str| rest.split_once('/').map(|(_, tail)| tail.to_string());
    if let Some(library) = path.strip_prefix("/rustc/").and_then(after_first) {
        return library;
    }
    if let Some((_, library)) = path.split_once("/lib/rustlib/src/rust/") {
        return library.to_string();
    }
    if let Some((_, rest)) = path.split_once("/registry/src/") {
        if let Some(krate) = after_first(rest) {
            return krate;
        }
    }
    if let Some((_, checkout)) = path.split_once("/git/checkouts/") {
        return checkout.to_string();
    }
    if !path.ends_with(".rs") {
        return path;
    }
    let segments: Vec<&str> = path.split('/').collect();
    let file = segments.len() - 1;
    let start = segments[..file]
        .iter()
        .rposition(|segment| SOURCE_DIRECTORIES.contains(segment))
        .unwrap_or(file);
    segments[start..].join("/")
}

/// A function name that is the same for every compiler version and does not
/// change with edits elsewhere in the code. Cronitor hashes it into the
/// group of an error.
///
/// - `::h0123456789abcdef` is removed, and so are generic arguments;
/// - `{closure#3}` and the `{{closure}}` of legacy symbol names are both
///   `{closure}`;
/// - a method is `myapp::Worker::run`, which current compilers print as
///   `<myapp::Worker>::run` and legacy symbol names as
///   `myapp::jobs::<impl myapp::Worker>::run`.
fn normalize(raw: &str) -> String {
    let name = unnumbered(&without_generics(strip_hash(raw)));
    let Some(open) = name.find('<') else {
        return name;
    };
    let close = open + closing_bracket(&name[open..]);
    let inner = &name[open + 1..close];
    let (owner, legacy) = match inner.strip_prefix("impl ") {
        Some(owner) => (owner, true),
        None => (inner, false),
    };
    let rest = name.get(close + 1..).unwrap_or_default();
    if (open == 0 || legacy) && rest.starts_with("::") && owner.split("::").all(is_name) {
        return format!("{owner}{rest}");
    }
    name
}

/// `name` with `{closure#3}` and `{{closure}}` written as `{closure}`.
fn unnumbered(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut rest = name;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let label = rest[open..].trim_start_matches('{');
        let Some(close) = label.find('}') else {
            rest = &rest[open..];
            break;
        };
        out.push('{');
        out.push_str(label[..close].split('#').next().unwrap_or_default());
        out.push('}');
        rest = label[close..].trim_start_matches('}');
    }
    out.push_str(rest);
    out
}

/// True for one segment of a path, such as `myapp` or `Worker`.
fn is_name(segment: &str) -> bool {
    !segment.is_empty() && segment.chars().all(|c| c.is_alphanumeric() || c == '_')
}

/// `name` without generic arguments: `a::f::<T>` and `f<T>` become `a::f`
/// and `f`. The types of `<T as Trait>::f` and `<T>::f` stay, without their
/// own arguments.
fn without_generics(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut rest = name;
    while let Some(open) = rest.find('<') {
        let (before, bracketed) = rest.split_at(open);
        out.push_str(before);
        let close = closing_bracket(bracketed);
        let inner = &bracketed[1..close];
        if opens_a_type(&out, inner) {
            out.push('<');
            out.push_str(&without_generics(inner));
            out.push('>');
        } else if out.ends_with("::") {
            out.truncate(out.len() - 2);
        }
        rest = bracketed.get(close + 1..).unwrap_or_default();
    }
    out.push_str(rest);
    out
}

/// The index of the `>` that closes the `<` at the start of `text`, or the
/// length of `text` when it is cut off. The `>` of `->` closes nothing.
fn closing_bracket(text: &str) -> usize {
    let mut depth = 0usize;
    let mut previous = b' ';
    for (index, byte) in text.bytes().enumerate() {
        match byte {
            b'<' => depth += 1,
            b'>' if previous != b'-' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return index;
                }
            }
            _ => {}
        }
        previous = byte;
    }
    text.len()
}

/// True when a `<` after `before` opens a type, as in `<T as Trait>::f` and
/// in the `a::<impl T>::f` of legacy symbol names, not generic arguments.
fn opens_a_type(before: &str, inner: &str) -> bool {
    match before.chars().next_back() {
        None => true,
        Some(':') => inner.starts_with("impl "),
        Some(c) => !(c.is_alphanumeric() || c == '_' || c == '}'),
    }
}

/// The module path of a normalized function name: `myapp::jobs` for
/// `myapp::jobs::run`, and for `<myapp::jobs::Worker as myapp::Task>::step`
/// the path of the type, or of the trait when the type has none. `None` for
/// a name that is not a Rust path, such as the C `main`.
fn module_of(name: &str) -> Option<String> {
    let (path, implemented) = match name.find('<') {
        Some(open) => (&name[..open], &name[open..]),
        None => (name, ""),
    };
    if implemented.is_empty() {
        return parent(path);
    }
    let inner = &implemented[1..closing_bracket(implemented)];
    let inner = inner.strip_prefix("impl ").unwrap_or(inner);
    let (first, second) = match inner.split_once(" as ").or(inner.split_once(" for ")) {
        Some((first, second)) => (first, Some(second)),
        None => (inner, None),
    };
    let named = |path: &str| {
        let path = path.trim_start_matches(['&', '*']);
        Some(format!(
            "{}::",
            parent(path.strip_prefix("dyn ").unwrap_or(path))?
        ))
    };
    let module = named(first)
        .or_else(|| second.and_then(named))
        .unwrap_or_else(|| path.to_string());
    let module = module.trim_end_matches("::");
    (!module.is_empty()).then(|| module.to_string())
}

/// `a::b` for the path `a::b::c`, and for `a::b::c::{closure#0}`.
fn parent(path: &str) -> Option<String> {
    let mut segments: Vec<&str> = path.split("::").collect();
    while segments.last().is_some_and(|last| last.starts_with('{')) {
        segments.pop();
    }
    segments.pop()?;
    (!segments.is_empty() && segments.iter().all(|segment| is_name(segment)))
        .then(|| segments.join("::"))
}

fn frame_json(
    frame: &RawFrame,
    cwd: Option<&str>,
    sources: &mut HashMap<String, Option<Vec<String>>>,
) -> Value {
    let mut out = Map::new();
    let function = normalize(&frame.function);
    out.insert(
        "function".into(),
        json!(truncate(&function, MAX_LINE_LENGTH)),
    );
    if function != frame.function {
        out.insert(
            "raw_function".into(),
            json!(truncate(&frame.function, MAX_LINE_LENGTH)),
        );
    }
    // Cronitor groups by `module` when a frame has one, and by `filename` otherwise.
    if let Some(module) = module_of(&function) {
        out.insert("module".into(), json!(truncate(&module, MAX_MODULE_LENGTH)));
    }
    out.insert(
        "in_app".into(),
        json!(in_app(&frame.function, frame.file.as_deref())),
    );
    let Some(file) = frame.file.as_deref() else {
        return Value::Object(out);
    };
    let path = absolute_path(file, cwd);
    out.insert(
        "filename".into(),
        json!(truncate(&short_filename(&path), MAX_LINE_LENGTH)),
    );
    out.insert("abs_path".into(), json!(truncate(&path, MAX_LINE_LENGTH)));
    let Some(line) = frame.line else {
        return Value::Object(out);
    };
    out.insert("lineno".into(), json!(line));
    let lines = sources
        .entry(path.clone())
        .or_insert_with(|| read_source(&path));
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
                function: "myapp::jobs::import::{{closure}}::h0123456789abcdef".into(),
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
                "myapp::jobs::import::{{closure}}::h0123456789abcdef",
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
            frame_json(&frames[9], None, &mut sources),
            json!({
                "function": "serde_json::de::from_str",
                "module": "serde_json::de",
                "filename": "serde_json-1.0.140/src/de.rs",
                "abs_path": "/home/dev/.cargo/registry/src/index.crates.io-6f17d22bba15001f/serde_json-1.0.140/src/de.rs",
                "lineno": 2612,
                "in_app": false,
            })
        );
        assert_eq!(
            frame_json(&frames[6], None, &mut sources)["filename"],
            "library/core/src/option.rs"
        );
        assert_eq!(
            frame_json(&frames[12], None, &mut sources),
            json!({"function": "myapp::main", "module": "myapp", "in_app": true})
        );
        assert_eq!(
            frame_json(&frames[14], None, &mut sources),
            json!({"function": "main", "in_app": false})
        );
    }

    #[test]
    fn frame_json_has_the_raw_function_when_it_differs() {
        let mut sources = HashMap::new();
        let frame = |function: &str| RawFrame {
            function: function.into(),
            file: None,
            line: None,
        };
        assert_eq!(
            frame_json(&frame("myapp::main::{closure#3}"), None, &mut sources),
            json!({
                "function": "myapp::main::{closure}",
                "raw_function": "myapp::main::{closure#3}",
                "module": "myapp",
                "in_app": true,
            })
        );
        assert_eq!(
            frame_json(&frame("myapp::main::{{closure}}"), None, &mut sources)["function"],
            "myapp::main::{closure}"
        );
        let plain = frame_json(&frame("myapp::main"), None, &mut sources);
        assert!(plain.get("raw_function").is_none(), "{plain}");
    }

    #[test]
    fn function_names_do_not_depend_on_the_compiler_or_on_closure_numbers() {
        for (raw, function) in [
            // the same closure as Rust 1.75 and as current compilers name it
            ("myapp::main::{{closure}}", "myapp::main::{closure}"),
            ("myapp::main::{closure#0}", "myapp::main::{closure}"),
            ("myapp::main::{closure#1}::{closure#0}", "myapp::main::{closure}::{closure}"),
            (
                "myapp::jobs::import::{{closure}}::h0123456789abcdef",
                "myapp::jobs::import::{closure}",
            ),
            // the same method, likewise
            ("myapp::jobs::Worker::run::{{closure}}", "myapp::jobs::Worker::run::{closure}"),
            ("<myapp::jobs::Worker>::run::{closure#0}", "myapp::jobs::Worker::run::{closure}"),
            (
                "cronitor::job::<impl cronitor::client::Client>::job_with",
                "cronitor::client::Client::job_with",
            ),
            (
                "<cronitor::client::Client>::job_with::<u32, alloc::string::String, myapp::main::{closure#1}>",
                "cronitor::client::Client::job_with",
            ),
            (
                "<myapp::jobs::Worker as myapp::jobs::Task>::step",
                "<myapp::jobs::Worker as myapp::jobs::Task>::step",
            ),
            (
                "<alloc::vec::Vec<T,A> as core::ops::index::Index<I>>::index",
                "<alloc::vec::Vec as core::ops::index::Index>::index",
            ),
            (
                "<alloc::vec::Vec<u32> as core::ops::index::Index<usize>>::index",
                "<alloc::vec::Vec as core::ops::index::Index>::index",
            ),
            // generic arguments
            ("myapp::report::<cronitor::client::Client>", "myapp::report"),
            ("std::rt::lang_start::<()>::{closure#0}", "std::rt::lang_start::{closure}"),
            (
                "std::panicking::catch_unwind::do_call::<myapp::main::{closure#0}, ()>",
                "std::panicking::catch_unwind::do_call",
            ),
            (
                "<fn() -> core::result::Result<u32, alloc::string::String> as core::ops::function::FnOnce<()>>::call_once",
                "<fn() -> core::result::Result as core::ops::function::FnOnce>::call_once",
            ),
            (
                "<&dyn core::ops::function::Fn<(), Output = i32> + core::marker::Sync as core::ops::function::FnOnce<()>>::call_once",
                "<&dyn core::ops::function::Fn + core::marker::Sync as core::ops::function::FnOnce>::call_once",
            ),
            (
                "core::slice::index::<impl core::ops::index::Index<I> for [T]>::index",
                "core::slice::index::<impl core::ops::index::Index for [T]>::index",
            ),
            ("<[u8]>::len", "<[u8]>::len"),
            (
                "core::ops::function::FnOnce::call_once{{vtable.shim}}",
                "core::ops::function::FnOnce::call_once{vtable.shim}",
            ),
            // the short names of a build with line tables only
            (
                "job<u32, alloc::string::String, fn() -> core::result::Result<u32, alloc::string::String>>",
                "job",
            ),
            ("{closure#0}<myapp::ImportError>", "{closure}"),
            (
                "guarded<cronitor::capture::{impl#5}::capture_error::{closure_env#0}<myapp::ImportError>>",
                "guarded",
            ),
            ("myapp::jobs::run", "myapp::jobs::run"),
            ("main", "main"),
            ("<unknown>", "<unknown>"),
            ("myapp::cut_off::<alloc::vec::Vec<u8", "myapp::cut_off"),
            ("", ""),
        ] {
            assert_eq!(normalize(raw), function, "{raw}");
        }
    }

    #[test]
    fn the_module_is_the_path_of_the_function_or_of_its_type() {
        for (function, module) in [
            ("myapp::jobs::run", Some("myapp::jobs")),
            ("myapp::main", Some("myapp")),
            ("myapp::main::{closure#1}::{closure#0}", Some("myapp")),
            ("myapp::jobs::import::{{closure}}", Some("myapp::jobs")),
            ("myapp::report::<cronitor::client::Client>", Some("myapp")),
            ("std::rt::lang_start::<()>::{closure#0}", Some("std::rt")),
            ("<myapp::jobs::Worker as myapp::Task>::step", Some("myapp::jobs")),
            ("<myapp::jobs::Worker>::run::{closure#0}", Some("myapp::jobs::Worker")),
            ("myapp::jobs::Worker::run::{{closure}}", Some("myapp::jobs::Worker")),
            (
                "cronitor::job::<impl cronitor::client::Client>::job_with",
                Some("cronitor::client::Client"),
            ),
            (
                "<alloc::vec::Vec<u32> as core::ops::index::Index<usize>>::index",
                Some("alloc::vec"),
            ),
            (
                "<usize as core::slice::index::SliceIndex<[u32]>>::index",
                Some("core::slice::index"),
            ),
            (
                "<fn() -> core::result::Result<u32, alloc::string::String> as core::ops::function::FnOnce<()>>::call_once",
                Some("core::ops::function"),
            ),
            (
                "<&dyn core::ops::function::Fn<(), Output = i32> + core::marker::Sync as core::ops::function::FnOnce<()>>::call_once",
                Some("core::ops::function"),
            ),
            (
                "core::slice::index::<impl core::ops::index::Index<I> for [T]>::index",
                Some("core::ops::index"),
            ),
            ("__rustc::rust_begin_unwind", Some("__rustc")),
            ("main", None),
            ("__libc_start_call_main", None),
            ("{closure#0}", None),
            ("capture_error<myapp::ImportError>", None),
            (
                "job<u32, alloc::string::String, fn() -> core::result::Result<u32, alloc::string::String>>",
                None,
            ),
            ("<unknown>", None),
            ("", None),
        ] {
            let module_of = module_of(&normalize(function));
            assert_eq!(module_of.as_deref(), module, "{function}");
        }
    }

    #[test]
    fn a_filename_is_the_same_from_every_working_directory_and_build_directory() {
        // the same file as `Backtrace` prints it from the crate root, from
        // its parent directory and from elsewhere
        for (printed, cwd) in [
            ("./src/jobs/import.rs", "/home/dev/myapp"),
            ("./myapp/src/jobs/import.rs", "/home/dev"),
            ("/home/dev/myapp/src/jobs/import.rs", "/"),
        ] {
            let path = absolute_path(printed, Some(cwd));
            assert_eq!(path, "/home/dev/myapp/src/jobs/import.rs");
            assert_eq!(short_filename(&path), "src/jobs/import.rs");
        }
        assert_eq!(absolute_path("./src/main.rs", Some("/")), "/src/main.rs");
        assert_eq!(
            absolute_path(".\\src\\main.rs", Some("C:\\work\\myapp")),
            "C:\\work\\myapp\\src\\main.rs"
        );
        assert_eq!(absolute_path("./src/main.rs", None), "src/main.rs");
        let libc = absolute_path("./csu/../csu/libc-start.c", Some("/home/dev/myapp"));
        assert_eq!(libc, "csu/../csu/libc-start.c");
        assert_eq!(short_filename(&libc), "csu/../csu/libc-start.c");

        for (path, filename) in [
            ("/build/1f3a/myapp/src/main.rs", "src/main.rs"),
            ("C:\\work\\myapp\\src\\parse.rs", "src/parse.rs"),
            ("/home/dev/ws/crates/worker/tests/it/run.rs", "tests/it/run.rs"),
            ("/home/dev/myapp/build.rs", "build.rs"),
            (
                "/rustc/2d8144b7880597b6e6d3dfd63a9a9efae3f533d3/library/core/src/option.rs",
                "library/core/src/option.rs",
            ),
            (
                "/home/dev/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/lib/rustlib/src/rust/library/std/src/rt.rs",
                "library/std/src/rt.rs",
            ),
            (
                "/usr/local/cargo/registry/src/index.crates.io-6f17d22bba15001f/tokio-1.54.1/src/runtime/task/core.rs",
                "tokio-1.54.1/src/runtime/task/core.rs",
            ),
            (
                "C:\\Users\\dev\\.cargo\\registry\\src\\index.crates.io-6f17d22bba15001f\\serde_json-1.0.140\\src\\de.rs",
                "serde_json-1.0.140/src/de.rs",
            ),
            (
                "/home/dev/.cargo/git/checkouts/mylib-0a1b2c3d4e5f6a7b/9f8e7d6/src/lib.rs",
                "mylib-0a1b2c3d4e5f6a7b/9f8e7d6/src/lib.rs",
            ),
        ] {
            assert_eq!(short_filename(path), filename, "{path}");
        }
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
}
