//! REST clients for Error Apps and error groups.

use serde_json::{Map, Value};

use crate::api::missing_api_key;
use crate::http::Response;
use crate::util::Secret;
use crate::{Client, Error, Result};

/// The API returns at most this many rows in a page, whatever `pageSize` asks for.
const MAX_PAGE_SIZE: u32 = 200;
const DEFAULT_PAGE_SIZE: u32 = 50;

/// Options for [`Client::list_error_apps`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorAppListOptions {
    page: u32,
    page_size: u32,
    auto_paginate: bool,
}

impl Default for ErrorAppListOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl ErrorAppListOptions {
    /// Page 1 with 50 results per page.
    pub fn new() -> Self {
        Self {
            page: 1,
            page_size: DEFAULT_PAGE_SIZE,
            auto_paginate: false,
        }
    }

    /// Page number (default 1).
    pub fn page(mut self, page: u32) -> Self {
        self.page = page;
        self
    }

    /// Results per page (default 50). A value above 200, the API maximum, is sent as 200.
    pub fn page_size(mut self, page_size: u32) -> Self {
        self.page_size = page_size;
        self
    }

    /// Fetch every page from [`ErrorAppListOptions::page`] on.
    pub fn auto_paginate(mut self, auto_paginate: bool) -> Self {
        self.auto_paginate = auto_paginate;
        self
    }
}

/// Options for [`Client::list_error_groups`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorGroupListOptions {
    filters: Vec<(&'static str, String)>,
    pages: ErrorAppListOptions,
}

impl Default for ErrorGroupListOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl ErrorGroupListOptions {
    /// No filters; page 1 with 50 results per page.
    pub fn new() -> Self {
        Self {
            filters: Vec::new(),
            pages: ErrorAppListOptions::new(),
        }
    }

    /// Only errors of the Error App with this key.
    pub fn app(self, app: impl Into<String>) -> Self {
        self.filter("app", app)
    }

    /// Only errors seen in this environment.
    pub fn env(self, env: impl Into<String>) -> Self {
        self.filter("env", env)
    }

    /// Only errors with this status, e.g. `unresolved`, `resolved` or `ignored`.
    pub fn status(self, status: impl Into<String>) -> Self {
        self.filter("status", status)
    }

    /// Only errors of this level, e.g. `error` or `fatal`.
    pub fn level(self, level: impl Into<String>) -> Self {
        self.filter("level", level)
    }

    /// Only errors seen at or after this time.
    pub fn start(self, start: impl Into<String>) -> Self {
        self.filter("start", start)
    }

    /// Only errors seen before this time.
    pub fn end(self, end: impl Into<String>) -> Self {
        self.filter("end", end)
    }

    /// Full-text search.
    pub fn q(self, q: impl Into<String>) -> Self {
        self.filter("q", q)
    }

    /// Sort order, sent as `orderBy`.
    pub fn order_by(self, order_by: impl Into<String>) -> Self {
        self.filter("orderBy", order_by)
    }

    /// Page number (default 1).
    pub fn page(mut self, page: u32) -> Self {
        self.pages = self.pages.page(page);
        self
    }

    /// Results per page (default 50). A value above 200, the API maximum, is sent as 200.
    pub fn page_size(mut self, page_size: u32) -> Self {
        self.pages = self.pages.page_size(page_size);
        self
    }

    /// Fetch every page from [`ErrorGroupListOptions::page`] on.
    pub fn auto_paginate(mut self, auto_paginate: bool) -> Self {
        self.pages = self.pages.auto_paginate(auto_paginate);
        self
    }

    fn filter(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.filters.retain(|(k, _)| *k != name);
        self.filters.push((name, value.into()));
        self
    }
}

/// Options for [`ErrorGroup::events`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorEventsOptions {
    limit: u32,
    filters: Vec<(&'static str, String)>,
}

impl Default for ErrorEventsOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl ErrorEventsOptions {
    /// The 50 latest events.
    pub fn new() -> Self {
        Self {
            limit: DEFAULT_PAGE_SIZE,
            filters: Vec::new(),
        }
    }

