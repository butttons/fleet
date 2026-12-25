use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::git::{PullOutcome, pull_repo_ff_only, run_cmd_timeout};
use crate::probe::find_executable;

/// Summary returned by [`reconcile_paseo_plugins`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSyncSummary {
    pub kit_pull: PullOutcome,
    pub total: usize,
    pub ok: usize,
    pub installed: usize,
    pub reloaded: usize,
    pub enabled: usize,
    pub skipped: usize,
    pub warnings: Vec<String>,
}

impl PluginSyncSummary {
    fn empty(kit_pull: PullOutcome, total: usize) -> Self {
        Self {
            kit_pull,
            total,
            ok: 0,
            installed: 0,
            reloaded: 0,
            enabled: 0,
            skipped: 0,
            warnings: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
struct PaseoPluginIdentity {
    #[allow(dead_code)]
    kind: Option<String>,
    path: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct PaseoPluginInstallation {
    identity: Option<PaseoPluginIdentity>,
}

#[derive(Debug, Clone, Deserialize)]
struct PaseoPluginEntry {
    #[serde(default)]
    id: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    status: String,
    installation: Option<PaseoPluginInstallation>,
}

impl PaseoPluginEntry {
    fn effective_path(&self) -> Option<PathBuf> {
        let raw = if !self.path.is_empty() {
            Some(self.path.as_str())
        } else {
            self.installation
                .as_ref()
                .and_then(|i| i.identity.as_ref())
                .and_then(|id| id.path.as_deref())
                .filter(|s| !s.is_empty())
        }?;
        Some(expand_tilde_and_clean(raw))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginAction {
    Noop,
    Enable,
    Reload,
    EnableReload,
    Install,
    Reinstall,
}

fn expand_tilde_and_clean(raw: &str) -> PathBuf {
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(rest))
            .unwrap_or_else(|| PathBuf::from(raw))
    } else {
        PathBuf::from(raw)
    };
    clean_path(&expanded)
}

fn clean_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| {
        let mut out = PathBuf::new();
        for comp in path.components() {
            out.push(comp);
        }
        out
    })
}

fn parse_plugin_list(raw: &str) -> Result<HashMap<String, PaseoPluginEntry>, serde_json::Error> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(HashMap::new());
    }
    let items: Vec<PaseoPluginEntry> = serde_json::from_str(trimmed)?;
    let mut map = HashMap::with_capacity(items.len());
    for it in items {
        if !it.id.is_empty() {
            map.insert(it.id.clone(), it);
        }
    }
    Ok(map)
}

fn decide_action(
    existing: Option<&PaseoPluginEntry>,
    desired_path: &Path,
    pulled: bool,
) -> PluginAction {
    let Some(entry) = existing else {
        return PluginAction::Install;
    };
    let want = clean_path(desired_path);
    if entry.effective_path().as_deref() != Some(want.as_path()) {
        return PluginAction::Reinstall;
    }
    let need_enable = !entry.enabled;
    let need_reload = pulled || entry.status != "running";
    match (need_enable, need_reload) {
        (true, true) => PluginAction::EnableReload,
        (true, false) => PluginAction::Enable,
        (false, true) => PluginAction::Reload,
        (false, false) => PluginAction::Noop,
    }
}

fn paseo_path_env() -> String {
    let mut parts = Vec::new();
    if let Some(home) = env::var_os("HOME") {
        parts.push(PathBuf::from(home).join(".local/bin").to_string_lossy().into_owned());
    }
    parts.push("/opt/homebrew/bin".to_string());
    parts.push("/usr/local/bin".to_string());
    if let Ok(cur) = env::var("PATH")
        && !cur.is_empty()
    {
        parts.push(cur);
    }
    parts.join(":")
}

