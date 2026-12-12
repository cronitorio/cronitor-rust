//! Contextual data attached to captured events.
//!
//! A process-wide base [`Scope`] holds defaults shared by all threads.
//! [`with_scope`] and [`ScopeFutureExt::bind_scope`] temporarily bind a scope
//! to the current thread or async task so concurrent requests stay isolated.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::SystemTime;

use pin_project_lite::pin_project;
use serde_json::{json, Map, Value};

use crate::capture::{json_safe, Level, MAX_FIELD_LENGTH, MAX_MESSAGE_LENGTH, SCRUB_LIMIT};
use crate::ingest::format_timestamp;
use crate::scrub::scrubbed;
use crate::util::truncate;

const MAX_BREADCRUMBS: usize = 50;

static BASE_SCOPE: OnceLock<Mutex<Scope>> = OnceLock::new();

enum ScopeOp {
    SetUser(Option<User>),
    SetTag(String, String),
    RemoveTag(String),
    SetExtra(String, Value),
    SetContext(String, Value),
    AddBreadcrumb(Breadcrumb),
    SetTransaction(Option<String>),
    SetFingerprint(Option<Vec<String>>),
    SetLevel(Option<Level>),
    SetRequest(Option<Value>),
    Clear,
    Replace(Box<Scope>),
}

struct ActiveConfigure {
    depth: usize,
    nested_ops: Vec<(u64, ScopeOp)>,
}

thread_local! {
    static BOUND_SCOPE: RefCell<Option<Scope>> = const { RefCell::new(None) };
    static BOUND_DEPTH: Cell<usize> = const { Cell::new(0) };
    static OP_SEQ: Cell<u64> = const { Cell::new(0) };
    static ACTIVE_CONFIGURES: RefCell<Vec<ActiveConfigure>> = const { RefCell::new(Vec::new()) };
}

fn next_op_seq() -> u64 {
    OP_SEQ
        .try_with(|seq| {
            let next = seq.get().wrapping_add(1);
            seq.set(next);
            next
        })
        .unwrap_or(0)
}

fn base_scope() -> &'static Mutex<Scope> {
    BASE_SCOPE.get_or_init(|| Mutex::new(Scope::default()))
}

/// Information about the user associated with an event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct User {
    id: Option<String>,
    email: Option<String>,
    username: Option<String>,
    ip_address: Option<String>,
}

impl User {
    /// An empty user with no fields set.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the user identifier.
    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// Set the user's email address.
    pub fn email(mut self, email: impl Into<String>) -> Self {
        self.email = Some(email.into());
        self
    }

    /// Set the user's username.
    pub fn username(mut self, username: impl Into<String>) -> Self {
        self.username = Some(username.into());
        self
    }

    /// Set the user's IP address.
    pub fn ip_address(mut self, ip_address: impl Into<String>) -> Self {
        self.ip_address = Some(ip_address.into());
        self
    }

    pub(crate) fn to_value(&self) -> Option<Value> {
        let mut map = Map::new();
        for (key, value) in [
            ("id", &self.id),
            ("email", &self.email),
            ("username", &self.username),
            ("ip_address", &self.ip_address),
        ] {
            if let Some(value) = value {
                map.insert(
                    key.to_string(),
                    Value::String(truncate(value, MAX_FIELD_LENGTH).to_string()),
                );
            }
        }
        (!map.is_empty()).then_some(Value::Object(map))
    }
}

/// A trail entry recorded before an error or message is captured.
#[derive(Debug, Clone, PartialEq)]
pub struct Breadcrumb {
    timestamp: String,
    kind: String,
    message: String,
    category: Option<String>,
    level: Option<Level>,
    data: Map<String, Value>,
}

