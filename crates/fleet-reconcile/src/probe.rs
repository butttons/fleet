use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::git::run_cmd_timeout;

/// A project expected on the local host for git status probing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedProject {
    pub name: String,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_origin: Option<String>,
}

/// Probed git status for a single local project directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectStatus {
    pub name: String,
    pub path: PathBuf,
    pub exists: bool,
    pub is_git: bool,
    pub origin: Option<String>,
    pub branch: Option<String>,
    pub dirty: bool,
    pub head_sha: Option<String>,
}

/// Shell status section of a local host probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellStatus {
    pub default: Option<String>,
    pub version: Option<String>,
    pub theme: Option<String>,
    pub plugins: Vec<String>,
}

/// Deadbolt status section of a local host probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeadboltStatus {
    pub installed: bool,
    pub unlocked: bool,
    pub vaults: Vec<String>,
}

/// Normalized per-harness status for one MCP server (matches `ui/src/domain.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerStatus {
    pub transport: String,
    #[serde(rename = "binOk")]
    pub bin_ok: bool,
    pub harnesses: BTreeMap<String, String>,
}

/// MCP probe section (matches `ui/src/domain.ts`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpStatus {
    pub servers: BTreeMap<String, McpServerStatus>,
}

/// Config sync status for one managed tool on a host (matches `ui/src/domain.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolProbeStatus {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Result of the pure-Rust local host probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalProbeResult {
    pub host_name: String,
    pub os: String,
    pub agents_rev: String,
    pub shell: ShellStatus,
    pub versions: BTreeMap<String, Option<String>>,
    pub auth: BTreeMap<String, String>,
    pub services: BTreeMap<String, String>,
    pub deadbolt: DeadboltStatus,
    pub mcp: McpStatus,
    pub tools: BTreeMap<String, ToolProbeStatus>,
    pub drift: Vec<String>,
    pub projects: Vec<ProjectStatus>,
}

/// Build an augmented PATH matching Go's `ProbeScript` `EXTRA_PATHS`.
pub(crate) fn augmented_path(home: &Path) -> String {
    let mut parts: Vec<String> = vec![
        home.join(".local/bin").to_string_lossy().into_owned(),
        home.join(".opencode/bin").to_string_lossy().into_owned(),
        home.join(".cargo/bin").to_string_lossy().into_owned(),
        home.join("opt/node/bin").to_string_lossy().into_owned(),
        "/opt/homebrew/bin".to_string(),
        "/usr/local/go/bin".to_string(),
        "/usr/local/bin".to_string(),
        "/usr/bin".to_string(),
        "/bin".to_string(),
        home.join(".bun/bin").to_string_lossy().into_owned(),
        home.join(".npm-global/bin").to_string_lossy().into_owned(),
        home.join(".volta/bin").to_string_lossy().into_owned(),
    ];

    let nvm_versions = home.join(".nvm/versions/node");
    if nvm_versions.is_dir()
        && let Ok(entries) = fs::read_dir(&nvm_versions)
    {
        let mut dirs: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        dirs.reverse();
        for d in dirs {
            let b = d.join("bin");
            if b.is_dir() {
                parts.push(b.to_string_lossy().into_owned());
                break;
            }
        }
    }

    if let Ok(cur) = env::var("PATH")
        && !cur.is_empty()
    {
        parts.push(cur);
    }

    parts.join(":")
}

pub(crate) fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
}

pub(crate) fn find_executable(name: &str, path_env: &str) -> Option<PathBuf> {
    for dir in path_env.split(':') {
        if dir.is_empty() {
            continue;
        }
        let cand = Path::new(dir).join(name);
        if is_executable_file(&cand) {
            return Some(cand);
        }
    }
    None
}

/// Resolve a portable MCP stdio command (`~/` path, absolute/relative path, or bare
/// command name looked up via `path_env`) to an executable file path.
pub(crate) fn resolve_mcp_command(cmd: &str, home: &Path, path_env: &str) -> Option<PathBuf> {
    if cmd.is_empty() {
        return None;
    }
    if cmd == "~" || cmd.starts_with("~/") || cmd.contains('/') {
        let expanded = fleet_core::expand_home_path(cmd, home);
        if is_executable_file(&expanded) {
            Some(expanded)
        } else {
            None
        }
    } else {
        find_executable(cmd, path_env)
    }
}

