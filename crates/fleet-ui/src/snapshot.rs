use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use fleet_core::{
    DoctorHostState, DoctorShellState, FleetConfig, Host, ToolProbeStatus, evaluate_doctor,
    expected_project_dest, normalize_repo,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::{Mutex, Notify, broadcast};
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::probe::COMBINED_PROBE_SCRIPT;

pub const STALE_AFTER: Duration = Duration::from_secs(45);
pub const PER_HOST_TIMEOUT: Duration = Duration::from_secs(35);
pub const PR_CACHE_TTL: Duration = Duration::from_secs(60);

const SSH_DEFAULT_OPTS: &[&str] = &["-o", "ConnectTimeout=5", "-o", "BatchMode=yes"];

#[derive(Debug, Clone)]
pub struct FleetPaths {
    pub home: PathBuf,
    pub agents_dir: PathBuf,
    pub fleet_config: PathBuf,
    pub secrets_config: PathBuf,
    pub deadbolt_bin: Option<PathBuf>,
}

impl FleetPaths {
    pub fn resolve(agents_dir: Option<PathBuf>) -> Result<Self> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| anyhow!("HOME environment variable is not set"))?;
        let agents_dir = agents_dir
            .or_else(|| std::env::var_os("FLEET_AGENTS_DIR").map(PathBuf::from))
            .unwrap_or_else(|| home.join(".agents"));
        let fleet_config = agents_dir.join("fleet.json");
        let secrets_config = agents_dir.join("secrets.json");
        let deadbolt_local = home.join(".local").join("bin").join("deadbolt");
        let deadbolt_bin = if deadbolt_local.is_file() {
            Some(deadbolt_local)
        } else {
            None
        };
        Ok(Self {
            home,
            agents_dir,
            fleet_config,
            secrets_config,
            deadbolt_bin,
        })
    }
}

fn local_git_rev(agents_dir: &Path) -> String {
    if agents_dir.join(".git").exists() {
        let sha = std::process::Command::new("git")
            .args([
                "-C",
                &agents_dir.to_string_lossy(),
                "rev-parse",
                "--short",
                "HEAD",
            ])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        if !sha.is_empty() {
            let dirty = std::process::Command::new("git")
                .args(["-C", &agents_dir.to_string_lossy(), "status", "--porcelain"])
                .output()
                .ok()
                .map(|o| !String::from_utf8_lossy(&o.stdout).trim().is_empty())
                .unwrap_or(false);
            return if dirty { format!("{sha}*") } else { sha };
        }
    }
    let rev_file = agents_dir.join(".fleet-rev");
    if let Ok(raw) = std::fs::read_to_string(&rev_file) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw)
            && let Some(r) = v.get("rev").and_then(|x| x.as_str())
        {
            return r.to_string();
        }
        return raw.trim().chars().take(16).collect();
    }
    "untracked".to_string()
}

fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        "''".to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

