use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

use anyhow::{Context, Result};
use fleet_core::{FleetConfig, expected_project_dest, normalize_repo};
use fleet_reconcile::{SSH_DEFAULT_OPTS, shell_quote};
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
struct ExpectedItem {
    name: String,
    dest: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    repo: String,
}

#[derive(Deserialize, Default)]
struct DiskInfo {
    #[serde(default)]
    is_dir: bool,
    #[serde(default)]
    is_git: bool,
    #[serde(default)]
    origin: String,
}

#[derive(Deserialize)]
struct PaseoProject {
    #[serde(default)]
    id: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    origin: String,
}

#[derive(Deserialize, Default)]
struct HostProjectsProbe {
    #[serde(default)]
    error: String,
    #[serde(default)]
    disk: BTreeMap<String, DiskInfo>,
    #[serde(default)]
    paseo_installed: bool,
    #[serde(default)]
    projects: Vec<PaseoProject>,
}

const PROBE_PY: &str = r#"
import json, os, shutil, subprocess, sys
req = json.loads(sys.argv[1])
disk = {}
for item in req["expected"]:
    pname = item["name"]
    dest = item["dest"]
    is_dir = os.path.isdir(dest)
    is_git = os.path.isdir(os.path.join(dest, ".git"))
    origin = ""
    if is_git:
        r = subprocess.run(["git", "-C", dest, "remote", "get-url", "origin"], capture_output=True, text=True)
        origin = r.stdout.strip() if r.returncode == 0 else ""
    disk[pname] = {"dest": dest, "is_dir": is_dir, "is_git": is_git, "origin": origin}

paseo_installed = False
paseo_projects = []
if req["check_paseo"]:
    paseo_exe = shutil.which("paseo")
    if paseo_exe:
        paseo_installed = True
        try:
            raw = subprocess.check_output([paseo_exe, "project", "ls", "--json"], text=True, timeout=10)
            prjs = json.loads(raw)
            if isinstance(prjs, dict):
                prjs = prjs.get("projects", [])
            for p in prjs:
                path = p.get("path") or ""
                origin = ""
                if path and os.path.isdir(path):
                    r = subprocess.run(["git", "-C", path, "remote", "get-url", "origin"], capture_output=True, text=True)
                    origin = r.stdout.strip() if r.returncode == 0 else ""
                paseo_projects.append({
                    "id": p.get("projectId") or "",
                    "name": p.get("name") or "",
                    "path": path,
                    "origin": origin,
                    "remote": p.get("remote") or "",
                })
        except Exception:
            pass

print(json.dumps({"disk": disk, "paseo_installed": paseo_installed, "projects": paseo_projects}))
"#;

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        s[..max].to_string()
    }
}

fn run_remote_or_local(ssh_target: Option<&str>, cmd_str: &str, stdin_data: Option<&str>) -> (i32, String, String) {
    let mut cmd = if let Some(target) = ssh_target {
        let mut c = Command::new("ssh");
        c.args(SSH_DEFAULT_OPTS);
        c.arg(target);
        c.arg(cmd_str);
        c
    } else {
        let mut c = Command::new("bash");
        c.args(["-c", cmd_str]);
        c
    };
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => return (1, String::new(), err.to_string()),
    };
    if let Some(data) = stdin_data
        && let Some(mut stdin) = child.stdin.take()
    {
        let _ = stdin.write_all(data.as_bytes());
    }
    match child.wait_with_output() {
        Ok(out) => (
            out.status.code().unwrap_or(1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ),
        Err(err) => (1, String::new(), err.to_string()),
    }
}

fn last_error_line(stdout: &str, stderr: &str) -> String {
    let src = if !stderr.trim().is_empty() {
        stderr
    } else {
        stdout
    };
    src.lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("command failed")
        .trim()
        .to_string()
}

fn project_order<'a>(cfg: &'a FleetConfig) -> Vec<&'a str> {
    if !cfg.project_order.is_empty() {
        cfg.project_order.iter().map(String::as_str).collect()
    } else {
        cfg.projects.keys().map(String::as_str).collect()
    }
}

