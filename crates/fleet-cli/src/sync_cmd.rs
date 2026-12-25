use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use fleet_core::{FleetConfig, normalize_repo};
use fleet_reconcile::{
    install_git_shim, reconcile_git_identity, reconcile_local_config, run_remote_sync,
};

fn current_agents_rev(agents_dir: &Path) -> String {
    let out = Command::new("git")
        .args(["-C", &agents_dir.to_string_lossy(), "rev-parse", "--short", "HEAD"])
        .env("FLEET_GIT_SHIM", "1")
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if s.is_empty() {
                "unknown".to_string()
            } else {
                s
            }
        }
        _ => "unknown".to_string(),
    }
}

fn home_dir() -> Result<std::path::PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(std::path::PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("HOME environment variable is not set"))
}

/// Execute `fleet sync [--local] [--as <host>] [--host <host>]`.
pub fn run_sync(
    agents_dir: &Path,
    local: bool,
    as_host: Option<&str>,
    host_filter: Option<&str>,
) -> Result<bool> {
    let fleet_path = agents_dir.join("fleet.json");
    let cfg = FleetConfig::load(&fleet_path)
        .with_context(|| format!("load {}", fleet_path.display()))?;
    let fleet_json = cfg.sanitize_fleet_raw();
    let home = home_dir()?;

    if local {
        let explicit = as_host.unwrap_or("");
        let (local_name, _) = cfg.resolve_local_host(explicit, agents_dir)?;
        let mut report = reconcile_local_config(agents_dir, &home, &fleet_json, &local_name)
            .with_context(|| format!("reconcile local config for '{local_name}'"))?;
        if let Some(git_cfg) = &cfg.git {
            let skip_repos: Vec<String> = cfg
                .projects
                .values()
                .filter(|p| p.visibility == "public")
                .filter_map(|p| {
                    let norm = normalize_repo(&p.repo);
                    if !norm.is_empty() {
                        Some(norm)
                    } else {
                        let trimmed = p.repo.trim().to_ascii_lowercase();
                        (!trimmed.is_empty()).then_some(trimmed)
                    }
                })
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let git_warnings = reconcile_git_identity(&local_name, &home, git_cfg, &skip_repos)
                .with_context(|| format!("reconcile git identity for '{local_name}'"))?;
            report.warnings.extend(git_warnings);
            let bin_dir = home.join(".local").join("bin");
            install_git_shim(&bin_dir)
                .with_context(|| format!("install git shim in {}", bin_dir.display()))?;
        }
        println!(
            "Local sync [{local_name}]: instructions={} skills={} profiles={} mcp={} tools={}",
            report.instructions_ok,
            report.skills_linked,
            report.profiles_synced,
            report.mcp_synced,
            report.tools_synced
        );
        for w in &report.warnings {
            eprintln!("warning: {w}");
        }
        return Ok(true);
    }

    let rev = current_agents_rev(agents_dir);
    let filter = host_filter.unwrap_or("");

    // Reconcile locally first when no remote host filter excludes the local host.
    let local_name = cfg
        .resolve_local_host(as_host.unwrap_or(""), agents_dir)
        .map(|(n, _)| n)
        .ok();
    let should_sync_local = match (&local_name, filter.trim()) {
        (Some(name), f) if !f.is_empty() => f.split(',').any(|part| part.trim() == name),
        (Some(_), _) => true,
        (None, _) => false,
    };

    let mut all_ok = true;
    if should_sync_local && let Some(ref name) = local_name {
        let report = reconcile_local_config(agents_dir, &home, &fleet_json, name)
            .with_context(|| format!("reconcile local config for '{name}'"))?;
        println!(
            "=== {name} [OK] ===\n  local: instructions={} skills={} profiles={} mcp={} tools={}",
            report.instructions_ok,
            report.skills_linked,
            report.profiles_synced,
            report.mcp_synced,
            report.tools_synced
        );
        for w in &report.warnings {
            eprintln!("  warning: {w}");
        }
    }

    let results = run_remote_sync(agents_dir, &fleet_json, filter, &rev)?;
    for r in results {
        let status = if r.ok {
            "OK"
        } else {
            all_ok = false;
            "ERR"
        };
        println!("=== {} [{status}] ===", r.host);
        if !r.output.is_empty() {
            println!("{}", r.output);
        }
    }

    Ok(all_ok)
}