/// Extract the first `major.minor.patch[-prerelease]` token without regex deps.
fn extract_semver(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < len && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i >= len || bytes[i] != b'.' {
            continue;
        }
        i += 1;
        let minor_start = i;
        while i < len && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == minor_start || i >= len || bytes[i] != b'.' {
            continue;
        }
        i += 1;
        let patch_start = i;
        while i < len && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == patch_start {
            continue;
        }
        if i < len && bytes[i] == b'-' {
            let dash = i;
            i += 1;
            let pre_start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'-')
            {
                i += 1;
            }
            if i == pre_start {
                i = dash;
            }
        }
        return Some(line[start..i].to_string());
    }
    None
}

fn first_version(bin_name: &str, args: &[&str], path_env: &str) -> Option<String> {
    let exe = find_executable(bin_name, path_env)?;
    let exe_str = exe.to_string_lossy();
    let out = run_cmd_timeout(
        &exe_str,
        args,
        None,
        &[("PATH", path_env), ("FLEET_GIT_SHIM", "1")],
        Duration::from_secs(4),
    )
    .ok()?;
    let text = if !out.stdout.trim().is_empty() {
        out.stdout.trim()
    } else {
        out.stderr.trim()
    };
    if text.is_empty() {
        return Some("installed".to_string());
    }
    let line = text.lines().next().unwrap_or("").trim();
    if let Some(ver) = extract_semver(line) {
        Some(ver)
    } else {
        let truncated: String = line.chars().take(20).collect();
        Some(truncated)
    }
}

fn probe_agents_rev(agents_dir: &Path, path_env: &str) -> String {
    if agents_dir.join(".git").exists()
        && let Ok(rev_out) = run_cmd_timeout(
            "git",
            &["rev-parse", "--short", "HEAD"],
            Some(agents_dir),
            &[("PATH", path_env), ("FLEET_GIT_SHIM", "1")],
            Duration::from_secs(4),
        )
        && rev_out.success
    {
        let sha = rev_out.stdout.trim();
        if !sha.is_empty() {
            let dirty = run_cmd_timeout(
                "git",
                &["status", "--porcelain"],
                Some(agents_dir),
                &[("PATH", path_env), ("FLEET_GIT_SHIM", "1")],
                Duration::from_secs(4),
            )
            .is_ok_and(|s| s.success && !s.stdout.trim().is_empty());
            return if dirty {
                format!("{sha}*")
            } else {
                sha.to_string()
            };
        }
    }

    let rev_file = agents_dir.join(".fleet-rev");
    if let Ok(raw) = fs::read_to_string(&rev_file) {
        if let Ok(val) = serde_json::from_str::<Value>(&raw)
            && let Some(r) = val.get("rev").and_then(Value::as_str)
        {
            return r.to_string();
        }
        let s: String = raw.trim().chars().take(16).collect();
        if !s.is_empty() {
            return s;
        }
    }

    "untracked".to_string()
}

fn probe_agy_auth(home: &Path, path_env: &str) -> String {
    if find_executable("agy", path_env).is_none() {
        return "-".to_string();
    }
    let cli_dir = home.join(".gemini/antigravity-cli");
    for tok in [
        "antigravity-oauth-token-unified",
        "oauth_creds.json",
        "google_accounts.json",
    ] {
        let p = cli_dir.join(tok);
        if let Ok(meta) = fs::metadata(&p)
            && meta.len() > 0
        {
            return "ok".to_string();
        }
    }
    if cfg!(target_os = "macos") && cli_dir.join("installation_id").exists() {
        return "keychain".to_string();
    }
    "no".to_string()
}

fn probe_pi_auth(home: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    let auth_file = home.join(".pi/agent/auth.json");
    if let Ok(raw) = fs::read_to_string(&auth_file)
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
        && let Some(obj) = val.as_object()
    {
        let mut keys: Vec<&String> = obj
            .iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, _)| k)
            .collect();
        keys.sort();
        for k in keys {
            parts.push(k.clone());
        }
    }
    if home.join(".pi/agent/exe-dev-llm-integration.json").exists() {
        parts.push("exe-gw".to_string());
    }
    if parts.is_empty() {
        "no".to_string()
    } else {
        parts.join("+")
    }
}

