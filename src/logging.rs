use crate::config::{AppPaths, DaemonConfig};
use chrono::Local;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::reload;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Registry};

type FilterReloadHandle = reload::Handle<EnvFilter, Registry>;

static RELOAD_HANDLE: OnceLock<FilterReloadHandle> = OnceLock::new();
static MAX_LOG_BYTES: AtomicU64 = AtomicU64::new(10 * 1024 * 1024);

struct LocalWallClock;

impl FormatTime for LocalWallClock {
    fn format_time(&self, w: &mut Writer<'_>) -> std::fmt::Result {
        write!(w, "{}", Local::now().format("%Y-%m-%d %H:%M:%S%.3f"))
    }
}

struct RotatingFileInner {
    path: PathBuf,
    file: Option<File>,
    current_size: u64,
}

impl RotatingFileInner {
    fn new(path: PathBuf) -> Self {
        let (file, current_size) = Self::open_append(&path);
        Self {
            path,
            file,
            current_size,
        }
    }

    fn open_append(path: &PathBuf) -> (Option<File>, u64) {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let f = OpenOptions::new().create(true).append(true).open(path).ok();
        #[cfg(unix)]
        if f.is_some() {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
        let sz = f
            .as_ref()
            .and_then(|file| file.metadata().ok())
            .map(|m| m.len())
            .unwrap_or(0);
        (f, sz)
    }

    fn rotate_if_needed(&mut self, incoming_len: u64) {
        let limit = MAX_LOG_BYTES.load(Ordering::Relaxed);
        if limit == 0 || self.current_size + incoming_len <= limit {
            return;
        }
        if let Some(mut f) = self.file.take() {
            let _ = f.flush();
        }
        let backup = self.path.with_extension("log.1");
        let _ = fs::rename(&self.path, &backup);
        let (new_file, new_sz) = Self::open_append(&self.path);
        self.file = new_file;
        self.current_size = new_sz;
    }
}

#[derive(Clone)]
struct SharedRotatingWriter {
    inner: Arc<Mutex<RotatingFileInner>>,
}

impl Write for SharedRotatingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| io::Error::other("log mutex poisoned"))?;

        // Re-open if user ran `tbrief logs --clear` or deleted log file externally
        if !guard.path.exists() {
            let (f, sz) = RotatingFileInner::open_append(&guard.path);
            guard.file = f;
            guard.current_size = sz;
        }

        guard.rotate_if_needed(buf.len() as u64);

        if let Some(ref mut file) = guard.file {
            let n = file.write(buf)?;
            guard.current_size += n as u64;
            Ok(n)
        } else {
            Ok(buf.len())
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(ref mut file) = guard.file {
                return file.flush();
            }
        }
        Ok(())
    }
}

pub fn init_daemon_logging(paths: &AppPaths, daemon_cfg: &DaemonConfig) {
    set_max_log_size_mb(daemon_cfg.max_log_size_mb);

    let filter = build_env_filter(&daemon_cfg.log_level);
    let (filter_layer, reload_handle) = reload::Layer::new(filter);
    let _ = RELOAD_HANDLE.set(reload_handle);

    let writer = SharedRotatingWriter {
        inner: Arc::new(Mutex::new(RotatingFileInner::new(paths.log_file.clone()))),
    };

    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_timer(LocalWallClock)
        .with_ansi(false)
        .with_target(true)
        .with_writer(move || writer.clone());

    let _ = tracing_subscriber::registry()
        .with(filter_layer)
        .with(fmt_layer)
        .try_init();
}

pub fn update_daemon_logging(daemon_cfg: &DaemonConfig) {
    set_max_log_size_mb(daemon_cfg.max_log_size_mb);
    if let Some(handle) = RELOAD_HANDLE.get() {
        let new_filter = build_env_filter(&daemon_cfg.log_level);
        let _ = handle.reload(new_filter);
    }
}

fn set_max_log_size_mb(mb: u64) {
    MAX_LOG_BYTES.store(mb.saturating_mul(1024 * 1024), Ordering::Relaxed);
}

fn build_env_filter(level: &str) -> EnvFilter {
    if let Ok(env_f) = EnvFilter::try_from_default_env() {
        return env_f;
    }
    let normalized = level.trim().to_ascii_lowercase();
    // Filter noisy hyper/rustls internals unless user explicitly sets trace
    let spec = match normalized.as_str() {
        "trace" => "trace",
        "debug" => "info,tbrief=debug,termbrief=debug",
        "warn" => "warn",
        "error" => "error",
        _ => "info,hyper=warn,reqwest=warn,rustls=warn",
    };
    EnvFilter::try_new(spec).unwrap_or_else(|_| EnvFilter::new("info"))
}
