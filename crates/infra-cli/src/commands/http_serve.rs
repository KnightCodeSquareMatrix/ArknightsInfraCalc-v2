//! Tokio + Axum resident HTTP backend (`infra-cli http-serve`) with physical fast/slow lane isolation.

use std::collections::{HashMap, VecDeque};
use std::env;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use infra_core::cancel::CancelToken;
use infra_core::contracts::{
    ApiErrorResponse, CapabilitiesResponse, ContractJobState, HealthResponse, JobStatusResponse,
    JobSubmitRequest, JobSubmitResponse, LaneStatusDto, LanesStatusDto, ManualEvaluateRequest,
    MoodSimulateRequest, SolveRequest, SolveResponse, HTTP_API_VERSION,
};
use infra_core::manual_eval::evaluate_manual_schedule;
use infra_core::mood_sim::simulate_mood_trajectory;
use infra_core::plan_app::{
    execute_validated_solve, validate_solve_request, MAX_PLAN_SCHEMA_VERSION,
    MIN_PLAN_SCHEMA_VERSION,
};
use infra_core::runtime::{IsolatedLanePool, SolverCoreData};
use infra_core::Error;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, TryAcquireError};
use tower_http::limit::RequestBodyLimitLayer;

const MAX_HTTP_BODY_BYTES: usize = 8 * 1024 * 1024;
const PROTOCOL_VERSION: u32 = 1;
const MAX_TERMINAL_JOBS: usize = 1024;

mod solver_build_info {
    include!(concat!(env!("OUT_DIR"), "/solver_build_info.rs"));
}

#[derive(Debug, Clone)]
struct HttpServeConfig {
    host: String,
    port: u16,
    bind: Option<String>,
    data_dir: Option<PathBuf>,
    slow_concurrency: usize,
    slow_threads: usize,
    slow_wait_limit: usize,
    fast_concurrency: usize,
    fast_threads: usize,
    fast_wait_limit: usize,
    solve_timeout_ms: u64,
    fast_timeout_ms: u64,
    perf_enabled: bool,
}

impl HttpServeConfig {
    fn from_args_and_env(args: &[String]) -> Result<Self, Error> {
        let default_slow_threads = std::thread::available_parallelism()
            .map(|n| n.get().clamp(1, 4))
            .unwrap_or(2);
        let mut cfg = Self {
            host: env_string("INFRA_HTTP_HOST").unwrap_or_else(|| "127.0.0.1".to_string()),
            port: env_parse("INFRA_HTTP_PORT")?.unwrap_or(8787),
            bind: env_string("INFRA_HTTP_BIND"),
            data_dir: env_string("ARKNIGHTS_INFRA_DATA_DIR").map(PathBuf::from),
            slow_concurrency: env_parse("INFRA_SLOW_CONCURRENCY")?.unwrap_or(1),
            slow_threads: env_parse("INFRA_SLOW_THREADS")?.unwrap_or(default_slow_threads),
            slow_wait_limit: env_parse("INFRA_SLOW_WAIT_LIMIT")?.unwrap_or(8),
            fast_concurrency: env_parse("INFRA_FAST_CONCURRENCY")?.unwrap_or(4),
            fast_threads: env_parse("INFRA_FAST_THREADS")?.unwrap_or(2),
            fast_wait_limit: env_parse("INFRA_FAST_WAIT_LIMIT")?.unwrap_or(32),
            solve_timeout_ms: env_parse("INFRA_SOLVE_TIMEOUT_MS")?.unwrap_or(30_000),
            fast_timeout_ms: env_parse("INFRA_FAST_TIMEOUT_MS")?.unwrap_or(10_000),
            perf_enabled: false,
        };

        let mut i = 0;
        while i < args.len() {
            let flag = args[i].as_str();
            match flag {
                "--perf" => {
                    cfg.perf_enabled = true;
                    i += 1;
                }
                "--host" => {
                    cfg.host = next_arg(args, &mut i, flag)?.to_string();
                }
                "--port" => {
                    cfg.port = parse_arg(args, &mut i, flag)?;
                }
                "--bind" => {
                    cfg.bind = Some(next_arg(args, &mut i, flag)?.to_string());
                }
                "--data-dir" => {
                    cfg.data_dir = Some(PathBuf::from(next_arg(args, &mut i, flag)?));
                }
                "--slow-concurrency" => {
                    cfg.slow_concurrency = parse_arg(args, &mut i, flag)?;
                }
                "--slow-threads" => {
                    cfg.slow_threads = parse_arg(args, &mut i, flag)?;
                }
                "--slow-wait-limit" => {
                    cfg.slow_wait_limit = parse_arg(args, &mut i, flag)?;
                }
                "--fast-concurrency" => {
                    cfg.fast_concurrency = parse_arg(args, &mut i, flag)?;
                }
                "--fast-threads" => {
                    cfg.fast_threads = parse_arg(args, &mut i, flag)?;
                }
                "--fast-wait-limit" => {
                    cfg.fast_wait_limit = parse_arg(args, &mut i, flag)?;
                }
                "--solve-timeout-ms" => {
                    cfg.solve_timeout_ms = parse_arg(args, &mut i, flag)?;
                }
                "--fast-timeout-ms" => {
                    cfg.fast_timeout_ms = parse_arg(args, &mut i, flag)?;
                }
                other => {
                    return Err(Error::msg(format!("unknown http-serve flag {other:?}")));
                }
            }
        }

        if cfg.slow_concurrency == 0 || cfg.slow_threads == 0 {
            return Err(Error::msg(
                "--slow-concurrency and --slow-threads must be >= 1",
            ));
        }
        if cfg.fast_concurrency == 0 || cfg.fast_threads == 0 {
            return Err(Error::msg(
                "--fast-concurrency and --fast-threads must be >= 1",
            ));
        }
        if cfg.solve_timeout_ms == 0 || cfg.fast_timeout_ms == 0 {
            return Err(Error::msg(
                "--solve-timeout-ms and --fast-timeout-ms must be >= 1",
            ));
        }
        Ok(cfg)
    }

