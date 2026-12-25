use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::git::run_cmd_timeout;
use crate::probe::{augmented_path, find_executable};

/// Summary returned by [`reconcile_local_config`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalSyncReport {
    pub instructions_ok: usize,
    pub skills_linked: usize,
    pub profiles_synced: usize,
    pub mcp_synced: usize,
    pub tools_synced: usize,
    #[serde(default)]
    pub hooks_synced: usize,
    pub warnings: Vec<String>,
}

/// Reconcile local harness configurations on disk against `fleet.json`.
///
/// Mirrors the local config steps in `cli/internal/sync/sync.go`:
/// - `sync_instructions` (`SYSTEM.md` symlinks)
/// - `sync_skills` (canonical skills symlinks + stale symlink pruning)
/// - `sync_paseo_profiles` (`daemon.agentProfiles` in `.paseo/config.json`, preserving all other keys)
/// - `sync_mcp` (`mcp.json` distribution to pi, agy, and claude)
pub fn reconcile_local_config(
    agents_dir: &Path,
    home_dir: &Path,
    fleet_json: &Value,
    host_name: &str,
) -> Result<LocalSyncReport> {
    let mut report = LocalSyncReport::default();

    let host_cfg = fleet_json
        .get("hosts")
        .and_then(Value::as_object)
        .and_then(|hosts| hosts.get(host_name))
        .and_then(Value::as_object)
        .with_context(|| format!("unknown host '{host_name}' in fleet.json"))?;

    let harness_cfg = fleet_json
        .get("harness")
        .and_then(Value::as_object);

    let profiles_cfg = fleet_json
        .get("profiles")
        .and_then(Value::as_object);

    report.mcp_synced = sync_mcp(
        agents_dir,
        home_dir,
        host_name,
        host_cfg,
        harness_cfg,
        &mut report.warnings,
    );
    report.skills_linked = sync_skills(agents_dir, home_dir, host_cfg, harness_cfg, &mut report.warnings);
    report.instructions_ok = sync_instructions(agents_dir, home_dir, host_cfg, harness_cfg, &mut report.warnings);
    report.profiles_synced = sync_paseo_profiles(home_dir, host_cfg, harness_cfg, profiles_cfg, &mut report.warnings);
    report.tools_synced = sync_tools(agents_dir, home_dir, fleet_json, host_name, &mut report.warnings);
    report.hooks_synced = sync_hooks(home_dir, host_cfg, harness_cfg, &mut report.warnings);

    Ok(report)
}

fn expand_home(raw: &str, home_dir: &Path) -> PathBuf {
    fleet_core::expand_home_path(raw, home_dir)
}

fn get_obj<'a>(parent: Option<&'a Map<String, Value>>, key: &str) -> Option<&'a Map<String, Value>> {
    parent.and_then(|m| m.get(key)).and_then(Value::as_object)
}

fn get_str<'a>(parent: Option<&'a Map<String, Value>>, key: &str) -> Option<&'a str> {
    parent.and_then(|m| m.get(key)).and_then(Value::as_str)
}

fn host_has_harness(host_cfg: &Map<String, Value>, name: &str) -> bool {
    host_cfg
        .get("harnesses")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(name)))
}

