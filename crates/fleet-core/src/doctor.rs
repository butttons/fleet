use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::manifest::{FleetConfig, matches_host_scope};
use crate::types::{ObservedHost, ToolProbeStatus};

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
