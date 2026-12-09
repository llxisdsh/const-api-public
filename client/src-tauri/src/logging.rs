use anyhow::{Context, Result};
use flexi_logger::{
    Age, Cleanup, Criterion, DeferredNow, Duplicate, FileSpec, Logger, LoggerHandle, Naming,
    WriteMode,
    filter::{LogLineFilter, LogLineWriter},
    writers::FileLogWriter,
};
use log::Record;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

const LOG_RETENTION_DAYS: usize = 3;
const LOG_HISTORY_MAX_FILES: usize = 8;
const LOG_CLEANUP_INTERVAL: Duration = Duration::from_secs(5 * 60);
const RUNTIME_LOG_FILE_BYTES: u64 = 8 * 1024 * 1024;
const RAW_LOG_FILE_BYTES: u64 = 32 * 1024 * 1024;
const LOG_TIMESTAMP_FORMAT: &str = "%Y-%m-%d %H:%M:%S%.3f %:z";
// Development and release use the same quiet default. Request summaries and real failures stay
// visible; per-field, frame and timing diagnostics must not flood an ordinary development run.
const DEFAULT_LOG_SPEC: &str =
    "info,h2=warn,hyper=warn,hyper_util=warn,reqwest=warn,quinn=warn,quinn_proto=warn";

static LOGGER_HANDLE: OnceLock<LoggerHandle> = OnceLock::new();

#[derive(Debug)]
struct HistoricalLogFile {
    path: PathBuf,
    modified: SystemTime,
}

fn managed_log_file_is_current(name: &str) -> Option<bool> {
    let suffix = name
        .strip_prefix("client_r")
        .or_else(|| name.strip_prefix("raw_r"))?;
    if suffix == "CURRENT.log" {
        return Some(true);
    }
    (!suffix.is_empty() && suffix.ends_with(".log")).then_some(false)
}

fn remove_log_file(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn cleanup_log_directory_with_limits(
    directory: &Path,
    now: SystemTime,
    retention: Duration,
    max_history_files: usize,
) -> std::io::Result<()> {
    let mut history = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(is_current) = name.to_str().and_then(managed_log_file_is_current) else {
            continue;
        };
        let metadata = match entry.metadata() {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if is_current {
            continue;
        }
        history.push(HistoricalLogFile {
            path: entry.path(),
            modified: metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        });
    }

    let mut retained = Vec::with_capacity(history.len());
    for file in history {
        let expired = now
            .duration_since(file.modified)
            .is_ok_and(|age| age > retention);
        if expired {
            remove_log_file(&file.path)?;
        } else {
            retained.push(file);
        }
    }

    retained.sort_by(|left, right| {
        left.modified
            .cmp(&right.modified)
            .then_with(|| left.path.cmp(&right.path))
    });
    let remove_count = retained.len().saturating_sub(max_history_files);
    for file in retained.into_iter().take(remove_count) {
        remove_log_file(&file.path)?;
    }
    Ok(())
}

fn cleanup_log_directory(directory: &Path) -> std::io::Result<()> {
    cleanup_log_directory_with_limits(
        directory,
        SystemTime::now(),
        Duration::from_secs(LOG_RETENTION_DAYS as u64 * 24 * 60 * 60),
        LOG_HISTORY_MAX_FILES,
    )
}

fn start_log_cleanup_worker(directory: PathBuf) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("const-api-log-cleanup".to_string())
        .spawn(move || {
            loop {
                std::thread::sleep(LOG_CLEANUP_INTERVAL);
                if let Err(error) = cleanup_log_directory(&directory) {
                    log::warn!("client log cleanup failed: {error}");
                }
            }
        })?;
    Ok(())
}

#[derive(Default)]
struct RepeatedLogWindow {
    last_report: Option<Instant>,
    count: u64,
}

impl RepeatedLogWindow {
    fn record(&mut self, now: Instant) -> Option<u64> {
        self.count = self.count.saturating_add(1);
        if self
            .last_report
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(60))
        {
            return None;
        }
        self.last_report = Some(now);
        Some(std::mem::take(&mut self.count))
    }
}

