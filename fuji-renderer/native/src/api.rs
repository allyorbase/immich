use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, Result};
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Json, Path as AxumPath, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::config::RendererConfig;
use crate::engine::{NativeRenderer, RenderedPreview};
use crate::models::{
    CleanupRequest, CleanupResponse, ErrorResponse, PingResponse, PrepareRequest, PreviewRequest,
    RenderRequest, RequestStatus, PROFILE_SLUGS,
};
use crate::path_policy::{
    canonical_cleanup_path, canonical_input, canonical_render_outputs, CanonicalRenderOutputs,
    OutputKey,
};

pub const PROCESS_MODEL: &str = "lightroom-pv2012-independent-v6";
// Immich validates rendererVersion as the process-model compatibility key.
// Keep implementation/release identity separate in rendererRelease.
pub const RENDERER_VERSION: &str = PROCESS_MODEL;
pub const RENDERER_RELEASE: &str = "native-x100vi-camera-color-v4";
const REQUEST_ID_HEADER: &str = "x-request-id";
const FUJI_REQUEST_ID_HEADER: &str = "x-fuji-request-id";
const FUJI_RECIPE_REVISION_HEADER: &str = "x-fuji-recipe-revision";
const FUJI_IMAGE_WIDTH_HEADER: &str = "x-fuji-image-width";
const FUJI_IMAGE_HEIGHT_HEADER: &str = "x-fuji-image-height";
const CORE_NOT_CONNECTED: &str = "native render core is not connected";

#[derive(Debug, Clone, Copy)]
struct RequestId(Uuid);

#[derive(Debug)]
struct InFlight {
    request_id: Uuid,
    revision: String,
    cancellation: CancellationToken,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum RequestKey {
    Commit(OutputKey),
    Prepare(Uuid),
    Preview(Uuid),
}

#[derive(Debug, Default)]
struct CoordinatorInner {
    entries: HashMap<RequestKey, InFlight>,
    order: VecDeque<(RequestKey, Uuid)>,
}

#[derive(Debug)]
pub struct RenderTicket {
    pub request_id: Uuid,
    pub revision: String,
    key: RequestKey,
    cancellation: CancellationToken,
}

impl RenderTicket {
    pub fn cancellation(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }
}

#[derive(Debug)]
pub struct RequestCoordinator {
    maximum_entries: usize,
    inner: Mutex<CoordinatorInner>,
}

impl RequestCoordinator {
    pub fn new(maximum_entries: usize) -> Self {
        assert!(maximum_entries > 0, "coordinator capacity must be nonzero");
        Self {
            maximum_entries,
            inner: Mutex::new(CoordinatorInner::default()),
        }
    }

    pub fn claim(&self, key: OutputKey, revision: String, request_id: Uuid) -> RenderTicket {
        self.claim_key(RequestKey::Commit(key), revision, request_id)
    }

    pub fn claim_preview(
        &self,
        source_id: Uuid,
        revision: String,
        request_id: Uuid,
    ) -> RenderTicket {
        self.claim_key(RequestKey::Preview(source_id), revision, request_id)
    }

    pub fn claim_prepare(
        &self,
        source_id: Uuid,
        revision: String,
        request_id: Uuid,
    ) -> RenderTicket {
        self.claim_key(RequestKey::Prepare(source_id), revision, request_id)
    }

    fn claim_key(&self, key: RequestKey, revision: String, request_id: Uuid) -> RenderTicket {
        let cancellation = CancellationToken::new();
        let mut inner = self.lock();
        if let Some(previous) = inner.entries.remove(&key) {
            previous.cancellation.cancel();
        }
        inner.order.retain(|(existing_key, _)| existing_key != &key);
        inner.entries.insert(
            key.clone(),
            InFlight {
                request_id,
                revision: revision.clone(),
                cancellation: cancellation.clone(),
            },
        );
        inner.order.push_back((key.clone(), request_id));
        while inner.entries.len() > self.maximum_entries {
            let Some((oldest_key, oldest_id)) = inner.order.pop_front() else {
                break;
            };
            if inner.entries.get(&oldest_key).map(|entry| entry.request_id) == Some(oldest_id) {
                if let Some(evicted) = inner.entries.remove(&oldest_key) {
                    evicted.cancellation.cancel();
                }
            }
        }
        RenderTicket {
            request_id,
            revision,
            key,
            cancellation,
        }
    }

    pub fn is_current(&self, ticket: &RenderTicket) -> bool {
        let inner = self.lock();
        inner
            .entries
            .get(&ticket.key)
            .map(|entry| entry.request_id == ticket.request_id && entry.revision == ticket.revision)
            == Some(true)
    }

    pub fn finish(&self, ticket: &RenderTicket) {
        let mut inner = self.lock();
        let is_current =
            inner.entries.get(&ticket.key).map(|entry| entry.request_id) == Some(ticket.request_id);
        if is_current {
            inner.entries.remove(&ticket.key);
            inner
                .order
                .retain(|(key, request_id)| key != &ticket.key || *request_id != ticket.request_id);
        }
    }

