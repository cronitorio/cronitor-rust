//! Stack frames read from the text form of `std::backtrace::Backtrace`.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::collections::HashMap;
use std::fs;

use serde_json::{json, Map, Value};

use crate::util::truncate;
use crate::Config;

const MAX_FRAMES: usize = 100;
const CONTEXT_LINES: usize = 5;
const MAX_LINE_LENGTH: usize = 1000;
const MAX_MODULE_LENGTH: usize = 255;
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

/// Crates whose frames are not the application's when nothing else says so:
/// the standard library and common runtime, framework and utility crates.
const LIBRARY_CRATES: [&str; 35] = [
    "std",
    "core",
    "alloc",
    "proc_macro",
    "test",
    "__rustc",
    "backtrace",
    "rustc_demangle",
    "tokio",
    "futures",
    "async_std",
    "async_task",
    "async_executor",
    "async_io",
    "smol",
    "mio",
    "hyper",
    "h2",
    "tower",
    "axum",
    "actix",
    "rayon",
    "crossbeam",
    "tonic",
    "warp",
    "rocket",
    "reqwest",
    "tracing",
    "log",
    "anyhow",
    "eyre",
    "thiserror",
    "serde",
    "parking_lot",
    "once_cell",
];

/// The [`LIBRARY_CRATES`] that are families: `tokio_util`, `futures_core`,
/// `actix_web` and so on are libraries too.
const LIBRARY_CRATE_FAMILIES: [&str; 11] = [
    "tokio",
    "futures",
    "hyper",
    "tower",
    "axum",
    "actix",
    "rayon",
    "crossbeam",
    "tracing",
    "serde",
    "parking_lot",
];

/// One frame as `Backtrace` prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RawFrame {
    function: String,
    file: Option<String>,
    line: Option<u64>,
}

/// What decides whether a frame is the application's ("in-app"), a
/// library's or this crate's own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Rules {
    include: Vec<String>,
    exclude: Vec<String>,
    /// The directory of this crate's source files, with `/` separators.
    sdk_sources: String,
    cwd: Option<String>,
}

impl Rules {
    /// The rules of `config` for a process in the current working directory.
    pub(crate) fn new(config: &Config) -> Self {
        let prefixes = |list: &[String]| -> Vec<String> {
            list.iter()
                .map(|prefix| prefix.trim().trim_end_matches("::").replace('-', "_"))
                .filter(|prefix| !prefix.is_empty())
                .collect()
        };
        let cwd = std::env::current_dir().ok();
        Self {
            include: prefixes(config.in_app_include()),
            exclude: prefixes(config.in_app_exclude()),
            sdk_sources: concat!(env!("CARGO_MANIFEST_DIR"), "/src/").replace('\\', "/"),
            cwd: cwd.and_then(|dir| dir.to_str().map(str::to_string)),
        }
    }

    /// True for a frame of this crate, by its name or by its file. Inlined
    /// functions of an optimized build have short names such as
    /// `capture_error<myapp::Failed>`, so the name alone is not enough.
    fn is_sdk(&self, raw: &str, path: Option<&str>) -> bool {
        if raw.starts_with("monitorio::")
            || raw.starts_with("<monitorio::")
            || raw.starts_with("cronitor::")
            || raw.starts_with("<cronitor::")
        {
            return true;
        }
        let Some(path) = path else {
            return false;
        };
        let path = path.replace('\\', "/");
        path.starts_with(&self.sdk_sources) || in_sdk_package(&path)
    }

    /// True when `in_app_include` names the whole crate that the source file
    /// `path` belongs to. A build with `debug = "line-tables-only"` names
    /// its functions `run`, not `mylib::jobs::run`, so there the file is all
    /// that tells the crate.
    fn includes_package(&self, path: Option<&str>) -> bool {
        path.and_then(package_of)
            .is_some_and(|package| self.include.contains(&package))
    }

    /// True for a frame of the application. `function` is a normalized name.
    ///
    /// `in_app_include` wins, then `in_app_exclude`. A file of the toolchain,
    /// of the cargo registry or of a git dependency is a library. After that
    /// the crate decides: the standard library and the crates of
    /// [`LIBRARY_CRATES`] are libraries, other crates are the application.
    /// An `impl` of a trait for a type is in the crate of one of the two,
    /// so `<anyhow::Error as myapp::Report>::report` is the application's.
    /// A name without a path is the application's when it has a Rust source
    /// file: the inlined functions of a build with line tables only are
    /// named `run`, not `myapp::jobs::run`.
    fn in_app(&self, function: &str, path: Option<&str>) -> bool {
        if listed(&self.include, function) || self.includes_package(path) {
            return true;
        }
        if listed(&self.exclude, function) || path.is_some_and(is_library_path) {
            return false;
        }
        let crates = crates_of(function);
        if crates.is_empty() {
            return path.is_some_and(|path| path.ends_with(".rs"));
        }
        crates.iter().any(|krate| !is_library_crate(krate))
    }
}

