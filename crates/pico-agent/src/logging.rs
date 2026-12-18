//! 生产级非阻塞 `tracing_subscriber::Layer` 诊断日志转发桥接。
//!
//! - 通过有界通道 `try_send` 将进程内的 `tracing` 事件实时转交给当前活跃 `AgentRuntime` 的 `DaemonCore`；
//! - 队列满时绝不阻塞业务线程，仅原子累加溢出计数并由事件循环折算进各 GUI 客户端的 `dropped_logs`；
//! - 内置线程本地重入保护，防止转发逻辑自身触发递归日志死循环。

use std::cell::Cell;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use pico_ipc::control::{DiagnosticLogEntry, DiagnosticLogLevel};
use pico_ipc::time::WallUnixMs;
use tokio::sync::mpsc;
use tracing::field::{Field, Visit};
use tracing::metadata::LevelFilter;
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::layer::{Context, Filter, Layer, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;

/// Zero-dependency per-layer terminal log filter supporting standard `RUST_LOG` syntax.
///
/// - Defaults to `LevelFilter::INFO` when `RUST_LOG` is unset or empty.
/// - Supports comma-separated global level overrides (`off`, `error`, `warn`, `info`, `debug`, `trace`)
///   and `target=level` module prefix rules (longest matching `::`-delimited prefix wins).
/// - Ignores malformed directives safely while keeping valid ones (or falling back to `INFO`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalEnvFilter {
    default_level: LevelFilter,
    /// Sorted by target prefix length descending so the most specific match wins.
    target_rules: Vec<(String, LevelFilter)>,
}

impl Default for TerminalEnvFilter {
    fn default() -> Self {
        Self {
            default_level: LevelFilter::INFO,
            target_rules: Vec::new(),
        }
    }
}

impl TerminalEnvFilter {
    pub fn from_env() -> Self {
        let raw = std::env::var("RUST_LOG").ok();
        Self::parse(raw.as_deref())
    }

    pub fn parse(raw: Option<&str>) -> Self {
        let mut filter = Self::default();
        let Some(spec) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return filter;
        };

        for part in spec.split(',') {
            let token = part.trim();
            if token.is_empty() {
                continue;
            }
            if let Some((raw_target, raw_level)) = token.split_once('=') {
                let target = raw_target.trim();
                let Some(level) = parse_level_filter(raw_level.trim()) else {
                    continue;
                };
                if target.is_empty() || !is_valid_target_prefix(target) {
                    continue;
                }
                if let Some(existing) = filter.target_rules.iter_mut().find(|(t, _)| t == target) {
                    existing.1 = level;
                } else {
                    filter.target_rules.push((target.to_owned(), level));
                }
            } else if let Some(level) = parse_level_filter(token) {
                filter.default_level = level;
            }
        }

        // Longest prefix first so more specific module rules override broader crate rules.
        filter
            .target_rules
            .sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        filter
    }

    pub const fn default_level(&self) -> LevelFilter {
        self.default_level
    }

    pub fn effective_level_for_target(&self, target: &str) -> LevelFilter {
        for (prefix, level) in &self.target_rules {
            if target_matches_prefix(target, prefix) {
                return *level;
            }
        }
        self.default_level
    }

    pub fn allows(&self, target: &str, level: Level) -> bool {
        let limit = self.effective_level_for_target(target);
        LevelFilter::from_level(level) <= limit
    }

    pub fn max_level_filter(&self) -> LevelFilter {
        let mut max = self.default_level;
        for (_, level) in &self.target_rules {
            if *level > max {
                max = *level;
            }
        }
        max
    }
}

fn parse_level_filter(raw: &str) -> Option<LevelFilter> {
    match raw.to_ascii_lowercase().as_str() {
        "off" => Some(LevelFilter::OFF),
        "error" => Some(LevelFilter::ERROR),
        "warn" => Some(LevelFilter::WARN),
        "info" => Some(LevelFilter::INFO),
        "debug" => Some(LevelFilter::DEBUG),
        "trace" => Some(LevelFilter::TRACE),
        _ => None,
    }
}

fn is_valid_target_prefix(target: &str) -> bool {
    !target.is_empty()
        && !target.starts_with(':')
        && !target.ends_with(':')
        && target
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == ':')
}

fn target_matches_prefix(target: &str, prefix: &str) -> bool {
    if target == prefix {
        return true;
    }
    target
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with("::"))
}

impl<S: Subscriber> Filter<S> for TerminalEnvFilter {
    fn enabled(&self, meta: &Metadata<'_>, _cx: &Context<'_, S>) -> bool {
        self.allows(meta.target(), *meta.level())
    }

    fn callsite_enabled(&self, meta: &'static Metadata<'static>) -> Interest {
        if self.allows(meta.target(), *meta.level()) {
            Interest::always()
        } else {
            Interest::never()
        }
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(self.max_level_filter())
    }
}

/// 全局转发桥接有界通道容量（非阻塞 `try_send`，满槽计入原子溢出计数器）。
pub const DIAGNOSTIC_BRIDGE_CHANNEL_CAPACITY: usize = 1024;