fn probe_claude_auth(home: &Path, path_env: &str) -> String {
    if find_executable("claude", path_env).is_none() {
        return "-".to_string();
    }
    let cj = home.join(".claude.json");
    if let Ok(raw) = fs::read_to_string(&cj)
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
        && (val.get("oauthAccount").is_some_and(|v| !v.is_null())
            || val.get("userID").is_some_and(|v| !v.is_null()))
    {
        return "ok".to_string();
    }
    "no".to_string()
}

fn probe_eas_auth(home: &Path) -> String {
    let p = home.join(".expo/state.json");
    if let Ok(raw) = fs::read_to_string(&p)
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
        && let Some(auth) = val.get("auth").and_then(Value::as_object)
        && let Some(secret) = auth.get("sessionSecret").and_then(Value::as_str)
        && !secret.is_empty()
    {
        if let Some(username) = auth.get("username").and_then(Value::as_str)
            && !username.is_empty()
        {
            return username.to_string();
        }
        return "ok".to_string();
    }
    "no".to_string()
}

fn expand_home_path(raw: &str, home: &Path) -> PathBuf {
    fleet_core::expand_home_path(raw, home)
}

fn load_mcp_servers(path: &Path) -> Map<String, Value> {
    let Ok(raw) = fs::read_to_string(path) else {
        return Map::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return Map::new();
    };
    val.get("mcpServers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// Probe MCP server transport, binary availability, and live status across all harnesses
/// declaring `mcpTarget` in `fleet.json`.
/// Never records or prints secret values, env vars, headers, or command args.
pub fn probe_mcp(home: &Path, agents_dir: &Path, path_env: &str) -> McpStatus {
    probe_mcp_for_host(home, agents_dir, "", path_env)
}

/// Host-aware MCP probe respecting `hosts.<host_name>.harnesses` and optional per-server
/// `hosts` scoping in `mcp.json`.
/// Never records or prints secret values, env vars, headers, or command args.
pub fn probe_mcp_for_host(
    home: &Path,
    agents_dir: &Path,
    host_name: &str,
    path_env: &str,
) -> McpStatus {
    let raw_canonical = load_mcp_servers(&agents_dir.join("mcp.json"));
    let mut canonical = Map::new();
    let mut excluded_canonical = BTreeSet::new();
    for (name, spec) in &raw_canonical {
        let hosts_scope = spec.as_object().and_then(|o| o.get("hosts"));
        if fleet_core::matches_mcp_host_scope(hosts_scope, host_name) {
            canonical.insert(name.clone(), spec.clone());
        } else {
            excluded_canonical.insert(name.clone());
        }
    }

    let mut harness_cfgs: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    if let Ok(cfg) = fleet_core::FleetConfig::load(agents_dir.join("fleet.json")) {
        let host_cfg = if !host_name.is_empty() {
            cfg.hosts.get(host_name)
        } else {
            None
        };
        for (hname, hval) in &cfg.harness {
            if let Some(h) = host_cfg
                && !h.harnesses.is_empty()
                && !h.has_harness(hname)
            {
                continue;
            }
            if let Some(target) = hval
                .get("mcpTarget")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let path = expand_home_path(target, home);
                harness_cfgs.insert(hname.clone(), load_mcp_servers(&path));
            }
        }
    }

    let mut all_names = BTreeSet::new();
    for k in canonical.keys() {
        all_names.insert(k.clone());
    }
    for map in harness_cfgs.values() {
        for k in map.keys() {
            if !excluded_canonical.contains(k) {
                all_names.insert(k.clone());
            }
        }
    }

    let mut servers = BTreeMap::new();
    for name in &all_names {
        let spec = canonical
            .get(name)
            .or_else(|| harness_cfgs.values().find_map(|m| m.get(name)))
            .and_then(Value::as_object);

        let is_http = spec.is_some_and(|s| {
            s.get("url")
                .and_then(Value::as_str)
                .is_some_and(|u| !u.is_empty())
                || s.get("serverUrl")
                    .and_then(Value::as_str)
                    .is_some_and(|u| !u.is_empty())
        });

        let (transport, bin_ok) = if is_http {
            ("http".to_string(), true)
        } else {
            let cmd = spec
                .and_then(|s| s.get("command"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let ok = resolve_mcp_command(cmd, home, path_env).is_some();
            ("stdio".to_string(), ok)
        };

        let mut harnesses = BTreeMap::new();
        for (hname, hmap) in &harness_cfgs {
            if hmap.contains_key(name) {
                harnesses.insert(hname.clone(), "enabled".to_string());
            }
        }

        servers.insert(
            name.clone(),
            McpServerStatus {
                transport,
                bin_ok,
                harnesses,
            },
        );
    }

    let pi_has = harness_cfgs.get("pi").is_some_and(|m| !m.is_empty());
    let agy_has = harness_cfgs.get("agy").is_some_and(|m| !m.is_empty());
    let claude_has = harness_cfgs.get("claude").is_some_and(|m| !m.is_empty());

    let (pi_updates, agy_updates, claude_updates) = thread::scope(|s| {
        let h_pi = s.spawn(|| {
            let mut updates: Vec<(String, String)> = Vec::new();
            if !pi_has {
                return updates;
            }
            let Some(exe) = find_executable("pi", path_env) else {
                return updates;
            };
            let exe_str = exe.to_string_lossy();
            if let Ok(out) = run_cmd_timeout(
                &exe_str,
                &["mcp", "list", "--json"],
                None,
                &[("PATH", path_env)],
                Duration::from_secs(8),
            ) && out.success
                && !out.stdout.trim().is_empty()
                && let Ok(val) = serde_json::from_str::<Value>(&out.stdout)
                && let Some(rows) = val.get("servers").and_then(Value::as_array)
            {
                for row in rows {
                    let Some(nm) = row.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    if !all_names.contains(nm) {
                        continue;
                    }
                    let st = row
                        .get("state")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_lowercase();
                    let mapped = match st.as_str() {
                        "connected" => "ok",
                        "needs-auth" => "auth",
                        "" => continue,
                        _ => "err",
                    };
                    updates.push((nm.to_string(), mapped.to_string()));
                }
            }
            updates
        });

        let h_agy = s.spawn(|| {
            let mut updates: Vec<(String, String)> = Vec::new();
            if !agy_has {
                return updates;
            }
            let Some(exe) = find_executable("agy", path_env) else {
                return updates;
            };
            let exe_str = exe.to_string_lossy();
            if let Ok(out) = run_cmd_timeout(
                &exe_str,
                &["mcp", "list"],
                None,
                &[("PATH", path_env)],
                Duration::from_secs(5),
            ) && out.success
                && !out.stdout.trim().is_empty()
            {
                for line in out.stdout.lines().skip(1) {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if parts.len() >= 3 && all_names.contains(parts[0]) {
                        let mapped = if parts[2].eq_ignore_ascii_case("disabled") {
                            "disabled"
                        } else {
                            "enabled"
                        };
                        updates.push((parts[0].to_string(), mapped.to_string()));
                    }
                }
            }
            updates
        });

        let h_claude = s.spawn(|| {
            let mut updates: Vec<(String, String)> = Vec::new();
            if !claude_has {
                return updates;
            }
            let Some(exe) = find_executable("claude", path_env) else {
                return updates;
            };
            let exe_str = exe.to_string_lossy();
            if let Ok(out) = run_cmd_timeout(
                &exe_str,
                &["mcp", "list"],
                Some(home),
                &[("PATH", path_env)],
                Duration::from_secs(8),
            ) && out.success
                && !out.stdout.trim().is_empty()
            {
                for line in out.stdout.lines() {
                    if !line.contains(':') || line.starts_with("Checking ") {
                        continue;
                    }
                    let Some((nm, _)) = line.split_once(':') else {
                        continue;
                    };
                    let nm = nm.trim();
                    if !all_names.contains(nm) {
                        continue;
                    }
                    let low = line.to_lowercase();
                    let mapped = if low.contains("connected") {
                        "ok"
                    } else if low.contains("not checked") || low.contains("not trusted") {
                        "untrusted"
                    } else if low.contains("needs auth") || low.contains("auth") {
                        "auth"
                    } else if low.contains("failed")
                        || low.contains("error")
                        || low.contains("disconnected")
                    {
                        "err"
                    } else {
                        continue;
                    };
                    updates.push((nm.to_string(), mapped.to_string()));
                }
            }
            updates
        });

        (
            h_pi.join().unwrap_or_default(),
            h_agy.join().unwrap_or_default(),
            h_claude.join().unwrap_or_default(),
        )
    });

    for (nm, st) in pi_updates {
        if let Some(entry) = servers.get_mut(&nm) {
            entry.harnesses.insert("pi".to_string(), st);
        }
    }
    for (nm, st) in agy_updates {
        if let Some(entry) = servers.get_mut(&nm) {
            entry.harnesses.insert("agy".to_string(), st);
        }
    }
    for (nm, st) in claude_updates {
        if let Some(entry) = servers.get_mut(&nm) {
            entry.harnesses.insert("claude".to_string(), st);
        }
    }

    McpStatus { servers }
}

/// Pure-Rust SHA-256 (FIPS 180-4) returning lowercase hex. Zero external dependencies.
pub(crate) fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];

    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        hex.push_str(&format!("{word:08x}"));
    }
    hex
}