/// True when `function` is in one of the module paths `prefixes`.
fn listed(prefixes: &[String], function: &str) -> bool {
    let path = function.trim_start_matches(['<', '&']);
    let path = path.strip_prefix("dyn ").unwrap_or(path);
    prefixes.iter().any(|prefix| {
        path.strip_prefix(prefix.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
    })
}

/// The crates that the normalized name `function` belongs to: the crate of
/// its module path, and for `<Type as Trait>::f` the crates of the type and
/// of the trait. A type without a path, such as `T` or `fn()`, names none.
fn crates_of(function: &str) -> Vec<String> {
    let krate = |path: &str| {
        let path = path.trim_start_matches(['&', '*']);
        let path = path.strip_prefix("dyn ").unwrap_or(path);
        let (first, rest) = path.split_once("::")?;
        (is_name(first) && !rest.is_empty()).then(|| first.to_string())
    };
    let implemented = function
        .strip_prefix('<')
        .map(|rest| &rest[..closing_bracket(function) - 1])
        .and_then(|inner| inner.split_once(" as "));
    match implemented {
        Some((owner, implemented)) => [owner, implemented].into_iter().filter_map(krate).collect(),
        None => module_of(function)
            .and_then(|module| module.split("::").next().map(str::to_string))
            .into_iter()
            .collect(),
    }
}

fn is_library_crate(krate: &str) -> bool {
    LIBRARY_CRATES.contains(&krate)
        || LIBRARY_CRATE_FAMILIES.iter().any(|family| {
            krate
                .strip_prefix(family)
                .is_some_and(|rest| rest.starts_with('_'))
        })
}

/// True for a source file of the toolchain, of the cargo registry or of a
/// git dependency.
fn is_library_path(path: &str) -> bool {
    let path = path.replace('\\', "/");
    path.starts_with("/rustc/")
        || path.contains("/rustlib/src/rust/")
        || cargo_directory(&path, "/registry/src/").is_some()
        || cargo_directory(&path, "/git/checkouts/").is_some()
}

/// Split `path` after the directory that cargo names with a 16 digit hash:
/// `index.crates.io-6f17d22bba15001f` under `registry/src/` and
/// `mylib-0a1b2c3d4e5f6a7b` under `git/checkouts/`. Gives that directory
/// and the path inside it.
fn cargo_directory<'a>(path: &'a str, parent: &str) -> Option<(&'a str, &'a str)> {
    let (_, rest) = path.split_once(parent)?;
    let (directory, inside) = rest.split_once('/')?;
    let (_, hash) = directory.rsplit_once('-')?;
    (hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some((directory, inside))
}

/// The crate name of a source file in the cargo registry
/// (`.../my-lib-1.0.0/src/lib.rs` is `my_lib`) or the repository name of a
/// git dependency.
fn package_of(path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    if let Some((_, inside)) = cargo_directory(&path, "/registry/src/") {
        let (directory, _) = inside.split_once('/')?;
        let version = directory.match_indices('-').find(|(at, _)| {
            let mut numbers = directory[at + 1..].splitn(3, '.');
            let number = |part: Option<&str>| {
                part.is_some_and(|part| {
                    !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())
                })
            };
            number(numbers.next()) && number(numbers.next()) && numbers.next().is_some()
        })?;
        return Some(directory[..version.0].replace('-', "_"));
    }
    let (directory, _) = cargo_directory(&path, "/git/checkouts/")?;
    let (name, _) = directory.rsplit_once('-')?;
    Some(name.replace('-', "_"))
}

/// True for a file under `monitorio-<version>/src/` or
/// `cronitor-sdk-<version>/src/`, where the cargo registry unpacks this crate,
/// or under `monitorio/src/` or `cronitor-sdk/src/`.
fn in_sdk_package(path: &str) -> bool {
    ["/monitorio", "/cronitor-sdk"].iter().any(|pkg| {
        path.match_indices(pkg).any(|(at, name)| {
            let rest = &path[at + name.len()..];
            let (suffix, inside) = rest.split_once('/').unwrap_or((rest, ""));
            let version = suffix
                .strip_prefix('-')
                .is_some_and(|version| version.starts_with(|c: char| c.is_ascii_digit()));
            (suffix.is_empty() || version) && inside.starts_with("src/")
        })
    })
}

/// One frame with what the event says about it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Frame {
    /// The function as `Backtrace` prints it.
    raw: String,
    /// The normalized function name.
    function: String,
    /// The absolute path of the source file.
    path: Option<String>,
    line: Option<u64>,
    sdk: bool,
    in_app: bool,
}

impl Frame {
    fn new(raw: RawFrame, rules: &Rules) -> Self {
        let function = normalize(&raw.function);
        let path = raw
            .file
            .as_deref()
            .map(|file| absolute_path(file, rules.cwd.as_deref()));
        let sdk = rules.is_sdk(&raw.function, path.as_deref());
        let in_app = !sdk && rules.in_app(&function, path.as_deref());
        Self {
            raw: raw.function,
            function,
            path,
            line: raw.line,
            sdk,
            in_app,
        }
    }
}

/// A stack as it was recorded where an error was captured or a panic
/// began, not yet turned into frames.
///
/// Recording a stack walks it and no more. Naming its functions makes the
/// process read its own debug information, which takes 100 ms and more the
/// first time, and the source files are read for the context lines. That
/// work is [`Recorded::frames`], for the thread that sends the event.
#[derive(Debug)]
pub(crate) struct Recorded {
    stack: Stack,
    kind: Kind,
    rules: Rules,
}

/// A recorded stack, or the text of one that could not be kept.
#[derive(Debug)]
enum Stack {
    Walked(Backtrace),
    #[cfg_attr(not(feature = "anyhow"), allow(dead_code))]
    Printed(String),
}