#[derive(Debug, Clone, Serialize)]
struct ExpectedProjectItem {
    name: String,
    dest: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    repo: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct ProjectDiskInfo {
    #[serde(default)]
    is_dir: bool,
    #[serde(default)]
    is_git: bool,
    #[serde(default)]
    origin: String,
    #[serde(default)]
    sha: String,
    #[serde(default)]
    branch: String,
    #[serde(default)]
    subject: String,
    #[serde(default)]
    commit_ts: i64,
    #[serde(default)]
    dirty: bool,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct ProjectsBundle {
    #[serde(default)]
    disk: HashMap<String, ProjectDiskInfo>,
}

#[derive(Debug, Clone, Default)]
struct CombinedBundle {
    error: Option<String>,
    status: Option<Value>,
    usage: Option<Value>,
    projects: ProjectsBundle,
}

#[derive(Debug, Deserialize)]
struct RawCombinedBundle {
    #[serde(default)]
    status: Option<Value>,
    #[serde(default)]
    usage: Option<Value>,
    #[serde(default)]
    projects: ProjectsBundle,
}

struct ProbeManifestPayload {
    all_harnesses: Vec<String>,
    versions: Value,
    harness: Value,
    tools: Value,
}

async fn run_host_probe(
    host: Host,
    local_name: String,
    expected: Vec<ExpectedProjectItem>,
    payload: Arc<ProbeManifestPayload>,
) -> (String, CombinedBundle) {
    let host_name = host.name.clone();
    let req_json = json!({
        "host_name": host_name,
        "host_harnesses": host.harnesses,
        "all_harnesses": payload.all_harnesses,
        "versions": payload.versions,
        "harness": payload.harness,
        "tools": payload.tools,
        "expected": expected,
        "paseo_enabled": host.has_harness("paseo"),
    })
    .to_string();

    let is_local = host.name == local_name;
    let ssh_target = if is_local {
        None
    } else {
        Some(host.ssh.clone().unwrap_or_else(|| host.name.clone()))
    };

    let mut cmd = if let Some(target) = ssh_target {
        let mut c = Command::new("ssh");
        c.args(SSH_DEFAULT_OPTS);
        c.arg(target);
        c.arg(format!("python3 - {}", shell_quote(&req_json)));
        c.stdin(Stdio::piped());
        c
    } else {
        let mut c = Command::new("python3");
        c.args(["-c", &*COMBINED_PROBE_SCRIPT, &req_json]);
        c.stdin(Stdio::null());
        c
    };
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(ch) => ch,
        Err(e) => {
            return (
                host_name,
                CombinedBundle {
                    error: Some(truncate_chars(&e.to_string(), 200)),
                    ..Default::default()
                },
            );
        }
    };

    if !is_local && let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(COMBINED_PROBE_SCRIPT.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }

    let output = match timeout(PER_HOST_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            return (
                host_name,
                CombinedBundle {
                    error: Some(truncate_chars(&e.to_string(), 200)),
                    ..Default::default()
                },
            );
        }
        Err(_) => {
            return (
                host_name,
                CombinedBundle {
                    error: Some("command timed out".to_string()),
                    ..Default::default()
                },
            );
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let msg = last_non_empty_line(&stderr)
            .or_else(|| last_non_empty_line(&stdout))
            .unwrap_or("command failed");
        return (
            host_name,
            CombinedBundle {
                error: Some(truncate_chars(msg, 200)),
                ..Default::default()
            },
        );
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let Some(last) = last_non_empty_line(&stdout) else {
        return (
            host_name,
            CombinedBundle {
                error: Some("empty probe output".to_string()),
                ..Default::default()
            },
        );
    };

    match serde_json::from_str::<RawCombinedBundle>(last) {
        Ok(raw) => (
            host_name,
            CombinedBundle {
                error: None,
                status: raw.status,
                usage: raw.usage,
                projects: raw.projects,
            },
        ),
        Err(e) => (
            host_name,
            CombinedBundle {
                error: Some(truncate_chars(&e.to_string(), 200)),
                ..Default::default()
            },
        ),
    }
}

fn last_non_empty_line(s: &str) -> Option<&str> {
    s.lines().rev().map(str::trim).find(|l| !l.is_empty())
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}

fn first_non_empty_str<'a>(vals: &[Option<&'a Value>]) -> &'a str {
    for v in vals {
        if let Some(s) = v.and_then(|x| x.as_str())
            && !s.is_empty()
        {
            return s;
        }
    }
    ""
}

