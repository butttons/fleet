//! Parallel SSH rsync replication of `~/.agents` to remote fleet hosts.
//!
//! Ports `Run` / `syncRemote` from `cli/internal/sync/sync.go` and SSH helpers
//! from `cli/internal/ssh/ssh.go`.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::git::run_cmd_timeout;

/// Default SSH flags matching Go's `ssh.DefaultOpts`.
pub const SSH_DEFAULT_OPTS: &[&str] = &["-o", "ConnectTimeout=5", "-o", "BatchMode=yes"];

/// Files synchronized from `~/.agents` to each remote host.
pub const SYNC_FILES: &[&str] = &[
    "SYSTEM.md",
    "AGENTS.md",
    "fleet.json",
    "fleet.schema.json",
    "secrets.json",
    "secrets.schema.json",
    "mcp.json",
    ".fleet-rev",
];

/// Outcome of syncing one remote host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSyncResult {
    pub host: String,
    pub ok: bool,
    pub output: String,
}

/// Single-quote a string for POSIX shells.
pub fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn run_ssh(ssh_host: &str, remote_cmd: &str, timeout: Duration) -> (bool, String, String) {
    let mut args = Vec::with_capacity(SSH_DEFAULT_OPTS.len() + 2);
    args.extend_from_slice(SSH_DEFAULT_OPTS);
    args.push(ssh_host);
    args.push(remote_cmd);
    match run_cmd_timeout("ssh", &args, None, &[], timeout) {
        Ok(out) => (
            out.success && !out.timed_out,
            out.stdout,
            if out.timed_out {
                "command timed out".to_string()
            } else {
                out.stderr
            },
        ),
        Err(err) => (false, String::new(), err.to_string()),
    }
}

fn run_rsync(args: &[String], timeout: Duration) -> (bool, String) {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    match run_cmd_timeout("rsync", &refs, None, &[], timeout) {
        Ok(out) => {
            if out.success && !out.timed_out {
                (true, out.stdout)
            } else if out.timed_out {
                (false, "rsync timed out".to_string())
            } else {
                (false, out.combined_trimmed())
            }
        }
        Err(err) => (false, err.to_string()),
    }
}

fn local_only_skills(agents_dir: &Path) -> Vec<String> {
    let path = agents_dir.join("fleet.json");
    let Ok(cfg) = fleet_core::FleetConfig::load(path) else {
        return Vec::new();
    };
    cfg.skills.map(|s| s.local_only).unwrap_or_default()
}

fn local_only_tools(agents_dir: &Path) -> Vec<String> {
    let path = agents_dir.join("fleet.json");
    let Ok(cfg) = fleet_core::FleetConfig::load(path) else {
        return Vec::new();
    };
    cfg.tools_local_only
}

fn dir_exclude_args(local_only: &[String]) -> Vec<String> {
    let mut args = vec![
        "--exclude".to_string(),
        ".DS_Store".to_string(),
        "--exclude".to_string(),
        "__pycache__".to_string(),
    ];
    for entry in local_only {
        let trimmed = entry.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            args.push("--exclude".to_string());
            args.push(format!("{trimmed}/"));
        }
    }
    args
}