fn toml_has_key(raw: &str, key: &str) -> bool {
    for line in raw.lines() {
        let trimmed = line.trim_start();
        if let Some((lhs, _)) = trimmed.split_once('=')
            && lhs.trim() == key
        {
            return true;
        }
    }
    false
}

/// Probe every host-scoped tool declared in `agents_dir/fleet.json` (`tools` section).
/// Filters by `fleet_core::matches_host_scope` at both tool and file level so host-scoped
/// tools never report `missing` on other hosts. Never prints secret values.
pub fn probe_tools(
    home: &Path,
    agents_dir: &Path,
    host_name: &str,
) -> BTreeMap<String, ToolProbeStatus> {
    let mut out = BTreeMap::new();
    let fj_path = agents_dir.join("fleet.json");
    let Ok(fj_raw) = fs::read_to_string(&fj_path) else {
        return out;
    };
    let Ok(cfg) = serde_json::from_str::<Value>(&fj_raw) else {
        return out;
    };
    let Some(tools) = cfg.get("tools").and_then(Value::as_object) else {
        return out;
    };

    for (name, spec) in tools {
        if !fleet_core::matches_host_scope(spec.get("hosts"), host_name) {
            continue;
        }
        let files = spec
            .get("files")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut state = "ok".to_string();
        let mut detail: Option<String> = None;

        for f in files {
            if let Some(file_hosts) = f.get("hosts")
                && !file_hosts.is_null()
                && !fleet_core::matches_host_scope(Some(file_hosts), host_name)
            {
                continue;
            }
            let target_raw = f.get("target").and_then(Value::as_str).unwrap_or("");
            let target = expand_home_path(target_raw, home);
            if !target.exists() {
                state = "missing".to_string();
                detail = Some(target_raw.to_string());
                break;
            }

            if let Some(mode_str) = f.get("mode").and_then(Value::as_str).filter(|s| !s.is_empty())
                && let Ok(want_mode) = u32::from_str_radix(mode_str, 8)
                && let Ok(meta) = fs::metadata(&target)
            {
                let have_mode = meta.permissions().mode() & 0o777;
                if have_mode != want_mode {
                    state = "drifted".to_string();
                    detail = Some(format!("mode 0o{have_mode:o} != {mode_str}"));
                    break;
                }
            }

            let fmt = f.get("format").and_then(Value::as_str).unwrap_or("");
            match fmt {
                "file" => {
                    let src_rel = f.get("source").and_then(Value::as_str).unwrap_or("");
                    if !src_rel.is_empty() {
                        let src = agents_dir.join(src_rel);
                        if src.is_file()
                            && let (Ok(b1), Ok(b2)) = (fs::read(&src), fs::read(&target))
                            && sha256_hex(&b1) != sha256_hex(&b2)
                        {
                            state = "drifted".to_string();
                            detail = Some("hash mismatch".to_string());
                            break;
                        }
                    }
                }
                "json" | "json-merge" => {
                    let ok = fs::read_to_string(&target)
                        .ok()
                        .and_then(|s| serde_json::from_str::<Value>(&s).ok());
                    match ok {
                        None => {
                            state = "drifted".to_string();
                            detail = Some("invalid json".to_string());
                            break;
                        }
                        Some(Value::Null) => {
                            state = "drifted".to_string();
                            detail = Some("empty json".to_string());
                            break;
                        }
                        Some(Value::Array(a)) if a.is_empty() => {
                            state = "drifted".to_string();
                            detail = Some("empty json".to_string());
                            break;
                        }
                        Some(Value::Object(o)) if o.is_empty() => {
                            state = "drifted".to_string();
                            detail = Some("empty json".to_string());
                            break;
                        }
                        Some(_) => {}
                    }
                }
                "toml" | "toml-merge" => {
                    let raw = fs::read_to_string(&target).unwrap_or_default();
                    if let Some(content) = f.get("content").and_then(Value::as_object) {
                        for k in content.keys() {
                            if !toml_has_key(&raw, k) {
                                state = "drifted".to_string();
                                detail = Some(format!("missing key {k}"));
                                break;
                            }
                        }
                        if state != "ok" {
                            break;
                        }
                    }
                }
                _ => {}
            }
        }

        out.insert(name.clone(), ToolProbeStatus { status: state, detail });
    }

    out
}