impl Breadcrumb {
    /// Create a breadcrumb with the current UTC timestamp and kind `"default"`.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            timestamp: format_timestamp(SystemTime::now()),
            kind: "default".to_string(),
            message: message.into(),
            category: None,
            level: None,
            data: Map::new(),
        }
    }

    /// Set the breadcrumb category, such as `"http"` or `"db"`.
    pub fn category(mut self, category: impl Into<String>) -> Self {
        self.category = Some(category.into());
        self
    }

    /// Set the breadcrumb severity level.
    pub fn level(mut self, level: Level) -> Self {
        self.level = Some(level);
        self
    }

    /// Attach a key/value entry to the breadcrumb's `data` object.
    pub fn data(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.data.insert(key.into(), value.into());
        self
    }

    /// Set the breadcrumb type (sent as `type`; defaults to `"default"`).
    pub fn kind(mut self, kind: impl Into<String>) -> Self {
        self.kind = kind.into();
        self
    }

    pub(crate) fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("timestamp".into(), json!(self.timestamp));
        map.insert("type".into(), json!(truncate(&self.kind, MAX_FIELD_LENGTH)));
        map.insert(
            "message".into(),
            json!(scrubbed(&self.message, SCRUB_LIMIT, MAX_MESSAGE_LENGTH)),
        );
        if let Some(category) = &self.category {
            map.insert(
                "category".into(),
                json!(truncate(category, MAX_FIELD_LENGTH)),
            );
        }
        if let Some(level) = self.level {
            map.insert("level".into(), json!(level.as_str()));
        }
        if !self.data.is_empty() {
            let data: Map<String, Value> = self
                .data
                .iter()
                .map(|(k, v)| (k.clone(), json_safe(v.clone(), 1)))
                .collect();
            map.insert("data".into(), Value::Object(data));
        }
        Value::Object(map)
    }
}

/// Contextual data merged into captured events.
#[derive(Default)]
pub struct Scope {
    user: Option<User>,
    tags: BTreeMap<String, String>,
    extra: Map<String, Value>,
    contexts: Map<String, Value>,
    breadcrumbs: VecDeque<Breadcrumb>,
    transaction: Option<String>,
    fingerprint: Option<Vec<String>>,
    level: Option<Level>,
    request: Option<Value>,
    client_ip: Option<String>,
    ops: Option<Vec<(u64, ScopeOp)>>,
}

impl Clone for Scope {
    fn clone(&self) -> Self {
        Self {
            user: self.user.clone(),
            tags: self.tags.clone(),
            extra: self.extra.clone(),
            contexts: self.contexts.clone(),
            breadcrumbs: self.breadcrumbs.clone(),
            transaction: self.transaction.clone(),
            fingerprint: self.fingerprint.clone(),
            level: self.level,
            request: self.request.clone(),
            client_ip: self.client_ip.clone(),
            ops: None,
        }
    }
}

impl fmt::Debug for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Scope")
            .field("user", &self.user)
            .field("tags", &self.tags)
            .field("extra", &self.extra)
            .field("contexts", &self.contexts)
            .field("breadcrumbs", &self.breadcrumbs)
            .field("transaction", &self.transaction)
            .field("fingerprint", &self.fingerprint)
            .field("level", &self.level)
            .field("request", &self.request)
            .field("client_ip", &self.client_ip)
            .finish()
    }
}

impl Scope {
    /// An empty scope.
    pub fn new() -> Self {
        Self::default()
    }

