//! Logging initialisation with per-target filters for noisy libraries.
//!
//! Mirrors `ma_core::Config::init_logging` (the same file and stdout layers at
//! `config.log_level` and `config.log_level_stdout`). At levels below `debug`,
//! it caps a few library targets whose routine chatter would otherwise
//! dominate the operator log:
//!
//! - `libp2p_mdns` logs every network interface and every discovered peer
//!   address at `info`.
//! - `yamux` warns on every connection reset by a churning public peer.
//! - `iroh::protocol` warns on every unauthenticated probe of the QUIC port.
//!
//! The caps are only applied below `debug`; a `debug` or `trace` level keeps
//! every target at full verbosity for troubleshooting.

use std::fs::OpenOptions;
use std::io;
use std::sync::Mutex;

use anyhow::{Context, Result};
use ma_core::config::Config;
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, Layer as _};

/// Initialise the global `tracing` subscriber.
pub fn init_logging(config: &Config) -> Result<()> {
    let file_level = parse_level(&config.log_level, "log_level")?;
    let stdout_level = parse_level(&config.log_level_stdout, "log_level_stdout")?;
    let log_path = config.effective_log_file()?;

    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create log directory {}", parent.display()))?;
    }
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("failed to open log file {}", log_path.display()))?;

    let file_layer = fmt::layer()
        .with_writer(Mutex::new(log_file))
        .with_ansi(false)
        .with_filter(targets(file_level));
    let stdout_layer = fmt::layer()
        .with_writer(io::stdout)
        .with_filter(targets(stdout_level));

    tracing_subscriber::registry()
        .with(file_layer)
        .with(stdout_layer)
        .try_init()
        .context("failed to initialise logging")?;

    Ok(())
}

fn parse_level(raw: &str, key: &str) -> Result<LevelFilter> {
    raw.parse().with_context(|| format!("invalid {key}: {raw}"))
}

/// Per-target filters for a configured level. Debug and trace keep full
/// library output; quieter levels calm the routine native-library chatter.
fn targets(level: LevelFilter) -> Targets {
    let targets = Targets::new().with_default(level);
    if level >= LevelFilter::DEBUG {
        return targets;
    }
    targets
        .with_target("libp2p_mdns", cap(level, LevelFilter::WARN))
        .with_target("yamux", cap(level, LevelFilter::ERROR))
        .with_target("iroh::protocol", cap(level, LevelFilter::ERROR))
}

/// Never raise a target above the configured level; only lower the noisy ones.
fn cap(level: LevelFilter, cap: LevelFilter) -> LevelFilter {
    if level > cap {
        cap
    } else {
        level
    }
}

#[cfg(test)]
mod tests {
    use tracing::Level;

    use super::*;

    #[test]
    fn noisy_targets_are_capped_below_debug() {
        let info = targets(LevelFilter::INFO);
        assert!(info.would_enable("ma::embedded", &Level::INFO));
        assert!(!info.would_enable("libp2p_mdns::behaviour", &Level::INFO));
        assert!(!info.would_enable("yamux::connection", &Level::WARN));
        assert!(!info.would_enable("iroh::protocol", &Level::WARN));

        let debug = targets(LevelFilter::DEBUG);
        assert!(debug.would_enable("libp2p_mdns::behaviour", &Level::INFO));
        assert!(debug.would_enable("yamux::connection", &Level::WARN));
        assert!(debug.would_enable("iroh::protocol", &Level::WARN));
    }
}
