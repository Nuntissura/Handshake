use std::{fs, io, path::{Path, PathBuf}};

use tracing::{Event, Subscriber};
use tracing_subscriber::{
    fmt::{
        self,
        format::{Format, FormatEvent, FormatFields, Json, Writer},
        FmtContext,
    },
    prelude::*,
    registry::LookupSpan,
    EnvFilter,
};

/// SurrealDB repeats one warning about field permissions with subqueries on every read (25720 lines in 13 minutes);
/// it only says that such a read computes all fields. Everything else is logged from INFO on.
const DEFAULT_LOG_FILTER: &str = "info,surrealdb::core::perms=error";

pub fn init_logging() {
    let data_dir = match std::env::var_os("HANDSHAKE_DATA_DIR") {
        Some(path) => PathBuf::from(path),
        None => match repo_root() {
            Ok(path) => path.join("data"),
            Err(err) => {
                eprintln!("handshake_core: failed to resolve data root for logging: {err}");
                return;
            }
        },
    };
    let log_dir = data_dir.join("logs");
    let log_dir_result = fs::create_dir_all(&log_dir);

    let file_appender = tracing_appender::rolling::never(&log_dir, "handshake_core.log");
    let (non_blocking, _guard) = tracing_appender::non_blocking(file_appender);

    // Keep guard alive for the lifetime of the process.
    Box::leak(Box::new(_guard));

    let level = match std::env::var("HS_LOG_LEVEL") {
        Ok(val) => val,
        Err(_) => DEFAULT_LOG_FILTER.to_string(),
    };
    let filter_layer = match EnvFilter::try_new(level) {
        Ok(layer) => layer,
        Err(_) => EnvFilter::new(DEFAULT_LOG_FILTER),
    };

    let fmt_layer = fmt::layer()
        .with_target(true)
        .with_level(true)
        .with_writer(non_blocking)
        .json()
        .map_event_format(WithPlace);

    let stdout_layer = fmt::layer()
        .with_target(true)
        .with_level(true)
        .with_writer(std::io::stdout);

    tracing_subscriber::registry()
        .with(filter_layer)
        .with(fmt_layer)
        .with(stdout_layer)
        .init();

    if let Err(err) = log_dir_result {
        tracing::error!(target: "handshake_core", log_dir = %log_dir.display(), error = %err, "failed to create log directory");
    }
}

/// Adds the line of code that logged to a line of JSON, as `filename` and `line_number`.
struct WithPlace(Format<Json>);

impl<S, N> FormatEvent<S, N> for WithPlace
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(&self, context: &FmtContext<'_, S, N>, mut writer: Writer<'_>, event: &Event<'_>) -> std::fmt::Result {
        let mut line = String::new();
        self.0.format_event(context, Writer::new(&mut line), event)?;
        let place = event.metadata().file().zip(event.metadata().line());
        match (line.trim_end().strip_suffix('}'), place) {
            (Some(start), Some((file, number))) => {
                let file = serde_json::Value::from(without_own_folders(file));
                writeln!(writer, r#"{start},"filename":{file},"line_number":{number}}}"#)
            }
            _ => writer.write_str(&line),
        }
    }
}

/// The compiler names files of other crates with the full path on the computer that built Handshake, user name
/// included. What stays is the folder of the crate and the path in it.
fn without_own_folders(file: &str) -> String {
    let path = Path::new(file);
    if !path.is_absolute() {
        return file.to_owned();
    }
    let parts: Vec<_> = path.iter().map(|part| part.to_string_lossy()).collect();
    let from = parts.iter().rposition(|part| part == "src").map_or(parts.len() - 1, |src| src.saturating_sub(1));
    parts[from..].join("/")
}

fn repo_root() -> Result<PathBuf, io::Error> {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "failed to resolve repo root"))
}