/// Synchronize `~/.agents` to a single remote host over SSH + rsync.
///
/// Mirrors `syncRemote` in `cli/internal/sync/sync.go`.
pub fn sync_remote(agents_dir: &Path, host_name: &str, ssh_host: &str) -> RemoteSyncResult {
    let prep = "mkdir -p ~/.agents ~/.local/bin && \
        for f in AGENTS.md skills; do \
          [ -L ~/.agents/$f ] && rm -f ~/.agents/$f; \
        done; \
        rm -f ~/.agents/fleet.py ~/.agents/sync.py ~/.agents/sync.py.bak-pre-symlink \
        ~/.agents/versions.json ~/.agents/paseo-profiles.json ~/.agents/projects.json";
    let (prep_ok, _, prep_err) = run_ssh(ssh_host, prep, Duration::from_secs(15));
    if !prep_ok {
        return RemoteSyncResult {
            host: host_name.to_string(),
            ok: false,
            output: format!("prep failed: {}", prep_err.trim()),
        };
    }

    let ssh_e = format!("ssh {}", SSH_DEFAULT_OPTS.join(" "));

    // 1. Sync top-level manifest and instruction files.
    let mut file_args = vec!["-az".to_string(), "-e".to_string(), ssh_e.clone()];
    for f in SYNC_FILES {
        let fp = agents_dir.join(f);
        if fp.exists() {
            file_args.push(fp.to_string_lossy().into_owned());
        }
    }
    file_args.push(format!("{ssh_host}:~/.agents/"));
    let (files_ok, files_out) = run_rsync(&file_args, Duration::from_secs(60));
    if !files_ok {
        return RemoteSyncResult {
            host: host_name.to_string(),
            ok: false,
            output: format!("rsync files failed: {}", files_out.trim()),
        };
    }

    // 2. Sync skills/ directory (excluding skills.localOnly from fleet.json).
    let skills_dir = agents_dir.join("skills");
    if skills_dir.is_dir() {
        let local_only = local_only_skills(agents_dir);
        let mut skill_args = vec!["-azL".to_string(), "--delete".to_string()];
        skill_args.extend(dir_exclude_args(&local_only));
        skill_args.extend([
            "-e".to_string(),
            ssh_e.clone(),
            format!("{}/", skills_dir.display()),
            format!("{ssh_host}:~/.agents/skills/"),
        ]);
        let (skills_ok, skills_out) = run_rsync(&skill_args, Duration::from_secs(60));
        if !skills_ok {
            return RemoteSyncResult {
                host: host_name.to_string(),
                ok: false,
                output: format!("rsync skills failed: {}", skills_out.trim()),
            };
        }
    }

    // 3. Sync tools/ directory (excluding toolsLocalOnly from fleet.json).
    let tools_dir = agents_dir.join("tools");
    if tools_dir.is_dir() {
        let local_only = local_only_tools(agents_dir);
        let mut tool_args = vec!["-az".to_string()];
        tool_args.extend(dir_exclude_args(&local_only));
        tool_args.extend([
            "-e".to_string(),
            ssh_e.clone(),
            format!("{}/", tools_dir.display()),
            format!("{ssh_host}:~/.agents/tools/"),
        ]);
        let (tools_ok, tools_out) = run_rsync(&tool_args, Duration::from_secs(60));
        if !tools_ok {
            return RemoteSyncResult {
                host: host_name.to_string(),
                ok: false,
                output: format!("rsync tools failed: {}", tools_out.trim()),
            };
        }
    }

    // 3b. Sync custom icons directories (icons/ and ui/src/icons/) if present.
    for rel in ["icons", "ui/src/icons"] {
        let dir = agents_dir.join(rel);
        if dir.is_dir() {
            let _ = run_ssh(
                ssh_host,
                &format!("mkdir -p ~/.agents/{rel}"),
                Duration::from_secs(10),
            );
            let icon_args = vec![
                "-az".to_string(),
                "--exclude".to_string(),
                ".DS_Store".to_string(),
                "-e".to_string(),
                ssh_e.clone(),
                format!("{}/", dir.display()),
                format!("{ssh_host}:~/.agents/{rel}/"),
            ];
            let (icons_ok, icons_out) = run_rsync(&icon_args, Duration::from_secs(60));
            if !icons_ok {
                return RemoteSyncResult {
                    host: host_name.to_string(),
                    ok: false,
                    output: format!("rsync {rel} failed: {}", icons_out.trim()),
                };
            }
        }
    }

    // 4. Copy matching pre-built binary if present in ~/.agents/bin/fleet-<os>-<arch>.
    let (uname_ok, uname_out, _) = run_ssh(ssh_host, "uname -s; uname -m", Duration::from_secs(10));
    let mut use_bin = false;
    if uname_ok {
        let lines: Vec<&str> = uname_out.trim().lines().collect();
        if lines.len() >= 2 {
            let os_name = lines[0].trim().to_lowercase();
            let arch_raw = lines[1].trim().to_lowercase();
            let arch_name = match arch_raw.as_str() {
                "x86_64" | "amd64" => "amd64",
                "arm64" | "aarch64" => "arm64",
                other => other,
            };
            let local_bin = agents_dir
                .join("bin")
                .join(format!("fleet-{os_name}-{arch_name}"));
            if local_bin.is_file() {
                let copy_args = vec![
                    "-az".to_string(),
                    "-e".to_string(),
                    ssh_e,
                    local_bin.to_string_lossy().into_owned(),
                    format!("{ssh_host}:~/.local/bin/fleet.new"),
                ];
                let (cp_ok, _) = run_rsync(&copy_args, Duration::from_secs(60));
                if cp_ok {
                    let (mv_ok, _, _) = run_ssh(
                        ssh_host,
                        "chmod +x ~/.local/bin/fleet.new && mv ~/.local/bin/fleet.new ~/.local/bin/fleet",
                        Duration::from_secs(15),
                    );
                    if mv_ok {
                        use_bin = true;
                    }
                }
            }
        }
    }

    // 5. Run remote local sync using the installed Rust fleet binary.
    let quoted_host = shell_quote(host_name);
    let _ = use_bin;
    let remote_cmd = format!("~/.local/bin/fleet sync --local --as {quoted_host}");
    let (res_ok, res_out, res_err) = run_ssh(ssh_host, &remote_cmd, Duration::from_secs(90));
    if !res_ok {
        return RemoteSyncResult {
            host: host_name.to_string(),
            ok: false,
            output: format!("remote sync failed: {}", res_err.trim()),
        };
    }

    RemoteSyncResult {
        host: host_name.to_string(),
        ok: true,
        output: res_out.trim().to_string(),
    }
}

