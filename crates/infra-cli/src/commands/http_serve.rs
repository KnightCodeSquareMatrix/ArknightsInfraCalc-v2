//! Tokio + Axum resident HTTP backend (`infra-cli http-serve`) with physical fast/slow lane isolation.

use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::rejection::{BytesRejection, JsonRejection, QueryRejection};
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use flate2::write::GzEncoder;
use flate2::Compression;
use infra_core::cancel::CancelToken;
use infra_core::contracts::{
    ApiErrorResponse, CapabilitiesResponse, ContractJobState, HealthResponse, JobStatusResponse,
    JobSubmitRequest, JobSubmitResponse, LaneStatusDto, LanesStatusDto, ManualEvaluateRequest,
    MoodSimulateRequest, ScheduleExportRequest, ScheduleExportResponse, ScheduleImportRequest,
    ScheduleImportResponse, SolveRequest, SolveResponse, HTTP_API_VERSION, HTTP_CONTRACT_VERSION,
    SCHEDULE_MODEL_ID,
};
use infra_core::export::maa::MAX_RAW_SCHEDULE_IMPORT_BYTES;
use infra_core::export::{export_schedule, import_schedule_from_raw};
use infra_core::manual_eval::evaluate_manual_schedule;
use infra_core::mood_sim::{simulate_mood_trajectory, simulate_mood_trajectory_v2};
use infra_core::plan_app::{execute_validated_solve, validate_solve_request};
use infra_core::runtime::{IsolatedLanePool, SolverCoreData};
use infra_core::Error;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, TryAcquireError};
use tower_http::limit::RequestBodyLimitLayer;

const MAX_HTTP_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_MOOD_RESPONSE_BYTES: usize = 128 * 1024 * 1024;
const MIN_GZIP_COMPRESS_BYTES: usize = 1024;
const MAX_CLIENT_JOB_KEY_BYTES: usize = 256;
const MAX_TASK_ID_BYTES: usize = 128;
const DEFAULT_MAX_RETAINED_JOBS: usize = 16_384;
const DEFAULT_MAX_SPOOL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const DEFAULT_MAX_UNSPOOL_RAM_BYTES: u64 = 256 * 1024 * 1024;
const DEFAULT_JOB_TTL_MS: u64 = 600_000;
const DEFAULT_CLAIMED_JOB_TTL_MS: u64 = 60_000;
const MIN_JOB_SWEEP_INTERVAL_MS: u64 = 50;
const MAX_JOB_SWEEP_INTERVAL_MS: u64 = 30_000;
const MAX_IN_MEMORY_RESULTS: usize = 64;
const MAX_IN_MEMORY_RESULT_BYTES: usize = 32 * 1024 * 1024;

mod solver_build_info {
    include!(concat!(env!("OUT_DIR"), "/solver_build_info.rs"));
}

#[derive(Debug, Clone)]
struct HttpServeConfig {
    host: String,
    port: u16,
    bind: Option<String>,
    data_dir: Option<PathBuf>,
    job_spool_dir: Option<PathBuf>,
    max_retained_jobs: usize,
    max_spool_bytes: u64,
    max_unspooled_ram_bytes: u64,
    job_ttl_ms: u64,
    claimed_job_ttl_ms: u64,
    slow_concurrency: usize,
    slow_threads: usize,
    slow_wait_limit: usize,
    fast_concurrency: usize,
    fast_threads: usize,
    fast_wait_limit: usize,
    solve_timeout_ms: u64,
    fast_timeout_ms: u64,
    body_read_timeout_ms: u64,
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
            job_spool_dir: env_string("INFRA_HTTP_JOB_SPOOL_DIR").map(PathBuf::from),
            max_retained_jobs: env_parse("INFRA_HTTP_MAX_RETAINED_JOBS")?
                .unwrap_or(DEFAULT_MAX_RETAINED_JOBS),
            max_spool_bytes: env_parse("INFRA_HTTP_MAX_SPOOL_BYTES")?
                .unwrap_or(DEFAULT_MAX_SPOOL_BYTES),
            max_unspooled_ram_bytes: env_parse("INFRA_HTTP_MAX_UNSPOOL_RAM_BYTES")?
                .unwrap_or(DEFAULT_MAX_UNSPOOL_RAM_BYTES),
            job_ttl_ms: env_parse("INFRA_HTTP_JOB_TTL_MS")?.unwrap_or(DEFAULT_JOB_TTL_MS),
            claimed_job_ttl_ms: env_parse("INFRA_HTTP_CLAIMED_JOB_TTL_MS")?
                .unwrap_or(DEFAULT_CLAIMED_JOB_TTL_MS),
            slow_concurrency: env_parse("INFRA_SLOW_CONCURRENCY")?.unwrap_or(1),
            slow_threads: env_parse("INFRA_SLOW_THREADS")?.unwrap_or(default_slow_threads),
            slow_wait_limit: env_parse("INFRA_SLOW_WAIT_LIMIT")?.unwrap_or(8),
            fast_concurrency: env_parse("INFRA_FAST_CONCURRENCY")?.unwrap_or(4),
            fast_threads: env_parse("INFRA_FAST_THREADS")?.unwrap_or(2),
            fast_wait_limit: env_parse("INFRA_FAST_WAIT_LIMIT")?.unwrap_or(32),
            solve_timeout_ms: env_parse("INFRA_SOLVE_TIMEOUT_MS")?.unwrap_or(30_000),
            fast_timeout_ms: env_parse("INFRA_FAST_TIMEOUT_MS")?.unwrap_or(10_000),
            body_read_timeout_ms: env_parse("INFRA_HTTP_BODY_TIMEOUT_MS")?.unwrap_or(10_000),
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
                "--job-spool-dir" => {
                    cfg.job_spool_dir = Some(PathBuf::from(next_arg(args, &mut i, flag)?));
                }
                "--max-retained-jobs" => {
                    cfg.max_retained_jobs = parse_arg(args, &mut i, flag)?;
                }
                "--max-spool-bytes" => {
                    cfg.max_spool_bytes = parse_arg(args, &mut i, flag)?;
                }
                "--max-unspooled-ram-bytes" => {
                    cfg.max_unspooled_ram_bytes = parse_arg(args, &mut i, flag)?;
                }
                "--job-ttl-ms" => {
                    cfg.job_ttl_ms = parse_arg(args, &mut i, flag)?;
                }
                "--claimed-job-ttl-ms" => {
                    cfg.claimed_job_ttl_ms = parse_arg(args, &mut i, flag)?;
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

        if cfg.max_retained_jobs == 0
            || cfg.max_spool_bytes == 0
            || cfg.max_unspooled_ram_bytes == 0
        {
            return Err(Error::msg(
                "--max-retained-jobs, --max-spool-bytes, and --max-unspooled-ram-bytes must be >= 1",
            ));
        }
        if cfg.job_ttl_ms == 0 || cfg.claimed_job_ttl_ms == 0 {
            return Err(Error::msg(
                "--job-ttl-ms and --claimed-job-ttl-ms must be >= 1",
            ));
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
        if cfg.solve_timeout_ms == 0 || cfg.fast_timeout_ms == 0 || cfg.body_read_timeout_ms == 0 {
            return Err(Error::msg(
                "--solve-timeout-ms, --fast-timeout-ms, and INFRA_HTTP_BODY_TIMEOUT_MS must be >= 1",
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

    let executable_sha256 =
        validate_sha256_hex(&solver_executable_sha256()?, "solver_executable_sha256")?;
    let data_fingerprint = validate_sha256_hex(&core.data_fingerprint, "data_fingerprint")?;
    if let Ok(runtime_git_commit) = env::var("SOLVER_GIT_COMMIT") {
        validate_git_commit_hex(&runtime_git_commit)
            .map_err(|err| Error::msg(format!("invalid runtime SOLVER_GIT_COMMIT: {err}")))?;
    }
    let git_commit_raw = solver_build_info::GIT_COMMIT
        .ok_or_else(|| Error::msg("solver_git_commit build metadata must not be empty"))?;
    let git_commit = validate_git_commit_hex(git_commit_raw)?;
    let header_executable_sha256 = HeaderValue::from_str(&executable_sha256)
        .map_err(|err| Error::msg(format!("invalid x-solver-executable-sha256 header: {err}")))?;
    let header_data_fingerprint = HeaderValue::from_str(&data_fingerprint)
        .map_err(|err| Error::msg(format!("invalid x-solver-data-fingerprint header: {err}")))?;
    let header_git_commit = HeaderValue::from_str(&git_commit)
        .map_err(|err| Error::msg(format!("invalid x-solver-git-commit header: {err}")))?;
    let addr = config.socket_addr()?;
    let lifecycle_log = env::var_os("INFRA_HTTP_LIFECYCLE_LOG").is_some_and(|v| v == "1");
    let boot_id = generate_boot_id();
    let spool_dir = Arc::new(JobSpoolDir::new(config.job_spool_dir.clone(), &boot_id));
    let job_ttl = Duration::from_millis(config.job_ttl_ms);
    let claimed_job_ttl = Duration::from_millis(config.claimed_job_ttl_ms).min(job_ttl);

    let state = Arc::new(HttpAppState {
        core: Arc::new(core),
        slow: LaneCoordinator::new(slow_pool, config.slow_concurrency, config.slow_wait_limit),
        fast: LaneCoordinator::new(fast_pool, config.fast_concurrency, config.fast_wait_limit),
        solve_timeout: Duration::from_millis(config.solve_timeout_ms),
        fast_timeout: Duration::from_millis(config.fast_timeout_ms),
        body_read_timeout: Duration::from_millis(config.body_read_timeout_ms),
        solver_executable_sha256: executable_sha256,
        solver_git_commit: git_commit,
        header_executable_sha256,
        header_data_fingerprint,
        header_git_commit,
        boot_id,
        spool_dir,
        max_retained_jobs: config.max_retained_jobs,
        max_spool_bytes: config.max_spool_bytes,
        max_unspooled_ram_bytes: config.max_unspooled_ram_bytes,
        job_ttl,
        claimed_job_ttl,
        jobs: Mutex::new(JobRegistry::default()),
        active_sync_cancels: Mutex::new(HashMap::new()),
        next_sync_seq: AtomicU64::new(1),
        next_job_seq: AtomicU64::new(1),
        shutting_down: AtomicBool::new(false),
        shutdown_notify: Notify::new(),
        inflight: InflightTracker::default(),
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

        let sweep_handle = spawn_job_sweep_task(Arc::clone(&state));
        let app = build_router(Arc::clone(&state));
        let serve_result = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal(Arc::clone(&state)))
            .await
            .map_err(|err| Error::msg(format!("http server error: {err}")));
        state.shutting_down.store(true, Ordering::Release);
        state.shutdown_notify.notify_waiters();
        let _ = sweep_handle.await;
        state.inflight.wait_idle().await;
        state.spool_dir.cleanup();
        serve_result
    })
}

async fn wait_shutdown_trigger() {
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn shutdown_signal(state: Arc<HttpAppState>) {
    wait_shutdown_trigger().await;
    state.shutting_down.store(true, Ordering::Release);
    state.shutdown_notify.notify_waiters();
    {
        let active_sync = lock_unpoison(&state.active_sync_cancels);
        for token in active_sync.values() {
            token.cancel();
        }
    }
    let job_entries: Vec<Arc<JobEntry>> = {
        let jobs = lock_unpoison(&state.jobs);
        jobs.active_job_ids
            .iter()
            .filter_map(|id| jobs.by_id.get(id).cloned())
            .collect()
    };
    for entry in job_entries {
        let mut snap = lock_unpoison(&entry.snapshot);
        if !matches!(
            snap.status,
            ContractJobState::Succeeded | ContractJobState::Failed | ContractJobState::Cancelled
        ) {
            snap.cancel_requested = true;
            if snap.status == ContractJobState::Queued {
                snap.status = ContractJobState::Cancelled;
                snap.result = None;
                snap.error = Some(ApiErrorResponse {
                    code: "CANCELLED".to_string(),
                    message: "job cancelled during server shutdown".to_string(),
                    retryable: false,
                });
            }
            entry.cancel.cancel();
            entry.cancel_notify.notify_waiters();
        }
    }
    state.slow.semaphore.close();
    state.fast.semaphore.close();
    // Brief pre-stop drain window so /healthz 503 is observable before the listener stops accepting.
    tokio::time::sleep(Duration::from_millis(200)).await;
}

async fn attach_solver_identity_headers(
    State(state): State<Arc<HttpAppState>>,
    request: Request,
    next: Next,
) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        HeaderName::from_static("x-solver-executable-sha256"),
        state.header_executable_sha256.clone(),
    );
    headers.insert(
        HeaderName::from_static("x-solver-data-fingerprint"),
        state.header_data_fingerprint.clone(),
    );
    headers.insert(
        HeaderName::from_static("x-solver-git-commit"),
        state.header_git_commit.clone(),
    );
    response
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    let mut gzip_q: Option<f32> = None;
    let mut wildcard_q: Option<f32> = None;
    for raw in headers.get_all(header::ACCEPT_ENCODING).iter() {
        let Ok(value) = raw.to_str() else {
            continue;
        };
        for item in value.split(',') {
            let mut parts = item.split(';');
            let Some(coding) = parts.next().map(str::trim) else {
                continue;
            };
            if coding.is_empty() {
                continue;
            }
            let mut q: f32 = 1.0;
            let mut valid_q = true;
            for param in parts {
                let Some((k, v)) = param.split_once('=') else {
                    continue;
                };
                if k.trim().eq_ignore_ascii_case("q") {
                    match v.trim().parse::<f32>() {
                        Ok(parsed) if parsed.is_finite() && (0.0..=1.0).contains(&parsed) => {
                            q = parsed;
                        }
                        _ => {
                            valid_q = false;
                            break;
                        }
                    }
                }
            }
            if !valid_q {
                continue;
            }
            if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") {
                gzip_q = Some(gzip_q.map_or(q, |prev| prev.max(q)));
            } else if coding == "*" {
                wildcard_q = Some(wildcard_q.map_or(q, |prev| prev.max(q)));
            }
        }
    }
    match gzip_q {
        Some(q) => q > 0.0,
        None => wildcard_q.is_some_and(|q| q > 0.0),
    }
}

fn append_vary_accept_encoding(headers: &mut HeaderMap) {
    let already_present = headers.get_all(header::VARY).iter().any(|val| {
        val.to_str().is_ok_and(|s| {
            s.split(',').any(|part| {
                part.trim().eq_ignore_ascii_case("accept-encoding") || part.trim() == "*"
            })
        })
    });
    if !already_present {
        headers.append(header::VARY, HeaderValue::from_static("accept-encoding"));
    }
}

fn gzip_compress_slice_checked(
    raw: &[u8],
    cancel: Option<&CancelToken>,
) -> std::result::Result<Vec<u8>, Error> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    const CHUNK_BYTES: usize = 64 * 1024;
    for chunk in raw.chunks(CHUNK_BYTES) {
        if let Some(tok) = cancel {
            tok.check()?;
        }
        std::io::Write::write_all(&mut encoder, chunk)?;
    }
    if let Some(tok) = cancel {
        tok.check()?;
    }
    encoder.finish().map_err(Error::from)
}

async fn gzip_response_compression(request: Request, next: Next) -> Response {
    let client_accepts_gzip = accepts_gzip(request.headers());
    let mut response = next.run(request).await;
    if !response.status().is_success() || response.headers().contains_key(header::CONTENT_ENCODING)
    {
        return response;
    }
    append_vary_accept_encoding(response.headers_mut());
    if !client_accepts_gzip {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(raw_bytes) = axum::body::to_bytes(body, MAX_MOOD_RESPONSE_BYTES).await else {
        return Response::from_parts(parts, axum::body::Body::empty());
    };
    if raw_bytes.len() < MIN_GZIP_COMPRESS_BYTES {
        return Response::from_parts(parts, axum::body::Body::from(raw_bytes));
    }
    let raw_for_compress = raw_bytes.clone();
    let compressed =
        tokio::task::spawn_blocking(move || gzip_compress_slice_checked(&raw_for_compress, None))
            .await;
    match compressed {
        Ok(Ok(gz)) if gz.len() < raw_bytes.len() => {
            parts
                .headers
                .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            parts.headers.remove(header::CONTENT_LENGTH);
            if let Ok(len_val) = HeaderValue::from_str(&gz.len().to_string()) {
                parts.headers.insert(header::CONTENT_LENGTH, len_val);
            }
            Response::from_parts(parts, axum::body::Body::from(gz))
        }
        _ => Response::from_parts(parts, axum::body::Body::from(raw_bytes)),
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
        .route("/v1/mood/simulate-v2", post(mood_simulate_v2_handler))
        .route("/v1/schedule/import", post(schedule_import_handler))
        .route("/v1/schedule/export", post(schedule_export_handler))
        .layer(middleware::from_fn(gzip_response_compression))
        .layer(DefaultBodyLimit::max(MAX_HTTP_BODY_BYTES))
        .layer(RequestBodyLimitLayer::new(MAX_HTTP_BODY_BYTES))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            attach_solver_identity_headers,
        ))
        .with_state(state)
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn generate_boot_id() -> String {
    let mut hasher = Sha256::new();
    if let Ok(mut file) = fs::File::open("/dev/urandom") {
        let mut buf = [0u8; 16];
        if std::io::Read::read_exact(&mut file, &mut buf).is_ok() {
            hasher.update(buf);
        }
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    hasher.update(nanos.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    let heap_probe = Box::new(0u8);
    let heap_addr = (&*heap_probe as *const u8) as usize;
    let stack_probe = 0u8;
    let stack_addr = (&stack_probe as *const u8) as usize;
    hasher.update(heap_addr.to_le_bytes());
    hasher.update(stack_addr.to_le_bytes());
    let hex = format!("{:x}", hasher.finalize());
    hex[..12].to_string()
}

#[derive(Default)]
struct InflightTracker {
    count: AtomicUsize,
    idle_notify: Notify,
}

struct InflightGuard(Arc<HttpAppState>);

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if self.0.inflight.count.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.0.inflight.idle_notify.notify_waiters();
        }
    }
}

impl InflightTracker {
    fn enter(state: &Arc<HttpAppState>) -> InflightGuard {
        state.inflight.count.fetch_add(1, Ordering::AcqRel);
        InflightGuard(Arc::clone(state))
    }