struct DiagnosticLogBridgeSlot {
    token: u64,
    tx: mpsc::Sender<DiagnosticLogEntry>,
    dropped_overflow: Arc<AtomicU64>,
}

static DIAG_LOG_BRIDGE: RwLock<Vec<DiagnosticLogBridgeSlot>> = RwLock::new(Vec::new());
static NEXT_BRIDGE_TOKEN: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static IN_DIAG_FORWARD: Cell<bool> = const { Cell::new(false) };
}

struct ReentrancyGuard;

impl ReentrancyGuard {
    fn try_enter() -> Option<Self> {
        IN_DIAG_FORWARD.with(|flag| {
            if flag.get() {
                None
            } else {
                flag.set(true);
                Some(Self)
            }
        })
    }
}

impl Drop for ReentrancyGuard {
    fn drop(&mut self) {
        IN_DIAG_FORWARD.with(|flag| flag.set(false));
    }
}

/// 绑定活跃 `AgentRuntime` 诊断日志接收端的 RAII 句柄，销毁时仅注销自身 token。
pub struct DiagnosticLogBridgeGuard {
    token: u64,
}

impl Drop for DiagnosticLogBridgeGuard {
    fn drop(&mut self) {
        let mut guard = DIAG_LOG_BRIDGE
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.retain(|slot| slot.token != self.token);
    }
}

/// 为当前 `AgentRuntime` 登记非阻塞日志转发接收端与原子溢出计数器。
pub fn register_diagnostic_log_sink() -> (
    mpsc::Receiver<DiagnosticLogEntry>,
    Arc<AtomicU64>,
    DiagnosticLogBridgeGuard,
) {
    let (tx, rx) = mpsc::channel(DIAGNOSTIC_BRIDGE_CHANNEL_CAPACITY);
    let dropped_overflow = Arc::new(AtomicU64::new(0));
    let token = NEXT_BRIDGE_TOKEN.fetch_add(1, Ordering::Relaxed);

    let mut guard = DIAG_LOG_BRIDGE
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.push(DiagnosticLogBridgeSlot {
        token,
        tx,
        dropped_overflow: Arc::clone(&dropped_overflow),
    });

    (rx, dropped_overflow, DiagnosticLogBridgeGuard { token })
}

#[derive(Default)]
struct DiagnosticFieldVisitor {
    message: Option<String>,
    fields: Vec<String>,
}

impl DiagnosticFieldVisitor {
    fn finish(self) -> String {
        match (self.message, self.fields.is_empty()) {
            (Some(msg), true) => msg,
            (Some(msg), false) => format!("{msg} ({})", self.fields.join(", ")),
            (None, false) => self.fields.join(", "),
            (None, true) => String::new(),
        }
    }
}

impl Visit for DiagnosticFieldVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_owned());
        } else {
            self.fields.push(format!("{}={value}", field.name()));
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}"));
        } else {
            self.fields.push(format!("{}={value:?}", field.name()));
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.fields.push(format!("{}={value}", field.name()));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields.push(format!("{}={value}", field.name()));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.fields.push(format!("{}={value}", field.name()));
    }
}

const fn map_tracing_level(level: &Level) -> DiagnosticLogLevel {
    match *level {
        Level::ERROR => DiagnosticLogLevel::Error,
        Level::WARN => DiagnosticLogLevel::Warn,
        Level::INFO => DiagnosticLogLevel::Info,
        Level::DEBUG => DiagnosticLogLevel::Debug,
        Level::TRACE => DiagnosticLogLevel::Trace,
    }
}

/// 将 `tracing` 事件非阻塞投递到 `DaemonCore` 的诊断日志转发 Layer。
#[derive(Clone, Copy, Debug, Default)]
pub struct DiagnosticForwardLayer;

impl<S: Subscriber> Layer<S> for DiagnosticForwardLayer {
    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::TRACE)
    }

    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let Some(_reentrancy) = ReentrancyGuard::try_enter() else {
            return;
        };

        let guard = DIAG_LOG_BRIDGE
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_empty() {
            return;
        }

        let mut visitor = DiagnosticFieldVisitor::default();
        event.record(&mut visitor);

        let meta = event.metadata();
        let entry = DiagnosticLogEntry {
            timestamp: WallUnixMs::now(),
            level: map_tracing_level(meta.level()),
            target: meta.target().to_owned(),
            message: visitor.finish(),
        };

        for slot in guard.iter() {
            match slot.tx.try_send(entry.clone()) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    slot.dropped_overflow.fetch_add(1, Ordering::Relaxed);
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {}
            }
        }
    }
}

/// 默认单日志文件滚动阈值：`10 MiB`（超出后轮转为 `pico-agent.1.log`）。
pub const DEFAULT_LOG_FILE_MAX_BYTES: u64 = 10 * 1024 * 1024;

struct RollingLogFileState {
    active_path: PathBuf,
    backup_path: PathBuf,
    file: File,
    current_bytes: u64,
    max_bytes: u64,
}

