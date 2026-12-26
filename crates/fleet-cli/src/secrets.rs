use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use fleet_core::{
    FleetConfig, SecretItem, SecretsConfig, VaultBackupState,
    default_backup_state_path, load_backup_state, parse_deadbolt_ref, save_backup_state,
};
use fleet_reconcile::{SSH_DEFAULT_OPTS, shell_quote};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeySource {
    pub vault: String,
    pub item: String,
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct DeadboltVaultProbe {
    #[serde(default)]
    id: String,
    #[serde(default)]
    members: Value,
    #[serde(default)]
    error: Value,
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct DeadboltStatusProbe {
    #[serde(default)]
    installed: bool,
    #[serde(default)]
    version: String,
    #[serde(default)]
    unlocked: bool,
    #[serde(default)]
    error: String,
    #[serde(default)]
    vaults: BTreeMap<String, DeadboltVaultProbe>,
    #[serde(default)]
    items: BTreeMap<String, BTreeMap<String, Vec<String>>>,
}

const SKIP_FIELDS: &[&str] = &[
    "id", "label", "title", "name", "type", "vault", "tags", "favorite", "created", "updated", "notes",
];

const REMOTE_SECRETS_PROBE_PY: &str = r#"import json, os, re, shutil, subprocess, sys
scfg = json.loads(sys.argv[1])
db = shutil.which('deadbolt') or os.path.expanduser('~/.local/bin/deadbolt')
if not os.path.exists(db):
  print(json.dumps({'installed': False, 'error': 'deadbolt not installed'})); sys.exit(0)
res = {'installed': True, 'version': None, 'unlocked': False, 'vaults': {}, 'items': {}}
st = subprocess.run([db, 'status', '--json'], capture_output=True, text=True, timeout=10)
if st.returncode != 0:
  res['error'] = (st.stderr or st.stdout).strip()[:120]; print(json.dumps(res)); sys.exit(0)
p = json.loads(st.stdout); so = p.get('status', {})
res['version'] = so.get('version'); res['unlocked'] = bool(so.get('unlocked'))
for v in so.get('vaults', []):
  res['vaults'][v.get('name')] = {'id': v.get('id'), 'members': v.get('members'), 'error': v.get('error')}
skip = {'id','title','name','type','vault','tags','favorite','created','updated','notes'}
if res['unlocked']:
  for vn in scfg.get('vaults', {}):
    if vn not in res['vaults']: continue
    lp = subprocess.run([db, '-v', vn, 'ls'], capture_output=True, text=True, timeout=10)
    if lp.returncode != 0: res['items'][vn] = {'_error': [(lp.stderr or lp.stdout).strip()[:80]]}; continue
    m = {}
    for ln in lp.stdout.splitlines():
      ln = ln.strip()
      if not ln: continue
      pts = ln.split('\t') if '\t' in ln else ln.split(None, 2)
      if len(pts) >= 2: m[pts[1].strip()] = pts[0].strip()
    vi = {}
    for iname, im in scfg.get('items', {}).items():
      if im.get('vault') != vn or iname not in m: continue
      sp = subprocess.run([db, '-v', vn, 'show', m[iname]], capture_output=True, text=True, timeout=10)
      flds = set()
      if sp.returncode == 0:
        for rl in sp.stdout.splitlines():
          r = rl.strip()
          mm = re.match(r'^([a-z][a-z0-9_-]{0,63})\s*[:=]\s*', r) or re.match(r'^([a-z][a-z0-9_-]{0,63})\s{2,}', r)
          if mm and mm.group(1) not in skip: flds.add(mm.group(1))
      vi[iname] = sorted(flds)
    res['items'][vn] = vi
print(json.dumps(res))
"#;

fn expand_path(p: &str) -> PathBuf {
    if p == "~"
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home);
    }
    if let Some(rest) = p.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(p)
}

fn deadbolt_bin_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".local").join("bin").join("deadbolt")
}

