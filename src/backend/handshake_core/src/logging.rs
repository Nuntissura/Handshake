use std::{fs, io, path::PathBuf};

use tracing_subscriber::{fmt, prelude::*, EnvFilter};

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
        .json();

    #[cfg(all(feature = "test-utils", feature = "duckdb-flight-recorder"))]
    let stdout_layer = fmt::layer()
        .with_target(true)
        .with_level(true)
        .with_writer(std::io::stderr);

    #[cfg(not(all(feature = "test-utils", feature = "duckdb-flight-recorder")))]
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

fn repo_root() -> Result<PathBuf, io::Error> {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "failed to resolve repo root"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_filter_drops_only_the_repeated_permission_warning() {
        let subscriber = tracing_subscriber::registry().with(EnvFilter::new(DEFAULT_LOG_FILTER));
        tracing::subscriber::with_default(subscriber, || {
            assert!(!tracing::enabled!(target: "surrealdb::core::perms", tracing::Level::WARN));
            assert!(tracing::enabled!(target: "surrealdb::core::perms", tracing::Level::ERROR));
            assert!(tracing::enabled!(target: "surrealdb::core::kvs", tracing::Level::WARN));
            assert!(tracing::enabled!(target: "handshake_core", tracing::Level::INFO));
        });
    }
}