fn host_pi_roam(host_cfg: &Map<String, Value>) -> bool {
    host_cfg
        .get("piRoam")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn read_json_object(path: &Path) -> Option<Map<String, Value>> {
    let bytes = fs::read(path).ok()?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    match val {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn write_json_atomic(path: &Path, value: &Value) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("path has no parent directory: {}", path.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory {}", parent.display()))?;

    let mut bytes = serde_json::to_vec_pretty(value)
        .with_context(|| format!("failed to serialize JSON for {}", path.display()))?;
    bytes.push(b'\n');

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config");
    let tmp_path = parent.join(format!(".{file_name}.fleet-tmp-{}", std::process::id()));
    fs::write(&tmp_path, &bytes)
        .with_context(|| format!("failed to write temp file {}", tmp_path.display()))?;
    fs::rename(&tmp_path, path)
        .with_context(|| format!("failed to atomically replace {}", path.display()))?;
    Ok(())
}

/// Atomically ensure `link` is a symlink pointing to `target`.
///
/// Returns `Ok(true)` if the symlink is already valid, newly created, or updated.
fn ensure_symlink(link: &Path, target: &Path) -> Result<()> {
    let parent = link
        .parent()
        .with_context(|| format!("symlink path has no parent: {}", link.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory {}", parent.display()))?;

    if let Ok(meta) = fs::symlink_metadata(link) {
        if meta.file_type().is_symlink() {
            if let Ok(cur) = fs::read_link(link)
                && cur == target
            {
                return Ok(());
            }
        } else {
            let backup_name = format!(
                "{}.bak-pre-symlink",
                link.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("target")
            );
            let backup = parent.join(backup_name);
            if fs::symlink_metadata(&backup).is_err() {
                let _ = fs::rename(link, &backup);
            } else if meta.is_dir() {
                let _ = fs::remove_dir_all(link);
            } else {
                let _ = fs::remove_file(link);
            }
        }
    }

    let tmp_name = format!(
        ".{}.fleet-link-tmp-{}",
        link.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("link"),
        std::process::id()
    );
    let tmp_link = parent.join(tmp_name);
    let _ = fs::remove_file(&tmp_link);
    symlink(target, &tmp_link)
        .with_context(|| format!("failed to create temp symlink {} -> {}", tmp_link.display(), target.display()))?;
    if let Err(err) = fs::rename(&tmp_link, link) {
        let _ = fs::remove_file(&tmp_link);
        return Err(err).with_context(|| {
            format!("failed to replace symlink {} -> {}", link.display(), target.display())
        });
    }
    Ok(())
}

fn sync_instructions(
    agents_dir: &Path,
    home_dir: &Path,
    host_cfg: &Map<String, Value>,
    harness_cfg: Option<&Map<String, Value>>,
    warnings: &mut Vec<String>,
) -> usize {
    let canonical = agents_dir.join("SYSTEM.md");
    if !canonical.exists() {
        warnings.push(format!("instructions: missing {}, skipping", canonical.display()));
        return 0;
    }

    let mut count = 0;
    if let Some(harnesses) = harness_cfg {
        let mut keys: Vec<&String> = harnesses.keys().collect();
        keys.sort();
        for key in keys {
            let h_obj = harnesses.get(key).and_then(Value::as_object);
            if let Some(target_raw) = get_str(h_obj, "instructionsTarget")
                && !target_raw.is_empty()
            {
                let link_path = expand_home(target_raw, home_dir);
                match ensure_symlink(&link_path, &canonical) {
                    Ok(()) => count += 1,
                    Err(err) => warnings.push(format!("instructions ({key}): {err}")),
                }
            }
        }
    }

    if host_pi_roam(host_cfg) {
        let roam_link = home_dir.join(".config").join("pi").join("AGENTS.md");
        match ensure_symlink(&roam_link, &canonical) {
            Ok(()) => count += 1,
            Err(err) => warnings.push(format!("instructions (pi-roam): {err}")),
        }
    }

    count
}

fn sync_skills(
    agents_dir: &Path,
    home_dir: &Path,
    host_cfg: &Map<String, Value>,
    harness_cfg: Option<&Map<String, Value>>,
    warnings: &mut Vec<String>,
) -> usize {
    let canonical_skills = agents_dir.join("skills");
    let entries = match fs::read_dir(&canonical_skills) {
        Ok(rd) => rd,
        Err(_) => {
            warnings.push(format!("skills: missing {}, skipping", canonical_skills.display()));
            return 0;
        }
    };

    let mut expected: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let full = canonical_skills.join(&name);
        if let Ok(meta) = fs::symlink_metadata(&full)
            && (meta.is_dir() || meta.file_type().is_symlink())
        {
            expected.push(name);
        }
    }
    expected.sort();

    let mut linked = 0;

    if let Some(harnesses) = harness_cfg {
        let mut keys: Vec<&String> = harnesses.keys().collect();
        keys.sort();
        for key in keys {
            let h_obj = harnesses.get(key).and_then(Value::as_object);
            let Some(skills_target_raw) = get_str(h_obj, "skillsTarget").filter(|s| !s.is_empty())
            else {
                continue;
            };
            let target_dir = expand_home(skills_target_raw, home_dir);
            if let Err(err) = fs::create_dir_all(&target_dir) {
                warnings.push(format!("skills ({key} mkdir): {err}"));
                continue;
            }
            for name in &expected {
                let target = canonical_skills.join(name);
                let link = target_dir.join(name);
                match ensure_symlink(&link, &target) {
                    Ok(()) => linked += 1,
                    Err(err) => warnings.push(format!("skills ({key}/{name}): {err}")),
                }
            }

            // Prune stale symlinks pointing into canonical_skills.
            let prefix = format!("{}{}", canonical_skills.display(), std::path::MAIN_SEPARATOR);
            if let Ok(c_entries) = fs::read_dir(&target_dir) {
                for entry in c_entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let link = target_dir.join(&name);
                    if let Ok(meta) = fs::symlink_metadata(&link)
                        && meta.file_type().is_symlink()
                        && let Ok(raw_target) = fs::read_link(&link)
                        && raw_target.to_string_lossy().starts_with(&prefix)
                        && !expected.iter().any(|e| e == &name)
                    {
                        let _ = fs::remove_file(&link);
                    }
                }
            }
        }
    }

    if host_pi_roam(host_cfg) {
        let roam_skills = home_dir.join(".config").join("pi").join("skills");
        if let Err(err) = ensure_symlink(&roam_skills, &canonical_skills) {
            warnings.push(format!("skills (pi-roam): {err}"));
        }
    }

    linked
}

fn compile_paseo_profile(key: &str, prof: &Map<String, Value>) -> Value {
    let mut out = Map::new();

    let paseo_obj = prof.get("paseo").and_then(Value::as_object);
    let default_id = format!("agent_profile_{}", key.replace('-', "_"));
    let id = get_str(paseo_obj, "id")
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(default_id);
    out.insert("id".to_string(), Value::String(id));

    if let Some(name) = prof.get("name") {
        out.insert("name".to_string(), name.clone());
    }
    if let Some(icon) = get_str(paseo_obj, "icon")
        && !icon.is_empty()
    {
        out.insert("icon".to_string(), Value::String(icon.to_string()));
    }
    if let Some(color) = get_str(paseo_obj, "color")
        && !color.is_empty()
    {
        out.insert("color".to_string(), Value::String(color.to_string()));
    }
    if let Some(provider) = prof.get("provider") {
        out.insert("provider".to_string(), provider.clone());
    }
    if let Some(model) = prof.get("model") {
        out.insert("model".to_string(), model.clone());
    }
    if let Some(mode) = prof.get("mode")
        && !mode.is_null()
    {
        out.insert("modeId".to_string(), mode.clone());
    }
    if let Some(thinking) = prof.get("thinking")
        && !thinking.is_null()
    {
        out.insert("thinkingOptionId".to_string(), thinking.clone());
    }
    if let Some(system_prompt) = prof.get("systemPrompt")
        && !system_prompt.is_null()
    {
        out.insert("systemPrompt".to_string(), system_prompt.clone());
    }
    if let Some(options) = prof.get("options")
        && !options.is_null()
    {
        out.insert("options".to_string(), options.clone());
    }
    if let Some(notes) = prof.get("notes") {
        out.insert("notes".to_string(), notes.clone());
    }

    Value::Object(out)
}

fn sync_paseo_profiles(
    home_dir: &Path,
    host_cfg: &Map<String, Value>,
    harness_cfg: Option<&Map<String, Value>>,
    profiles_cfg: Option<&Map<String, Value>>,
    warnings: &mut Vec<String>,
) -> usize {
    if !host_has_harness(host_cfg, "paseo") {
        return 0;
    }

    let config_target = match get_str(get_obj(harness_cfg, "paseo"), "configTarget") {
        Some(t) if !t.is_empty() => t,
        _ => return 0,
    };

    let paseo_config = expand_home(config_target, home_dir);
    let mut data = match read_json_object(&paseo_config) {
        Some(m) => m,
        None => {
            warnings.push(format!(
                "paseo profiles: missing {}, skipping",
                paseo_config.display()
            ));
            return 0;
        }
    };

    let mut resolved = Vec::new();
    if let (Some(profile_keys), Some(profiles_map)) = (
        host_cfg.get("profiles").and_then(Value::as_array),
        profiles_cfg,
    ) {
        for key_val in profile_keys {
            let Some(key) = key_val.as_str() else {
                continue;
            };
            match profiles_map.get(key).and_then(Value::as_object) {
                Some(prof) => resolved.push(compile_paseo_profile(key, prof)),
                None => warnings.push(format!("paseo profiles: unknown profile key '{key}'")),
            }
        }
    }

    let count = resolved.len();
    let daemon = data
        .entry("daemon".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !daemon.is_object() {
        *daemon = Value::Object(Map::new());
    }
    if let Some(daemon_obj) = daemon.as_object_mut() {
        daemon_obj.insert("agentProfiles".to_string(), Value::Array(resolved));
    }

    if let Err(err) = write_json_atomic(&paseo_config, &Value::Object(data)) {
        warnings.push(format!("paseo profiles: failed to write {}: {err}", paseo_config.display()));
        return 0;
    }

    count
}

fn host_declares_harnesses(host_cfg: &Map<String, Value>) -> bool {
    host_cfg
        .get("harnesses")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty())
}

fn render_mcp_command(cmd: &str, home_dir: &Path, path_env: &str) -> String {
    if cmd == "~" || cmd.starts_with("~/") {
        return expand_home(cmd, home_dir).to_string_lossy().into_owned();
    }
    if !cmd.is_empty()
        && !cmd.contains('/')
        && let Some(resolved) = find_executable(cmd, path_env)
    {
        return resolved.to_string_lossy().into_owned();
    }
    cmd.to_string()
}

fn render_mcp_server_entry(
    cfg: &Map<String, Value>,
    home_dir: &Path,
    path_env: &str,
) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in cfg {
        if k == "hosts" {
            continue;
        }
        if k == "command"
            && let Some(cmd) = v.as_str()
        {
            out.insert(
                k.clone(),
                Value::String(render_mcp_command(cmd, home_dir, path_env)),
            );
            continue;
        }
        if k == "args"
            && let Some(arr) = v.as_array()
        {
            let mapped: Vec<Value> = arr
                .iter()
                .map(|item| {
                    if let Some(s) = item.as_str()
                        && (s == "~" || s.starts_with("~/"))
                    {
                        Value::String(expand_home(s, home_dir).to_string_lossy().into_owned())
                    } else {
                        item.clone()
                    }
                })
                .collect();
            out.insert(k.clone(), Value::Array(mapped));
            continue;
        }
        out.insert(k.clone(), v.clone());
    }
    out
}

fn sync_mcp(
    agents_dir: &Path,
    home_dir: &Path,
    host_name: &str,
    host_cfg: &Map<String, Value>,
    harness_cfg: Option<&Map<String, Value>>,
    warnings: &mut Vec<String>,
) -> usize {
    let canonical_mcp = agents_dir.join("mcp.json");
    let raw = match read_json_object(&canonical_mcp) {
        Some(m) => m,
        None => {
            warnings.push(format!("mcp: missing {}, skipping", canonical_mcp.display()));
            return 0;
        }
    };

    let raw_servers = match raw.get("mcpServers").and_then(Value::as_object) {
        Some(s) => s,
        None => {
            warnings.push(format!("mcp: {} has no mcpServers object", canonical_mcp.display()));
            return 0;
        }
    };

    let path_env = augmented_path(home_dir);
    let mut servers = Map::new();
    for (name, cfg_val) in raw_servers {
        let hosts_scope = cfg_val.as_object().and_then(|o| o.get("hosts"));
        if !fleet_core::matches_mcp_host_scope(hosts_scope, host_name) {
            continue;
        }
        let rendered = match cfg_val.as_object() {
            Some(obj) => Value::Object(render_mcp_server_entry(obj, home_dir, &path_env)),
            None => cfg_val.clone(),
        };
        servers.insert(name.clone(), rendered);
    }

    let needs_rendered_file = &servers != raw_servers;
    let filter_harnesses = host_declares_harnesses(host_cfg);

    if let Some(harnesses) = harness_cfg {
        let mut keys: Vec<&String> = harnesses.keys().collect();
        keys.sort();
        for key in keys {
            if filter_harnesses && !host_has_harness(host_cfg, key) {
                continue;
            }
            let h_obj = harnesses.get(key).and_then(Value::as_object);
            let Some(mcp_target) = get_str(h_obj, "mcpTarget").filter(|s| !s.is_empty()) else {
                continue;
            };
            let format = get_str(h_obj, "mcpFormat")
                .filter(|s| !s.is_empty())
                .unwrap_or(match key.as_str() {
                    "agy" => "agy",
                    "claude" => "claude",
                    _ => "symlink",
                });
            let dest = expand_home(mcp_target, home_dir);
            match format {
                "agy" => {
                    let mut agy_servers = Map::new();
                    for (name, cfg_val) in &servers {
                        let mut entry = Map::new();
                        entry.insert("disabled".to_string(), Value::Bool(false));
                        if let Some(cfg) = cfg_val.as_object() {
                            if let Some(url_val) = cfg.get("url") {
                                entry.insert("serverUrl".to_string(), url_val.clone());
                                if let Some(hdrs) = cfg.get("headers") {
                                    entry.insert("headers".to_string(), hdrs.clone());
                                }
                            } else {
                                for (k, v) in cfg {
                                    entry.insert(k.clone(), v.clone());
                                }
                            }
                        }
                        agy_servers.insert(name.clone(), Value::Object(entry));
                    }
                    let mut root = Map::new();
                    root.insert("mcpServers".to_string(), Value::Object(agy_servers));
                    if let Err(err) = write_json_atomic(&dest, &Value::Object(root)) {
                        warnings.push(format!("mcp ({key}): {err}"));
                    }
                }
                "claude" => {
                    if let Some(mut claude_data) = read_json_object(&dest) {
                        let mut claude_servers = Map::new();
                        for (name, cfg_val) in &servers {
                            let mut entry = Map::new();
                            if let Some(cfg) = cfg_val.as_object() {
                                if let Some(url_val) = cfg.get("url") {
                                    entry.insert("type".to_string(), Value::String("http".to_string()));
                                    entry.insert("url".to_string(), url_val.clone());
                                    if let Some(hdrs) = cfg.get("headers") {
                                        entry.insert("headers".to_string(), hdrs.clone());
                                    }
                                } else {
                                    entry.insert("type".to_string(), Value::String("stdio".to_string()));
                                    for (k, v) in cfg {
                                        entry.insert(k.clone(), v.clone());
                                    }
                                }
                            }
                            claude_servers.insert(name.clone(), Value::Object(entry));
                        }
                        claude_data.insert("mcpServers".to_string(), Value::Object(claude_servers));
                        if let Err(err) = write_json_atomic(&dest, &Value::Object(claude_data)) {
                            warnings.push(format!("mcp ({key}): {err}"));
                        }
                    }
                }
                "json" => {
                    let mut root = Map::new();
                    root.insert("mcpServers".to_string(), Value::Object(servers.clone()));
                    if let Err(err) = write_json_atomic(&dest, &Value::Object(root)) {
                        warnings.push(format!("mcp ({key}): {err}"));
                    }
                }
                _ => {
                    if needs_rendered_file {
                        let mut root = Map::new();
                        root.insert("mcpServers".to_string(), Value::Object(servers.clone()));
                        if let Err(err) = write_json_atomic(&dest, &Value::Object(root)) {
                            warnings.push(format!("mcp ({key}): {err}"));
                        }
                    } else if let Err(err) = ensure_symlink(&dest, &canonical_mcp) {
                        warnings.push(format!("mcp ({key}): {err}"));
                    }
                }
            }
        }
    }

    if host_pi_roam(host_cfg) {
        let roam_link = home_dir.join(".config").join("pi").join("mcp.json");
        if needs_rendered_file {
            let mut root = Map::new();
            root.insert("mcpServers".to_string(), Value::Object(servers.clone()));
            if let Err(err) = write_json_atomic(&roam_link, &Value::Object(root)) {
                warnings.push(format!("mcp (pi-roam): {err}"));
            }
        } else if let Err(err) = ensure_symlink(&roam_link, &canonical_mcp) {
            warnings.push(format!("mcp (pi-roam): {err}"));
        }
    }

    servers.len()
}

pub(crate) fn matches_host_scope(scope: Option<&Value>, host_name: &str) -> bool {
    match scope {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => s == "all" || s == host_name,
        Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some(host_name)),
        _ => false,
    }
}

fn resolve_deadbolt_ref(home_dir: &Path, reference: &str) -> Result<String> {
    let local_db = home_dir.join(".local").join("bin").join("deadbolt");
    let db_bin = if local_db.is_file() {
        local_db
    } else {
        let path_env = std::env::var("PATH").unwrap_or_default();
        find_executable("deadbolt", &path_env)
            .ok_or_else(|| anyhow::anyhow!("deadbolt binary not found"))?
    };
    let db_str = db_bin.to_string_lossy();
    let out = run_cmd_timeout(
        &db_str,
        &["read", reference],
        None,
        &[
            ("DEADBOLT_NO_UI", "1"),
            ("DEADBOLT_NO_UPDATE_CHECK", "1"),
        ],
        Duration::from_secs(10),
    )
    .map_err(|_| anyhow::anyhow!("deadbolt read {reference} failed"))?;

    if out.timed_out || !out.success {
        return Err(anyhow::anyhow!("deadbolt read {reference} failed"));
    }
    Ok(out.stdout.trim_end_matches(&['\r', '\n'][..]).to_string())
}

/// Replace all `{{ deadbolt://vault/item/field }}` placeholders in a string.
/// Returns `(rendered, used_secret)`.
fn interpolate_deadbolt_str(home_dir: &Path, input: &str) -> Result<(String, bool)> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut used_secret = false;

    while let Some(start) = rest.find("{{") {
        let after_open = &rest[start + 2..];
        let Some(rel_end) = after_open.find("}}") else {
            out.push_str(rest);
            return Ok((out, used_secret));
        };
        let inner = after_open[..rel_end].trim();
        if inner.starts_with("deadbolt://")
            && !inner.chars().any(char::is_whitespace)
        {
            out.push_str(&rest[..start]);
            let secret = resolve_deadbolt_ref(home_dir, inner)?;
            out.push_str(&secret);
            used_secret = true;
            rest = &after_open[rel_end + 2..];
        } else {
            out.push_str(&rest[..start + 2]);
            rest = after_open;
        }
    }
    out.push_str(rest);
    Ok((out, used_secret))
}

