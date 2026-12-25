use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use fleet_core::{
    FleetConfig, Host, ObservedHost, ObservedProject, RepoSignal, expected_project_dest,
    normalize_repo,
};
use fleet_mesh::{FleetDocMeta, KeyCategory, MeshEvent, MeshNode};
use fleet_reconcile::{
    ExpectedProject, LocalProbeResult, PullOutcome, probe_local_host, pull_repo_ff_only,
    reconcile_local_config, reconcile_paseo_plugins,
};
use tokio::net::UnixListener;
use tracing::{debug, info, trace, warn};

use crate::ipc::{self, IpcRequest, IpcResponse};

/// Current Unix timestamp in milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Build the list of expected local projects for a given host from `fleet.json`.
pub fn expected_projects_for_host(cfg: &FleetConfig, host: &Host) -> Vec<ExpectedProject> {
    let order: Vec<&str> = if !cfg.project_order.is_empty() {
        cfg.project_order.iter().map(String::as_str).collect()
    } else {
        cfg.projects.keys().map(String::as_str).collect()
    };

    let mut out = Vec::new();
    for pname in order {
        let Some(proj) = cfg.projects.get(pname) else {
            continue;
        };
        if !cfg.project_hosts(proj).iter().any(|h| h == &host.name) {
            continue;
        }
        let dest = expected_project_dest(pname, proj, host);
        let expected_origin = if proj.repo.is_empty() {
            None
        } else {
            Some(proj.repo.clone())
        };
        out.push(ExpectedProject {
            name: pname.to_string(),
            path: PathBuf::from(dest),
            expected_origin,
        });
    }
    out
}

/// Convert a [`LocalProbeResult`] into a mesh-publishable [`ObservedHost`].
pub fn probe_to_observed_host(probe: LocalProbeResult, updated_at_ms: i64) -> ObservedHost {
    let mut versions = BTreeMap::new();
    for (k, v) in probe.versions {
        if let Some(ver) = v {
            versions.insert(k, ver);
        }
    }

    let mut services = probe.services;
    let db_status = if !probe.deadbolt.installed {
        "-".to_string()
    } else if probe.deadbolt.unlocked {
        if probe.deadbolt.vaults.is_empty() {
            "open".to_string()
        } else {
            format!("open({}v)", probe.deadbolt.vaults.len())
        }
    } else if probe.deadbolt.vaults.is_empty() {
        "locked".to_string()
    } else {
        format!("locked({}v)", probe.deadbolt.vaults.len())
    };
    services.insert("deadbolt".to_string(), db_status);

    let projects = probe
        .projects
        .into_iter()
        .map(|p| ObservedProject {
            name: p.name,
            dest: p.path.to_string_lossy().into_owned(),
            is_git: p.is_git,
            origin: p.origin.unwrap_or_default(),
            branch: p.branch.unwrap_or_default(),
            dirty: p.dirty,
            head_sha: p.head_sha.unwrap_or_default(),
        })
        .collect();

    let mcp = if probe.mcp.servers.is_empty() {
        None
    } else {
        Some(fleet_core::McpStatus {
            servers: probe
                .mcp
                .servers
                .into_iter()
                .map(|(k, v)| {
                    (
                        k,
                        fleet_core::McpServerStatus {
                            transport: v.transport,
                            bin_ok: v.bin_ok,
                            harnesses: v.harnesses,
                        },
                    )
                })
                .collect(),
        })
    };

    let tools = probe
        .tools
        .into_iter()
        .map(|(k, v)| {
            (
                k,
                fleet_core::ToolProbeStatus {
                    status: v.status,
                    detail: v.detail,
                },
            )
        })
        .collect();

    let shell = Some(fleet_core::DoctorShellState {
        default: probe.shell.default,
        version: probe.shell.version,
        theme: probe.shell.theme,
        plugins: probe.shell.plugins,
    });

    ObservedHost {
        host: probe.host_name,
        os: Some(probe.os),
        agents_rev: probe.agents_rev,
        shell,
        versions,
        auth: probe.auth,
        services,
        mcp,
        tools,
        plugins: Vec::new(),
        projects,
        drift: probe.drift,
        updated_at_ms,
    }
}