    fn socket_addr(&self) -> Result<SocketAddr, Error> {
        let raw = match &self.bind {
            Some(bind) => bind.clone(),
            None => format!("{}:{}", self.host, self.port),
        };
        raw.parse::<SocketAddr>()
            .map_err(|err| Error::msg(format!("invalid bind address {raw:?}: {err}")))
    }
}

fn env_string(key: &str) -> Option<String> {
    env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn env_parse<T: std::str::FromStr>(key: &str) -> Result<Option<T>, Error>
where
    T::Err: std::fmt::Display,
{
    match env_string(key) {
        Some(raw) => raw
            .trim()
            .parse::<T>()
            .map(Some)
            .map_err(|err| Error::msg(format!("invalid {key}={raw:?}: {err}"))),
        None => Ok(None),
    }
}

fn next_arg<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, Error> {
    let val = args
        .get(*i + 1)
        .ok_or_else(|| Error::msg(format!("{flag} requires a value")))?;
    *i += 2;
    Ok(val.as_str())
}

fn parse_arg<T: std::str::FromStr>(args: &[String], i: &mut usize, flag: &str) -> Result<T, Error>
where
    T::Err: std::fmt::Display,
{
    let raw = next_arg(args, i, flag)?;
    raw.parse::<T>()
        .map_err(|err| Error::msg(format!("invalid {flag} value {raw:?}: {err}")))
}

pub fn http_serve_cmd(args: &[String]) -> Result<(), Error> {
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print_http_serve_usage();
        return Ok(());
    }

    let config = HttpServeConfig::from_args_and_env(args)?;
    infra_core::profile::set_solver_perf_enabled(config.perf_enabled);
    if !config.perf_enabled {
        infra_core::profile::set_solver_perf_detail_enabled(false);
    }

    if let Some(dir) = config.data_dir.as_ref() {
        env::set_var("ARKNIGHTS_INFRA_DATA_DIR", dir);
    }
    let core = match config.data_dir.as_deref() {
        Some(dir) => SolverCoreData::load_from_data_dir(dir)?,
        None => SolverCoreData::load_default()?,
    };
    core.warmup_once_locks()?;

    let slow_pool = Arc::new(IsolatedLanePool::new("slow", config.slow_threads)?);
    let fast_pool = Arc::new(IsolatedLanePool::new("fast", config.fast_threads)?);

    let executable_sha256 = solver_executable_sha256().unwrap_or_default();
    let addr = config.socket_addr()?;
    let lifecycle_log = env::var_os("INFRA_HTTP_LIFECYCLE_LOG").is_some_and(|v| v == "1");

    let state = Arc::new(HttpAppState {
        core: Arc::new(core),
        slow: LaneCoordinator::new(slow_pool, config.slow_concurrency, config.slow_wait_limit),
        fast: LaneCoordinator::new(fast_pool, config.fast_concurrency, config.fast_wait_limit),
        solve_timeout: Duration::from_millis(config.solve_timeout_ms),
        fast_timeout: Duration::from_millis(config.fast_timeout_ms),
        solver_executable_sha256: executable_sha256,
        jobs: Mutex::new(JobRegistry::default()),
        next_job_seq: AtomicU64::new(1),
        shutting_down: AtomicBool::new(false),
        lifecycle_log,
    });

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("infra-http-tokio")
        .build()
        .map_err(|err| Error::msg(format!("build tokio runtime: {err}")))?;

    runtime.block_on(async move {
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|err| Error::msg(format!("bind {addr}: {err}")))?;
        let bound_addr = listener
            .local_addr()
            .map_err(|err| Error::msg(format!("local_addr: {err}")))?;
        eprintln!(
            "infra-cli http-serve listening on http://{bound_addr} (slow={}x{}, fast={}x{})",
            config.slow_concurrency,
            config.slow_threads,
            config.fast_concurrency,
            config.fast_threads
        );

        let app = build_router(Arc::clone(&state));
        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal(state))
            .await
            .map_err(|err| Error::msg(format!("http server error: {err}")))
    })
}