    async fn wait_idle(&self) {
        loop {
            let notified = self.idle_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.count.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }
}

struct JobSpoolDir {
    root: Option<PathBuf>,
    remove_root_on_drop: bool,
    created_files: Mutex<HashSet<PathBuf>>,
    writable: AtomicBool,
    cleaned_up: AtomicBool,
}

struct SpoolFileGuard {
    spool_dir: Arc<JobSpoolDir>,
    path: PathBuf,
    removed: AtomicBool,
}

impl SpoolFileGuard {
    fn path(&self) -> &std::path::Path {
        self.path.as_path()
    }
}

thread_local! {
    static IN_SPOOL_BLOCKING_CLEANUP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

struct SpoolBlockingCleanupScope(bool);

impl SpoolBlockingCleanupScope {
    fn enter() -> Self {
        let prev = IN_SPOOL_BLOCKING_CLEANUP.with(|flag| {
            let old = flag.get();
            flag.set(true);
            old
        });
        Self(prev)
    }
}

impl Drop for SpoolBlockingCleanupScope {
    fn drop(&mut self) {
        let prev = self.0;
        IN_SPOOL_BLOCKING_CLEANUP.with(|flag| flag.set(prev));
    }
}

#[derive(Default)]
struct DeferredJobCleanup {
    evicted: Vec<Arc<JobEntry>>,
    discarded_spools: Vec<Arc<SpoolFileGuard>>,
    discarded_results: Vec<SolveResponse>,
}

impl DeferredJobCleanup {
    fn from_evicted(evicted: Vec<Arc<JobEntry>>) -> Self {
        Self {
            evicted,
            discarded_spools: Vec::new(),
            discarded_results: Vec::new(),
        }
    }

    async fn flush(self) {
        if self.evicted.is_empty() && self.discarded_spools.is_empty() {
            drop(self);
            return;
        }
        let _ = tokio::task::spawn_blocking(move || {
            let _cleanup_scope = SpoolBlockingCleanupScope::enter();
            drop(self);
        })
        .await;
    }
}

impl Drop for SpoolFileGuard {
    fn drop(&mut self) {
        if self.removed.swap(true, Ordering::AcqRel)
            || self.spool_dir.cleaned_up.load(Ordering::Acquire)
        {
            return;
        }
        if IN_SPOOL_BLOCKING_CLEANUP.with(|flag| flag.get()) {
            self.spool_dir.remove_file(&self.path);
            return;
        }
        let spool_dir = Arc::clone(&self.spool_dir);
        let path = self.path.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(move || {
                let _cleanup_scope = SpoolBlockingCleanupScope::enter();
                spool_dir.remove_file(&path);
            });
        } else {
            spool_dir.remove_file(&path);
        }
    }
}

impl JobSpoolDir {
    fn new(configured: Option<PathBuf>, boot_id: &str) -> Self {
        let (parent_dir, instance_dir) = match configured {
            Some(dir) => {
                let child = dir.join(format!("{}-{boot_id}", std::process::id()));
                (dir, child)
            }
            None => {
                let base = env::temp_dir();
                let child = base.join(format!(
                    "arkinfra-http-jobs-{}-{boot_id}",
                    std::process::id()
                ));
                (base, child)
            }
        };
        let create_result =
            fs::create_dir_all(&parent_dir).and_then(|()| fs::create_dir(&instance_dir));
        match create_result {
            Ok(()) => Self {
                root: Some(instance_dir),
                remove_root_on_drop: true,
                created_files: Mutex::new(HashSet::new()),
                writable: AtomicBool::new(true),
                cleaned_up: AtomicBool::new(false),
            },
            Err(err) => {
                eprintln!(
                    "warning: failed to create job spool dir {}: {err}; falling back to bounded RAM retention",
                    instance_dir.display()
                );
                Self {
                    root: None,
                    remove_root_on_drop: false,
                    created_files: Mutex::new(HashSet::new()),
                    writable: AtomicBool::new(false),
                    cleaned_up: AtomicBool::new(false),
                }
            }
        }
    }

    fn is_writable(&self) -> bool {
        self.root.is_some()
            && self.writable.load(Ordering::Acquire)
            && !self.cleaned_up.load(Ordering::Acquire)
    }

    fn remove_file(&self, path: &std::path::Path) {
        let _ = fs::remove_file(path);
        let mut files = lock_unpoison(&self.created_files);
        files.remove(path);
    }

    fn write_result_atomic(
        self: &Arc<Self>,
        job_id: &str,
        json_bytes: &[u8],
    ) -> std::io::Result<Arc<SpoolFileGuard>> {
        let Some(root) = self.root.as_ref() else {
            return Err(std::io::Error::other("job spool directory unavailable"));
        };
        if self.cleaned_up.load(Ordering::Acquire) {
            return Err(std::io::Error::other(
                "job spool directory already cleaned up",
            ));
        }
        let tmp_path = root.join(format!("{job_id}.json.tmp"));
        let final_path = root.join(format!("{job_id}.json"));
        if let Err(err) = fs::write(&tmp_path, json_bytes) {
            let _ = fs::remove_file(&tmp_path);
            self.writable.store(false, Ordering::Release);
            return Err(err);
        }
        if let Err(err) = fs::rename(&tmp_path, &final_path) {
            let _ = fs::remove_file(&tmp_path);
            self.writable.store(false, Ordering::Release);
            return Err(err);
        }
        {
            let mut files = lock_unpoison(&self.created_files);
            if self.cleaned_up.load(Ordering::Acquire) {
                drop(files);
                let _ = fs::remove_file(&final_path);
                return Err(std::io::Error::other(
                    "job spool directory already cleaned up",
                ));
            }
            files.insert(final_path.clone());
        }
        Ok(Arc::new(SpoolFileGuard {
            spool_dir: Arc::clone(self),
            path: final_path,
            removed: AtomicBool::new(false),
        }))
    }