fn interpolate_deadbolt_value(home_dir: &Path, v: &Value) -> Result<(Value, bool)> {
    match v {
        Value::String(s) => {
            if !s.contains("deadbolt://") {
                return Ok((v.clone(), false));
            }
            let (rendered, used) = interpolate_deadbolt_str(home_dir, s)?;
            Ok((Value::String(rendered), used))
        }
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            let mut used_secret = false;
            for elem in arr {
                let (val, sec) = interpolate_deadbolt_value(home_dir, elem)?;
                used_secret |= sec;
                out.push(val);
            }
            Ok((Value::Array(out), used_secret))
        }
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            let mut used_secret = false;
            for (k, elem) in map {
                let (val, sec) = interpolate_deadbolt_value(home_dir, elem)?;
                used_secret |= sec;
                out.insert(k.clone(), val);
            }
            Ok((Value::Object(out), used_secret))
        }
        _ => Ok((v.clone(), false)),
    }
}

fn format_toml_value(v: &Value) -> Result<String> {
    match v {
        Value::Bool(b) => Ok(b.to_string()),
        Value::String(s) => Ok(serde_json::to_string(s)?),
        Value::Number(n) => Ok(n.to_string()),
        Value::Array(arr) => {
            let mut parts = Vec::with_capacity(arr.len());
            for elem in arr {
                parts.push(format_toml_value(elem)?);
            }
            Ok(format!("[{}]", parts.join(", ")))
        }
        _ => Err(anyhow::anyhow!("unsupported TOML value type")),
    }
}