async fn shutdown_signal(state: Arc<HttpAppState>) {
    let _ = tokio::signal::ctrl_c().await;
    state.shutting_down.store(true, Ordering::Release);
    state.slow.semaphore.close();
    state.fast.semaphore.close();
    let jobs = state.jobs.lock().expect("jobs lock poisoned");
    for entry in jobs.by_id.values() {
        entry.cancel.cancel();
        entry.cancel_notify.notify_waiters();
    }
}

fn build_router(state: Arc<HttpAppState>) -> Router {
    Router::new()
        .route("/healthz", get(healthz_handler))
        .route("/v1/capabilities", get(capabilities_handler))
        .route("/v1/solve", post(solve_handler))
        .route("/v1/jobs", post(submit_job_handler))
        .route(
            "/v1/jobs/{id}",
            get(get_job_handler).delete(delete_job_handler),
        )
        .route("/v1/manual/evaluate", post(manual_evaluate_handler))
        .route("/v1/mood/simulate", post(mood_simulate_handler))
        .layer(RequestBodyLimitLayer::new(MAX_HTTP_BODY_BYTES))
        .with_state(state)
}

struct HttpAppState {
    core: Arc<SolverCoreData>,
    slow: LaneCoordinator,
    fast: LaneCoordinator,
    solve_timeout: Duration,
    fast_timeout: Duration,
    solver_executable_sha256: String,
    jobs: Mutex<JobRegistry>,
    next_job_seq: AtomicU64,
    shutting_down: AtomicBool,
    lifecycle_log: bool,
}

impl HttpAppState {
    fn log_lifecycle(&self, event: &str, tag: &str) {
        if !self.lifecycle_log {
            return;
        }
        let us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros();
        eprintln!("[HTTP-LIFECYCLE] ts_us={us} event={event} tag={tag}");
    }
}

#[derive(Clone)]
struct LaneCoordinator {
    pool: Arc<IsolatedLanePool>,
    capacity: usize,
    wait_limit: usize,
    semaphore: Arc<Semaphore>,
    active: Arc<AtomicUsize>,
    waiting: Arc<AtomicUsize>,
}

impl LaneCoordinator {
    fn new(pool: Arc<IsolatedLanePool>, capacity: usize, wait_limit: usize) -> Self {
        Self {
            pool,
            capacity,
            wait_limit,
            semaphore: Arc::new(Semaphore::new(capacity)),
            active: Arc::new(AtomicUsize::new(0)),
            waiting: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn status(&self) -> LaneStatusDto {
        LaneStatusDto {
            capacity: self.capacity,
            active: self.active.load(Ordering::Acquire),
            waiting: self.waiting.load(Ordering::Acquire),
            wait_limit: self.wait_limit,
        }
    }

    fn has_room_for_queued_job(&self) -> bool {
        if self.semaphore.is_closed() {
            return false;
        }
        let active = self.active.load(Ordering::Acquire);
        let waiting = self.waiting.load(Ordering::Acquire);
        active < self.capacity || waiting < self.wait_limit
    }

    async fn acquire_permit(
        &self,
        cancel: Option<&CancelToken>,
        cancel_notify: Option<&Notify>,
    ) -> Result<LaneLease, ApiFailure> {
        match Arc::clone(&self.semaphore).try_acquire_owned() {
            Ok(permit) => {
                self.active.fetch_add(1, Ordering::AcqRel);
                return Ok(LaneLease {
                    permit: Some(permit),
                    active: Arc::clone(&self.active),
                });
            }
            Err(TryAcquireError::Closed) => {
                return Err(api_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "SERVICE_UNAVAILABLE",
                    "solver lane is shutting down",
                    true,
                ));
            }
            Err(TryAcquireError::NoPermits) => {}
        }

        if self.wait_limit == 0 {
            return Err(api_error(
                StatusCode::TOO_MANY_REQUESTS,
                "QUEUE_FULL",
                format!(
                    "{} lane wait queue is full (wait_limit=0)",
                    self.pool.lane_name()
                ),
                true,
            ));
        }

        let mut cur = self.waiting.load(Ordering::Acquire);
        loop {
            if cur >= self.wait_limit {
                return Err(api_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    "QUEUE_FULL",
                    format!(
                        "{} lane wait queue reached limit ({})",
                        self.pool.lane_name(),
                        self.wait_limit
                    ),
                    true,
                ));
            }
            match self.waiting.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }

        struct WaitingGuard(Arc<AtomicUsize>);
        impl Drop for WaitingGuard {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        let _wait_guard = WaitingGuard(Arc::clone(&self.waiting));

        if let (Some(tok), Some(notify)) = (cancel, cancel_notify) {
            if tok.is_cancelled() {
                return Err(api_error(
                    StatusCode::REQUEST_TIMEOUT,
                    "CANCELLED",
                    "job cancelled while waiting in queue",
                    false,
                ));
            }
            tokio::select! {
                res = Arc::clone(&self.semaphore).acquire_owned() => {
                    let permit = res.map_err(|_| api_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "SERVICE_UNAVAILABLE",
                        "solver lane is shutting down",
                        true,
                    ))?;
                    self.active.fetch_add(1, Ordering::AcqRel);
                    Ok(LaneLease {
                        permit: Some(permit),
                        active: Arc::clone(&self.active),
                    })
                }
                _ = notify.notified() => {
                    Err(api_error(
                        StatusCode::REQUEST_TIMEOUT,
                        "CANCELLED",
                        "job cancelled while waiting in queue",
                        false,
                    ))
                }
            }
        } else {
            let permit = Arc::clone(&self.semaphore)
                .acquire_owned()
                .await
                .map_err(|_| {
                    api_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "SERVICE_UNAVAILABLE",
                        "solver lane is shutting down",
                        true,
                    )
                })?;
            self.active.fetch_add(1, Ordering::AcqRel);
            Ok(LaneLease {
                permit: Some(permit),
                active: Arc::clone(&self.active),
            })
        }
    }
}