/// Execute `sync_remote` concurrently across all `(host_name, ssh_host)` targets.
pub fn sync_remotes_parallel(
    agents_dir: &Path,
    targets: &[(String, String)],
) -> Vec<RemoteSyncResult> {
    thread::scope(|s| {
        let handles: Vec<_> = targets
            .iter()
            .map(|(name, ssh_host)| {
                let name = name.as_str();
                let ssh_host = ssh_host.as_str();
                s.spawn(move || sync_remote(agents_dir, name, ssh_host))
            })
            .collect();

        handles
            .into_iter()
            .map(|h| {
                h.join().unwrap_or_else(|_| RemoteSyncResult {
                    host: "unknown".to_string(),
                    ok: false,
                    output: "remote sync thread panicked".to_string(),
                })
            })
            .collect()
    })
}

/// Select remote hosts from `fleet_json` matching `host_filter`, stamp `.fleet-rev`,
/// and run parallel SSH rsync replication.
pub fn run_remote_sync(
    agents_dir: &Path,
    fleet_json: &Value,
    host_filter: &str,
    rev: &str,
) -> Result<Vec<RemoteSyncResult>> {
    let ts_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let stamp = serde_json::json!({
        "rev": rev,
        "synced_at_unix": ts_secs,
    });
    if let Ok(mut b) = serde_json::to_vec_pretty(&stamp) {
        b.push(b'\n');
        let _ = fs::write(agents_dir.join(".fleet-rev"), b);
    }

    let hosts = fleet_json
        .get("hosts")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("fleet.json missing hosts object"))?;

    let wanted: Option<BTreeSet<&str>> = if host_filter.trim().is_empty() {
        None
    } else {
        Some(
            host_filter
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect(),
        )
    };

    let mut targets = Vec::new();
    for (name, cfg) in hosts {
        if let Some(ref set) = wanted
            && !set.contains(name.as_str())
        {
            continue;
        }
        if let Some(ssh_host) = cfg.get("ssh").and_then(Value::as_str)
            && !ssh_host.is_empty()
        {
            targets.push((name.clone(), ssh_host.to_string()));
        }
    }

    if let Some(ref set) = wanted
        && targets.is_empty()
        && !set.iter().any(|n| hosts.contains_key(*n))
    {
        return Err(anyhow!("Unknown host(s): {host_filter}"));
    }

    if targets.is_empty() {
        return Ok(Vec::new());
    }

    Ok(sync_remotes_parallel(agents_dir, &targets))
}