    fn lock(&self) -> MutexGuard<'_, CoordinatorInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[derive(Debug)]
struct RenderScheduler {
    admitted: Arc<Semaphore>,
    preview_workers: Arc<Semaphore>,
    export_workers: Arc<Semaphore>,
    core_worker: Arc<Semaphore>,
}

#[derive(Debug)]
struct WorkPermit {
    _admitted: OwnedSemaphorePermit,
    _worker: OwnedSemaphorePermit,
    _core: OwnedSemaphorePermit,
}

fn spawn_exclusive_core<Work, Output>(
    permit: WorkPermit,
    work: Work,
) -> tokio::task::JoinHandle<Output>
where
    Work: FnOnce() -> Output + Send + 'static,
    Output: Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        // A dropped JoinHandle detaches blocking work. Owning the permit in
        // this closure, rather than in the Axum handler, prevents another
        // OpenCV-backed core call from overlapping after client disconnect.
        let _permit = permit;
        work()
    })
}

#[derive(Debug)]
struct CancelOnDrop {
    cancellation: CancellationToken,
    armed: bool,
}

impl CancelOnDrop {
    fn new(cancellation: CancellationToken) -> Self {
        Self {
            cancellation,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.cancellation.cancel();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScheduleError {
    Cancelled,
    Saturated,
    Closed,
}

impl RenderScheduler {
    fn new(config: &crate::config::WorkerPoolConfig) -> Self {
        Self {
            admitted: Arc::new(Semaphore::new(config.queue_capacity())),
            preview_workers: Arc::new(Semaphore::new(config.preview_workers())),
            export_workers: Arc::new(Semaphore::new(config.export_workers())),
            // The hash-pinned OpenCV bridges temporarily alter process-global
            // thread/OpenCL state. Never overlap two renderer-core calls,
            // including one preview and one full export.
            core_worker: Arc::new(Semaphore::new(1)),
        }
    }

    async fn acquire_export(
        &self,
        cancellation: &CancellationToken,
    ) -> std::result::Result<WorkPermit, ScheduleError> {
        self.acquire(cancellation, Arc::clone(&self.export_workers))
            .await
    }

    #[allow(dead_code)]
    async fn acquire_preview(
        &self,
        cancellation: &CancellationToken,
    ) -> std::result::Result<WorkPermit, ScheduleError> {
        self.acquire(cancellation, Arc::clone(&self.preview_workers))
            .await
    }

    async fn acquire(
        &self,
        cancellation: &CancellationToken,
        workers: Arc<Semaphore>,
    ) -> std::result::Result<WorkPermit, ScheduleError> {
        let admitted =
            Arc::clone(&self.admitted)
                .try_acquire_owned()
                .map_err(|error| match error {
                    tokio::sync::TryAcquireError::Closed => ScheduleError::Closed,
                    tokio::sync::TryAcquireError::NoPermits => ScheduleError::Saturated,
                })?;
        let worker = tokio::select! {
            () = cancellation.cancelled() => return Err(ScheduleError::Cancelled),
            permit = workers.acquire_owned() => permit.map_err(|_| ScheduleError::Closed)?,
        };
        if cancellation.is_cancelled() {
            return Err(ScheduleError::Cancelled);
        }
        let core = tokio::select! {
            () = cancellation.cancelled() => return Err(ScheduleError::Cancelled),
            permit = Arc::clone(&self.core_worker).acquire_owned() => {
                permit.map_err(|_| ScheduleError::Closed)?
            },
        };
        if cancellation.is_cancelled() {
            return Err(ScheduleError::Cancelled);
        }
        Ok(WorkPermit {
            _admitted: admitted,
            _worker: worker,
            _core: core,
        })
    }
}

#[derive(Debug, Clone)]
pub struct AppState {
    config: Arc<RendererConfig>,
    core: Option<Arc<NativeRenderer>>,
    coordinator: Arc<RequestCoordinator>,
    scheduler: Arc<RenderScheduler>,
}

impl AppState {
    pub fn new(config: RendererConfig, core: Option<Arc<NativeRenderer>>) -> Self {
        let coordinator_entries = config.coordinator_entries;
        let scheduler = RenderScheduler::new(&config.workers);
        Self {
            config: Arc::new(config),
            core,
            coordinator: Arc::new(RequestCoordinator::new(coordinator_entries)),
            scheduler: Arc::new(scheduler),
        }
    }
}

#[cfg(test)]
pub fn router(config: RendererConfig) -> Router {
    router_with_core(config, None)
}

fn router_with_core(config: RendererConfig, core: Option<Arc<NativeRenderer>>) -> Router {
    Router::new()
        .route("/ping", get(ping))
        .route("/prepare", post(prepare))
        .route("/preview", post(preview))
        .route("/render", post(render))
        .route("/cleanup", post(cleanup))
        .route("/requests/:id", get(request_status))
        .route("/requests/:id/cancel", post(cancel_request))
        .with_state(AppState::new(config, core))
        .layer(middleware::from_fn(request_id_middleware))
}

async fn request_id_middleware(mut request: Request, next: Next) -> Response {
    let request_id = RequestId(Uuid::new_v4());
    request.extensions_mut().insert(request_id);
    let mut response = next.run(request).await;
    let value = HeaderValue::from_str(&request_id.0.to_string()).expect("UUID header value");
    response.headers_mut().insert(REQUEST_ID_HEADER, value);
    response
}

async fn ping(State(state): State<AppState>) -> Response {
    match state.config.profile_root.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            Json(PingResponse {
                status: "ok",
                renderer_version: RENDERER_VERSION,
                renderer_release: RENDERER_RELEASE,
                profile_count: PROFILE_SLUGS.len(),
            })
            .into_response()
        }
        Ok(_) => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "profile root is not a non-symlink directory",
        ),
        Err(error) => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("profile root is unavailable: {error}"),
        ),
    }
}