fn probe_paseo_service(home: &Path, path_env: &str) -> String {
    let running = run_cmd_timeout(
        "pgrep",
        &["-f", "paseo"],
        None,
        &[("PATH", path_env)],
        Duration::from_secs(3),
    )
    .is_ok_and(|o| o.success && !o.stdout.trim().is_empty());

    let cfg = home.join(".paseo/config.json");
    let cfg_exists = cfg.exists();
    let n_prof = fs::read_to_string(&cfg)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| {
            v.get("daemon")
                .and_then(|d| d.get("agentProfiles"))
                .and_then(Value::as_array)
                .map(|a| a.len())
        })
        .unwrap_or(0);

    if running {
        format!("up({n_prof}p)")
    } else if cfg_exists {
        format!("down({n_prof}p)")
    } else {
        "-".to_string()
    }
}

fn probe_rex_service(path_env: &str) -> String {
    let Some(exe) = find_executable("rex", path_env) else {
        return "-".to_string();
    };
    let exe_str = exe.to_string_lossy();
    let Ok(out) = run_cmd_timeout(
        &exe_str,
        &["server", "status"],
        None,
        &[("PATH", path_env)],
        Duration::from_secs(4),
    ) else {
        return "off".to_string();
    };
    let text = format!("{}\n{}", out.stdout, out.stderr).to_lowercase();
    if text.contains("tailscale") && text.contains("running") {
        "ts:ok".to_string()
    } else if out.success && text.contains("running") {
        "local".to_string()
    } else {
        "off".to_string()
    }
}