    /// Number of events to return (default 50).
    pub fn limit(mut self, limit: u32) -> Self {
        self.limit = limit;
        self
    }

    /// Only events from this environment.
    pub fn env(mut self, env: impl Into<String>) -> Self {
        self.filters.retain(|(k, _)| *k != "env");
        self.filters.push(("env", env.into()));
        self
    }

    /// Only events from the Error App with this key.
    pub fn app(mut self, app: impl Into<String>) -> Self {
        self.filters.retain(|(k, _)| *k != "app");
        self.filters.push(("app", app.into()));
        self
    }

    /// The cursor of the next page, from the previous response.
    pub fn cursor(mut self, cursor: impl Into<String>) -> Self {
        self.filters.retain(|(k, _)| *k != "cursor");
        self.filters.push(("cursor", cursor.into()));
        self
    }
}

/// An Error App: the source of error events, with its own ingest key.
///
/// Create one with [`Client::create_error_app`], or get a handle to an
/// existing one with [`Client::error_app`].
#[derive(Debug, Clone)]
pub struct ErrorApp {
    client: Client,
    key: String,
    api_key: Option<Secret>,
    data: Option<Value>,
}

/// An error group: the events Cronitor grouped as one error.
///
/// List them with [`Client::list_error_groups`], or get a handle to one with
/// [`Client::error_group`].
#[derive(Debug, Clone)]
pub struct ErrorGroup {
    client: Client,
    key: String,
    api_key: Option<Secret>,
    data: Option<Value>,
}

impl Client {
    /// A handle to the Error App with this key. Nothing is fetched.
    pub fn error_app(&self, key: impl Into<String>) -> ErrorApp {
        ErrorApp {
            client: self.clone(),
            key: key.into(),
            api_key: None,
            data: None,
        }
    }

    /// Create an Error App named `name`. `attributes` is a JSON object with
    /// any other fields to set, or `Value::Null`. The returned app's
    /// [`ErrorApp::data`] holds the API's response, ingest key included.
    pub fn create_error_app(&self, name: impl Into<String>, attributes: Value) -> Result<ErrorApp> {
        let mut payload = object(attributes);
        payload.insert("name".into(), Value::String(name.into()));
        let api_key = self.require_api_key()?;
        let resp = self.error_api(
            "POST",
            "error-apps",
            &[],
            api_key,
            Some(&Value::Object(payload)),
        )?;
        let data = json_or_error(resp, || Error::Api("Error App not created".into()))?;
        let key = data
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let mut app = self.error_app(key);
        app.data = Some(data);
        Ok(app)
    }

    /// List the account's Error Apps.
    pub fn list_error_apps(&self, options: ErrorAppListOptions) -> Result<Vec<ErrorApp>> {
        let rows =
            self.error_pages("error-apps", &[], &options, &["error_apps", "apps", "data"])?;
        Ok(rows
            .into_iter()
            .map(|(key, data)| {
                let mut app = self.error_app(key);
                app.data = Some(data);
                app
            })
            .collect())
    }

    /// A handle to the error group with this key. Nothing is fetched.
    pub fn error_group(&self, key: impl Into<String>) -> ErrorGroup {
        ErrorGroup {
            client: self.clone(),
            key: key.into(),
            api_key: None,
            data: None,
        }
    }

    /// List error groups.
    pub fn list_error_groups(&self, options: ErrorGroupListOptions) -> Result<Vec<ErrorGroup>> {
        let rows = self.error_pages(
            "errors",
            &options.filters,
            &options.pages,
            &["errors", "data", "groups"],
        )?;
        Ok(rows
            .into_iter()
            .map(|(key, data)| {
                let mut group = self.error_group(key);
                group.data = Some(data);
                group
            })
            .collect())
    }