    fn cleanup(&self) {
        self.cleaned_up.store(true, Ordering::Release);
        let paths = {
            let mut files = lock_unpoison(&self.created_files);
            std::mem::take(&mut *files)
        };
        for path in paths {
            let _ = fs::remove_file(path);
        }
        if self.remove_root_on_drop {
            if let Some(root) = self.root.as_ref() {
                let _ = fs::remove_dir_all(root);
            }
        }
    }
}

impl Drop for JobSpoolDir {
    fn drop(&mut self) {
        self.cleanup();
    }
}

struct HttpAppState {
    core: Arc<SolverCoreData>,
    slow: LaneCoordinator,
    fast: LaneCoordinator,
    solve_timeout: Duration,
    fast_timeout: Duration,
    body_read_timeout: Duration,
    solver_executable_sha256: String,
    solver_git_commit: String,
    header_executable_sha256: HeaderValue,
    header_data_fingerprint: HeaderValue,
    header_git_commit: HeaderValue,
    boot_id: String,
    spool_dir: Arc<JobSpoolDir>,
    max_retained_jobs: usize,
    max_spool_bytes: u64,
    max_unspooled_ram_bytes: u64,
    job_ttl: Duration,
    claimed_job_ttl: Duration,
    jobs: Mutex<JobRegistry>,
    active_sync_cancels: Mutex<HashMap<u64, CancelToken>>,
    next_sync_seq: AtomicU64,
    next_job_seq: AtomicU64,
    shutting_down: AtomicBool,
    shutdown_notify: Notify,
    inflight: InflightTracker,
    lifecycle_log: bool,
}

struct SyncCancelGuard {
    state: Arc<HttpAppState>,
    seq: u64,
}

impl Drop for SyncCancelGuard {
    fn drop(&mut self) {
        let mut active = lock_unpoison(&self.state.active_sync_cancels);
        active.remove(&self.seq);
    }
}

fn register_sync_cancel(
    state: &Arc<HttpAppState>,
    cancel: &CancelToken,
) -> std::result::Result<SyncCancelGuard, ApiFailure> {
    let seq = state.next_sync_seq.fetch_add(1, Ordering::Relaxed);
    let mut active = lock_unpoison(&state.active_sync_cancels);
    if state.shutting_down.load(Ordering::Acquire) {
        cancel.cancel();
        return Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
            "server is shutting down",
            true,
        ));
    }
    active.insert(seq, cancel.clone());
    Ok(SyncCancelGuard {
        state: Arc::clone(state),
        seq,
    })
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
        let mut stderr = std::io::stderr().lock();
        let _ = std::io::Write::write_fmt(
            &mut stderr,
            format_args!("[HTTP-LIFECYCLE] ts_us={us} event={event} tag={tag}\n"),
        );
    }
}

struct WaitingGuard(Arc<AtomicUsize>);

impl Drop for WaitingGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

enum QueuedLaneReservation {
    Permit(LaneLease),
    Waiting(WaitingGuard),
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