#[derive(Default)]
struct ClientLogFilter {
    // Fixed categories, never one entry per URL/account/request. These known
    // high-volume failures/advisories retain their first sample and, on the
    // next occurrence after a minute, a count of log records in that category.
    repeated_windows: Mutex<[RepeatedLogWindow; 4]>,
}

fn repeated_log_category(record: &Record<'_>) -> Option<usize> {
    if record.level() > log::Level::Warn {
        return None;
    }
    if record.target().starts_with("const_api_client::account")
        && record
            .args()
            .to_string()
            .starts_with("[const-api][account-network]")
    {
        return Some(0);
    }
    if record.target() == "warp::server::run" {
        let message = record.args().to_string();
        if message.starts_with("server connection error: hyper::Error(BodyWrite,")
            && message.contains("ConnectionReset")
        {
            // A reset may interrupt a response, so do not label it benign or
            // suppress it entirely. Only aggregate identical failure classes.
            return Some(1);
        }
    }
    if record.level() == log::Level::Warn && record.target() == "const_api_client::proxy" {
        let message = record.args().to_string();
        let (code, _) = message
            .strip_prefix("[const-api][protocol] conversion warning code=")?
            .split_once(' ')?;
        // Losing historical reasoning and rendering a response as text have
        // different effects. Keep a first sample of each.
        return match code {
            "reasoning_history_omitted" => Some(2),
            "response_reasoning_approximated" => Some(3),
            _ => None,
        };
    }
    None
}

fn is_benign_incomplete_local_http_message(record: &Record<'_>) -> bool {
    if record.level() != log::Level::Error {
        return false;
    }
    let is_warp_server =
        record.target() == "warp::server::run" || record.module_path() == Some("warp::server::run");
    is_warp_server
        && record.args().to_string() == "server connection error: hyper::Error(IncompleteMessage)"
}

impl LogLineFilter for ClientLogFilter {
    fn write(
        &self,
        now: &mut DeferredNow,
        record: &Record<'_>,
        log_line_writer: &dyn LogLineWriter,
    ) -> std::io::Result<()> {
        if is_benign_incomplete_local_http_message(record) {
            return Ok(());
        }
        if let Some(category) = repeated_log_category(record) {
            let count = self
                .repeated_windows
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)[category]
                .record(Instant::now());
            return match count {
                Some(count) => log_line_writer.write(
                    now,
                    &Record::builder()
                        .metadata(record.metadata().clone())
                        .module_path(record.module_path())
                        .file(record.file())
                        .line(record.line())
                        .args(format_args!(
                            "{} occurrences_since_last_report={}",
                            record.args(),
                            count
                        ))
                        .build(),
                ),
                None => Ok(()),
            };
        }
        log_line_writer.write(now, record)
    }
}

fn client_log_format(
    writer: &mut dyn Write,
    now: &mut DeferredNow,
    record: &Record<'_>,
) -> std::io::Result<()> {
    write!(
        writer,
        "[{}] {} [{}] {}",
        now.format(LOG_TIMESTAMP_FORMAT),
        record.level(),
        record.module_path().unwrap_or("<unnamed>"),
        record.args()
    )
}

