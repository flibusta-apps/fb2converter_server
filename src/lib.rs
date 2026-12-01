pub mod config;

use axum::{
    body::Body,
    extract::{Path, State},
    http::{self, header, Request, StatusCode},
    middleware::{self, Next},
    response::{AppendHeaders, IntoResponse, Response},
    routing::{get, post},
    Router,
};
use axum_prometheus::PrometheusMetricLayer;
use config::Config;
use futures_util::StreamExt;
use std::{
    fs::TryLockError,
    io::{self, ErrorKind},
    os::unix::fs::OpenOptionsExt,
    path::{Path as FsPath, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    fs::{create_dir, read_dir, remove_dir_all, symlink_metadata, File},
    io::{AsyncReadExt, AsyncWriteExt, BufWriter},
    process::Command,
    sync::Semaphore,
};
use tower_http::{
    request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer},
    trace::{self, TraceLayer},
};
use tracing::{error, warn, Level};

/// Canonical, lowercase output formats accepted by this service.
const ALLOWED_FORMATS: [&str; 2] = ["epub", "mobi"];

/// Maximum number of bytes of `fb2c` stderr that are captured and logged.
const STDERR_CAP: usize = 8 * 1024;

const JOB_MARKER: &str = ".fb2converter-job";

fn idle_timeout_stream(
    mut reader: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    permit: tokio::sync::OwnedSemaphorePermit,
    idle: Duration,
) -> impl futures_util::Stream<Item = std::io::Result<axum::body::Bytes>> {
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        let _permit = permit;
        loop {
            let progress = async {
                let mut buf = vec![0; 64 * 1024];
                let n = reader.read(&mut buf).await?;
                if n == 0 {
                    return Ok(false);
                }
                buf.truncate(n);
                Ok::<_, std::io::Error>(tx.send(Ok(axum::body::Bytes::from(buf))).await.is_ok())
            };
            tokio::select! {
                _ = tx.closed() => break,
                result = tokio::time::timeout(idle, progress) => match result {
                    Ok(Ok(true)) => {},
                    Ok(Ok(false)) => break,
                    Ok(Err(e)) => { let _ = tx.try_send(Err(e)); break; },
                    Err(_) => { let _ = tx.try_send(Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "response body idle timeout"))); break; }
                }
            }
        }
    });
    futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    })
}