    fn reserve_queued_slot(&self) -> Result<QueuedLaneReservation, ApiFailure> {
        match Arc::clone(&self.semaphore).try_acquire_owned() {
            Ok(permit) => {
                self.active.fetch_add(1, Ordering::AcqRel);
                return Ok(QueuedLaneReservation::Permit(LaneLease {
                    permit: Some(permit),
                    active: Arc::clone(&self.active),
                }));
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
        let guard = WaitingGuard(Arc::clone(&self.waiting));
        if self.semaphore.is_closed() {
            return Err(api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "solver lane is shutting down",
                true,
            ));
        }
        Ok(QueuedLaneReservation::Waiting(guard))
    }

    async fn wait_for_permit_with_reservation(
        &self,
        reservation: QueuedLaneReservation,
        cancel: Option<&CancelToken>,
        cancel_notify: Option<&Notify>,
    ) -> Result<LaneLease, ApiFailure> {
        match reservation {
            QueuedLaneReservation::Permit(lease) => {
                if cancel.is_some_and(CancelToken::is_cancelled) {
                    drop(lease);
                    return Err(api_error(
                        StatusCode::REQUEST_TIMEOUT,
                        "CANCELLED",
                        "job cancelled while waiting in queue",
                        false,
                    ));
                }
                Ok(lease)
            }
            QueuedLaneReservation::Waiting(_wait_guard) => {
                if let (Some(tok), Some(notify)) = (cancel, cancel_notify) {
                    let notified = notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if tok.is_cancelled() {
                        return Err(api_error(
                            StatusCode::REQUEST_TIMEOUT,
                            "CANCELLED",
                            "job cancelled while waiting in queue",
                            false,
                        ));
                    }
                    tokio::select! {
                        biased;
                        _ = &mut notified => {
                            Err(api_error(
                                StatusCode::REQUEST_TIMEOUT,
                                "CANCELLED",
                                "job cancelled while waiting in queue",
                                false,
                            ))
                        }
                        res = Arc::clone(&self.semaphore).acquire_owned() => {
                            let permit = res.map_err(|_| api_error(
                                StatusCode::SERVICE_UNAVAILABLE,
                                "SERVICE_UNAVAILABLE",
                                "solver lane is shutting down",
                                true,
                            ))?;
                            if tok.is_cancelled() {
                                return Err(api_error(
                                    StatusCode::REQUEST_TIMEOUT,
                                    "CANCELLED",
                                    "job cancelled while waiting in queue",
                                    false,
                                ));
                            }
                            self.active.fetch_add(1, Ordering::AcqRel);
                            Ok(LaneLease {
                                permit: Some(permit),
                                active: Arc::clone(&self.active),
                            })
                        }
                    }
                } else {
                    let permit =
                        Arc::clone(&self.semaphore)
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
    }

    async fn acquire_permit(
        &self,
        cancel: Option<&CancelToken>,
        cancel_notify: Option<&Notify>,
    ) -> Result<LaneLease, ApiFailure> {
        let reservation = self.reserve_queued_slot()?;
        self.wait_for_permit_with_reservation(reservation, cancel, cancel_notify)
            .await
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TerminalStorageKind {
    NoResult,
    Spooled { bytes: u64 },
    UnspooledRam { bytes: u64 },
}

struct TerminalJobMeta {
    finished_at: Instant,
    claimed_at: Option<Instant>,
    storage: TerminalStorageKind,
}

#[derive(Default)]
struct JobRegistry {
    by_id: HashMap<Arc<str>, Arc<JobEntry>>,
    id_by_key: HashMap<(Arc<str>, u64), Arc<str>>,
    active_job_ids: HashSet<Arc<str>>,
    terminal_meta: HashMap<Arc<str>, TerminalJobMeta>,
    terminal_order: VecDeque<(Arc<str>, Instant)>,
    claimed_order: VecDeque<(Arc<str>, Instant)>,
    ram_lru: VecDeque<(Arc<str>, usize)>,
    ram_result_bytes: usize,
    spool_bytes: u64,
    spooled_count: usize,
    unspooled_ram_bytes: u64,
    unspooled_count: usize,
    reserved_spool_slots: usize,
}

struct JobEntry {
    job_id: Arc<str>,
    task_id: Arc<str>,
    client_job_key: Arc<str>,
    attempt: u64,
    cancel: CancelToken,
    cancel_notify: Notify,
    spool_slot_held: AtomicBool,
    snapshot: Mutex<JobSnapshot>,
}

#[derive(Clone)]
struct JobSnapshot {
    status: ContractJobState,
    cancel_requested: bool,
    terminal_recorded: bool,
    result: Option<SolveResponse>,
    result_bytes: usize,
    spooled_file: Option<Arc<SpoolFileGuard>>,
    error: Option<ApiErrorResponse>,
    elapsed_ms: Option<u64>,
}

struct JobStatusSnapshot {
    status: ContractJobState,
    result: Option<SolveResponse>,
    spooled_file: Option<Arc<SpoolFileGuard>>,
    error: Option<ApiErrorResponse>,
    elapsed_ms: Option<u64>,
}

impl JobSnapshot {
    fn to_status_snapshot(&self) -> JobStatusSnapshot {
        JobStatusSnapshot {
            status: self.status,
            result: self.result.clone(),
            spooled_file: self.spooled_file.clone(),
            error: self.error.clone(),
            elapsed_ms: self.elapsed_ms,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct AdmissionPressure {
    retained_full: bool,
    spool_full: bool,
    unspooled_full: bool,
}

impl AdmissionPressure {
    fn any(self) -> bool {
        self.retained_full || self.spool_full || self.unspooled_full
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EvictionDimension {
    AnyTerminal,
    Spooled,
    UnspooledRam,
}

impl EvictionDimension {
    fn matches(self, storage: TerminalStorageKind) -> bool {
        match self {
            EvictionDimension::AnyTerminal => true,
            EvictionDimension::Spooled => matches!(storage, TerminalStorageKind::Spooled { .. }),
            EvictionDimension::UnspooledRam => {
                matches!(storage, TerminalStorageKind::UnspooledRam { .. })
            }
        }
    }
}

fn is_terminal_meta_expired(
    meta: &TerminalJobMeta,
    now: Instant,
    job_ttl: Duration,
    claimed_job_ttl: Duration,
) -> bool {
    now.saturating_duration_since(meta.finished_at) >= job_ttl
        || meta
            .claimed_at
            .is_some_and(|claimed_at| now.saturating_duration_since(claimed_at) >= claimed_job_ttl)
}

fn compact_terminal_queues_if_needed(jobs: &mut JobRegistry) {
    let limit = jobs
        .terminal_meta
        .len()
        .saturating_mul(2)
        .saturating_add(64);
    if jobs.claimed_order.len() > limit {
        jobs.claimed_order
            .retain(|(id, _)| jobs.terminal_meta.contains_key(id));
    }
    if jobs.terminal_order.len() > limit {
        jobs.terminal_order
            .retain(|(id, _)| jobs.terminal_meta.contains_key(id));
    }
}

fn evict_terminal_job_by_id(
    jobs: &mut JobRegistry,
    job_id: &str,
    evicted: &mut Vec<Arc<JobEntry>>,
) -> bool {
    let Some(meta) = jobs.terminal_meta.remove(job_id) else {
        return false;
    };
    match meta.storage {
        TerminalStorageKind::Spooled { bytes } => {
            jobs.spool_bytes = jobs.spool_bytes.saturating_sub(bytes);
            jobs.spooled_count = jobs.spooled_count.saturating_sub(1);
            let mut removed_ram_bytes = 0usize;
            jobs.ram_lru.retain(|(id, ram_bytes)| {
                if id.as_ref() == job_id {
                    removed_ram_bytes = removed_ram_bytes.saturating_add(*ram_bytes);
                    false
                } else {
                    true
                }
            });
            jobs.ram_result_bytes = jobs.ram_result_bytes.saturating_sub(removed_ram_bytes);
        }
        TerminalStorageKind::UnspooledRam { bytes } => {
            jobs.unspooled_ram_bytes = jobs.unspooled_ram_bytes.saturating_sub(bytes);
            jobs.unspooled_count = jobs.unspooled_count.saturating_sub(1);
        }
        TerminalStorageKind::NoResult => {}
    }
    if let Some(old_entry) = jobs.by_id.remove(job_id) {
        let key = (Arc::clone(&old_entry.task_id), old_entry.attempt);
        let matches_removed = jobs
            .id_by_key
            .get(&key)
            .is_some_and(|mapped_id| mapped_id.as_ref() == job_id);
        if matches_removed {
            jobs.id_by_key.remove(&key);
        }
        evicted.push(old_entry);
    }
    true
}

fn prune_expired_terminal_jobs(
    jobs: &mut JobRegistry,
    now: Instant,
    job_ttl: Duration,
    claimed_job_ttl: Duration,
    evicted: &mut Vec<Arc<JobEntry>>,
) {
    while let Some((id, claimed_at)) = jobs.claimed_order.front() {
        if !jobs.terminal_meta.contains_key(id) {
            jobs.claimed_order.pop_front();
            continue;
        }
        if now.saturating_duration_since(*claimed_at) >= claimed_job_ttl {
            let Some((id, _)) = jobs.claimed_order.pop_front() else {
                break;
            };
            evict_terminal_job_by_id(jobs, &id, evicted);
        } else {
            break;
        }
    }

    while let Some((id, finished_at)) = jobs.terminal_order.front() {
        if !jobs.terminal_meta.contains_key(id) {
            jobs.terminal_order.pop_front();
            continue;
        }
        if now.saturating_duration_since(*finished_at) >= job_ttl {
            let Some((id, _)) = jobs.terminal_order.pop_front() else {
                break;
            };
            evict_terminal_job_by_id(jobs, &id, evicted);
        } else {
            break;
        }
    }

    compact_terminal_queues_if_needed(jobs);
}

fn check_admission_pressure(jobs: &JobRegistry, state: &HttpAppState) -> AdmissionPressure {
    let spool_available = state.spool_dir.is_writable();
    let next_reserved = jobs.reserved_spool_slots.saturating_add(1) as u64;
    let per_slot_spool_est = if jobs.spooled_count > 0 {
        (jobs.spool_bytes / jobs.spooled_count as u64).max(1024)
    } else {
        (state.max_spool_bytes / 16).min(4096)
    };
    let projected_spool_bytes = jobs
        .spool_bytes
        .saturating_add(next_reserved.saturating_mul(per_slot_spool_est));
    let per_slot_unspooled_est = if jobs.unspooled_count > 0 {
        (jobs.unspooled_ram_bytes / jobs.unspooled_count as u64).max(1024)
    } else {
        (state.max_unspooled_ram_bytes / 16).min(4096)
    };
    let projected_unspooled_bytes = jobs
        .unspooled_ram_bytes
        .saturating_add(next_reserved.saturating_mul(per_slot_unspooled_est));

    let retained_full = jobs.by_id.len() >= state.max_retained_jobs;
    let spool_full = spool_available
        && (jobs.spool_bytes >= state.max_spool_bytes
            || projected_spool_bytes > state.max_spool_bytes);
    let unspooled_full = jobs.unspooled_ram_bytes >= state.max_unspooled_ram_bytes
        || (!spool_available && projected_unspooled_bytes > state.max_unspooled_ram_bytes);

    AdmissionPressure {
        retained_full,
        spool_full,
        unspooled_full,
    }
}

fn evict_one_for_dimension(
    jobs: &mut JobRegistry,
    dim: EvictionDimension,
    protected_id: Option<&str>,
    evicted: &mut Vec<Arc<JobEntry>>,
) -> bool {
    while jobs
        .claimed_order
        .front()
        .is_some_and(|(id, _)| !jobs.terminal_meta.contains_key(id))
    {
        jobs.claimed_order.pop_front();
    }
    while jobs
        .terminal_order
        .front()
        .is_some_and(|(id, _)| !jobs.terminal_meta.contains_key(id))
    {
        jobs.terminal_order.pop_front();
    }

    let mut candidate: Option<Arc<str>> = None;

    for (id, _) in &jobs.claimed_order {
        if protected_id.is_some_and(|p| p == id.as_ref()) {
            continue;
        }
        if let Some(meta) = jobs.terminal_meta.get(id) {
            if dim.matches(meta.storage) {
                candidate = Some(Arc::clone(id));
                break;
            }
        }
    }

    if candidate.is_none() && dim == EvictionDimension::AnyTerminal {
        for (id, _) in &jobs.terminal_order {
            if protected_id.is_some_and(|p| p == id.as_ref()) {
                continue;
            }
            if let Some(meta) = jobs.terminal_meta.get(id) {
                if matches!(meta.storage, TerminalStorageKind::NoResult) {
                    candidate = Some(Arc::clone(id));
                    break;
                }
            }
        }
    }

    if candidate.is_none() {
        for (id, _) in &jobs.terminal_order {
            if protected_id.is_some_and(|p| p == id.as_ref()) {
                continue;
            }
            if let Some(meta) = jobs.terminal_meta.get(id) {
                if dim.matches(meta.storage) {
                    candidate = Some(Arc::clone(id));
                    break;
                }
            }
        }
    }

    let Some(victim_id) = candidate else {
        return false;
    };
    let removed = evict_terminal_job_by_id(jobs, &victim_id, evicted);
    if removed {
        compact_terminal_queues_if_needed(jobs);
    }
    removed
}

fn evict_terminal_jobs_after_publish(
    jobs: &mut JobRegistry,
    state: &HttpAppState,
    protected_id: Option<&str>,
    evicted: &mut Vec<Arc<JobEntry>>,
) {
    while jobs.spool_bytes > state.max_spool_bytes {
        if !evict_one_for_dimension(jobs, EvictionDimension::Spooled, protected_id, evicted) {
            break;
        }
    }
    while jobs.unspooled_ram_bytes > state.max_unspooled_ram_bytes {
        if !evict_one_for_dimension(jobs, EvictionDimension::UnspooledRam, protected_id, evicted) {
            break;
        }
    }
    while jobs.by_id.len() > state.max_retained_jobs {
        if !evict_one_for_dimension(jobs, EvictionDimension::AnyTerminal, protected_id, evicted) {
            break;
        }
    }
}

fn compute_job_sweep_interval(job_ttl: Duration, claimed_job_ttl: Duration) -> Duration {
    (claimed_job_ttl.min(job_ttl) / 2).clamp(
        Duration::from_millis(MIN_JOB_SWEEP_INTERVAL_MS),
        Duration::from_millis(MAX_JOB_SWEEP_INTERVAL_MS),
    )
}

fn spawn_job_sweep_task(state: Arc<HttpAppState>) -> tokio::task::JoinHandle<()> {
    let sweep_interval = compute_job_sweep_interval(state.job_ttl, state.claimed_job_ttl);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(sweep_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            let notified = state.shutdown_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if state.shutting_down.load(Ordering::Acquire) {
                break;
            }
            tokio::select! {
                biased;
                _ = &mut notified => {
                    break;
                }
                _ = ticker.tick() => {
                    if state.shutting_down.load(Ordering::Acquire) {
                        break;
                    }
                    let mut evicted = Vec::new();
                    {
                        let mut jobs = lock_unpoison(&state.jobs);
                        let now = Instant::now();
                        prune_expired_terminal_jobs(
                            &mut jobs,
                            now,
                            state.job_ttl,
                            state.claimed_job_ttl,
                            &mut evicted,
                        );
                    }
                    DeferredJobCleanup::from_evicted(evicted).flush().await;
                }
            }
        }
    })
}

async fn materialize_job_status_response(
    entry: &JobEntry,
    snapshot: JobStatusSnapshot,
) -> std::result::Result<JobStatusResponse, ApiFailure> {
    let result = match (snapshot.result, snapshot.spooled_file) {
        (Some(res), _) => Some(res),
        (None, Some(spool_guard)) => {
            let loaded = tokio::task::spawn_blocking(move || -> Result<SolveResponse, Error> {
                let _cleanup_scope = SpoolBlockingCleanupScope::enter();
                let spool_guard = spool_guard;
                let bytes = fs::read(spool_guard.path())?;
                let parsed: SolveResponse = serde_json::from_slice(&bytes)?;
                Ok(parsed)
            })
            .await
            .map_err(|_| {
                api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "SPOOL_READ_FAILED",
                    "failed to join spool reader task",
                    true,
                )
            })?
            .map_err(|err| {
                api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "SPOOL_READ_FAILED",
                    format!("failed to load spooled job result: {err}"),
                    false,
                )
            })?;
            Some(loaded)
        }
        (None, None) => None,
    };
    Ok(JobStatusResponse {
        job_id: entry.job_id.to_string(),
        task_id: entry.task_id.to_string(),
        client_job_key: entry.client_job_key.to_string(),
        attempt: entry.attempt,
        status: snapshot.status,
        result,
        error: snapshot.error,
        elapsed_ms: snapshot.elapsed_ms,
    })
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

fn is_length_limit_error(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut current: Option<&dyn std::error::Error> = Some(err);
    while let Some(item) = current {
        if item.to_string().contains("length limit exceeded") {
            return true;
        }
        current = item.source();
    }
    false
}

fn payload_too_large_failure() -> ApiFailure {
    api_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "PAYLOAD_TOO_LARGE",
        format!("request body exceeded the {MAX_HTTP_BODY_BYTES} byte limit"),
        false,
    )
}

fn map_bytes_rejection(rejection: BytesRejection) -> ApiFailure {
    if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE || is_length_limit_error(&rejection) {
        payload_too_large_failure()
    } else {
        api_error(
            StatusCode::BAD_REQUEST,
            "INVALID_BODY",
            "failed to read request body",
            false,
        )
    }
}

fn map_axum_body_error(err: axum::Error) -> ApiFailure {
    if is_length_limit_error(&err) {
        payload_too_large_failure()
    } else {
        api_error(
            StatusCode::BAD_REQUEST,
            "INVALID_BODY",
            "failed to read request body",
            false,
        )
    }
}

fn map_query_rejection(rejection: QueryRejection) -> ApiFailure {
    api_error(
        StatusCode::BAD_REQUEST,
        "INVALID_QUERY",
        rejection.body_text(),
        false,
    )
}

fn is_http_token_byte(b: u8) -> bool {
    matches!(
        b,
        b'!' | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'\''
            | b'*'
            | b'+'
            | b'-'
            | b'.'
            | b'^'
            | b'_'
            | b'`'
            | b'|'
            | b'~'
            | b'0'..=b'9'
            | b'a'..=b'z'
            | b'A'..=b'Z'
    )
}

fn is_http_token(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.iter().copied().all(is_http_token_byte)
}

fn parse_json_media_type(raw: &[u8]) -> bool {
    let Some(slash_pos) = raw.iter().position(|&b| b == b'/') else {
        return false;
    };
    let media_type = &raw[..slash_pos];
    let bytes = &raw[slash_pos + 1..];
    if !is_http_token(media_type) || !media_type.eq_ignore_ascii_case(b"application") {
        return false;
    }
    let mut i = 0;
    while i < bytes.len() && is_http_token_byte(bytes[i]) {
        i += 1;
    }
    let subtype = &bytes[..i];
    let is_json_subtype = subtype.eq_ignore_ascii_case(b"json")
        || (subtype.len() > 5 && subtype[subtype.len() - 5..].eq_ignore_ascii_case(b"+json"));
    if !is_json_subtype {
        return false;
    }
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if i == bytes.len() {
        return true;
    }
    if bytes[i] != b';' {
        return false;
    }
    while i < bytes.len() {
        debug_assert_eq!(bytes[i], b';');
        i += 1;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i == bytes.len() {
            return true;
        }
        if bytes[i] == b';' {
            continue;
        }
        let name_start = i;
        while i < bytes.len() && is_http_token_byte(bytes[i]) {
            i += 1;
        }
        if i == name_start || i >= bytes.len() || bytes[i] != b'=' {
            return false;
        }
        i += 1;
        if i >= bytes.len() {
            return false;
        }
        if bytes[i] == b'"' {
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                match bytes[i] {
                    b'"' => {
                        i += 1;
                        closed = true;
                        break;
                    }
                    b'\\' => {
                        i += 1;
                        if i >= bytes.len() {
                            return false;
                        }
                        if !matches!(bytes[i], b'\t' | b' ' | 0x21..=0x7E | 0x80..=0xFF) {
                            return false;
                        }
                        i += 1;
                    }
                    b'\t' | b' ' | 0x21 | 0x23..=0x5B | 0x5D..=0x7E | 0x80..=0xFF => {
                        i += 1;
                    }
                    _ => return false,
                }
            }
            if !closed {
                return false;
            }
        } else {
            let val_start = i;
            while i < bytes.len() && is_http_token_byte(bytes[i]) {
                i += 1;
            }
            if i == val_start {
                return false;
            }
        }
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i < bytes.len() && bytes[i] != b';' {
            return false;
        }
    }
    true
}

fn is_json_content_type(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(axum::http::header::CONTENT_TYPE).iter();
    let Some(first) = values.next() else {
        return false;
    };
    if values.next().is_some() {
        return false;
    }
    parse_json_media_type(first.as_bytes())
}

async fn read_request_body_bounded(
    state: &HttpAppState,
    body: axum::body::Body,
) -> std::result::Result<axum::body::Bytes, ApiFailure> {
    let notified = state.shutdown_notify.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    if state.shutting_down.load(Ordering::Acquire) {
        return Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
            "server is shutting down",
            true,
        ));
    }
    tokio::select! {
        biased;
        _ = &mut notified => {
            Err(api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "request cancelled during server shutdown",
                true,
            ))
        }
        res = tokio::time::timeout(
            state.body_read_timeout,
            axum::body::to_bytes(body, MAX_HTTP_BODY_BYTES),
        ) => {
            match res {
                Ok(Ok(bytes)) => Ok(bytes),
                Ok(Err(err)) => Err(map_axum_body_error(err)),
                Err(_elapsed) => Err(api_error(
                    StatusCode::REQUEST_TIMEOUT,
                    "BODY_READ_TIMEOUT",
                    format!(
                        "request body read timed out after {} ms",
                        state.body_read_timeout.as_millis()
                    ),
                    true,
                )),
            }
        }
    }
}

async fn read_json_body_bounded<T: serde::de::DeserializeOwned>(
    state: &HttpAppState,
    request: Request,
) -> std::result::Result<T, ApiFailure> {
    if state.shutting_down.load(Ordering::Acquire) {
        return Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
            "server is shutting down",
            true,
        ));
    }
    if !is_json_content_type(request.headers()) {
        return Err(api_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "UNSUPPORTED_MEDIA_TYPE",
            "Expected request with `Content-Type: application/json`",
            false,
        ));
    }
    let bytes = read_request_body_bounded(state, request.into_body()).await?;
    let Json(value) = Json::<T>::from_bytes(&bytes).map_err(map_json_rejection)?;
    Ok(value)
}