struct LaneLease {
    permit: Option<OwnedSemaphorePermit>,
    active: Arc<AtomicUsize>,
}

impl Drop for LaneLease {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
        drop(self.permit.take());
    }
}

#[derive(Default)]
struct JobRegistry {
    by_id: HashMap<String, Arc<JobEntry>>,
    id_by_key: HashMap<String, String>,
    terminal_order: VecDeque<(String, String)>,
}

struct JobEntry {
    job_id: String,
    task_id: String,
    client_job_key: String,
    attempt: u64,
    cancel: CancelToken,
    cancel_notify: Notify,
    snapshot: Mutex<JobSnapshot>,
}

#[derive(Clone)]
struct JobSnapshot {
    status: ContractJobState,
    result: Option<SolveResponse>,
    error: Option<ApiErrorResponse>,
    elapsed_ms: Option<u64>,
}

impl JobEntry {
    fn to_status_response(&self) -> JobStatusResponse {
        let guard = self.snapshot.lock().expect("job snapshot lock poisoned");
        JobStatusResponse {
            job_id: self.job_id.clone(),
            task_id: self.task_id.clone(),
            client_job_key: self.client_job_key.clone(),
            attempt: self.attempt,
            status: guard.status,
            result: guard.result.clone(),
            error: guard.error.clone(),
            elapsed_ms: guard.elapsed_ms,
        }
    }
}

struct ApiFailure {
    status: StatusCode,
    body: ApiErrorResponse,
}

impl IntoResponse for ApiFailure {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

fn api_error(
    status: StatusCode,
    code: impl Into<String>,
    message: impl Into<String>,
    retryable: bool,
) -> ApiFailure {
    ApiFailure {
        status,
        body: ApiErrorResponse {
            code: code.into(),
            message: message.into(),
            retryable,
        },
    }
}

fn map_json_rejection(rejection: JsonRejection) -> ApiFailure {
    match rejection {
        JsonRejection::BytesRejection(_) => api_error(
            StatusCode::BAD_REQUEST,
            "INVALID_BODY",
            "failed to read request body",
            false,
        ),
        other => api_error(
            StatusCode::BAD_REQUEST,
            "INVALID_JSON",
            other.body_text(),
            false,
        ),
    }
}

fn map_core_error_to_api(error: Error) -> ApiFailure {
    match error {
        Error::Cancelled => api_error(
            StatusCode::REQUEST_TIMEOUT,
            "CANCELLED",
            "request cancelled",
            true,
        ),
        Error::Unsupported(message) => {
            api_error(StatusCode::NOT_IMPLEMENTED, "UNSUPPORTED", message, false)
        }
        other => api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "SOLVE_ERROR",
            other.to_string(),
            false,
        ),
    }
}

async fn healthz_handler(State(state): State<Arc<HttpAppState>>) -> Json<HealthResponse> {
    Json(HealthResponse {
        ok: !state.shutting_down.load(Ordering::Acquire),
        http_api_version: HTTP_API_VERSION.to_string(),
        data_fingerprint: state.core.data_fingerprint.clone(),
    })
}

async fn capabilities_handler(
    State(state): State<Arc<HttpAppState>>,
) -> Json<CapabilitiesResponse> {
    Json(CapabilitiesResponse {
        protocol_version: PROTOCOL_VERSION,
        supported_plan_schema_versions: (MIN_PLAN_SCHEMA_VERSION..=MAX_PLAN_SCHEMA_VERSION)
            .collect(),
        http_api_version: HTTP_API_VERSION.to_string(),
        features: vec![
            "auto_rotation".to_string(),
            "jobs".to_string(),
            "manual_evaluate".to_string(),
            "mood_simulate".to_string(),
            "solve".to_string(),
        ],
        solver_executable_sha256: state.solver_executable_sha256.clone(),
        solver_git_commit: solver_build_info::GIT_COMMIT.map(str::to_string),
        solver_built_at: solver_build_info::BUILT_AT.map(str::to_string),
        data_fingerprint: state.core.data_fingerprint.clone(),
        lanes: LanesStatusDto {
            slow: state.slow.status(),
            fast: state.fast.status(),
        },
    })
}

struct CancelOnDrop {
    cancel: CancelToken,
    armed: bool,
    state: Arc<HttpAppState>,
    tag: String,
}

impl CancelOnDrop {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.cancel.cancel();
            self.state.log_lifecycle("cancel_set", &self.tag);
        }
    }
}