fn parse_octal_mode(mode_str: Option<&str>, fallback: u32) -> u32 {
    let Some(s) = mode_str.filter(|s| !s.is_empty()) else {
        return fallback;
    };
    u32::from_str_radix(s, 8).unwrap_or(fallback)
}

fn write_bytes_atomic_mode(path: &Path, rendered: &[u8], mode: u32) -> &'static str {
    if let Ok(existing) = fs::read(path)
        && existing == rendered
        && let Ok(meta) = fs::metadata(path)
        && (meta.permissions().mode() & 0o777) == mode
    {
        return "ok";
    }

    let Some(parent) = path.parent() else {
        return "err(mkdir)";
    };
    let dir_mode = if mode & 0o077 == 0 { 0o700 } else { 0o755 };
    if fs::create_dir_all(parent).is_err() {
        return "err(mkdir)";
    }
    let _ = fs::set_permissions(parent, fs::Permissions::from_mode(dir_mode));

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tool");
    let tmp = parent.join(format!(".{file_name}.fleet-tmp-{}", std::process::id()));
    if fs::write(&tmp, rendered).is_err() {
        return "err(write)";
    }
    if fs::set_permissions(&tmp, fs::Permissions::from_mode(mode)).is_err() {
        let _ = fs::remove_file(&tmp);
        return "err(chmod)";
    }
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
        return "err(rename)";
    }
    "updated"
}