fn is_executable(p: &Path) -> bool {
    fs::metadata(p)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn deadbolt_exe() -> Result<PathBuf> {
    let primary = deadbolt_bin_path();
    if is_executable(&primary) {
        return Ok(primary);
    }
    if let Some(p) = find_in_path("deadbolt") {
        return Ok(p);
    }
    bail!(
        "deadbolt not found at {} or in PATH",
        primary.display()
    );
}

fn is_valid_db_field(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

fn is_valid_secret_item(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

fn parse_deadbolt_ls(output: &str) -> BTreeMap<String, String> {
    let mut mapping = BTreeMap::new();
    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = if line.contains('\t') {
            line.split('\t').collect()
        } else {
            line.split_whitespace().collect()
        };
        if parts.len() >= 2 {
            let short_id = parts[0].trim();
            let label = parts[1].trim();
            if !label.is_empty() && !short_id.is_empty() {
                mapping.insert(label.to_string(), short_id.to_string());
            }
        }
    }
    mapping
}

fn parse_deadbolt_show_fields(output: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(pos) = line.find(|c| c == ':' || c == '=') {
            let key = line[..pos].trim();
            if is_valid_db_field(key) && !SKIP_FIELDS.contains(&key) {
                seen.insert(key.to_string());
                continue;
            }
        }
        if let Some(pos) = line.find("  ") {
            let key = line[..pos].trim();
            if is_valid_db_field(key) && !SKIP_FIELDS.contains(&key) {
                seen.insert(key.to_string());
            }
        }
    }
    seen.into_iter().collect()
}

fn run_cmd(
    bin: &Path,
    args: &[String],
    cwd: Option<&Path>,
    extra_env: &[(&str, &str)],
    stdin_data: Option<&str>,
) -> (i32, String, String) {
    let mut cmd = Command::new(bin);
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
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

fn resolve_item_key_sources_inner(
    name: &str,
    items: &BTreeMap<String, SecretItem>,
    visiting: &mut BTreeSet<String>,
) -> BTreeMap<String, KeySource> {
    let mut out = BTreeMap::new();
    let Some(item) = items.get(name) else {
        return out;
    };
    if !visiting.insert(name.to_string()) {
        return out;
    }

    for parent in &item.extends {
        let inherited = resolve_item_key_sources_inner(parent, items, visiting);
        for (k, v) in inherited {
            out.insert(k, v);
        }
    }
    for (parent, keys) in &item.extends_keys {
        let inherited = resolve_item_key_sources_inner(parent, items, visiting);
        for k in keys {
            if let Some(v) = inherited.get(k) {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    for k in &item.keys {
        out.insert(
            k.clone(),
            KeySource {
                vault: item.vault.clone(),
                item: name.to_string(),
            },
        );
    }

    visiting.remove(name);
    out
}

/// Resolve all own and inherited secret keys for an item to their source `(vault, item)`.
pub fn resolve_item_key_sources(
    name: &str,
    items: &BTreeMap<String, SecretItem>,
) -> BTreeMap<String, KeySource> {
    let mut visiting = BTreeSet::new();
    resolve_item_key_sources_inner(name, items, &mut visiting)
}

/// Validate `secrets.json` referential integrity against `fleet.json`.
pub fn validate_secrets(scfg: &SecretsConfig, cfg: &FleetConfig) -> Vec<String> {
    let mut errs = Vec::new();
    for (vname, vault) in &scfg.vaults {
        if vault.vault_id.trim().is_empty() {
            errs.push(format!("vaults.{vname}: missing vaultId"));
        }
        for h in &vault.hosts {
            if !cfg.hosts.contains_key(h) {
                errs.push(format!("vaults.{vname}.hosts: unknown host '{h}'"));
            }
        }
        if let Some(backup) = &vault.backup {
            if backup.op_vault.trim().is_empty() {
                errs.push(format!("vaults.{vname}.backup.opVault: must be non-empty"));
            }
            if !backup.token_ref.starts_with("deadbolt://") {
                errs.push(format!(
                    "vaults.{vname}.backup.tokenRef: must start with 'deadbolt://'"
                ));
            } else if let Some((rv, ri, rf)) = parse_deadbolt_ref(&backup.token_ref) {
                if !scfg.vaults.contains_key(rv) {
                    errs.push(format!(
                        "vaults.{vname}.backup.tokenRef: unknown vault '{rv}'"
                    ));
                } else if let Some(ref_item) = scfg.items.get(ri) {
                    if ref_item.vault != rv {
                        errs.push(format!(
                            "vaults.{vname}.backup.tokenRef: item '{ri}' belongs to vault '{}', not '{rv}'",
                            ref_item.vault
                        ));
                    } else if !ref_item
                        .keys
                        .iter()
                        .any(|k| k.eq_ignore_ascii_case(rf))
                    {
                        errs.push(format!(
                            "vaults.{vname}.backup.tokenRef: unknown field '{rf}' in item '{ri}'"
                        ));
                    }
                } else {
                    errs.push(format!(
                        "vaults.{vname}.backup.tokenRef: unknown item '{ri}'"
                    ));
                }
            } else {
                errs.push(format!(
                    "vaults.{vname}.backup.tokenRef: expected deadbolt://<vault>/<item>/<field>"
                ));
            }
        }
    }
    for (iname, item) in &scfg.items {
        if !is_valid_secret_item(iname) {
            errs.push(format!("items.{iname}: invalid item name"));
        }
        if !scfg.vaults.contains_key(&item.vault) {
            errs.push(format!("items.{iname}.vault: unknown vault '{}'", item.vault));
        }
        for parent in &item.extends {
            if !scfg.items.contains_key(parent) {
                errs.push(format!("items.{iname}.extends: unknown item '{parent}'"));
            }
        }
        for parent in item.extends_keys.keys() {
            if !scfg.items.contains_key(parent) {
                errs.push(format!("items.{iname}.extendsKeys: unknown item '{parent}'"));
            }
        }
        for k in &item.keys {
            if !is_valid_db_field(&k.to_ascii_lowercase()) {
                errs.push(format!("items.{iname}.keys: invalid key name '{k}'"));
            }
        }
    }
    errs
}

/// Execute `fleet secrets validate`.
pub fn run_validate(agents_dir: &Path) -> Result<bool> {
    let cfg = FleetConfig::load(agents_dir.join("fleet.json"))
        .with_context(|| format!("load {}/fleet.json", agents_dir.display()))?;
    let scfg = SecretsConfig::load(agents_dir.join("secrets.json"))
        .with_context(|| format!("load {}/secrets.json", agents_dir.display()))?;
    let errs = validate_secrets(&scfg, &cfg);
    if !errs.is_empty() {
        eprintln!("Found {} validation error(s) in secrets.json:", errs.len());
        for e in errs {
            eprintln!("  - {e}");
        }
        return Ok(false);
    }
    let total_keys: usize = scfg.items.values().map(|it| it.keys.len()).sum();
    println!(
        "secrets.json valid ({} vaults, {} items, {} keys)",
        scfg.vaults.len(),
        scfg.items.len(),
        total_keys
    );
    Ok(true)
}

fn probe_deadbolt_local(scfg: &SecretsConfig) -> DeadboltStatusProbe {
    let Ok(db) = deadbolt_exe() else {
        return DeadboltStatusProbe {
            installed: false,
            error: "deadbolt not installed".to_string(),
            ..Default::default()
        };
    };
    let mut res = DeadboltStatusProbe {
        installed: true,
        ..Default::default()
    };
    let (rc, out, err_out) = run_cmd(
        &db,
        &["status".to_string(), "--json".to_string()],
        None,
        &[],
        None,
    );
    if rc != 0 {
        let msg = if !err_out.trim().is_empty() {
            err_out.trim()
        } else {
            out.trim()
        };
        res.error = msg.chars().take(120).collect();
        return res;
    }
    let parsed: Value = match serde_json::from_str(&out) {
        Ok(v) => v,
        Err(err) => {
            res.error = format!("status parse error: {err}");
            return res;
        }
    };
    let status = &parsed["status"];
    res.version = status["version"].as_str().unwrap_or("").to_string();
    res.unlocked = status["unlocked"].as_bool().unwrap_or(false);
    if let Some(vaults) = status["vaults"].as_array() {
        for v in vaults {
            if let Some(name) = v["name"].as_str() {
                res.vaults.insert(
                    name.to_string(),
                    DeadboltVaultProbe {
                        id: v["id"].as_str().unwrap_or("").to_string(),
                        members: v["members"].clone(),
                        error: v["error"].clone(),
                    },
                );
            }
        }
    }
    if !res.unlocked {
        return res;
    }

    for vname in scfg.vaults.keys() {
        if !res.vaults.contains_key(vname) {
            continue;
        }
        let (ls_rc, ls_out, ls_err) = run_cmd(
            &db,
            &["-v".to_string(), vname.clone(), "ls".to_string()],
            None,
            &[],
            None,
        );
        if ls_rc != 0 {
            let msg = if !ls_err.trim().is_empty() {
                ls_err.trim()
            } else {
                ls_out.trim()
            };
            let mut err_map = BTreeMap::new();
            err_map.insert("_error".to_string(), vec![msg.chars().take(80).collect()]);
            res.items.insert(vname.clone(), err_map);
            continue;
        }
        let label_to_id = parse_deadbolt_ls(&ls_out);
        let mut v_items = BTreeMap::new();
        for iname in &scfg.item_order {
            let Some(imeta) = scfg.items.get(iname) else {
                continue;
            };
            if &imeta.vault != vname {
                continue;
            }
            let Some(sid) = label_to_id.get(iname) else {
                continue;
            };
            // Never pass --reveal — extract field names only from masked output.
            let (sh_rc, sh_out, _) = run_cmd(
                &db,
                &[
                    "-v".to_string(),
                    vname.clone(),
                    "show".to_string(),
                    sid.clone(),
                ],
                None,
                &[],
                None,
            );
            if sh_rc == 0 {
                v_items.insert(iname.clone(), parse_deadbolt_show_fields(&sh_out));
            } else {
                v_items.insert(iname.clone(), Vec::new());
            }
        }
        res.items.insert(vname.clone(), v_items);
    }
    res
}

/// Execute `fleet secrets status [--host <host>]`.
pub fn run_status(
    agents_dir: &Path,
    host_name: Option<&str>,
) -> Result<(bool, Vec<Vec<String>>)> {
    let cfg = FleetConfig::load(agents_dir.join("fleet.json"))
        .with_context(|| format!("load {}/fleet.json", agents_dir.display()))?;
    let scfg = SecretsConfig::load(agents_dir.join("secrets.json"))
        .with_context(|| format!("load {}/secrets.json", agents_dir.display()))?;
    let (local_name, _) = cfg.resolve_local_host("", agents_dir)?;

    let target_label = host_name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&local_name)
        .to_string();

    let probe = if target_label == local_name {
        probe_deadbolt_local(&scfg)
    } else {
        let host = cfg
            .hosts
            .get(&target_label)
            .ok_or_else(|| {
                anyhow!(
                    "Unknown host: {target_label}. Valid: {}",
                    cfg.host_order.join(", ")
                )
            })?;
        let ssh_target = host
            .ssh
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Host '{target_label}' has no ssh target configured"))?;
        let scfg_json = serde_json::to_string(&scfg.raw)?;
        let remote_cmd = format!(
            "export PATH=\"$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:$PATH\"; python3 -c {} {}",
            shell_quote(REMOTE_SECRETS_PROBE_PY),
            shell_quote(&scfg_json),
        );
        let mut args: Vec<String> = SSH_DEFAULT_OPTS.iter().map(|s| (*s).to_string()).collect();
        args.push(ssh_target.to_string());
        args.push(remote_cmd);
        let (rc, stdout, stderr) = run_cmd(Path::new("ssh"), &args, None, &[], None);
        if rc != 0 {
            let msg = if !stderr.trim().is_empty() {
                stderr.trim()
            } else {
                stdout.trim()
            };
            println!("Host {target_label}: ERR {}", msg.chars().take(160).collect::<String>());
            return Ok((false, Vec::new()));
        }
        serde_json::from_str(&stdout)
            .with_context(|| format!("parse remote probe output from {target_label}"))?
    };

    if !probe.installed {
        println!("Host {target_label}: deadbolt not installed");
        return Ok((false, Vec::new()));
    }
    let state = if probe.unlocked { "unlocked" } else { "LOCKED" };
    let ver = if probe.version.is_empty() {
        "unknown"
    } else {
        &probe.version
    };
    println!("Host: {target_label} | Deadbolt: {ver} | State: {state}");
    if !probe.error.is_empty() {
        println!("Error: {}", probe.error);
    }

    let mut rows = Vec::new();
    for iname in &scfg.item_order {
        let Some(imeta) = scfg.items.get(iname) else {
            continue;
        };
        let vname = &imeta.vault;
        let on_host = scfg
            .vaults
            .get(vname)
            .is_some_and(|v| v.hosts.iter().any(|h| h == &target_label));
        let want_fields: BTreeSet<String> =
            imeta.keys.iter().map(|k| k.to_ascii_lowercase()).collect();
        let resolved_all = resolve_item_key_sources(iname, &scfg.items);
        let inh_count = resolved_all.len().saturating_sub(want_fields.len());
        let src_type = imeta
            .op_source
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("-");

        if want_fields.is_empty() && inh_count > 0 {
            let st = if on_host { "inherited" } else { "n/a (host)" };
            rows.push(vec![
                vname.clone(),
                iname.clone(),
                src_type.to_string(),
                format!("0+{inh_count}"),
                st.to_string(),
            ]);
            continue;
        }
        let fields_total = if inh_count > 0 {
            format!("{}+{}", want_fields.len(), inh_count)
        } else {
            format!("{}", want_fields.len())
        };
        if !on_host {
            rows.push(vec![
                vname.clone(),
                iname.clone(),
                src_type.to_string(),
                fields_total,
                "n/a (host)".to_string(),
            ]);
            continue;
        }
        if !probe.unlocked {
            rows.push(vec![
                vname.clone(),
                iname.clone(),
                src_type.to_string(),
                fields_total,
                "locked".to_string(),
            ]);
            continue;
        }
        let Some(v_map) = probe.items.get(vname) else {
            rows.push(vec![
                vname.clone(),
                iname.clone(),
                src_type.to_string(),
                fields_total,
                "err".to_string(),
            ]);
            continue;
        };
        if v_map.contains_key("_error") {
            rows.push(vec![
                vname.clone(),
                iname.clone(),
                src_type.to_string(),
                fields_total,
                "err".to_string(),
            ]);
            continue;
        }
        let Some(item_fields) = v_map.get(iname) else {
            let miss_lbl = if inh_count > 0 {
                format!("0/{}+{inh_count}", want_fields.len())
            } else {
                format!("0/{}", want_fields.len())
            };
            rows.push(vec![
                vname.clone(),
                iname.clone(),
                src_type.to_string(),
                miss_lbl,
                "missing".to_string(),
            ]);
            continue;
        };
        let have_fields: BTreeSet<&str> = item_fields
            .iter()
            .map(String::as_str)
            .filter(|f| !matches!(*f, "meta_description" | "meta_used_in" | "meta_how_to_obtain"))
            .collect();
        let mut present = 0usize;
        let mut missing = Vec::new();
        for wf in &want_fields {
            if have_fields.contains(wf.as_str()) {
                present += 1;
            } else {
                missing.push(wf.as_str());
            }
        }
        let status_str = if missing.is_empty() {
            "ok".to_string()
        } else {
            let show: Vec<&str> = missing.iter().copied().take(3).collect();
            let suffix = if missing.len() > 3 { "..." } else { "" };
            format!("missing:{}{suffix}", show.join(","))
        };
        let pres_lbl = if inh_count > 0 {
            format!("{present}/{}+{inh_count}", want_fields.len())
        } else {
            format!("{present}/{}", want_fields.len())
        };
        rows.push(vec![
            vname.clone(),
            iname.clone(),
            src_type.to_string(),
            pres_lbl,
            status_str,
        ]);
    }
    Ok((true, rows))
}

fn keychain_secret(service: &str) -> Result<String> {
    let (rc, out, _) = run_cmd(
        Path::new("security"),
        &[
            "find-generic-password".to_string(),
            "-s".to_string(),
            service.to_string(),
            "-w".to_string(),
        ],
        None,
        &[],
        None,
    );
    if rc != 0 {
        bail!("Keychain lookup failed for service '{service}'");
    }
    let val = out.trim().to_string();
    if val.is_empty() {
        bail!("Keychain item '{service}' is empty");
    }
    Ok(val)
}

fn extract_op_item_value(item_obj: &Value, preferred: &[&str]) -> Option<String> {
    let fields = item_obj.get("fields")?.as_array()?;
    let mut by_label = BTreeMap::new();
    let mut by_id = BTreeMap::new();
    for f in fields {
        let Some(val) = f.get("value").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        if let Some(lbl) = f.get("label").and_then(Value::as_str) {
            by_label.insert(lbl.to_ascii_lowercase(), val.to_string());
        }
        if let Some(id) = f.get("id").and_then(Value::as_str) {
            by_id.insert(id.to_ascii_lowercase(), val.to_string());
        }
    }
    for cand in preferred {
        let cl = cand.to_ascii_lowercase();
        if let Some(v) = by_label.get(&cl) {
            return Some(v.clone());
        }
        if let Some(v) = by_id.get(&cl) {
            return Some(v.clone());
        }
    }
    for f in fields {
        let Some(val) = f.get("value").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let ftype = f
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        let fid = f.get("id").and_then(Value::as_str).unwrap_or("");
        if matches!(ftype.as_str(), "CONCEALED" | "PASSWORD" | "STRING")
            && (fid != "notesPlain" || fields.len() == 1)
        {
            return Some(val.to_string());
        }
    }
    None
}

fn str_slice_from_value(v: Option<&Value>) -> Option<Vec<String>> {
    let arr = v?.as_array()?;
    Some(
        arr.iter()
            .filter_map(Value::as_str)
            .map(ToString::to_string)
            .collect(),
    )
}

fn fetch_single_op_source(
    iname: &str,
    op_src: &Value,
    keys: &[String],
    agents_dir: &Path,
    is_multi_sub: bool,
) -> Result<BTreeMap<String, String>> {
    let stype = op_src.get("type").and_then(Value::as_str).unwrap_or("");
    if stype == "manual" {
        return Ok(BTreeMap::new());
    }
    if stype == "multi" {
        let mut merged = BTreeMap::new();
        if let Some(sources) = op_src.get("sources").and_then(Value::as_array) {
            for (idx, sub) in sources.iter().enumerate() {
                let sub_keys = str_slice_from_value(sub.get("keys"))
                    .unwrap_or_else(|| keys.to_vec());
                let vals = fetch_single_op_source(
                    &format!("{iname}.sources[{idx}]"),
                    sub,
                    &sub_keys,
                    agents_dir,
                    true,
                )?;
                merged.extend(vals);
            }
        }
        return Ok(merged);
    }

    if stype == "op-environment" {
        let env_tools_dir = agents_dir.join("tools").join("env-tools");
        let dump_script = env_tools_dir.join("dump-env.mjs");
        if !dump_script.is_file() {
            bail!("Missing helper {}", dump_script.display());
        }
        let node = find_in_path("node")
            .ok_or_else(|| anyhow!("node is required for op-environment sync"))?;
        let kc = op_src.get("keychain").and_then(Value::as_str).unwrap_or("");
        let mut args = vec![
            dump_script.to_string_lossy().into_owned(),
            "--keychain".to_string(),
            kc.to_string(),
        ];
        if let Some(env_ids) = str_slice_from_value(op_src.get("envIds")) {
            for eid in env_ids {
                args.push("--env".to_string());
                args.push(eid);
            }
        }
        for k in keys {
            args.push("--key".to_string());
            args.push(k.clone());
        }
        let (rc, out, _) = run_cmd(&node, &args, Some(&env_tools_dir), &[], None);
        if rc != 0 {
            bail!("op-environment fetch failed for {iname} (rc={rc})");
        }
        let data: Value = serde_json::from_str(&out)
            .with_context(|| format!("op-environment parse failed for {iname}"))?;
        let mut res = BTreeMap::new();
        for k in keys {
            if let Some(val) = data.get(k)
                && !val.is_null()
            {
                let sv = match val {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                if !sv.is_empty() {
                    res.insert(k.clone(), sv);
                }
            }
        }
        return Ok(res);
    }

    let op_exe = find_in_path("op").ok_or_else(|| anyhow!("op CLI not found in PATH"))?;
    let kc = op_src.get("keychain").and_then(Value::as_str).unwrap_or("");
    let token = keychain_secret(kc)?;
    let vault_id = op_src.get("vaultId").and_then(Value::as_str).unwrap_or("");
    let env = [("OP_SERVICE_ACCOUNT_TOKEN", token.as_str())];

    if stype == "op-item-fields" {
        let item_id = op_src.get("itemId").and_then(Value::as_str).unwrap_or("");
        let (rc, out, _) = run_cmd(
            &op_exe,
            &[
                "item".to_string(),
                "get".to_string(),
                item_id.to_string(),
                "--vault".to_string(),
                vault_id.to_string(),
                "--format=json".to_string(),
            ],
            None,
            &env,
            None,
        );
        if rc != 0 {
            bail!("op item get failed for {iname} (rc={rc})");
        }
        let item_obj: Value = serde_json::from_str(&out)?;
        let wanted: BTreeSet<String> = keys.iter().map(|k| k.to_ascii_uppercase()).collect();
        let mut res = BTreeMap::new();
        if let Some(fields) = item_obj.get("fields").and_then(Value::as_array) {
            for f in fields {
                let Some(val) = f.get("value").filter(|v| !v.is_null()) else {
                    continue;
                };
                let sv = match val {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                if sv.is_empty() {
                    continue;
                }
                let lbl = f
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_uppercase();
                let fid = f
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_uppercase();
                if wanted.contains(&lbl) {
                    res.insert(lbl, sv);
                } else if wanted.contains(&fid) {
                    res.insert(fid, sv);
                }
            }
        }
        return Ok(res);
    }

    if stype == "op-vault-items" {
        let mut item_ids: BTreeMap<String, String> = BTreeMap::new();
        if let Some(raw_ids) = op_src.get("itemIds").and_then(Value::as_object) {
            for (k, v) in raw_ids {
                if let Some(s) = v.as_str() {
                    item_ids.insert(k.clone(), s.to_string());
                }
            }
        }
        let has_explicit_keys = str_slice_from_value(op_src.get("keys")).is_some();
        let target_keys: Vec<String> =
            if is_multi_sub && !item_ids.is_empty() && !has_explicit_keys {
                keys.iter()
                    .filter(|k| item_ids.contains_key(*k))
                    .cloned()
                    .collect()
            } else {
                keys.to_vec()
            };
        let missing_ids: Vec<&String> = target_keys
            .iter()
            .filter(|k| !item_ids.contains_key(*k))
            .collect();
        if !missing_ids.is_empty() {
            let (rc, out, _) = run_cmd(
                &op_exe,
                &[
                    "item".to_string(),
                    "list".to_string(),
                    "--vault".to_string(),
                    vault_id.to_string(),
                    "--format=json".to_string(),
                ],
                None,
                &env,
                None,
            );
            if rc != 0 {
                bail!("op item list failed for vault {vault_id} (rc={rc})");
            }
            let listed: Value = serde_json::from_str(&out)?;
            let mut by_title = BTreeMap::new();
            if let Some(arr) = listed.as_array() {
                for it in arr {
                    if let (Some(id), Some(title)) = (
                        it.get("id").and_then(Value::as_str),
                        it.get("title").and_then(Value::as_str),
                    ) {
                        by_title.insert(title.to_string(), id.to_string());
                    }
                }
            }
            for k in missing_ids {
                if let Some(iid) = by_title.get(k) {
                    item_ids.insert(k.clone(), iid.clone());
                }
            }
        }
        let default_field = op_src
            .get("defaultField")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("production");
        let preferred = [default_field, "production", "credential", "password", "notesPlain"];
        let mut res = BTreeMap::new();
        for k in &target_keys {
            let Some(iid) = item_ids.get(k) else {
                continue;
            };
            let (rc, out, _) = run_cmd(
                &op_exe,
                &[
                    "item".to_string(),
                    "get".to_string(),
                    iid.clone(),
                    "--vault".to_string(),
                    vault_id.to_string(),
                    "--format=json".to_string(),
                ],
                None,
                &env,
                None,
            );
            if rc != 0 {
                bail!("op item get failed for {iname}/{k} (rc={rc})");
            }
            let item_obj: Value = serde_json::from_str(&out)?;
            if let Some(val) = extract_op_item_value(&item_obj, &preferred) {
                res.insert(k.clone(), val);
            }
        }
        return Ok(res);
    }

    bail!("Unsupported opSource type: {stype}");
}

fn upsert_deadbolt_note(
    vault: &str,
    item_name: &str,
    fields_map: &BTreeMap<String, String>,
    plain_fields: &BTreeMap<String, String>,
    tags: &[String],
) -> Result<usize> {
    if fields_map.is_empty() && plain_fields.is_empty() && tags.is_empty() {
        return Ok(0);
    }
    let db = deadbolt_exe()?;
    let (ls_rc, ls_out, _) = run_cmd(
        &db,
        &["-v".to_string(), vault.to_string(), "ls".to_string()],
        None,
        &[],
        None,
    );
    if ls_rc != 0 {
        bail!("deadbolt ls failed for vault '{vault}' (rc={ls_rc})");
    }
    let label_to_id = parse_deadbolt_ls(&ls_out);
    let mut target_id = label_to_id.get(item_name).cloned().unwrap_or_default();

    let f_keys: Vec<&String> = fields_map.keys().collect();
    let mut tag_args = Vec::new();
    for t in tags {
        tag_args.push("--tag".to_string());
        tag_args.push(t.clone());
    }

    let mut start_idx = 0usize;
    if target_id.is_empty() {
        let mut args = vec![
            "-v".to_string(),
            vault.to_string(),
            "new".to_string(),
            "note".to_string(),
            "--name".to_string(),
            item_name.to_string(),
        ];
        args.extend(tag_args);
        let stdin_val = if let Some(first_key) = f_keys.first() {
            args.push(format!("{first_key}:secret=-"));
            start_idx = 1;
            Some(fields_map[*first_key].as_str())
        } else {
            None
        };
        let (rc, out, _) = run_cmd(&db, &args, None, &[], stdin_val);
        if rc != 0 {
            bail!("deadbolt new note failed for {vault}/{item_name} (rc={rc})");
        }
        let first_line = out.lines().next().unwrap_or("").trim();
        target_id = if !first_line.is_empty() {
            first_line.to_string()
        } else {
            item_name.to_string()
        };
    } else if !tag_args.is_empty() {
        let mut args = vec![
            "-v".to_string(),
            vault.to_string(),
            "set".to_string(),
            target_id.clone(),
        ];
        args.extend(tag_args);
        let (rc, _, _) = run_cmd(&db, &args, None, &[], None);
        if rc != 0 {
            bail!("deadbolt tag set failed for {vault}/{item_name} (rc={rc})");
        }
    }

    for fk in &f_keys[start_idx..] {
        let val = &fields_map[*fk];
        let (rc, _, _) = run_cmd(
            &db,
            &[
                "-v".to_string(),
                vault.to_string(),
                "set".to_string(),
                target_id.clone(),
                format!("{fk}:secret=-"),
            ],
            None,
            &[],
            Some(val.as_str()),
        );
        if rc != 0 {
            bail!("deadbolt set failed for {vault}/{item_name}/{fk} (rc={rc})");
        }
    }

    for (pk, pv) in plain_fields {
        let (rc, _, _) = run_cmd(
            &db,
            &[
                "-v".to_string(),
                vault.to_string(),
                "set".to_string(),
                target_id.clone(),
                format!("{pk}={pv}"),
            ],
            None,
            &[],
            None,
        );
        if rc != 0 {
            bail!("deadbolt meta set failed for {vault}/{item_name}/{pk} (rc={rc})");
        }
    }
    Ok(f_keys.len())
}

/// Execute `fleet secrets sync [--dry-run] [--vault <v>] [--item <i>]`.
pub fn run_sync(
    agents_dir: &Path,
    dry_run: bool,
    vault_filter: Option<&str>,
    item_filter: Option<&str>,
) -> Result<(bool, Vec<Vec<String>>)> {
    let cfg = FleetConfig::load(agents_dir.join("fleet.json"))
        .with_context(|| format!("load {}/fleet.json", agents_dir.display()))?;
    let scfg = SecretsConfig::load(agents_dir.join("secrets.json"))
        .with_context(|| format!("load {}/secrets.json", agents_dir.display()))?;
    let (local_name, local_host) = cfg.resolve_local_host("", agents_dir)?;

    if !dry_run && local_host.ssh.as_deref().is_some_and(|s| !s.is_empty()) {
        bail!(
            "fleet secrets sync is primary-host-only (current host: {local_name})"
        );
    }

    let selected: Vec<&String> = scfg
        .item_order
        .iter()
        .filter(|iname| {
            let Some(imeta) = scfg.items.get(*iname) else {
                return false;
            };
            if let Some(vf) = vault_filter
                && !vf.is_empty()
                && imeta.vault != vf
            {
                return false;
            }
            if let Some(itf) = item_filter
                && !itf.is_empty()
                && iname.as_str() != itf
            {
                return false;
            }
            true
        })
        .collect();

    if selected.is_empty() {
        println!("No matching items in secrets.json.");
        return Ok((true, Vec::new()));
    }

    if dry_run {
        let rows = selected
            .into_iter()
            .filter_map(|iname| {
                let imeta = scfg.items.get(iname)?;
                let stype = imeta
                    .op_source
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("-");
                let action = if imeta.keys.is_empty()
                    && (!imeta.extends.is_empty() || !imeta.extends_keys.is_empty())
                {
                    "skip (inherited)"
                } else if stype == "manual" {
                    "skip (manual)"
                } else {
                    "would-sync"
                };
                Some(vec![
                    imeta.vault.clone(),
                    iname.clone(),
                    imeta.keys.len().to_string(),
                    stype.to_string(),
                    action.to_string(),
                ])
            })
            .collect();
        return Ok((true, rows));
    }

    let mut synced_any = false;
    let mut all_ok = true;
    for iname in selected {
        let Some(imeta) = scfg.items.get(iname) else {
            continue;
        };
        let vname = &imeta.vault;
        let stype = imeta
            .op_source
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("");
        if imeta.keys.is_empty() && (!imeta.extends.is_empty() || !imeta.extends_keys.is_empty()) {
            println!("[skip] {vname}/{iname}: all keys inherited (no own keys to sync)");
            continue;
        }
        if stype == "manual" {
            println!("[skip] {vname}/{iname}: manual source (use `fleet secrets push`)");
            continue;
        }
        let vals = match fetch_single_op_source(iname, &imeta.op_source, &imeta.keys, agents_dir, false) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("[err]  {vname}/{iname}: {err:#}");
                all_ok = false;
                continue;
            }
        };
        let lowered: BTreeMap<String, String> = vals
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect();
        let mut plain_meta = BTreeMap::new();
        plain_meta.insert("meta_description".to_string(), imeta.description.clone());
        plain_meta.insert("meta_used_in".to_string(), imeta.used_in.join(", "));
        plain_meta.insert("meta_how_to_obtain".to_string(), imeta.how_to_obtain.clone());

        let tag_proj = imeta
            .project
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(iname.as_str())
            .to_string();
        let item_tags = vec![tag_proj, "managed/fleet".to_string()];

        let count = match upsert_deadbolt_note(vname, iname, &lowered, &plain_meta, &item_tags) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("[err]  {vname}/{iname}: {err:#}");
                all_ok = false;
                continue;
            }
        };
        let missing: Vec<&str> = imeta
            .keys
            .iter()
            .filter(|k| !vals.contains_key(*k))
            .map(String::as_str)
            .collect();
        let suffix = if missing.is_empty() {
            String::new()
        } else {
            format!(" (missing {}: {})", missing.len(), missing.join(", "))
        };
        println!(
            "[ok]   {vname}/{iname}: upserted {count}/{} key(s){suffix}",
            imeta.keys.len()
        );
        if count > 0 {
            synced_any = true;
        }
    }

    if synced_any {
        let db = deadbolt_exe()?;
        let (src, _, _) = run_cmd(&db, &["sync".to_string()], None, &[], None);
        if src != 0 {
            eprintln!("[err]  deadbolt sync failed (rc={src})");
            all_ok = false;
        } else {
            println!("[ok]   deadbolt sync completed");
        }
    }
    Ok((all_ok, Vec::new()))
}

fn resolve_project_dir_local(
    cfg: &FleetConfig,
    agents_dir: &Path,
    project_key: &str,
) -> Result<PathBuf> {
    let (local_name, host_cfg) = cfg.resolve_local_host("", agents_dir)?;
    if let Some(proj) = cfg.projects.get(project_key) {
        let rel = proj
            .host_paths
            .get(&local_name)
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(project_key);
        let p = Path::new(rel);
        return Ok(if p.is_absolute() {
            p.to_path_buf()
        } else {
            PathBuf::from(&host_cfg.work_dir).join(rel)
        });
    }
    for proj in cfg.projects.values() {
        if let Some(inst) = proj.instances.get(project_key) {
            let rel = if inst.path.is_empty() {
                project_key
            } else {
                &inst.path
            };
            let p = Path::new(rel);
            return Ok(if p.is_absolute() {
                p.to_path_buf()
            } else {
                PathBuf::from(&host_cfg.work_dir).join(rel)
            });
        }
    }
    bail!("Cannot resolve directory for project/instance '{project_key}' (pass --dir)");
}

fn write_ephemeral_template(suffix: &str, lines: &[String]) -> Result<PathBuf> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "fleet-db-{}-{nanos}{suffix}",
        std::process::id()
    ));
    let mut f = fs::File::create(&path)?;
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    writeln!(f, "{}", lines.join("\n"))?;
    Ok(path)
}