    /// A snapshot of the scope currently in effect on this thread or async task.
    pub fn current() -> Scope {
        let bound = BOUND_SCOPE
            .try_with(|cell| cell.try_borrow().ok().and_then(|slot| slot.clone()))
            .ok()
            .flatten();
        if let Some(scope) = bound {
            return scope;
        }
        base_scope()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Set or clear the user attached to events.
    pub fn set_user(&mut self, user: Option<User>) {
        if let Some(ops) = &mut self.ops {
            ops.push((next_op_seq(), ScopeOp::SetUser(user.clone())));
        }
        self.user = user;
    }

    /// Set a tag on the scope.
    ///
    /// Reserved `cronitor.monitor` and `cronitor.series` tags are ignored when
    /// merging a scope into an event; bind events to a monitor or run with
    /// [`crate::CaptureOptions::monitor`], [`crate::CaptureOptions::series`],
    /// [`crate::Monitor`], or [`crate::Client::job`].
    pub fn set_tag(&mut self, key: impl Into<String>, value: impl Into<String>) {
        let key = key.into();
        let value = value.into();
        if let Some(ops) = &mut self.ops {
            ops.push((next_op_seq(), ScopeOp::SetTag(key.clone(), value.clone())));
        }
        self.tags.insert(key, value);
    }

    /// Remove a tag from the scope if present.
    pub fn remove_tag(&mut self, key: impl AsRef<str>) {
        let key = key.as_ref();
        if let Some(ops) = &mut self.ops {
            ops.push((next_op_seq(), ScopeOp::RemoveTag(key.to_string())));
        }
        self.tags.remove(key);
    }

    /// Set an entry in the scope's `extra` data.
    pub fn set_extra(&mut self, key: impl Into<String>, value: impl Into<Value>) {
        let key = key.into();
        let value = value.into();
        if let Some(ops) = &mut self.ops {
            ops.push((next_op_seq(), ScopeOp::SetExtra(key.clone(), value.clone())));
        }
        self.extra.insert(key, value);
    }

    /// Set a named context on the scope. A context with the same name as a
    /// default context (`os`, `device`, `runtime`) replaces the default.
    pub fn set_context(&mut self, name: impl Into<String>, value: Value) {
        let name = name.into();
        if let Some(ops) = &mut self.ops {
            ops.push((
                next_op_seq(),
                ScopeOp::SetContext(name.clone(), value.clone()),
            ));
        }
        self.contexts.insert(name, value);
    }

    /// Append a breadcrumb, keeping at most the newest 50, as many as Monitor.io stores.
    pub fn add_breadcrumb(&mut self, breadcrumb: Breadcrumb) {
        if let Some(ops) = &mut self.ops {
            ops.push((next_op_seq(), ScopeOp::AddBreadcrumb(breadcrumb.clone())));
        }
        if self.breadcrumbs.len() == MAX_BREADCRUMBS {
            self.breadcrumbs.pop_front();
        }
        self.breadcrumbs.push_back(breadcrumb);
    }

    /// Set or clear the transaction name attached to events.
    pub fn set_transaction(&mut self, transaction: Option<String>) {
        if let Some(ops) = &mut self.ops {
            ops.push((next_op_seq(), ScopeOp::SetTransaction(transaction.clone())));
        }
        self.transaction = transaction;
    }

    /// Set or clear the default grouping fingerprint for events.
    pub fn set_fingerprint(&mut self, fingerprint: Option<Vec<String>>) {
        if let Some(ops) = &mut self.ops {
            ops.push((next_op_seq(), ScopeOp::SetFingerprint(fingerprint.clone())));
        }
        self.fingerprint = fingerprint;
    }

    /// Set or clear the default level for handled events.
    ///
    /// Unhandled events (from the panic hook or failed jobs) keep their own
    /// severity level.
    pub fn set_level(&mut self, level: Option<Level>) {
        if let Some(ops) = &mut self.ops {
            ops.push((next_op_seq(), ScopeOp::SetLevel(level)));
        }
        self.level = level;
    }

    /// Reset all fields on this scope to empty defaults.
    pub fn clear(&mut self) {
        let mut ops = self.ops.take();
        *self = Self::default();
        if let Some(ops) = &mut ops {
            ops.push((next_op_seq(), ScopeOp::Clear));
        }
        self.ops = ops;
    }

    pub(crate) fn user(&self) -> Option<&User> {
        self.user.as_ref()
    }

    pub(crate) fn tags(&self) -> &BTreeMap<String, String> {
        &self.tags
    }

    pub(crate) fn extra(&self) -> &Map<String, Value> {
        &self.extra
    }

    pub(crate) fn contexts(&self) -> &Map<String, Value> {
        &self.contexts
    }

    pub(crate) fn breadcrumbs(&self) -> &VecDeque<Breadcrumb> {
        &self.breadcrumbs
    }

    pub(crate) fn transaction(&self) -> Option<&str> {
        self.transaction.as_deref()
    }

    pub(crate) fn fingerprint(&self) -> Option<&[String]> {
        self.fingerprint.as_deref()
    }

    pub(crate) fn level(&self) -> Option<Level> {
        self.level
    }

    pub(crate) fn request(&self) -> Option<&Value> {
        self.request.as_ref()
    }

    #[allow(dead_code)]
    pub(crate) fn set_request(&mut self, request: Option<Value>) {
        if let Some(ops) = &mut self.ops {
            ops.push((next_op_seq(), ScopeOp::SetRequest(request.clone())));
        }
        self.request = request;
    }

    fn apply_op(&mut self, op: ScopeOp) {
        match op {
            ScopeOp::SetUser(user) => self.set_user(user),
            ScopeOp::SetTag(key, value) => self.set_tag(key, value),
            ScopeOp::RemoveTag(key) => self.remove_tag(key),
            ScopeOp::SetExtra(key, value) => self.set_extra(key, value),
            ScopeOp::SetContext(name, value) => self.set_context(name, value),
            ScopeOp::AddBreadcrumb(breadcrumb) => self.add_breadcrumb(breadcrumb),
            ScopeOp::SetTransaction(transaction) => self.set_transaction(transaction),
            ScopeOp::SetFingerprint(fingerprint) => self.set_fingerprint(fingerprint),
            ScopeOp::SetLevel(level) => self.set_level(level),
            ScopeOp::SetRequest(request) => self.set_request(request),
            ScopeOp::Clear => self.clear(),
            ScopeOp::Replace(other) => {
                let ops = self.ops.take();
                *self = *other;
                self.ops = ops;
            }
        }
    }

    pub(crate) fn client_ip(&self) -> Option<&str> {
        self.client_ip.as_deref()
    }

    #[allow(dead_code)]
    pub(crate) fn set_client_ip(&mut self, client_ip: Option<String>) {
        self.client_ip = client_ip;
    }
}

struct ActiveConfigureGuard {
    active: bool,
}

impl ActiveConfigureGuard {
    fn push(depth: usize) -> Self {
        let active = ACTIVE_CONFIGURES
            .try_with(|stack| {
                stack
                    .try_borrow_mut()
                    .map(|mut stack| {
                        stack.push(ActiveConfigure {
                            depth,
                            nested_ops: Vec::new(),
                        })
                    })
                    .is_ok()
            })
            .unwrap_or(false);
        Self { active }
    }