async fn prepare(
    State(state): State<AppState>,
    payload: std::result::Result<Json<PrepareRequest>, JsonRejection>,
) -> Response {
    let request = match payload {
        Ok(Json(request)) => request,
        Err(error) => return error_response(StatusCode::UNPROCESSABLE_ENTITY, error.body_text()),
    };
    if let Err(error) = request.validate() {
        return error_response(StatusCode::UNPROCESSABLE_ENTITY, error.to_string());
    }
    let input_roots = state.config.input_roots.clone();
    let input_path = request.input_path.clone();
    let input =
        match tokio::task::spawn_blocking(move || canonical_input(&input_path, &input_roots)).await
        {
            Ok(Ok(input)) => input,
            Ok(Err(error)) => {
                return error_response(StatusCode::UNPROCESSABLE_ENTITY, error.to_string())
            }
            Err(error) => {
                tracing::error!(%error, "prepare path validation task failed");
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Fuji RAW prepare validation failed",
                );
            }
        };
    let Some(core) = state.core.clone() else {
        return error_response(StatusCode::NOT_IMPLEMENTED, CORE_NOT_CONNECTED);
    };
    let internal_request_id = Uuid::new_v4();
    let ticket = Arc::new(state.coordinator.claim_prepare(
        request.source_id,
        format!(
            "prepare:{}:{}",
            request.source_checksum, request.max_long_edge
        ),
        internal_request_id,
    ));
    let mut disconnect_guard = CancelOnDrop::new(ticket.cancellation());
    let scheduling = state
        .scheduler
        .acquire_preview(&ticket.cancellation())
        .await;
    let response = match scheduling {
        Ok(permit) if state.coordinator.is_current(&ticket) && !ticket.is_cancelled() => {
            let prepare_ticket = Arc::clone(&ticket);
            match spawn_exclusive_core(permit, move || {
                let cancellation = prepare_ticket.cancellation();
                core.prepare_preview(&request, &input, || cancellation.is_cancelled())
            })
            .await
            {
                Ok(Ok(prepared))
                    if !ticket.is_cancelled() && state.coordinator.is_current(&ticket) =>
                {
                    Json(prepared).into_response()
                }
                Ok(Ok(_)) => error_response(
                    StatusCode::CONFLICT,
                    "preview preparation was superseded by a newer request",
                ),
                Ok(Err(error))
                    if ticket.is_cancelled() || !state.coordinator.is_current(&ticket) =>
                {
                    tracing::info!(%error, "native preview preparation was superseded");
                    error_response(
                        StatusCode::CONFLICT,
                        "preview preparation was superseded by a newer request",
                    )
                }
                Ok(Err(error)) => {
                    tracing::error!(%error, "native Fuji RAW preparation failed");
                    error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Fuji RAW preparation failed",
                    )
                }
                Err(error) => {
                    tracing::error!(%error, "native preparation task failed");
                    error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Fuji RAW preparation failed",
                    )
                }
            }
        }
        Ok(_) | Err(ScheduleError::Cancelled) => error_response(
            StatusCode::CONFLICT,
            "preview preparation was superseded by a newer request",
        ),
        Err(ScheduleError::Saturated) => {
            error_response(StatusCode::TOO_MANY_REQUESTS, "render queue is full")
        }
        Err(ScheduleError::Closed) => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "render scheduler is shutting down",
        ),
    };
    disconnect_guard.disarm();
    state.coordinator.finish(&ticket);
    response
}