fn map_json_rejection(rejection: JsonRejection) -> ApiFailure {
    match rejection {
        JsonRejection::MissingJsonContentType(_) => api_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "UNSUPPORTED_MEDIA_TYPE",
            "Expected request with `Content-Type: application/json`",
            false,
        ),
        JsonRejection::BytesRejection(bytes_rejection) => map_bytes_rejection(bytes_rejection),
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

async fn healthz_handler(State(state): State<Arc<HttpAppState>>) -> Response {
    if state.shutting_down.load(Ordering::Acquire) {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
            "server is shutting down",
            true,
        )
        .into_response();
    }
    Json(HealthResponse {
        ok: true,
        http_api_version: HTTP_API_VERSION.to_string(),
        data_fingerprint: state.core.data_fingerprint.clone(),
    })
    .into_response()
}

async fn capabilities_handler(
    State(state): State<Arc<HttpAppState>>,
) -> Json<CapabilitiesResponse> {
    Json(CapabilitiesResponse {
        http_api_version: HTTP_API_VERSION.to_string(),
        contract_version: HTTP_CONTRACT_VERSION,
        schedule_model: SCHEDULE_MODEL_ID.to_string(),
        features: vec![
            "auto_rotation".to_string(),
            "dorm_slot_locks_v1".to_string(),
            "jobs".to_string(),
            "maa_preset_queue_export_v1".to_string(),
            "manual_evaluate".to_string(),
            "mood_simulate".to_string(),
            "mood_v2".to_string(),
            "schedule_export".to_string(),
            "schedule_import".to_string(),
            "solve".to_string(),
        ],
        solver_executable_sha256: state.solver_executable_sha256.clone(),
        solver_git_commit: Some(state.solver_git_commit.clone()),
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
) -> tokio::sync::oneshot::Receiver<std::thread::Result<R>>
where
    R: Send + 'static,
    F: FnOnce(CancelToken) -> R + Send + 'static,
{
    let pool = Arc::clone(&lane.pool);
    let state_worker = Arc::clone(state);
    let tag_worker = tag.clone();
    let tag_supervisor = tag;
    let state_sup = Arc::clone(state);
    let inflight = InflightTracker::enter(state);

    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    pool.spawn_isolated(
        move || {
            struct ChunkExitGuard {
                state: Arc<HttpAppState>,
                tag: String,
            }
            impl Drop for ChunkExitGuard {
                fn drop(&mut self) {
                    self.state.log_lifecycle("last_chunk_exit", &self.tag);
                }
            }
            state_worker.log_lifecycle("next_request_start", &tag_worker);
            let _exit_guard = ChunkExitGuard {
                state: Arc::clone(&state_worker),
                tag: tag_worker,
            };
            work(cancel)
        },
        move |res| {
            let _ = done_tx.send(res);
        },
    );

    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _inflight = inflight;
        let join_res = done_rx.await;
        // Release SemaphorePermit ONLY AFTER Rayon worker + TLS guards completely exit.
        drop(lease);
        state_sup.log_lifecycle("permit_released", &tag_supervisor);
        if let Ok(res) = join_res {
            let _ = tx.send(res);
        }
    });
    rx
}

async fn solve_handler(
    State(state): State<Arc<HttpAppState>>,
    request: Request,
) -> std::result::Result<Json<SolveResponse>, ApiFailure> {
    let request: SolveRequest = read_json_body_bounded(&state, request).await?;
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
    let _sync_cancel_guard = register_sync_cancel(&state, &cancel)?;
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
        Ok(Ok(Ok(Ok(response)))) => {
            drop_guard.disarm();
            if let Some(plan_err) = response.error.as_ref() {
                return Err(api_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "PLAN_FAILED",
                    plan_err.message.clone(),
                    false,
                ));
            }
            Ok(Json(response))
        }
        Ok(Ok(Ok(Err(Error::Cancelled)))) if state.shutting_down.load(Ordering::Acquire) => {
            drop_guard.disarm();
            Err(api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "request cancelled during server shutdown",
                true,
            ))
        }
        Ok(Ok(Ok(Err(error)))) => {
            drop_guard.disarm();
            Err(map_core_error_to_api(error))
        }
        Ok(Ok(Err(_panic))) => {
            drop_guard.disarm();
            Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "SOLVER_PANIC",
                "solver panicked during execution",
                false,
            ))
        }
        Ok(Err(_)) => {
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

fn parse_client_job_key(key: &str) -> Result<(&str, u64), ApiFailure> {
    if key.len() > MAX_CLIENT_JOB_KEY_BYTES {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "INVALID_CLIENT_JOB_KEY",
            format!("client_job_key must not exceed {MAX_CLIENT_JOB_KEY_BYTES} bytes"),
            false,
        ));
    }
    if key != key.trim() {
        return Err(api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_CLIENT_JOB_KEY",
            "client_job_key must not contain leading or trailing whitespace",
            false,
        ));
    }
    let rest = key.strip_prefix("task:").ok_or_else(|| {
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
    if task_id.len() > MAX_TASK_ID_BYTES {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "INVALID_CLIENT_JOB_KEY",
            format!("client_job_key task_id must not exceed {MAX_TASK_ID_BYTES} bytes"),
            false,
        ));
    }
    if task_id.is_empty() || task_id.contains(':') || task_id.chars().any(char::is_whitespace) {
        return Err(api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_CLIENT_JOB_KEY",
            "client_job_key task_id must be non-empty and must not contain ':' or whitespace",
            false,
        ));
    }
    if attempt_str.is_empty()
        || !attempt_str.bytes().all(|b| b.is_ascii_digit())
        || (attempt_str.len() > 1 && attempt_str.starts_with('0'))
    {
        return Err(api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "INVALID_CLIENT_JOB_KEY",
            "client_job_key attempt must be a canonical unsigned integer",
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
    Ok((task_id, attempt))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExternalCancelCause {
    Shutdown,
    ClientDelete,
}

fn external_cancel_cause(snap: &JobSnapshot, state: &HttpAppState) -> Option<ExternalCancelCause> {
    if state.shutting_down.load(Ordering::Acquire) {
        Some(ExternalCancelCause::Shutdown)
    } else if snap.cancel_requested || snap.status == ContractJobState::Cancelled {
        Some(ExternalCancelCause::ClientDelete)
    } else {
        None
    }
}

struct PreparedSpoolResult {
    solve_resp: SolveResponse,
    result_bytes: usize,
    spooled_file: Option<Arc<SpoolFileGuard>>,
}

enum JobExecutionOutcome {
    Solved(PreparedSpoolResult),
    ResultTooLarge {
        result_bytes: usize,
        max_spool_bytes: u64,
        max_unspooled_ram_bytes: u64,
    },
    CoreError(Error),
    WorkerPanicked,
    WorkerJoinFailed,
    TimedOut,
}

enum TerminalUpdate {
    Execution(JobExecutionOutcome),
    PermitFailed(ApiFailure),
    CancelledBeforeRun(ExternalCancelCause),
    TaskAborted,
}

fn clear_snapshot_payload(
    snap: &mut JobSnapshot,
    discarded_spools: &mut Vec<Arc<SpoolFileGuard>>,
    discarded_results: &mut Vec<SolveResponse>,
) {
    if let Some(prev_res) = snap.result.take() {
        discarded_results.push(prev_res);
    }
    if let Some(prev_spool) = snap.spooled_file.take() {
        discarded_spools.push(prev_spool);
    }
    snap.result_bytes = 0;
}

fn finalize_job_snapshot(
    snap: &mut JobSnapshot,
    state: &HttpAppState,
    outcome: JobExecutionOutcome,
    elapsed_ms: u64,
    discarded_spools: &mut Vec<Arc<SpoolFileGuard>>,
    discarded_results: &mut Vec<SolveResponse>,
) {
    if let Some(cause) = external_cancel_cause(snap, state) {
        if let JobExecutionOutcome::Solved(prepared) = outcome {
            if let Some(spool) = prepared.spooled_file {
                discarded_spools.push(spool);
            }
            discarded_results.push(prepared.solve_resp);
        }
        clear_snapshot_payload(snap, discarded_spools, discarded_results);
        snap.status = ContractJobState::Cancelled;
        snap.error = Some(ApiErrorResponse {
            code: "CANCELLED".to_string(),
            message: match cause {
                ExternalCancelCause::Shutdown => "job cancelled during server shutdown".to_string(),
                ExternalCancelCause::ClientDelete => "job cancelled".to_string(),
            },
            retryable: false,
        });
        snap.elapsed_ms = Some(elapsed_ms);
        return;
    }

    match outcome {
        JobExecutionOutcome::Solved(prepared) => {
            clear_snapshot_payload(snap, discarded_spools, discarded_results);
            if let Some(plan_err) = prepared.solve_resp.error.clone() {
                snap.status = ContractJobState::Failed;
                snap.result = Some(prepared.solve_resp);
                snap.result_bytes = prepared.result_bytes;
                snap.spooled_file = prepared.spooled_file;
                snap.error = Some(ApiErrorResponse {
                    code: "PLAN_FAILED".to_string(),
                    message: plan_err.message,
                    retryable: false,
                });
            } else {
                snap.status = ContractJobState::Succeeded;
                snap.result = Some(prepared.solve_resp);
                snap.result_bytes = prepared.result_bytes;
                snap.spooled_file = prepared.spooled_file;
                snap.error = None;
            }
        }
        JobExecutionOutcome::ResultTooLarge {
            result_bytes,
            max_spool_bytes,
            max_unspooled_ram_bytes,
        } => {
            clear_snapshot_payload(snap, discarded_spools, discarded_results);
            snap.status = ContractJobState::Failed;
            snap.error = Some(ApiErrorResponse {
                code: "RESPONSE_TOO_LARGE".to_string(),
                message: format!(
                    "job result size ({result_bytes} bytes) exceeds max_spool_bytes ({max_spool_bytes}) and max_unspooled_ram_bytes ({max_unspooled_ram_bytes})"
                ),
                retryable: false,
            });
        }
        JobExecutionOutcome::CoreError(Error::Cancelled) => {
            clear_snapshot_payload(snap, discarded_spools, discarded_results);
            snap.status = ContractJobState::Cancelled;
            snap.error = Some(ApiErrorResponse {
                code: "CANCELLED".to_string(),
                message: "job cancelled".to_string(),
                retryable: false,
            });
        }
        JobExecutionOutcome::CoreError(err) => {
            clear_snapshot_payload(snap, discarded_spools, discarded_results);
            snap.status = ContractJobState::Failed;
            snap.error = Some(map_core_error_to_api(err).body);
        }
        JobExecutionOutcome::WorkerPanicked => {
            clear_snapshot_payload(snap, discarded_spools, discarded_results);
            snap.status = ContractJobState::Failed;
            snap.error = Some(ApiErrorResponse {
                code: "SOLVER_PANIC".to_string(),
                message: "solver panicked during job execution".to_string(),
                retryable: false,
            });
        }
        JobExecutionOutcome::WorkerJoinFailed => {
            clear_snapshot_payload(snap, discarded_spools, discarded_results);
            snap.status = ContractJobState::Failed;
            snap.error = Some(ApiErrorResponse {
                code: "WORKER_JOIN_FAILED".to_string(),
                message: "job worker failed unexpectedly".to_string(),
                retryable: false,
            });
        }
        JobExecutionOutcome::TimedOut => {
            clear_snapshot_payload(snap, discarded_spools, discarded_results);
            snap.status = ContractJobState::Failed;
            snap.error = Some(ApiErrorResponse {
                code: "SOLVE_TIMEOUT".to_string(),
                message: format!("job timed out after {} ms", state.solve_timeout.as_millis()),
                retryable: true,
            });
        }
    }
    snap.elapsed_ms = Some(elapsed_ms);
}

async fn submit_job_handler(
    State(state): State<Arc<HttpAppState>>,
    request: Request,
) -> std::result::Result<(StatusCode, Json<JobSubmitResponse>), ApiFailure> {
    let submit: JobSubmitRequest = read_json_body_bounded(&state, request).await?;
    if state.shutting_down.load(Ordering::Acquire) {
        return Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
            "server is shutting down",
            true,
        ));
    }
    let (task_id_str, attempt) = parse_client_job_key(&submit.client_job_key)?;
    let validated = validate_solve_request(&submit.request).map_err(|err| {
        api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "VALIDATION_ERROR",
            err.to_string(),
            false,
        )
    })?;

    let task_id: Arc<str> = Arc::from(task_id_str);
    let canonical_key = (Arc::clone(&task_id), attempt);
    let mut evicted: Vec<Arc<JobEntry>> = Vec::new();
    let admission: std::result::Result<
        std::result::Result<JobSubmitResponse, (Arc<JobEntry>, QueuedLaneReservation)>,
        ApiFailure,
    > = (|| {
        let mut jobs = lock_unpoison(&state.jobs);
        let now = Instant::now();
        prune_expired_terminal_jobs(
            &mut jobs,
            now,
            state.job_ttl,
            state.claimed_job_ttl,
            &mut evicted,
        );
        if let Some(existing_id) = jobs.id_by_key.get(&canonical_key).cloned() {
            if let Some(existing) = jobs.by_id.get(&existing_id) {
                let status = lock_unpoison(&existing.snapshot).status;
                return Ok(Ok(JobSubmitResponse {
                    job_id: existing.job_id.to_string(),
                    task_id: existing.task_id.to_string(),
                    client_job_key: existing.client_job_key.to_string(),
                    attempt: existing.attempt,
                    status,
                }));
            }
        }
        if state.shutting_down.load(Ordering::Acquire) {
            return Err(api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "server is shutting down",
                true,
            ));
        }

        loop {
            let pressure = check_admission_pressure(&jobs, &state);
            if !pressure.any() {
                break;
            }
            if pressure.spool_full {
                if !evict_one_for_dimension(
                    &mut jobs,
                    EvictionDimension::Spooled,
                    None,
                    &mut evicted,
                ) {
                    break;
                }
            } else if pressure.unspooled_full {
                if !evict_one_for_dimension(
                    &mut jobs,
                    EvictionDimension::UnspooledRam,
                    None,
                    &mut evicted,
                ) {
                    break;
                }
            } else if pressure.retained_full {
                if !evict_one_for_dimension(
                    &mut jobs,
                    EvictionDimension::AnyTerminal,
                    None,
                    &mut evicted,
                ) {
                    break;
                }
            }
        }

        if check_admission_pressure(&jobs, &state).any() {
            return Err(api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "JOB_SPOOL_FULL",
                "retained job or spool capacity reached",
                true,
            ));
        }

        let reservation = state.slow.reserve_queued_slot()?;
        let seq = state.next_job_seq.fetch_add(1, Ordering::Relaxed);
        let job_id: Arc<str> = Arc::from(format!("job-{}-{seq}", state.boot_id));
        let client_job_key: Arc<str> = Arc::from(submit.client_job_key.as_str());
        let entry = Arc::new(JobEntry {
            job_id: Arc::clone(&job_id),
            task_id,
            client_job_key,
            attempt,
            cancel: CancelToken::new(),
            cancel_notify: Notify::new(),
            spool_slot_held: AtomicBool::new(true),
            snapshot: Mutex::new(JobSnapshot {
                status: ContractJobState::Queued,
                cancel_requested: false,
                terminal_recorded: false,
                result: None,
                result_bytes: 0,
                spooled_file: None,
                error: None,
                elapsed_ms: None,
            }),
        });
        jobs.reserved_spool_slots += 1;
        jobs.id_by_key.insert(canonical_key, Arc::clone(&job_id));
        jobs.active_job_ids.insert(Arc::clone(&job_id));
        jobs.by_id.insert(job_id, Arc::clone(&entry));
        Ok(Err((entry, reservation)))
    })();
    let cleanup = DeferredJobCleanup::from_evicted(evicted);
    let (entry, reservation) = match admission {
        Ok(Ok(existing_resp)) => {
            cleanup.flush().await;
            return Ok((StatusCode::ACCEPTED, Json(existing_resp)));
        }
        Ok(Err(admitted)) => admitted,
        Err(err) => {
            cleanup.flush().await;
            return Err(err);
        }
    };

    let state_bg = Arc::clone(&state);
    let entry_bg = Arc::clone(&entry);
    let inflight = InflightTracker::enter(&state);
    let (flushed_tx, flushed_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _inflight = inflight;
        let started = Instant::now();
        struct JobFinalizeGuard {
            state: Arc<HttpAppState>,
            entry: Arc<JobEntry>,
            started: Instant,
            done: bool,
        }
        impl Drop for JobFinalizeGuard {
            fn drop(&mut self) {
                if self.done {
                    return;
                }
                drop(publish_terminal_job_deferred(
                    &self.state,
                    &self.entry,
                    TerminalUpdate::TaskAborted,
                    self.started.elapsed().as_millis() as u64,
                ));
            }
        }
        let mut finalize_guard = JobFinalizeGuard {
            state: Arc::clone(&state_bg),
            entry: Arc::clone(&entry_bg),
            started,
            done: false,
        };

        cleanup.flush().await;
        let _ = flushed_tx.send(());

        let lease = match state_bg
            .slow
            .wait_for_permit_with_reservation(
                reservation,
                Some(&entry_bg.cancel),
                Some(&entry_bg.cancel_notify),
            )
            .await
        {
            Ok(lease) => lease,
            Err(failure) => {
                let term_cleanup = publish_terminal_job_deferred(
                    &state_bg,
                    &entry_bg,
                    TerminalUpdate::PermitFailed(failure),
                    started.elapsed().as_millis() as u64,
                );
                finalize_guard.done = true;
                term_cleanup.flush().await;
                return;
            }
        };

        let pre_run_cancel = {
            let mut snap = lock_unpoison(&entry_bg.snapshot);
            if let Some(cause) = external_cancel_cause(&snap, &state_bg) {
                Some(cause)
            } else {
                snap.status = ContractJobState::Running;
                None
            }
        };
        if let Some(cause) = pre_run_cancel {
            drop(lease);
            let term_cleanup = publish_terminal_job_deferred(
                &state_bg,
                &entry_bg,
                TerminalUpdate::CancelledBeforeRun(cause),
                started.elapsed().as_millis() as u64,
            );
            finalize_guard.done = true;
            term_cleanup.flush().await;
            return;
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
        let exec_outcome = match outcome {
            Ok(Ok(Ok(Ok(solve_resp)))) => {
                let already_cancelled = {
                    let snap = lock_unpoison(&entry_bg.snapshot);
                    external_cancel_cause(&snap, &state_bg).is_some()
                };
                if already_cancelled {
                    JobExecutionOutcome::CoreError(Error::Cancelled)
                } else {
                    let spool_dir = Arc::clone(&state_bg.spool_dir);
                    let job_id = Arc::clone(&entry_bg.job_id);
                    let max_spool_bytes = state_bg.max_spool_bytes;
                    let max_unspooled_ram_bytes = state_bg.max_unspooled_ram_bytes;
                    let prepared = tokio::task::spawn_blocking(move || {
                        match serde_json::to_vec(&solve_resp) {
                            Ok(bytes) => {
                                let len = bytes.len();
                                let len_u64 = len as u64;
                                let spooled_file = if spool_dir.is_writable()
                                    && len_u64 <= max_spool_bytes
                                {
                                    match spool_dir.write_result_atomic(&job_id, &bytes) {
                                        Ok(guard) => Some(guard),
                                        Err(err) => {
                                            eprintln!(
                                                "warning: failed to spool result for {job_id}: {err}; retaining in RAM"
                                            );
                                            None
                                        }
                                    }
                                } else {
                                    None
                                };
                                if spooled_file.is_none() && len_u64 > max_unspooled_ram_bytes {
                                    return JobExecutionOutcome::ResultTooLarge {
                                        result_bytes: len,
                                        max_spool_bytes,
                                        max_unspooled_ram_bytes,
                                    };
                                }
                                JobExecutionOutcome::Solved(PreparedSpoolResult {
                                    solve_resp,
                                    result_bytes: len,
                                    spooled_file,
                                })
                            }
                            Err(err) => {
                                eprintln!(
                                    "warning: failed to serialize result for spooling {job_id}: {err}"
                                );
                                JobExecutionOutcome::Solved(PreparedSpoolResult {
                                    solve_resp,
                                    result_bytes: 0,
                                    spooled_file: None,
                                })
                            }
                        }
                    })
                    .await;
                    match prepared {
                        Ok(res) => res,
                        Err(_) => JobExecutionOutcome::WorkerJoinFailed,
                    }
                }
            }
            Ok(Ok(Ok(Err(err)))) => JobExecutionOutcome::CoreError(err),
            Ok(Ok(Err(_panic))) => JobExecutionOutcome::WorkerPanicked,
            Ok(Err(_)) => JobExecutionOutcome::WorkerJoinFailed,
            Err(_elapsed) => {
                cancel.cancel();
                state_bg.log_lifecycle("cancel_set", &tag);
                JobExecutionOutcome::TimedOut
            }
        };
        let term_cleanup = publish_terminal_job_deferred(
            &state_bg,
            &entry_bg,
            TerminalUpdate::Execution(exec_outcome),
            started.elapsed().as_millis() as u64,
        );
        finalize_guard.done = true;
        term_cleanup.flush().await;
    });
    let _ = flushed_rx.await;

    Ok((
        StatusCode::ACCEPTED,
        Json(JobSubmitResponse {
            job_id: entry.job_id.to_string(),
            task_id: entry.task_id.to_string(),
            client_job_key: entry.client_job_key.to_string(),
            attempt,
            status: ContractJobState::Queued,
        }),
    ))
}