fn sync_tool_file(
    agents_dir: &Path,
    home_dir: &Path,
    host_name: &str,
    f: &Map<String, Value>,
) -> &'static str {
    let Some(target_raw) = f.get("target").and_then(Value::as_str) else {
        return "err(no-target)";
    };
    let target = expand_home(target_raw, home_dir);
    let format = f.get("format").and_then(Value::as_str).unwrap_or("");
    let host_overrides = f.get("hostOverrides").and_then(Value::as_object);
    let content = f.get("content");

    let rendered: Vec<u8>;
    let mut used_secret = false;

    match format {
        "file" => {
            let Some(src_rel) = f.get("source").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                return "err(no-source)";
            };
            let src = agents_dir.join(src_rel);
            match fs::read(&src) {
                Ok(b) => rendered = b,
                Err(_) => return "err(missing-source)",
            }
        }
        "text" => {
            let effective = host_overrides
                .and_then(|ov| ov.get(host_name))
                .or(content)
                .unwrap_or(&Value::Null);
            let Ok((val, sec)) = interpolate_deadbolt_value(home_dir, effective) else {
                return "skipped(deadbolt)";
            };
            used_secret = sec;
            let Some(s) = val.as_str() else {
                return "err(not-string)";
            };
            let mut out = s.to_string();
            if !out.ends_with('\n') {
                out.push('\n');
            }
            rendered = out.into_bytes();
        }
        "json" | "json-merge" => {
            let mut base = content.cloned().unwrap_or(Value::Null);
            if let Some(ov) = host_overrides.and_then(|o| o.get(host_name)) {
                match (&mut base, ov) {
                    (Value::Object(bm), Value::Object(om)) => {
                        for (k, v) in om {
                            bm.insert(k.clone(), v.clone());
                        }
                    }
                    _ => base = ov.clone(),
                }
            }
            let Ok((mut val, sec)) = interpolate_deadbolt_value(home_dir, &base) else {
                return "skipped(deadbolt)";
            };
            used_secret = sec;
            if format == "json-merge"
                && let Value::Object(vm) = val
            {
                let mut existing = read_json_object(&target).unwrap_or_default();
                for (k, v) in vm {
                    existing.insert(k, v);
                }
                val = Value::Object(existing);
            }
            let Ok(mut bytes) = serde_json::to_vec_pretty(&val) else {
                return "err(marshal)";
            };
            bytes.push(b'\n');
            rendered = bytes;
        }
        "toml" | "toml-merge" => {
            let mut merged = Map::new();
            if let Some(Value::Object(bm)) = content {
                for (k, v) in bm {
                    merged.insert(k.clone(), v.clone());
                }
            }
            if let Some(Value::Object(om)) = host_overrides.and_then(|o| o.get(host_name)) {
                for (k, v) in om {
                    merged.insert(k.clone(), v.clone());
                }
            }
            let Ok((val, sec)) = interpolate_deadbolt_value(home_dir, &Value::Object(merged)) else {
                return "skipped(deadbolt)";
            };
            used_secret = sec;
            let Some(vm) = val.as_object() else {
                return "err(not-object)";
            };
            let mut keys: Vec<&String> = vm.keys().collect();
            keys.sort();
            let mut desired: std::collections::BTreeMap<&str, String> =
                std::collections::BTreeMap::new();
            for k in &keys {
                let Ok(formatted) = format_toml_value(&vm[*k]) else {
                    return "err(toml-val)";
                };
                desired.insert(k.as_str(), format!("{k} = {formatted}"));
            }

            let mut seen = std::collections::BTreeSet::new();
            let mut out_lines: Vec<String> = Vec::new();
            if format == "toml-merge"
                && let Ok(existing_raw) = fs::read_to_string(&target)
                && !existing_raw.is_empty()
            {
                for line in existing_raw.trim_end_matches('\n').split('\n') {
                    let trimmed = line.trim();
                    let mut replaced = false;
                    if !trimmed.is_empty()
                        && !trimmed.starts_with('#')
                        && !trimmed.starts_with('[')
                        && let Some((lhs, _)) = trimmed.split_once('=')
                    {
                        let key = lhs.trim();
                        if let Some(dline) = desired.get(key) {
                            if seen.insert(key.to_string()) {
                                out_lines.push(dline.clone());
                            }
                            replaced = true;
                        }
                    }
                    if !replaced {
                        out_lines.push(line.to_string());
                    }
                }
            }
            for k in &keys {
                if !seen.contains(k.as_str()) {
                    out_lines.push(desired[k.as_str()].clone());
                }
            }
            let mut text = out_lines.join("\n");
            text.push('\n');
            rendered = text.into_bytes();
        }
        _ => return "err(bad-format)",
    }

    let default_mode = if used_secret { 0o600 } else { 0o644 };
    let mode = parse_octal_mode(f.get("mode").and_then(Value::as_str), default_mode);
    write_bytes_atomic_mode(&target, &rendered, mode)
}