pub(crate) fn initialize_client_logging(terminal_output: bool, config_root: &Path) -> Result<()> {
    if LOGGER_HANDLE.get().is_some() {
        return Ok(());
    }
    let directory = config_root.join("logs");
    fs::create_dir_all(&directory).context("create client log directory")?;
    let initial_cleanup_error = cleanup_log_directory(&directory).err();
    let raw_writer = FileLogWriter::builder(
        FileSpec::default()
            .directory(&directory)
            .basename("raw")
            .suppress_timestamp(),
    )
    .append()
    .rotate(
        Criterion::AgeOrSize(Age::Day, RAW_LOG_FILE_BYTES),
        Naming::Timestamps,
        Cleanup::KeepForDays(LOG_RETENTION_DAYS),
    )
    .write_mode(WriteMode::Async)
    .try_build()
    .context("create raw log writer")?;

    let duplicate = if terminal_output {
        Duplicate::Info
    } else if cfg!(debug_assertions) {
        Duplicate::All
    } else {
        Duplicate::None
    };
    let handle = Logger::try_with_str(DEFAULT_LOG_SPEC)
        .context("configure client logger")?
        .format_for_files(client_log_format)
        .format_for_stderr(client_log_format)
        .log_to_file(
            FileSpec::default()
                .directory(&directory)
                .basename("client")
                .suppress_timestamp(),
        )
        .append()
        .rotate(
            Criterion::AgeOrSize(Age::Day, RUNTIME_LOG_FILE_BYTES),
            Naming::Timestamps,
            Cleanup::KeepForDays(LOG_RETENTION_DAYS),
        )
        .write_mode(WriteMode::Async)
        .duplicate_to_stderr(duplicate)
        .add_writer("Raw", Box::new(raw_writer))
        .filter(Box::new(ClientLogFilter::default()))
        .start()
        .context("start client logger")?;
    let _ = LOGGER_HANDLE.set(handle);
    if let Some(error) = initial_cleanup_error {
        log::warn!("initial client log cleanup failed: {error}");
    }
    if let Err(error) = start_log_cleanup_worker(directory) {
        log::warn!("start client log cleanup worker failed: {error}");
    }
    Ok(())
}

pub(crate) fn write_raw_log(record: &serde_json::Value) -> Result<()> {
    let serialized = serde_json::to_string(record)?;
    log::info!(target: "{Raw}", "{serialized}");
    Ok(())
}