    /// Every row of the requested pages as `(key, row)`.
    fn error_pages(
        &self,
        resource: &str,
        filters: &[(&'static str, String)],
        pages: &ErrorAppListOptions,
        list_keys: &[&str],
    ) -> Result<Vec<(String, Value)>> {
        let api_key = self.require_api_key()?;
        let page_size = pages.page_size.clamp(1, MAX_PAGE_SIZE);
        let mut rows = Vec::new();
        let mut page = pages.page;
        loop {
            let page_text = page.to_string();
            let size_text = page_size.to_string();
            let mut query: Vec<(&str, &str)> =
                filters.iter().map(|(k, v)| (*k, v.as_str())).collect();
            query.push(("page", &page_text));
            query.push(("pageSize", &size_text));
            let resp = self.error_api("GET", resource, &query, api_key, None)?;
            let body = json_or_error(resp, || Error::Api(format!("{resource} not found")))?;
            let batch = extract_list(body, list_keys);
            let count = batch.len();
            rows.extend(batch.into_iter().map(|row| {
                let key = row
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                (key, row)
            }));
            if !pages.auto_paginate || count < page_size as usize {
                return Ok(rows);
            }
            page += 1;
        }
    }

    /// `{api root}/{path}`, where the API root is the Monitor API URL
    /// without its last segment.
    fn error_api_url(&self, path: &str) -> String {
        let root = self
            .monitor_api_url
            .rsplit_once('/')
            .map_or(self.monitor_api_url.as_str(), |(root, _)| root);
        format!("{root}/{path}")
    }

    /// One error tracking API call. Requests that change data are sent once.
    fn error_api(
        &self,
        method: &str,
        path: &str,
        query: &[(&str, &str)],
        api_key: &str,
        body: Option<&Value>,
    ) -> Result<Response> {
        let mut req = self.api_request(
            method,
            &self.error_api_url(path),
            api_key,
            self.config.api_version(),
            self.config.timeout(),
        );
        for (name, value) in query {
            req = req.query(name, value);
        }
        let body = match body {
            Some(body) => {
                req = req.set("Content-Type", "application/json");
                Some(serde_json::to_string(body)?)
            }
            None => None,
        };
        let retries = if method == "GET" || method == "DELETE" {
            crate::http::MAX_RETRIES
        } else {
            0
        };
        self.send_with_retries(req, body.as_deref(), retries)
    }
}

impl ErrorApp {
    /// The app key.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Use this API key for this app's calls instead of the client's.
    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(Secret::new(api_key));
        self
    }

    /// The app as the API last returned it, if this handle came from
    /// [`Client::create_error_app`], [`Client::list_error_apps`],
    /// [`ErrorApp::update`] or [`ErrorApp::rotate_key`].
    pub fn data(&self) -> Option<&Value> {
        self.data.as_ref()
    }

    /// Fetch the app. Returns [`Error::ErrorAppNotFound`] if it does not exist.
    pub fn fetch(&self) -> Result<Value> {
        self.call("GET", "", None)
    }

    /// Change the fields in `attributes` (a JSON object, e.g.
    /// `json!({"name": "Billing"})`) and return the updated app.
    pub fn update(&mut self, attributes: Value) -> Result<&Value> {
        let data = self.call("PATCH", "", Some(&Value::Object(object(attributes))))?;
        Ok(self.data.insert(data))
    }

    /// Delete the app.
    pub fn delete(&self) -> Result<()> {
        self.call("DELETE", "", None).map(drop)
    }

    /// Replace the app's ingest key and return the app with the new key.
    /// Events sent with the old key are rejected from then on.
    pub fn rotate_key(&mut self) -> Result<&Value> {
        let data = self.call("POST", "/rotate-key", None)?;
        Ok(self.data.insert(data))
    }

    fn call(&self, method: &str, suffix: &str, body: Option<&Value>) -> Result<Value> {
        let api_key = api_key(&self.client, self.api_key.as_deref())?;
        let path = format!("error-apps/{}{suffix}", encode(&self.key));
        let resp = self.client.error_api(method, &path, &[], api_key, body)?;
        json_or_error(resp, || Error::ErrorAppNotFound(self.key.clone()))
    }
}

impl ErrorGroup {
    /// The error group key.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Use this API key for this group's calls instead of the client's.
    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(Secret::new(api_key));
        self
    }