async fn preview(
    State(state): State<AppState>,
    payload: std::result::Result<Json<PreviewRequest>, JsonRejection>,
) -> Response {
    let request = match payload {
        Ok(Json(request)) => request,
        Err(error) => return error_response(StatusCode::UNPROCESSABLE_ENTITY, error.body_text()),
    };
    if let Err(error) = request.validate() {
        return with_fuji_request_id(
            error_response(StatusCode::UNPROCESSABLE_ENTITY, error.to_string()),
            request.request_id,
        );
    }
    let request_id = request.request_id;
    let source_id = request.source_id;
    let recipe_revision = request.recipe_revision.clone();
    let input_roots = state.config.input_roots.clone();
    let input_path = request.input_path.clone();
    let input =
        match tokio::task::spawn_blocking(move || canonical_input(&input_path, &input_roots)).await
        {
            Ok(Ok(input)) => input,
            Ok(Err(error)) => {
                return with_fuji_request_id(
                    error_response(StatusCode::UNPROCESSABLE_ENTITY, error.to_string()),
                    request_id,
                )
            }
            Err(error) => {
                tracing::error!(%error, "preview path validation task failed");
                return with_fuji_request_id(
                    error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Fuji RAW preview validation failed",
                    ),
                    request_id,
                );
            }
        };
    let Some(core) = state.core.clone() else {
        return with_fuji_request_id(
            error_response(StatusCode::NOT_IMPLEMENTED, CORE_NOT_CONNECTED),
            request_id,
        );
    };

    let ticket = Arc::new(state.coordinator.claim_preview(
        source_id,
        recipe_revision.clone(),
        request_id,
    ));
    // Axum drops this handler future when the proxy/browser disconnects. Tie
    // that lifecycle to the cooperative token observed by queued work and by
    // every render stage, including the otherwise-uninterruptible
    // `spawn_blocking` closure once it reaches its next cancellation gate.
    let mut disconnect_guard = CancelOnDrop::new(ticket.cancellation());
    let scheduling = state
        .scheduler
        .acquire_preview(&ticket.cancellation())
        .await;
    let response = match scheduling {
        Ok(permit) if state.coordinator.is_current(&ticket) && !ticket.is_cancelled() => {
            let render_ticket = Arc::clone(&ticket);
            match spawn_exclusive_core(permit, move || {
                let cancellation = render_ticket.cancellation();
                core.render_preview(&request, &input, || cancellation.is_cancelled())
            })
            .await
            {
                Ok(Ok(rendered))
                    if !ticket.is_cancelled() && state.coordinator.is_current(&ticket) =>
                {
                    preview_response(rendered, &recipe_revision)
                }
                Ok(Ok(_)) => error_response(
                    StatusCode::CONFLICT,
                    "preview was superseded by a newer request",
                ),
                Ok(Err(error))
                    if ticket.is_cancelled() || !state.coordinator.is_current(&ticket) =>
                {
                    tracing::info!(%error, "native preview was superseded");
                    error_response(
                        StatusCode::CONFLICT,
                        "preview was superseded by a newer request",
                    )
                }
                Ok(Err(error)) => {
                    tracing::error!(%error, "native Fuji RAW preview failed");
                    error_response(StatusCode::INTERNAL_SERVER_ERROR, "Fuji RAW preview failed")
                }
                Err(error) => {
                    tracing::error!(%error, "native preview task failed");
                    error_response(StatusCode::INTERNAL_SERVER_ERROR, "Fuji RAW preview failed")
                }
            }
        }
        Ok(_) | Err(ScheduleError::Cancelled) => error_response(
            StatusCode::CONFLICT,
            "preview was superseded by a newer request",
        ),
        Err(ScheduleError::Saturated) => {
            error_response(StatusCode::TOO_MANY_REQUESTS, "render queue is full")
        }
        Err(ScheduleError::Closed) => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "render scheduler is shutting down",
        ),
    };
    disconnect_guard.disarm();
    state.coordinator.finish(&ticket);
    with_fuji_request_id(response, request_id)
}

async fn request_status(AxumPath(_request_id): AxumPath<Uuid>) -> Response {
    let status: Option<RequestStatus> = None;
    match status {
        Some(status) => Json(status).into_response(),
        None => error_response(StatusCode::NOT_FOUND, "render request was not found"),
    }
}

async fn cancel_request(AxumPath(_request_id): AxumPath<Uuid>) -> Response {
    error_response(StatusCode::NOT_FOUND, "render request was not found")
}

async fn render(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    payload: std::result::Result<Json<RenderRequest>, JsonRejection>,
) -> Response {
    let request = match payload {
        Ok(Json(request)) => request,
        Err(error) => return error_response(StatusCode::UNPROCESSABLE_ENTITY, error.body_text()),
    };
    if let Err(error) = request.validate() {
        return error_response(StatusCode::UNPROCESSABLE_ENTITY, error.to_string());
    }
    let request_for_paths = request.clone();
    let input_roots = state.config.input_roots.clone();
    let output_root = state.config.output_root.clone();
    let paths = tokio::task::spawn_blocking(move || {
        let input = canonical_input(&request_for_paths.input_path, &input_roots)?;
        let outputs = canonical_render_outputs(&request_for_paths, &output_root)?;
        Ok::<_, crate::path_policy::PathPolicyError>((input, outputs))
    })
    .await;
    let (input, outputs) = match paths {
        Ok(Ok(paths)) => paths,
        Ok(Err(error)) => {
            return error_response(StatusCode::UNPROCESSABLE_ENTITY, error.to_string())
        }
        Err(error) => {
            tracing::error!(%error, "path validation task failed");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Fuji RAW render validation failed",
            );
        }
    };
    render_claimed(&state, request, input, outputs, request_id).await
}