/// Synchronize declaratively managed CLI tool files from `fleet.json` `tools`.
///
/// Mirrors `syncTools` / `syncToolFile` in `cli/internal/sync/sync.go`.
/// Never prints secret values in warnings or logs.
pub fn sync_tools(
    agents_dir: &Path,
    home_dir: &Path,
    fleet_json: &Value,
    host_name: &str,
    warnings: &mut Vec<String>,
) -> usize {
    let Some(tools) = fleet_json.get("tools").and_then(Value::as_object) else {
        return 0;
    };
    let mut names: Vec<&String> = tools.keys().collect();
    names.sort();

    let mut synced = 0;
    for name in names {
        let Some(tool) = tools.get(name).and_then(Value::as_object) else {
            continue;
        };
        if !matches_host_scope(tool.get("hosts"), host_name) {
            continue;
        }
        let Some(files) = tool.get("files").and_then(Value::as_array) else {
            continue;
        };
        if files.is_empty() {
            continue;
        }
        let mut tool_ok = true;
        for f_val in files {
            let Some(f_obj) = f_val.as_object() else {
                continue;
            };
            if let Some(f_hosts) = f_obj.get("hosts")
                && !f_hosts.is_null()
                && !matches_host_scope(Some(f_hosts), host_name)
            {
                continue;
            }
            let st = sync_tool_file(agents_dir, home_dir, host_name, f_obj);
            if st != "ok" && st != "updated" {
                tool_ok = false;
                warnings.push(format!("tools ({name}): {st}"));
            }
        }
        if tool_ok {
            synced += 1;
        }
    }

    synced
}

fn expand_hook_commands(val: &Value, home_dir: &Path) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if k == "command"
                    && let Some(cmd) = v.as_str()
                    && cmd.starts_with("~/")
                {
                    let expanded = format!(
                        "{}{}",
                        home_dir.to_string_lossy().trim_end_matches('/'),
                        &cmd[1..]
                    );
                    out.insert(k.clone(), Value::String(expanded));
                } else {
                    out.insert(k.clone(), expand_hook_commands(v, home_dir));
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => {
            Value::Array(arr.iter().map(|v| expand_hook_commands(v, home_dir)).collect())
        }
        _ => val.clone(),
    }
}

fn merge_event_array(existing: &mut Vec<Value>, desired: &[Value]) {
    for entry in desired {
        if !existing.contains(entry) {
            existing.push(entry.clone());
        }
    }
}