fn publish_terminal_job_deferred(
    state: &HttpAppState,
    entry: &JobEntry,
    update: TerminalUpdate,
    elapsed_ms: u64,
) -> DeferredJobCleanup {
    let mut cleanup = DeferredJobCleanup::default();
    {
        let mut jobs = lock_unpoison(&state.jobs);
        let (has_result, result_bytes, has_spooled_file) = {
            let mut snap = lock_unpoison(&entry.snapshot);
            if snap.terminal_recorded {
                if let TerminalUpdate::Execution(JobExecutionOutcome::Solved(prepared)) = update {
                    if let Some(spool) = prepared.spooled_file {
                        cleanup.discarded_spools.push(spool);
                    }
                    cleanup.discarded_results.push(prepared.solve_resp);
                }
                return cleanup;
            }
            match update {
                TerminalUpdate::Execution(outcome) => {
                    finalize_job_snapshot(
                        &mut snap,
                        state,
                        outcome,
                        elapsed_ms,
                        &mut cleanup.discarded_spools,
                        &mut cleanup.discarded_results,
                    );
                }
                TerminalUpdate::PermitFailed(failure) => {
                    clear_snapshot_payload(
                        &mut snap,
                        &mut cleanup.discarded_spools,
                        &mut cleanup.discarded_results,
                    );
                    let cause = external_cancel_cause(&snap, state);
                    if cause.is_some() || failure.body.code == "CANCELLED" {
                        snap.status = ContractJobState::Cancelled;
                        snap.error = Some(ApiErrorResponse {
                            code: "CANCELLED".to_string(),
                            message: match cause {
                                Some(ExternalCancelCause::Shutdown) => {
                                    "job cancelled during server shutdown".to_string()
                                }
                                _ => "job cancelled while waiting in queue".to_string(),
                            },
                            retryable: false,
                        });
                    } else {
                        snap.status = ContractJobState::Failed;
                        snap.error = Some(failure.body);
                    }
                    snap.elapsed_ms = Some(elapsed_ms);
                }
                TerminalUpdate::CancelledBeforeRun(cause) => {
                    clear_snapshot_payload(
                        &mut snap,
                        &mut cleanup.discarded_spools,
                        &mut cleanup.discarded_results,
                    );
                    let effective_cause = external_cancel_cause(&snap, state).unwrap_or(cause);
                    snap.status = ContractJobState::Cancelled;
                    snap.error = Some(ApiErrorResponse {
                        code: "CANCELLED".to_string(),
                        message: match effective_cause {
                            ExternalCancelCause::Shutdown => {
                                "job cancelled during server shutdown".to_string()
                            }
                            ExternalCancelCause::ClientDelete => {
                                "job cancelled before execution started".to_string()
                            }
                        },
                        retryable: false,
                    });
                    snap.elapsed_ms = Some(elapsed_ms);
                }
                TerminalUpdate::TaskAborted => {
                    if !matches!(
                        snap.status,
                        ContractJobState::Succeeded
                            | ContractJobState::Failed
                            | ContractJobState::Cancelled
                    ) {
                        clear_snapshot_payload(
                            &mut snap,
                            &mut cleanup.discarded_spools,
                            &mut cleanup.discarded_results,
                        );
                        if let Some(cause) = external_cancel_cause(&snap, state) {
                            snap.status = ContractJobState::Cancelled;
                            snap.error = Some(ApiErrorResponse {
                                code: "CANCELLED".to_string(),
                                message: match cause {
                                    ExternalCancelCause::Shutdown => {
                                        "job cancelled during server shutdown".to_string()
                                    }
                                    ExternalCancelCause::ClientDelete => {
                                        "job cancelled".to_string()
                                    }
                                },
                                retryable: false,
                            });
                        } else {
                            snap.status = ContractJobState::Failed;
                            snap.error = Some(ApiErrorResponse {
                                code: "JOB_TASK_ABORTED".to_string(),
                                message: "job background task exited unexpectedly".to_string(),
                                retryable: false,
                            });
                        }
                        snap.elapsed_ms = Some(elapsed_ms);
                    } else if snap.elapsed_ms.is_none() {
                        snap.elapsed_ms = Some(elapsed_ms);
                    }
                }
            }
            snap.terminal_recorded = true;
            (
                snap.result.is_some(),
                snap.result_bytes,
                snap.spooled_file.is_some(),
            )
        };

        let now = Instant::now();
        jobs.active_job_ids.remove(&entry.job_id);
        if entry.spool_slot_held.swap(false, Ordering::AcqRel) {
            jobs.reserved_spool_slots = jobs.reserved_spool_slots.saturating_sub(1);
        }
        let storage = if has_result {
            if has_spooled_file {
                let bytes = result_bytes as u64;
                jobs.spool_bytes = jobs.spool_bytes.saturating_add(bytes);
                jobs.spooled_count += 1;
                jobs.ram_lru
                    .push_back((Arc::clone(&entry.job_id), result_bytes));
                jobs.ram_result_bytes = jobs.ram_result_bytes.saturating_add(result_bytes);
                while jobs.ram_lru.len() > MAX_IN_MEMORY_RESULTS
                    || jobs.ram_result_bytes > MAX_IN_MEMORY_RESULT_BYTES
                {
                    let Some((old_id, old_bytes)) = jobs.ram_lru.pop_front() else {
                        break;
                    };
                    jobs.ram_result_bytes = jobs.ram_result_bytes.saturating_sub(old_bytes);
                    if let Some(old_entry) = jobs.by_id.get(&old_id) {
                        let mut old_snap = lock_unpoison(&old_entry.snapshot);
                        if old_snap.spooled_file.is_some() {
                            if let Some(old_res) = old_snap.result.take() {
                                cleanup.discarded_results.push(old_res);
                            }
                        }
                    }
                }
                TerminalStorageKind::Spooled { bytes }
            } else {
                let bytes = result_bytes as u64;
                jobs.unspooled_ram_bytes = jobs.unspooled_ram_bytes.saturating_add(bytes);
                jobs.unspooled_count += 1;
                TerminalStorageKind::UnspooledRam { bytes }
            }
        } else {
            TerminalStorageKind::NoResult
        };

        jobs.terminal_meta.insert(
            Arc::clone(&entry.job_id),
            TerminalJobMeta {
                finished_at: now,
                claimed_at: None,
                storage,
            },
        );
        jobs.terminal_order
            .push_back((Arc::clone(&entry.job_id), now));
        prune_expired_terminal_jobs(
            &mut jobs,
            now,
            state.job_ttl,
            state.claimed_job_ttl,
            &mut cleanup.evicted,
        );
        evict_terminal_jobs_after_publish(
            &mut jobs,
            state,
            Some(entry.job_id.as_ref()),
            &mut cleanup.evicted,
        );
    }
    cleanup
}