async fn render_claimed(
    state: &AppState,
    request: RenderRequest,
    input: std::path::PathBuf,
    outputs: CanonicalRenderOutputs,
    request_id: RequestId,
) -> Response {
    let ticket = Arc::new(state.coordinator.claim(
        outputs.key(),
        request.render_revision.clone(),
        request_id.0,
    ));
    let scheduling = state.scheduler.acquire_export(&ticket.cancellation()).await;
    let response = match scheduling {
        Ok(permit) if state.coordinator.is_current(&ticket) && !ticket.is_cancelled() => {
            let Some(core) = state.core.clone() else {
                state.coordinator.finish(&ticket);
                return error_response(StatusCode::NOT_IMPLEMENTED, CORE_NOT_CONNECTED);
            };
            let coordinator = Arc::clone(&state.coordinator);
            let render_ticket = Arc::clone(&ticket);
            match spawn_exclusive_core(permit, move || {
                let cancellation = render_ticket.cancellation();
                let staged =
                    core.stage_commit(&request, &input, &outputs, || cancellation.is_cancelled())?;
                staged.publish(|| {
                    !render_ticket.is_cancelled() && coordinator.is_current(&render_ticket)
                })
            })
            .await
            {
                Ok(Ok(rendered)) => Json(rendered).into_response(),
                Ok(Err(error))
                    if ticket.is_cancelled() || !state.coordinator.is_current(&ticket) =>
                {
                    tracing::info!(%error, "native render was superseded");
                    error_response(
                        StatusCode::CONFLICT,
                        "render was superseded by a newer request",
                    )
                }
                Ok(Err(error)) => {
                    tracing::error!(%error, "native Fuji RAW rendering failed");
                    error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Fuji RAW rendering failed",
                    )
                }
                Err(error) => {
                    tracing::error!(%error, "native render task failed");
                    error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Fuji RAW rendering failed",
                    )
                }
            }
        }
        Ok(_) | Err(ScheduleError::Cancelled) => error_response(
            StatusCode::CONFLICT,
            "render was superseded by a newer request",
        ),
        Err(ScheduleError::Saturated) => {
            error_response(StatusCode::TOO_MANY_REQUESTS, "render queue is full")
        }
        Err(ScheduleError::Closed) => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "render scheduler is shutting down",
        ),
    };
    state.coordinator.finish(&ticket);
    response
}

async fn cleanup(
    State(state): State<AppState>,
    payload: std::result::Result<Json<CleanupRequest>, JsonRejection>,
) -> Response {
    let request = match payload {
        Ok(Json(request)) => request,
        Err(error) => return error_response(StatusCode::UNPROCESSABLE_ENTITY, error.body_text()),
    };
    if let Err(error) = request.validate() {
        return error_response(StatusCode::UNPROCESSABLE_ENTITY, error.to_string());
    }
    let output_root = state.config.output_root.clone();
    let cleanup =
        tokio::task::spawn_blocking(move || remove_paths(&request.paths, &output_root)).await;
    match cleanup {
        Ok(Ok(response)) => Json(response).into_response(),
        Ok(Err(CleanupFailure::Policy(error))) => {
            error_response(StatusCode::UNPROCESSABLE_ENTITY, error.to_string())
        }
        Ok(Err(CleanupFailure::Io(error))) => {
            tracing::error!(%error, "Fuji derivative cleanup failed");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Fuji derivative cleanup failed",
            )
        }
        Err(error) => {
            tracing::error!(%error, "cleanup task failed");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Fuji derivative cleanup failed",
            )
        }
    }
}

#[derive(Debug)]
enum CleanupFailure {
    Policy(crate::path_policy::PathPolicyError),
    Io(anyhow::Error),
}

fn remove_paths(
    paths: &[String],
    output_root: &Path,
) -> std::result::Result<CleanupResponse, CleanupFailure> {
    let canonical = paths
        .iter()
        .map(|path| canonical_cleanup_path(path, output_root))
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(CleanupFailure::Policy)?;
    let mut removed_paths = Vec::new();
    let mut missing_paths = Vec::new();
    for path in canonical {
        match fs::remove_file(&path) {
            Ok(()) => removed_paths.push(path_string(&path).map_err(CleanupFailure::Io)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                missing_paths.push(path_string(&path).map_err(CleanupFailure::Io)?);
            }
            Err(error) => {
                return Err(CleanupFailure::Io(
                    anyhow::Error::new(error)
                        .context(format!("cannot remove derivative {}", path.display())),
                ));
            }
        }
    }
    Ok(CleanupResponse {
        removed_paths,
        missing_paths,
    })
}

fn path_string(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .with_context(|| format!("path is not valid UTF-8: {}", path.display()))
}

fn error_response(status: StatusCode, detail: impl Into<String>) -> Response {
    (
        status,
        Json(ErrorResponse {
            detail: detail.into(),
        }),
    )
        .into_response()
}

fn preview_response(rendered: RenderedPreview, recipe_revision: &str) -> Response {
    let mut response = rendered.jpeg.into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store, no-transform"),
    );
    headers.insert(
        FUJI_RECIPE_REVISION_HEADER,
        HeaderValue::from_str(recipe_revision)
            .expect("validated recipe revision is a header value"),
    );
    headers.insert(
        FUJI_IMAGE_WIDTH_HEADER,
        HeaderValue::from_str(&rendered.width.to_string()).expect("u32 width is a header value"),
    );
    headers.insert(
        FUJI_IMAGE_HEIGHT_HEADER,
        HeaderValue::from_str(&rendered.height.to_string()).expect("u32 height is a header value"),
    );
    response
}

fn with_fuji_request_id(mut response: Response, request_id: Uuid) -> Response {
    let value = HeaderValue::from_str(&request_id.to_string()).expect("UUID header value");
    response.headers_mut().insert(FUJI_REQUEST_ID_HEADER, value);
    response
}

pub fn read_cli_render_request(path: &Path, config: &RendererConfig) -> Result<RenderRequest> {
    let bytes = fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    let request: RenderRequest = serde_json::from_slice(&bytes)
        .context("request JSON does not match the render contract")?;
    request.validate()?;
    canonical_input(&request.input_path, &config.input_roots)?;
    canonical_render_outputs(&request, &config.output_root)?;
    Ok(request)
}

