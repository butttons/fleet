use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::manifest::{FleetConfig, SecretsConfig, matches_host_scope};
use crate::types::{ObservedHost, ToolProbeStatus};

/// Maximum age before cold backups are flagged stale by `fleet doctor` (7 days).
pub const SECRETS_BACKUP_MAX_AGE_HOURS: i64 = 168;

/// Per-vault cold-backup state stored in `secrets-backup.json`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct VaultBackupState {
    #[serde(rename = "lastBackupAt")]
    pub last_backup_at: String,
    #[serde(rename = "backedUp", default)]
    pub backed_up: usize,
    #[serde(default)]
    pub unchanged: usize,
}

/// Non-secret cold-backup state persisted at `~/.local/state/fleet/secrets-backup.json`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct SecretsBackupState {
    #[serde(rename = "lastBackupAt")]
    pub last_backup_at: String,
    #[serde(default)]
    pub vaults: BTreeMap<String, VaultBackupState>,
}

/// Default path for the non-secret cold-backup state file (`$XDG_STATE_HOME/fleet/secrets-backup.json`).
pub fn default_backup_state_path() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME")
                .filter(|h| !h.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            home.join(".local").join("state")
        });
    base.join("fleet").join("secrets-backup.json")
}

/// Load `secrets-backup.json` if it exists; returns `Ok(None)` when missing.
pub fn load_backup_state(path: &Path) -> Result<Option<SecretsBackupState>> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let state: SecretsBackupState =
        serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
    Ok(Some(state))
}

/// Persist `secrets-backup.json`, creating parent directories as needed.
pub fn save_backup_state(path: &Path, state: &SecretsBackupState) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;
    }
    let mut json = serde_json::to_string_pretty(state)?;
    json.push('\n');
    fs::write(path, json).with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

/// Check whether secrets cold backups are stale (> `max_age_hours` or never run) for `host_name`.
///
/// Only emits an issue when `scfg` has at least one vault with `backup: Some(...)`
/// assigned to `host_name` (or when `host_name` has the `control` vault).
pub fn evaluate_backup_staleness(
    scfg: &SecretsConfig,
    host_name: &str,
    state: Option<&SecretsBackupState>,
    now: DateTime<Utc>,
    max_age_hours: i64,
) -> Option<String> {
    let has_backup_vaults = scfg.vaults.values().any(|v| v.backup.is_some());
    if !has_backup_vaults {
        return None;
    }
    let relevant_host = scfg
        .vaults
        .get("control")
        .is_some_and(|v| v.hosts.iter().any(|h| h == host_name))
        || scfg
            .vaults
            .values()
            .any(|v| v.backup.is_some() && v.hosts.iter().any(|h| h == host_name));
    if !relevant_host {
        return None;
    }

    let Some(st) = state else {
        return Some(
            "secrets cold backup stale (last: never) -> run: fleet secrets backup".to_string(),
        );
    };
    let parsed = DateTime::parse_from_rfc3339(&st.last_backup_at)
        .map(|dt| dt.with_timezone(&Utc))
        .ok();
    let Some(last) = parsed else {
        return Some(
            "secrets cold backup stale (last: invalid timestamp) -> run: fleet secrets backup"
                .to_string(),
        );
    };
    let age = now.signed_duration_since(last);
    if age > Duration::hours(max_age_hours) {
        let days = age.num_days().max(0);
        return Some(format!(
            "secrets cold backup stale (last: {days}d ago) -> run: fleet secrets backup"
        ));
    }
    None
}

/// Tools eligible for `fleet upgrade --only <tool>` in execution order.
pub const DEFAULT_UPGRADE_TOOLS: &[&str] = &[
    "pi", "agy", "claude", "paseo", "rex", "opencode", "deadbolt",
];

/// Returns true if `tool` is supported by `fleet upgrade --only <tool>`.
pub fn is_upgrade_tool(tool: &str) -> bool {
    DEFAULT_UPGRADE_TOOLS.contains(&tool)
}

/// Probed shell metadata used by unified doctor evaluation.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct DoctorShellState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    #[serde(default)]
    pub plugins: Vec<String>,
}

/// Normalized host probe state consumed by [`evaluate_doctor`].
///
/// Both `fleet doctor` (CLI) and `fleet-ui` convert their host status into this
/// struct so both surfaces share 1-to-1 identical doctor alerts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DoctorHostState {
    pub error: Option<String>,
    pub os: Option<String>,
    pub agents_rev: String,
    pub versions: BTreeMap<String, String>,
    pub auth: BTreeMap<String, String>,
    pub services: BTreeMap<String, String>,
    pub tools: BTreeMap<String, ToolProbeStatus>,
    pub drift: Vec<String>,
    pub shell: Option<DoctorShellState>,
}

impl From<&ObservedHost> for DoctorHostState {
    fn from(obs: &ObservedHost) -> Self {
        Self {
            error: None,
            os: obs.os.clone(),
            agents_rev: obs.agents_rev.clone(),
            versions: obs.versions.clone(),
            auth: obs.auth.clone(),
            services: obs.services.clone(),
            tools: obs.tools.clone(),
            drift: obs.drift.clone(),
            shell: obs.shell.clone(),
        }
    }
}