async fn run_isolated_with_supervisor<R, F>(
    state: &Arc<HttpAppState>,
    lane: &LaneCoordinator,
    lease: LaneLease,
    cancel: CancelToken,
    tag: String,
    work: F,
) -> tokio::sync::oneshot::Receiver<
    std::result::Result<std::thread::Result<R>, tokio::task::JoinError>,
>
where
    R: Send + 'static,
    F: FnOnce(CancelToken) -> R + Send + 'static,
{
    let pool = Arc::clone(&lane.pool);
    let state_worker = Arc::clone(state);
    let tag_worker = tag.clone();
    let tag_supervisor = tag;
    let state_sup = Arc::clone(state);

    let join_handle = tokio::task::spawn_blocking(move || {
        pool.install_isolated(move || {
            state_worker.log_lifecycle("next_request_start", &tag_worker);
            let output = work(cancel);
            state_worker.log_lifecycle("last_chunk_exit", &tag_worker);
            output
        })
    });

    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let join_res = join_handle.await;
        // Release SemaphorePermit ONLY AFTER spawn_blocking + Rayon pool.install_isolated completely exits.
        drop(lease);
        state_sup.log_lifecycle("permit_released", &tag_supervisor);
        let _ = tx.send(join_res);
    });
    rx
}

async fn solve_handler(
    State(state): State<Arc<HttpAppState>>,
    payload: std::result::Result<Json<SolveRequest>, JsonRejection>,
) -> std::result::Result<Json<SolveResponse>, ApiFailure> {
    let Json(request) = payload.map_err(map_json_rejection)?;
    if state.shutting_down.load(Ordering::Acquire) {
        return Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
            "server is shutting down",
            true,
        ));
    }
    let validated = validate_solve_request(&request).map_err(|err| {
        api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "VALIDATION_ERROR",
            err.to_string(),
            false,
        )
    })?;

    let lease = state.slow.acquire_permit(None, None).await?;
    let cancel = CancelToken::new();
    let tag = format!(
        "solve:{}:{}",
        validated.layout_label, validated.operbox_label
    );
    let mut drop_guard = CancelOnDrop {
        cancel: cancel.clone(),
        armed: true,
        state: Arc::clone(&state),
        tag: tag.clone(),
    };

    let core = Arc::clone(&state.core);
    let mut rx = run_isolated_with_supervisor(
        &state,
        &state.slow,
        lease,
        cancel.clone(),
        tag.clone(),
        move |tok| execute_validated_solve(&core, &validated, &tok),
    )
    .await;

    match tokio::time::timeout(state.solve_timeout, &mut rx).await {
        Ok(Ok(Ok(Ok(Ok(response))))) => {
            drop_guard.disarm();
            Ok(Json(response))
        }
        Ok(Ok(Ok(Ok(Err(error))))) => {
            drop_guard.disarm();
            Err(map_core_error_to_api(error))
        }
        Ok(Ok(Ok(Err(_panic)))) => {
            drop_guard.disarm();
            Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "SOLVER_PANIC",
                "solver panicked during execution",
                false,
            ))
        }
        Ok(Ok(Err(_))) | Ok(Err(_)) => {
            drop_guard.disarm();
            Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "WORKER_JOIN_FAILED",
                "solver worker failed unexpectedly",
                false,
            ))
        }
        Err(_elapsed) => {
            cancel.cancel();
            state.log_lifecycle("cancel_set", &tag);
            drop_guard.disarm();
            // Wait until supervisor confirms JoinHandle exit & permit release before responding,
            // or let supervisor finish holding the permit until worker exits? Awaiting `rx` with a short
            // cancel drain keeps `cancel_set -> last_chunk_exit -> permit_released` tight, and even if
            // dropped, supervisor still holds `lease` until `join_handle.await` finishes!
            let _ = rx.await;
            Err(api_error(
                StatusCode::REQUEST_TIMEOUT,
                "SOLVE_TIMEOUT",
                format!(
                    "solve timed out after {} ms",
                    state.solve_timeout.as_millis()
                ),
                true,
            ))
        }
    }
}

fn parse_client_job_key(key: &str) -> Result<(String, u64), ApiFailure> {
    let trimmed = key.trim();
    let rest = trimmed.strip_prefix("task:").ok_or_else(|| {
        api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_CLIENT_JOB_KEY",
            "client_job_key must follow \"task:<task_id>:attempt:<attempt>\"",
            false,
        )
    })?;
    let (task_id, attempt_str) = rest.rsplit_once(":attempt:").ok_or_else(|| {
        api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_CLIENT_JOB_KEY",
            "client_job_key must follow \"task:<task_id>:attempt:<attempt>\"",
            false,
        )
    })?;
    if task_id.is_empty() || task_id.contains(':') {
        return Err(api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_CLIENT_JOB_KEY",
            "client_job_key task_id must be non-empty and must not contain ':'",
            false,
        ));
    }
    let attempt = attempt_str.parse::<u64>().map_err(|_| {
        api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_CLIENT_JOB_KEY",
            "client_job_key attempt must be a valid unsigned integer",
            false,
        )
    })?;
    Ok((task_id.to_string(), attempt))
}

