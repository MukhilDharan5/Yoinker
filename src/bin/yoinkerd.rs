//! `yoinkerd` background user-space daemon entrypoint.

use std::fs::OpenOptions;
use std::process::ExitCode;
use tracing_subscriber::EnvFilter;
use yoinker::config::{YoinkerPaths, load_config};
use yoinker::daemon::YoinkerDaemon;

fn main() -> ExitCode {
    let paths = match YoinkerPaths::from_env() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("yoinkerd failed to resolve XDG paths: {e}");
            return ExitCode::from(2);
        }
    };
    if let Err(e) = paths.ensure_dirs() {
        eprintln!("yoinkerd failed to initialize directories: {e}");
        return ExitCode::from(1);
    }

    let level = load_config(&paths)
        .map(|(c, _)| c.logging.level)
        .unwrap_or_else(|_| "info".to_string());
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&level));

    if let Ok(log_file) = open_bounded_log(&paths.log_file) {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_writer(log_file)
            .with_ansi(false)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }

    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("yoinkerd runtime init failed: {e}");
            return ExitCode::from(1);
        }
    };

    let result = rt.block_on(async move {
        let daemon = YoinkerDaemon::new(paths)?;
        daemon.run().await
    });

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("yoinkerd exited with error: {e}");
            eprintln!("yoinkerd error: {e}");
            ExitCode::from(1)
        }
    }
}

fn open_bounded_log(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    if let Ok(meta) = std::fs::metadata(path)
        && meta.len() > 2 * 1024 * 1024
    {
        let rotated = path.with_extension("log.1");
        let _ = std::fs::rename(path, rotated);
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}
