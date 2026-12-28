use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use fleet_cli::accounts::run_accounts;
use fleet_cli::daemon::{now_ms, probe_observed_local, run_daemon};
use fleet_cli::guide::render_guide;
use fleet_cli::ipc::{self, IpcRequest, IpcResponse};
use fleet_cli::output::{format_doctor_output, format_table, format_table_auto, stdout_is_tty};
use fleet_cli::projects::run_projects;
use fleet_cli::secrets;
use fleet_cli::service::{install_service, service_status, uninstall_service};
use fleet_cli::sync_cmd::run_sync;
use fleet_cli::uninstall::run_uninstall;
use fleet_cli::upgrade::run_upgrade;
use fleet_core::{
    DoctorHostState, FleetConfig, ObservedHost, Paths, SECRETS_BACKUP_MAX_AGE_HOURS,
    SecretsConfig, default_backup_state_path, evaluate_backup_staleness, evaluate_doctor,
    expected_project_dest, load_backup_state, normalize_repo,
};
use fleet_mesh::{FleetDocMeta, MeshNode};
use fleet_reconcile::{
    PullOutcome, SSH_DEFAULT_OPTS, ShimStatus, install_git_shim, pull_repo_ff_only,
};
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "fleet",
    version,
    about = "Event-driven P2P fleet orchestrator and reconciler"
)]
struct Cli {
    /// Override the agents directory containing fleet.json and secrets.json
    #[arg(long, global = true)]
    agents_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run the event-driven fleet daemon (iroh mesh + Unix IPC)
    Daemon {
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Override local host identity from fleet.json
        #[arg(long = "as")]
        host: Option<String>,
        /// Run mesh in local-only mode (no relay/DNS discovery)
        #[arg(long, hide = true)]
        local: bool,
    },
    /// Initialize a new fleet document and print a shareable DocTicket
    Init {
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long, hide = true)]
        local: bool,
    },
    /// Join an existing fleet document using a DocTicket
    Join {
        ticket: String,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long, hide = true)]
        local: bool,
    },
    /// Print the current fleet DocTicket invite
    Invite {
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Emit a repository push signal to the local fleet daemon
    EmitPush {
        #[arg(long, default_value = ".")]
        cwd: PathBuf,
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        sha: Option<String>,
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Show live observed status across all fleet hosts
    Status {
        #[arg(long)]
        json: bool,
        /// Ask the local fleet daemon to refresh observed state first
        #[arg(long)]
        refresh: bool,
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Check observed fleet snapshots against fleet.json pinned versions, drift, and auth
    Doctor {
        /// Ask the local fleet daemon to refresh observed state first
        #[arg(long)]
        refresh: bool,
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Ask fleet daemon(s) to re-probe and republish observed snapshots
    Refresh {
        /// Only refresh the local fleet daemon (no SSH)
        #[arg(long)]
        local: bool,
        /// Comma-separated host filter
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Validate fleet.json and secrets.json
    Validate,
    /// Manage local project checkouts
    Projects {
        #[command(subcommand)]
        action: ProjectsAction,
    },
    /// Install the transparent ~/.local/bin/git push-signal shim
    InstallGitShim,
    /// Publish desired config files (fleet.json, SYSTEM.md, secrets.json, skills/) to the fleet mesh
    PublishDesired {
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Install, remove, or inspect the fleet daemon OS service
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Serve the Fleet Telemetry UI HTTP server
    Ui {
        /// Bind address
        #[arg(long, alias = "bind", default_value = fleet_ui::DEFAULT_BIND)]
        host: String,
        /// Bind port
        #[arg(long, default_value_t = fleet_ui::DEFAULT_PORT)]
        port: u16,
        /// Override local host identity from fleet.json
        #[arg(long = "as")]
        as_host: Option<String>,
    },
    /// Sync ~/.agents across hosts via rsync and apply fleet.json locally
    Sync {
        /// Only sync the local host
        #[arg(long)]
        local: bool,
        /// Override local host identity from fleet.json (for --local)
        #[arg(long = "as")]
        as_host: Option<String>,
        /// Comma-separated host filter
        #[arg(long)]
        host: Option<String>,
    },
    /// Manage Deadbolt secret manifest and vaults
    Secrets {
        #[command(subcommand)]
        action: SecretsAction,
    },
    /// Show the canonical account matrix from fleet.json
    Accounts {
        /// Comma-separated host filter
        #[arg(long)]
        host: Option<String>,
    },
    /// Align installed tools to pinned versions in fleet.json
    Upgrade {
        /// Comma-separated host filter
        #[arg(long)]
        host: Option<String>,
        /// Comma-separated tools to upgrade
        #[arg(long)]
        only: Option<String>,
        /// Ignore pinned versions and upgrade to latest
        #[arg(long)]
        latest: bool,
        /// Print upgrade commands without running them
        #[arg(long)]
        dry_run: bool,
    },
    /// Uninstall declaratively configured tools from fleet.json
    #[command(alias = "remove")]
    Uninstall {
        /// Tools to uninstall (required unless --only is specified)
        tools: Vec<String>,
        /// Comma-separated tools to uninstall (alternative to positional args)
        #[arg(long)]
        only: Option<String>,
        /// Comma-separated host filter
        #[arg(long)]
        host: Option<String>,
        /// Print uninstall commands without running them
        #[arg(long)]
        dry_run: bool,
        /// Also remove managed tools.<name>.files targets on each host
        #[arg(long)]
        purge: bool,
    },
    /// Show an offline quick-reference cheat sheet for fleet CLI usage
    Guide {
        /// Topic: overview (default), sync, secrets, upgrade, doctor, mesh, list
        topic: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum SecretsAction {
    /// Validate secrets.json against fleet.json
    Validate,
    /// Compare Deadbolt vaults/items against secrets.json (masked metadata only)
    Status {
        /// Target host from fleet.json (default: local)
        #[arg(long)]
        host: Option<String>,
    },
    /// Sync secret sources into Deadbolt vaults
    Sync {
        /// Preview items without reading secrets
        #[arg(long)]
        dry_run: bool,
        /// Filter to a single Deadbolt vault
        #[arg(long)]
        vault: Option<String>,
        /// Filter to a single item name
        #[arg(long)]
        item: Option<String>,
    },
    /// Inject Deadbolt secrets into an item's targetFile via ephemeral 0600 template
    Hydrate {
        /// Project or item name from secrets.json
        target: String,
        /// Override target repo root directory
        #[arg(long)]
        dir: Option<String>,
    },
    /// Run a command with secrets injected via deadbolt run
    Run {
        /// Item name from secrets.json
        item: String,
        /// Command and arguments (after --)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },
    /// Mirror Deadbolt vaults to 1Password Secure Notes (one-way cold backup)
    Backup {
        /// Preview backup actions without writing to 1Password
        #[arg(long)]
        dry_run: bool,
        /// Filter to a single Deadbolt vault
        #[arg(long)]
        vault: Option<String>,
        /// Filter to a single item name
        #[arg(long)]
        item: Option<String>,
        /// Re-write items even when meta_sha256 matches
        #[arg(long)]
        force: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Push KEY=VALUE pairs from file or stdin into Deadbolt as :secret fields
    Push {
        /// Target Deadbolt vault name
        vault: String,
        /// Target Deadbolt item name
        item: String,
        /// Path to KEY=VALUE file (defaults to stdin)
        #[arg(long)]
        file: Option<String>,
        /// Skip automatic best-effort cold backup after pushing
        #[arg(long)]
        no_backup: bool,
    },
}

#[derive(Subcommand, Debug)]
enum ServiceAction {
    /// Install and start the fleet daemon service (LaunchAgent on macOS, systemd on Linux)
    Install {
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Override local host identity from fleet.json
        #[arg(long = "as")]
        host: Option<String>,
    },
    /// Stop and remove the fleet daemon service
    Uninstall,
    /// Show the fleet daemon service status
    Status,
}

#[derive(Subcommand, Debug)]
enum ProjectsAction {
    /// Show project checkout and Paseo registration status across hosts
    Status {
        /// Comma-separated host filter
        #[arg(long)]
        host: Option<String>,
    },
    /// Clone missing repos, fix origins, and register projects in Paseo
    Sync {
        /// Comma-separated host filter
        #[arg(long)]
        host: Option<String>,
        /// Preview sync actions without modifying hosts
        #[arg(long)]
        dry_run: bool,
    },
    /// Safely fast-forward-pull managed project(s) on this host
    Pull {
        /// Optional project name from fleet.json
        name: Option<String>,
        /// Optional working directory to match or pull
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Check status without modifying working trees
        #[arg(long)]
        dry_run: bool,
    },
}

fn resolve_data_dir(explicit: Option<PathBuf>) -> PathBuf {
    explicit.unwrap_or_else(|| Paths::default().fleet_data_dir)
}

fn resolve_agents_dir(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(dir) = explicit {
        return dir;
    }
    if let Some(env_dir) = std::env::var_os("FLEET_AGENTS_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(env_dir);
    }
    let default_dir = Paths::default().agents_dir;
    if default_dir.join("fleet.json").exists() {
        return default_dir;
    }
    if Path::new("fleet.json").exists() {
        return PathBuf::from(".");
    }
    if Path::new("../fleet.json").exists() {
        return PathBuf::from("..");
    }
    default_dir
}

fn resolve_local_host_name(agents_dir: &Path) -> String {
    if let Ok(cfg) = FleetConfig::load(agents_dir.join("fleet.json"))
        && let Ok((name, _)) = cfg.resolve_local_host("", agents_dir)
    {
        return name;
    }
    if let Ok(hn) = std::env::var("HOSTNAME")
        && !hn.trim().is_empty()
    {
        return hn.trim().to_string();
    }
    if let Ok(out) = Command::new("hostname").output()
        && out.status.success()
    {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    "local".to_string()
}

fn run_git_capture(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("FLEET_GIT_SHIM", "1")
        .output()
        .with_context(|| format!("run git {:?} in {}", args, cwd.display()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        bail!("git {:?} failed: {stderr}", args);
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

async fn fetch_observed_or_local(
    data_dir: &Path,
    agents_dir: &Path,
) -> Result<(BTreeMap<String, ObservedHost>, bool)> {
    match ipc::send_request(data_dir, &IpcRequest::Status).await {
        Ok(IpcResponse::Status { observed, .. }) => Ok((observed, true)),
        Ok(IpcResponse::Error { message }) => {
            bail!("daemon status error: {message}");
        }
        Ok(other) => {
            bail!("unexpected IPC response from daemon: {other:?}");
        }
        Err(_) => {
            let local_host = resolve_local_host_name(agents_dir);
            let obs = probe_observed_local(agents_dir, &local_host).await?;
            let mut map = BTreeMap::new();
            map.insert(local_host, obs);
            Ok((map, false))
        }
    }
}

fn ordered_observed_keys(
    observed: &BTreeMap<String, ObservedHost>,
    cfg: Option<&FleetConfig>,
) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(cfg) = cfg {
        for h in &cfg.host_order {
            if observed.contains_key(h) {
                keys.push(h.clone());
            }
        }
    }
    for h in observed.keys() {
        if !keys.contains(h) {
            keys.push(h.clone());
        }
    }
    keys
}

fn format_age(updated_at_ms: i64, now: i64, from_daemon: bool) -> String {
    if !from_daemon {
        return "local".to_string();
    }
    let delta_secs = ((now - updated_at_ms).max(0)) / 1000;
    if delta_secs < 60 {
        format!("{delta_secs}s")
    } else if delta_secs < 3600 {
        format!("{}m", delta_secs / 60)
    } else if delta_secs < 86_400 {
        format!("{}h", delta_secs / 3600)
    } else {
        format!("{}d", delta_secs / 86_400)
    }
}

fn print_table(headers: &[&str], rows: &[Vec<String>]) {
    print!("{}", format_table(headers, rows));
}

fn print_table_auto(headers: &[&str], rows: &[Vec<String>]) {
    print!("{}", format_table_auto(headers, rows, stdout_is_tty()));
}

fn error_hint(msg: &str) -> Option<&'static str> {
    if msg.contains("\nNext:") || msg.contains("\nRun:") {
        return None;
    }
    if msg.contains("Unknown host(s):") {
        return Some("Next: fleet accounts  (or: fleet status)");
    }
    if msg.contains("Unknown tool(s):") || msg.contains("non-uninstallable tool(s):") {
        return Some("Next: fleet guide upgrade");
    }
    if msg.contains("unknown project") {
        return Some("Next: fleet projects status");
    }
    if msg.contains("fleet.json") {
        return Some("Run: fleet validate");
    }
    if msg.contains("fleet daemon is not running") || msg.contains("failed to contact fleet daemon") {
        return Some("Run: fleet service status  (or: fleet daemon)");
    }
    None
}

async fn cmd_init(data_dir: PathBuf, local: bool) -> Result<()> {
    let node = if local {
        MeshNode::start_local(data_dir).await?
    } else {
        MeshNode::start(data_dir).await?
    };
    let ticket = node.init_fleet().await?;
    node.shutdown().await?;
    println!("{ticket}");
    Ok(())
}

async fn cmd_join(ticket: String, data_dir: PathBuf, local: bool) -> Result<()> {
    let node = if local {
        MeshNode::start_local(data_dir.clone()).await?
    } else {
        MeshNode::start(data_dir.clone()).await?
    };
    node.join_fleet(&ticket).await?;
    let node_id = node.node_id();
    node.shutdown().await?;
    println!(
        "Joined fleet mesh (node_id={node_id}, data_dir={})",
        data_dir.display()
    );
    Ok(())
}

async fn cmd_invite(data_dir: PathBuf) -> Result<()> {
    if let Ok(IpcResponse::Invite { ticket }) =
        ipc::send_request(&data_dir, &IpcRequest::Invite).await
    {
        println!("{ticket}");
        return Ok(());
    }

    let meta = FleetDocMeta::load(&data_dir)?.ok_or_else(|| {
        anyhow!(
            "no fleet doc found in {}; run `fleet init` or `fleet join <ticket>` first",
            data_dir.display()
        )
    })?;
    let ticket = meta
        .ticket
        .ok_or_else(|| anyhow!("no saved ticket in fleet_doc.json; start `fleet daemon`"))?;
    println!("{ticket}");
    Ok(())
}

async fn cmd_emit_push(
    cwd: PathBuf,
    repo: Option<String>,
    branch: Option<String>,
    sha: Option<String>,
    data_dir: PathBuf,
    agents_dir: PathBuf,
) -> Result<()> {
    let resolved_repo = match repo {
        Some(r) if !r.trim().is_empty() => {
            let norm = normalize_repo(&r);
            if norm.is_empty() {
                r.trim().to_ascii_lowercase()
            } else {
                norm
            }
        }
        _ => {
            let origin = run_git_capture(&cwd, &["remote", "get-url", "origin"])?;
            let norm = normalize_repo(&origin);
            if norm.is_empty() { origin } else { norm }
        }
    };

    let resolved_branch = match branch {
        Some(b) if !b.trim().is_empty() => b.trim().to_string(),
        _ => run_git_capture(&cwd, &["symbolic-ref", "--quiet", "--short", "HEAD"])
            .unwrap_or_else(|_| "HEAD".to_string()),
    };

    let resolved_sha = match sha {
        Some(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => run_git_capture(&cwd, &["rev-parse", "--short", "HEAD"])?,
    };

    let pushed_by = resolve_local_host_name(&agents_dir);
    let req = IpcRequest::EmitPush {
        repo: resolved_repo,
        branch: resolved_branch,
        sha: resolved_sha,
        pushed_by,
    };

    match ipc::send_request(&data_dir, &req).await? {
        IpcResponse::Ok { message } => {
            println!("{message}");
            Ok(())
        }
        IpcResponse::Error { message } => bail!("{message}"),
        other => bail!("unexpected IPC response: {other:?}"),
    }
}

async fn cmd_status(
    json: bool,
    refresh: bool,
    data_dir: PathBuf,
    agents_dir: PathBuf,
) -> Result<()> {
    if refresh {
        let _ = ipc::try_refresh(&data_dir).await;
    }
    let (observed, from_daemon) = fetch_observed_or_local(&data_dir, &agents_dir).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&observed)?);
        return Ok(());
    }

    let cfg = FleetConfig::load(agents_dir.join("fleet.json")).ok();
    let order = ordered_observed_keys(&observed, cfg.as_ref());
    let now = now_ms();

    // Build version columns dynamically from cfg.versions.ades + cfg.versions.harnesses.
    let mut version_cols: Vec<String> = Vec::new();
    if let Some(ref c) = cfg {
        for k in c.versions.ades.keys() {
            if !version_cols.contains(k) {
                version_cols.push(k.clone());
            }
        }
        for k in c.versions.harnesses.keys() {
            if !version_cols.contains(k) {
                version_cols.push(k.clone());
            }
        }
    }
    if version_cols.is_empty() {
        let mut seen = std::collections::BTreeSet::new();
        for obs in observed.values() {
            for k in obs.versions.keys() {
                seen.insert(k.clone());
            }
        }
        version_cols.extend(seen);
    }

    let mut headers_owned: Vec<String> = vec!["HOST".to_string(), "REV".to_string()];
    for col in &version_cols {
        headers_owned.push(col.to_ascii_uppercase());
    }
    headers_owned.extend(["DEADBOLT".to_string(), "DRIFT".to_string(), "AGE".to_string()]);
    let headers: Vec<&str> = headers_owned.iter().map(String::as_str).collect();

    let mut rows = Vec::with_capacity(order.len());
    for host in order {
        let Some(obs) = observed.get(&host) else {
            continue;
        };
        let deadbolt = obs
            .services
            .get("deadbolt")
            .cloned()
            .or_else(|| obs.versions.get("deadbolt").cloned())
            .unwrap_or_else(|| "-".to_string());
        let drift = if obs.drift.is_empty() {
            "ok".to_string()
        } else {
            obs.drift.join(",")
        };
        let age = format_age(obs.updated_at_ms, now, from_daemon);

        let mut row = Vec::with_capacity(headers.len());
        row.push(host);
        row.push(obs.agents_rev.clone());
        for col in &version_cols {
            row.push(
                obs.versions
                    .get(col)
                    .cloned()
                    .unwrap_or_else(|| "-".to_string()),
            );
        }
        row.push(deadbolt);
        row.push(drift);
        row.push(age);
        rows.push(row);
    }

    print_table_auto(&headers, &rows);
    Ok(())
}

async fn cmd_doctor(refresh: bool, data_dir: PathBuf, agents_dir: PathBuf) -> Result<bool> {
    let cfg = FleetConfig::load(agents_dir.join("fleet.json"))
        .with_context(|| format!("load {}/fleet.json", agents_dir.display()))?;
    if refresh {
        let _ = ipc::try_refresh(&data_dir).await;
    }
    let (observed, from_daemon) = fetch_observed_or_local(&data_dir, &agents_dir).await?;
    let order = ordered_observed_keys(&observed, Some(&cfg));

    if !from_daemon {
        eprintln!("note: fleet daemon not running; checking local host only");
    }

    let states: BTreeMap<String, DoctorHostState> = observed
        .iter()
        .map(|(k, v)| (k.clone(), DoctorHostState::from(v)))
        .collect();

    let cockpit_rev = cfg
        .cockpit_host()
        .and_then(|h| observed.get(h))
        .map(|o| o.agents_rev.clone())
        .filter(|s| !s.is_empty());

    let scope = if from_daemon {
        None
    } else {
        Some(order.as_slice())
    };
    let mut alerts = evaluate_doctor(&cfg, &states, cockpit_rev.as_deref(), scope);

    // Check secrets cold-backup staleness on the local host when secrets.json defines backup vaults.
    let secrets_path = agents_dir.join("secrets.json");
    if secrets_path.exists()
        && let Ok(scfg) = SecretsConfig::load(&secrets_path)
    {
        let local_host = resolve_local_host_name(&agents_dir);
        let state = load_backup_state(&default_backup_state_path())
            .ok()
            .flatten();
        if let Some(msg) = evaluate_backup_staleness(
            &scfg,
            &local_host,
            state.as_ref(),
            chrono::Utc::now(),
            SECRETS_BACKUP_MAX_AGE_HOURS,
        ) {
            alerts.push(format!("[{local_host}] {msg}"));
        }
    }

    print!("{}", format_doctor_output(&order, &alerts, stdout_is_tty()));
    Ok(alerts.is_empty())
}

fn cmd_validate(agents_dir: PathBuf) -> Result<bool> {
    let fleet_path = agents_dir.join("fleet.json");
    let cfg = FleetConfig::load(&fleet_path)
        .with_context(|| format!("load {}", fleet_path.display()))?;
    let mut errors = cfg.validate();

    let secrets_path = agents_dir.join("secrets.json");
    let secrets_summary = if secrets_path.exists() {
        let scfg = SecretsConfig::load(&secrets_path)
            .with_context(|| format!("load {}", secrets_path.display()))?;
        for (vname, vault) in &scfg.vaults {
            for h in &vault.hosts {
                if !cfg.hosts.contains_key(h) {
                    errors.push(format!("secrets.vaults.{vname}.hosts: unknown host '{h}'"));
                }
            }
        }
        for (iname, item) in &scfg.items {
            if !scfg.vaults.contains_key(&item.vault) {
                errors.push(format!(
                    "secrets.items.{iname}.vault: unknown vault '{}'",
                    item.vault
                ));
            }
        }
        format!(
            " + secrets.json ({} vaults, {} items)",
            scfg.vaults.len(),
            scfg.items.len()
        )
    } else {
        String::new()
    };

    if errors.is_empty() {
        println!(
            "OK: fleet.json ({} hosts, {} projects, {} profiles){secrets_summary}",
            cfg.hosts.len(),
            cfg.projects.len(),
            cfg.profiles.len()
        );
        Ok(true)
    } else {
        eprintln!("Validation failed with {} error(s):", errors.len());
        for err in &errors {
            eprintln!("  - {err}");
        }
        if errors.iter().any(|e| e.starts_with("secrets.")) {
            eprintln!("Next: fix secrets.json/fleet.json, then run: fleet secrets validate");
        } else {
            eprintln!("Next: fix fleet.json, then run: fleet validate");
        }
        Ok(false)
    }
}

fn cmd_projects_pull(
    name: Option<String>,
    cwd: Option<PathBuf>,
    dry_run: bool,
    agents_dir: PathBuf,
) -> Result<()> {
    let cfg = FleetConfig::load(agents_dir.join("fleet.json"))
        .with_context(|| format!("load {}/fleet.json", agents_dir.display()))?;
    let (local_name, host) = cfg.resolve_local_host("", &agents_dir)?;

    let mut targets: Vec<(String, PathBuf)> = Vec::new();
    if let Some(proj_name) = name {
        let proj = cfg
            .projects
            .get(&proj_name)
            .ok_or_else(|| anyhow!("unknown project '{proj_name}' in fleet.json"))?;
        let dest = PathBuf::from(expected_project_dest(&proj_name, proj, &host));
        targets.push((proj_name, dest));
    } else if let Some(dir) = cwd {
        let canon = std::fs::canonicalize(&dir).unwrap_or(dir.clone());
        let order: Vec<&str> = if !cfg.project_order.is_empty() {
            cfg.project_order.iter().map(String::as_str).collect()
        } else {
            cfg.projects.keys().map(String::as_str).collect()
        };
        for pname in order {
            let Some(proj) = cfg.projects.get(pname) else {
                continue;
            };
            if !cfg.project_hosts(proj).iter().any(|h| h == &local_name) {
                continue;
            }
            let dest = PathBuf::from(expected_project_dest(pname, proj, &host));
            let dest_canon = std::fs::canonicalize(&dest).unwrap_or(dest.clone());
            if dest_canon == canon {
                targets.push((pname.to_string(), dest));
                break;
            }
        }
        if targets.is_empty() {
            let label = dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("cwd")
                .to_string();
            targets.push((label, dir));
        }
    } else {
        let order: Vec<&str> = if !cfg.project_order.is_empty() {
            cfg.project_order.iter().map(String::as_str).collect()
        } else {
            cfg.projects.keys().map(String::as_str).collect()
        };
        for pname in order {
            let Some(proj) = cfg.projects.get(pname) else {
                continue;
            };
            if !cfg.project_hosts(proj).iter().any(|h| h == &local_name) {
                continue;
            }
            let dest = PathBuf::from(expected_project_dest(pname, proj, &host));
            targets.push((pname.to_string(), dest));
        }
    }

    for (pname, dest) in targets {
        let outcome = pull_repo_ff_only(&dest, dry_run);
        let status = match outcome {
            PullOutcome::Updated { before, after } => format!("updated {before} -> {after}"),
            PullOutcome::UpToDate => {
                if dry_run {
                    "ok (dry-run)".to_string()
                } else {
                    "up-to-date".to_string()
                }
            }
            PullOutcome::Dirty => "skipped (dirty)".to_string(),
            PullOutcome::NonDefaultBranch(b) => format!("skipped (branch {b})"),
            PullOutcome::Detached => "skipped (detached HEAD)".to_string(),
            PullOutcome::Missing => "missing".to_string(),
            PullOutcome::Diverged(msg) => format!("diverged: {msg}"),
        };
        println!("{pname:<24} {status}");
    }

    Ok(())
}

fn cmd_install_git_shim() -> Result<()> {
    let bin_dir = Paths::default().local_bin_dir;
    let status = install_git_shim(&bin_dir)?;
    let shim_path = bin_dir.join("git");
    let verb = match status {
        ShimStatus::Installed => "Installed",
        ShimStatus::Updated => "Updated",
        ShimStatus::Unchanged => "Unchanged",
    };
    println!("{verb} git shim at {}", shim_path.display());
    Ok(())
}

fn collect_skill_files(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .with_context(|| format!("read directory {}", dir.display()))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("read entry in {}", dir.display()))?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(name_str.as_ref(), ".git" | "node_modules" | ".DS_Store") {
            continue;
        }
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("stat {}", path.display()))?;
        if file_type.is_dir() {
            collect_skill_files(root, &path, out)?;
        } else if file_type.is_file() {
            let rel = path
                .strip_prefix(root)
                .with_context(|| format!("strip prefix {} from {}", root.display(), path.display()))?
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, path));
        }
    }
    Ok(())
}

fn collect_desired_files(agents_dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut files = Vec::new();
    for top in ["fleet.json", "SYSTEM.md", "secrets.json", "mcp.json"] {
        let path = agents_dir.join(top);
        if path.is_file() {
            files.push((top.to_string(), path));
        }
    }
    for sub in ["skills", "icons", "ui/src/icons"] {
        let dir = agents_dir.join(sub);
        if dir.is_dir() {
            collect_skill_files(agents_dir, &dir, &mut files)?;
        }
    }
    Ok(files)
}

fn local_host_in_filter(
    agents_dir: &Path,
    as_host: Option<&str>,
    host_filter: Option<&str>,
) -> bool {
    let filter = host_filter.unwrap_or("").trim();
    if filter.is_empty() {
        return true;
    }
    let Ok(cfg) = FleetConfig::load(agents_dir.join("fleet.json")) else {
        return false;
    };
    let Ok((local_name, _)) = cfg.resolve_local_host(as_host.unwrap_or(""), agents_dir) else {
        return false;
    };
    filter.split(',').any(|part| part.trim() == local_name)
}

async fn cmd_refresh(
    local: bool,
    host_filter: Option<String>,
    data_dir: PathBuf,
    agents_dir: PathBuf,
) -> Result<bool> {
    if local {
        let sock = ipc::socket_path(&data_dir);
        if !sock.exists() {
            bail!(
                "fleet daemon is not running (socket {} not found); start it with `fleet daemon` or `fleet service install`",
                sock.display()
            );
        }
        return match ipc::send_request(&data_dir, &IpcRequest::Refresh).await {
            Ok(IpcResponse::Ok { message }) => {
                println!("{message}");
                Ok(true)
            }
            Ok(IpcResponse::Error { message }) => bail!("{message}"),
            Ok(other) => bail!("unexpected IPC response: {other:?}"),
            Err(err) => bail!(
                "failed to contact fleet daemon at {}: {err:#}; ensure `fleet daemon` is running",
                sock.display()
            ),
        };
    }

    let cfg = FleetConfig::load(agents_dir.join("fleet.json"))
        .with_context(|| format!("load {}/fleet.json", agents_dir.display()))?;
    let filter = host_filter.as_deref().unwrap_or("");
    let selected = cfg
        .select_hosts(filter)
        .with_context(|| format!("select hosts for filter '{filter}'"))?;
    let local_name = cfg
        .resolve_local_host("", &agents_dir)
        .map(|(n, _)| n)
        .unwrap_or_default();

    let mut all_ok = true;
    let mut remote_targets: Vec<(String, String)> = Vec::new();
    let mut refresh_local = false;

    for h in &selected {
        if h.name == local_name {
            refresh_local = true;
        } else if let Some(ssh) = h.ssh.as_deref().filter(|s| !s.is_empty()) {
            remote_targets.push((h.name.clone(), ssh.to_string()));
        }
    }

    if refresh_local {
        match ipc::send_request(&data_dir, &IpcRequest::Refresh).await {
            Ok(IpcResponse::Ok { message }) => {
                println!("=== {local_name} [OK] ===\n  {message}");
            }
            Ok(IpcResponse::Error { message }) => {
                all_ok = false;
                println!("=== {local_name} [ERR] ===\n  {message}");
            }
            Ok(other) => {
                all_ok = false;
                println!("=== {local_name} [ERR] ===\n  unexpected IPC response: {other:?}");
            }
            Err(err) => {
                all_ok = false;
                println!("=== {local_name} [ERR] ===\n  {err:#}");
            }
        }
    }

    let remote_results: Vec<(String, bool, String)> = std::thread::scope(|s| {
        let handles: Vec<_> = remote_targets
            .iter()
            .map(|(name, ssh)| {
                let name = name.clone();
                let ssh = ssh.clone();
                s.spawn(move || {
                    let out = Command::new("ssh")
                        .args(SSH_DEFAULT_OPTS)
                        .arg(&ssh)
                        .arg("~/.local/bin/fleet refresh --local")
                        .output();
                    match out {
                        Ok(o) => {
                            let mut combined = String::from_utf8_lossy(&o.stdout).into_owned();
                            let err = String::from_utf8_lossy(&o.stderr);
                            if !err.trim().is_empty() {
                                if !combined.is_empty() && !combined.ends_with('\n') {
                                    combined.push('\n');
                                }
                                combined.push_str(err.trim_end());
                            }
                            (name, o.status.success(), combined.trim().to_string())
                        }
                        Err(err) => (name, false, format!("ssh spawn failed: {err}")),
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| ("unknown".to_string(), false, "thread panicked".to_string()))
            })
            .collect()
    });

    for (name, ok, output) in remote_results {
        let status = if ok {
            "OK"
        } else {
            all_ok = false;
            "ERR"
        };
        println!("=== {name} [{status}] ===");
        if !output.is_empty() {
            println!("  {output}");
        }
    }

    Ok(all_ok)
}

async fn cmd_publish_desired(data_dir: PathBuf, agents_dir: PathBuf) -> Result<()> {
    let sock = ipc::socket_path(&data_dir);
    if !sock.exists() {
        bail!(
            "fleet daemon is not running (socket {} not found); start it with `fleet daemon` or `fleet service install`",
            sock.display()
        );
    }

    let files = collect_desired_files(&agents_dir)?;
    let mut published = 0usize;
    for (rel_path, path) in files {
        let bytes = std::fs::read(&path)
            .with_context(|| format!("read desired file {}", path.display()))?;
        let req = IpcRequest::PublishDesired {
            rel_path: rel_path.clone(),
            bytes,
        };
        match ipc::send_request(&data_dir, &req).await {
            Ok(IpcResponse::Ok { .. }) => {
                published += 1;
            }
            Ok(IpcResponse::Error { message }) => {
                bail!("daemon failed to publish {rel_path}: {message}");
            }
            Ok(other) => {
                bail!("unexpected IPC response while publishing {rel_path}: {other:?}");
            }
            Err(err) => {
                bail!(
                    "failed to contact fleet daemon at {} while publishing {rel_path}: {err:#}; ensure `fleet daemon` is running",
                    sock.display()
                );
            }
        }
    }

    println!("Published {published} desired files to fleet mesh");
    Ok(())
}

fn cmd_service(action: ServiceAction, agents_dir: PathBuf) -> Result<()> {
    match action {
        ServiceAction::Install { data_dir, host } => {
            let data_dir = resolve_data_dir(data_dir);
            install_service(&data_dir, &agents_dir, host.as_deref())?;
            println!("Installed and started fleet daemon service");
            Ok(())
        }
        ServiceAction::Uninstall => {
            uninstall_service()?;
            println!("Uninstalled fleet daemon service");
            Ok(())
        }
        ServiceAction::Status => {
            let status = service_status()?;
            println!("{status}");
            Ok(())
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    if let Commands::Guide { topic } = cli.command {
        return match render_guide(topic.as_deref()) {
            Ok(text) => {
                print!("{text}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err:#}");
                ExitCode::FAILURE
            }
        };
    }
    let agents_dir = resolve_agents_dir(cli.agents_dir);

    let res: Result<bool> = match cli.command {
        Commands::Daemon {
            data_dir,
            host,
            local,
        } => run_daemon(resolve_data_dir(data_dir), agents_dir, host, local)
            .await
            .map(|()| true),
        Commands::Init { data_dir, local } => {
            cmd_init(resolve_data_dir(data_dir), local).await.map(|()| true)
        }
        Commands::Join {
            ticket,
            data_dir,
            local,
        } => cmd_join(ticket, resolve_data_dir(data_dir), local)
            .await
            .map(|()| true),
        Commands::Invite { data_dir } => cmd_invite(resolve_data_dir(data_dir)).await.map(|()| true),
        Commands::EmitPush {
            cwd,
            repo,
            branch,
            sha,
            data_dir,
        } => cmd_emit_push(
            cwd,
            repo,
            branch,
            sha,
            resolve_data_dir(data_dir),
            agents_dir,
        )
        .await
        .map(|()| true),
        Commands::Status {
            json,
            refresh,
            data_dir,
        } => cmd_status(json, refresh, resolve_data_dir(data_dir), agents_dir)
            .await
            .map(|()| true),
        Commands::Doctor { refresh, data_dir } => {
            cmd_doctor(refresh, resolve_data_dir(data_dir), agents_dir).await
        }
        Commands::Refresh {
            local,
            host,
            data_dir,
        } => cmd_refresh(local, host, resolve_data_dir(data_dir), agents_dir).await,
        Commands::Validate => cmd_validate(agents_dir),
        Commands::Projects { action } => match action {
            ProjectsAction::Status { host } => {
                let cfg = FleetConfig::load(agents_dir.join("fleet.json"))
                    .with_context(|| format!("load {}/fleet.json", agents_dir.display()));
                match cfg.and_then(|c| {
                    run_projects(&c, &agents_dir, "status", host.as_deref().unwrap_or(""), false)
                }) {
                    Ok((headers, rows)) => {
                        let header_refs: Vec<&str> = headers.iter().map(String::as_str).collect();
                        print_table_auto(&header_refs, &rows);
                        Ok(true)
                    }
                    Err(err) => Err(err),
                }
            }
            ProjectsAction::Sync { host, dry_run } => {
                let cfg = FleetConfig::load(agents_dir.join("fleet.json"))
                    .with_context(|| format!("load {}/fleet.json", agents_dir.display()));
                match cfg.and_then(|c| {
                    run_projects(&c, &agents_dir, "sync", host.as_deref().unwrap_or(""), dry_run)
                }) {
                    Ok(_) => Ok(true),
                    Err(err) => Err(err),
                }
            }
            ProjectsAction::Pull {
                name,
                cwd,
                dry_run,
            } => cmd_projects_pull(name, cwd, dry_run, agents_dir).map(|()| true),
        },
        Commands::InstallGitShim => cmd_install_git_shim().map(|()| true),
        Commands::PublishDesired { data_dir } => {
            cmd_publish_desired(resolve_data_dir(data_dir), agents_dir)
                .await
                .map(|()| true)
        }
        Commands::Service { action } => cmd_service(action, agents_dir).map(|()| true),
        Commands::Ui {
            host,
            port,
            as_host,
        } => fleet_ui::serve(host, port, as_host, Some(agents_dir))
            .await
            .map(|()| true),
        Commands::Sync {
            local,
            as_host,
            host,
        } => {
            let ok = run_sync(&agents_dir, local, as_host.as_deref(), host.as_deref());
            if ok.is_ok() && (local || local_host_in_filter(&agents_dir, as_host.as_deref(), host.as_deref())) {
                let _ = ipc::try_refresh(&resolve_data_dir(None)).await;
            }
            ok
        }
        Commands::Secrets { action } => match action {
            SecretsAction::Validate => secrets::run_validate(&agents_dir),
            SecretsAction::Status { host } => {
                match secrets::run_status(&agents_dir, host.as_deref()) {
                    Ok((ok, rows)) => {
                        if !rows.is_empty() {
                            println!();
                            print_table(&["VAULT", "ITEM", "SOURCE", "FIELDS", "STATUS"], &rows);
                        }
                        Ok(ok)
                    }
                    Err(err) => Err(err),
                }
            }
            SecretsAction::Sync {
                dry_run,
                vault,
                item,
            } => match secrets::run_sync(
                &agents_dir,
                dry_run,
                vault.as_deref(),
                item.as_deref(),
            ) {
                Ok((ok, rows)) => {
                    if !rows.is_empty() {
                        print_table(&["VAULT", "ITEM", "KEYS", "SOURCE", "ACTION"], &rows);
                    }
                    Ok(ok)
                }
                Err(err) => Err(err),
            },
            SecretsAction::Hydrate { target, dir } => {
                secrets::run_hydrate(&agents_dir, &target, dir.as_deref())
            }
            SecretsAction::Run { item, cmd } => match secrets::run_exec(&agents_dir, &item, &cmd) {
                Ok(0) => Ok(true),
                Ok(code) => std::process::exit(code),
                Err(err) => Err(err),
            },
            SecretsAction::Backup {
                dry_run,
                vault,
                item,
                force,
                json,
            } => match secrets::run_backup(
                &agents_dir,
                dry_run,
                vault.as_deref(),
                item.as_deref(),
                force,
                None,
            ) {
                Ok(rep) => {
                    if json {
                        match serde_json::to_string_pretty(&rep) {
                            Ok(s) => println!("{s}"),
                            Err(e) => {
                                eprintln!("error: {e}");
                                return ExitCode::FAILURE;
                            }
                        }
                    } else if stdout_is_tty() {
                        let rows: Vec<Vec<String>> = rep
                            .items
                            .iter()
                            .map(|it| {
                                vec![
                                    it.vault.clone(),
                                    it.op_vault.clone(),
                                    it.item.clone(),
                                    it.action.clone(),
                                    it.reason.clone().unwrap_or_else(|| "-".to_string()),
                                ]
                            })
                            .collect();
                        if !rows.is_empty() {
                            print_table(&["VAULT", "OP_VAULT", "ITEM", "ACTION", "REASON"], &rows);
                        }
                        let prefix = if rep.dry_run { "dry-run: " } else { "" };
                        println!(
                            "{prefix}backed_up={} unchanged={} skipped={} errors={}",
                            rep.backed_up, rep.unchanged, rep.skipped, rep.errors
                        );
                        if rep.dry_run {
                            println!("Next: fleet secrets backup");
                        } else if rep.errors > 0 {
                            println!("Next: fleet secrets validate");
                        }
                    } else {
                        for it in &rep.items {
                            let reason = it
                                .reason
                                .as_deref()
                                .map(|r| format!(" reason=\"{r}\""))
                                .unwrap_or_default();
                            println!(
                                "{} item={} op_vault={} action={}{reason}",
                                it.vault, it.item, it.op_vault, it.action
                            );
                        }
                        let status = if rep.ok { "ok" } else { "err" };
                        let next = if rep.dry_run {
                            "fleet secrets backup"
                        } else if rep.errors > 0 {
                            "fleet secrets validate"
                        } else {
                            "fleet doctor"
                        };
                        println!(
                            "{status} dry_run={} backed_up={} unchanged={} skipped={} errors={} next={next}",
                            rep.dry_run, rep.backed_up, rep.unchanged, rep.skipped, rep.errors
                        );
                    }
                    Ok(rep.ok)
                }
                Err(err) => Err(err),
            },
            SecretsAction::Push {
                vault,
                item,
                file,
                no_backup,
            } => secrets::run_push(&agents_dir, &vault, &item, file.as_deref(), no_backup),
        },
        Commands::Accounts { host } => FleetConfig::load(agents_dir.join("fleet.json"))
            .with_context(|| format!("load {}/fleet.json", agents_dir.display()))
            .and_then(|cfg| run_accounts(&cfg, host.as_deref().unwrap_or("")))
            .map(|(headers, rows)| {
                let header_refs: Vec<&str> = headers.iter().map(String::as_str).collect();
                print_table_auto(&header_refs, &rows);
                true
            }),
        Commands::Upgrade {
            host,
            only,
            latest,
            dry_run,
        } => {
            let res = FleetConfig::load(agents_dir.join("fleet.json"))
                .with_context(|| format!("load {}/fleet.json", agents_dir.display()))
                .and_then(|cfg| {
                    run_upgrade(
                        &cfg,
                        &agents_dir,
                        host.as_deref().unwrap_or(""),
                        only.as_deref().unwrap_or(""),
                        latest,
                        dry_run,
                    )
                });
            if res.is_ok() && !dry_run && local_host_in_filter(&agents_dir, None, host.as_deref()) {
                let _ = ipc::try_refresh(&resolve_data_dir(None)).await;
            }
            res
        }
        Commands::Uninstall {
            tools,
            only,
            host,
            dry_run,
            purge,
        } => FleetConfig::load(agents_dir.join("fleet.json"))
            .with_context(|| format!("load {}/fleet.json", agents_dir.display()))
            .and_then(|cfg| {
                run_uninstall(
                    &cfg,
                    &agents_dir,
                    host.as_deref().unwrap_or(""),
                    &tools,
                    only.as_deref().unwrap_or(""),
                    dry_run,
                    purge,
                )
            }),
        Commands::Guide { .. } => unreachable!("handled before agents_dir resolution"),
    };

    match res {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            let msg = format!("{err:#}");
            eprintln!("error: {msg}");
            if let Some(hint) = error_hint(&msg) {
                eprintln!("{hint}");
            }
            ExitCode::FAILURE
        }
    }
}