pub(crate) fn flush_client_logging() {
    if let Some(handle) = LOGGER_HANDLE.get() {
        handle.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flexi_logger::LogSpecification;

    #[test]
    fn client_log_format_includes_local_timestamp_with_milliseconds_and_offset() {
        let record = log::Record::builder()
            .args(format_args!("hello"))
            .level(log::Level::Info)
            .module_path(Some("const_api_client::proxy"))
            .build();
        let mut output = Vec::new();

        client_log_format(&mut output, &mut DeferredNow::new(), &record)
            .expect("format log record");

        let line = String::from_utf8(output).expect("utf-8 log line");
        let (timestamp, message) = line
            .strip_prefix('[')
            .and_then(|line| line.split_once("] "))
            .expect("timestamp prefix");
        assert_eq!(timestamp.len(), 30, "{timestamp}");
        assert_eq!(&timestamp[4..5], "-");
        assert_eq!(&timestamp[7..8], "-");
        assert_eq!(&timestamp[10..11], " ");
        assert_eq!(&timestamp[19..20], ".");
        assert_eq!(&timestamp[23..24], " ");
        assert!(matches!(&timestamp[24..25], "+" | "-"), "{timestamp}");
        assert_eq!(&timestamp[27..28], ":");
        assert_eq!(message, "INFO [const_api_client::proxy] hello");
    }

    #[test]
    fn client_log_spec_keeps_app_diagnostics_without_transport_frame_noise() {
        let noisy_dependency_targets = [
            "h2::codec::framed_read",
            "h2::codec::framed_write",
            "hyper::proto::h1::io",
            "hyper_util::client::legacy::pool",
            "reqwest::connect",
            "quinn::connection",
            "quinn_proto::connection",
        ];
        let parsed = LogSpecification::parse(DEFAULT_LOG_SPEC).expect("valid client log spec");
        for target in noisy_dependency_targets {
            assert!(
                !parsed.enabled(log::Level::Debug, target),
                "target={target}"
            );
            assert!(!parsed.enabled(log::Level::Info, target), "target={target}");
            assert!(parsed.enabled(log::Level::Warn, target), "target={target}");
        }
        for target in ["const_api_client::supplier", "const_api_client::proxy"] {
            assert!(!parsed.enabled(log::Level::Trace, target));
            assert!(!parsed.enabled(log::Level::Debug, target));
            assert!(parsed.enabled(log::Level::Info, target));
            assert!(parsed.enabled(log::Level::Warn, target));
            assert!(parsed.enabled(log::Level::Error, target));
        }
    }

    #[test]
    fn client_log_filter_only_suppresses_warp_incomplete_message_disconnects() {
        let benign = log::Record::builder()
            .args(format_args!(
                "server connection error: hyper::Error(IncompleteMessage)"
            ))
            .level(log::Level::Error)
            .target("warp::server::run")
            .module_path(Some("warp::server::run"))
            .build();
        assert!(is_benign_incomplete_local_http_message(&benign));

        let other_warp_error = log::Record::builder()
            .args(format_args!("server connection error: address in use"))
            .level(log::Level::Error)
            .target("warp::server::run")
            .module_path(Some("warp::server::run"))
            .build();
        assert!(!is_benign_incomplete_local_http_message(&other_warp_error));

        let other_module = log::Record::builder()
            .args(format_args!(
                "server connection error: hyper::Error(IncompleteMessage)"
            ))
            .level(log::Level::Error)
            .target("const_api_client::proxy")
            .module_path(Some("const_api_client::proxy"))
            .build();
        assert!(!is_benign_incomplete_local_http_message(&other_module));
    }

    #[test]
    fn repeated_network_errors_are_counted_without_hiding_other_failures() {
        let now = Instant::now();
        let mut window = RepeatedLogWindow::default();
        assert_eq!(window.record(now), Some(1));
        for _ in 0..10_000 {
            assert_eq!(window.record(now + Duration::from_secs(30)), None);
        }
        assert_eq!(window.record(now + Duration::from_secs(60)), Some(10_001));
        assert_eq!(window.record(now + Duration::from_secs(120)), Some(1));
        let account = Record::builder()
            .level(log::Level::Warn)
            .target("const_api_client::account")
            .args(format_args!(
                "[const-api][account-network] operation=summary class=connect"
            ))
            .build();
        assert_eq!(repeated_log_category(&account), Some(0));
        let reset = Record::builder().level(log::Level::Error).target("warp::server::run")
            .args(format_args!("server connection error: hyper::Error(BodyWrite, Os {{ code: 10054, kind: ConnectionReset }})")).build();
        assert_eq!(repeated_log_category(&reset), Some(1));
        assert!(!is_benign_incomplete_local_http_message(&reset));
        for message in [
            "server connection error: address in use",
            "server connection error: hyper::Error(BodyWrite, upstream failure)",
            "protocol conversion failed",
        ] {
            assert_eq!(
                repeated_log_category(
                    &Record::builder()
                        .level(log::Level::Error)
                        .target("warp::server::run")
                        .args(format_args!("{message}"))
                        .build()
                ),
                None
            );
        }
    }

    #[test]
    fn reasoning_logs_keep_separate_samples_and_never_hide_conversion_failures() {
        #[derive(Default)]
        struct Writer(Mutex<Vec<String>>);
        impl LogLineWriter for Writer {
            fn write(&self, _: &mut DeferredNow, record: &Record<'_>) -> std::io::Result<()> {
                self.0.lock().unwrap().push(record.args().to_string());
                Ok(())
            }
        }
        let filter = ClientLogFilter::default();
        let writer = Writer::default();
        let advisory = Record::builder()
            .target("const_api_client::proxy")
            .level(log::Level::Warn)
            .args(format_args!(
                "[const-api][protocol] conversion warning code=reasoning_history_omitted source=openai_chat target=openai_responses model=gpt-test occurrences=42"
            ))
            .build();
        for _ in 0..1000 {
            filter
                .write(&mut DeferredNow::new(), &advisory, &writer)
                .unwrap();
        }
        assert_eq!(writer.0.lock().unwrap().len(), 1);
        assert!(writer.0.lock().unwrap()[0].ends_with("occurrences_since_last_report=1"));
        filter.repeated_windows.lock().unwrap()[2].last_report =
            Some(Instant::now() - Duration::from_secs(61));
        filter
            .write(&mut DeferredNow::new(), &advisory, &writer)
            .unwrap();
        assert!(writer.0.lock().unwrap()[1].ends_with("occurrences_since_last_report=1000"));

        let response = Record::builder()
            .target(advisory.target())
            .level(advisory.level())
            .args(format_args!(
                "[const-api][protocol] conversion warning code=response_reasoning_approximated source=gemini_native target=anthropic_messages"
            ))
            .build();
        for _ in 0..2 {
            filter
                .write(&mut DeferredNow::new(), &response, &writer)
                .unwrap();
        }
        assert_eq!(writer.0.lock().unwrap().len(), 3);
        assert!(writer.0.lock().unwrap()[2].ends_with("occurrences_since_last_report=1"));

        for message in [
            "[const-api][protocol] conversion warning code=reasoning_history_omitted_unknown source=openai_chat",
            "[const-api][protocol] conversion warning code=unsupported_feature_omitted source=openai_chat",
            "[const-api][protocol] conversion failed code=reasoning_history_omitted source=openai_chat",
        ] {
            for _ in 0..2 {
                filter
                    .write(
                        &mut DeferredNow::new(),
                        &Record::builder()
                            .target("const_api_client::proxy")
                            .level(log::Level::Warn)
                            .args(format_args!("{message}"))
                            .build(),
                        &writer,
                    )
                    .unwrap();
            }
        }
        assert_eq!(writer.0.lock().unwrap().len(), 9);
        let error = Record::builder()
            .target(advisory.target())
            .level(log::Level::Error)
            .args(*advisory.args())
            .build();
        assert_eq!(repeated_log_category(&error), None);
        let other_module = Record::builder()
            .target("const_api_client::supplier")
            .level(advisory.level())
            .args(*advisory.args())
            .build();
        assert_eq!(repeated_log_category(&other_module), None);
    }

    #[test]
    fn log_cleanup_keeps_current_files_and_removes_expired_history() {
        let directory = tempfile::tempdir().expect("temp log directory");
        fs::write(directory.path().join("client_rCURRENT.log"), b"current")
            .expect("write current log");
        fs::write(directory.path().join("raw_rCURRENT.log"), b"raw-current")
            .expect("write raw current log");
        fs::write(
            directory.path().join("client_r2026-08-01_00-00-00.log"),
            b"old",
        )
        .expect("write historical log");
        fs::write(directory.path().join("unrelated.log"), b"unrelated")
            .expect("write unrelated file");

        cleanup_log_directory_with_limits(
            directory.path(),
            SystemTime::now() + Duration::from_secs(4 * 24 * 60 * 60),
            Duration::from_secs(3 * 24 * 60 * 60),
            32,
        )
        .expect("clean logs");

        assert!(directory.path().join("client_rCURRENT.log").exists());
        assert!(directory.path().join("raw_rCURRENT.log").exists());
        assert!(
            !directory
                .path()
                .join("client_r2026-08-01_00-00-00.log")
                .exists()
        );
        assert!(directory.path().join("unrelated.log").exists());
    }

    #[test]
    fn log_cleanup_enforces_history_count() {
        let directory = tempfile::tempdir().expect("temp log directory");
        fs::write(directory.path().join("client_rCURRENT.log"), b"1234")
            .expect("write current log");
        for index in 0..4 {
            fs::write(
                directory
                    .path()
                    .join(format!("client_r2026-08-01_00-00-0{index}.log")),
                [b'0' + index; 4],
            )
            .expect("write historical log");
        }

        cleanup_log_directory_with_limits(
            directory.path(),
            SystemTime::now(),
            Duration::from_secs(24 * 60 * 60),
            2,
        )
        .expect("clean logs");

        let history = fs::read_dir(directory.path())
            .expect("read log directory")
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| managed_log_file_is_current(name) == Some(false))
            })
            .count();
        assert_eq!(history, 2);
        assert!(directory.path().join("client_rCURRENT.log").exists());
    }
}