async fn submit_job_handler(
    State(state): State<Arc<HttpAppState>>,
    payload: std::result::Result<Json<JobSubmitRequest>, JsonRejection>,
) -> std::result::Result<(StatusCode, Json<JobSubmitResponse>), ApiFailure> {
    let Json(submit) = payload.map_err(map_json_rejection)?;
    if state.shutting_down.load(Ordering::Acquire) {
        return Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
            "server is shutting down",
            true,
        ));
    }
    let (task_id, attempt) = parse_client_job_key(&submit.client_job_key)?;
    let validated = validate_solve_request(&submit.request).map_err(|err| {
        api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "VALIDATION_ERROR",
            err.to_string(),
            false,
        )
    })?;

    let entry = {
        let mut jobs = state.jobs.lock().expect("jobs lock poisoned");
        if let Some(existing_id) = jobs.id_by_key.get(&submit.client_job_key).cloned() {
            if let Some(existing) = jobs.by_id.get(&existing_id) {
                let status = existing.snapshot.lock().expect("snapshot lock").status;
                return Ok((
                    StatusCode::ACCEPTED,
                    Json(JobSubmitResponse {
                        job_id: existing.job_id.clone(),
                        task_id: existing.task_id.clone(),
                        client_job_key: existing.client_job_key.clone(),
                        attempt: existing.attempt,
                        status,
                    }),
                ));
            }
        }

        if !state.slow.has_room_for_queued_job() {
            return Err(api_error(
                StatusCode::TOO_MANY_REQUESTS,
                "QUEUE_FULL",
                "slow lane capacity and wait queue are full",
                true,
            ));
        }

        let seq = state.next_job_seq.fetch_add(1, Ordering::Relaxed);
        let job_id = format!("job-{seq}");
        let entry = Arc::new(JobEntry {
            job_id: job_id.clone(),
            task_id: task_id.clone(),
            client_job_key: submit.client_job_key.clone(),
            attempt,
            cancel: CancelToken::new(),
            cancel_notify: Notify::new(),
            snapshot: Mutex::new(JobSnapshot {
                status: ContractJobState::Queued,
                result: None,
                error: None,
                elapsed_ms: None,
            }),
        });
        jobs.id_by_key
            .insert(submit.client_job_key.clone(), job_id.clone());
        jobs.by_id.insert(job_id, Arc::clone(&entry));
        entry
    };

    let state_bg = Arc::clone(&state);
    let entry_bg = Arc::clone(&entry);
    tokio::spawn(async move {
        let started = Instant::now();
        let lease = match state_bg
            .slow
            .acquire_permit(Some(&entry_bg.cancel), Some(&entry_bg.cancel_notify))
            .await
        {
            Ok(lease) => lease,
            Err(failure) => {
                let mut snap = entry_bg.snapshot.lock().expect("snapshot lock");
                if entry_bg.cancel.is_cancelled() || failure.body.code == "CANCELLED" {
                    snap.status = ContractJobState::Cancelled;
                } else {
                    snap.status = ContractJobState::Failed;
                }
                snap.error = Some(failure.body);
                snap.elapsed_ms = Some(started.elapsed().as_millis() as u64);
                drop(snap);
                record_terminal_job(&state_bg, &entry_bg);
                return;
            }
        };

        {
            let mut snap = entry_bg.snapshot.lock().expect("snapshot lock");
            if entry_bg.cancel.is_cancelled() || snap.status == ContractJobState::Cancelled {
                snap.status = ContractJobState::Cancelled;
                snap.error.get_or_insert_with(|| ApiErrorResponse {
                    code: "CANCELLED".to_string(),
                    message: "job cancelled before execution started".to_string(),
                    retryable: false,
                });
                snap.elapsed_ms = Some(started.elapsed().as_millis() as u64);
                drop(snap);
                drop(lease);
                record_terminal_job(&state_bg, &entry_bg);
                return;
            }
            snap.status = ContractJobState::Running;
        }

        let core = Arc::clone(&state_bg.core);
        let cancel = entry_bg.cancel.clone();
        let tag = format!("job:{}", entry_bg.job_id);
        let mut rx = run_isolated_with_supervisor(
            &state_bg,
            &state_bg.slow,
            lease,
            cancel.clone(),
            tag.clone(),
            move |tok| execute_validated_solve(&core, &validated, &tok),
        )
        .await;

        let outcome = tokio::time::timeout(state_bg.solve_timeout, &mut rx).await;
        match outcome {
            Ok(Ok(Ok(Ok(Ok(solve_resp))))) => {
                let mut snap = entry_bg.snapshot.lock().expect("snapshot lock");
                snap.status = ContractJobState::Succeeded;
                snap.result = Some(solve_resp);
                snap.error = None;
                snap.elapsed_ms = Some(started.elapsed().as_millis() as u64);
            }
            Ok(Ok(Ok(Ok(Err(Error::Cancelled))))) => {
                let mut snap = entry_bg.snapshot.lock().expect("snapshot lock");
                snap.status = ContractJobState::Cancelled;
                snap.error = Some(ApiErrorResponse {
                    code: "CANCELLED".to_string(),
                    message: "job cancelled".to_string(),
                    retryable: false,
                });
                snap.elapsed_ms = Some(started.elapsed().as_millis() as u64);
            }
            Ok(Ok(Ok(Ok(Err(err))))) => {
                let mut snap = entry_bg.snapshot.lock().expect("snapshot lock");
                snap.status = ContractJobState::Failed;
                snap.error = Some(map_core_error_to_api(err).body);
                snap.elapsed_ms = Some(started.elapsed().as_millis() as u64);
            }
            Ok(Ok(Ok(Err(_panic)))) => {
                let mut snap = entry_bg.snapshot.lock().expect("snapshot lock");
                snap.status = ContractJobState::Failed;
                snap.error = Some(ApiErrorResponse {
                    code: "SOLVER_PANIC".to_string(),
                    message: "solver panicked during job execution".to_string(),
                    retryable: false,
                });
                snap.elapsed_ms = Some(started.elapsed().as_millis() as u64);
            }
            Ok(Ok(Err(_))) | Ok(Err(_)) => {
                let mut snap = entry_bg.snapshot.lock().expect("snapshot lock");
                snap.status = ContractJobState::Failed;
                snap.error = Some(ApiErrorResponse {
                    code: "WORKER_JOIN_FAILED".to_string(),
                    message: "job worker failed unexpectedly".to_string(),
                    retryable: false,
                });
                snap.elapsed_ms = Some(started.elapsed().as_millis() as u64);
            }
            Err(_elapsed) => {
                cancel.cancel();
                state_bg.log_lifecycle("cancel_set", &tag);
                let _ = rx.await;
                let mut snap = entry_bg.snapshot.lock().expect("snapshot lock");
                snap.status = if snap.status == ContractJobState::Cancelled {
                    ContractJobState::Cancelled
                } else {
                    ContractJobState::Failed
                };
                snap.error = Some(ApiErrorResponse {
                    code: "SOLVE_TIMEOUT".to_string(),
                    message: format!(
                        "job timed out after {} ms",
                        state_bg.solve_timeout.as_millis()
                    ),
                    retryable: true,
                });
                snap.elapsed_ms = Some(started.elapsed().as_millis() as u64);
            }
        }
        record_terminal_job(&state_bg, &entry_bg);
    });

    Ok((
        StatusCode::ACCEPTED,
        Json(JobSubmitResponse {
            job_id: entry.job_id.clone(),
            task_id,
            client_job_key: entry.client_job_key.clone(),
            attempt,
            status: ContractJobState::Queued,
        }),
    ))
}