    /// The group as the API last returned it, if this handle came from
    /// [`Client::list_error_groups`] or [`ErrorGroup::update`].
    pub fn data(&self) -> Option<&Value> {
        self.data.as_ref()
    }

    /// Fetch the group. Returns [`Error::ErrorGroupNotFound`] if it does not exist.
    pub fn fetch(&self) -> Result<Value> {
        self.call("GET", "", &[], None, || self.key.clone())
    }

    /// Set the group's `status` (e.g. `resolved`, `unresolved` or `ignored`),
    /// in one environment when `env` is given, and return the updated group.
    pub fn update(&mut self, status: &str, env: Option<&str>) -> Result<&Value> {
        let mut payload = Map::new();
        payload.insert("status".into(), Value::String(status.to_string()));
        if let Some(env) = env {
            payload.insert("env".into(), Value::String(env.to_string()));
        }
        let data = self.call("PATCH", "", &[], Some(&Value::Object(payload)), || {
            self.key.clone()
        })?;
        Ok(self.data.insert(data))
    }

    /// The group's latest events, as the API returns them.
    pub fn events(&self, options: ErrorEventsOptions) -> Result<Value> {
        let limit = options.limit.to_string();
        let mut query: Vec<(&str, &str)> = vec![("limit", &limit)];
        query.extend(options.filters.iter().map(|(k, v)| (*k, v.as_str())));
        self.call("GET", "/events", &query, None, || self.key.clone())
    }

    /// One event of the group. Returns [`Error::ErrorGroupNotFound`] when the
    /// group or the event does not exist.
    pub fn event(&self, event_id: &str) -> Result<Value> {
        let suffix = format!("/events/{}", encode(event_id));
        self.call("GET", &suffix, &[], None, || {
            format!("event {event_id} of {}", self.key)
        })
    }

    fn call(
        &self,
        method: &str,
        suffix: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
        missing: impl FnOnce() -> String,
    ) -> Result<Value> {
        let api_key = api_key(&self.client, self.api_key.as_deref())?;
        let path = format!("errors/{}{suffix}", encode(&self.key));
        let resp = self.client.error_api(method, &path, query, api_key, body)?;
        json_or_error(resp, || Error::ErrorGroupNotFound(missing()))
    }
}

fn api_key<'a>(client: &'a Client, own: Option<&'a str>) -> Result<&'a str> {
    own.or_else(|| client.config.api_key())
        .ok_or_else(missing_api_key)
}

/// The JSON body of a 2xx response (`Null` when it is empty), or the SDK
/// error for the status. `not_found` builds the error for a 404.
fn json_or_error(resp: Response, not_found: impl FnOnce() -> Error) -> Result<Value> {
    match resp.status {
        200..=299 if resp.body.trim().is_empty() => Ok(Value::Null),
        200..=299 => Ok(serde_json::from_str(&resp.body)?),
        401 | 403 => Err(Error::Authentication(resp.body)),
        400 | 422 => Err(Error::ApiValidation(resp.body)),
        404 => Err(not_found()),
        status => Err(Error::Api(format!(
            "Unexpected error ({status}): {}",
            resp.body
        ))),
    }
}

/// The rows of a list response: the body itself when it is an array, else the
/// first of `keys` that it has.
fn extract_list(body: Value, keys: &[&str]) -> Vec<Value> {
    match body {
        Value::Array(rows) => rows,
        Value::Object(mut map) => keys
            .iter()
            .find_map(|key| match map.remove(*key) {
                Some(Value::Array(rows)) => Some(rows),
                _ => None,
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn object(attributes: Value) -> Map<String, Value> {
    match attributes {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// Percent-encode a path segment: everything but unreserved characters.
fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}
