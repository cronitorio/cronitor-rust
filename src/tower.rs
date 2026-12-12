//! Integration with [`tower`](https://docs.rs/tower) services and
//! [`axum`](https://docs.rs/axum) routers.
//!
//! [`MonitorioLayer`] binds a per-request [`crate::Scope`] populated with HTTP
//! request metadata (and, with the `axum` feature enabled, the matched route
//! transaction and client IP) to every request future via
//! [`crate::ScopeFutureExt::bind_scope`].

use std::net::SocketAddr;
use std::task::{Context, Poll};

use http::Request;
use tower_layer::Layer;
use tower_service::Service;

use crate::request::{build_request_json, normalize_forwarded_proto, sanitize_host};
use crate::scope::{run_with_scope, Scope, ScopeBound, ScopeFutureExt};
use crate::Client;

/// A [`tower_layer::Layer`] that isolates a [`Scope`] per HTTP request and
/// attaches request metadata to captured events.
#[derive(Debug, Clone)]
pub struct MonitorioLayer {
    client: Client,
}

impl MonitorioLayer {
    /// Create a layer configured with `client`.
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

impl<S> Layer<S> for MonitorioLayer {
    type Service = MonitorioService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        MonitorioService {
            inner,
            client: self.client.clone(),
        }
    }
}

/// A [`tower_service::Service`] created by [`MonitorioLayer`].
#[derive(Debug, Clone)]
pub struct MonitorioService<S> {
    inner: S,
    client: Client,
}

impl<S, B> Service<Request<B>> for MonitorioService<S>
where
    S: Service<Request<B>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = ScopeBound<S::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request<B>) -> Self::Future {
        let mut scope = build_request_scope(&req, self.client.config().send_default_pii());
        let future = run_with_scope(&mut scope, || self.inner.call(req));
        future.bind_scope(scope)
    }
}

fn build_request_scope<B>(req: &Request<B>, send_default_pii: bool) -> Scope {
    let mut scope = Scope::current();
    let uri = request_uri(req);

    let scheme = uri
        .scheme_str()
        .or_else(|| {
            req.headers()
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
                .and_then(normalize_forwarded_proto)
        })
        .unwrap_or("http");

    let host = req
        .headers()
        .get(http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .and_then(sanitize_host)
        .or_else(|| uri.authority().map(|a| a.as_str()).and_then(sanitize_host));

    let client_ip = extract_client_ip(req);
    let headers = req
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str(), v.to_str().unwrap_or_default(), v.is_sensitive()));

    let request_json = build_request_json(
        req.method().as_str(),
        scheme,
        host,
        uri.path(),
        uri.query(),
        headers,
        client_ip.as_deref(),
        send_default_pii,
    );
    scope.set_request(Some(request_json));
    scope.set_client_ip(if send_default_pii { client_ip } else { None });

    #[cfg(feature = "axum")]
    if let Some(matched) = req.extensions().get::<axum::extract::MatchedPath>() {
        scope.set_transaction(Some(format!("{} {}", req.method(), matched.as_str())));
    }

    scope
}

fn request_uri<B>(req: &Request<B>) -> &http::Uri {
    #[cfg(feature = "axum")]
    if let Some(original) = req.extensions().get::<axum::extract::OriginalUri>() {
        return &original.0;
    }

    req.uri()
}

fn extract_client_ip<B>(req: &Request<B>) -> Option<String> {
    #[cfg(feature = "axum")]
    if let Some(ci) = req
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
    {
        return Some(ci.0.ip().to_string());
    }

    req.extensions()
        .get::<SocketAddr>()
        .map(|addr| addr.ip().to_string())
}