/// Evaluate doctor alerts across `host_names` (or all hosts in `cfg` when `host_names` is `None`).
///
/// Produces `[host] problem [-> run: command]` alert strings shared 1-to-1 by CLI and UI.
pub fn evaluate_doctor(
    cfg: &FleetConfig,
    states: &BTreeMap<String, DoctorHostState>,
    cockpit_rev: Option<&str>,
    host_names: Option<&[String]>,
) -> Vec<String> {
    let mut problems = Vec::new();
    for err in cfg.validate() {
        problems.push(format!("[fleet.json] {err}"));
    }

    let hosts_to_check: Vec<String> = match host_names {
        Some(list) => list.to_vec(),
        None => {
            if !cfg.host_order.is_empty() {
                cfg.host_order.clone()
            } else {
                cfg.hosts.keys().cloned().collect()
            }
        }
    };

    let cockpit = cfg.cockpit_host();

    for hname in &hosts_to_check {
        let Some(hcfg) = cfg.hosts.get(hname) else {
            continue;
        };
        let Some(st) = states.get(hname) else {
            problems.push(format!("[{hname}] unreachable: missing"));
            continue;
        };
        if let Some(err) = &st.error {
            problems.push(format!("[{hname}] unreachable: {err}"));
            continue;
        }

        // Cross-host agents_rev drift vs cockpit host.
        if cfg.hosts.len() > 1
            && let Some(cockpit_name) = cockpit
            && let Some(crev) = cockpit_rev.filter(|s| !s.is_empty())
            && hname != cockpit_name
            && st.agents_rev != crev
        {
            problems.push(format!(
                "[{hname}] config rev {} != {cockpit_name} {crev} -> run: fleet sync --host {hname}",
                st.agents_rev
            ));
        }

        // Harness installation & auth checks for harnesses enabled on this host.
        for harness in &hcfg.harnesses {
            let is_versioned = cfg.versions.harnesses.contains_key(harness)
                || cfg.versions.ades.contains_key(harness);
            let installed = st
                .versions
                .get(harness)
                .map(String::as_str)
                .filter(|s| !s.is_empty());

            if is_versioned && installed.is_none() {
                problems.push(format!("[{hname}] {harness} not installed"));
                continue;
            }

            if let Some(auth_val) = st.auth.get(harness).map(String::as_str)
                && auth_val == "no"
            {
                let acct = cfg.resolve_account_label(hcfg, harness);
                let hint = if acct.is_empty() {
                    String::new()
                } else {
                    format!(" ({acct})")
                };
                if harness == "agy" {
                    problems.push(format!(
                        "[{hname}] agy not logged in{hint} -> run: ssh {hname} 'agy login'"
                    ));
                } else {
                    problems.push(format!("[{hname}] {harness} not authenticated{hint}"));
                }
            }
        }

        // Services enabled on this host.
        for (svc, status) in &st.services {
            if hcfg.has_harness(svc) && status.starts_with("down") {
                problems.push(format!("[{hname}] {svc} daemon is down"));
            }
        }

        // Instruction / harness config drift.
        if !st.drift.is_empty() {
            problems.push(format!(
                "[{hname}] config drift ({}) -> run: fleet sync --host {hname}",
                st.drift.join(", ")
            ));
        }

        // Host-scoped declarative tools config drift.
        for (tool_name, tool_cfg) in &cfg.tools {
            if !matches_host_scope(Some(&tool_cfg.hosts), hname) {
                continue;
            }
            if let Some(tprobe) = st.tools.get(tool_name)
                && tprobe.status != "ok"
            {
                let detail = tprobe
                    .detail
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default();
                problems.push(format!(
                    "[{hname}] tool {tool_name} config {}{detail} -> run: fleet sync --host {hname}",
                    tprobe.status
                ));
            }
        }

        // Shell check (only when shell is configured; theme/plugins gated on matching login shell).
        if let Some(sh_cfg) = &cfg.shell
            && let Some(sh) = &st.shell
        {
            let got_default = sh.default.as_deref().unwrap_or("");
            let shell_matches = sh_cfg.default.is_empty() || got_default == sh_cfg.default;
            if !shell_matches {
                let shown = if got_default.is_empty() {
                    "-"
                } else {
                    got_default
                };
                problems.push(format!(
                    "[{hname}] shell {shown} != configured {}",
                    sh_cfg.default
                ));
            } else {
                let got_theme = sh.theme.as_deref().unwrap_or("");
                if !sh_cfg.theme.is_empty() && got_theme != sh_cfg.theme {
                    let shown = if got_theme.is_empty() { "-" } else { got_theme };
                    problems.push(format!(
                        "[{hname}] shell theme {shown} != configured {}",
                        sh_cfg.theme
                    ));
                }
                if !sh_cfg.plugins.is_empty() {
                    let have: HashSet<&str> = sh.plugins.iter().map(String::as_str).collect();
                    let missing: Vec<&str> = sh_cfg
                        .plugins
                        .iter()
                        .map(String::as_str)
                        .filter(|p| !have.contains(p))
                        .collect();
                    if !missing.is_empty() {
                        problems.push(format!(
                            "[{hname}] shell missing plugin(s): {}",
                            missing.join(", ")
                        ));
                    }
                }
            }
        }

        // Pinned versions across ades, harnesses, tools, toolchains, and toolsByOs[host_os].
        let host_os = st.os.as_deref().unwrap_or("");
        let pinned = cfg.versions.pinned_versions_for_os(host_os);
        for (tool, want) in &pinned {
            let is_harness_or_ade = cfg.versions.ades.contains_key(tool)
                || cfg.versions.harnesses.contains_key(tool);
            if is_harness_or_ade && !hcfg.has_harness(tool) {
                continue;
            }
            let cur = st
                .versions
                .get(tool)
                .map(String::as_str)
                .unwrap_or("");
            if !cur.is_empty() && cur != want {
                let hint = if cfg.is_upgrade_tool_for(tool) {
                    format!(" -> run: fleet upgrade --host {hname} --only {tool}")
                } else {
                    String::new()
                };
                problems.push(format!("[{hname}] {tool} {cur} != pinned {want}{hint}"));
            }
        }
    }

    problems
}