/// Extract the first `major.minor[.patch][-prerelease]` token without regex deps.
fn extract_version_short(line: &str) -> Option<String> {
    if let Some(v) = extract_semver(line) {
        return Some(v);
    }
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < len && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i >= len || bytes[i] != b'.' {
            continue;
        }
        i += 1;
        let minor_start = i;
        while i < len && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == minor_start {
            continue;
        }
        return Some(line[start..i].to_string());
    }
    None
}

fn probe_shell(home: &Path, path_env: &str) -> ShellStatus {
    let login_shell = env::var("SHELL")
        .ok()
        .and_then(|s| Path::new(&s).file_name().map(|n| n.to_string_lossy().into_owned()))
        .filter(|s| !s.is_empty());

    let version = login_shell.as_deref().and_then(|sh| {
        let exe = find_executable(sh, path_env)?;
        let exe_str = exe.to_string_lossy();
        let out = run_cmd_timeout(
            &exe_str,
            &["--version"],
            None,
            &[("PATH", path_env), ("FLEET_GIT_SHIM", "1")],
            Duration::from_secs(4),
        )
        .ok()?;
        let text = if !out.stdout.trim().is_empty() {
            out.stdout.trim()
        } else {
            out.stderr.trim()
        };
        let line = text.lines().next().unwrap_or("").trim();
        if line.is_empty() {
            None
        } else {
            extract_version_short(line).or_else(|| Some(line.chars().take(20).collect()))
        }
    });

    let mut theme = None;
    let mut plugins = Vec::new();
    let zshrc = home.join(".zshrc");
    if login_shell.as_deref() == Some("zsh")
        && let Ok(content) = fs::read_to_string(&zshrc)
    {
        let mut in_plugins = false;
        let mut plugin_buf = Vec::new();
        for raw in content.lines() {
            let stripped = raw.trim();
            if !in_plugins {
                if let Some(rest) = stripped.strip_prefix("ZSH_THEME=") {
                    let val = rest
                        .split('#')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .trim_matches('"')
                        .trim_matches('\'');
                    if !val.is_empty() {
                        theme = Some(val.to_string());
                    }
                } else if let Some(rest) = stripped.strip_prefix("plugins=(") {
                    if let Some((inner, _)) = rest.split_once(')') {
                        plugins = inner
                            .split_whitespace()
                            .map(|p| p.trim_matches('"').trim_matches('\'').to_string())
                            .filter(|p| !p.is_empty())
                            .collect();
                    } else {
                        in_plugins = true;
                        plugin_buf.push(rest.split('#').next().unwrap_or("").to_string());
                    }
                }
            } else if let Some((before, _)) = stripped.split_once(')') {
                plugin_buf.push(before.to_string());
                let inner = plugin_buf.join(" ");
                plugins = inner
                    .split_whitespace()
                    .map(|p| p.trim_matches('"').trim_matches('\'').to_string())
                    .filter(|p| !p.is_empty())
                    .collect();
                in_plugins = false;
            } else {
                plugin_buf.push(stripped.split('#').next().unwrap_or("").to_string());
            }
        }
    }

    ShellStatus {
        default: login_shell,
        version,
        theme,
        plugins,
    }
}

