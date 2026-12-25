pub mod deadbolt;
pub mod probe;
pub mod server;
pub mod snapshot;

use std::path::PathBuf;
use std::time::Duration;

use crate::snapshot::FleetPaths;

pub const DEFAULT_BIND: &str = "127.0.0.1";
pub const DEFAULT_PORT: u16 = 4173;
pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 30;

/// Options for starting the Fleet Telemetry UI HTTP server.
#[derive(Debug, Clone)]
pub struct UiOptions {
    pub bind: String,
    pub port: u16,
    pub as_host: Option<String>,
    pub agents_dir: Option<PathBuf>,
    pub dist_dir: Option<PathBuf>,
    pub interval: Duration,
}

/// Start the Fleet Telemetry UI HTTP server.
pub async fn serve(
    host: String,
    port: u16,
    as_host: Option<String>,
    agents_dir: Option<PathBuf>,
) -> anyhow::Result<()> {
    let bind = if host.trim().is_empty() {
        DEFAULT_BIND.to_string()
    } else {
        host
    };
    let port = if port == 0 { DEFAULT_PORT } else { port };
    let paths = FleetPaths::resolve(agents_dir)?;
    let dist_dir = paths.agents_dir.join("ui").join("dist");

    server::run(
        paths,
        UiOptions {
            bind,
            port,
            as_host,
            agents_dir: None,
            dist_dir: Some(dist_dir),
            interval: Duration::from_secs(DEFAULT_POLL_INTERVAL_SECS),
        },
    )
    .await
}