fn sync_hooks(
    home_dir: &Path,
    host_cfg: &Map<String, Value>,
    harness_cfg: Option<&Map<String, Value>>,
    warnings: &mut Vec<String>,
) -> usize {
    let Some(harnesses) = harness_cfg else {
        return 0;
    };

    let mut keys: Vec<&String> = harnesses.keys().collect();
    keys.sort();

    let mut synced = 0;
    for key in keys {
        if !host_has_harness(host_cfg, key) {
            continue;
        }
        let h_obj = harnesses.get(key).and_then(Value::as_object);
        let Some(hooks_obj) = get_obj(h_obj, "hooks").filter(|m| !m.is_empty()) else {
            continue;
        };

        if let Some(hooks_target) = get_str(h_obj, "hooksTarget").filter(|s| !s.is_empty()) {
            let dest = expand_home(hooks_target, home_dir);
            let existing_snapshot = read_json_object(&dest);
            let mut data = existing_snapshot.clone().unwrap_or_default();

            for (hk, hv) in hooks_obj {
                let expanded = expand_hook_commands(hv, home_dir);
                match expanded {
                    Value::Array(desired_arr) => {
                        if let Some(Value::Array(existing_arr)) = data.get_mut(hk) {
                            merge_event_array(existing_arr, &desired_arr);
                        } else {
                            let mut fresh = Vec::with_capacity(desired_arr.len());
                            merge_event_array(&mut fresh, &desired_arr);
                            data.insert(hk.clone(), Value::Array(fresh));
                        }
                    }
                    Value::Object(desired_map) if hk == "hooks" => {
                        if let Some(Value::Object(existing_map)) = data.get_mut(hk) {
                            for (ev, ev_val) in desired_map {
                                if let Value::Array(desired_arr) = ev_val {
                                    if let Some(Value::Array(existing_arr)) =
                                        existing_map.get_mut(&ev)
                                    {
                                        merge_event_array(existing_arr, &desired_arr);
                                    } else {
                                        let mut fresh = Vec::with_capacity(desired_arr.len());
                                        merge_event_array(&mut fresh, &desired_arr);
                                        existing_map.insert(ev, Value::Array(fresh));
                                    }
                                } else {
                                    existing_map.insert(ev, ev_val);
                                }
                            }
                        } else {
                            data.insert(hk.clone(), Value::Object(desired_map));
                        }
                    }
                    other => {
                        data.insert(hk.clone(), other);
                    }
                }
            }

            let changed = existing_snapshot.as_ref() != Some(&data);
            if changed
                && let Err(err) = write_json_atomic(&dest, &Value::Object(data))
            {
                warnings.push(format!("hooks ({key}): {err}"));
                continue;
            }
            synced += 1;
        } else if let Some(settings_target) =
            get_str(h_obj, "settingsTarget").filter(|s| !s.is_empty())
        {
            let dest = expand_home(settings_target, home_dir);
            let existing_snapshot = read_json_object(&dest);
            let mut data = existing_snapshot.clone().unwrap_or_default();

            let hooks_entry = data
                .entry("hooks".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !hooks_entry.is_object() {
                *hooks_entry = Value::Object(Map::new());
            }
            if let Some(hooks_map) = hooks_entry.as_object_mut() {
                for (event_name, desired_entries) in hooks_obj {
                    let expanded = expand_hook_commands(desired_entries, home_dir);
                    if let Value::Array(desired_arr) = expanded {
                        let ev_entry = hooks_map
                            .entry(event_name.clone())
                            .or_insert_with(|| Value::Array(Vec::new()));
                        if !ev_entry.is_array() {
                            *ev_entry = Value::Array(Vec::new());
                        }
                        if let Some(existing_arr) = ev_entry.as_array_mut() {
                            merge_event_array(existing_arr, &desired_arr);
                        }
                    }
                }
            }

            let changed = existing_snapshot.as_ref() != Some(&data);
            if changed
                && let Err(err) = write_json_atomic(&dest, &Value::Object(data))
            {
                warnings.push(format!("hooks ({key}): {err}"));
                continue;
            }
            synced += 1;
        }
    }

    synced
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "fleet-sync-hooks-{prefix}-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn sync_hooks_agy_hooks_target_merges_expands_and_is_idempotent() {
        let tmp = TempDir::new("agy");
        let home = tmp.path();
        let hooks_path = home.join(".gemini/config/hooks.json");
        fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();

        let existing = json!({
            "unmanaged-hook": {
                "PostToolUse": [{"command": "/usr/bin/true"}]
            },
            "tape-sync": {
                "SessionStart": [{"command": "/old/tape-sync"}]
            }
        });
        fs::write(&hooks_path, serde_json::to_vec_pretty(&existing).unwrap()).unwrap();

        let host_cfg = json!({ "harnesses": ["agy"] }).as_object().unwrap().clone();
        let harness_cfg = json!({
            "agy": {
                "hooksTarget": "~/.gemini/config/hooks.json",
                "hooks": {
                    "tape-sync": {
                        "SessionStart": [{"command": "/bin/sh -c 'tape sync'"}]
                    },
                    "bgx-auto-detach": {
                        "PreToolUse": [
                            {
                                "matcher": "Bash",
                                "hooks": [{"type": "command", "command": "~/.local/bin/bgx-pretool"}]
                            }
                        ]
                    }
                }
            }
        })
        .as_object()
        .unwrap()
        .clone();

        let mut warnings = Vec::new();
        let n1 = sync_hooks(home, &host_cfg, Some(&harness_cfg), &mut warnings);
        assert_eq!(n1, 1);
        assert!(warnings.is_empty());

        let expected_cmd = format!("{}/.local/bin/bgx-pretool", home.display());
        let after1: Value = serde_json::from_slice(&fs::read(&hooks_path).unwrap()).unwrap();
        assert_eq!(
            after1["unmanaged-hook"],
            json!({"PostToolUse": [{"command": "/usr/bin/true"}]})
        );
        assert_eq!(
            after1["tape-sync"],
            json!({"SessionStart": [{"command": "/bin/sh -c 'tape sync'"}]})
        );
        assert_eq!(
            after1["bgx-auto-detach"]["PreToolUse"][0]["hooks"][0]["command"],
            json!(expected_cmd)
        );

        let bytes1 = fs::read(&hooks_path).unwrap();
        let n2 = sync_hooks(home, &host_cfg, Some(&harness_cfg), &mut warnings);
        assert_eq!(n2, 1);
        assert!(warnings.is_empty());
        assert_eq!(fs::read(&hooks_path).unwrap(), bytes1);
    }

    #[test]
    fn sync_hooks_claude_settings_target_preserves_settings_and_dedupes() {
        let tmp = TempDir::new("claude");
        let home = tmp.path();
        let settings_path = home.join(".claude/settings.json");
        fs::create_dir_all(settings_path.parent().unwrap()).unwrap();

        let existing = json!({
            "theme": "dark",
            "permissions": {"allow": ["Read"]},
            "hooks": {
                "Notification": [{"hooks": [{"type": "command", "command": "/usr/bin/paseo-notify"}]}],
                "PostToolUse": [{"hooks": [{"type": "command", "command": "/usr/bin/paseo-post"}]}]
            }
        });
        fs::write(&settings_path, serde_json::to_vec_pretty(&existing).unwrap()).unwrap();

        let host_cfg = json!({ "harnesses": ["claude"] }).as_object().unwrap().clone();
        let harness_cfg = json!({
            "claude": {
                "settingsTarget": "~/.claude/settings.json",
                "hooks": {
                    "PreToolUse": [
                        {
                            "matcher": "Bash",
                            "hooks": [{"type": "command", "command": "~/.local/bin/bgx-pretool"}]
                        }
                    ],
                    "SessionStart": [
                        {
                            "hooks": [{"type": "command", "command": "/bin/sh -c 'echo hi'"}]
                        }
                    ]
                }
            }
        })
        .as_object()
        .unwrap()
        .clone();

        let mut warnings = Vec::new();
        assert_eq!(sync_hooks(home, &host_cfg, Some(&harness_cfg), &mut warnings), 1);
        assert!(warnings.is_empty());

        let expected_cmd = format!("{}/.local/bin/bgx-pretool", home.display());
        let after1: Value = serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
        assert_eq!(after1["theme"], json!("dark"));
        assert_eq!(after1["permissions"], json!({"allow": ["Read"]}));
        assert_eq!(after1["hooks"]["Notification"].as_array().unwrap().len(), 1);
        assert_eq!(after1["hooks"]["PostToolUse"].as_array().unwrap().len(), 1);
        assert_eq!(after1["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
        assert_eq!(
            after1["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
            json!(expected_cmd)
        );
        assert_eq!(after1["hooks"]["SessionStart"].as_array().unwrap().len(), 1);

        // Second run must not duplicate entries
        assert_eq!(sync_hooks(home, &host_cfg, Some(&harness_cfg), &mut warnings), 1);
        let after2: Value = serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
        assert_eq!(after2, after1);
    }

    #[test]
    fn sync_hooks_codex_hooks_target_merges_nested_event_arrays_without_dupes() {
        let tmp = TempDir::new("codex");
        let home = tmp.path();
        let hooks_path = home.join(".codex/hooks.json");
        fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();

        let existing = json!({
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "shell",
                        "hooks": [{"type": "command", "command": "/usr/bin/paseo-pre"}]
                    }
                ],
                "Stop": [
                    {"hooks": [{"type": "command", "command": "/usr/bin/paseo-stop"}]}
                ]
            }
        });
        fs::write(&hooks_path, serde_json::to_vec_pretty(&existing).unwrap()).unwrap();

        let host_cfg = json!({ "harnesses": ["codex"] }).as_object().unwrap().clone();
        let harness_cfg = json!({
            "codex": {
                "hooksTarget": "~/.codex/hooks.json",
                "hooks": {
                    "hooks": {
                        "PreToolUse": [
                            {
                                "matcher": "shell",
                                "hooks": [{"type": "command", "command": "~/.local/bin/bgx-pretool"}]
                            }
                        ]
                    }
                }
            }
        })
        .as_object()
        .unwrap()
        .clone();

        let mut warnings = Vec::new();
        assert_eq!(sync_hooks(home, &host_cfg, Some(&harness_cfg), &mut warnings), 1);
        assert!(warnings.is_empty());

        let expected_cmd = format!("{}/.local/bin/bgx-pretool", home.display());
        let after1: Value = serde_json::from_slice(&fs::read(&hooks_path).unwrap()).unwrap();
        let pre = after1["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 2);
        assert_eq!(pre[0]["hooks"][0]["command"], json!("/usr/bin/paseo-pre"));
        assert_eq!(pre[1]["hooks"][0]["command"], json!(expected_cmd));
        assert_eq!(after1["hooks"]["Stop"].as_array().unwrap().len(), 1);

        // Idempotent second run
        assert_eq!(sync_hooks(home, &host_cfg, Some(&harness_cfg), &mut warnings), 1);
        let after2: Value = serde_json::from_slice(&fs::read(&hooks_path).unwrap()).unwrap();
        assert_eq!(after2, after1);
    }

    #[test]
    fn sync_hooks_skips_unassigned_harness() {
        let tmp = TempDir::new("skip");
        let home = tmp.path();
        let hooks_path = home.join(".gemini/config/hooks.json");

        let host_cfg = json!({ "harnesses": ["claude"] }).as_object().unwrap().clone();
        let harness_cfg = json!({
            "agy": {
                "hooksTarget": "~/.gemini/config/hooks.json",
                "hooks": {
                    "tape-sync": {
                        "SessionStart": [{"command": "~/.local/bin/tape"}]
                    }
                }
            }
        })
        .as_object()
        .unwrap()
        .clone();

        let mut warnings = Vec::new();
        assert_eq!(sync_hooks(home, &host_cfg, Some(&harness_cfg), &mut warnings), 0);
        assert!(warnings.is_empty());
        assert!(!hooks_path.exists());
    }
}