    fn pop(mut self) -> Vec<(u64, ScopeOp)> {
        if !self.active {
            return Vec::new();
        }
        self.active = false;
        ACTIVE_CONFIGURES
            .try_with(|stack| {
                stack
                    .try_borrow_mut()
                    .ok()
                    .and_then(|mut stack| stack.pop().map(|frame| frame.nested_ops))
                    .unwrap_or_default()
            })
            .unwrap_or_default()
    }
}

impl Drop for ActiveConfigureGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = ACTIVE_CONFIGURES
                .try_with(|stack| stack.try_borrow_mut().map(|mut stack| stack.pop()));
        }
    }
}

/// Mutate the scope currently in effect on this thread (the bound scope if
/// present, otherwise the process-wide base scope).
///
/// Outside [`with_scope`] or [`ScopeFutureExt::bind_scope`], this mutates the
/// **process-wide** base scope shared by all threads. For per-request or
/// per-task data (such as user IDs or transaction names), use [`with_scope`]
/// or [`ScopeFutureExt::bind_scope`] instead.
pub fn configure_scope<F>(f: F)
where
    F: FnOnce(&mut Scope),
{
    let bound_snapshot = BOUND_SCOPE
        .try_with(|cell| cell.try_borrow().ok().and_then(|slot| slot.clone()))
        .ok()
        .flatten();
    let has_bound = bound_snapshot.is_some();
    let depth = if has_bound {
        BOUND_DEPTH.try_with(Cell::get).unwrap_or(0)
    } else {
        0
    };
    let mut copy = bound_snapshot.unwrap_or_else(|| {
        base_scope()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    });
    // Run `f` on a clone with no locks or RefCell borrows held so re-entrant
    // captures and the panic hook observe the scope cleanly without blocking.
    copy.ops = Some(Vec::new());
    let start_seq = next_op_seq();
    let guard = ActiveConfigureGuard::push(depth);
    f(&mut copy);
    let nested_ops = guard.pop();

    let mut ops = match copy.ops.take() {
        Some(ops) => ops,
        None => vec![(start_seq, ScopeOp::Replace(Box::new(copy)))],
    };
    ops.extend(nested_ops);
    ops.sort_by_key(|(seq, _)| *seq);

    let deferred_to_outer = ACTIVE_CONFIGURES
        .try_with(|stack| {
            let Ok(mut stack) = stack.try_borrow_mut() else {
                return false;
            };
            if let Some(outer) = stack.last_mut().filter(|frame| frame.depth == depth) {
                outer.nested_ops.append(&mut ops);
                true
            } else {
                false
            }
        })
        .unwrap_or(false);
    if deferred_to_outer || ops.is_empty() {
        return;
    }

    if has_bound {
        let _ = BOUND_SCOPE.try_with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut() {
                if let Some(scope) = slot.as_mut() {
                    for (_, op) in ops {
                        scope.apply_op(op);
                    }
                }
            }
        });
    } else {
        let mut base = base_scope().lock().unwrap_or_else(|e| e.into_inner());
        for (_, op) in ops {
            base.apply_op(op);
        }
    }
}

/// Run `body` with a temporary copy of the current scope configured by
/// `configure`. The outer scope is restored afterwards, even if `body` panics.
pub fn with_scope<C, F, R>(configure: C, body: F) -> R
where
    C: FnOnce(&mut Scope),
    F: FnOnce() -> R,
{
    let mut copy = Scope::current();
    configure(&mut copy);
    let previous = BOUND_SCOPE
        .try_with(|cell| {
            cell.try_borrow_mut()
                .ok()
                .map(|mut slot| slot.replace(copy))
        })
        .ok()
        .flatten();
    if previous.is_some() {
        let _ = BOUND_DEPTH.try_with(|depth| depth.set(depth.get() + 1));
    }
    let _guard = previous.map(RestoreBoundScope);
    body()
}

