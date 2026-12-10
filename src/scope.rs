//! Contextual data attached to captured events.
//!
//! A process-wide base [`Scope`] holds defaults shared by all threads.
//! [`with_scope`] and [`ScopeFutureExt::bind_scope`] temporarily bind a scope
//! to the current thread or async task so concurrent requests stay isolated.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::SystemTime;

use pin_project_lite::pin_project;
use serde_json::{json, Map, Value};

use crate::capture::{json_safe, Level, MAX_FIELD_LENGTH, MAX_MESSAGE_LENGTH};
use crate::ingest::format_timestamp;
use crate::util::truncate;

const MAX_BREADCRUMBS: usize = 100;

static BASE_SCOPE: OnceLock<Mutex<Scope>> = OnceLock::new();

thread_local! {
    static BOUND_SCOPE: RefCell<Option<Scope>> = const { RefCell::new(None) };
    // Prevents a panic inside a base-scope lock from deadlocking when the panic hook snapshots the scope.
    static IN_BASE_SCOPE: Cell<bool> = const { Cell::new(false) };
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
            json!(truncate(&self.message, MAX_MESSAGE_LENGTH)),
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
#[derive(Debug, Clone, Default)]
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
        let already_locked = IN_BASE_SCOPE.try_with(|flag| flag.get()).unwrap_or(false);
        if already_locked {
            return Scope::default();
        }
        base_scope()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Set or clear the user attached to events.
    pub fn set_user(&mut self, user: Option<User>) {
        self.user = user;
    }

    /// Set a tag on the scope.
    pub fn set_tag(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.tags.insert(key.into(), value.into());
    }

    /// Remove a tag from the scope if present.
    pub fn remove_tag(&mut self, key: impl AsRef<str>) {
        self.tags.remove(key.as_ref());
    }

    /// Set an entry in the scope's `extra` data.
    pub fn set_extra(&mut self, key: impl Into<String>, value: impl Into<Value>) {
        self.extra.insert(key.into(), value.into());
    }

    /// Set a named context on the scope. A context with the same name as a
    /// default context (`os`, `device`, `runtime`) replaces the default.
    pub fn set_context(&mut self, name: impl Into<String>, value: Value) {
        self.contexts.insert(name.into(), value);
    }

    /// Append a breadcrumb, keeping at most the newest 100.
    pub fn add_breadcrumb(&mut self, breadcrumb: Breadcrumb) {
        if self.breadcrumbs.len() == MAX_BREADCRUMBS {
            self.breadcrumbs.pop_front();
        }
        self.breadcrumbs.push_back(breadcrumb);
    }

    /// Set or clear the transaction name attached to events.
    pub fn set_transaction(&mut self, transaction: Option<String>) {
        self.transaction = transaction;
    }

    /// Set or clear the default grouping fingerprint for events.
    pub fn set_fingerprint(&mut self, fingerprint: Option<Vec<String>>) {
        self.fingerprint = fingerprint;
    }

    /// Set or clear the default level for events.
    pub fn set_level(&mut self, level: Option<Level>) {
        self.level = level;
    }

    /// Reset all fields on this scope to empty defaults.
    pub fn clear(&mut self) {
        *self = Self::default();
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
        self.request = request;
    }
}

struct BaseScopeGuard;

impl Drop for BaseScopeGuard {
    fn drop(&mut self) {
        let _ = IN_BASE_SCOPE.try_with(|flag| flag.set(false));
    }
}

fn with_base_scope_mut<F>(f: F)
where
    F: FnOnce(&mut Scope),
{
    if IN_BASE_SCOPE.try_with(|flag| flag.get()).unwrap_or(false) {
        return;
    }
    let mut scope = base_scope().lock().unwrap_or_else(|e| e.into_inner());
    let _ = IN_BASE_SCOPE.try_with(|flag| flag.set(true));
    let _guard = BaseScopeGuard;
    f(&mut scope);
}

/// Mutate the scope currently in effect on this thread (the bound scope if
/// present, otherwise the process-wide base scope).
pub fn configure_scope<F>(f: F)
where
    F: FnOnce(&mut Scope),
{
    let mut f = Some(f);
    let handled = BOUND_SCOPE
        .try_with(|cell| {
            let Ok(mut slot) = cell.try_borrow_mut() else {
                return true;
            };
            if let Some(scope) = slot.as_mut() {
                if let Some(f) = f.take() {
                    f(scope);
                }
                true
            } else {
                false
            }
        })
        .unwrap_or(false);
    if !handled {
        if let Some(f) = f.take() {
            with_base_scope_mut(f);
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
    let _guard = previous.map(RestoreBoundScope);
    body()
}

/// Append a breadcrumb to the scope currently in effect on this thread.
pub fn add_breadcrumb(breadcrumb: Breadcrumb) {
    configure_scope(|scope| scope.add_breadcrumb(breadcrumb));
}

struct RestoreBoundScope(Option<Scope>);

impl Drop for RestoreBoundScope {
    fn drop(&mut self) {
        let previous = self.0.take();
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
                Some(previous) => Some(PollScopeGuard {
                    target: this.scope,
                    previous,
                }),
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