fn probe_deadbolt(path_env: &str) -> DeadboltStatus {
    let Some(exe) = find_executable("deadbolt", path_env) else {
        return DeadboltStatus {
            installed: false,
            unlocked: false,
            vaults: Vec::new(),
        };
    };
    let exe_str = exe.to_string_lossy();
    let mut unlocked = false;
    let mut vaults: Vec<String> = Vec::new();

    if let Ok(out) = run_cmd_timeout(
        &exe_str,
        &["status", "--json"],
        None,
        &[("PATH", path_env)],
        Duration::from_secs(6),
    ) && out.success
        && let Ok(val) = serde_json::from_str::<Value>(&out.stdout)
        && let Some(st) = val.get("status")
    {
        unlocked = st.get("unlocked").and_then(Value::as_bool).unwrap_or(false);
        if let Some(arr) = st.get("vaults").and_then(Value::as_array) {
            for v in arr {
                if let Some(name) = v.get("name").and_then(Value::as_str)
                    && !name.is_empty()
                {
                    vaults.push(name.to_string());
                }
            }
        }
    }

    if let Ok(out) = run_cmd_timeout(
        &exe_str,
        &["vault", "ls"],
        None,
        &[("PATH", path_env)],
        Duration::from_secs(6),
    ) && out.success
        && !out.stdout.trim().is_empty()
    {
        let ls_vaults: Vec<String> = out
            .stdout
            .lines()
            .filter_map(|line| line.split_whitespace().next().map(ToString::to_string))
            .collect();
        if !ls_vaults.is_empty() {
            vaults = ls_vaults;
        }
    }

    vaults.sort();
    vaults.dedup();
    DeadboltStatus {
        installed: true,
        unlocked,
        vaults,
    }
}

fn check_drift(home: &Path, agents_dir: &Path, host_name: &str) -> Vec<String> {
    let mut issues = Vec::new();
    let cfg = fleet_core::FleetConfig::load(agents_dir.join("fleet.json")).ok();
    let host_cfg = cfg.as_ref().and_then(|c| c.hosts.get(host_name));

    let canonical = agents_dir.join("SYSTEM.md");
    if !canonical.exists() {
        issues.push("missing SYSTEM.md".to_string());
    } else if let Some(ref c) = cfg {
        for (hname, hval) in &c.harness {
            if let Some(h) = host_cfg
                && !h.has_harness(hname)
            {
                continue;
            }
            if let Some(target_raw) = hval
                .get("instructionsTarget")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let t = expand_home_path(target_raw, home);
                let ok = fs::symlink_metadata(&t)
                    .map(|m| m.file_type().is_symlink())
                    .unwrap_or(false)
                    && fs::read_link(&t).ok().as_deref() == Some(canonical.as_path());
                if !ok && let Some(name) = t.file_name().and_then(|n| n.to_str()) {
                    issues.push(format!("link:{name}"));
                }
            }
        }
    }

    let pi_enabled = host_cfg.map(|h| h.has_harness("pi")).unwrap_or(true);
    if pi_enabled
        && let Some(pi_c) = cfg.as_ref().and_then(|c| c.harness.get("pi"))
    {
        let want_p = pi_c.get("defaultProvider").and_then(Value::as_str);
        let want_m = pi_c.get("defaultModel").and_then(Value::as_str);
        if want_p.is_some() || want_m.is_some() {
            let settings_target = pi_c
                .get("settingsTarget")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("~/.pi/agent/settings.json");
            let pi_settings = expand_home_path(settings_target, home);
            if pi_settings.exists() {
                match fs::read_to_string(&pi_settings)
                    .ok()
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                {
                    Some(d) => {
                        let got_p = d.get("defaultProvider").and_then(Value::as_str);
                        let got_m = d.get("defaultModel").and_then(Value::as_str);
                        let p_mismatch = want_p.is_some() && got_p != want_p;
                        let m_mismatch = want_m.is_some() && got_m != want_m;
                        if p_mismatch || m_mismatch {
                            issues.push("pi-model".to_string());
                        }
                    }
                    None => issues.push("pi-json".to_string()),
                }
            }
        }
    }

    issues
}