async fn get_job_handler(
    State(state): State<Arc<HttpAppState>>,
    Path(id): Path<String>,
) -> std::result::Result<Json<JobStatusResponse>, ApiFailure> {
    let mut evicted: Vec<Arc<JobEntry>> = Vec::new();
    let lookup: std::result::Result<(Arc<JobEntry>, JobStatusSnapshot, bool), ApiFailure> =
        (|| {
            let mut jobs = lock_unpoison(&state.jobs);
            let now = Instant::now();
            if jobs.terminal_meta.get(id.as_str()).is_some_and(|meta| {
                is_terminal_meta_expired(meta, now, state.job_ttl, state.claimed_job_ttl)
            }) {
                evict_terminal_job_by_id(&mut jobs, id.as_str(), &mut evicted);
                prune_expired_terminal_jobs(
                    &mut jobs,
                    now,
                    state.job_ttl,
                    state.claimed_job_ttl,
                    &mut evicted,
                );
                return Err(api_error(
                    StatusCode::NOT_FOUND,
                    "JOB_NOT_FOUND",
                    format!("job {id:?} not found"),
                    false,
                ));
            }
            let Some(entry) = jobs.by_id.get(id.as_str()).cloned() else {
                return Err(api_error(
                    StatusCode::NOT_FOUND,
                    "JOB_NOT_FOUND",
                    format!("job {id:?} not found"),
                    false,
                ));
            };
            let snapshot = {
                let guard = lock_unpoison(&entry.snapshot);
                guard.to_status_snapshot()
            };
            let needs_spool_read = snapshot.result.is_none() && snapshot.spooled_file.is_some();
            if !needs_spool_read {
                let mut newly_claimed = false;
                if let Some(meta) = jobs.terminal_meta.get_mut(id.as_str()) {
                    if meta.claimed_at.is_none() {
                        meta.claimed_at = Some(now);
                        newly_claimed = true;
                    }
                }
                if newly_claimed {
                    jobs.claimed_order
                        .push_back((Arc::clone(&entry.job_id), now));
                }
            }
            Ok((entry, snapshot, needs_spool_read))
        })();
    DeferredJobCleanup::from_evicted(evicted).flush().await;
    let (entry, snapshot, needs_spool_read) = lookup?;
    let response = materialize_job_status_response(&entry, snapshot).await?;
    if needs_spool_read {
        let mut jobs = lock_unpoison(&state.jobs);
        let claimed_now = Instant::now();
        let mut newly_claimed = false;
        if let Some(meta) = jobs.terminal_meta.get_mut(id.as_str()) {
            if meta.claimed_at.is_none() {
                meta.claimed_at = Some(claimed_now);
                newly_claimed = true;
            }
        }
        if newly_claimed {
            jobs.claimed_order
                .push_back((Arc::clone(&entry.job_id), claimed_now));
        }
    }
    Ok(Json(response))
}

#[derive(serde::Deserialize, Default)]
struct DeleteJobQuery {
    #[serde(default)]
    client_job_key: Option<String>,
}

async fn delete_job_handler(
    State(state): State<Arc<HttpAppState>>,
    Path(id): Path<String>,
    query: std::result::Result<Query<DeleteJobQuery>, QueryRejection>,
    headers: HeaderMap,
    request: Request,
) -> std::result::Result<Json<JobStatusResponse>, ApiFailure> {
    let Query(query) = query.map_err(map_query_rejection)?;
    let _ = read_request_body_bounded(&state, request.into_body()).await?;
    let header_key = match headers.get("x-expected-client-job-key") {
        Some(raw) => {
            let s = raw.to_str().map_err(|_| {
                api_error(
                    StatusCode::BAD_REQUEST,
                    "INVALID_HEADER",
                    "x-expected-client-job-key header must be valid ASCII/UTF-8",
                    false,
                )
            })?;
            Some(s.to_string())
        }
        None => None,
    };
    let expected_client_job_key = match (header_key, query.client_job_key) {
        (Some(h), Some(q)) if h != q => {
            return Err(api_error(
                StatusCode::CONFLICT,
                "JOB_IDENTITY_MISMATCH",
                format!("expected client_job_key header {h:?} disagrees with query {q:?}"),
                false,
            ));
        }
        (Some(h), _) => Some(h),
        (None, Some(q)) => Some(q),
        (None, None) => None,
    };

    let mut evicted: Vec<Arc<JobEntry>> = Vec::new();
    let cancel_lookup: std::result::Result<(Arc<JobEntry>, bool, JobStatusSnapshot), ApiFailure> =
        (|| {
            let mut jobs = lock_unpoison(&state.jobs);
            let now = Instant::now();
            if jobs.terminal_meta.get(id.as_str()).is_some_and(|meta| {
                is_terminal_meta_expired(meta, now, state.job_ttl, state.claimed_job_ttl)
            }) {
                evict_terminal_job_by_id(&mut jobs, id.as_str(), &mut evicted);
                prune_expired_terminal_jobs(
                    &mut jobs,
                    now,
                    state.job_ttl,
                    state.claimed_job_ttl,
                    &mut evicted,
                );
                return Err(api_error(
                    StatusCode::NOT_FOUND,
                    "JOB_NOT_FOUND",
                    format!("job {id:?} not found"),
                    false,
                ));
            }
            let Some(entry) = jobs.by_id.get(id.as_str()).cloned() else {
                return Err(api_error(
                    StatusCode::NOT_FOUND,
                    "JOB_NOT_FOUND",
                    format!("job {id:?} not found"),
                    false,
                ));
            };
            if let Some(expected_key) = expected_client_job_key.as_deref() {
                if entry.client_job_key.as_ref() != expected_key {
                    return Err(api_error(
                        StatusCode::CONFLICT,
                        "JOB_IDENTITY_MISMATCH",
                        format!(
                            "job {id:?} client_job_key mismatch (expected {expected_key:?}, actual {:?})",
                            entry.client_job_key
                        ),
                        false,
                    ));
                }
            }
            let (already_terminal, snapshot) = {
                let mut snap = lock_unpoison(&entry.snapshot);
                let already_terminal = match snap.status {
                    ContractJobState::Succeeded
                    | ContractJobState::Failed
                    | ContractJobState::Cancelled => true,
                    ContractJobState::Queued => {
                        snap.cancel_requested = true;
                        entry.cancel.cancel();
                        entry.cancel_notify.notify_waiters();
                        snap.status = ContractJobState::Cancelled;
                        snap.result = None;
                        snap.error = Some(ApiErrorResponse {
                            code: "CANCELLED".to_string(),
                            message: "job cancelled".to_string(),
                            retryable: false,
                        });
                        false
                    }
                    ContractJobState::Running => {
                        snap.cancel_requested = true;
                        entry.cancel.cancel();
                        entry.cancel_notify.notify_waiters();
                        false
                    }
                };
                let snapshot = snap.to_status_snapshot();
                (already_terminal, snapshot)
            };
            Ok((entry, already_terminal, snapshot))
        })();
    DeferredJobCleanup::from_evicted(evicted).flush().await;
    let (entry, already_terminal, snapshot) = cancel_lookup?;
    if !already_terminal {
        state.log_lifecycle("cancel_set", &format!("job:{id}"));
    }

    Ok(Json(
        materialize_job_status_response(&entry, snapshot).await?,
    ))
}

async fn manual_evaluate_handler(
    State(state): State<Arc<HttpAppState>>,
    request: Request,
) -> std::result::Result<Json<infra_core::contracts::ManualEvaluateResponse>, ApiFailure> {
    let request: ManualEvaluateRequest = read_json_body_bounded(&state, request).await?;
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
    let _sync_cancel_guard = register_sync_cancel(&state, &cancel)?;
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
        Ok(Ok(Ok(Ok(resp)))) => {
            drop_guard.disarm();
            Ok(Json(resp))
        }
        Ok(Ok(Ok(Err(Error::Cancelled)))) if state.shutting_down.load(Ordering::Acquire) => {
            drop_guard.disarm();
            Err(api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "request cancelled during server shutdown",
                true,
            ))
        }
        Ok(Ok(Ok(Err(error)))) => {
            drop_guard.disarm();
            Err(map_core_error_to_api(error))
        }
        Ok(Ok(Err(_panic))) => {
            drop_guard.disarm();
            Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "MANUAL_EVAL_PANIC",
                "manual evaluator panicked",
                false,
            ))
        }
        Ok(Err(_)) => {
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

struct BoundedCancelWriter<'a> {
    buf: Vec<u8>,
    max_bytes: usize,
    cancel: &'a CancelToken,
    writes: usize,
    cancelled: bool,
    limit_exceeded: bool,
}

impl<'a> BoundedCancelWriter<'a> {
    fn new(max_bytes: usize, cancel: &'a CancelToken) -> Self {
        Self {
            buf: Vec::new(),
            max_bytes,
            cancel,
            writes: 0,
            cancelled: false,
            limit_exceeded: false,
        }
    }
}