/// Append a breadcrumb to the scope currently in effect on this thread.
pub fn add_breadcrumb(breadcrumb: Breadcrumb) {
    configure_scope(|scope| scope.add_breadcrumb(breadcrumb));
}

#[cfg(any(feature = "tower", feature = "actix"))]
pub(crate) fn run_with_scope<F, R>(scope: &mut Scope, body: F) -> R
where
    F: FnOnce() -> R,
{
    let mut slot_scope = Some(std::mem::take(scope));
    let swapped = BOUND_SCOPE
        .try_with(|cell| {
            cell.try_borrow_mut()
                .ok()
                .map(|mut slot| std::mem::replace(&mut *slot, slot_scope.take()))
        })
        .ok()
        .flatten();
    struct RestoreMut<'a> {
        target: &'a mut Scope,
        previous: Option<Scope>,
    }
    impl Drop for RestoreMut<'_> {
        fn drop(&mut self) {
            let previous = self.previous.take();
            let _ = BOUND_DEPTH.try_with(|depth| depth.set(depth.get().saturating_sub(1)));
            let current = BOUND_SCOPE
                .try_with(|cell| {
                    cell.try_borrow_mut()
                        .ok()
                        .and_then(|mut slot| std::mem::replace(&mut *slot, previous))
                })
                .ok()
                .flatten();
            if let Some(current) = current {
                *self.target = current;
            }
        }
    }
    let _guard = match swapped {
        Some(previous) => {
            let _ = BOUND_DEPTH.try_with(|depth| depth.set(depth.get() + 1));
            Some(RestoreMut {
                target: scope,
                previous,
            })
        }
        None => {
            if let Some(restored) = slot_scope {
                *scope = restored;
            }
            None
        }
    };
    body()
}

struct RestoreBoundScope(Option<Scope>);

impl Drop for RestoreBoundScope {
    fn drop(&mut self) {
        let previous = self.0.take();
        let _ = BOUND_DEPTH.try_with(|depth| depth.set(depth.get().saturating_sub(1)));
        let _ = BOUND_SCOPE.try_with(|cell| {
            if let Ok(mut slot) = cell.try_borrow_mut() {
                *slot = previous;
            }
        });
    }
}

pin_project! {
    /// A [`Future`] that binds a [`Scope`] to the polling thread for the
    /// duration of each poll.
    #[derive(Debug)]
    pub struct ScopeBound<F> {
        #[pin]
        future: F,
        scope: Option<Scope>,
    }
}

/// Extension trait for binding a [`Scope`] to any [`Future`].
pub trait ScopeFutureExt: Future + Sized {
    /// Bind `scope` to this future so each poll runs with `scope` active on
    /// the polling thread and preserves changes made across polls.
    fn bind_scope(self, scope: Scope) -> ScopeBound<Self>;
}

impl<F: Future> ScopeFutureExt for F {
    fn bind_scope(self, scope: Scope) -> ScopeBound<Self> {
        ScopeBound {
            future: self,
            scope: Some(scope),
        }
    }
}

struct PollScopeGuard<'a> {
    target: &'a mut Option<Scope>,
    previous: Option<Scope>,
}

impl Drop for PollScopeGuard<'_> {
    fn drop(&mut self) {
        let previous = self.previous.take();
        let _ = BOUND_DEPTH.try_with(|depth| depth.set(depth.get().saturating_sub(1)));
        let current = BOUND_SCOPE
            .try_with(|cell| {
                cell.try_borrow_mut()
                    .ok()
                    .and_then(|mut slot| std::mem::replace(&mut *slot, previous))
            })
            .ok()
            .flatten();
        *self.target = current;
    }
}

impl<F: Future> Future for ScopeBound<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let mut scope = this.scope.take();
        let guard = if scope.is_some() {
            let swapped = BOUND_SCOPE
                .try_with(|cell| {
                    cell.try_borrow_mut()
                        .ok()
                        .map(|mut slot| std::mem::replace(&mut *slot, scope.take()))
                })
                .ok()
                .flatten();
            match swapped {
                Some(previous) => {
                    let _ = BOUND_DEPTH.try_with(|depth| depth.set(depth.get() + 1));
                    Some(PollScopeGuard {
                        target: this.scope,
                        previous,
                    })
                }
                None => {
                    *this.scope = scope;
                    None
                }
            }
        } else {
            None
        };
        let result = this.future.poll(cx);
        drop(guard);
        result
    }
}