/// Probe the local host off the async runtime and return an [`ObservedHost`].
pub async fn probe_observed_local(agents_dir: &Path, local_host: &str) -> Result<ObservedHost> {
    let expected = match FleetConfig::load(agents_dir.join("fleet.json")) {
        Ok(cfg) => cfg
            .hosts
            .get(local_host)
            .map(|h| expected_projects_for_host(&cfg, h))
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    };

    let agents_dir_owned = agents_dir.to_path_buf();
    let host_owned = local_host.to_string();
    let probe = tokio::task::spawn_blocking(move || {
        probe_local_host(&agents_dir_owned, &host_owned, &expected)
    })
    .await
    .context("local host probe task panicked")?;

    Ok(probe_to_observed_host(probe, now_ms()))
}

/// Probe the local host and publish `observed/<local_host>` into the mesh doc.
pub async fn probe_and_publish(
    node: &MeshNode,
    agents_dir: &Path,
    local_host: &str,
) -> Result<ObservedHost> {
    let obs = probe_observed_local(agents_dir, local_host).await?;
    let bytes = serde_json::to_vec(&obs).context("serialize ObservedHost")?;
    node.publish_observed(local_host, bytes).await?;
    Ok(obs)
}

/// Validate that a `desired/<rel_path>` relative path cannot escape `agents_dir`.
pub fn validate_desired_rel_path(rel_path: &str) -> Result<PathBuf> {
    if rel_path.is_empty() || rel_path.contains('\\') {
        bail!("invalid desired relative path: {rel_path:?}");
    }
    let path = Path::new(rel_path);
    if path.is_absolute() {
        bail!("desired path must be relative: {rel_path:?}");
    }
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("path traversal rejected in desired path: {rel_path:?}");
            }
        }
    }
    if clean.as_os_str().is_empty() {
        bail!("empty desired relative path: {rel_path:?}");
    }
    Ok(clean)
}

fn write_file_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create parent dir {}", parent.display()))?;
    }
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp = target.with_file_name(format!(".{file_name}.fleet.tmp"));
    fs::write(&tmp, bytes).with_context(|| format!("write temp file {}", tmp.display()))?;
    fs::rename(&tmp, target)
        .with_context(|| format!("atomically rename {} -> {}", tmp.display(), target.display()))?;
    Ok(())
}

fn normalize_repo_or_lower(raw: &str) -> String {
    let norm = normalize_repo(raw);
    if !norm.is_empty() {
        norm
    } else {
        raw.trim().trim_end_matches(".git").to_ascii_lowercase()
    }
}

fn resolve_home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn update_pi_kit_package(home_dir: &Path, package_spec: &str) {
    const TIMEOUT: Duration = Duration::from_secs(30);
    let current_path = std::env::var("PATH").unwrap_or_default();
    let extra_path = format!(
        "{}/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
        home_dir.display()
    );
    let path_env = if current_path.is_empty() {
        extra_path
    } else {
        format!("{extra_path}:{current_path}")
    };

    let mut child = match Command::new("pi")
        .args(["update", package_spec])
        .env("PATH", path_env)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            debug!("pi not found on PATH; skipping pi-kit package update");
            return;
        }
        Err(err) => {
            warn!(error = %err, package = %package_spec, "failed to spawn pi update for pi-kit");
            return;
        }
    };

    let deadline = Instant::now() + TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_status)) => match child.wait_with_output() {
                Ok(out) => {
                    if out.status.success() {
                        info!(
                            package = %package_spec,
                            stdout = %String::from_utf8_lossy(&out.stdout).trim(),
                            "updated pi-kit package"
                        );
                    } else {
                        warn!(
                            package = %package_spec,
                            status = %out.status,
                            stderr = %String::from_utf8_lossy(&out.stderr).trim(),
                            "pi update failed"
                        );
                    }
                }
                Err(err) => {
                    warn!(error = %err, package = %package_spec, "failed to collect pi update output");
                }
            },
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    warn!(package = %package_spec, "pi update timed out after 30s");
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Err(err) => {
                warn!(error = %err, package = %package_spec, "failed waiting on pi update process");
            }
        }
        return;
    }
}