fn probe_project(proj: &ExpectedProject, path_env: &str) -> ProjectStatus {
    let exists = proj.path.exists();
    let is_git = exists && proj.path.join(".git").exists();
    if !is_git {
        return ProjectStatus {
            name: proj.name.clone(),
            path: proj.path.clone(),
            exists,
            is_git: false,
            origin: None,
            branch: None,
            dirty: false,
            head_sha: None,
        };
    }

    let envs = [("PATH", path_env), ("FLEET_GIT_SHIM", "1")];
    let origin = run_cmd_timeout(
        "git",
        &["remote", "get-url", "origin"],
        Some(&proj.path),
        &envs,
        Duration::from_secs(4),
    )
    .ok()
    .filter(|o| o.success && !o.stdout.trim().is_empty())
    .map(|o| o.stdout.trim().to_string());

    let branch = run_cmd_timeout(
        "git",
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        Some(&proj.path),
        &envs,
        Duration::from_secs(4),
    )
    .ok()
    .filter(|o| o.success && !o.stdout.trim().is_empty())
    .map(|o| o.stdout.trim().to_string());

    let dirty = run_cmd_timeout(
        "git",
        &["status", "--porcelain"],
        Some(&proj.path),
        &envs,
        Duration::from_secs(4),
    )
    .is_ok_and(|o| o.success && !o.stdout.trim().is_empty());

    let head_sha = run_cmd_timeout(
        "git",
        &["rev-parse", "--short", "HEAD"],
        Some(&proj.path),
        &envs,
        Duration::from_secs(4),
    )
    .ok()
    .filter(|o| o.success && !o.stdout.trim().is_empty())
    .map(|o| o.stdout.trim().to_string());

    ProjectStatus {
        name: proj.name.clone(),
        path: proj.path.clone(),
        exists: true,
        is_git: true,
        origin,
        branch,
        dirty,
        head_sha,
    }
}

fn current_os() -> String {
    if cfg!(target_os = "macos") {
        "darwin".to_string()
    } else {
        std::env::consts::OS.to_string()
    }
}

/// Probe the local host in pure Rust (no Python subprocess).
pub fn probe_local_host(
    agents_dir: &Path,
    host_name: &str,
    expected_projects: &[ExpectedProject],
) -> LocalProbeResult {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));
    let path_env = augmented_path(&home);
    let os = current_os();

    let agents_rev = probe_agents_rev(agents_dir, &path_env);

    let probe_targets = fleet_core::FleetConfig::load(agents_dir.join("fleet.json"))
        .map(|cfg| cfg.all_probe_targets(&os))
        .unwrap_or_default();

    let mut versions = BTreeMap::new();
    for (tool, args) in probe_targets {
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        versions.insert(tool.clone(), first_version(&tool, &arg_refs, &path_env));
    }

    let mut auth = BTreeMap::new();
    auth.insert("agy".to_string(), probe_agy_auth(&home, &path_env));
    auth.insert("pi".to_string(), probe_pi_auth(&home));
    auth.insert("claude".to_string(), probe_claude_auth(&home, &path_env));
    auth.insert("eas".to_string(), probe_eas_auth(&home));

    let mut services = BTreeMap::new();
    services.insert("paseo".to_string(), probe_paseo_service(&home, &path_env));
    services.insert("rex".to_string(), probe_rex_service(&path_env));

    let shell = probe_shell(&home, &path_env);
    let deadbolt = probe_deadbolt(&path_env);
    let mcp = probe_mcp_for_host(&home, agents_dir, host_name, &path_env);
    let tools = probe_tools(&home, agents_dir, host_name);
    let drift = check_drift(&home, agents_dir, host_name);

    let projects = expected_projects
        .iter()
        .map(|p| probe_project(p, &path_env))
        .collect();

    LocalProbeResult {
        host_name: host_name.to_string(),
        os,
        agents_rev,
        shell,
        versions,
        auth,
        services,
        deadbolt,
        mcp,
        tools,
        drift,
        projects,
    }
}
