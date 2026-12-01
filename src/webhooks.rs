//! Optional HTTP ingress for Manifest-declared plugin Webhooks.

mod listener;
#[cfg(test)]
mod tests;

use std::{collections::BTreeMap, io, net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use bot_core::ShutdownSignal;
use futures_util::{StreamExt as _, stream};
use plugin_host::{PluginHostError, StoreError, WebhookDelivery};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::{
    net::TcpListener,
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
};
use tracing::{info, warn};
use uuid::Uuid;

use crate::plugin_management::PluginManager;

const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_IN_FLIGHT: usize = 16;
const MAX_CONNECTIONS: usize = 64;
const HEADER_TIMEOUT: Duration = Duration::from_secs(15);
const BODY_TIMEOUT: Duration = Duration::from_secs(5);
const STORE_RETRY_WINDOW: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
#[error("failed to bind webhooks.listen at {listen}: {source}")]
pub(crate) struct BindError {
    listen: SocketAddr,
    #[source]
    source: io::Error,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    pub(crate) listen: SocketAddr,
    pub(crate) entries: BTreeMap<String, Binding>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from(([127, 0, 0, 1], 52744)),
            entries: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    #[serde(default = "enabled_by_default")]
    enabled: bool,
    instance_id: String,
    hook_id: String,
    adapter_id: String,
    token_env: String,
}

const fn enabled_by_default() -> bool {
    true
}

impl Config {
    pub(crate) fn enabled(&self) -> bool {
        self.entries.values().any(|binding| binding.enabled)
    }

    pub(crate) async fn bind(&self) -> Result<Option<TcpListener>, BindError> {
        if self.enabled() {
            TcpListener::bind(self.listen)
                .await
                .map(Some)
                .map_err(|source| BindError {
                    listen: self.listen,
                    source,
                })
        } else {
            Ok(None)
        }
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        if !self.listen.ip().is_loopback() || self.listen.port() == 0 {
            return Err("webhooks.listen requires a loopback IP and non-zero port".to_owned());
        }
        if self.entries.len() > 64 {
            return Err("webhooks supports at most 64 entries".to_owned());
        }
        for (name, binding) in &self.entries {
            let valid_id = |id: &str| {
                !id.is_empty()
                    && id.len() <= 256
                    && !id.chars().any(|c| c.is_control() || c.is_whitespace())
            };
            let valid_token_env = binding
                .token_env
                .strip_prefix("BKMQB_WEBHOOK_TOKEN_")
                .is_some_and(|suffix| {
                    !suffix.is_empty()
                        && suffix.len() <= 64
                        && suffix.bytes().all(|byte| {
                            byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_'
                        })
                });
            if !plugin_api::is_valid_webhook_name(name)
                || !plugin_api::is_valid_webhook_name(&binding.hook_id)
                || !valid_id(&binding.instance_id)
                || !valid_id(&binding.adapter_id)
                || !valid_token_env
            {
                return Err(format!("invalid webhooks entry {name:?}"));
            }
        }
        Ok(())
    }
}

struct Route {
    binding: Binding,
    token: [u8; 32],
}

#[derive(Clone)]
struct Ingress {
    routes: Arc<BTreeMap<String, Route>>,
    slots: Arc<Semaphore>,
    jobs: mpsc::Sender<Admission>,
}

struct Admission {
    binding: Binding,
    entry: String,
    event_id: String,
    body: Value,
    receipt: oneshot::Sender<Result<(), StatusCode>>,
    _permit: OwnedSemaphorePermit,
}

pub(crate) async fn serve(
    config: Config,
    listener: Option<TcpListener>,
    manager: PluginManager,
    mut shutdown: ShutdownSignal,
    shutdown_timeout: Duration,
) -> io::Result<()> {
    let Some(listener) = listener else {
        shutdown.cancelled().await;
        return Ok(());
    };
    let routes = config
        .entries
        .into_iter()
        .filter(|(_, binding)| binding.enabled)
        .map(|(name, binding)| {
            let token = std::env::var(&binding.token_env)
                .ok()
                .filter(|token| {
                    (32..=256).contains(&token.len())
                        && token.bytes().all(|byte| byte.is_ascii_graphic())
                })
                .ok_or_else(|| {
                    io::Error::other(format!(
                        "webhook entry {name:?} requires a 32–256 character Bearer token in {}",
                        binding.token_env
                    ))
                })?;
            Ok((
                name,
                Route {
                    binding,
                    token: Sha256::digest(token.as_bytes()).into(),
                },
            ))
        })
        .collect::<io::Result<_>>()?;
    let (app, jobs) = router(routes);
    info!(listen = %config.listen, "plugin webhook server listening");
    let server = listener::serve(
        listener,
        app,
        shutdown.clone(),
        MAX_CONNECTIONS,
        HEADER_TIMEOUT,
    );
    let stop_delivery = shutdown.clone();
    let worker = async move {
        run_jobs(manager, jobs, stop_delivery).await;
        Ok(())
    };
    let run = async { tokio::try_join!(server, worker).map(|((), ())| ()) };
    tokio::pin!(run);
    tokio::select! {
        result = &mut run => result,
        () = shutdown.cancelled() => tokio::time::timeout(shutdown_timeout, &mut run).await
            .map_err(|_| io::Error::other("plugin webhook shutdown timed out"))?,
    }
}

fn router(routes: BTreeMap<String, Route>) -> (Router, mpsc::Receiver<Admission>) {
    let (jobs, pending) = mpsc::channel(MAX_IN_FLIGHT);
    let app = Router::new()
        .route("/hooks/{name}", post(accept))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(Ingress {
            routes: Arc::new(routes),
            slots: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
            jobs,
        });
    (app, pending)
}

async fn run_jobs(
    manager: PluginManager,
    jobs: mpsc::Receiver<Admission>,
    shutdown: ShutdownSignal,
) {
    stream::unfold(jobs, |mut jobs| async {
        jobs.recv().await.map(|job| (job, jobs))
    })
    .for_each_concurrent(MAX_IN_FLIGHT, |incoming| async {
        let result = admit(&manager, &incoming).await;
        let _ = incoming
            .receipt
            .send(result.as_ref().map(|_| ()).map_err(|status| *status));
        if let Ok(Some(job)) = result {
            dispatch(manager.clone(), job, shutdown.clone()).await;
        }
    })
    .await;
}

async fn admit(
    manager: &PluginManager,
    incoming: &Admission,
) -> Result<Option<WebhookDelivery>, StatusCode> {
    let binding = &incoming.binding;
    let host = manager
        .webhook_host()
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    host.enqueue_webhook(
        &binding.instance_id,
        &binding.hook_id,
        &binding.adapter_id,
        &incoming.entry,
        &incoming.event_id,
        &incoming.body,
    )
    .await
    .map_err(|error| match error {
        PluginHostError::WebhookUnavailable => StatusCode::NOT_FOUND,
        PluginHostError::WebhookBodyTooDeep => StatusCode::UNPROCESSABLE_ENTITY,
        PluginHostError::Store(StoreError::WebhookEventConflict) => StatusCode::CONFLICT,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    })
}

async fn dispatch(manager: PluginManager, mut job: WebhookDelivery, mut shutdown: ShutdownSignal) {
    let mut delay = Duration::from_millis(25);
    let mut lifecycle_retries = 0;
    let mut store_deadline = None;
    loop {
        let runtime = tokio::runtime::Handle::current();
        let snapshot = manager.clone();
        let mut stop = shutdown.clone();
        let attempt = tokio::task::spawn_blocking(move || {
            let current_host = || {
                snapshot
                    .webhook_host()
                    .map_err(|_| PluginHostError::Store(StoreError::Poisoned))
            };
            let result = runtime.block_on(async {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => None,
                    result = job.deliver(current_host) => Some(result),
                }
            });
            (job, result)
        })
        .await;
        let Ok((claimed, result)) = attempt else {
            warn!("plugin webhook delivery worker failed");
            return;
        };
        job = claimed;
        let Some(result) = result else {
            return;
        };
        match result {
            Ok(()) => return,
            Err(PluginHostError::Store(error)) if error.is_transient() => {
                let now = tokio::time::Instant::now();
                if now
                    >= *store_deadline.get_or_insert_with(|| {
                        warn!(
                            ?job,
                            "waiting to retry plugin webhook delivery after storage failure"
                        );
                        now + STORE_RETRY_WINDOW
                    })
                {
                    break;
                }
            }
            Err(PluginHostError::WebhookBusy | PluginHostError::WebhookUnavailable)
                if lifecycle_retries < 2 =>
            {
                lifecycle_retries += 1;
            }
            Err(_) => break,
        }
        tokio::select! {
            () = shutdown.cancelled() => return,
            () = tokio::time::sleep(delay) => {},
        }
        delay = (delay * 2).min(Duration::from_secs(2));
    }
    warn!(
        ?job,
        "plugin webhook delivery deferred for durable recovery"
    );
    let result = tokio::task::spawn_blocking(move || {
        let host = manager
            .webhook_host()
            .map_err(|_| PluginHostError::Store(StoreError::Poisoned))?;
        job.defer(&host)
    })
    .await;
    if !matches!(result, Ok(Ok(()))) {
        warn!("unable to release webhook claim before recovery");
    }
}