/// Where a stack was recorded, which decides the frames on top of it that
/// are not the application's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// In a capture method of this crate: its own frames are on top.
    Capture,
    /// In the panic hook: the frames from `panic!` to the hook are on top.
    Panic,
    /// Where an `anyhow::Error` was made: the frames of `anyhow`, of
    /// `std::backtrace` and of the `?` conversion are on top.
    #[cfg_attr(not(feature = "anyhow"), allow(dead_code))]
    Anyhow,
    /// In the `tracing` layer: the frames of `tracing`, `tracing_core`,
    /// `tracing_subscriber`, `tracing_log` and of this crate are on top.
    #[cfg_attr(not(feature = "tracing"), allow(dead_code))]
    Tracing,
}

impl Recorded {
    /// The stack of the caller.
    pub(crate) fn here(rules: Rules) -> Self {
        Self {
            stack: Stack::Walked(Backtrace::force_capture()),
            kind: Kind::Capture,
            rules,
        }
    }

    /// A stack that a panic hook recorded.
    pub(crate) fn of_panic(backtrace: Backtrace, rules: Rules) -> Self {
        Self {
            stack: Stack::Walked(backtrace),
            kind: Kind::Panic,
            rules,
        }
    }

    /// The stack of the code that emitted a `tracing` event.
    #[cfg(feature = "tracing")]
    pub(crate) fn of_tracing(rules: Rules) -> Self {
        Self {
            stack: Stack::Walked(Backtrace::force_capture()),
            kind: Kind::Tracing,
            rules,
        }
    }

    /// The stack that an `anyhow::Error` recorded where it was made, or
    /// `None` when it recorded none.
    ///
    /// The error owns its backtrace and is only borrowed here, so the text
    /// of the backtrace is printed by the caller: its function names are
    /// looked up on this thread. Parsing it, deciding the in-app frames and
    /// reading the source lines is still left to [`Recorded::frames`].
    #[cfg(feature = "anyhow")]
    pub(crate) fn of_anyhow(backtrace: &Backtrace, rules: Rules) -> Option<Self> {
        (backtrace.status() == BacktraceStatus::Captured).then(|| Self {
            stack: Stack::Printed(backtrace.to_string()),
            kind: Kind::Anyhow,
            rules,
        })
    }

    /// The frames as event JSON, oldest call first, without this crate's
    /// own frames. For a panic the frames between the panic and the panic
    /// hook are left out too, and for an `anyhow` error the frames that
    /// made the error. Empty when no frame is the application's.
    pub(crate) fn frames(&self) -> Vec<Value> {
        match &self.stack {
            Stack::Walked(backtrace) if backtrace.status() != BacktraceStatus::Captured => {
                Vec::new()
            }
            Stack::Walked(backtrace) => frames_json(&backtrace.to_string(), self.kind, &self.rules),
            Stack::Printed(text) => frames_json(text, self.kind, &self.rules),
        }
    }
}

/// The event JSON for the text of a `Backtrace`.
fn frames_json(text: &str, kind: Kind, rules: &Rules) -> Vec<Value> {
    let frames = select(resolve(text, rules), kind);
    // A stack with no frame of the application (a stripped binary, or a job
    // the compiler folded into the SDK) says where the runtime was, not where
    // the error is. Without it the server groups by type and message.
    if !frames.iter().any(|frame| frame.in_app) {
        return Vec::new();
    }
    let mut sources = HashMap::new();
    frames
        .iter()
        .map(|frame| frame_json(frame, &mut sources))
        .collect()
}