fn normalize_usage(raw_payload: Option<&Value>) -> Value {
    let Some(payload) = raw_payload.and_then(|v| v.as_object()) else {
        return json!({"error": "missing usage", "providers": []});
    };
    if let Some(err_val) = payload.get("error") {
        let msg = err_val
            .as_str()
            .map(String::from)
            .unwrap_or_else(|| err_val.to_string());
        return json!({"error": msg, "providers": []});
    }
    let source = payload
        .get("source")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("paseo");
    if source == "agy"
        && let Some(raw) = payload.get("raw").and_then(|v| v.as_object())
    {
        return normalize_agy_usage(raw);
    }
    let Some(raw_list) = payload.get("raw").and_then(|v| v.as_array()) else {
        return json!({"error": "unexpected usage payload format", "providers": []});
    };
    let mut providers = Vec::with_capacity(raw_list.len());
    for entry_val in raw_list {
        let Some(entry) = entry_val.as_object() else {
            continue;
        };
        let report = entry.get("report").and_then(|v| v.as_object());
        let acct = entry.get("account").and_then(|v| v.as_object());
        let windows = report
            .and_then(|r| r.get("windows"))
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|w_val| {
                        let w = w_val.as_object()?;
                        let label = first_non_empty_str(&[
                            w.get("label"),
                            w.get("shortLabel"),
                            w.get("id"),
                        ]);
                        Some(json!({
                            "label": label,
                            "remainingPct": w.get("remainingPct").cloned().unwrap_or(Value::Null),
                            "resetsAt": w.get("resetsAt").cloned().unwrap_or(Value::Null),
                        }))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let id = first_non_empty_str(&[entry.get("sourceId"), entry.get("id")]);
        let label = first_non_empty_str(&[
            entry.get("sourceLabel"),
            entry.get("sourceId"),
            entry.get("id"),
        ]);
        let st_raw = first_non_empty_str(&[report.and_then(|r| r.get("status"))]);
        let st = if st_raw.is_empty() { "unknown" } else { st_raw };
        let acct_label = acct
            .and_then(|a| a.get("label"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null);
        let plan_label = report
            .and_then(|r| r.get("planLabel"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null);

        providers.push(json!({
            "id": id,
            "label": label,
            "account": acct_label,
            "plan": plan_label,
            "status": st,
            "windows": windows,
        }));
    }
    json!({"providers": providers})
}

fn normalize_agy_usage(raw: &Map<String, Value>) -> Value {
    let groups = raw
        .get("command")
        .and_then(|v| v.get("data"))
        .and_then(|v| v.get("groups"))
        .and_then(|v| v.as_array());
    let mut windows = Vec::new();
    if let Some(groups) = groups {
        for g_val in groups {
            let Some(g) = g_val.as_object() else {
                continue;
            };
            let gname = g.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(buckets) = g.get("buckets").and_then(|v| v.as_array()) {
                for b_val in buckets {
                    let Some(b) = b_val.as_object() else {
                        continue;
                    };
                    let rem_pct = b
                        .get("remaining_fraction")
                        .and_then(|v| v.as_f64())
                        .map(|rem| json!((rem * 1000.0).round() / 10.0))
                        .unwrap_or(Value::Null);
                    let win_id =
                        first_non_empty_str(&[b.get("window"), b.get("name"), b.get("id")]);
                    let label = if gname.is_empty() {
                        win_id.to_string()
                    } else {
                        format!("{gname} · {win_id}")
                    };
                    windows.push(json!({
                        "label": label,
                        "remainingPct": rem_pct,
                        "resetsAt": b.get("reset_time").cloned().unwrap_or(Value::Null),
                    }));
                }
            }
        }
    }
    let raw_st = first_non_empty_str(&[raw.get("status")]);
    let st = if raw_st == "SUCCESS" {
        "ok".to_string()
    } else if raw_st.is_empty() {
        "unknown".to_string()
    } else {
        raw_st.to_lowercase()
    };
    json!({
        "providers": [{
            "id": "antigravity",
            "label": "Antigravity",
            "account": Value::Null,
            "plan": Value::Null,
            "status": st,
            "windows": windows,
        }]
    })
}

fn compute_projects_matrix(
    cfg: &FleetConfig,
    bundles: &HashMap<String, CombinedBundle>,
) -> Value {
    let mut matrix = Map::new();
    for pname in &cfg.project_order {
        let Some(proj) = cfg.projects.get(pname) else {
            continue;
        };
        let targets: HashSet<String> = cfg.project_hosts(proj).into_iter().collect();
        let mut row = Map::new();
        for hname in &cfg.host_order {
            if !targets.contains(hname) {
                row.insert(hname.clone(), json!("-"));
                continue;
            }
            let Some(b) = bundles.get(hname) else {
                row.insert(hname.clone(), json!("ERR"));
                continue;
            };
            if b.error.is_some() {
                row.insert(hname.clone(), json!("ERR"));
                continue;
            }
            let Some(disk) = b.projects.disk.get(pname) else {
                row.insert(hname.clone(), json!("MISS"));
                continue;
            };
            if proj.repo.is_empty() {
                row.insert(hname.clone(), json!(if disk.is_dir { "ok" } else { "MISS" }));
                continue;
            }
            let expected_repo = {
                let norm = normalize_repo(&proj.repo);
                if norm.is_empty() {
                    proj.repo.trim().to_ascii_lowercase()
                } else {
                    norm
                }
            };
            let ok = disk.is_git && normalize_repo(&disk.origin) == expected_repo;
            row.insert(hname.clone(), json!(if ok { "ok" } else { "MISS" }));
        }
        matrix.insert(pname.clone(), Value::Object(row));
    }
    Value::Object(matrix)
}

fn compute_project_meta(
    cfg: &FleetConfig,
    bundles: &HashMap<String, CombinedBundle>,
) -> Value {
    let mut meta = Map::new();
    for pname in &cfg.project_order {
        let Some(proj) = cfg.projects.get(pname) else {
            continue;
        };
        let mut row = Map::new();
        for hname in cfg.project_hosts(proj) {
            let Some(b) = bundles.get(&hname) else {
                continue;
            };
            if b.error.is_some() {
                continue;
            }
            let Some(disk) = b.projects.disk.get(pname) else {
                continue;
            };
            if !disk.is_git || disk.sha.is_empty() {
                continue;
            }
            row.insert(
                hname,
                json!({
                    "sha": disk.sha,
                    "branch": disk.branch,
                    "subject": disk.subject,
                    "ts": disk.commit_ts,
                    "dirty": disk.dirty,
                }),
            );
        }
        if !row.is_empty() {
            meta.insert(pname.clone(), Value::Object(row));
        }
    }
    Value::Object(meta)
}

/// Convert JSON status map from host probes into `fleet_core::DoctorHostState`
/// and evaluate alerts via the single shared `fleet_core::evaluate_doctor`.
pub fn compute_doctor_alerts(
    cfg: &FleetConfig,
    status_map: &Map<String, Value>,
    cockpit_rev: &str,
) -> Vec<String> {
    let mut states = BTreeMap::new();
    for (hname, val) in status_map {
        let Some(d) = val.as_object() else {
            continue;
        };
        let error = d.get("error").map(|e| {
            e.as_str()
                .map(String::from)
                .unwrap_or_else(|| e.to_string())
        });
        let os = d.get("os").and_then(Value::as_str).map(String::from);
        let agents_rev = d
            .get("agents_rev")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        let versions = d
            .get("versions")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();

        let auth = d
            .get("auth")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();

        let services = d
            .get("services")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();

        let tools = d
            .get("tools")
            .and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| {
                        let obj = v.as_object()?;
                        let status = obj.get("status").and_then(Value::as_str)?.to_string();
                        let detail = obj
                            .get("detail")
                            .and_then(Value::as_str)
                            .map(String::from);
                        Some((k.clone(), ToolProbeStatus { status, detail }))
                    })
                    .collect()
            })
            .unwrap_or_default();

        let drift = d
            .get("drift")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();

        let shell = d.get("shell").and_then(Value::as_object).map(|sh| {
            DoctorShellState {
                default: sh.get("default").and_then(Value::as_str).map(String::from),
                version: sh.get("version").and_then(Value::as_str).map(String::from),
                theme: sh.get("theme").and_then(Value::as_str).map(String::from),
                plugins: sh
                    .get("plugins")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default(),
            }
        });

        states.insert(
            hname.clone(),
            DoctorHostState {
                error,
                os,
                agents_rev,
                versions,
                auth,
                services,
                tools,
                drift,
                shell,
            },
        );
    }

    evaluate_doctor(cfg, &states, Some(cockpit_rev), None)
}

