//! Integration with [`actix-web`](https://docs.rs/actix-web).
//!
//! Register [`Cronitor`] with `App::wrap` to bind an isolated [`crate::Scope`]
//! with request metadata and route transaction to each request, and to
//! automatically capture unhandled 5xx `actix_web::Error` responses.

use std::error::Error as StdError;
use std::future::{ready, Future, Ready};
use std::pin::Pin;
use std::task::{Context, Poll};

use actix_web::dev::{Service, ServiceRequest, ServiceResponse, Transform};
use actix_web::Error as ActixError;
use serde_json::Map;

use crate::capture::{debug_type_name, exception_value, Mechanism, MAX_CHAINED_ERRORS};
use crate::request::build_request_json;
use crate::scope::{run_with_scope, Scope, ScopeFutureExt};
use crate::util::display_text;
use crate::{Client, Level};

/// An [`actix_web::dev::Transform`] middleware that binds a per-request
/// [`Scope`] and captures 5xx [`actix_web::Error`] responses.
#[derive(Debug, Clone)]
pub struct Cronitor {
    client: Client,
}

impl Cronitor {
    /// Create a middleware configured with `client`.
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

impl<S, B> Transform<S, ServiceRequest> for Cronitor
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = ActixError>,
    S::Future: 'static,
{
    type Response = ServiceResponse<B>;
    type Error = ActixError;
    type Transform = CronitorMiddleware<S>;
    type InitError = ();
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ready(Ok(CronitorMiddleware {
            service,
            client: self.client.clone(),
        }))
    }
}

/// The middleware service created by [`Cronitor`].
#[derive(Debug)]
pub struct CronitorMiddleware<S> {
    service: S,
    client: Client,
}

impl<S, B> Service<ServiceRequest> for CronitorMiddleware<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = ActixError>,
    S::Future: 'static,
{
    type Response = ServiceResponse<B>;
    type Error = ActixError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>>>>;

    fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.service.poll_ready(cx)
    }

    fn call(&self, req: ServiceRequest) -> Self::Future {
        let client = self.client.clone();
        let mut scope = build_request_scope(&req, client.config().send_default_pii());
        let future = run_with_scope(&mut scope, || self.service.call(req));

        Box::pin(
            async move {
                let res = future.await;
                match &res {
                    Ok(response) if response.status().is_server_error() => {
                        if let Some(err) = response.response().error() {
                            capture_actix_error(&client, err);
                        }
                    }
                    Err(err) if err.error_response().status().is_server_error() => {
                        capture_actix_error(&client, err);
                    }
                    _ => {}
                }
                res
            }
            .bind_scope(scope),
        )
    }
}

fn build_request_scope(req: &ServiceRequest, send_default_pii: bool) -> Scope {
    let mut scope = Scope::current();
    let client_ip = req.peer_addr().map(|addr| addr.ip().to_string());
    let (scheme, host) = {
        let conn = req.connection_info();
        (conn.scheme().to_string(), conn.host().to_string())
    };
    let headers = req
        .headers()
        .iter()
        .map(|(k, v)| (k.as_str(), v.to_str().unwrap_or_default(), v.is_sensitive()));

    let request_json = build_request_json(
        req.method().as_str(),
        &scheme,
        (!host.is_empty()).then_some(host.as_str()),
        req.path(),
        req.uri().query(),
        headers,
        client_ip.as_deref(),
        send_default_pii,
    );
    scope.set_request(Some(request_json));
    scope.set_client_ip(if send_default_pii { client_ip } else { None });

    if let Some(pattern) = req.match_pattern() {
        scope.set_transaction(Some(format!("{} {pattern}", req.method())));
    }

    scope
}

fn capture_actix_error(client: &Client, err: &ActixError) {
    let inner = err.as_response_error();
    let mut values = vec![exception_value(
        &debug_type_name(inner),
        None,
        &display_text(inner),
        Mechanism::ACTIX,
        Vec::new(),
    )];
    let mut cause: Option<&(dyn StdError + 'static)> = StdError::source(err)
        .or_else(|| {
            err.as_error::<Box<dyn StdError + 'static>>()
                .and_then(|boxed| boxed.source())
        })
        .or_else(|| err.as_error::<std::io::Error>().and_then(StdError::source));
    while let Some(source) = cause.filter(|_| values.len() < MAX_CHAINED_ERRORS) {
        values.push(exception_value(
            &debug_type_name(source),
            None,
            &display_text(source),
            Mechanism::ACTIX,
            Vec::new(),
        ));
        cause = source.source();
    }
    values.reverse();
    client.capture_integration_event(Level::Error, None, None, Map::new(), Some(values));
}