impl std::io::Write for BoundedCancelWriter<'_> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.writes = self.writes.wrapping_add(1);
        if (self.writes & 63) == 0 && self.cancel.is_cancelled() {
            self.cancelled = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "cancelled",
            ));
        }
        if self.buf.len().saturating_add(data.len()) > self.max_bytes {
            self.limit_exceeded = true;
            return Err(std::io::Error::other("response byte budget exceeded"));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

enum MoodEncodeError {
    Core(Error),
    Cancelled,
    ResponseTooLarge(usize),
    Serialize(String),
}

struct PreEncodedJsonResponse {
    bytes: Vec<u8>,
    gzipped: bool,
}

impl IntoResponse for PreEncodedJsonResponse {
    fn into_response(self) -> Response {
        let mut response = Response::new(axum::body::Body::from(self.bytes));
        *response.status_mut() = StatusCode::OK;
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        append_vary_accept_encoding(headers);
        if self.gzipped {
            headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        }
        response
    }
}

fn serialize_json_response_bounded<T: Serialize>(
    value: &T,
    max_bytes: usize,
    client_accepts_gzip: bool,
    cancel: &CancelToken,
) -> std::result::Result<PreEncodedJsonResponse, MoodEncodeError> {
    if cancel.is_cancelled() {
        return Err(MoodEncodeError::Cancelled);
    }
    let mut writer = BoundedCancelWriter::new(max_bytes, cancel);
    if let Err(err) = serde_json::to_writer(&mut writer, value) {
        if writer.cancelled || cancel.is_cancelled() {
            return Err(MoodEncodeError::Cancelled);
        }
        if writer.limit_exceeded {
            return Err(MoodEncodeError::ResponseTooLarge(max_bytes));
        }
        return Err(MoodEncodeError::Serialize(err.to_string()));
    }
    if cancel.is_cancelled() {
        return Err(MoodEncodeError::Cancelled);
    }
    let json_bytes = writer.buf;
    if client_accepts_gzip && json_bytes.len() >= MIN_GZIP_COMPRESS_BYTES {
        match gzip_compress_slice_checked(&json_bytes, Some(cancel)) {
            Ok(gz) if gz.len() < json_bytes.len() => {
                return Ok(PreEncodedJsonResponse {
                    bytes: gz,
                    gzipped: true,
                });
            }
            Err(Error::Cancelled) => return Err(MoodEncodeError::Cancelled),
            _ => {}
        }
    }
    Ok(PreEncodedJsonResponse {
        bytes: json_bytes,
        gzipped: false,
    })
}

async fn run_mood_simulate_fast_lane<F>(
    state: Arc<HttpAppState>,
    request: Request,
    tag: &'static str,
    simulate_and_encode: F,
) -> std::result::Result<Response, ApiFailure>
where
    F: FnOnce(
            &SolverCoreData,
            &MoodSimulateRequest,
            bool,
            &CancelToken,
        ) -> std::result::Result<PreEncodedJsonResponse, MoodEncodeError>
        + Send
        + 'static,
{
    let client_accepts_gzip = accepts_gzip(request.headers());
    let request: MoodSimulateRequest = read_json_body_bounded(&state, request).await?;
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
    let _sync_cancel_guard = register_sync_cancel(&state, &cancel)?;
    let tag_owned = tag.to_string();
    let mut drop_guard = CancelOnDrop {
        cancel: cancel.clone(),
        armed: true,
        state: Arc::clone(&state),
        tag: tag_owned.clone(),
    };
    let core = Arc::clone(&state.core);
    let mut rx = run_isolated_with_supervisor(
        &state,
        &state.fast,
        lease,
        cancel.clone(),
        tag_owned.clone(),
        move |tok| simulate_and_encode(&core, &request, client_accepts_gzip, &tok),
    )
    .await;

    match tokio::time::timeout(state.fast_timeout, &mut rx).await {
        Ok(Ok(Ok(Ok(encoded)))) => {
            drop_guard.disarm();
            Ok(encoded.into_response())
        }
        Ok(Ok(Ok(Err(MoodEncodeError::Cancelled | MoodEncodeError::Core(Error::Cancelled)))))
            if state.shutting_down.load(Ordering::Acquire) =>
        {
            drop_guard.disarm();
            Err(api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "request cancelled during server shutdown",
                true,
            ))
        }
        Ok(Ok(Ok(Err(MoodEncodeError::Cancelled)))) => {
            drop_guard.disarm();
            Err(api_error(
                StatusCode::REQUEST_TIMEOUT,
                "CANCELLED",
                "request cancelled",
                true,
            ))
        }
        Ok(Ok(Ok(Err(MoodEncodeError::ResponseTooLarge(limit))))) => {
            drop_guard.disarm();
            Err(api_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "RESPONSE_TOO_LARGE",
                format!("mood simulation response exceeded {limit} byte serialization limit"),
                false,
            ))
        }
        Ok(Ok(Ok(Err(MoodEncodeError::Serialize(msg))))) => {
            drop_guard.disarm();
            Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "SERIALIZATION_ERROR",
                format!("failed to serialize mood simulation response: {msg}"),
                false,
            ))
        }
        Ok(Ok(Ok(Err(MoodEncodeError::Core(error))))) => {
            drop_guard.disarm();
            Err(map_core_error_to_api(error))
        }
        Ok(Ok(Err(_panic))) => {
            drop_guard.disarm();
            Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "MOOD_SIM_PANIC",
                "mood simulator panicked",
                false,
            ))
        }
        Ok(Err(_)) => {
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
            state.log_lifecycle("cancel_set", &tag_owned);
            drop_guard.disarm();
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

async fn mood_simulate_handler(
    State(state): State<Arc<HttpAppState>>,
    request: Request,
) -> std::result::Result<Response, ApiFailure> {
    run_mood_simulate_fast_lane(
        state,
        request,
        "mood:simulate",
        |core, req, accept_gzip, tok| {
            let resp = simulate_mood_trajectory(core, req, tok).map_err(MoodEncodeError::Core)?;
            serialize_json_response_bounded(&resp, MAX_MOOD_RESPONSE_BYTES, accept_gzip, tok)
        },
    )
    .await
}

async fn mood_simulate_v2_handler(
    State(state): State<Arc<HttpAppState>>,
    request: Request,
) -> std::result::Result<Response, ApiFailure> {
    run_mood_simulate_fast_lane(
        state,
        request,
        "mood:simulate-v2",
        |core, req, accept_gzip, tok| {
            let resp =
                simulate_mood_trajectory_v2(core, req, tok).map_err(MoodEncodeError::Core)?;
            serialize_json_response_bounded(&resp, MAX_MOOD_RESPONSE_BYTES, accept_gzip, tok)
        },
    )
    .await
}

async fn schedule_import_handler(
    State(state): State<Arc<HttpAppState>>,
    request: Request,
) -> std::result::Result<Json<ScheduleImportResponse>, ApiFailure> {
    let request: ScheduleImportRequest = read_json_body_bounded(&state, request).await?;
    if state.shutting_down.load(Ordering::Acquire) {
        return Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
            "server is shutting down",
            true,
        ));
    }
    if request.contract_version != HTTP_CONTRACT_VERSION {
        return Err(api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "VALIDATION_ERROR",
            format!(
                "unsupported contract_version {} (expected {HTTP_CONTRACT_VERSION})",
                request.contract_version
            ),
            false,
        ));
    }
    if request.raw_text.len() > MAX_RAW_SCHEDULE_IMPORT_BYTES {
        return Err(api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "VALIDATION_ERROR",
            format!(
                "raw_text exceeded {} UTF-8 byte limit (got {} bytes)",
                MAX_RAW_SCHEDULE_IMPORT_BYTES,
                request.raw_text.len()
            ),
            false,
        ));
    }
    let lease = state.fast.acquire_permit(None, None).await?;
    let cancel = CancelToken::new();
    let _sync_cancel_guard = register_sync_cancel(&state, &cancel)?;
    let tag = "schedule:import".to_string();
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
        move |tok| import_schedule_from_raw(Some(&core), &request, &tok),
    )
    .await;

    match tokio::time::timeout(state.fast_timeout, &mut rx).await {
        Ok(Ok(Ok(Ok(resp)))) => {
            drop_guard.disarm();
            Ok(Json(resp))
        }
        Ok(Ok(Ok(Err(Error::Cancelled)))) if state.shutting_down.load(Ordering::Acquire) => {
            drop_guard.disarm();
            Err(api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "request cancelled during server shutdown",
                true,
            ))
        }
        Ok(Ok(Ok(Err(error)))) => {
            drop_guard.disarm();
            Err(map_core_error_to_api(error))
        }
        Ok(Ok(Err(_panic))) => {
            drop_guard.disarm();
            Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "SCHEDULE_IMPORT_PANIC",
                "schedule importer panicked",
                false,
            ))
        }
        Ok(Err(_)) => {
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
            Err(api_error(
                StatusCode::REQUEST_TIMEOUT,
                "FAST_TIMEOUT",
                format!(
                    "schedule import timed out after {} ms",
                    state.fast_timeout.as_millis()
                ),
                true,
            ))
        }
    }
}

async fn schedule_export_handler(
    State(state): State<Arc<HttpAppState>>,
    request: Request,
) -> std::result::Result<Json<ScheduleExportResponse>, ApiFailure> {
    let request: ScheduleExportRequest = read_json_body_bounded(&state, request).await?;
    if state.shutting_down.load(Ordering::Acquire) {
        return Err(api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "SERVICE_UNAVAILABLE",
            "server is shutting down",
            true,
        ));
    }
    if request.contract_version != HTTP_CONTRACT_VERSION {
        return Err(api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "VALIDATION_ERROR",
            format!(
                "unsupported contract_version {} (expected {HTTP_CONTRACT_VERSION})",
                request.contract_version
            ),
            false,
        ));
    }
    if let Some(cycles) = request.cycles {
        if !(1..=7).contains(&cycles) {
            return Err(api_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "VALIDATION_ERROR",
                format!("cycles must be in 1..=7 (got {cycles})"),
                false,
            ));
        }
    }
    let lease = state.fast.acquire_permit(None, None).await?;
    let cancel = CancelToken::new();
    let _sync_cancel_guard = register_sync_cancel(&state, &cancel)?;
    let tag = "schedule:export".to_string();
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
        move |tok| export_schedule(Some(&core), &request, &tok),
    )
    .await;

    match tokio::time::timeout(state.fast_timeout, &mut rx).await {
        Ok(Ok(Ok(Ok(resp)))) => {
            drop_guard.disarm();
            Ok(Json(resp))
        }
        Ok(Ok(Ok(Err(Error::Cancelled)))) if state.shutting_down.load(Ordering::Acquire) => {
            drop_guard.disarm();
            Err(api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "SERVICE_UNAVAILABLE",
                "request cancelled during server shutdown",
                true,
            ))
        }
        Ok(Ok(Ok(Err(error)))) => {
            drop_guard.disarm();
            Err(map_core_error_to_api(error))
        }
        Ok(Ok(Err(_panic))) => {
            drop_guard.disarm();
            Err(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "SCHEDULE_EXPORT_PANIC",
                "schedule exporter panicked",
                false,
            ))
        }
        Ok(Err(_)) => {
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
            Err(api_error(
                StatusCode::REQUEST_TIMEOUT,
                "FAST_TIMEOUT",
                format!(
                    "schedule export timed out after {} ms",
                    state.fast_timeout.as_millis()
                ),
                true,
            ))
        }
    }
}

fn validate_git_commit_hex(raw: &str) -> Result<String, Error> {
    if !(7..=64).contains(&raw.len()) || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::msg(format!(
            "solver_git_commit must be 7..=64 ASCII hex characters (got {raw:?})"
        )));
    }
    Ok(raw.to_string())
}

fn validate_sha256_hex(raw: &str, label: &str) -> Result<String, Error> {
    if raw.len() != 64 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::msg(format!(
            "{label} must be 64 ASCII hex characters (got {raw:?})"
        )));
    }
    Ok(raw.to_string())
}

fn solver_executable_sha256() -> Result<String, Error> {
    let path = env::current_exe()?;
    let bytes = fs::read(path)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn print_http_serve_usage() {
    eprintln!("Usage:");
    eprintln!("  infra-cli http-serve [--host <addr>] [--port <port>] [--bind <addr:port>] [--data-dir <dir>]");
    eprintln!(
        "      [--job-spool-dir <dir>] [--max-retained-jobs <n>] [--max-spool-bytes <bytes>]"
    );
    eprintln!(
        "      [--max-unspooled-ram-bytes <bytes>] [--job-ttl-ms <ms>] [--claimed-job-ttl-ms <ms>]"
    );
    eprintln!("      [--slow-concurrency <n>] [--slow-threads <n>] [--slow-wait-limit <n>]");
    eprintln!("      [--fast-concurrency <n>] [--fast-threads <n>] [--fast-wait-limit <n>]");
    eprintln!("      [--solve-timeout-ms <ms>] [--fast-timeout-ms <ms>] [--perf]");
}