pub fn format_rfc3339_utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil_from_days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

pub fn is_valid_icon_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Discover sorted unique custom icon basenames (`.svg` / `.png`) under
/// `<agents_dir>/icons/` and `<agents_dir>/ui/src/icons/`.
pub fn discover_custom_icons(agents_dir: &Path) -> Vec<String> {
    let mut names = BTreeSet::new();
    for dir in [
        agents_dir.join("icons"),
        agents_dir.join("ui").join("src").join("icons"),
    ] {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            if !ext.eq_ignore_ascii_case("svg") && !ext.eq_ignore_ascii_case("png") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if is_valid_icon_name(stem) {
                names.insert(stem.to_string());
            }
        }
    }
    names.into_iter().collect()
}

/// Normalized hook entry projected from `manifest.harness.<name>.hooks`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HookProjection {
    pub id: String,
    pub harness: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    pub command: String,
    pub command_label: String,
    pub target: String,
}

fn concise_command_part(part: &str) -> String {
    let trimmed = part.trim().trim_matches(|c| c == '\'' || c == '"');
    let mut tokens = trimmed.split_whitespace();
    let Some(first) = tokens.next() else {
        return String::new();
    };
    let bin = first.rsplit('/').next().unwrap_or(first);
    if matches!(bin, "sh" | "bash" | "zsh" | "env") {
        let rest: Vec<&str> = tokens.collect();
        if let Some(pos) = rest.iter().position(|t| *t == "-c")
            && pos + 1 < rest.len()
        {
            return concise_command_part(&rest[pos + 1..].join(" "));
        }
        if let Some(next) = rest.first() {
            return next.rsplit('/').next().unwrap_or(next).to_string();
        }
        return bin.to_string();
    }
    if let Some(next) = tokens.next()
        && !next.starts_with('-')
        && !next.contains('/')
        && !next.contains('$')
        && next.len() <= 16
        && next
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':'))
    {
        return format!("{bin} {next}");
    }
    bin.to_string()
}