fn paseo_plugin_kit_repo(cfg: &FleetConfig) -> Option<String> {
    let project_name = cfg
        .harness
        .get("paseo")
        .and_then(|v| v.get("pluginKit"))
        .and_then(|v| v.get("project"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())?;
    let proj = cfg.projects.get(project_name)?;
    let repo = normalize_repo_or_lower(&proj.repo);
    if repo.is_empty() { None } else { Some(repo) }
}

fn pi_package_spec_matches_repo(spec: &str, target_repo: &str) -> bool {
    let trimmed = spec.trim();
    let without_scheme = trimmed.strip_prefix("git:").unwrap_or(trimmed);
    let norm = normalize_repo_or_lower(without_scheme);
    !norm.is_empty() && norm == target_repo
}

fn resolve_pi_kit_package(cfg: &FleetConfig, target_repo: &str) -> Option<String> {
    let pi_cfg = cfg.harness.get("pi")?;
    let settings_packages = pi_cfg
        .get("settings")
        .and_then(|v| v.get("packages"))
        .and_then(|v| v.as_array());

    if let Some(kit) = pi_cfg.get("piKit").and_then(|v| v.as_object()) {
        let explicit_spec = kit
            .get("source")
            .or_else(|| kit.get("package"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if let Some(project_name) = kit
            .get("project")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            && let Some(proj) = cfg.projects.get(project_name)
        {
            let proj_repo = normalize_repo_or_lower(&proj.repo);
            if !proj_repo.is_empty() && proj_repo == target_repo {
                if let Some(spec) = explicit_spec {
                    return Some(spec.to_string());
                }
                if let Some(packages) = settings_packages
                    && let Some(matched) = packages
                        .iter()
                        .filter_map(|v| v.as_str())
                        .find(|s| pi_package_spec_matches_repo(s, target_repo))
                {
                    return Some(matched.to_string());
                }
                return Some(format!("git:github.com/{target_repo}"));
            }
        }

        if let Some(spec) = explicit_spec
            && pi_package_spec_matches_repo(spec, target_repo)
        {
            return Some(spec.to_string());
        }
    }

    if let Some(packages) = settings_packages
        && let Some(matched) = packages
            .iter()
            .filter_map(|v| v.as_str())
            .find(|s| pi_package_spec_matches_repo(s, target_repo))
    {
        return Some(matched.to_string());
    }

    None
}

fn extract_paseo_plugin_kit(cfg: &FleetConfig) -> (String, Vec<String>) {
    let mut plugins_dir = "plugins".to_string();
    let mut plugins = Vec::new();
    if let Some(kit) = cfg
        .harness
        .get("paseo")
        .and_then(|v| v.get("pluginKit"))
        .and_then(|v| v.as_object())
    {
        if let Some(dir) = kit.get("pluginsDir").and_then(|v| v.as_str())
            && !dir.is_empty()
        {
            plugins_dir = dir.to_string();
        }
        if let Some(arr) = kit.get("plugins").and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(s) = item.as_str()
                    && !s.is_empty()
                {
                    plugins.push(s.to_string());
                }
            }
        }
    }
    (plugins_dir, plugins)
}

/// Handle a single live [`MeshEvent`] for `local_host`.
pub async fn handle_mesh_event(
    node: &MeshNode,
    event: MeshEvent,
    agents_dir: &Path,
    local_host: &str,
) -> Result<()> {
    let MeshEvent::EntryUpdated { key, category, .. } = event;
    match category {
        KeyCategory::RepoSignal { repo } => {
            let target_repo = normalize_repo_or_lower(&repo);
            let signal = node
                .get_bytes(&key)
                .await?
                .and_then(|b| serde_json::from_slice::<RepoSignal>(&b).ok());

            if let Some(ref sig) = signal {
                info!(
                    repo = %target_repo,
                    branch = %sig.branch,
                    sha = %sig.sha,
                    pushed_by = %sig.pushed_by,
                    "received repo signal"
                );
            } else {
                info!(repo = %target_repo, "received repo signal");
            }

            let cfg = FleetConfig::load(agents_dir.join("fleet.json"))
                .with_context(|| format!("load {}/fleet.json", agents_dir.display()))?;
            let paseo_kit_repo = paseo_plugin_kit_repo(&cfg);
            let mut matched_any = false;
            if let Some(host) = cfg.hosts.get(local_host) {
                for (pname, proj) in &cfg.projects {
                    let proj_repo = normalize_repo_or_lower(&proj.repo);
                    if proj_repo.is_empty() || proj_repo != target_repo {
                        continue;
                    }
                    if !cfg.project_hosts(proj).iter().any(|h| h == local_host) {
                        continue;
                    }
                    matched_any = true;
                    let dest = PathBuf::from(expected_project_dest(pname, proj, host));
                    let dest_for_pull = dest.clone();
                    let outcome = tokio::task::spawn_blocking(move || {
                        pull_repo_ff_only(&dest_for_pull, false)
                    })
                    .await
                    .context("git pull task panicked")?;

                    info!(project = %pname, dest = %dest.display(), ?outcome, "reconciled repo");

                    if paseo_kit_repo.as_deref() == Some(target_repo.as_str())
                        && matches!(outcome, PullOutcome::Updated { .. })
                    {
                        let (plugins_dir, plugins) = extract_paseo_plugin_kit(&cfg);
                        let kit_path = dest.clone();
                        let summary = tokio::task::spawn_blocking(move || {
                            reconcile_paseo_plugins(&kit_path, &plugins_dir, &plugins, true)
                        })
                        .await
                        .context("paseo plugin reconcile task panicked")?;
                        info!(?summary, "reconciled paseo plugins after pluginKit update");
                    }
                }
            } else {
                warn!(host = %local_host, "local host not found in fleet.json");
            }

            if let Some(package_spec) = resolve_pi_kit_package(&cfg, &target_repo) {
                let home_dir = resolve_home_dir();
                if let Err(err) = tokio::task::spawn_blocking(move || {
                    update_pi_kit_package(&home_dir, &package_spec)
                })
                .await
                {
                    warn!(error = %err, "pi-kit package update task panicked");
                }
            }

            if matched_any
                && let Err(err) = probe_and_publish(node, agents_dir, local_host).await
            {
                warn!(error = %err, "failed to republish observed state after repo pull");
            }
        }
        KeyCategory::Desired { rel_path } => {
            let safe_rel = validate_desired_rel_path(&rel_path)?;
            let Some(bytes) = node.get_bytes(&key).await? else {
                warn!(key = %key, "desired key disappeared before read");
                return Ok(());
            };
            let target = agents_dir.join(&safe_rel);
            let target_for_write = target.clone();
            tokio::task::spawn_blocking(move || write_file_atomic(&target_for_write, &bytes))
                .await
                .context("desired write task panicked")??;
            info!(path = %target.display(), "applied desired file from mesh");

            let agents_dir_owned = agents_dir.to_path_buf();
            let home_dir = resolve_home_dir();
            let host_owned = local_host.to_string();
            let rel_for_log = rel_path.clone();
            match tokio::task::spawn_blocking(move || {
                let cfg = FleetConfig::load(agents_dir_owned.join("fleet.json"))
                    .with_context(|| format!("load {}/fleet.json", agents_dir_owned.display()))?;
                reconcile_local_config(&agents_dir_owned, &home_dir, &cfg.raw, &host_owned)
            })
            .await
            {
                Ok(Ok(report)) => {
                    for warning in &report.warnings {
                        warn!(rel_path = %rel_for_log, warning = %warning, "local config reconcile warning");
                    }
                    info!(
                        rel_path = %rel_for_log,
                        instructions_ok = report.instructions_ok,
                        skills_linked = report.skills_linked,
                        profiles_synced = report.profiles_synced,
                        mcp_synced = report.mcp_synced,
                        hooks_synced = report.hooks_synced,
                        "reconciled local config after desired update"
                    );
                }
                Ok(Err(err)) => {
                    warn!(rel_path = %rel_for_log, error = %err, "failed to reconcile local config after desired update");
                }
                Err(err) => {
                    warn!(rel_path = %rel_for_log, error = %err, "local config reconcile task panicked");
                }
            }

            if let Err(err) = probe_and_publish(node, agents_dir, local_host).await {
                warn!(error = %err, "failed to republish observed state after desired update");
            }
        }
        KeyCategory::Observed { host } => {
            debug!(host = %host, "observed host snapshot updated");
        }
        KeyCategory::Other => {
            trace!(key = %key, "ignoring unrecognized doc key");
        }
    }
    Ok(())
}

async fn handle_ipc_request(
    req: IpcRequest,
    node: &MeshNode,
    agents_dir: &Path,
    local_host: &str,
) -> IpcResponse {
    match req {
        IpcRequest::Ping => IpcResponse::Pong {
            node_id: node.node_id().to_string(),
            host: local_host.to_string(),
        },
        IpcRequest::Status => match node.list_observed().await {
            Ok(raw_map) => {
                let mut observed = BTreeMap::new();
                for (host, bytes) in raw_map {
                    match serde_json::from_slice::<ObservedHost>(&bytes) {
                        Ok(obs) => {
                            observed.insert(host, obs);
                        }
                        Err(err) => {
                            warn!(host = %host, error = %err, "skipping malformed observed snapshot");
                        }
                    }
                }
                IpcResponse::Status {
                    local_host: local_host.to_string(),
                    node_id: node.node_id().to_string(),
                    observed,
                }
            }
            Err(err) => IpcResponse::Error {
                message: format!("failed to list observed snapshots: {err}"),
            },
        },
        IpcRequest::Invite => match node.invite_ticket().await {
            Ok(ticket) => IpcResponse::Invite { ticket },
            Err(_) => match FleetDocMeta::load(node.data_dir()) {
                Ok(Some(meta)) => match meta.ticket {
                    Some(ticket) => IpcResponse::Invite { ticket },
                    None => IpcResponse::Error {
                        message: "no invite ticket available".to_string(),
                    },
                },
                Ok(None) => IpcResponse::Error {
                    message: "fleet doc metadata not found".to_string(),
                },
                Err(err) => IpcResponse::Error {
                    message: format!("failed to load fleet doc metadata: {err}"),
                },
            },
        },
        IpcRequest::EmitPush {
            repo,
            branch,
            sha,
            pushed_by,
        } => {
            let norm_repo = normalize_repo_or_lower(&repo);
            if norm_repo.is_empty() {
                return IpcResponse::Error {
                    message: "repo cannot be empty".to_string(),
                };
            }
            let sig = RepoSignal {
                repo: norm_repo.clone(),
                branch,
                sha,
                pushed_by,
                ts_ms: now_ms(),
            };
            match serde_json::to_vec(&sig) {
                Ok(bytes) => match node.publish_repo_signal(&norm_repo, bytes).await {
                    Ok(()) => IpcResponse::Ok {
                        message: format!("emitted push signal for {norm_repo}"),
                    },
                    Err(err) => IpcResponse::Error {
                        message: format!("failed to publish repo signal: {err}"),
                    },
                },
                Err(err) => IpcResponse::Error {
                    message: format!("failed to serialize repo signal: {err}"),
                },
            }
        }
        IpcRequest::PublishDesired { rel_path, bytes } => {
            if let Err(err) = validate_desired_rel_path(&rel_path) {
                return IpcResponse::Error {
                    message: err.to_string(),
                };
            }
            match node.publish_desired(&rel_path, bytes).await {
                Ok(()) => IpcResponse::Ok {
                    message: format!("published desired/{rel_path}"),
                },
                Err(err) => IpcResponse::Error {
                    message: format!("failed to publish desired/{rel_path}: {err}"),
                },
            }
        }
        IpcRequest::Refresh => match probe_and_publish(node, agents_dir, local_host).await {
            Ok(obs) => IpcResponse::Ok {
                message: format!("refreshed observed/{} (rev={})", obs.host, obs.agents_rev),
            },
            Err(err) => IpcResponse::Error {
                message: format!("failed to refresh observed state: {err}"),
            },
        },
    }
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Run the event-driven `fleet daemon` (zero polling crons).
pub async fn run_daemon(
    data_dir: PathBuf,
    agents_dir: PathBuf,
    host_override: Option<String>,
    local_mode: bool,
) -> Result<()> {
    let node = if local_mode {
        MeshNode::start_local(data_dir.clone()).await?
    } else {
        MeshNode::start(data_dir.clone()).await?
    };

    let opened = node.open_existing().await?;
    if !opened {
        let _ = node.shutdown().await;
        return Err(anyhow!(
            "fleet mesh is not initialized or joined yet (data_dir={}). Run `fleet init` or `fleet join <ticket>` first.",
            data_dir.display()
        ));
    }

    let local_host = match FleetConfig::load(agents_dir.join("fleet.json")) {
        Ok(cfg) => {
            let (name, _) = cfg.resolve_local_host(host_override.as_deref().unwrap_or(""), &agents_dir)?;
            name
        }
        Err(err) => {
            if let Some(explicit) = host_override.filter(|s| !s.is_empty()) {
                explicit
            } else {
                let _ = node.shutdown().await;
                return Err(err).context("failed to load fleet.json to resolve local host");
            }
        }
    };

    if let Err(err) = probe_and_publish(&node, &agents_dir, &local_host).await {
        warn!(error = %err, "initial observed host probe/publish failed");
    }

    let mut mesh_rx = node.subscribe().await?;

    let sock_path = ipc::socket_path(&data_dir);
    if sock_path.exists() {
        let _ = fs::remove_file(&sock_path);
    }
    let listener = UnixListener::bind(&sock_path)
        .with_context(|| format!("bind Unix socket at {}", sock_path.display()))?;

    info!(
        host = %local_host,
        node_id = %node.node_id(),
        socket = %sock_path.display(),
        "fleet daemon started"
    );

    let shutdown = wait_for_shutdown_signal();
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _)) => {
                        if let Err(err) = ipc::handle_stream(stream, |req| {
                            handle_ipc_request(req, &node, &agents_dir, &local_host)
                        }).await {
                            warn!(error = %err, "IPC request handling error");
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "Unix socket accept error");
                    }
                }
            }
            maybe_event = mesh_rx.recv() => {
                match maybe_event {
                    Some(event) => {
                        if let Err(err) = handle_mesh_event(&node, event, &agents_dir, &local_host).await {
                            warn!(error = %err, "mesh event handler error");
                        }
                    }
                    None => {
                        warn!("mesh event subscription closed");
                        break;
                    }
                }
            }
            _ = &mut shutdown => {
                info!("shutdown signal received; stopping fleet daemon");
                break;
            }
        }
    }

    let _ = fs::remove_file(&sock_path);
    node.shutdown().await?;
    Ok(())
}