/// Reconcile Paseo plugins from a local `paseo-kit` checkout.
///
/// Mirrors Go's `syncPaseoPlugins`:
/// 1. Safely fast-forward-pulls `kit_path` via [`pull_repo_ff_only`].
/// 2. Installs `node_modules` if `package.json` exists and `node_modules` is missing.
/// 3. Parses `paseo plugin ls --json` and runs `install`/`remove`/`enable`/`reload` as needed.
pub fn reconcile_paseo_plugins(
    kit_path: &Path,
    plugins_dir: &str,
    plugins: &[String],
    kit_updated: bool,
) -> PluginSyncSummary {
    if !kit_path.is_dir() {
        let mut s = PluginSyncSummary::empty(PullOutcome::Missing, plugins.len());
        s.skipped = plugins.len();
        s.warnings
            .push(format!("paseo-kit directory not found: {}", kit_path.display()));
        return s;
    }

    let kit_pull = pull_repo_ff_only(kit_path, false);
    let pulled = kit_updated || matches!(kit_pull, PullOutcome::Updated { .. });
    let mut summary = PluginSyncSummary::empty(kit_pull, plugins.len());

    if plugins.is_empty() {
        return summary;
    }

    let path_env = paseo_path_env();
    let Some(paseo_bin) = find_executable("paseo", &path_env) else {
        summary.skipped = plugins.len();
        summary
            .warnings
            .push("paseo CLI not found in PATH".to_string());
        return summary;
    };
    let paseo_str = paseo_bin.to_string_lossy().into_owned();
    let envs = [("PATH", path_env.as_str()), ("FLEET_GIT_SHIM", "1")];

    let ls_out = match run_cmd_timeout(
        &paseo_str,
        &["plugin", "ls", "--json"],
        None,
        &envs,
        Duration::from_secs(15),
    ) {
        Ok(out) if out.success => out,
        Ok(out) => {
            summary.skipped = plugins.len();
            summary.warnings.push(format!(
                "paseo plugin ls --json failed: {}",
                out.combined_trimmed()
            ));
            return summary;
        }
        Err(e) => {
            summary.skipped = plugins.len();
            summary
                .warnings
                .push(format!("paseo plugin ls --json error: {e}"));
            return summary;
        }
    };

    let registered = match parse_plugin_list(&ls_out.stdout) {
        Ok(m) => m,
        Err(e) => {
            summary.skipped = plugins.len();
            summary
                .warnings
                .push(format!("failed to parse paseo plugin ls --json: {e}"));
            return summary;
        }
    };

    for id in plugins {
        let plugin_path = kit_path.join(plugins_dir).join(id);
        if !plugin_path.is_dir() {
            summary.skipped += 1;
            summary.warnings.push(format!(
                "plugin directory not found: {}",
                plugin_path.display()
            ));
            continue;
        }

        if plugin_path.join("package.json").exists() && !plugin_path.join("node_modules").exists()
        {
            match run_cmd_timeout(
                "npm",
                &["install", "--no-audit", "--no-fund"],
                Some(&plugin_path),
                &envs,
                Duration::from_secs(60),
            ) {
                Ok(out) if out.success => {}
                Ok(out) => summary.warnings.push(format!(
                    "npm install failed for {id}: {}",
                    out.combined_trimmed()
                )),
                Err(e) => summary
                    .warnings
                    .push(format!("npm install error for {id}: {e}")),
            }
        }

        let plugin_path_str = plugin_path.to_string_lossy().into_owned();
        let action = decide_action(registered.get(id), &plugin_path, pulled);

        match action {
            PluginAction::Reinstall => {
                if let Ok(rm) = run_cmd_timeout(
                    &paseo_str,
                    &["plugin", "remove", id],
                    None,
                    &envs,
                    Duration::from_secs(20),
                ) && !rm.success
                {
                    summary.warnings.push(format!(
                        "remove failed for {id}: {}",
                        rm.combined_trimmed()
                    ));
                }
                match run_cmd_timeout(
                    &paseo_str,
                    &["plugin", "install", &plugin_path_str],
                    None,
                    &envs,
                    Duration::from_secs(30),
                ) {
                    Ok(out) if out.success => {
                        let _ = run_cmd_timeout(
                            &paseo_str,
                            &["plugin", "enable", id],
                            None,
                            &envs,
                            Duration::from_secs(15),
                        );
                        summary.installed += 1;
                        summary.ok += 1;
                    }
                    Ok(out) => summary.warnings.push(format!(
                        "install failed for {id}: {}",
                        out.combined_trimmed()
                    )),
                    Err(e) => summary
                        .warnings
                        .push(format!("install error for {id}: {e}")),
                }
            }
            PluginAction::Install => {
                match run_cmd_timeout(
                    &paseo_str,
                    &["plugin", "install", &plugin_path_str],
                    None,
                    &envs,
                    Duration::from_secs(30),
                ) {
                    Ok(out) if out.success => {
                        let _ = run_cmd_timeout(
                            &paseo_str,
                            &["plugin", "enable", id],
                            None,
                            &envs,
                            Duration::from_secs(15),
                        );
                        summary.installed += 1;
                        summary.ok += 1;
                    }
                    Ok(out) => summary.warnings.push(format!(
                        "install failed for {id}: {}",
                        out.combined_trimmed()
                    )),
                    Err(e) => summary
                        .warnings
                        .push(format!("install error for {id}: {e}")),
                }
            }
            PluginAction::Enable => {
                match run_cmd_timeout(
                    &paseo_str,
                    &["plugin", "enable", id],
                    None,
                    &envs,
                    Duration::from_secs(15),
                ) {
                    Ok(out) if out.success => {
                        summary.enabled += 1;
                        summary.ok += 1;
                    }
                    Ok(out) => summary.warnings.push(format!(
                        "enable failed for {id}: {}",
                        out.combined_trimmed()
                    )),
                    Err(e) => summary
                        .warnings
                        .push(format!("enable error for {id}: {e}")),
                }
            }
            PluginAction::Reload => {
                match run_cmd_timeout(
                    &paseo_str,
                    &["plugin", "reload", id],
                    None,
                    &envs,
                    Duration::from_secs(20),
                ) {
                    Ok(out) if out.success => {
                        summary.reloaded += 1;
                        summary.ok += 1;
                    }
                    Ok(out) => summary.warnings.push(format!(
                        "reload failed for {id}: {}",
                        out.combined_trimmed()
                    )),
                    Err(e) => summary
                        .warnings
                        .push(format!("reload error for {id}: {e}")),
                }
            }
            PluginAction::EnableReload => {
                let en = run_cmd_timeout(
                    &paseo_str,
                    &["plugin", "enable", id],
                    None,
                    &envs,
                    Duration::from_secs(15),
                );
                match en {
                    Ok(out) if out.success => summary.enabled += 1,
                    Ok(out) => {
                        summary.warnings.push(format!(
                            "enable failed for {id}: {}",
                            out.combined_trimmed()
                        ));
                        continue;
                    }
                    Err(e) => {
                        summary
                            .warnings
                            .push(format!("enable error for {id}: {e}"));
                        continue;
                    }
                }
                match run_cmd_timeout(
                    &paseo_str,
                    &["plugin", "reload", id],
                    None,
                    &envs,
                    Duration::from_secs(20),
                ) {
                    Ok(out) if out.success => {
                        summary.reloaded += 1;
                        summary.ok += 1;
                    }
                    Ok(out) => summary.warnings.push(format!(
                        "reload failed for {id}: {}",
                        out.combined_trimmed()
                    )),
                    Err(e) => summary
                        .warnings
                        .push(format!("reload error for {id}: {e}")),
                }
            }
            PluginAction::Noop => {
                summary.ok += 1;
            }
        }
    }

    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decide_action_matrix() {
        let p = Path::new("/tmp/paseo-kit/plugins/alpha");
        assert_eq!(decide_action(None, p, false), PluginAction::Install);

        let wrong_path = PaseoPluginEntry {
            id: "alpha".to_string(),
            path: "/tmp/other/alpha".to_string(),
            enabled: true,
            status: "running".to_string(),
            installation: None,
        };
        assert_eq!(
            decide_action(Some(&wrong_path), p, false),
            PluginAction::Reinstall
        );

        let healthy = PaseoPluginEntry {
            id: "alpha".to_string(),
            path: "/tmp/paseo-kit/plugins/alpha".to_string(),
            enabled: true,
            status: "running".to_string(),
            installation: None,
        };
        assert_eq!(decide_action(Some(&healthy), p, false), PluginAction::Noop);
        assert_eq!(decide_action(Some(&healthy), p, true), PluginAction::Reload);

        let disabled_running = PaseoPluginEntry {
            id: "alpha".to_string(),
            path: "/tmp/paseo-kit/plugins/alpha".to_string(),
            enabled: false,
            status: "running".to_string(),
            installation: None,
        };
        assert_eq!(
            decide_action(Some(&disabled_running), p, false),
            PluginAction::Enable
        );
        assert_eq!(
            decide_action(Some(&disabled_running), p, true),
            PluginAction::EnableReload
        );

        let nested_identity = PaseoPluginEntry {
            id: "alpha".to_string(),
            path: String::new(),
            enabled: true,
            status: "stopped".to_string(),
            installation: Some(PaseoPluginInstallation {
                identity: Some(PaseoPluginIdentity {
                    kind: Some("local".to_string()),
                    path: Some("/tmp/paseo-kit/plugins/alpha".to_string()),
                }),
            }),
        };
        assert_eq!(
            decide_action(Some(&nested_identity), p, false),
            PluginAction::Reload
        );
    }

    #[test]
    fn missing_kit_returns_missing_summary() {
        let missing = Path::new("/tmp/definitely-missing-paseo-kit-fleet-reconcile");
        let plugins = vec!["alpha".to_string()];
        let s = reconcile_paseo_plugins(missing, "plugins", &plugins, false);
        assert_eq!(s.kit_pull, PullOutcome::Missing);
        assert_eq!(s.total, 1);
        assert_eq!(s.skipped, 1);
        assert_eq!(s.ok, 0);
        assert!(!s.warnings.is_empty());
    }
}