fn record_terminal_job(state: &HttpAppState, entry: &JobEntry) {
    let mut jobs = state.jobs.lock().expect("jobs lock poisoned");
    jobs.terminal_order
        .push_back((entry.job_id.clone(), entry.client_job_key.clone()));
    while jobs.terminal_order.len() > MAX_TERMINAL_JOBS {
        if let Some((old_id, old_key)) = jobs.terminal_order.pop_front() {
            jobs.by_id.remove(&old_id);
            if jobs.id_by_key.get(&old_key).is_some_and(|id| id == &old_id) {
                jobs.id_by_key.remove(&old_key);
            }
        }
    }
}

async fn get_job_handler(
    State(state): State<Arc<HttpAppState>>,
    Path(id): Path<String>,
) -> std::result::Result<Json<JobStatusResponse>, ApiFailure> {
    let entry = {
        let jobs = state.jobs.lock().expect("jobs lock poisoned");
        jobs.by_id.get(&id).cloned()
    };
    let Some(entry) = entry else {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            "JOB_NOT_FOUND",
            format!("job {id:?} not found"),
            false,
        ));
    };
    Ok(Json(entry.to_status_response()))
}

async fn delete_job_handler(
    State(state): State<Arc<HttpAppState>>,
    Path(id): Path<String>,
) -> std::result::Result<Json<JobStatusResponse>, ApiFailure> {
    let entry = {
        let jobs = state.jobs.lock().expect("jobs lock poisoned");
        jobs.by_id.get(&id).cloned()
    };
    let Some(entry) = entry else {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            "JOB_NOT_FOUND",
            format!("job {id:?} not found"),
            false,
        ));
    };

    let already_terminal = {
        let mut snap = entry.snapshot.lock().expect("snapshot lock");
        match snap.status {
            ContractJobState::Succeeded
            | ContractJobState::Failed
            | ContractJobState::Cancelled => true,
            ContractJobState::Queued => {
                entry.cancel.cancel();
                entry.cancel_notify.notify_waiters();
                snap.status = ContractJobState::Cancelled;
                snap.error = Some(ApiErrorResponse {
                    code: "CANCELLED".to_string(),
                    message: "job cancelled".to_string(),
                    retryable: false,
                });
                false
            }
            ContractJobState::Running => {
                entry.cancel.cancel();
                entry.cancel_notify.notify_waiters();
                false
            }
        }
    };
    if !already_terminal {
        state.log_lifecycle("cancel_set", &format!("job:{id}"));
    }

    Ok(Json(entry.to_status_response()))
}