async fn scan_disk_usage(root: &FsPath, limit: u64) -> io::Result<bool> {
    let mut pending = vec![root.to_path_buf()];
    let mut total = 0u64;
    while let Some(path) = pending.pop() {
        let mut entries = match read_dir(path).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        loop {
            let entry = match entries.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(e) if e.kind() == ErrorKind::NotFound => break,
                Err(e) => return Err(e),
            };
            let meta = match symlink_metadata(entry.path()).await {
                Ok(meta) => meta,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if meta.is_dir() {
                pending.push(entry.path());
            } else {
                total = total.saturating_add(meta.len());
                if total > limit {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

async fn disk_watchdog(root: &FsPath, limit: u64) {
    loop {
        match scan_disk_usage(root, limit).await {
            Ok(true) => return,
            Ok(false) => {}
            Err(error) => warn!(?root, %error, "Failed to scan job disk usage"),
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Shared application state.
pub struct AppState {
    pub config: Config,
    /// Bounds how many `fb2c` child processes may run concurrently.
    pub semaphore: Arc<Semaphore>,
}

impl AppState {
    pub fn new(config: Config) -> Arc<AppState> {
        let semaphore = Arc::new(Semaphore::new(config.max_concurrent_conversions));
        Arc::new(AppState { config, semaphore })
    }
}

/// Normalizes a requested output format to the canonical lowercase form,
/// returning `None` if it isn't one of `ALLOWED_FORMATS`.
pub fn normalize_format(s: &str) -> Option<&'static str> {
    let lower = s.to_lowercase();
    ALLOWED_FORMATS.iter().find(|f| **f == lower).copied()
}

/// Name and age gate; cleanup must also verify the job marker and acquire its lock.
pub fn should_cleanup(name: &str, elapsed_secs: u64, max_age_secs: u64) -> bool {
    elapsed_secs > max_age_secs && uuid::Uuid::parse_str(name).is_ok()
}

/// Removes stale job entries. Entries that vanish concurrently are skipped;
/// other per-entry errors are logged and do not abort the sweep. Returns the
/// number of removed entries.
pub async fn remove_temp_files(
    config: &Config,
) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
    let mut dir = read_dir(&config.jobs_dir).await?;
    let mut removed = 0usize;

    while let Some(child) = dir.next_entry().await? {
        let file_name = child.file_name();
        let name = file_name.to_string_lossy();

        let metadata = match symlink_metadata(child.path()).await {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                error!("Cleanup: failed to stat {:?}: {:?}", child.path(), e);
                continue;
            }
        };

        let elapsed_secs = match metadata.modified() {
            Ok(modified) => modified.elapsed().map(|d| d.as_secs()).unwrap_or_default(),
            Err(_) => 0,
        };

        if !metadata.is_dir() || !should_cleanup(&name, elapsed_secs, config.cleanup_max_age_secs) {
            continue;
        }

        let marker_path = child.path().join(JOB_MARKER);
        let marker = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&marker_path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => {
                error!(?marker_path, %e, "Cleanup: failed to open job marker");
                continue;
            }
        };
        match marker.metadata() {
            Ok(m) if m.is_file() => {}
            Ok(_) => continue,
            Err(e) => {
                error!(?marker_path, %e, "Cleanup: failed to stat job marker");
                continue;
            }
        }
        match marker.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => continue,
            Err(TryLockError::Error(e)) => {
                error!(?marker_path, %e, "Cleanup: failed to lock job marker");
                continue;
            }
        }

        match remove_dir_all(child.path()).await {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => error!("Cleanup: failed to remove {:?}: {:?}", child.path(), e),
        }
    }

    Ok(removed)
}

async fn health_check() -> impl IntoResponse {
    (StatusCode::OK, "OK")
}

/// Kills an entire process group (SIGKILL). Errors (e.g. ESRCH) are ignored.
fn kill_group(pgid: i32) {
    // SAFETY: killpg has no memory-safety preconditions.
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
}

/// RAII guard for a conversion job: on drop (any exit path, including the
/// handler future being cancelled) it kills the fb2c process group if one is
/// registered and removes the whole job directory. The locked ownership marker
/// tracks the active job UUID even across processes sharing the jobs directory.
struct JobGuard {
    dir: PathBuf,
    marker: Option<std::fs::File>,
    pgid: Option<i32>,
    stderr_task: Option<tokio::task::JoinHandle<String>>,
}

impl JobGuard {
    fn create(dir: PathBuf) -> io::Result<Self> {
        std::fs::create_dir(&dir)?;
        let mut guard = Self {
            dir,
            marker: None,
            pgid: None,
            stderr_task: None,
        };
        let pending = guard.dir.join(".creating-marker");
        let marker = std::fs::File::create_new(&pending)?;
        marker.lock()?;
        // Publish only after locking, so cleanup can never observe an unlocked active job.
        std::fs::rename(&pending, guard.dir.join(JOB_MARKER))?;
        guard.marker = Some(marker);
        Ok(guard)
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        if let Some(task) = self.stderr_task.take() {
            task.abort();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _ = task.await;
                });
            }
        }
        if let Some(pgid) = self.pgid.take() {
            kill_group(pgid);
        }
        let path = std::mem::take(&mut self.dir);
        let marker = self.marker.take();
        // Keep the marker locked through removal. Outside the runtime use blocking I/O.
        match tokio::runtime::Handle::try_current() {
            Ok(h) => {
                h.spawn(async move {
                    let _ = remove_dir_all(path).await;
                    drop(marker);
                });
            }
            Err(_) => {
                let _ = std::fs::remove_dir_all(path);
            }
        }
    }
}