/// Execute `fleet secrets hydrate <target> [--dir <path>]`.
pub fn run_hydrate(
    agents_dir: &Path,
    target: &str,
    dir_override: Option<&str>,
) -> Result<bool> {
    let cfg = FleetConfig::load(agents_dir.join("fleet.json"))
        .with_context(|| format!("load {}/fleet.json", agents_dir.display()))?;
    let scfg = SecretsConfig::load(agents_dir.join("secrets.json"))
        .with_context(|| format!("load {}/secrets.json", agents_dir.display()))?;

    let matches: Vec<String> = if scfg.items.contains_key(target) {
        vec![target.to_string()]
    } else {
        scfg.item_order
            .iter()
            .filter(|iname| {
                scfg.items
                    .get(*iname)
                    .and_then(|it| it.project.as_deref())
                    == Some(target)
            })
            .cloned()
            .collect()
    };
    if matches.is_empty() {
        bail!("No item or project '{target}' found in secrets.json");
    }
    let db = deadbolt_exe()?;

    for iname in matches {
        let Some(imeta) = scfg.items.get(&iname) else {
            continue;
        };
        let target_file = imeta
            .target_file
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Item '{iname}' has no targetFile configured in secrets.json"))?;

        let base_dir = if let Some(d) = dir_override.filter(|s| !s.is_empty()) {
            let expanded = expand_path(d);
            std::fs::canonicalize(&expanded).unwrap_or(expanded)
        } else {
            let proj_key = imeta.project.as_deref().unwrap_or("");
            resolve_project_dir_local(&cfg, agents_dir, proj_key)?
        };
        let out_path = base_dir.join(target_file);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut lines = Vec::new();
        for (pk, pv) in &imeta.plain {
            lines.push(format!("{pk}={pv}"));
        }
        let key_sources = resolve_item_key_sources(&iname, &scfg.items);
        for (k, src) in &key_sources {
            lines.push(format!(
                "{k}={{{{ deadbolt://{}/{}/{} }}}}",
                src.vault,
                src.item,
                k.to_ascii_lowercase()
            ));
        }

        let tmp_path = write_ephemeral_template(".tpl", &lines)?;
        let (rc, _, _) = run_cmd(
            &db,
            &[
                "inject".to_string(),
                "-i".to_string(),
                tmp_path.to_string_lossy().into_owned(),
                "-o".to_string(),
                out_path.to_string_lossy().into_owned(),
                "--force".to_string(),
            ],
            None,
            &[],
            None,
        );
        let _ = fs::remove_file(&tmp_path);
        if rc != 0 {
            eprintln!("[err]  hydrate {iname} -> {} failed (rc={rc})", out_path.display());
            return Ok(false);
        }
        let own_n = imeta.keys.len();
        let inh_n = key_sources.len().saturating_sub(own_n);
        let sec_lbl = if inh_n > 0 {
            format!("{own_n}+{inh_n} inherited")
        } else {
            format!("{own_n} secrets")
        };
        println!(
            "[ok]   hydrated {iname} -> {} ({sec_lbl}, {} plain)",
            out_path.display(),
            imeta.plain.len()
        );
    }
    Ok(true)
}