pub fn run_cli_render(path: &Path, config: &RendererConfig) -> Result<()> {
    let request = read_cli_render_request(path, config)?;
    let input = canonical_input(&request.input_path, &config.input_roots)?;
    let outputs = canonical_render_outputs(&request, &config.output_root)?;
    let core = NativeRenderer::load(config)?;
    let staged = core.stage_commit(&request, &input, &outputs, || false)?;
    let response = staged.publish(|| true)?;
    serde_json::to_writer(std::io::stdout().lock(), &response)
        .context("cannot write render response JSON")?;
    println!();
    Ok(())
}

pub async fn serve(config: RendererConfig) -> Result<()> {
    let bind = config.bind;
    let core = Arc::new(NativeRenderer::load(&config)?);
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("cannot bind renderer to {bind}"))?;
    tracing::info!(%bind, process_model = PROCESS_MODEL, "native Fuji renderer listening");
    axum::serve(listener, router_with_core(config, Some(core)))
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("native Fuji renderer server failed")
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let terminate = async {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut signal) => {
                    signal.recv().await;
                }
                Err(error) => {
                    tracing::error!(%error, "failed to install SIGTERM handler");
                    std::future::pending::<()>().await;
                }
            }
        };
        tokio::select! {
            result = tokio::signal::ctrl_c() => {
                if let Err(error) = result {
                    tracing::error!(%error, "failed to install Ctrl-C handler");
                }
            }
            () = terminate => {}
        }
    }
    #[cfg(not(unix))]
    if let Err(error) = tokio::signal::ctrl_c().await {
        tracing::error!(%error, "failed to install Ctrl-C handler");
    }
    tracing::info!("shutdown requested");
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::response::Response;
    use http_body_util::BodyExt;
    use serde_json::{json, Value};
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::{
        preview_response, router, spawn_exclusive_core, CancelOnDrop, RenderScheduler,
        RequestCoordinator, ScheduleError, PROCESS_MODEL, RENDERER_RELEASE, RENDERER_VERSION,
    };
    use crate::config::{MemoryConfig, NativeLibraryConfig, RendererConfig, WorkerPoolConfig};
    use crate::engine::RenderedPreview;
    use crate::path_policy::OutputKey;

    const ASSET: &str = "01234567-89ab-4cde-8fab-0123456789ab";

    fn fixture() -> (TempDir, RendererConfig, Value) {
        let temporary = TempDir::new().expect("temporary directory");
        let input_root = temporary.path().join("input");
        let output_root = temporary.path().join("output");
        let cache_root = temporary.path().join("cache");
        let profile_root = temporary.path().join("profiles");
        fs::create_dir(&input_root).expect("input root");
        fs::create_dir(&output_root).expect("output root");
        fs::create_dir(&cache_root).expect("cache root");
        fs::create_dir(&profile_root).expect("profile root");
        let library_fixture = temporary.path().join("native-library.so");
        fs::write(&library_fixture, b"test library fixture").expect("library fixture");
        let source = input_root.join("image.RAF");
        fs::write(&source, b"FUJIFILMCCD-RAW test").expect("RAF fixture");
        let revision = "a".repeat(64);
        let request = json!({
            "inputPath": source,
            "profileSlug": "nostalgic-neg",
            "renderRevision": revision,
            "settings": {},
            "outputs": {
                "fullSizePath": output_root.join(format!("{ASSET}_fullsize_fuji_{}_edited.jpeg", "a".repeat(64))),
                "previewPath": output_root.join(format!("{ASSET}_preview_fuji_{}_edited.jpeg", "a".repeat(64))),
                "thumbnailPath": output_root.join(format!("{ASSET}_thumbnail_fuji_{}_edited.webp", "a".repeat(64)))
            },
            "image": {
                "preview": {"format": "jpeg", "quality": 80, "size": 1440},
                "thumbnail": {"format": "webp", "quality": 80, "size": 250}
            }
        });
        let config = RendererConfig {
            input_roots: vec![input_root],
            output_root,
            cache_root,
            profile_root,
            libraries: NativeLibraryConfig {
                libraw: library_fixture.clone(),
                turbojpeg: library_fixture.clone(),
                webp: library_fixture,
            },
            bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            workers: WorkerPoolConfig::new(1, 1, 2).expect("workers"),
            memory: MemoryConfig::default(),
            coordinator_entries: 16,
        };
        (temporary, config, request)
    }

    async fn response_json(response: Response) -> Value {
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        serde_json::from_slice(&bytes).expect("JSON response")
    }

    #[tokio::test]
    async fn ping_matches_the_existing_contract_and_has_request_id() {
        let (_temporary, config, _) = fixture();
        let response = router(config)
            .oneshot(Request::get("/ping").body(Body::empty()).expect("request"))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().contains_key("x-request-id"));
        let body = response_json(response).await;
        assert_eq!(body["status"], "ok");
        assert_eq!(body["rendererVersion"], PROCESS_MODEL);
        assert_eq!(RENDERER_VERSION, PROCESS_MODEL);
        assert_eq!(body["rendererRelease"], RENDERER_RELEASE);
        assert_eq!(body["profileCount"], 20);
    }

    #[tokio::test]
    async fn render_validates_then_fails_explicitly_until_core_is_wired() {
        let (_temporary, config, request) = fixture();
        let response = router(config)
            .oneshot(
                Request::post("/render")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&request).expect("request JSON"),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        assert!(response.headers().contains_key("x-request-id"));
        assert_eq!(
            response_json(response).await["detail"],
            "native render core is not connected"
        );
    }

    #[tokio::test]
    async fn prepare_and_preview_routes_validate_the_frozen_contracts() {
        let (_temporary, config, render_request) = fixture();
        let source_id = "01234567-89ab-4cde-8fab-0123456789ab";
        let prepare = json!({
            "sourceId": source_id,
            "inputPath": render_request["inputPath"],
            "sourceChecksum": "a".repeat(40)
        });
        let application = router(config.clone());
        let response = application
            .clone()
            .oneshot(
                Request::post("/prepare")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&prepare).expect("prepare JSON"),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);

        let request_id = "11234567-89ab-4cde-8fab-0123456789ab";
        let preview = json!({
            "requestId": request_id,
            "sourceId": source_id,
            "inputPath": render_request["inputPath"],
            "sourceChecksum": "a".repeat(64),
            "recipeRevision": "b".repeat(64),
            "profileSlug": "nostalgic-neg",
            "settings": {},
            "spatialEdits": [],
            "image": {"format": "jpeg", "quality": 85, "size": 2048}
        });
        let response = application
            .oneshot(
                Request::post("/preview")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&preview).expect("preview JSON"),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        assert_eq!(
            response
                .headers()
                .get("x-fuji-request-id")
                .expect("Fuji request ID"),
            request_id
        );
    }

    #[tokio::test]
    async fn request_status_and_cancel_are_explicitly_absent_before_core_wiring() {
        let (_temporary, config, _) = fixture();
        let request_id = "11234567-89ab-4cde-8fab-0123456789ab";
        let application = router(config);
        let status = application
            .clone()
            .oneshot(
                Request::get(format!("/requests/{request_id}"))
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(status.status(), StatusCode::NOT_FOUND);
        let cancel = application
            .oneshot(
                Request::post(format!("/requests/{request_id}/cancel"))
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(cancel.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn cleanup_removes_existing_and_reports_missing_paths() {
        let (_temporary, config, _) = fixture();
        let existing = config.output_root.join(format!(
            "{ASSET}_preview_fuji_{}_edited.jpeg",
            "a".repeat(64)
        ));
        let missing = config.output_root.join(format!(
            "{ASSET}_thumbnail_fuji_{}_edited.webp",
            "a".repeat(64)
        ));
        fs::write(&existing, b"preview").expect("existing derivative");
        let payload = json!({"paths": [existing, missing]});
        let response = router(config)
            .oneshot(
                Request::post("/cleanup")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&payload).expect("request JSON"),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["removedPaths"].as_array().expect("removed").len(), 1);
        assert_eq!(body["missingPaths"].as_array().expect("missing").len(), 1);
    }

    #[test]
    fn a_new_claim_cancels_the_previous_request_for_the_same_outputs() {
        let coordinator = RequestCoordinator::new(16);
        let key = OutputKey([
            PathBuf::from("/one"),
            PathBuf::from("/two"),
            PathBuf::from("/three"),
        ]);
        let first = coordinator.claim(key.clone(), "a".repeat(64), Uuid::new_v4());
        let second = coordinator.claim(key, "b".repeat(64), Uuid::new_v4());
        assert!(first.is_cancelled());
        assert!(!coordinator.is_current(&first));
        assert!(coordinator.is_current(&second));
    }

    #[test]
    fn a_new_preview_cancels_only_the_previous_preview_for_that_source() {
        let coordinator = RequestCoordinator::new(16);
        let source = Uuid::new_v4();
        let other_source = Uuid::new_v4();
        let first = coordinator.claim_preview(source, "a".repeat(64), Uuid::new_v4());
        let other = coordinator.claim_preview(other_source, "b".repeat(64), Uuid::new_v4());
        let second = coordinator.claim_preview(source, "c".repeat(64), Uuid::new_v4());
        assert!(first.is_cancelled());
        assert!(!coordinator.is_current(&first));
        assert!(coordinator.is_current(&other));
        assert!(coordinator.is_current(&second));
    }

    #[test]
    fn matching_prepare_and_preview_generations_do_not_cancel_each_other() {
        let coordinator = RequestCoordinator::new(16);
        let source = Uuid::new_v4();
        let prepare =
            coordinator.claim_prepare(source, "prepare:checksum:1449".to_owned(), Uuid::new_v4());
        let preview = coordinator.claim_preview(source, "a".repeat(64), Uuid::new_v4());
        assert!(!prepare.is_cancelled());
        assert!(!preview.is_cancelled());
        assert!(coordinator.is_current(&prepare));
        assert!(coordinator.is_current(&preview));
    }

    #[test]
    fn a_new_prepare_cancels_only_the_previous_prepare_for_that_source() {
        let coordinator = RequestCoordinator::new(16);
        let source = Uuid::new_v4();
        let first =
            coordinator.claim_prepare(source, "prepare:old:1449".to_owned(), Uuid::new_v4());
        let preview = coordinator.claim_preview(source, "a".repeat(64), Uuid::new_v4());
        let second =
            coordinator.claim_prepare(source, "prepare:new:1449".to_owned(), Uuid::new_v4());
        assert!(first.is_cancelled());
        assert!(!coordinator.is_current(&first));
        assert!(!preview.is_cancelled());
        assert!(coordinator.is_current(&preview));
        assert!(coordinator.is_current(&second));
    }

    #[test]
    fn completed_requests_do_not_accumulate_coordinator_memory() {
        let coordinator = RequestCoordinator::new(4);
        let key = OutputKey([
            PathBuf::from("/one"),
            PathBuf::from("/two"),
            PathBuf::from("/three"),
        ]);
        for revision in 0..100 {
            let ticket = coordinator.claim(key.clone(), format!("{revision:064x}"), Uuid::new_v4());
            coordinator.finish(&ticket);
        }
        let inner = coordinator.lock();
        assert!(inner.entries.is_empty());
        assert!(inner.order.is_empty());
    }

    #[tokio::test]
    async fn scheduler_has_a_hard_admission_bound_and_cancels_waiters() {
        let workers = WorkerPoolConfig::new(1, 1, 2).expect("workers");
        let scheduler = Arc::new(RenderScheduler::new(&workers));
        let first_token = CancellationToken::new();
        let _first = scheduler
            .acquire_export(&first_token)
            .await
            .expect("first permit");

        let second_token = CancellationToken::new();
        let waiting_scheduler = Arc::clone(&scheduler);
        let waiting_token = second_token.clone();
        let waiting =
            tokio::spawn(async move { waiting_scheduler.acquire_export(&waiting_token).await });
        while scheduler.admitted.available_permits() != 0 {
            tokio::task::yield_now().await;
        }

        let third_token = CancellationToken::new();
        assert!(matches!(
            scheduler.acquire_export(&third_token).await,
            Err(ScheduleError::Saturated)
        ));
        second_token.cancel();
        assert!(matches!(
            waiting.await.expect("waiting task"),
            Err(ScheduleError::Cancelled)
        ));
    }

    #[tokio::test]
    async fn preview_and_export_never_hold_the_renderer_core_together() {
        let workers = WorkerPoolConfig::new(2, 1, 4).expect("workers");
        let scheduler = Arc::new(RenderScheduler::new(&workers));
        let export_token = CancellationToken::new();
        let export = scheduler
            .acquire_export(&export_token)
            .await
            .expect("export permit");

        let preview_token = CancellationToken::new();
        let waiting_scheduler = Arc::clone(&scheduler);
        let waiting_token = preview_token.clone();
        let waiting =
            tokio::spawn(async move { waiting_scheduler.acquire_preview(&waiting_token).await });
        while scheduler.admitted.available_permits() == workers.queue_capacity() - 1 {
            tokio::task::yield_now().await;
        }
        assert!(!waiting.is_finished());
        drop(export);
        assert!(waiting.await.expect("preview task").is_ok());
    }

    #[tokio::test]
    async fn detached_blocking_work_retains_the_exclusive_core_permit() {
        let workers = WorkerPoolConfig::new(1, 1, 2).expect("workers");
        let scheduler = Arc::new(RenderScheduler::new(&workers));
        let token = CancellationToken::new();
        let permit = scheduler
            .acquire_preview(&token)
            .await
            .expect("preview permit");
        let started = Arc::new(AtomicBool::new(false));
        let blocking_started = Arc::clone(&started);
        let (release, wait_for_release) = std::sync::mpsc::channel();
        let handle = spawn_exclusive_core(permit, move || {
            blocking_started.store(true, Ordering::Release);
            wait_for_release.recv().expect("release blocking work");
        });
        while !started.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
        drop(handle);
        assert_eq!(scheduler.core_worker.available_permits(), 0);
        release.send(()).expect("release detached work");
        while scheduler.core_worker.available_permits() == 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(scheduler.core_worker.available_permits(), 1);
    }

    #[tokio::test]
    async fn preview_binary_response_is_private_and_revision_addressed() {
        let revision = "b".repeat(64);
        let response = preview_response(
            RenderedPreview {
                jpeg: vec![0xff, 0xd8, 0xff, 0xd9],
                width: 1440,
                height: 960,
            },
            &revision,
        );
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "image/jpeg");
        assert_eq!(
            response.headers()["cache-control"],
            "private, no-store, no-transform"
        );
        assert_eq!(response.headers()["x-fuji-recipe-revision"], revision);
        assert_eq!(response.headers()["x-fuji-image-width"], "1440");
        assert_eq!(response.headers()["x-fuji-image-height"], "960");
        let body = response
            .into_body()
            .collect()
            .await
            .expect("preview body")
            .to_bytes();
        assert_eq!(body.as_ref(), [0xff, 0xd8, 0xff, 0xd9]);
    }

    #[test]
    fn dropped_preview_handler_guard_cancels_unless_normally_disarmed() {
        let disconnected = CancellationToken::new();
        {
            let _guard = CancelOnDrop::new(disconnected.clone());
        }
        assert!(disconnected.is_cancelled());

        let completed = CancellationToken::new();
        {
            let mut guard = CancelOnDrop::new(completed.clone());
            guard.disarm();
        }
        assert!(!completed.is_cancelled());
    }
}
