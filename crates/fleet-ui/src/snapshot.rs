use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::{Mutex, Notify, broadcast};
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::probe::{COMBINED_PROBE_SCRIPT, is_upgrade_tool};

pub const STALE_AFTER: Duration = Duration::from_secs(45);
pub const PER_HOST_TIMEOUT: Duration = Duration::from_secs(35);
pub const PR_CACHE_TTL: Duration = Duration::from_secs(60);

const SAFE_SECRET_KEYS: &[&str] = &[
    "provider",
    "account",
    "keychainService",
    "vmEnvFile",
    "vault",
    "vaultId",
    "item",
    "itemId",
    "fields",
];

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

#[derive(Debug, Clone, Deserialize)]
struct RawFleetManifest {
    #[serde(default)]
    versions: BTreeMap<String, Value>,
    #[serde(default)]
    hosts: Map<String, Value>,
    #[serde(default)]
    accounts: BTreeMap<String, RawAccount>,
    #[serde(default, rename = "projectGroups")]
    project_groups: BTreeMap<String, RawProjectGroup>,
    #[serde(default)]
    projects: Map<String, Value>,
    #[serde(default)]
    shell: Option<RawShellConfig>,
}

#[derive(Debug, Clone, Deserialize, Default)]
struct RawAccount {
    #[serde(default)]
    identity: Option<String>,
    #[serde(default)]
    plan: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    label: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum RawProjectGroup {
    List(Vec<String>),
    Obj {
        #[serde(default)]
        hosts: Vec<String>,
    },
}

impl RawProjectGroup {
    fn hosts(&self) -> &[String] {
        match self {
            RawProjectGroup::List(v) => v,
            RawProjectGroup::Obj { hosts } => hosts,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
struct RawShellConfig {
    #[serde(default)]
    default: String,
    #[serde(default)]
    theme: String,
    #[serde(default)]
    plugins: Vec<String>,
}

#[derive(Debug, Clone)]
struct HostInfo {
    name: String,
    ssh: Option<String>,
    role: Option<String>,
    home: String,
    work_dir: String,
    harnesses: Vec<String>,
    accounts: BTreeMap<String, Option<String>>,
    project_dirs: BTreeMap<String, String>,
    hostname: Option<String>,
    exe_gateway: bool,
}

impl HostInfo {
    fn has_harness(&self, name: &str) -> bool {
        self.harnesses.iter().any(|h| h == name)
    }
}

#[derive(Debug, Clone)]
struct ProjectInfo {
    name: String,
    repo: String,
    group: String,
    dest: Option<String>,
    hosts: Vec<String>,
    extra_hosts: Vec<String>,
    path_overrides: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
struct FleetManifest {
    raw: Value,
    host_order: Vec<String>,
    hosts: HashMap<String, HostInfo>,
    project_order: Vec<String>,
    projects: HashMap<String, ProjectInfo>,
    project_groups: BTreeMap<String, RawProjectGroup>,
    accounts: BTreeMap<String, RawAccount>,
    versions: BTreeMap<String, String>,
    shell: Option<RawShellConfig>,
}

impl FleetManifest {
    fn load(path: &Path) -> Result<Self> {
        let data = std::fs::read_to_string(path)
            .with_context(|| format!("read fleet config {}", path.display()))?;
        let raw: Value = serde_json::from_str(&data)
            .with_context(|| format!("parse fleet config {}", path.display()))?;
        let parsed: RawFleetManifest = serde_json::from_value(raw.clone())
            .with_context(|| format!("decode fleet config {}", path.display()))?;

        let mut host_order = Vec::with_capacity(parsed.hosts.len());
        let mut hosts = HashMap::with_capacity(parsed.hosts.len());
        for (name, val) in &parsed.hosts {
            let obj = val.as_object();
            let ssh = obj
                .and_then(|o| o.get("ssh"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let role = obj
                .and_then(|o| o.get("role"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let home = obj
                .and_then(|o| o.get("home"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let work_dir = obj
                .and_then(|o| o.get("workDir"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let harnesses = obj
                .and_then(|o| o.get("harnesses"))
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let accounts = obj
                .and_then(|o| o.get("accounts"))
                .and_then(|v| v.as_object())
                .map(|m| {
                    m.iter()
                        .map(|(k, v)| (k.clone(), v.as_str().map(String::from)))
                        .collect()
                })
                .unwrap_or_default();
            let project_dirs = obj
                .and_then(|o| o.get("projectDirs"))
                .and_then(|v| v.as_object())
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect()
                })
                .unwrap_or_default();
            let hostname = obj
                .and_then(|o| o.get("hostname"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let exe_gateway = obj
                .and_then(|o| o.get("exeGateway"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            host_order.push(name.clone());
            hosts.insert(
                name.clone(),
                HostInfo {
                    name: name.clone(),
                    ssh,
                    role,
                    home,
                    work_dir,
                    harnesses,
                    accounts,
                    project_dirs,
                    hostname,
                    exe_gateway,
                },
            );
        }

        let mut project_order = Vec::with_capacity(parsed.projects.len());
        let mut projects = HashMap::with_capacity(parsed.projects.len());
        for (name, val) in &parsed.projects {
            let obj = val.as_object();
            let repo = obj
                .and_then(|o| o.get("repo"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let group = obj
                .and_then(|o| o.get("group"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let dest = obj
                .and_then(|o| o.get("dest"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let hosts_vec = obj
                .and_then(|o| o.get("hosts"))
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let extra_hosts = obj
                .and_then(|o| o.get("extraHosts"))
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let path_overrides = obj
                .and_then(|o| o.get("hostPaths").or_else(|| o.get("path")))
                .and_then(|v| v.as_object())
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect()
                })
                .unwrap_or_default();

            project_order.push(name.clone());
            projects.insert(
                name.clone(),
                ProjectInfo {
                    name: name.clone(),
                    repo,
                    group,
                    dest,
                    hosts: hosts_vec,
                    extra_hosts,
                    path_overrides,
                },
            );
        }

        let mut versions = BTreeMap::new();
        for section in ["harnesses", "tools"] {
            if let Some(map) = parsed.versions.get(section).and_then(|v| v.as_object()) {
                for (k, v) in map {
                    if let Some(s) = v.as_str() {
                        versions.insert(k.clone(), s.to_string());
                    }
                }
            }
        }
        for (k, v) in parsed.versions {
            if let Some(s) = v.as_str() {
                versions.entry(k).or_insert_with(|| s.to_string());
            }
        }

        Ok(Self {
            raw,
            host_order,
            hosts,
            project_order,
            projects,
            project_groups: parsed.project_groups,
            accounts: parsed.accounts,
            versions,
            shell: parsed.shell,
        })
    }

    fn sanitize_raw(&self) -> Value {
        let mut out = match self.raw.as_object() {
            Some(m) => m.clone(),
            None => return json!({}),
        };
        let mut clean_secrets = Map::new();
        if let Some(raw_secrets) = out.get("secrets").and_then(|v| v.as_object()) {
            for (sid, meta) in raw_secrets {
                let Some(m) = meta.as_object() else {
                    continue;
                };
                let mut entry = Map::new();
                for sk in SAFE_SECRET_KEYS {
                    if let Some(val) = m.get(*sk) {
                        entry.insert((*sk).to_string(), val.clone());
                    }
                }
                clean_secrets.insert(sid.clone(), Value::Object(entry));
            }
        }
        out.insert("secrets".to_string(), Value::Object(clean_secrets));
        Value::Object(out)
    }

    fn cockpit_host(&self) -> Option<&str> {
        self.host_order
            .iter()
            .find(|name| self.hosts[*name].role.as_deref() == Some("cockpit"))
            .or_else(|| self.host_order.first())
            .map(String::as_str)
    }

    fn resolve_local_host(&self, explicit_host: Option<&str>, agents_dir: &Path) -> Result<String> {
        if let Some(eh) = explicit_host
            && !eh.trim().is_empty()
        {
            let eh = eh.trim();
            if self.hosts.contains_key(eh) {
                return Ok(eh.to_string());
            }
            return Err(anyhow!(
                "Unknown host '{eh}'. Valid: {}",
                self.host_order.join(", ")
            ));
        }

        let rev_file = agents_dir.join(".fleet-rev");
        if let Ok(raw) = std::fs::read_to_string(&rev_file)
            && let Ok(v) = serde_json::from_str::<Value>(&raw)
            && let Some(h) = v.get("host").and_then(|x| x.as_str())
            && self.hosts.contains_key(h)
        {
            return Ok(h.to_string());
        }

        if let Ok(out) = std::process::Command::new("hostname").output() {
            let hn = String::from_utf8_lossy(&out.stdout).trim().to_lowercase();
            let short = hn.split('.').next().unwrap_or(&hn);
            for name in &self.host_order {
                let h = &self.hosts[name];
                if let Some(cfg_hn) = &h.hostname {
                    let c = cfg_hn.to_lowercase();
                    if c == hn || c == short {
                        return Ok(name.clone());
                    }
                }
                if name.to_lowercase() == hn || name.to_lowercase() == short {
                    return Ok(name.clone());
                }
            }
        }

        if let Some(cockpit) = self.cockpit_host() {
            return Ok(cockpit.to_string());
        }

        Err(anyhow!("No hosts defined in fleet.json"))
    }

    fn project_hosts(&self, proj: &ProjectInfo) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let base: Vec<&str> = if !proj.hosts.is_empty() {
            proj.hosts.iter().map(String::as_str).collect()
        } else if let Some(grp) = self.project_groups.get(&proj.group) {
            grp.hosts().iter().map(String::as_str).collect()
        } else {
            Vec::new()
        };
        for h in base.into_iter().chain(proj.extra_hosts.iter().map(String::as_str)) {
            if seen.insert(h.to_string()) {
                out.push(h.to_string());
            }
        }
        out
    }

    fn expected_project_dest(&self, proj: &ProjectInfo, h: &HostInfo) -> String {
        let rel = proj
            .path_overrides
            .get(&h.name)
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| proj.dest.as_deref().filter(|s| !s.is_empty()));
        if let Some(p) = rel {
            let expanded = expand_home(p, &h.home);
            if expanded.starts_with('/') || Path::new(&expanded).is_absolute() {
                return expanded;
            }
            let base = if !h.work_dir.is_empty() {
                expand_home(&h.work_dir, &h.home)
            } else {
                h.home.clone()
            };
            let base = base.trim_end_matches('/');
            let rel_clean = expanded.trim_start_matches('/');
            return if base.is_empty() {
                rel_clean.to_string()
            } else {
                format!("{base}/{rel_clean}")
            };
        }
        if let Some(dir) = h.project_dirs.get(&proj.group) {
            return format!("{}/{}", expand_home(dir, &h.home).trim_end_matches('/'), proj.name);
        }
        if !h.work_dir.is_empty() {
            return format!("{}/{}", expand_home(&h.work_dir, &h.home).trim_end_matches('/'), proj.name);
        }
        format!("{}/{}", h.home.trim_end_matches('/'), proj.name)
    }

    fn resolve_account(&self, h: &HostInfo, slot: &str) -> String {
        let Some(Some(acc_id)) = h.accounts.get(slot) else {
            return String::new();
        };
        if acc_id.is_empty() {
            return String::new();
        }
        if let Some(acc) = self.accounts.get(acc_id) {
            let base = acc
                .identity
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| acc.label.as_deref().filter(|s| !s.is_empty()))
                .or_else(|| acc.email.as_deref().filter(|s| !s.is_empty()))
                .or_else(|| acc.user.as_deref().filter(|s| !s.is_empty()));
            if let Some(b) = base {
                let mut label = b.to_string();
                if slot == "pi" && h.exe_gateway {
                    label.push_str(" (+ exe-gw)");
                } else if let Some(plan) = acc.plan.as_deref().filter(|s| !s.is_empty())
                    && (slot == "agy" || slot == "claude")
                {
                    label.push_str(&format!(" [{plan}]"));
                }
                return label;
            }
        }
        acc_id.clone()
    }

    fn validate_basic(&self) -> Vec<String> {
        let mut errors = Vec::new();
        if self.hosts.is_empty() {
            errors.push("no hosts defined".to_string());
        }
        for pname in &self.project_order {
            let proj = &self.projects[pname];
            for h in self.project_hosts(proj) {
                if !self.hosts.contains_key(&h) {
                    errors.push(format!("project {pname} references unknown host {h}"));
                }
            }
        }
        errors
    }
}

fn expand_home(path: &str, home: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        format!("{}/{}", home.trim_end_matches('/'), rest)
    } else if path == "~" {
        home.to_string()
    } else {
        path.to_string()
    }
}

pub fn normalize_repo(origin: &str) -> String {
    let mut s = origin.trim().to_lowercase();
    s = s.trim_end_matches('/').to_string();
    s = s.trim_end_matches(".git").to_string();
    for prefix in [
        "https://github.com/",
        "http://github.com/",
        "https://github.int.exe.xyz/",
        "http://github.int.exe.xyz/",
        "ssh://git@github.com/",
        "git@github.com:",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            return rest.trim_matches('/').to_string();
        }
    }
    s
}

fn local_git_rev(agents_dir: &Path) -> String {
    if agents_dir.join(".git").exists() {
        let sha = std::process::Command::new("git")
            .args(["-C", &agents_dir.to_string_lossy(), "rev-parse", "--short", "HEAD"])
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

async fn run_host_probe(
    host: HostInfo,
    local_name: String,
    expected: Vec<ExpectedProjectItem>,
) -> (String, CombinedBundle) {
    let host_name = host.name.clone();
    let req_json = json!({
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
    cfg: &FleetManifest,
    bundles: &HashMap<String, CombinedBundle>,
) -> Value {
    let mut matrix = Map::new();
    for pname in &cfg.project_order {
        let proj = &cfg.projects[pname];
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
            let ok = disk.is_git && normalize_repo(&disk.origin) == proj.repo.to_lowercase();
            row.insert(hname.clone(), json!(if ok { "ok" } else { "MISS" }));
        }
        matrix.insert(pname.clone(), Value::Object(row));
    }
    Value::Object(matrix)
}

fn compute_project_meta(
    cfg: &FleetManifest,
    bundles: &HashMap<String, CombinedBundle>,
) -> Value {
    let mut meta = Map::new();
    for pname in &cfg.project_order {
        let proj = &cfg.projects[pname];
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

fn compute_doctor_alerts(
    cfg: &FleetManifest,
    status_map: &Map<String, Value>,
    cockpit_rev: &str,
) -> Vec<String> {
    let mut problems = Vec::new();
    for e in cfg.validate_basic() {
        problems.push(format!("[fleet.json] {e}"));
    }
    let cockpit = cfg.cockpit_host();
    for hname in &cfg.host_order {
        let hcfg = &cfg.hosts[hname];
        let Some(d) = status_map.get(hname).and_then(|v| v.as_object()) else {
            problems.push(format!("[{hname}] unreachable: missing"));
            continue;
        };
        if let Some(err_val) = d.get("error") {
            let msg = err_val
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| err_val.to_string());
            problems.push(format!("[{hname}] unreachable: {msg}"));
            continue;
        }
        let rev = d.get("agents_rev").and_then(|v| v.as_str()).unwrap_or("");
        if cfg.host_order.len() > 1
            && let Some(cockpit_name) = cockpit
            && hname != cockpit_name
            && rev != cockpit_rev
        {
            problems.push(format!(
                "[{hname}] config rev {rev} != {cockpit_name} {cockpit_rev} -> run: fleet sync --host {hname}"
            ));
        }
        let versions = d.get("versions").and_then(|v| v.as_object());
        let auth = d.get("auth").and_then(|v| v.as_object());
        let services = d.get("services").and_then(|v| v.as_object());
        let drift: Vec<&str> = d
            .get("drift")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|x| x.as_str()).collect())
            .unwrap_or_default();

        if hcfg.has_harness("agy") {
            let v = versions.and_then(|m| m.get("agy")).and_then(|x| x.as_str()).unwrap_or("");
            if v.is_empty() {
                problems.push(format!("[{hname}] agy (Antigravity) not installed"));
            } else if auth.and_then(|m| m.get("agy")).and_then(|x| x.as_str()) == Some("no") {
                let acct = cfg.resolve_account(hcfg, "agy");
                let hint = if acct.is_empty() { String::new() } else { format!(" ({acct})") };
                problems.push(format!("[{hname}] agy not logged in{hint} -> run: ssh {hname} 'agy login'"));
            }
        }
        if hcfg.has_harness("pi") {
            let v = versions.and_then(|m| m.get("pi")).and_then(|x| x.as_str()).unwrap_or("");
            if v.is_empty() {
                problems.push(format!("[{hname}] pi not installed"));
            } else if auth.and_then(|m| m.get("pi")).and_then(|x| x.as_str()) == Some("no") {
                let acct = cfg.resolve_account(hcfg, "pi");
                let hint = if acct.is_empty() { String::new() } else { format!(" ({acct})") };
                problems.push(format!("[{hname}] pi has no auth{hint}"));
            }
        }
        if hcfg.has_harness("claude")
            && auth.and_then(|m| m.get("claude")).and_then(|x| x.as_str()).unwrap_or("") != "ok"
        {
            let acct = cfg.resolve_account(hcfg, "claude");
            let hint = if acct.is_empty() { String::new() } else { format!(" ({acct})") };
            problems.push(format!("[{hname}] claude not authenticated{hint}"));
        }
        if hcfg.has_harness("paseo")
            && services
                .and_then(|m| m.get("paseo"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .starts_with("down")
        {
            problems.push(format!("[{hname}] paseo daemon is down"));
        }
        if !drift.is_empty() {
            problems.push(format!(
                "[{hname}] config drift ({}) -> run: fleet sync --host {hname}",
                drift.join(", ")
            ));
        }
        if let Some(sh_cfg) = &cfg.shell
            && let Some(sh) = d.get("shell").and_then(|v| v.as_object())
        {
            let got_default = sh.get("default").and_then(|v| v.as_str()).unwrap_or("");
            if !sh_cfg.default.is_empty() && got_default != sh_cfg.default {
                let shown = if got_default.is_empty() { "-" } else { got_default };
                problems.push(format!(
                    "[{hname}] shell {shown} != configured {}",
                    sh_cfg.default
                ));
            }
            let got_theme = sh.get("theme").and_then(|v| v.as_str()).unwrap_or("");
            if !sh_cfg.theme.is_empty() && got_theme != sh_cfg.theme {
                let shown = if got_theme.is_empty() { "-" } else { got_theme };
                problems.push(format!(
                    "[{hname}] shell theme {shown} != configured {}",
                    sh_cfg.theme
                ));
            }
            if !sh_cfg.plugins.is_empty() {
                let have: HashSet<&str> = sh
                    .get("plugins")
                    .and_then(|v| v.as_array())
                    .map(|arr| arr.iter().filter_map(|x| x.as_str()).collect())
                    .unwrap_or_default();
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
        for (tool, want) in &cfg.versions {
            if matches!(tool.as_str(), "paseo" | "pi" | "agy" | "claude" | "rex")
                && !hcfg.has_harness(tool)
            {
                continue;
            }
            let cur = versions
                .and_then(|m| m.get(tool))
                .and_then(|x| x.as_str())
                .unwrap_or("");
            if !cur.is_empty() && cur != want {
                let hint = if is_upgrade_tool(tool) {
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
    let mut names = std::collections::BTreeSet::new();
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

fn build_initial_snapshot(paths: &FleetPaths, explicit_host: Option<&str>) -> Result<Value> {
    let cfg = FleetManifest::load(&paths.fleet_config)?;
    let _ = cfg.resolve_local_host(explicit_host, &paths.agents_dir)?;
    Ok(json!({
        "generatedAt": Value::Null,
        "rev": local_git_rev(&paths.agents_dir),
        "manifest": cfg.sanitize_raw(),
        "status": {},
        "usage": {},
        "projects": {},
        "projectMeta": {},
        "doctor": [],
        "customIcons": discover_custom_icons(&paths.agents_dir),
    }))
}

async fn collect_snapshot(paths: &FleetPaths, explicit_host: Option<&str>) -> Result<Value> {
    let cfg = FleetManifest::load(&paths.fleet_config)?;
    let local_name = cfg.resolve_local_host(explicit_host, &paths.agents_dir)?;

    let mut set = JoinSet::new();
    for hname in &cfg.host_order {
        let h = cfg.hosts[hname].clone();
        let mut expected = Vec::new();
        for pname in &cfg.project_order {
            let proj = &cfg.projects[pname];
            if cfg.project_hosts(proj).iter().any(|th| th == hname) {
                expected.push(ExpectedProjectItem {
                    name: pname.clone(),
                    dest: cfg.expected_project_dest(proj, &h),
                    repo: proj.repo.clone(),
                });
            }
        }
        let loc = local_name.clone();
        set.spawn(async move { run_host_probe(h, loc, expected).await });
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
        "manifest": cfg.sanitize_raw(),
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
            ticker.tick().await; // skip immediate first tick (refresh_notify handles it)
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
        let initial = guard
            .last_completed
            .map(|_| guard.snapshot_json.clone());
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
    fn host_paths_and_relative_dest_resolution() {
        let path = write_temp_manifest(json!({
            "versions": {
                "harnesses": { "agy": "1.6.4", "pi": "1.10.0" },
                "tools": { "node": "26.15.1" },
                "toolsByOs": { "darwin": { "python3": "3.14.11" } }
            },
            "accounts": {
                "agy-a": { "identity": "alice@example.com", "plan": "free", "service": "antigravity" },
                "opencode-a": { "identity": "org-a", "plan": "go", "service": "opencode-go" }
            },
            "hosts": {
                "node-a": { "role": "cockpit", "workDir": "/Users/alice/Work", "harnesses": ["agy", "pi"], "accounts": { "agy": "agy-a" } },
                "node-b": { "workDir": "/Users/alice/agent", "harnesses": ["agy", "pi"], "accounts": { "pi": "opencode-a" } },
                "node-c": { "workDir": "/home/dev/code", "exeGateway": true, "harnesses": ["agy", "pi"], "accounts": { "agy": "agy-a", "pi": "opencode-a" } }
            },
            "projectGroups": { "all": ["node-a", "node-b", "node-c"] },
            "projects": {
                "agents-config": { "group": "all", "hostPaths": { "node-a": "/Users/alice/.agents", "node-b": "personal/agents-config" } },
                "app-mono": { "group": "all", "hostPaths": { "node-a": "org-a/app-mono", "node-b": "org-a/app-mono" } },
                "legacy": { "group": "all", "path": { "node-a": "legacy-dir" } }
            }
        }));

        let cfg = FleetManifest::load(&path).unwrap();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());

        assert_eq!(cfg.cockpit_host(), Some("node-a"));
        assert_eq!(
            cfg.expected_project_dest(&cfg.projects["agents-config"], &cfg.hosts["node-a"]),
            "/Users/alice/.agents"
        );
        assert_eq!(
            cfg.expected_project_dest(&cfg.projects["agents-config"], &cfg.hosts["node-b"]),
            "/Users/alice/agent/personal/agents-config"
        );
        assert_eq!(
            cfg.expected_project_dest(&cfg.projects["app-mono"], &cfg.hosts["node-a"]),
            "/Users/alice/Work/org-a/app-mono"
        );
        assert_eq!(
            cfg.expected_project_dest(&cfg.projects["app-mono"], &cfg.hosts["node-c"]),
            "/home/dev/code/app-mono"
        );
        assert_eq!(
            cfg.expected_project_dest(&cfg.projects["legacy"], &cfg.hosts["node-a"]),
            "/Users/alice/Work/legacy-dir"
        );

        assert_eq!(cfg.versions.get("agy").map(String::as_str), Some("1.6.4"));
        assert_eq!(cfg.versions.get("node").map(String::as_str), Some("26.15.1"));
        assert!(!cfg.versions.contains_key("harnesses"));
        assert!(!cfg.versions.contains_key("tools"));

        assert_eq!(
            cfg.resolve_account(&cfg.hosts["node-c"], "agy"),
            "alice@example.com [free]"
        );
        assert_eq!(
            cfg.resolve_account(&cfg.hosts["node-c"], "pi"),
            "org-a (+ exe-gw)"
        );
        assert_eq!(
            cfg.resolve_account(&cfg.hosts["node-b"], "pi"),
            "org-a"
        );
    }

    #[test]
    fn doctor_alerts_detect_nested_version_drift_and_account_identity() {
        let path = write_temp_manifest(json!({
            "versions": {
                "harnesses": { "agy": "1.6.4" },
                "tools": { "node": "26.15.1" }
            },
            "accounts": {
                "agy-a": { "identity": "alice@example.com", "plan": "free" }
            },
            "hosts": {
                "node-a": { "role": "cockpit", "workDir": "/Users/alice/Work", "harnesses": ["agy"] },
                "node-b": { "workDir": "/Users/alice/agent", "harnesses": ["agy"], "accounts": { "agy": "agy-a" } }
            },
            "projectGroups": {},
            "projects": {}
        }));

        let cfg = FleetManifest::load(&path).unwrap();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());

        let mut status = Map::new();
        status.insert(
            "node-a".to_string(),
            json!({ "agents_rev": "abc123", "versions": { "agy": "1.6.4", "node": "26.15.1" }, "auth": { "agy": "keychain" }, "drift": [] }),
        );
        status.insert(
            "node-b".to_string(),
            json!({ "agents_rev": "def456", "versions": { "agy": "1.6.4", "node": "24.3.0" }, "auth": { "agy": "no" }, "drift": [] }),
        );

        let alerts = compute_doctor_alerts(&cfg, &status, "abc123");
        assert!(alerts.iter().any(|a| a.contains("config rev def456 != node-a abc123")));
        assert!(alerts.iter().any(|a| a.contains("node 24.3.0 != pinned 26.15.1")));
        assert!(alerts.iter().any(|a| a.contains("agy not logged in (alice@example.com [free])")));
    }

    #[test]
    fn minimal_single_host_single_harness_manifest() {
        let path = write_temp_manifest(json!({
            "versions": {
                "harnesses": { "claude": "1.0.0" }
            },
            "hosts": {
                "node-a": { "home": "/Users/alice", "harnesses": ["claude"] }
            },
            "projects": {}
        }));

        let cfg = FleetManifest::load(&path).unwrap();
        let tmp_dir = path.parent().unwrap();
        let local = cfg.resolve_local_host(None, tmp_dir).unwrap();
        let _ = std::fs::remove_dir_all(tmp_dir);

        assert_eq!(cfg.cockpit_host(), Some("node-a"));
        assert_eq!(local, "node-a");
        assert!(cfg.validate_basic().is_empty());

        let mut status = Map::new();
        status.insert(
            "node-a".to_string(),
            json!({ "agents_rev": "abc123", "versions": { "claude": "1.0.0" }, "auth": { "claude": "ok" }, "drift": [] }),
        );
        // Even with a differing cockpit_rev, a single-host fleet skips cross-host rev-drift alerts.
        let alerts = compute_doctor_alerts(&cfg, &status, "other-rev");
        assert!(alerts.is_empty(), "expected no alerts, got: {alerts:?}");

        let bundles = HashMap::new();
        assert_eq!(compute_projects_matrix(&cfg, &bundles), json!({}));
        assert_eq!(compute_project_meta(&cfg, &bundles), json!({}));
    }

    #[test]
    fn custom_icon_name_validation_rejects_traversal() {
        assert!(is_valid_icon_name("app-alpha"));
        assert!(is_valid_icon_name("site.v2_icon"));
        assert!(is_valid_icon_name("tool1"));

        assert!(!is_valid_icon_name(""));
        assert!(!is_valid_icon_name("."));
        assert!(!is_valid_icon_name(".."));
        assert!(!is_valid_icon_name("../fleet"));
        assert!(!is_valid_icon_name("a..b"));
        assert!(!is_valid_icon_name("sub/icon"));
        assert!(!is_valid_icon_name("sub\\icon"));
        assert!(!is_valid_icon_name("icon with space"));
        assert!(!is_valid_icon_name("icon?x=1"));
    }

    #[test]
    fn discover_custom_icons_merges_sorted_unique_svg_and_png() {
        let dir = std::env::temp_dir().join(format!(
            "fleet-icons-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let icons_dir = dir.join("icons");
        let ui_icons_dir = dir.join("ui").join("src").join("icons");
        std::fs::create_dir_all(&icons_dir).unwrap();
        std::fs::create_dir_all(&ui_icons_dir).unwrap();

        std::fs::write(icons_dir.join("beta.png"), b"png").unwrap();
        std::fs::write(icons_dir.join("alpha.svg"), b"<svg/>").unwrap();
        std::fs::write(icons_dir.join("ignore.txt"), b"txt").unwrap();
        std::fs::write(ui_icons_dir.join("alpha.png"), b"dup").unwrap();
        std::fs::write(ui_icons_dir.join("site.v2.svg"), b"<svg/>").unwrap();

        let icons = discover_custom_icons(&dir);
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(icons, vec!["alpha", "beta", "site.v2"]);
    }
}