/// Execute `fleet secrets run <item> -- <cmd...>`.
pub fn run_exec(agents_dir: &Path, item_name: &str, cmd_args: &[String]) -> Result<i32> {
    let scfg = SecretsConfig::load(agents_dir.join("secrets.json"))
        .with_context(|| format!("load {}/secrets.json", agents_dir.display()))?;
    let imeta = scfg
        .items
        .get(item_name)
        .ok_or_else(|| anyhow!("Unknown item '{item_name}' in secrets.json"))?;

    let args = if cmd_args.first().map(String::as_str) == Some("--") {
        &cmd_args[1..]
    } else {
        cmd_args
    };
    if args.is_empty() {
        bail!("fleet secrets run requires a command after --");
    }

    let mut lines = Vec::new();
    for (pk, pv) in &imeta.plain {
        lines.push(format!("{pk}={pv}"));
    }
    let key_sources = resolve_item_key_sources(item_name, &scfg.items);
    for (k, src) in &key_sources {
        lines.push(format!(
            "{k}=deadbolt://{}/{}/{}",
            src.vault,
            src.item,
            k.to_ascii_lowercase()
        ));
    }

    let db = deadbolt_exe()?;
    let tmp_path = write_ephemeral_template(".env.tpl", &lines)?;
    let status = Command::new(&db)
        .arg("run")
        .arg("--env-file")
        .arg(&tmp_path)
        .arg("--")
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status();
    let _ = fs::remove_file(&tmp_path);

    match status {
        Ok(s) => Ok(s.code().unwrap_or(1)),
        Err(err) => Err(err.into()),
    }
}