fn count(outcome: &'static str, format: &'static str) {
    metrics::counter!("fb2conversion_total", "outcome" => outcome, "format" => format).increment(1);
}

/// Reads up to `STDERR_CAP` bytes from `r`, then drains (discards) the rest
/// so the child never blocks on a full pipe.
async fn capture_stderr(mut r: tokio::process::ChildStderr) -> String {
    let mut buf = Vec::with_capacity(1024);
    let _ = (&mut r).take(STDERR_CAP as u64).read_to_end(&mut buf).await;
    let _ = tokio::io::copy(&mut r, &mut tokio::io::sink()).await;
    String::from_utf8_lossy(&buf).into_owned()
}

/// Spools the request body to `path`, enforcing `max_bytes`.
async fn spool_body(
    body: Body,
    path: &std::path::Path,
    max_bytes: usize,
) -> Result<(), StatusCode> {
    let file = File::create(path).await.map_err(|err| {
        error!("Failed to create input file: {:?}", err);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    let mut writer = BufWriter::with_capacity(256 * 1024, file);

    let mut data_stream = body.into_data_stream();
    let mut total_bytes: usize = 0;

    while let Some(chunk) = data_stream.next().await {
        let data = chunk.map_err(|_| StatusCode::BAD_REQUEST)?;

        total_bytes += data.len();
        if total_bytes > max_bytes {
            warn!("Request body exceeded max_body_bytes ({})", max_bytes);
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }

        writer.write_all(data.as_ref()).await.map_err(|err| {
            error!("Failed to write to input file: {:?}", err);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    }

    writer.flush().await.map_err(|err| {
        error!("Failed to flush input file: {:?}", err);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    Ok(())
}

async fn find_result_file(
    output_dir: &std::path::Path,
    prefix: &str,
    fmt: &str,
) -> Result<Option<File>, std::io::Error> {
    // fb2c's output name is deterministic from the input name; fall back to
    // scanning the directory only if the assumption doesn't hold.
    let direct_path = output_dir.join(format!("{prefix}.{fmt}"));
    match File::open(&direct_path).await {
        Ok(f) => return Ok(Some(f)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    warn!(
        "Expected output file {:?} not found, falling back to directory scan",
        direct_path
    );

    let mut dir = read_dir(output_dir).await?;
    while let Some(entry) = dir.next_entry().await? {
        let path = entry.path();
        if let Some(ext) = path.extension() {
            if ext.eq_ignore_ascii_case(fmt) {
                return Ok(Some(File::open(&path).await?));
            }
        }
    }
    Ok(None)
}

async fn convert_file(
    State(state): State<Arc<AppState>>,
    Path(file_format): Path<String>,
    body: Body,
) -> Response {
    let cfg = &state.config;

    let fmt = match normalize_format(&file_format) {
        Some(f) => f,
        None => {
            count("bad_request", "invalid");
            return StatusCode::BAD_REQUEST.into_response();
        }
    };

    // Acquire a concurrency permit BEFORE spooling the body, waiting up to
    // `queue_wait_secs`.
    let permit = match tokio::time::timeout(
        Duration::from_secs(cfg.queue_wait_secs),
        state.semaphore.clone().acquire_owned(),
    )
    .await
    {
        Ok(Ok(p)) => p,
        _ => {
            warn!(
                "Conversion concurrency limit reached after waiting {}s",
                cfg.queue_wait_secs
            );
            count("unavailable", fmt);
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };

    let prefix = uuid::Uuid::new_v4().to_string();
    let job_dir = cfg.jobs_dir.join(&prefix);
    let output_dir = job_dir.join("out");
    let tmp_dir = job_dir.join("tmp");
    let input_path = job_dir.join(format!("{prefix}.fb2"));

    let mut guard = match JobGuard::create(job_dir.clone()) {
        Ok(guard) => guard,
        Err(err) => {
            error!("Failed to create job directory: {:?}", err);
            count("error", fmt);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    for dir in [&output_dir, &tmp_dir] {
        if let Err(err) = create_dir(dir).await {
            error!(?dir, %err, "Failed to create job subdirectory");
            count("error", fmt);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }

    match tokio::time::timeout(
        Duration::from_secs(cfg.body_read_timeout_secs),
        spool_body(body, &input_path, cfg.max_body_bytes),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(status)) => {
            count(
                match status {
                    StatusCode::PAYLOAD_TOO_LARGE => "too_large",
                    StatusCode::BAD_REQUEST => "bad_request",
                    _ => "error",
                },
                fmt,
            );
            return status.into_response();
        }
        Err(_) => {
            warn!("Request body read timed out");
            count("body_timeout", fmt);
            return StatusCode::REQUEST_TIMEOUT.into_response();
        }
    }

    let path_env = std::env::var_os("PATH").unwrap_or_default();
    let home_env = std::env::var_os("HOME").unwrap_or_else(|| "/tmp".into());

    let fb2c_started = Instant::now();

    let mut child = match Command::new(&cfg.fb2c_bin)
        .arg("convert")
        .arg("--to")
        .arg(fmt)
        .arg(&input_path)
        .arg(&output_dir)
        .env_clear()
        .env("PATH", path_env)
        .env("HOME", home_env)
        .env("TMPDIR", &tmp_dir)
        .current_dir(&job_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
    {
        Ok(v) => v,
        Err(err) => {
            error!("Failed to execute fb2c: {:?}", err);
            count("error", fmt);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    // process_group(0) makes the child's pid its pgid.
    guard.pgid = child.id().map(|p| p as i32);

    guard.stderr_task = child.stderr.take().map(|s| tokio::spawn(capture_stderr(s)));

    let wait_result = tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(cfg.fb2c_timeout_secs), child.wait()) => result,
        _ = disk_watchdog(&job_dir, cfg.job_max_disk_bytes) => {
            if let Some(pgid) = guard.pgid { kill_group(pgid); }
            let _ = child.kill().await;
            if let Some(task) = guard.stderr_task.take() { task.abort(); let _ = task.await; }
            count("disk_limit", fmt);
            return StatusCode::INSUFFICIENT_STORAGE.into_response();
        }
    };

    // The leader exiting does not imply that its helper processes exited.
    if let Some(pgid) = guard.pgid.take() {
        kill_group(pgid);
    }

    let record_duration = || {
        metrics::histogram!("fb2conversion_duration_seconds", "format" => fmt)
            .record(fb2c_started.elapsed().as_secs_f64());
    };

    let exit_status = match wait_result {
        Ok(Ok(status)) => status,
        Ok(Err(err)) => {
            let _ = child.kill().await;
            if let Some(task) = guard.stderr_task.take() {
                task.abort();
                let _ = task.await;
            }
            error!("Failed to wait for fb2c: {:?}", err);
            count("error", fmt);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        Err(_) => {
            error!(
                "fb2c timed out after {}s, killing process group",
                cfg.fb2c_timeout_secs
            );
            if let Some(pgid) = guard.pgid {
                kill_group(pgid);
            }
            let _ = child.kill().await; // also reaps
            if let Some(task) = guard.stderr_task.take() {
                task.abort();
                let _ = task.await;
            }
            record_duration();
            count("timeout", fmt);
            return StatusCode::GATEWAY_TIMEOUT.into_response();
        }
    };

    record_duration();

    let stderr_text = match guard.stderr_task.take() {
        Some(mut task) => match tokio::time::timeout(Duration::from_secs(2), &mut task).await {
            Ok(result) => result.unwrap_or_default(),
            Err(_) => {
                task.abort();
                let _ = task.await;
                String::new()
            }
        },
        None => String::new(),
    };

    // The child has been reaped; stop tracking the group so drop doesn't
    // signal a possibly reused pgid.
    guard.pgid = None;

    match exit_status.code() {
        Some(0) => {}
        Some(code) => {
            error!("fb2c exited with code {}: {}", code, stderr_text.trim());
            count("conversion_failed", fmt);
            return (StatusCode::UNPROCESSABLE_ENTITY, "conversion_failed").into_response();
        }
        None => {
            error!(
                "fb2c terminated by signal ({:?}): {}",
                exit_status,
                stderr_text.trim()
            );
            count("error", fmt);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }

    // Open the result exactly once.
    let result_file = match find_result_file(&output_dir, &prefix, fmt).await {
        Ok(Some(f)) => f,
        Ok(None) => {
            error!("No .{fmt} file found in output directory");
            count("error", fmt);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        Err(err) => {
            error!("Failed to open result file: {:?}", err);
            count("error", fmt);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let content_len = match result_file.metadata().await {
        Ok(meta) => meta.len(),
        Err(err) => {
            error!("Failed to stat result file: {:?}", err);
            count("error", fmt);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    if content_len > cfg.max_output_bytes {
        warn!(
            "Output file size {} exceeds max_output_bytes {}",
            content_len, cfg.max_output_bytes
        );
        count("error", fmt);
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }

    let stream = idle_timeout_stream(
        Box::pin(result_file),
        permit,
        Duration::from_secs(cfg.body_idle_timeout_secs),
    );
    let headers = AppendHeaders([(header::CONTENT_LENGTH, content_len)]);

    // The open file handle stays valid after unlinking, so the whole job
    // directory can be removed right away.
    drop(guard);

    count("success", fmt);

    (headers, Body::from_stream(stream)).into_response()
}

/// Constant-time byte-string equality (length is not hidden, content is).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let n = a.len().max(b.len());
    for i in 0..n {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= (x ^ y) as usize;
    }
    std::hint::black_box(diff) == 0
}

/// `true` only when a header value was present and matches `expected_key`.
pub fn is_authorized(auth_header: Option<&str>, expected_key: &str) -> bool {
    match auth_header {
        Some(h) => ct_eq(h.as_bytes(), expected_key.as_bytes()),
        None => false,
    }
}

async fn auth(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    let auth_header = req
        .headers()
        .get(http::header::AUTHORIZATION)
        .and_then(|header| header.to_str().ok());

    if !is_authorized(auth_header, &state.config.api_key) {
        return Err(StatusCode::UNAUTHORIZED);
    }

    Ok(next.run(req).await)
}

/// The authenticated conversion API (no metrics / tracing layers).
pub fn api_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/{file_format}", post(convert_file))
        .layer(middleware::from_fn_with_state(state.clone(), auth))
        .with_state(state)
}

pub fn get_router(state: Arc<AppState>) -> Router {
    let (prometheus_layer, metric_handle) = PrometheusMetricLayer::pair();

    let app_router = api_router(state).layer(prometheus_layer);

    let metric_router =
        Router::new().route("/metrics", get(|| async move { metric_handle.render() }));

    let health_router = Router::new().route("/health", get(health_check));

    Router::new()
        .merge(app_router)
        .merge(metric_router)
        .merge(health_router)
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(trace::DefaultMakeSpan::new().level(Level::INFO))
                .on_response(trace::DefaultOnResponse::new().level(Level::INFO)),
        )
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn unpolled_response_releases_slot_after_idle_timeout() {
        let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let permit = slots.clone().acquire_owned().await.unwrap();
        let _stream = super::idle_timeout_stream(
            Box::pin(std::io::Cursor::new(vec![1; 256 * 1024])),
            permit,
            std::time::Duration::from_millis(20),
        );
        let _permit = tokio::time::timeout(std::time::Duration::from_secs(1), slots.acquire())
            .await
            .unwrap()
            .unwrap();
    }
    use super::*;

    #[tokio::test]
    async fn cleanup_only_removes_stale_marked_inactive_jobs() {
        let jobs_dir = std::env::temp_dir().join(format!("fb2c-cleanup-{}", uuid::Uuid::new_v4()));
        let config = Config {
            api_key: String::new(),
            sentry_dsn: None,
            fb2c_bin: PathBuf::new(),
            jobs_dir: jobs_dir.clone(),
            max_body_bytes: 0,
            body_read_timeout_secs: 1,
            fb2c_timeout_secs: 1,
            max_concurrent_conversions: 1,
            queue_wait_secs: 1,
            max_output_bytes: 0,
            job_max_disk_bytes: 1,
            body_idle_timeout_secs: 1,
            cleanup_max_age_secs: 60,
        };
        let active_dir = jobs_dir.join(uuid::Uuid::new_v4().to_string());
        let stale_dir = jobs_dir.join(uuid::Uuid::new_v4().to_string());
        let unmarked_dir = jobs_dir.join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&jobs_dir).unwrap();
        let active = JobGuard::create(active_dir.clone()).unwrap();
        std::fs::create_dir(&stale_dir).unwrap();
        std::fs::File::create(stale_dir.join(JOB_MARKER)).unwrap();
        std::fs::create_dir(&unmarked_dir).unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(3600);
        for dir in [&active_dir, &stale_dir, &unmarked_dir] {
            std::fs::File::open(dir).unwrap().set_modified(old).unwrap();
        }

        assert_eq!(remove_temp_files(&config).await.unwrap(), 1);
        assert!(active_dir.is_dir());
        assert!(unmarked_dir.is_dir());
        assert!(!stale_dir.exists());

        drop(active);
        remove_dir_all(jobs_dir).await.unwrap();
    }

    #[tokio::test]
    async fn disk_scan_distinguishes_missing_directory_from_scan_error() {
        let path = std::env::temp_dir().join(format!("fb2c-scan-{}", uuid::Uuid::new_v4()));
        assert!(!scan_disk_usage(&path, 0).await.unwrap());
        std::fs::File::create(&path).unwrap();
        let result = scan_disk_usage(&path, 0).await;
        std::fs::remove_file(path).unwrap();
        assert_eq!(result.unwrap_err().kind(), ErrorKind::NotADirectory);
    }

    #[test]
    fn normalize_format_accepts_known_formats_case_insensitively() {
        assert_eq!(normalize_format("epub"), Some("epub"));
        assert_eq!(normalize_format("EPUB"), Some("epub"));
        assert_eq!(normalize_format("Mobi"), Some("mobi"));
    }

    #[test]
    fn normalize_format_rejects_unknown_formats() {
        assert_eq!(normalize_format("pdf"), None);
        assert_eq!(normalize_format(""), None);
    }

    #[test]
    fn should_cleanup_skips_young_uuid_entries() {
        let name = uuid::Uuid::new_v4().to_string();
        assert!(!should_cleanup(&name, 10, 3600));
    }

    #[test]
    fn should_cleanup_deletes_old_uuid_dir_entries() {
        let name = uuid::Uuid::new_v4().to_string();
        assert!(should_cleanup(&name, 7200, 3600));
    }

    #[test]
    fn should_cleanup_skips_legacy_uuid_fb2_files() {
        let name = format!("{}.fb2", uuid::Uuid::new_v4());
        assert!(!should_cleanup(&name, 7200, 3600));
    }

    #[test]
    fn should_cleanup_never_deletes_non_uuid_entries() {
        assert!(!should_cleanup("some-file", 7200, 3600));
        assert!(!should_cleanup(".bashrc", 7200, 3600));
        assert!(!should_cleanup("hostname-thing", 7200, 3600));
    }

    #[test]
    fn is_authorized_accepts_matching_header() {
        assert!(is_authorized(Some("secret"), "secret"));
    }

    #[test]
    fn is_authorized_rejects_wrong_header() {
        assert!(!is_authorized(Some("wrong"), "secret"));
        assert!(!is_authorized(Some("secre"), "secret"));
        assert!(!is_authorized(Some("secrets"), "secret"));
    }

    #[test]
    fn is_authorized_rejects_missing_header() {
        assert!(!is_authorized(None, "secret"));
    }
}