impl RollingLogFileState {
    fn open(dir: &Path, max_bytes: u64) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let active_path = dir.join("pico-agent.log");
        let backup_path = dir.join("pico-agent.1.log");
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&active_path)?;
        let current_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            active_path,
            backup_path,
            file,
            current_bytes,
            max_bytes: max_bytes.max(4096),
        })
    }

    fn write_record(&mut self, buf: &[u8]) -> io::Result<()> {
        if self.current_bytes > 0
            && self.current_bytes.saturating_add(buf.len() as u64) > self.max_bytes
        {
            let _ = self.file.flush();
            let _ = fs::rename(&self.active_path, &self.backup_path);
            if let Ok(fresh) = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&self.active_path)
            {
                self.file = fresh;
                self.current_bytes = 0;
            }
        }
        self.file.write_all(buf)?;
        self.current_bytes = self.current_bytes.saturating_add(buf.len() as u64);
        Ok(())
    }
}

/// 线程安全本地滚动日志文件 `MakeWriter`（无 ANSI 转义，后台自拉起守护进程落盘排障）。
#[derive(Clone)]
pub struct RollingLogFileWriter {
    inner: Arc<Mutex<RollingLogFileState>>,
}

pub struct RollingLogGuard<'a> {
    inner: &'a Mutex<RollingLogFileState>,
}

impl Write for RollingLogGuard<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = guard.write_record(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = guard.file.flush();
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for RollingLogFileWriter {
    type Writer = RollingLogGuard<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        RollingLogGuard { inner: &self.inner }
    }
}

pub fn open_rolling_log_writer_in_dir(
    dir: &Path,
    max_bytes: u64,
) -> io::Result<RollingLogFileWriter> {
    let state = RollingLogFileState::open(dir, max_bytes)?;
    Ok(RollingLogFileWriter {
        inner: Arc::new(Mutex::new(state)),
    })
}

/// 解析 `pico-agent` 持久化日志目录：
/// 优先 `PICO_RS_LOG_DIR`，其次 `$XDG_STATE_HOME/pico-rs`，最后 `$HOME/.local/state/pico-rs`。
pub fn resolve_default_log_dir() -> Option<PathBuf> {
    if let Some(custom) = std::env::var_os("PICO_RS_LOG_DIR").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(custom));
    }
    if let Some(xdg_state) = std::env::var_os("XDG_STATE_HOME").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(xdg_state).join("pico-rs"));
    }
    std::env::var_os("HOME")
        .filter(|s| !s.is_empty())
        .map(|home| PathBuf::from(home).join(".local/state/pico-rs"))
}

/// Initialize the `pico-agent` tracing subscriber with:
/// - terminal `fmt::layer()` filtered per-layer via `TerminalEnvFilter` (defaults to `Info`,
///   overridable via `RUST_LOG`);
/// - rolling file `fmt::layer()` (`pico-agent.log` -> `pico-agent.1.log`, 10 MiB cap, no ANSI)
///   under `PICO_RS_LOG_DIR` / `$XDG_STATE_HOME/pico-rs` / `~/.local/state/pico-rs` so detached
///   daemons auto-spawned by `pico-gui` retain diagnostic logs on disk;
/// - unfiltered `DiagnosticForwardLayer` so `pico-gui` can dynamically elevate subscriptions to
///   `Debug` / `Trace` without being blocked by the terminal filter.
///
/// Uses `try_init` so repeated calls in the same process are idempotent.
pub fn init_logging() {
    let terminal_filter = TerminalEnvFilter::from_env();
    let file_layer = resolve_default_log_dir()
        .and_then(|dir| open_rolling_log_writer_in_dir(&dir, DEFAULT_LOG_FILE_MAX_BYTES).ok())
        .map(|writer| {
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(writer)
                .with_filter(terminal_filter.clone())
        });
    let _ = tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_filter(terminal_filter))
        .with(file_layer)
        .with(DiagnosticForwardLayer)
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::fmt::MakeWriter as _;

    #[test]
    fn rolling_log_writer_persists_records_and_rotates_to_backup_when_exceeding_cap() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let writer = open_rolling_log_writer_in_dir(tmp.path(), 4096).expect("open rolling log");
        let line_a = vec![b'A'; 3000];
        let line_b = vec![b'B'; 2500];
        writer.make_writer().write_all(&line_a).unwrap();
        assert!(tmp.path().join("pico-agent.log").is_file());
        assert!(!tmp.path().join("pico-agent.1.log").exists());

        writer.make_writer().write_all(&line_b).unwrap();
        let active = fs::read(tmp.path().join("pico-agent.log")).unwrap();
        let backup = fs::read(tmp.path().join("pico-agent.1.log")).unwrap();
        assert_eq!(backup.len(), 3000);
        assert_eq!(active.len(), 2500);
        assert!(backup.iter().all(|&b| b == b'A'));
        assert!(active.iter().all(|&b| b == b'B'));
    }
}