/// Parse `KEY=VALUE` lines into lowercase Deadbolt field names.
pub fn parse_kv_text(text: &str) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for raw in text.lines() {
        let mut line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("export ") {
            line = rest.trim();
        }
        let Some(eq) = line.find('=') else {
            continue;
        };
        let k = line[..eq].trim();
        let mut v = line[eq + 1..].trim();
        if v.len() >= 2 {
            let first = v.as_bytes()[0];
            let last = v.as_bytes()[v.len() - 1];
            if first == last && (first == b'\'' || first == b'"') {
                v = &v[1..v.len() - 1];
            }
        }
        let kl = k.to_ascii_lowercase();
        if !is_valid_db_field(&kl) {
            bail!("Invalid key name '{k}' (maps to '{kl}')");
        }
        out.insert(kl, v.to_string());
    }
    Ok(out)
}

/// Summary record for a single item processed by `fleet secrets backup`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupItemResult {
    pub vault: String,
    #[serde(rename = "opVault")]
    pub op_vault: String,
    pub item: String,
    pub action: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Overall report returned by `fleet secrets backup`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupReport {
    #[serde(rename = "dryRun")]
    pub dry_run: bool,
    pub ok: bool,
    #[serde(rename = "backedUp")]
    pub backed_up: usize,
    pub unchanged: usize,
    pub skipped: usize,
    pub errors: usize,
    pub items: Vec<BackupItemResult>,
}