/// The frames of the text of a `Backtrace`, newest call first.
fn resolve(text: &str, rules: &Rules) -> Vec<Frame> {
    parse(text)
        .into_iter()
        .map(|raw| Frame::new(raw, rules))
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

/// True for a frame of the `anyhow` crate, by its name or by its file: a
/// build with line tables only names `ext_context`, not
/// `<E as anyhow::context::ext::StdError>::ext_context`.
fn is_anyhow(frame: &Frame) -> bool {
    let named = match frame.raw.strip_prefix('<') {
        // `<Type as Trait>::f` is in the crate of the trait
        Some(rest) => {
            let inner = &rest[..closing_bracket(&frame.raw) - 1];
            let implemented = inner.split_once(" as ").map_or(inner, |(_, name)| name);
            implemented.starts_with("anyhow::")
        }
        None => frame.raw.starts_with("anyhow::"),
    };
    named || frame.path.as_deref().and_then(package_of).as_deref() == Some("anyhow")
}

/// True for a frame of the `tracing` crates, by its name or by its file: a
/// build with line tables only names `event`, not `tracing_core::event`.
fn is_tracing(frame: &Frame) -> bool {
    const CRATES: [&str; 4] = [
        "tracing",
        "tracing_core",
        "tracing_subscriber",
        "tracing_log",
    ];
    let path = frame
        .raw
        .trim_start_matches(['<', '&'])
        .trim_start_matches("dyn ")
        .trim_start_matches("mut ");
    let named = CRATES.iter().any(|krate| {
        path.strip_prefix(krate)
            .is_some_and(|rest| rest.starts_with("::"))
    });
    let package = frame.path.as_deref().and_then(package_of);
    named
        || package
            .as_deref()
            .is_some_and(|package| CRATES.contains(&package.replace('-', "_").as_str()))
}

/// True for a frame between the code that made an `anyhow::Error` and
/// `anyhow` itself: `std::backtrace`, and the conversion that `?` and
/// `.into()` call.
fn is_error_plumbing(frame: &Frame) -> bool {
    let raw = frame.raw.as_str();
    let path = raw.trim_start_matches('<');
    path.starts_with("std::backtrace::")
        || path.starts_with("std::sys::backtrace::")
        || path.starts_with("std::sys_common::backtrace::")
        || path.starts_with("std::backtrace_rs::")
        || raw.contains("core::ops::try_trait::")
        || raw.contains(" as core::convert::From<")
        || raw.contains(" as core::convert::Into<")
        || path.starts_with("core::convert::From::")
        || path.starts_with("core::convert::Into::")
}

/// The frames to send, oldest call first. Very deep stacks keep both ends.
fn select(mut frames: Vec<Frame>, kind: Kind) -> Vec<Frame> {
    if kind == Kind::Panic {
        let machinery = |frame: &Frame| {
            let function = strip_hash(&frame.raw);
            PANIC_MACHINERY
                .iter()
                .any(|name| function.starts_with(name) || function.ends_with(name))
        };
        if let Some(last) = frames.iter().rposition(machinery) {
            frames.drain(..=last);
        }
    }
    // The newest frames of a capture are this crate's, with standard library
    // frames such as `catch_unwind::<monitorio::..>` and `__rust_try` between them.
    // The newest frames of an `anyhow` backtrace are those that made the error.
    // The newest frames of a `tracing` event are the dispatch of `tracing`
    // to the layer; generic frames of other crates between them name
    // `tracing` in their type parameters.
    let made_the_error = |frame: &Frame| match kind {
        Kind::Anyhow => is_anyhow(frame) || (!frame.in_app && is_error_plumbing(frame)),
        Kind::Tracing => is_tracing(frame) || (!frame.in_app && frame.raw.contains("tracing")),
        _ => false,
    };
    let mut own = None;
    for (index, frame) in frames.iter().enumerate() {
        if frame.sdk
            || (!frame.in_app
                && (frame.raw.contains("monitorio::") || frame.raw.contains("cronitor::")))
            || made_the_error(frame)
        {
            own = Some(index);
        } else if frame.in_app {
            break;
        }
    }
    if let Some(last) = own {
        frames.drain(..=last);
    }
    frames.retain(|frame| !frame.sdk && frame.raw != "<unknown>");
    frames.reverse();
    if frames.len() > MAX_FRAMES {
        let half = MAX_FRAMES / 2;
        frames.drain(half..frames.len() - half);
    }
    frames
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
    if let Some((_, library)) = path.split_once("/rustlib/src/rust/") {
        return library.to_string();
    }
    if let Some((_, krate)) = cargo_directory(&path, "/registry/src/") {
        return krate.to_string();
    }
    if let Some((checkout, inside)) = cargo_directory(&path, "/git/checkouts/") {
        return format!("{checkout}/{inside}");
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
/// change with edits elsewhere in the code. Monitor.io hashes it into the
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

fn frame_json(frame: &Frame, sources: &mut HashMap<String, Option<Vec<String>>>) -> Value {
    let mut out = Map::new();
    out.insert(
        "function".into(),
        json!(truncate(&frame.function, MAX_LINE_LENGTH)),
    );
    if frame.function != frame.raw {
        out.insert(
            "raw_function".into(),
            json!(truncate(&frame.raw, MAX_LINE_LENGTH)),
        );
    }
    // Monitor.io groups by `module` when a frame has one, and by `filename` otherwise.
    if let Some(module) = module_of(&frame.function) {
        out.insert("module".into(), json!(truncate(&module, MAX_MODULE_LENGTH)));
    }
    out.insert("in_app".into(), json!(frame.in_app));
    let Some(path) = frame.path.as_deref() else {
        return Value::Object(out);
    };
    out.insert(
        "filename".into(),
        json!(truncate(&short_filename(path), MAX_LINE_LENGTH)),
    );
    out.insert("abs_path".into(), json!(truncate(path, MAX_LINE_LENGTH)));
    let Some(line) = frame.line else {
        return Value::Object(out);
    };
    out.insert("lineno".into(), json!(line));
    let lines = sources
        .entry(path.to_string())
        .or_insert_with(|| read_source(path));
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
   0: monitorio::job::record_panic
             at /home/dev/.cargo/registry/src/index.crates.io-6f17d22bba15001f/monitorio-3.2.0/src/job.rs:10:5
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
  10: <monitorio::client::Client>::job_with::<(), alloc::string::String, myapp::main::{closure#0}>
             at /home/dev/.cargo/registry/src/index.crates.io-6f17d22bba15001f/monitorio-3.2.0/src/job.rs:99:23
  11: myapp::main
  12: <unknown>
  13: main
  14: __libc_start_call_main
             at ./csu/../sysdeps/nptl/libc_start_call_main.h:58:16
";

    /// Rules for an application that runs in /home/dev/probeapp, with this
    /// crate at /home/dev/monitorio-rust when it is not in the registry.
    fn rules() -> Rules {
        Rules {
            include: Vec::new(),
            exclude: Vec::new(),
            sdk_sources: "/home/dev/monitorio-rust/src/".into(),
            cwd: Some("/home/dev/probeapp".into()),
        }
    }

    fn raw(function: &str, file: Option<&str>) -> RawFrame {
        RawFrame {
            function: function.into(),
            file: file.map(str::to_string),
            line: None,
        }
    }

    fn kind(panic: bool) -> Kind {
        match panic {
            true => Kind::Panic,
            false => Kind::Capture,
        }
    }

    fn frame(function: &str, file: Option<&str>) -> Frame {
        Frame::new(raw(function, file), &rules())
    }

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
        let functions: Vec<String> = select(resolve(PANIC, &rules()), Kind::Panic)
            .into_iter()
            .map(|f| f.raw)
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
        let frames = select(resolve(PANIC, &rules()), Kind::Capture);
        assert_eq!(frames.len(), 13);
        assert_eq!(frames.last().unwrap().raw, parse(PANIC)[1].function);
    }

    #[test]
    fn a_capture_stack_starts_at_the_caller() {
        let text = "\
   0: <monitorio::client::Client>::send_error::<myapp::Failed>
   1: <monitorio::client::Client>::capture_error::<myapp::Failed>::{closure#0}
   2: <core::panic::unwind_safe::AssertUnwindSafe<<monitorio::client::Client>::capture_error<myapp::Failed>::{closure#0}> as core::ops::function::FnOnce<()>>::call_once
   3: __rust_try
   4: std::panic::catch_unwind::<core::panic::unwind_safe::AssertUnwindSafe<<monitorio::client::Client>::capture_error<myapp::Failed>::{closure#0}>, core::option::Option<alloc::string::String>>
   5: monitorio::capture::guarded
   6: <monitorio::client::Client>::capture_error::<myapp::Failed>
   7: myapp::report::<monitorio::client::Client>
   8: <monitorio::client::Client>::job_with::<(), myapp::Failed, myapp::main::{closure#0}>
   9: myapp::main
";
        let functions: Vec<String> = select(resolve(text, &rules()), Kind::Capture)
            .into_iter()
            .map(|f| f.raw)
            .collect();
        assert_eq!(
            functions,
            ["myapp::main", "myapp::report::<monitorio::client::Client>"]
        );
    }

    #[test]
    fn an_anyhow_stack_starts_where_the_error_was_made() {
        // without debug information: the names tell the frames of anyhow
        let text = "\
   0: <std::backtrace::Backtrace>::create
   1: anyhow::error::<impl core::convert::From<E> for anyhow::Error>::from
   2: <E as anyhow::context::ext::StdError>::ext_context
   3: <anyhow::Error as myapp::Report>::report
   4: myapp::load_orders
   5: myapp::main
";
        let functions: Vec<String> = select(resolve(text, &rules()), Kind::Anyhow)
            .into_iter()
            .map(|f| f.raw)
            .collect();
        assert_eq!(
            functions,
            [
                "myapp::main",
                "myapp::load_orders",
                "<anyhow::Error as myapp::Report>::report",
            ]
        );
        // a capture stack keeps them: only an anyhow backtrace starts there
        assert_eq!(select(resolve(text, &rules()), Kind::Capture).len(), 6);
    }

    #[test]
    fn a_very_deep_stack_keeps_both_ends() {
        let deep: Vec<Frame> = (0..250)
            .map(|i| frame(&format!("myapp::f{i}"), None))
            .collect();
        let kept = select(deep, Kind::Capture);
        assert_eq!(kept.len(), 100);
        assert_eq!(kept[0].function, "myapp::f249");
        assert_eq!(kept[49].function, "myapp::f200");
        assert_eq!(kept[50].function, "myapp::f49");
        assert_eq!(kept[99].function, "myapp::f0");
    }

    #[test]
    fn in_app_is_decided_by_the_file_and_then_by_the_crate() {
        let registry = "/home/dev/.cargo/registry/src/index.crates.io-6f17d22bba15001f/serde_json-1.0.140/src/de.rs";
        let docker =
            "/usr/local/cargo/registry/src/index.crates.io-6f17d22bba15001f/mylib-1.0.0/src/lib.rs";
        let git = "/home/dev/.cargo/git/checkouts/mylib-0a1b2c3d4e5f6a7b/9f8e7d6/src/lib.rs";
        let rustc = "/rustc/2d8144b7880597b6e6d3dfd63a9a9efae3f533d3/library/core/src/option.rs";
        let rustup = "/home/dev/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/lib/rustlib/src/rust/library/core/src/option.rs";
        let anyhow = "/usr/local/cargo/registry/src/index.crates.io-6f17d22bba15001f/anyhow-1.0.105/src/error.rs";
        for (function, file, expected) in [
            ("myapp::jobs::run", Some("./src/jobs.rs"), true),
            ("myapp::jobs::run", None, true),
            (
                "<myapp::Job as core::fmt::Display>::fmt",
                Some("src/job.rs"),
                true,
            ),
            // a project that happens to be named after a cargo directory
            ("registry::serve", Some("/srv/registry/src/main.rs"), true),
            // an impl is in the crate of the type or in that of the trait
            ("<anyhow::Error as myapp::Report>::report", Some("src/report.rs"), true),
            ("<anyhow::Error as myapp::Report>::report", None, true),
            ("<T as myapp::Report>::report", None, true),
            ("anyhow::error::<impl anyhow::Error>::msg", Some(anyhow), false),
            ("anyhow::error::<impl anyhow::Error>::msg", None, false),
            ("<E as anyhow::context::ext::StdError>::ext_context", None, false),
            (
                "<E as anyhow::context::ext::StdError>::ext_context",
                Some("/build/vendor/anyhow-1.0.105/src/context.rs"),
                false,
            ),
            // the file wins over the crate
            ("serde_json::de::from_str", Some(registry), false),
            ("mylib::run", Some(registry), false),
            ("mylib::run", Some(docker), false),
            ("mylib::run", Some(git), false),
            ("core::option::unwrap_failed", Some(rustc), false),
            ("myapp::jobs::run::{closure#0}", Some(rustup), false),
            // without debug information the crate decides
            ("mylib::run", None, true),
            ("<core::option::Option<u8>>::unwrap", None, false),
            ("std::rt::lang_start::<()>", None, false),
            ("test::run_test::{closure#0}", None, false),
            ("__rustc::rust_begin_unwind", None, false),
            ("<tokio::runtime::blocking::pool::Inner>::run", None, false),
            ("tokio_util::sync::CancellationToken::cancel", None, false),
            ("futures_util::future::FutureExt::poll_unpin", None, false),
            (
                "<hyper::proto::h1::dispatch::Dispatcher<D, Bs, I, T>>::poll_loop",
                None,
                false,
            ),
            ("tower::util::oneshot::Oneshot::poll", None, false),
            ("axum::serve::serve", None, false),
            ("actix_web::server::HttpServer::run", None, false),
            (
                "rayon_core::registry::WorkerThread::wait_until_cold",
                None,
                false,
            ),
            ("tokio_jobs_of_mine::run", None, false),
            ("logistics::route", None, true),
            (
                "<&dyn core::ops::function::Fn<()> as core::ops::function::FnOnce<()>>::call_once",
                None,
                false,
            ),
            (
                "<fn() as core::ops::function::FnOnce<()>>::call_once",
                None,
                false,
            ),
            // an optimized build folds the closure into the call of it
            (
                "<myapp::main::{closure#0} as core::ops::function::FnOnce<()>>::call_once",
                None,
                true,
            ),
            (
                "<myapp::main::{closure#0} as core::ops::function::FnOnce<()>>::call_once",
                Some("/rustc/2d8144b7880597b6e6d3dfd63a9a9efae3f533d3/library/core/src/ops/function.rs"),
                false,
            ),
            // not a Rust path: the file decides
            ("main", None, false),
            ("__rust_try", None, false),
            (
                "__libc_start_call_main",
                Some("./csu/../sysdeps/nptl/libc_start_call_main.h"),
                false,
            ),
            // with line tables only, an inlined function has a short name
            ("run", Some("./src/jobs.rs"), true),
            ("{closure#0}", Some("./src/main.rs"), true),
            ("index<u32, usize>", Some(rustc), false),
            ("poll<myapp::main::{closure_env#0}>", Some(registry), false),
        ] {
            let frame = frame(function, file);
            assert_eq!(frame.in_app, expected, "{function} at {file:?}");
            assert!(!frame.sdk, "{function} at {file:?}");
        }
    }

    #[test]
    fn in_app_include_and_exclude_win_over_the_default_rule() {
        let config = Config::new()
            .with_in_app_include(["tokio::runtime", "my-lib", "std::rt::"])
            .with_in_app_exclude(["myapp::vendored", "otherlib", " "]);
        let rules = Rules::new(&config);
        let registry = "/home/dev/.cargo/registry/src/index.crates.io-6f17d22bba15001f/my-lib-1.0.0/src/lib.rs";
        for (function, file, expected) in [
            ("<tokio::runtime::blocking::pool::Inner>::run", None, true),
            ("tokio::runtime_metrics::get", None, false),
            ("tokio::task::spawn", None, false),
            ("my_lib::run", Some(registry), true),
            // `debug = "line-tables-only"`: the names have no path
            ("run", Some(registry), true),
            ("{closure#0}", Some(registry), true),
            ("run", Some("/home/dev/.cargo/registry/src/index.crates.io-6f17d22bba15001f/my-lib2-1.0.0/src/lib.rs"), false),
            ("run", Some("/home/dev/.cargo/git/checkouts/my-lib-0a1b2c3d4e5f6a7b/1c2d3e4/src/lib.rs"), true),
            ("std::rt::lang_start::<()>", None, true),
            ("std::rtx::f", None, false),
            ("myapp::vendored::parse", Some("./src/vendored.rs"), false),
            (
                "<myapp::vendored::Parser as core::fmt::Debug>::fmt",
                None,
                false,
            ),
            ("myapp::vendored_not::parse", None, true),
            ("myapp::main", None, true),
            ("otherlib::run", None, false),
        ] {
            let frame = Frame::new(raw(function, file), &rules);
            assert_eq!(frame.in_app, expected, "{function}");
        }
    }

    #[test]
    fn a_package_is_named_by_its_directory_in_the_registry() {
        let registry = "/home/dev/.cargo/registry/src/index.crates.io-6f17d22bba15001f";
        for (directory, package) in [
            ("my-lib-1.0.0", "my_lib"),
            ("sha-1-0.10.1", "sha_1"),
            ("mylib-2.0.0-beta.1", "mylib"),
            ("base64-0.22.1", "base64"),
        ] {
            let path = format!("{registry}/{directory}/src/lib.rs");
            assert_eq!(package_of(&path).as_deref(), Some(package), "{directory}");
        }
        assert_eq!(package_of("/home/dev/myapp/src/main.rs"), None);
        assert_eq!(
            package_of(&format!("{registry}/noversion/src/lib.rs")),
            None
        );
    }

    #[test]
    fn frames_of_this_crate_are_known_by_their_file_too() {
        let rules = rules();
        let own = |function: &str, file: Option<&str>| Frame::new(raw(function, file), &rules).sdk;
        let registry = "/home/dev/.cargo/registry/src/index.crates.io-6f17d22bba15001f";
        assert!(own(
            "<monitorio::client::Client>::job_with::<(), myapp::Failed, myapp::run>",
            None
        ));
        assert!(own("monitorio::capture::guarded", None));
        assert!(own(
            "monitorio::job::<impl monitorio::client::Client>::job",
            None
        ));
        assert!(own(
            "<cronitor::client::Client>::job_with::<(), myapp::Failed, myapp::run>",
            None
        ));
        assert!(own("cronitor::capture::guarded", None));
        assert!(own(
            "cronitor::job::<impl cronitor::client::Client>::job",
            None
        ));
        // inlined in an optimized build: a short name, and the file says whose it is
        for file in [
            format!("{registry}/monitorio-1.0.0/src/capture.rs"),
            format!("{registry}/monitorio-12.0.0-rc.1/src/job.rs"),
            "/home/dev/myapp/vendor/monitorio/src/job.rs".to_string(),
            "C:\\Users\\dev\\.cargo\\registry\\src\\index.crates.io-6f17d22bba15001f\\monitorio-1.0.0\\src\\job.rs".to_string(),
            format!("{registry}/cronitor-sdk-3.0.0/src/capture.rs"),
            format!("{registry}/cronitor-sdk-12.0.0-rc.1/src/job.rs"),
            "/home/dev/myapp/vendor/cronitor-sdk/src/job.rs".to_string(),
            "C:\\Users\\dev\\.cargo\\registry\\src\\index.crates.io-6f17d22bba15001f\\cronitor-sdk-3.0.0\\src\\job.rs".to_string(),
            // this checkout, as a path dependency
            "/home/dev/monitorio-rust/src/capture.rs".to_string(),
        ] {
            assert!(own("capture_error<myapp::Failed>", Some(&file)), "{file}");
        }
        for file in [
            "/home/dev/monitorio-rust/tests/capture.rs".to_string(),
            "/home/dev/monitorio-rust/examples/job.rs".to_string(),
            "/home/dev/monitorio-demo/src/main.rs".to_string(),
            "/home/dev/monitorio-1.0.0/README.md".to_string(),
            format!("{registry}/monitorio-extras-1.0.0/src/lib.rs"),
            "/home/dev/cronitor-sdk-demo/src/main.rs".to_string(),
            "/home/dev/cronitor-sdk-3.0.0/README.md".to_string(),
            format!("{registry}/cronitor-sdk-extras-1.0.0/src/lib.rs"),
            "./src/capture.rs".to_string(),
        ] {
            assert!(!own("capture_error<myapp::Failed>", Some(&file)), "{file}");
        }
        assert!(!own("monitorio_jobs::run", None));
        assert!(!own("cronitor_jobs::run", None));
    }

    /// The functions of the frames to send, oldest call first, and whether
    /// each is in-app.
    fn selected(text: &str, panic: bool, rules: &Rules) -> Vec<(String, bool)> {
        select(resolve(text, rules), kind(panic))
            .into_iter()
            .map(|frame| {
                assert!(
                    !frame.raw.contains("monitorio::") || !frame.in_app,
                    "{frame:?}"
                );
                let path = frame.path.unwrap_or_default();
                assert!(!path.contains("monitorio"), "an SDK file: {path}");
                (frame.function, frame.in_app)
            })
            .collect()
    }

    fn in_app_frames(text: &str, panic: bool) -> Vec<String> {
        selected(text, panic, &rules())
            .into_iter()
            .filter_map(|(function, in_app)| in_app.then_some(function))
            .collect()
    }

    // The files under tests/fixtures/backtraces hold the text of `Backtrace`
    // as this crate read it in a small application (`probeapp`) built in each
    // profile. Only the directories are rewritten: the SDK is where the
    // cargo registry would unpack it, or at /home/dev/monitorio-rust.

    #[test]
    fn a_debug_build_marks_the_frames_of_the_application() {
        let capture = include_str!("../tests/fixtures/backtraces/debug_capture.txt");
        assert_eq!(
            in_app_frames(capture, false),
            [
                "probeapp::main",
                "probeapp::jobs::import::report",
                "probeapp::jobs::import::capture",
            ]
        );
        let frames = selected(capture, false, &rules());
        assert_eq!(frames.last().unwrap().0, "probeapp::jobs::import::capture");

        let panic = include_str!("../tests/fixtures/backtraces/debug_job_panic.txt");
        assert_eq!(
            in_app_frames(panic, true),
            [
                "probeapp::main",
                "probeapp::main::{closure}",
                "probeapp::main::{closure}::{closure}",
                "probeapp::jobs::Worker::run",
                "probeapp::jobs::Worker::run::{closure}",
                "<probeapp::jobs::Worker as probeapp::jobs::Task>::step",
            ]
        );
    }

    #[test]
    fn rust_1_75_and_current_compilers_give_the_same_application_frames() {
        let parts = |text: &str| -> Vec<(Option<String>, String)> {
            in_app_frames(text, true)
                .into_iter()
                .map(|function| (module_of(&function), function))
                .collect()
        };
        let current = parts(include_str!(
            "../tests/fixtures/backtraces/debug_job_panic.txt"
        ));
        let legacy = parts(include_str!(
            "../tests/fixtures/backtraces/debug_job_panic_rust_1_75.txt"
        ));
        assert_eq!(legacy, current);
        assert_eq!(current[3].0.as_deref(), Some("probeapp::jobs::Worker"));
        assert_eq!(current[5].0.as_deref(), Some("probeapp::jobs"));
    }

    #[test]
    fn a_release_build_with_line_tables_marks_the_frames_of_the_application() {
        // every function of the application has a short name here
        let capture = include_str!("../tests/fixtures/backtraces/line_tables_capture.txt");
        assert_eq!(in_app_frames(capture, false), ["main", "report", "capture"]);
        let frames = select(resolve(capture, &rules()), Kind::Capture);
        let caller = frames.last().unwrap();
        assert_eq!(caller.function, "capture");
        assert_eq!(
            caller.path.as_deref(),
            Some("/home/dev/probeapp/src/jobs/import.rs")
        );
        assert_eq!(caller.line, Some(19));

        // the SDK as a path dependency: its frames are known by its directory
        let job_error =
            include_str!("../tests/fixtures/backtraces/line_tables_job_error_path_dependency.txt");
        assert_eq!(in_app_frames(job_error, false), ["main"]);

        let panic = include_str!("../tests/fixtures/backtraces/line_tables_tokio_job_panic.txt");
        let frames = selected(panic, true, &rules());
        assert_eq!(
            in_app_frames(panic, true),
            ["{closure}", "{closure}", "run", "{closure}", "step"]
        );
        // tokio's inlined functions have short names and registry files
        assert!(frames.contains(&("poll".to_string(), false)), "{frames:?}");
        assert!(!frames.iter().any(|(f, _)| f == "job" || f == "job_with"));
    }

    #[test]
    fn a_release_build_without_debug_information_goes_by_the_crate() {
        let capture = include_str!("../tests/fixtures/backtraces/release_capture.txt");
        assert_eq!(in_app_frames(capture, false), ["probeapp::main"]);
        let frames = selected(capture, false, &rules());
        assert_eq!(
            frames.last().unwrap(),
            &("probeapp::main".to_string(), true)
        );

        // The job's closure is inlined into the SDK's `job`, so nothing of
        // the application is left in this stack, and tokio is not in-app.
        let tokio = include_str!("../tests/fixtures/backtraces/release_tokio_job_panic.txt");
        let frames = selected(tokio, true, &rules());
        assert!(frames.iter().any(|(f, _)| f.starts_with("tokio::runtime")));
        assert_eq!(in_app_frames(tokio, true), Vec::<String>::new());

        let legacy = include_str!("../tests/fixtures/backtraces/release_job_panic_rust_1_75.txt");
        assert_eq!(in_app_frames(legacy, true), ["probeapp::main"]);
    }

    #[test]
    fn a_stack_without_a_frame_of_the_application_is_not_sent() {
        // `strip = true`: only two frames of the C library have a name
        let stripped = include_str!("../tests/fixtures/backtraces/stripped_job_panic.txt");
        assert_eq!(select(resolve(stripped, &rules()), Kind::Panic).len(), 2);
        assert_eq!(
            frames_json(stripped, Kind::Panic, &rules()),
            Vec::<Value>::new()
        );

        let tokio = include_str!("../tests/fixtures/backtraces/release_tokio_job_panic.txt");
        assert_eq!(
            frames_json(tokio, Kind::Panic, &rules()),
            Vec::<Value>::new()
        );

        let capture = include_str!("../tests/fixtures/backtraces/release_capture.txt");
        let sent = frames_json(capture, Kind::Capture, &rules());
        let in_app: Vec<&str> = sent
            .iter()
            .filter(|frame| frame["in_app"] == true)
            .filter_map(|frame| frame["function"].as_str())
            .collect();
        assert_eq!(in_app, ["probeapp::main"]);
    }

    #[test]
    fn frame_json_has_short_filenames_and_omits_what_is_unknown() {
        let mut sources = HashMap::new();
        let frames = resolve(PANIC, &rules());
        assert_eq!(
            frame_json(&frames[9], &mut sources),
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
            frame_json(&frames[6], &mut sources)["filename"],
            "library/core/src/option.rs"
        );
        assert_eq!(
            frame_json(&frames[12], &mut sources),
            json!({"function": "myapp::main", "module": "myapp", "in_app": true})
        );
        assert_eq!(
            frame_json(&frames[14], &mut sources),
            json!({"function": "main", "in_app": false})
        );
    }

    #[test]
    fn frame_json_has_the_raw_function_when_it_differs() {
        let mut sources = HashMap::new();
        assert_eq!(
            frame_json(&frame("myapp::main::{closure#3}", None), &mut sources),
            json!({
                "function": "myapp::main::{closure}",
                "raw_function": "myapp::main::{closure#3}",
                "module": "myapp",
                "in_app": true,
            })
        );
        assert_eq!(
            frame_json(&frame("myapp::main::{{closure}}", None), &mut sources)["function"],
            "myapp::main::{closure}"
        );
        let plain = frame_json(&frame("myapp::main", None), &mut sources);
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
                "monitorio::job::<impl monitorio::client::Client>::job_with",
                "monitorio::client::Client::job_with",
            ),
            (
                "<monitorio::client::Client>::job_with::<u32, alloc::string::String, myapp::main::{closure#1}>",
                "monitorio::client::Client::job_with",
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
            ("myapp::report::<monitorio::client::Client>", "myapp::report"),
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
                "guarded<monitorio::capture::{impl#5}::capture_error::{closure_env#0}<myapp::ImportError>>",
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
            ("myapp::report::<monitorio::client::Client>", Some("myapp")),
            ("std::rt::lang_start::<()>::{closure#0}", Some("std::rt")),
            ("<myapp::jobs::Worker as myapp::Task>::step", Some("myapp::jobs")),
            ("<myapp::jobs::Worker>::run::{closure#0}", Some("myapp::jobs::Worker")),
            ("myapp::jobs::Worker::run::{{closure}}", Some("myapp::jobs::Worker")),
            (
                "monitorio::job::<impl monitorio::client::Client>::job_with",
                Some("monitorio::client::Client"),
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