async fn accept(
    State(ingress): State<Ingress>,
    Path(name): Path<String>,
    request: Request,
) -> Response {
    let Some(route) = ingress.routes.get(&name) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let auth = single_header(request.headers(), header::AUTHORIZATION.as_str())
        .ok()
        .flatten()
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, token)| scheme.eq_ignore_ascii_case("bearer") && token.len() <= 256);
    if !auth.is_some_and(|(_, token)| {
        let supplied: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        bool::from(supplied.ct_eq(&route.token))
    }) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response();
    }
    submit(&ingress, &route.binding, name, request)
        .await
        .into_response()
}

async fn submit(
    ingress: &Ingress,
    binding: &Binding,
    name: String,
    request: Request,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    let content_type = single_header(request.headers(), header::CONTENT_TYPE.as_str())?
        .and_then(|value| value.split(';').next())
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/json"));
    if !content_type {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let event_id = match single_header(request.headers(), "idempotency-key")? {
        None => format!("webhook/{name}/{}", Uuid::new_v4()),
        Some(key)
            if !key.is_empty() && key.len() <= 128 && key.bytes().all(|b| b.is_ascii_graphic()) =>
        {
            let mut hash = Sha256::new();
            for part in [&binding.hook_id, &binding.adapter_id, key] {
                hash.update(part.as_bytes());
                hash.update([0]);
            }
            format!("webhook/{name}/{}", hex::encode(hash.finalize()))
        }
        Some(_) => return Err(StatusCode::BAD_REQUEST),
    };
    let slot = Arc::clone(&ingress.slots)
        .try_acquire_owned()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let Json(body) = tokio::time::timeout(BODY_TIMEOUT, Json::from_request(request, &()))
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(|error| error.status())?;
    let (receipt, admitted) = oneshot::channel();
    ingress
        .jobs
        .try_send(Admission {
            binding: binding.clone(),
            entry: name,
            event_id: event_id.clone(),
            body,
            receipt,
            _permit: slot,
        })
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    admitted
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)??;
    Ok((StatusCode::ACCEPTED, Json(json!({"event_id": event_id}))))
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, StatusCode> {
    let all = headers.get_all(name);
    let mut values = all.iter();
    let value = values
        .next()
        .map(|value| value.to_str())
        .transpose()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if values.next().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(value)
}