/// Compute a deterministic SHA-256 hex digest over sorted `(field_name, value)` pairs
/// and item provenance (`description`, `usedIn`, `howToObtain`).
pub fn compute_backup_digest(
    secret_fields: &BTreeMap<String, String>,
    plain_fields: &BTreeMap<String, String>,
    description: &str,
    used_in: &[String],
    how_to_obtain: &str,
) -> String {
    let mut hasher = Sha256::new();
    let feed_str = |h: &mut Sha256, s: &str| {
        h.update((s.len() as u64).to_le_bytes());
        h.update(s.as_bytes());
    };
    hasher.update(b"secret\0");
    hasher.update((secret_fields.len() as u64).to_le_bytes());
    for (k, v) in secret_fields {
        feed_str(&mut hasher, k);
        feed_str(&mut hasher, v);
    }
    hasher.update(b"plain\0");
    hasher.update((plain_fields.len() as u64).to_le_bytes());
    for (k, v) in plain_fields {
        feed_str(&mut hasher, k);
        feed_str(&mut hasher, v);
    }
    hasher.update(b"desc\0");
    feed_str(&mut hasher, description);
    hasher.update(b"used_in\0");
    hasher.update((used_in.len() as u64).to_le_bytes());
    for u in used_in {
        feed_str(&mut hasher, u);
    }
    hasher.update(b"how_to_obtain\0");
    feed_str(&mut hasher, how_to_obtain);
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Format provenance notes for a 1Password Secure Note `notesPlain` field.
fn format_provenance_notes(description: &str, used_in: &[String], how_to_obtain: &str) -> String {
    let mut parts = Vec::new();
    if !description.trim().is_empty() {
        parts.push(format!("Description: {}", description.trim()));
    }
    if !used_in.is_empty() {
        parts.push(format!("Used in: {}", used_in.join(", ")));
    }
    if !how_to_obtain.trim().is_empty() {
        parts.push(format!("How to obtain: {}", how_to_obtain.trim()));
    }
    parts.join("\n")
}

/// Build a 1Password Secure Note JSON payload suitable for stdin templates.
#[allow(clippy::too_many_arguments)]
pub fn build_op_secure_note_payload(
    title: &str,
    vault_name: &str,
    secret_fields: &BTreeMap<String, String>,
    plain_fields: &BTreeMap<String, String>,
    description: &str,
    used_in: &[String],
    how_to_obtain: &str,
    meta_sha256: &str,
) -> Value {
    let notes = format_provenance_notes(description, used_in, how_to_obtain);
    let mut fields = vec![
        json!({
            "id": "notesPlain",
            "type": "STRING",
            "purpose": "NOTES",
            "label": "notesPlain",
            "value": notes
        }),
        json!({
            "id": "meta_sha256",
            "label": "meta_sha256",
            "type": "STRING",
            "value": meta_sha256
        }),
    ];
    for (k, v) in secret_fields {
        let upper = k.to_ascii_uppercase();
        fields.push(json!({
            "id": upper,
            "label": upper,
            "type": "CONCEALED",
            "value": v
        }));
    }
    for (k, v) in plain_fields {
        let upper = k.to_ascii_uppercase();
        fields.push(json!({
            "id": upper,
            "label": upper,
            "type": "STRING",
            "value": v
        }));
    }
    json!({
        "title": title,
        "category": "SECURE_NOTE",
        "tags": ["managed/fleet", format!("deadbolt/{vault_name}")],
        "fields": fields
    })
}

fn deadbolt_get_field(db: &Path, vault: &str, item_id: &str, field: &str) -> Result<String> {
    let (rc, out, _) = run_cmd(
        db,
        &[
            "-v".to_string(),
            vault.to_string(),
            "get".to_string(),
            item_id.to_string(),
            "-f".to_string(),
            field.to_string(),
        ],
        None,
        &[],
        None,
    );
    if rc != 0 {
        bail!("deadbolt get failed for {vault}/{item_id}/{field} (rc={rc})");
    }
    Ok(out.trim_end_matches(['\r', '\n']).to_string())
}

fn resolve_deadbolt_token_ref(db: &Path, token_ref: &str) -> Result<String> {
    let (rv, ri, rf) = parse_deadbolt_ref(token_ref)
        .ok_or_else(|| anyhow!("Invalid tokenRef '{token_ref}' (expected deadbolt://<vault>/<item>/<field>)"))?;
    let (ls_rc, ls_out, _) = run_cmd(
        db,
        &["-v".to_string(), rv.to_string(), "ls".to_string()],
        None,
        &[],
        None,
    );
    if ls_rc != 0 {
        bail!(
            "Failed to list Deadbolt vault '{rv}' for backup token (rc={ls_rc}).\nNext: fleet secrets push {rv} {ri}"
        );
    }
    let label_to_id = parse_deadbolt_ls(&ls_out);
    let Some(item_id) = label_to_id.get(ri) else {
        bail!(
            "Backup token item '{rv}/{ri}' not found in Deadbolt.\nNext: fleet secrets push {rv} {ri}"
        );
    };
    let val = deadbolt_get_field(db, rv, item_id, rf).map_err(|_| {
        anyhow!(
            "Backup token field '{rv}/{ri}/{rf}' missing in Deadbolt.\nNext: fleet secrets push {rv} {ri}"
        )
    })?;
    if val.is_empty() {
        bail!(
            "Backup token field '{rv}/{ri}/{rf}' is empty in Deadbolt.\nNext: fleet secrets push {rv} {ri}"
        );
    }
    Ok(val)
}

fn extract_op_field_value(item_obj: &Value, field_name: &str) -> Option<String> {
    let fields = item_obj.get("fields")?.as_array()?;
    for f in fields {
        let id = f.get("id").and_then(Value::as_str).unwrap_or("");
        let label = f.get("label").and_then(Value::as_str).unwrap_or("");
        if id == field_name || label == field_name {
            return f.get("value").and_then(Value::as_str).map(ToString::to_string);
        }
    }
    None
}

fn op_list_titles_to_ids(op_exe: &Path, op_vault: &str, token: &str) -> Result<BTreeMap<String, String>> {
    let env = [("OP_SERVICE_ACCOUNT_TOKEN", token)];
    let (rc, out, _) = run_cmd(
        op_exe,
        &[
            "item".to_string(),
            "list".to_string(),
            "--vault".to_string(),
            op_vault.to_string(),
            "--format".to_string(),
            "json".to_string(),
        ],
        None,
        &env,
        None,
    );
    if rc != 0 {
        bail!("op item list failed for vault '{op_vault}' (rc={rc})");
    }
    let listed: Value = serde_json::from_str(&out)
        .with_context(|| format!("parse op item list JSON for vault '{op_vault}'"))?;
    let mut map = BTreeMap::new();
    if let Some(arr) = listed.as_array() {
        for it in arr {
            if let (Some(id), Some(title)) = (
                it.get("id").and_then(Value::as_str),
                it.get("title").and_then(Value::as_str),
            ) {
                map.insert(title.to_string(), id.to_string());
            }
        }
    }
    Ok(map)
}

fn op_get_meta_sha256(op_exe: &Path, op_vault: &str, item_id: &str, token: &str) -> Result<Option<String>> {
    let env = [("OP_SERVICE_ACCOUNT_TOKEN", token)];
    let (rc, out, _) = run_cmd(
        op_exe,
        &[
            "item".to_string(),
            "get".to_string(),
            item_id.to_string(),
            "--vault".to_string(),
            op_vault.to_string(),
            "--format".to_string(),
            "json".to_string(),
        ],
        None,
        &env,
        None,
    );
    if rc != 0 {
        bail!("op item get failed for item '{item_id}' in vault '{op_vault}' (rc={rc})");
    }
    let obj: Value = serde_json::from_str(&out)
        .with_context(|| format!("parse op item get JSON for '{item_id}'"))?;
    Ok(extract_op_field_value(&obj, "meta_sha256"))
}

fn op_upsert_secure_note(
    op_exe: &Path,
    op_vault: &str,
    existing_id: Option<&str>,
    payload: &Value,
    token: &str,
) -> Result<()> {
    let payload_json = serde_json::to_string(payload)?;
    let env = [("OP_SERVICE_ACCOUNT_TOKEN", token)];
    let args = match existing_id {
        Some(id) => vec![
            "item".to_string(),
            "edit".to_string(),
            id.to_string(),
            "--vault".to_string(),
            op_vault.to_string(),
        ],
        None => vec![
            "item".to_string(),
            "create".to_string(),
            "--vault".to_string(),
            op_vault.to_string(),
            "-".to_string(),
        ],
    };
    let (rc, _, _) = run_cmd(op_exe, &args, None, &env, Some(&payload_json));
    if rc != 0 {
        let verb = if existing_id.is_some() { "edit" } else { "create" };
        bail!("op item {verb} failed in vault '{op_vault}' (rc={rc})");
    }
    Ok(())
}

/// Execute `fleet secrets backup [--dry-run] [--vault <v>] [--item <i>] [--force]`.
pub fn run_backup(
    agents_dir: &Path,
    dry_run: bool,
    vault_filter: Option<&str>,
    item_filter: Option<&str>,
    force: bool,
    state_path: Option<&Path>,
) -> Result<BackupReport> {
    let scfg = SecretsConfig::load(agents_dir.join("secrets.json"))
        .with_context(|| format!("load {}/secrets.json", agents_dir.display()))?;
    let db = deadbolt_exe()?;
    let op_exe = find_in_path("op").ok_or_else(|| anyhow!("op CLI not found in PATH"))?;

    let backup_vaults: Vec<(&String, &fleet_core::VaultBackupConfig)> = scfg
        .vaults
        .iter()
        .filter_map(|(name, v)| {
            if let Some(vf) = vault_filter.filter(|s| !s.is_empty())
                && name != vf
            {
                return None;
            }
            v.backup.as_ref().map(|b| (name, b))
        })
        .collect();

    if backup_vaults.is_empty() {
        if let Some(vf) = vault_filter.filter(|s| !s.is_empty()) {
            bail!("Vault '{vf}' has no backup config in secrets.json");
        }
        bail!("No vaults in secrets.json have a 'backup' section configured");
    }

    let state_file = state_path
        .map(Path::to_path_buf)
        .unwrap_or_else(default_backup_state_path);
    let mut persisted = load_backup_state(&state_file)?.unwrap_or_default();
    let now_rfc3339 = Utc::now().to_rfc3339();
    let mut report = BackupReport {
        dry_run,
        ok: true,
        backed_up: 0,
        unchanged: 0,
        skipped: 0,
        errors: 0,
        items: Vec::new(),
    };
    let mut vaults_checked = 0usize;

    for (vname, backup_cfg) in backup_vaults {
        let token = resolve_deadbolt_token_ref(&db, &backup_cfg.token_ref)?;
        let title_to_id = op_list_titles_to_ids(&op_exe, &backup_cfg.op_vault, &token)?;
        vaults_checked += 1;

        let (ls_rc, ls_out, _) = run_cmd(
            &db,
            &["-v".to_string(), vname.clone(), "ls".to_string()],
            None,
            &[],
            None,
        );
        if ls_rc != 0 {
            bail!("deadbolt ls failed for vault '{vname}' (rc={ls_rc})");
        }
        let db_label_to_id = parse_deadbolt_ls(&ls_out);

        let mut vault_backed_up = 0usize;
        let mut vault_unchanged = 0usize;

        let target_items: Vec<&String> = scfg
            .item_order
            .iter()
            .filter(|iname| {
                let Some(imeta) = scfg.items.get(*iname) else {
                    return false;
                };
                if &imeta.vault != vname {
                    return false;
                }
                if let Some(itf) = item_filter.filter(|s| !s.is_empty())
                    && iname.as_str() != itf
                {
                    return false;
                }
                true
            })
            .collect();

        for iname in target_items {
            let Some(imeta) = scfg.items.get(iname) else {
                continue;
            };
            let Some(db_item_id) = db_label_to_id.get(iname) else {
                report.skipped += 1;
                report.items.push(BackupItemResult {
                    vault: vname.clone(),
                    op_vault: backup_cfg.op_vault.clone(),
                    item: iname.clone(),
                    action: "skipped".to_string(),
                    reason: Some("missing in deadbolt".to_string()),
                });
                continue;
            };

            let (sh_rc, sh_out, _) = run_cmd(
                &db,
                &[
                    "-v".to_string(),
                    vname.clone(),
                    "show".to_string(),
                    db_item_id.clone(),
                ],
                None,
                &[],
                None,
            );
            if sh_rc != 0 {
                report.errors += 1;
                report.ok = false;
                report.items.push(BackupItemResult {
                    vault: vname.clone(),
                    op_vault: backup_cfg.op_vault.clone(),
                    item: iname.clone(),
                    action: "error".to_string(),
                    reason: Some(format!("deadbolt show failed (rc={sh_rc})")),
                });
                continue;
            }

            let raw_fields: Vec<String> = parse_deadbolt_show_fields(&sh_out)
                .into_iter()
                .filter(|f| {
                    !matches!(
                        f.as_str(),
                        "meta_description" | "meta_used_in" | "meta_how_to_obtain" | "meta_sha256"
                    )
                })
                .collect();

            if raw_fields.is_empty() && imeta.plain.is_empty() {
                report.skipped += 1;
                report.items.push(BackupItemResult {
                    vault: vname.clone(),
                    op_vault: backup_cfg.op_vault.clone(),
                    item: iname.clone(),
                    action: "skipped".to_string(),
                    reason: Some("empty".to_string()),
                });
                continue;
            }

            let mut secret_fields = BTreeMap::new();
            let mut plain_fields: BTreeMap<String, String> = imeta
                .plain
                .iter()
                .map(|(k, v)| (k.to_ascii_uppercase(), v.clone()))
                .collect();
            let mut read_err = None;
            for f in &raw_fields {
                match deadbolt_get_field(&db, vname, db_item_id, f) {
                    Ok(val) => {
                        let upper = f.to_ascii_uppercase();
                        if imeta
                            .plain
                            .keys()
                            .any(|pk| pk.eq_ignore_ascii_case(f))
                        {
                            plain_fields.insert(upper, val);
                        } else {
                            secret_fields.insert(upper, val);
                        }
                    }
                    Err(e) => {
                        read_err = Some(e.to_string());
                        break;
                    }
                }
            }
            if let Some(reason) = read_err {
                report.errors += 1;
                report.ok = false;
                report.items.push(BackupItemResult {
                    vault: vname.clone(),
                    op_vault: backup_cfg.op_vault.clone(),
                    item: iname.clone(),
                    action: "error".to_string(),
                    reason: Some(reason),
                });
                continue;
            }

            let digest = compute_backup_digest(
                &secret_fields,
                &plain_fields,
                &imeta.description,
                &imeta.used_in,
                &imeta.how_to_obtain,
            );

            let existing_id = title_to_id.get(iname).map(String::as_str);
            if let Some(eid) = existing_id
                && !force
            {
                match op_get_meta_sha256(&op_exe, &backup_cfg.op_vault, eid, &token) {
                    Ok(Some(remote_digest)) if remote_digest == digest => {
                        report.unchanged += 1;
                        vault_unchanged += 1;
                        report.items.push(BackupItemResult {
                            vault: vname.clone(),
                            op_vault: backup_cfg.op_vault.clone(),
                            item: iname.clone(),
                            action: "unchanged".to_string(),
                            reason: None,
                        });
                        continue;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        report.errors += 1;
                        report.ok = false;
                        report.items.push(BackupItemResult {
                            vault: vname.clone(),
                            op_vault: backup_cfg.op_vault.clone(),
                            item: iname.clone(),
                            action: "error".to_string(),
                            reason: Some(err.to_string()),
                        });
                        continue;
                    }
                }
            }

            if dry_run {
                let action = if existing_id.is_some() {
                    "would-update"
                } else {
                    "would-create"
                };
                report.backed_up += 1;
                vault_backed_up += 1;
                report.items.push(BackupItemResult {
                    vault: vname.clone(),
                    op_vault: backup_cfg.op_vault.clone(),
                    item: iname.clone(),
                    action: action.to_string(),
                    reason: None,
                });
                continue;
            }

            let payload = build_op_secure_note_payload(
                iname,
                vname,
                &secret_fields,
                &plain_fields,
                &imeta.description,
                &imeta.used_in,
                &imeta.how_to_obtain,
                &digest,
            );
            match op_upsert_secure_note(&op_exe, &backup_cfg.op_vault, existing_id, &payload, &token) {
                Ok(()) => {
                    let action = if existing_id.is_some() {
                        "updated"
                    } else {
                        "created"
                    };
                    report.backed_up += 1;
                    vault_backed_up += 1;
                    report.items.push(BackupItemResult {
                        vault: vname.clone(),
                        op_vault: backup_cfg.op_vault.clone(),
                        item: iname.clone(),
                        action: action.to_string(),
                        reason: None,
                    });
                }
                Err(err) => {
                    report.errors += 1;
                    report.ok = false;
                    report.items.push(BackupItemResult {
                        vault: vname.clone(),
                        op_vault: backup_cfg.op_vault.clone(),
                        item: iname.clone(),
                        action: "error".to_string(),
                        reason: Some(err.to_string()),
                    });
                }
            }
        }

        if !dry_run {
            persisted.vaults.insert(
                vname.clone(),
                VaultBackupState {
                    last_backup_at: now_rfc3339.clone(),
                    backed_up: vault_backed_up,
                    unchanged: vault_unchanged,
                },
            );
        }
    }

    if !dry_run && vaults_checked > 0 {
        if item_filter.is_none_or(|s| s.is_empty()) {
            persisted.last_backup_at = now_rfc3339;
        }
        let _ = save_backup_state(&state_file, &persisted);
    }

    Ok(report)
}

/// Execute `fleet secrets push <vault> <item> [--file <path>] [--no-backup]`.
pub fn run_push(
    agents_dir: &Path,
    vault: &str,
    item: &str,
    file_path: Option<&str>,
    no_backup: bool,
) -> Result<bool> {
    let scfg = SecretsConfig::load(agents_dir.join("secrets.json"))
        .with_context(|| format!("load {}/secrets.json", agents_dir.display()))?;
    let Some(vault_cfg) = scfg.vaults.get(vault) else {
        let names: Vec<&str> = scfg.vaults.keys().map(String::as_str).collect();
        bail!("Unknown vault '{vault}'. Valid: {}", names.join(", "));
    };
    if !is_valid_secret_item(item) {
        bail!("Invalid item name '{item}' (expected [project]__[sub] or [project])");
    }

    let raw = if let Some(fp) = file_path.filter(|s| !s.is_empty()) {
        fs::read_to_string(expand_path(fp))
            .with_context(|| format!("read {fp}"))?
    } else {
        let mut buf = String::new();
        io::stdin().read_to_string(&mut buf)?;
        buf
    };

    let kv = parse_kv_text(&raw)?;
    if kv.is_empty() {
        bail!("No KEY=VALUE entries found");
    }
    let count = upsert_deadbolt_note(vault, item, &kv, &BTreeMap::new(), &[])?;
    println!("[ok]   pushed {count} field(s) to {vault}/{item}");

    if !no_backup && vault_cfg.backup.is_some() {
        if find_in_path("op").is_none() {
            println!("backup: skipped (op not installed)");
        } else {
            match run_backup(agents_dir, false, Some(vault), Some(item), false, None) {
                Ok(rep) if rep.ok && rep.backed_up > 0 => {
                    println!("backup: synced {vault}/{item}");
                }
                Ok(rep) if rep.ok && rep.unchanged > 0 => {
                    println!("backup: unchanged {vault}/{item}");
                }
                Ok(rep) if rep.skipped > 0 => {
                    let reason = rep
                        .items
                        .first()
                        .and_then(|it| it.reason.as_deref())
                        .unwrap_or("skipped");
                    println!("backup: skipped ({reason})");
                }
                Ok(rep) => {
                    let reason = rep
                        .items
                        .first()
                        .and_then(|it| it.reason.as_deref())
                        .unwrap_or("backup error");
                    println!("backup: skipped ({reason})");
                }
                Err(err) => {
                    let first_line = err.to_string().lines().next().unwrap_or("unavailable").to_string();
                    println!("backup: skipped ({first_line})");
                }
            }
        }
    }

    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_kv_text_handles_exports_comments_quotes() {
        let input = r#"
# comment
export FOO_BAR="baz"
SIMPLE='qux'
PLAIN=hello
"#;
        let parsed = parse_kv_text(input).unwrap();
        assert_eq!(parsed.get("foo_bar").map(String::as_str), Some("baz"));
        assert_eq!(parsed.get("simple").map(String::as_str), Some("qux"));
        assert_eq!(parsed.get("plain").map(String::as_str), Some("hello"));
    }

    #[test]
    fn parse_kv_text_rejects_invalid_key() {
        assert!(parse_kv_text("123_BAD=value\n").is_err());
    }

    #[test]
    fn parse_deadbolt_ls_and_show_fields_mask_only() {
        let ls = "abcd1234\tmy-app\tdefault\nefgh5678  other-app\n";
        let m = parse_deadbolt_ls(ls);
        assert_eq!(m.get("my-app").map(String::as_str), Some("abcd1234"));
        assert_eq!(m.get("other-app").map(String::as_str), Some("efgh5678"));

        let show = "id: abcd1234\ntitle: my-app\napi_key: ••••••••\ndb_url  ••••••••\n";
        let f = parse_deadbolt_show_fields(show);
        assert_eq!(f, vec!["api_key", "db_url"]);
    }

    #[test]
    fn validate_secrets_checks_backup_config() {
        let dir = std::env::temp_dir().join(format!(
            "fleet-cli-backup-val-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let fleet_path = dir.join("fleet.json");
        fs::write(
            &fleet_path,
            serde_json::to_string(&json!({
                "hosts": {
                    "host-a": { "role": "cockpit", "workDir": "/tmp/work" }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let cfg = FleetConfig::load(&fleet_path).unwrap();

        let valid_path = dir.join("valid.json");
        fs::write(
            &valid_path,
            serde_json::to_string(&json!({
                "vaults": {
                    "control": {
                        "vaultId": "a".repeat(64),
                        "hosts": ["host-a"],
                        "description": "Control"
                    },
                    "org-a": {
                        "vaultId": "b".repeat(64),
                        "hosts": ["host-a"],
                        "description": "Org A",
                        "backup": {
                            "opVault": "backup-org-a",
                            "tokenRef": "deadbolt://control/op-backup/org_a_token"
                        }
                    }
                },
                "items": {
                    "op-backup": {
                        "vault": "control",
                        "mode": "deadbolt",
                        "description": "Backup tokens",
                        "usedIn": ["fleet"],
                        "howToObtain": "1Password service account",
                        "opSource": { "type": "manual" },
                        "keys": ["ORG_A_TOKEN"]
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let valid_scfg = SecretsConfig::load(&valid_path).unwrap();
        assert!(validate_secrets(&valid_scfg, &cfg).is_empty());

        let invalid_path = dir.join("invalid.json");
        fs::write(
            &invalid_path,
            serde_json::to_string(&json!({
                "vaults": {
                    "org-a": {
                        "vaultId": "b".repeat(64),
                        "hosts": ["host-a"],
                        "description": "Org A",
                        "backup": {
                            "opVault": "  ",
                            "tokenRef": "op://control/op-backup/token"
                        }
                    }
                },
                "items": {}
            }))
            .unwrap(),
        )
        .unwrap();
        let invalid_scfg = SecretsConfig::load(&invalid_path).unwrap();
        let errs = validate_secrets(&invalid_scfg, &cfg);
        assert!(errs.iter().any(|e| e.contains("backup.opVault: must be non-empty")));
        assert!(errs.iter().any(|e| e.contains("backup.tokenRef: must start with 'deadbolt://'")));

        let bad_ref_path = dir.join("bad_ref.json");
        fs::write(
            &bad_ref_path,
            serde_json::to_string(&json!({
                "vaults": {
                    "org-a": {
                        "vaultId": "b".repeat(64),
                        "hosts": ["host-a"],
                        "description": "Org A",
                        "backup": {
                            "opVault": "backup-org-a",
                            "tokenRef": "deadbolt://missing/op-backup/token"
                        }
                    }
                },
                "items": {}
            }))
            .unwrap(),
        )
        .unwrap();
        let bad_ref_scfg = SecretsConfig::load(&bad_ref_path).unwrap();
        let errs = validate_secrets(&bad_ref_scfg, &cfg);
        assert!(errs.iter().any(|e| e.contains("unknown vault 'missing'")));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compute_backup_digest_is_deterministic_and_sensitive() {
        let mut s1 = BTreeMap::new();
        s1.insert("api_key".to_string(), "v1".to_string());
        s1.insert("db_url".to_string(), "v2".to_string());

        let mut s2 = BTreeMap::new();
        s2.insert("db_url".to_string(), "v2".to_string());
        s2.insert("api_key".to_string(), "v1".to_string());

        let plain = BTreeMap::from([("NODE_ENV".to_string(), "production".to_string())]);
        let used = vec!["app__api".to_string()];

        let d1 = compute_backup_digest(&s1, &plain, "desc", &used, "admin");
        let d2 = compute_backup_digest(&s2, &plain, "desc", &used, "admin");
        assert_eq!(d1.len(), 64);
        assert_eq!(d1, d2);

        let mut s_val_changed = s1.clone();
        s_val_changed.insert("api_key".to_string(), "v1-new".to_string());
        assert_ne!(d1, compute_backup_digest(&s_val_changed, &plain, "desc", &used, "admin"));

        assert_ne!(d1, compute_backup_digest(&s1, &plain, "desc2", &used, "admin"));
        assert_ne!(
            d1,
            compute_backup_digest(&s1, &plain, "desc", &["other".to_string()], "admin")
        );
        assert_ne!(d1, compute_backup_digest(&s1, &plain, "desc", &used, "rotate"));
    }

    #[test]
    fn build_op_secure_note_payload_structure() {
        let secrets = BTreeMap::from([("api_key".to_string(), "super-secret".to_string())]);
        let plain = BTreeMap::from([("APP_ENV".to_string(), "prod".to_string())]);
        let used = vec!["app__api".to_string(), "app__worker".to_string()];
        let payload = build_op_secure_note_payload(
            "app__api",
            "org-a",
            &secrets,
            &plain,
            "API service credentials",
            &used,
            "Team dashboard",
            "deadbeef",
        );

        assert_eq!(payload["title"], "app__api");
        assert_eq!(payload["category"], "SECURE_NOTE");
        assert_eq!(payload["tags"], json!(["managed/fleet", "deadbolt/org-a"]));

        let fields = payload["fields"].as_array().unwrap();
        let find = |id: &str| fields.iter().find(|f| f["id"] == id).unwrap();

        let notes = find("notesPlain");
        assert_eq!(notes["type"], "STRING");
        assert_eq!(notes["purpose"], "NOTES");
        let notes_val = notes["value"].as_str().unwrap();
        assert!(notes_val.contains("Description: API service credentials"));
        assert!(notes_val.contains("Used in: app__api, app__worker"));
        assert!(notes_val.contains("How to obtain: Team dashboard"));

        let sha = find("meta_sha256");
        assert_eq!(sha["type"], "STRING");
        assert_eq!(sha["value"], "deadbeef");

        let api = find("API_KEY");
        assert_eq!(api["type"], "CONCEALED");
        assert_eq!(api["label"], "API_KEY");
        assert_eq!(api["value"], "super-secret");

        let env = find("APP_ENV");
        assert_eq!(env["type"], "STRING");
        assert_eq!(env["label"], "APP_ENV");
        assert_eq!(env["value"], "prod");
    }
}