pub fn format_hook_command_label(cmd: &str) -> String {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let inner = if let Some(rest) = trimmed
        .strip_prefix("sh -c ")
        .or_else(|| trimmed.strip_prefix("bash -c "))
        .or_else(|| trimmed.strip_prefix("zsh -c "))
        .or_else(|| trimmed.strip_prefix("/bin/sh -c "))
        .or_else(|| trimmed.strip_prefix("/bin/bash -c "))
    {
        rest.trim().trim_matches(|c| c == '\'' || c == '"')
    } else {
        trimmed
    };
    let segments: Vec<String> = inner
        .split("&&")
        .flat_map(|s| s.split(';'))
        .map(concise_command_part)
        .filter(|s| !s.is_empty())
        .collect();
    let label = if segments.is_empty() {
        trimmed.to_string()
    } else if segments.len() == 1 {
        segments[0].clone()
    } else {
        // Combine concise command parts, sharing binary prefix if identical (e.g. "tape sync/context").
        let first_words: Vec<&str> = segments[0].split_whitespace().collect();
        let second_words: Vec<&str> = segments[1].split_whitespace().collect();
        if first_words.len() == 2 && second_words.len() == 2 && first_words[0] == second_words[0] {
            format!("{} {}/{}", first_words[0], first_words[1], second_words[1])
        } else {
            segments.into_iter().take(2).collect::<Vec<_>>().join(" && ")
        }
    };
    truncate_chars(&label, 42)
}

fn push_hook_entries(
    out: &mut Vec<HookProjection>,
    harness: &str,
    name: Option<&str>,
    event: &str,
    target: &str,
    entries: &[Value],
) {
    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let matcher = obj
            .get("matcher")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);

        let mut cmds: Vec<String> = Vec::new();
        if let Some(inner) = obj.get("hooks").and_then(Value::as_array) {
            for h in inner {
                if let Some(c) = h
                    .get("command")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    cmds.push(c.to_string());
                }
            }
        } else if let Some(c) = obj
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            cmds.push(c.to_string());
        }

        for cmd in cmds {
            let command_label = format_hook_command_label(&cmd);
            let idx = out.len();
            let id = format!(
                "{harness}:{}:{event}:{idx}",
                name.unwrap_or(&command_label)
            );
            out.push(HookProjection {
                id,
                harness: harness.to_string(),
                name: name.map(String::from),
                event: event.to_string(),
                matcher: matcher.clone(),
                command: cmd,
                command_label,
                target: target.to_string(),
            });
        }
    }
}