async fn manual_evaluate_handler(
    State(state): State<Arc<HttpAppState>>,
    payload: std::result::Result<Json<ManualEvaluateRequest>, JsonRejection>,
) -> std::result::Result<Json<infra_core::contracts::ManualEvaluateResponse>, ApiFailure> {
    let Json(request) = payload.map_err(map_json_rejection)?;
    if state.shutting_down.load(Ordering::Acquire) {
        return Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
            "server is shutting down",
            true,
        ));
    }
    let lease = state.fast.acquire_permit(None, None).await?;
    let cancel = CancelToken::new();
    let tag = "manual:evaluate".to_string();
    let mut drop_guard = CancelOnDrop {
        cancel: cancel.clone(),
        armed: true,
        state: Arc::clone(&state),
        tag: tag.clone(),
    };
    let core = Arc::clone(&state.core);
    let mut rx = run_isolated_with_supervisor(
        &state,
        &state.fast,
        lease,
        cancel.clone(),
        tag.clone(),
        move |tok| evaluate_manual_schedule(&core, &request, &tok),
    )
    .await;

    match tokio::time::timeout(state.fast_timeout, &mut rx).await {
        Ok(Ok(Ok(Ok(Ok(resp))))) => {
            drop_guard.disarm();
            Ok(Json(resp))
        }
        Ok(Ok(Ok(Ok(Err(error))))) => {
            drop_guard.disarm();
            Err(map_core_error_to_api(error))
        }
        Ok(Ok(Ok(Err(_panic)))) => {
            drop_guard.disarm();
            Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "MANUAL_EVAL_PANIC",
                "manual evaluator panicked",
                false,
            ))
        }
        Ok(Ok(Err(_))) | Ok(Err(_)) => {
            drop_guard.disarm();
            Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "WORKER_JOIN_FAILED",
                "fast lane worker failed",
                false,
            ))
        }
        Err(_elapsed) => {
            cancel.cancel();
            state.log_lifecycle("cancel_set", &tag);
            drop_guard.disarm();
            let _ = rx.await;
            Err(api_error(
                StatusCode::REQUEST_TIMEOUT,
                "FAST_TIMEOUT",
                format!(
                    "manual evaluation timed out after {} ms",
                    state.fast_timeout.as_millis()
                ),
                true,
            ))
        }
    }
}

async fn mood_simulate_handler(
    State(state): State<Arc<HttpAppState>>,
    payload: std::result::Result<Json<MoodSimulateRequest>, JsonRejection>,
) -> std::result::Result<Json<infra_core::contracts::MoodSimulateResponse>, ApiFailure> {
    let Json(request) = payload.map_err(map_json_rejection)?;
    if state.shutting_down.load(Ordering::Acquire) {
        return Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
            "server is shutting down",
            true,
        ));
    }
    let lease = state.fast.acquire_permit(None, None).await?;
    let cancel = CancelToken::new();
    let tag = "mood:simulate".to_string();
    let mut drop_guard = CancelOnDrop {
        cancel: cancel.clone(),
        armed: true,
        state: Arc::clone(&state),
        tag: tag.clone(),
    };
    let core = Arc::clone(&state.core);
    let mut rx = run_isolated_with_supervisor(
        &state,
        &state.fast,
        lease,
        cancel.clone(),
        tag.clone(),
        move |tok| simulate_mood_trajectory(&core, &request, &tok),
    )
    .await;

    match tokio::time::timeout(state.fast_timeout, &mut rx).await {
        Ok(Ok(Ok(Ok(Ok(resp))))) => {
            drop_guard.disarm();
            Ok(Json(resp))
        }
        Ok(Ok(Ok(Ok(Err(error))))) => {
            drop_guard.disarm();
            Err(map_core_error_to_api(error))
        }
        Ok(Ok(Ok(Err(_panic)))) => {
            drop_guard.disarm();
            Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "MOOD_SIM_PANIC",
                "mood simulator panicked",
                false,
            ))
        }
        Ok(Ok(Err(_))) | Ok(Err(_)) => {
            drop_guard.disarm();
            Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "WORKER_JOIN_FAILED",
                "fast lane worker failed",
                false,
            ))
        }
        Err(_elapsed) => {
            cancel.cancel();
            state.log_lifecycle("cancel_set", &tag);
            drop_guard.disarm();
            let _ = rx.await;
            Err(api_error(
                StatusCode::REQUEST_TIMEOUT,
                "FAST_TIMEOUT",
                format!(
                    "mood simulation timed out after {} ms",
                    state.fast_timeout.as_millis()
                ),
                true,
            ))
        }
    }
}

fn solver_executable_sha256() -> Result<String, Error> {
    let path = env::current_exe()?;
    let bytes = fs::read(path)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn print_http_serve_usage() {
    eprintln!("Usage:");
    eprintln!("  infra-cli http-serve [--host <addr>] [--port <port>] [--bind <addr:port>] [--data-dir <dir>]");
    eprintln!("      [--slow-concurrency <n>] [--slow-threads <n>] [--slow-wait-limit <n>]");
    eprintln!("      [--fast-concurrency <n>] [--fast-threads <n>] [--fast-wait-limit <n>]");
    eprintln!("      [--solve-timeout-ms <ms>] [--fast-timeout-ms <ms>] [--perf]");
}