/// Run `fleet projects [status|sync] [--host <host>] [--dry-run]`.
pub fn run_projects(
    cfg: &FleetConfig,
    agents_dir: &Path,
    action: &str,
    host_filter: &str,
    dry_run: bool,
) -> Result<(Vec<String>, Vec<Vec<String>>)> {
    let selected = cfg
        .select_hosts(host_filter)
        .with_context(|| format!("select hosts for filter '{host_filter}'"))?;
    let local_name = cfg
        .resolve_local_host("", agents_dir)
        .map(|(n, _)| n)
        .unwrap_or_default();
    let p_order = project_order(cfg);

    let live_vec: Vec<(String, HostProjectsProbe)> = thread::scope(|s| {
        let handles: Vec<_> = selected
            .iter()
            .map(|h| {
                let expected: Vec<ExpectedItem> = p_order
                    .iter()
                    .filter_map(|pname| {
                        let proj = cfg.projects.get(*pname)?;
                        if cfg.project_hosts(proj).iter().any(|x| x == &h.name) {
                            Some(ExpectedItem {
                                name: (*pname).to_string(),
                                dest: expected_project_dest(pname, proj, h),
                                repo: proj.repo.clone(),
                            })
                        } else {
                            None
                        }
                    })
                    .collect();
                let payload = serde_json::json!({
                    "expected": expected,
                    "check_paseo": h.has_harness("paseo"),
                });
                let payload_str = payload.to_string();
                let cmd = format!(
                    "export PATH=\"$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:$PATH\"; python3 -c {} {}",
                    shell_quote(PROBE_PY),
                    shell_quote(&payload_str),
                );
                let name = h.name.clone();
                let ssh_target = h
                    .ssh
                    .as_deref()
                    .filter(|t| !t.is_empty() && h.name != local_name);
                s.spawn(move || {
                    let (rc, stdout, stderr) = run_remote_or_local(ssh_target, &cmd, None);
                    if rc != 0 {
                        let msg = if !stderr.trim().is_empty() {
                            stderr.trim()
                        } else {
                            stdout.trim()
                        };
                        return (
                            name,
                            HostProjectsProbe {
                                error: truncate(msg, 120),
                                ..Default::default()
                            },
                        );
                    }
                    match serde_json::from_str::<HostProjectsProbe>(&stdout) {
                        Ok(p) => (name, p),
                        Err(err) => (
                            name,
                            HostProjectsProbe {
                                error: err.to_string(),
                                ..Default::default()
                            },
                        ),
                    }
                })
            })
            .collect();

        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|_| ("unknown".to_string(), HostProjectsProbe::default())))
            .collect()
    });

    let live: BTreeMap<String, HostProjectsProbe> = live_vec.into_iter().collect();

    if action == "sync" {
        let logs_vec: Vec<(String, Vec<String>)> = thread::scope(|s| {
            let handles: Vec<_> = selected
                .iter()
                .map(|h| {
                    let info = live.get(&h.name);
                    let name = h.name.clone();
                    let ssh_target = h
                        .ssh
                        .as_deref()
                        .filter(|t| !t.is_empty() && h.name != local_name);
                    let p_order = &p_order;
                    s.spawn(move || {
                        let Some(info) = info else {
                            return (name, vec!["  [ERR] missing probe result".to_string()]);
                        };
                        if !info.error.is_empty() {
                            return (name, vec![format!("  [ERR] {}", info.error)]);
                        }
                        let paseo_enabled = h.has_harness("paseo") && info.paseo_installed;
                        let mut paseo_by_path: BTreeMap<&str, &PaseoProject> = BTreeMap::new();
                        let mut paseo_repos: BTreeSet<String> = BTreeSet::new();
                        for p in &info.projects {
                            if !p.path.is_empty() {
                                paseo_by_path.insert(&p.path, p);
                            }
                            if !p.origin.is_empty() {
                                paseo_repos.insert(normalize_repo(&p.origin));
                            }
                        }

                        let mut logs = Vec::new();
                        for pname in p_order {
                            let Some(proj) = cfg.projects.get(*pname) else {
                                continue;
                            };
                            if !cfg.project_hosts(proj).iter().any(|x| x == &h.name) {
                                continue;
                            }
                            if proj.repo.is_empty() {
                                continue;
                            }
                            let want_repo = proj.repo.to_ascii_lowercase();
                            let dest = expected_project_dest(pname, proj, h);
                            let d_info = info.disk.get(*pname);
                            let on_disk_ok = d_info
                                .is_some_and(|d| d.is_git && normalize_repo(&d.origin) == want_repo);
                            let p_entry = paseo_by_path.get(dest.as_str()).copied();
                            let mut in_paseo_ok = !paseo_enabled || paseo_repos.contains(&want_repo);
                            if let Some(pe) = p_entry
                                && normalize_repo(&pe.origin) != want_repo
                            {
                                in_paseo_ok = false;
                            }
                            if on_disk_ok && in_paseo_ok {
                                continue;
                            }

                            let url = format!("https://github.com/{}.git", proj.repo);
                            let re_register_id = if paseo_enabled && !in_paseo_ok {
                                p_entry.map(|pe| pe.id.as_str()).filter(|id| !id.is_empty())
                            } else {
                                None
                            };

                            if dry_run {
                                let mut step = if on_disk_ok {
                                    "register-paseo".to_string()
                                } else {
                                    "clone/fix-origin".to_string()
                                };
                                if let Some(id) = re_register_id {
                                    step.push_str(&format!("+rekey({id})"));
                                }
                                logs.push(format!("  [dry-run] {pname}: {step} {url} -> {dest}"));
                                continue;
                            }

                            let mut lines = vec![
                                "export PATH=\"$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:$PATH\"".to_string(),
                                "set -e".to_string(),
                                format!("mkdir -p \"$(dirname {})\"", shell_quote(&dest)),
                                format!("if [ ! -d {}/.git ]; then", shell_quote(&dest)),
                                format!("  git clone --quiet {} {}", shell_quote(&url), shell_quote(&dest)),
                                "else".to_string(),
                                format!("  git -C {} remote set-url origin {}", shell_quote(&dest), shell_quote(&url)),
                                "fi".to_string(),
                            ];
                            if paseo_enabled && !in_paseo_ok {
                                if let Some(id) = re_register_id {
                                    lines.push(format!(
                                        "paseo project delete {} >/dev/null 2>&1 || true",
                                        shell_quote(id)
                                    ));
                                }
                                lines.push(format!(
                                    "paseo project create {} --json",
                                    shell_quote(&dest)
                                ));
                            }
                            let script = format!("{}\n", lines.join("\n"));
                            let (rc, stdout, stderr) = if ssh_target.is_some() {
                                run_remote_or_local(ssh_target, "bash -s", Some(&script))
                            } else {
                                run_remote_or_local(None, &script, None)
                            };
                            if rc == 0 {
                                logs.push(format!("  [OK] {pname} -> {dest}"));
                            } else {
                                let msg = truncate(&last_error_line(&stdout, &stderr), 140);
                                logs.push(format!("  [FAIL] {pname}: {msg}"));
                            }
                        }

                        if logs.is_empty() {
                            logs.push("  up-to-date".to_string());
                        }
                        (name, logs)
                    })
                })
                .collect();

            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|_| ("unknown".to_string(), vec!["  [ERR] thread panicked".to_string()])))
                .collect()
        });

        for (name, logs) in logs_vec {
            println!("=== {name} ===");
            for line in logs {
                println!("{line}");
            }
        }
        return Ok((Vec::new(), Vec::new()));
    }

    let mut headers = vec![
        "PROJECT".to_string(),
        "GROUP".to_string(),
        "VIS".to_string(),
        "REPO".to_string(),
    ];
    for h in &selected {
        headers.push(h.name.to_ascii_uppercase());
    }

    let mut rows = Vec::with_capacity(p_order.len());
    for pname in p_order {
        let Some(proj) = cfg.projects.get(pname) else {
            continue;
        };
        let targets = cfg.project_hosts(proj);
        let vis = if proj.visibility.is_empty() {
            "-".to_string()
        } else {
            proj.visibility.clone()
        };
        let repo_label = if proj.repo.is_empty() {
            "(local-only)".to_string()
        } else {
            proj.repo.clone()
        };
        let mut row = vec![pname.to_string(), proj.group.clone(), vis, repo_label];
        for h in &selected {
            if !targets.iter().any(|t| t == &h.name) {
                row.push("-".to_string());
                continue;
            }
            let Some(info) = live.get(&h.name) else {
                row.push("ERR".to_string());
                continue;
            };
            if !info.error.is_empty() {
                row.push("ERR".to_string());
                continue;
            }
            let d_info = info.disk.get(pname);
            let paseo_enabled = h.has_harness("paseo") && info.paseo_installed;
            if proj.repo.is_empty() {
                let dest = expected_project_dest(pname, proj, h);
                let on_disk = d_info.is_some_and(|d| d.is_dir);
                let in_paseo = info.projects.iter().any(|p| p.path == dest);
                row.push(if on_disk && (!paseo_enabled || in_paseo) {
                    "ok"
                } else if on_disk {
                    "disk"
                } else {
                    "MISS"
                }
                .to_string());
                continue;
            }
            let want_repo = proj.repo.to_ascii_lowercase();
            let on_disk = d_info
                .is_some_and(|d| d.is_git && normalize_repo(&d.origin) == want_repo);
            let in_paseo = info
                .projects
                .iter()
                .any(|p| !p.origin.is_empty() && normalize_repo(&p.origin) == want_repo);
            row.push(if on_disk && (!paseo_enabled || in_paseo) {
                "ok"
            } else if on_disk {
                "disk"
            } else {
                "MISS"
            }
            .to_string());
        }
        rows.push(row);
    }

    Ok((headers, rows))
}