/// Project all configured hooks from `manifest.harness.<name>.hooks` into a flat, sorted list.
pub fn project_hooks(cfg: &FleetConfig) -> Vec<HookProjection> {
    let Some(harnesses) = cfg.raw.get("harness").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut keys: Vec<&String> = harnesses.keys().collect();
    keys.sort();

    let mut out = Vec::new();
    for hname in keys {
        let Some(hspec) = harnesses.get(hname).and_then(Value::as_object) else {
            continue;
        };
        let Some(hooks_obj) = hspec
            .get("hooks")
            .and_then(Value::as_object)
            .filter(|m| !m.is_empty())
        else {
            continue;
        };
        let target = hspec
            .get("hooksTarget")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                hspec
                    .get("settingsTarget")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("");

        for (hk, hv) in hooks_obj {
            match hv {
                Value::Array(arr) => {
                    push_hook_entries(&mut out, hname, None, hk, target, arr);
                }
                Value::Object(nested) => {
                    let group_name = if hk == "hooks" { None } else { Some(hk.as_str()) };
                    for (ev, ev_val) in nested {
                        if let Some(arr) = ev_val.as_array() {
                            push_hook_entries(&mut out, hname, group_name, ev, target, arr);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    out
}

fn build_initial_snapshot(paths: &FleetPaths, explicit_host: Option<&str>) -> Result<Value> {
    let cfg = FleetConfig::load(&paths.fleet_config)?;
    let _ = cfg.resolve_local_host(explicit_host.unwrap_or(""), &paths.agents_dir)?;
    Ok(json!({
        "generatedAt": Value::Null,
        "rev": local_git_rev(&paths.agents_dir),
        "manifest": cfg.raw.clone(),
        "hooks": project_hooks(&cfg),
        "status": {},
        "usage": {},
        "projects": {},
        "projectMeta": {},
        "doctor": [],
        "customIcons": discover_custom_icons(&paths.agents_dir),
    }))
}

async fn collect_snapshot(paths: &FleetPaths, explicit_host: Option<&str>) -> Result<Value> {
    let cfg = FleetConfig::load(&paths.fleet_config)?;
    let (local_name, _) = cfg.resolve_local_host(explicit_host.unwrap_or(""), &paths.agents_dir)?;

    let all_harnesses: Vec<String> = cfg
        .hosts
        .values()
        .flat_map(|h| h.harnesses.iter().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let payload = Arc::new(ProbeManifestPayload {
        all_harnesses,
        versions: cfg.raw.get("versions").cloned().unwrap_or_else(|| json!({})),
        harness: cfg.raw.get("harness").cloned().unwrap_or_else(|| json!({})),
        tools: cfg.raw.get("tools").cloned().unwrap_or_else(|| json!({})),
    });

    let mut set = JoinSet::new();
    for hname in &cfg.host_order {
        let Some(h) = cfg.hosts.get(hname).cloned() else {
            continue;
        };
        let mut expected = Vec::new();
        for pname in &cfg.project_order {
            let Some(proj) = cfg.projects.get(pname) else {
                continue;
            };
            if cfg.project_hosts(proj).iter().any(|th| th == hname) {
                expected.push(ExpectedProjectItem {
                    name: pname.clone(),
                    dest: expected_project_dest(pname, proj, &h),
                    repo: proj.repo.clone(),
                });
            }
        }
        let loc = local_name.clone();
        let p = Arc::clone(&payload);
        set.spawn(async move { run_host_probe(h, loc, expected, p).await });
    }

    let mut bundles = HashMap::with_capacity(cfg.host_order.len());
    while let Some(res) = set.join_next().await {
        if let Ok((name, bundle)) = res {
            bundles.insert(name, bundle);
        }
    }

    let mut status_map = Map::new();
    let mut usage_map = Map::new();
    for hname in &cfg.host_order {
        let b = bundles.get(hname);
        match b {
            Some(b) if b.error.is_none() => {
                status_map.insert(
                    hname.clone(),
                    b.status
                        .clone()
                        .unwrap_or_else(|| json!({"error": "missing status"})),
                );
                usage_map.insert(hname.clone(), normalize_usage(b.usage.as_ref()));
            }
            Some(b) => {
                let err = b.error.clone().unwrap_or_else(|| "probe error".to_string());
                status_map.insert(hname.clone(), json!({"error": err}));
                usage_map.insert(hname.clone(), json!({"error": err, "providers": []}));
            }
            None => {
                status_map.insert(hname.clone(), json!({"error": "missing"}));
                usage_map.insert(hname.clone(), json!({"error": "missing", "providers": []}));
            }
        }
    }

    let cockpit_rev = cfg
        .cockpit_host()
        .and_then(|h| status_map.get(h))
        .and_then(|v| v.get("agents_rev"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            status_map
                .get(&local_name)
                .and_then(|v| v.get("agents_rev"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
        })
        .map(String::from)
        .unwrap_or_else(|| local_git_rev(&paths.agents_dir));

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    Ok(json!({
        "generatedAt": format_rfc3339_utc(now_secs),
        "rev": cockpit_rev,
        "manifest": cfg.raw.clone(),
        "hooks": project_hooks(&cfg),
        "status": Value::Object(status_map.clone()),
        "usage": Value::Object(usage_map),
        "projects": compute_projects_matrix(&cfg, &bundles),
        "projectMeta": compute_project_meta(&cfg, &bundles),
        "doctor": compute_doctor_alerts(&cfg, &status_map, &cockpit_rev),
        "customIcons": discover_custom_icons(&paths.agents_dir),
    }))
}

struct SnapshotInner {
    snapshot_json: String,
    last_completed: Option<Instant>,
    in_flight: bool,
}

pub struct SnapshotStore {
    paths: FleetPaths,
    explicit_host: Option<String>,
    interval: Duration,
    inner: Mutex<SnapshotInner>,
    tx: broadcast::Sender<String>,
    refresh_notify: Notify,
}

impl SnapshotStore {
    pub fn new(
        paths: FleetPaths,
        explicit_host: Option<String>,
        interval: Duration,
    ) -> Result<Arc<Self>> {
        let init = build_initial_snapshot(&paths, explicit_host.as_deref())?;
        let init_json = serde_json::to_string(&init)?;
        let (tx, _) = broadcast::channel(16);
        Ok(Arc::new(Self {
            paths,
            explicit_host,
            interval,
            inner: Mutex::new(SnapshotInner {
                snapshot_json: init_json,
                last_completed: None,
                in_flight: false,
            }),
            tx,
            refresh_notify: Notify::new(),
        }))
    }

    pub fn start(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        self.trigger_refresh();
        let me = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(me.interval);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = me.refresh_notify.notified() => {
                        me.run_refresh().await;
                    }
                    _ = ticker.tick() => {
                        me.run_refresh().await;
                    }
                }
            }
        })
    }

    pub async fn get_snapshot(&self) -> (String, bool) {
        let guard = self.inner.lock().await;
        let stale = guard
            .last_completed
            .map(|t| t.elapsed() > STALE_AFTER)
            .unwrap_or(true);
        (guard.snapshot_json.clone(), stale)
    }

    pub fn trigger_refresh(&self) {
        self.refresh_notify.notify_one();
    }

    pub async fn subscribe(&self) -> (broadcast::Receiver<String>, Option<String>) {
        let rx = self.tx.subscribe();
        let guard = self.inner.lock().await;
        let initial = guard.last_completed.map(|_| guard.snapshot_json.clone());
        (rx, initial)
    }

    async fn run_refresh(&self) {
        {
            let mut guard = self.inner.lock().await;
            if guard.in_flight {
                return;
            }
            guard.in_flight = true;
        }
        let result = collect_snapshot(&self.paths, self.explicit_host.as_deref()).await;
        match result {
            Ok(snap) => match serde_json::to_string(&snap) {
                Ok(payload) => {
                    let mut guard = self.inner.lock().await;
                    guard.snapshot_json = payload.clone();
                    guard.last_completed = Some(Instant::now());
                    guard.in_flight = false;
                    drop(guard);
                    let _ = self.tx.send(payload);
                }
                Err(e) => {
                    tracing::error!(error = %e, "failed to serialize snapshot");
                    self.inner.lock().await.in_flight = false;
                }
            },
            Err(e) => {
                tracing::error!(error = %e, "snapshot poll failed");
                self.inner.lock().await.in_flight = false;
            }
        }
    }
}

struct PrCacheEntry {
    fetched_at: Instant,
    prs: Vec<Value>,
    error: Option<String>,
}

pub struct PrCache {
    entries: Mutex<HashMap<String, PrCacheEntry>>,
}

impl Default for PrCache {
    fn default() -> Self {
        Self::new()
    }
}

impl PrCache {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub async fn get(&self, repo: &str) -> (Vec<Value>, Option<String>) {
        {
            let guard = self.entries.lock().await;
            if let Some(entry) = guard.get(repo)
                && entry.fetched_at.elapsed() < PR_CACHE_TTL
            {
                return (entry.prs.clone(), entry.error.clone());
            }
        }

        let mut cmd = Command::new("gh");
        cmd.args([
            "pr",
            "list",
            "-R",
            repo,
            "--state",
            "open",
            "--limit",
            "6",
            "--json",
            "number,title,url,headRefName,isDraft",
        ]);
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.kill_on_drop(true);

        let (prs, error) = match timeout(Duration::from_secs(6), cmd.output()).await {
            Ok(Ok(out)) if out.status.success() => {
                match serde_json::from_slice::<Vec<Value>>(&out.stdout) {
                    Ok(list) => (list, None),
                    Err(e) => (Vec::new(), Some(e.to_string())),
                }
            }
            Ok(Ok(out)) => {
                let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let msg = if msg.is_empty() {
                    format!("gh exited with {}", out.status)
                } else {
                    msg
                };
                (Vec::new(), Some(msg))
            }
            Ok(Err(e)) => (Vec::new(), Some(e.to_string())),
            Err(_) => (Vec::new(), Some("gh pr list timed out".to_string())),
        };

        self.entries.lock().await.insert(
            repo.to_string(),
            PrCacheEntry {
                fetched_at: Instant::now(),
                prs: prs.clone(),
                error: error.clone(),
            },
        );
        (prs, error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_temp_manifest(contents: Value) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "fleet-ui-snapshot-test-{}-{}-{}",
            std::process::id(),
            seq,
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fleet.json");
        std::fs::write(&path, serde_json::to_string_pretty(&contents).unwrap()).unwrap();
        path
    }

    #[test]
    fn fleet_core_ssot_doctor_and_dest() {
        let path = write_temp_manifest(json!({
            "versions": {
                "ades": { "acme-hub": "1.0.0" },
                "harnesses": { "acme-agent": "2.0.0" },
                "tools": { "acme-lint": "0.5.0" },
                "toolchains": { "zig": "0.14.0" },
                "toolsByOs": { "darwin": { "brew": "4.4.0" } }
            },
            "accounts": {
                "acct-a": { "identity": "alice@example.com", "plan": "pro", "service": "acme-cloud" }
            },
            "hosts": {
                "node-a": { "role": "cockpit", "workDir": "/Users/alice/Work", "harnesses": ["acme-hub", "acme-agent"], "accounts": { "acme-agent": "acct-a" } },
                "node-b": { "workDir": "/home/dev/code", "harnesses": ["acme-agent"], "accounts": {} }
            },
            "projectGroups": { "staging": ["node-a", "node-b"] },
            "projects": {
                "svc": { "repo": "acme/svc", "group": "staging", "hostPaths": { "node-a": "org-a/svc" } }
            }
        }));

        let cfg = FleetConfig::load(&path).unwrap();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());

        assert_eq!(cfg.cockpit_host(), Some("node-a"));
        assert_eq!(
            expected_project_dest("svc", &cfg.projects["svc"], &cfg.hosts["node-a"]),
            "/Users/alice/Work/org-a/svc"
        );
        assert_eq!(
            expected_project_dest("svc", &cfg.projects["svc"], &cfg.hosts["node-b"]),
            "/home/dev/code/svc"
        );

        let mut status_map = Map::new();
        status_map.insert(
            "node-a".into(),
            json!({
                "os": "darwin",
                "agents_rev": "abc1234",
                "versions": { "acme-hub": "1.0.0", "acme-agent": "2.0.0", "acme-lint": "0.5.0", "zig": "0.13.0", "brew": "4.3.0" },
                "auth": {},
                "services": {},
                "tools": {},
                "drift": []
            }),
        );
        status_map.insert(
            "node-b".into(),
            json!({
                "os": "linux",
                "agents_rev": "old0000",
                "versions": { "acme-agent": "2.0.0", "acme-lint": "0.5.0", "zig": "0.14.0" },
                "auth": {},
                "services": {},
                "tools": {},
                "drift": []
            }),
        );

        let alerts = compute_doctor_alerts(&cfg, &status_map, "abc1234");
        assert!(alerts.iter().any(|a| a.contains("[node-a] zig 0.13.0 != pinned 0.14.0")));
        assert!(alerts.iter().any(|a| a.contains("[node-a] brew 4.3.0 != pinned 4.4.0")));
        assert!(alerts.iter().any(|a| a.contains("[node-b] config rev old0000 != node-a abc1234")));
        assert!(!alerts.iter().any(|a| a.contains("[node-b] brew")));
    }

    #[test]
    fn project_hooks_handles_all_three_manifest_shapes() {
        let path = write_temp_manifest(json!({
            "versions": {},
            "accounts": {},
            "hosts": {
                "host-a": {
                    "workDir": "/home/alice/code",
                    "harnesses": ["agent-a", "agent-b", "agent-c"],
                    "accounts": {}
                }
            },
            "projectGroups": {},
            "projects": {},
            "harness": {
                "agent-a": {
                    "hooksTarget": "~/.agent-a/hooks.json",
                    "hooks": {
                        "auto-detach": {
                            "PreToolUse": [
                                {
                                    "matcher": "run_command",
                                    "hooks": [{ "type": "command", "command": "~/.local/bin/acme-pretool" }]
                                }
                            ]
                        }
                    }
                },
                "agent-b": {
                    "settingsTarget": "~/.agent-b/settings.json",
                    "hooks": {
                        "PreToolUse": [
                            {
                                "matcher": "Bash",
                                "hooks": [{ "type": "command", "command": "~/.local/bin/acme-pretool" }]
                            }
                        ],
                        "SessionStart": [
                            {
                                "hooks": [{ "type": "command", "command": "sh -c 'acme-sync && acme-context'" }]
                            }
                        ],
                        "SessionEnd": []
                    }
                },
                "agent-c": {
                    "hooksTarget": "~/.agent-c/hooks.json",
                    "hooks": {
                        "hooks": {
                            "Stop": [
                                {
                                    "hooks": [{ "type": "command", "command": "/usr/bin/acme-stop --quiet" }]
                                }
                            ]
                        }
                    }
                }
            }
        }));

        let cfg = FleetConfig::load(&path).unwrap();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());

        let hooks = project_hooks(&cfg);
        assert_eq!(hooks.len(), 4);

        let a = hooks.iter().find(|h| h.harness == "agent-a").unwrap();
        assert_eq!(a.name.as_deref(), Some("auto-detach"));
        assert_eq!(a.event, "PreToolUse");
        assert_eq!(a.matcher.as_deref(), Some("run_command"));
        assert_eq!(a.command_label, "acme-pretool");
        assert_eq!(a.target, "~/.agent-a/hooks.json");

        let b_pre = hooks
            .iter()
            .find(|h| h.harness == "agent-b" && h.event == "PreToolUse")
            .unwrap();
        assert_eq!(b_pre.name, None);
        assert_eq!(b_pre.matcher.as_deref(), Some("Bash"));
        assert_eq!(b_pre.target, "~/.agent-b/settings.json");

        let b_start = hooks
            .iter()
            .find(|h| h.harness == "agent-b" && h.event == "SessionStart")
            .unwrap();
        assert_eq!(b_start.matcher, None);
        assert_eq!(b_start.command_label, "acme-sync && acme-context");

        let c_stop = hooks.iter().find(|h| h.harness == "agent-c").unwrap();
        assert_eq!(c_stop.name, None);
        assert_eq!(c_stop.event, "Stop");
        assert_eq!(c_stop.command_label, "acme-stop");
        assert_eq!(c_stop.target, "~/.agent-c/hooks.json");
    }

    #[test]
    fn format_hook_command_label_compacts_shared_prefix() {
        assert_eq!(
            format_hook_command_label("acme sync && acme context"),
            "acme sync/context"
        );
        assert_eq!(
            format_hook_command_label("~/.local/bin/acme-pretool --check"),
            "acme-pretool"
        );
    }
}
