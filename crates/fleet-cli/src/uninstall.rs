use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

use anyhow::{Context, Result, bail};
use fleet_core::{FleetConfig, ToolUninstall, matches_host_scope};
use fleet_reconcile::{SSH_DEFAULT_OPTS, shell_quote};
use serde::Serialize;

use crate::upgrade::normalize_os_tag;

const UNINSTALL_SCRIPT: &str = r#"
set -u
export PATH="$HOME/.local/bin:$HOME/.opencode/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:$HOME/.bun/bin:$HOME/.npm-global/bin:$PATH"
OS="$(uname -s)"
ARCH="$(uname -m)"
case "$OS" in
  Darwin|darwin|macOS|macos) OS_TAG="darwin" ;;
  Linux|linux) OS_TAG="linux" ;;
  *) OS_TAG="$(echo "$OS" | tr '[:upper:]' '[:lower:]')" ;;
esac
case "$ARCH" in
  arm64|aarch64) ARCH_TAG="arm64" ;;
  x86_64|amd64) ARCH_TAG="x64" ;;
  *) ARCH_TAG="$(echo "$ARCH" | tr '[:upper:]' '[:lower:]')" ;;
esac
TOOLS="$1"
DRY="$2"
DECL_JSON="${3-}"
[ -n "$DECL_JSON" ] || DECL_JSON='{}'
PURGE="${4:-0}"

resolve_uninstall_cmd() {
  python3 - "$DECL_JSON" "$1" "$OS_TAG" "$ARCH_TAG" <<'PY'
import json, sys
decl = json.loads(sys.argv[1])
tool, os_tag, arch_tag = sys.argv[2], sys.argv[3], sys.argv[4]
spec = decl.get(tool)
if not spec:
    sys.exit(2)
by_os = spec.get("byOs") or {}
tmpl = None
for k, v in by_os.items():
    norm = "darwin" if k.strip().lower() == "macos" else k.strip().lower()
    if norm == os_tag and v:
        tmpl = v
        break
if tmpl is None and spec.get("command"):
    tmpl = spec["command"]
if not tmpl:
    sys.exit(3)
out = tmpl.replace("{{os}}", os_tag).replace("{{arch}}", arch_tag)
sys.stdout.write(out)
PY
}

list_purge_files() {
  python3 - "$DECL_JSON" "$1" <<'PY'
import json, os, sys
decl = json.loads(sys.argv[1])
tool = sys.argv[2]
spec = decl.get(tool) or {}
home = os.environ.get("HOME", "")
for raw in spec.get("files") or []:
    if raw == "~":
        path = home
    elif raw.startswith("~/") and home:
        path = os.path.join(home, raw[2:])
    else:
        path = raw
    print(path)
PY
}

run_step() {
  local label="$1"
  shift
  if [ "$DRY" = "1" ]; then
    echo "  [dry-run] $label: $*"
    return 0
  fi
  echo "  -> $label"
  if ! "$@" 2>&1 | sed 's/^/     /'; then
    echo "  [!] $label failed"
    return 1
  fi
}

rc=0
for tool in $TOOLS; do
  if uninst_cmd="$(resolve_uninstall_cmd "$tool")"; then
    if [ "$DRY" = "1" ]; then
      echo "  [dry-run] $tool: $uninst_cmd"
    else
      run_step "$tool" bash -c "$uninst_cmd" || rc=1
    fi
  else
    uninst_rc=$?
    if [ "$uninst_rc" -eq 3 ]; then
      echo "  - $tool: no uninstall command for ${OS_TAG} (skip)"
    else
      echo "  [!] $tool: unknown tool"
      rc=1
    fi
  fi

  if [ "$PURGE" = "1" ]; then
    while IFS= read -r target_path; do
      [ -n "$target_path" ] || continue
      if [ "$DRY" = "1" ]; then
        echo "  [dry-run] $tool purge: rm -f $target_path"
      else
        run_step "$tool purge ($target_path)" rm -f "$target_path" || rc=1
      fi
    done < <(list_purge_files "$tool")
  fi
done
exit $rc
"#;

/// Select the command template for a declarative tool uninstall.
///
/// Precedence: `byOs[os_tag]` > `command`.
pub fn resolve_uninstall_command<'a>(uninstall: &'a ToolUninstall, os_tag: &str) -> Option<&'a str> {
    let norm_os = normalize_os_tag(os_tag);
    for (k, v) in &uninstall.by_os {
        if normalize_os_tag(k) == norm_os && !v.trim().is_empty() {
            return Some(v.as_str());
        }
    }
    uninstall
        .command
        .as_deref()
        .filter(|s| !s.trim().is_empty())
}

/// Expand `{{os}}` and `{{arch}}` placeholders in an uninstall command template.
pub fn expand_uninstall_template(template: &str, os_tag: &str, arch_tag: &str) -> String {
    template
        .replace("{{os}}", os_tag)
        .replace("{{arch}}", arch_tag)
}

#[derive(Serialize)]
struct DeclarativeUninstallSpec {
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    #[serde(rename = "byOs", skip_serializing_if = "BTreeMap::is_empty")]
    by_os: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    files: Vec<String>,
}

fn build_uninstall_specs(
    cfg: &FleetConfig,
    tools: &[String],
    host_name: &str,
) -> BTreeMap<String, DeclarativeUninstallSpec> {
    let mut specs = BTreeMap::new();
    for tool in tools {
        let Some(tool_cfg) = cfg.tools.get(tool) else {
            continue;
        };
        let Some(uninstall) = tool_cfg.uninstall.as_ref().filter(|u| u.has_command()) else {
            continue;
        };
        let files: Vec<String> = tool_cfg
            .files
            .iter()
            .filter(|f| match f.hosts.as_ref() {
                None | Some(serde_json::Value::Null) => true,
                Some(scope) => matches_host_scope(Some(scope), host_name),
            })
            .map(|f| f.target.clone())
            .collect();
        specs.insert(
            tool.clone(),
            DeclarativeUninstallSpec {
                command: uninstall.command.clone(),
                by_os: uninstall.by_os.clone(),
                files,
            },
        );
    }
    specs
}

/// Filter `tools` for a specific host based on `tools.<name>.hosts`.
fn filter_tools_for_host(
    cfg: &FleetConfig,
    tools: &[String],
    host_name: &str,
) -> (Vec<String>, Vec<String>) {
    let mut active = Vec::new();
    let mut skipped = Vec::new();
    for tool in tools {
        if let Some(tool_cfg) = cfg.tools.get(tool)
            && matches_host_scope(Some(&tool_cfg.hosts), host_name)
        {
            active.push(tool.clone());
        } else {
            skipped.push(tool.clone());
        }
    }
    (active, skipped)
}

/// Parse and validate tools to uninstall from positional args and/or `--only`.
///
/// Requires at least one tool (never uninstalls everything implicitly) and validates
/// every name against `cfg.uninstall_tools()`.
pub fn parse_uninstall_tools(
    cfg: &FleetConfig,
    positional: &[String],
    only: &str,
) -> Result<Vec<String>> {
    let valid = cfg.uninstall_tools();
    let mut requested = Vec::new();
    let mut seen = BTreeSet::new();

    for raw in positional.iter().map(String::as_str).chain(only.split(',')) {
        for part in raw.split(',') {
            let t = part.trim();
            if !t.is_empty() && seen.insert(t.to_string()) {
                requested.push(t.to_string());
            }
        }
    }

    if requested.is_empty() {
        let valid_msg = if valid.is_empty() {
            "(none configured)".to_string()
        } else {
            valid.join(", ")
        };
        bail!(
            "At least one tool must be specified (e.g. fleet uninstall <tool> or --only <tool>). Valid: {valid_msg}\nNext: fleet guide upgrade"
        );
    }

    let invalid: Vec<String> = requested
        .iter()
        .filter(|t| !valid.iter().any(|v| v == *t))
        .cloned()
        .collect();

    if !invalid.is_empty() {
        let valid_msg = if valid.is_empty() {
            "(none configured)".to_string()
        } else {
            valid.join(", ")
        };
        bail!(
            "Unknown or non-uninstallable tool(s): {}. Valid: {valid_msg}\nNext: fleet guide upgrade",
            invalid.join(", ")
        );
    }

    Ok(requested)
}

fn run_uninstall_on_host(
    ssh_host: Option<&str>,
    tools_arg: &str,
    dry_arg: &str,
    decl_json: &str,
    purge_arg: &str,
) -> (i32, String) {
    let mut cmd = if let Some(target) = ssh_host {
        let mut c = Command::new("ssh");
        c.args(SSH_DEFAULT_OPTS);
        c.arg(target);
        c.arg(format!(
            "bash -s -- {} {} {} {}",
            shell_quote(tools_arg),
            dry_arg,
            shell_quote(decl_json),
            purge_arg
        ));
        c
    } else {
        let mut c = Command::new("bash");
        c.args(["-s", "--", tools_arg, dry_arg, decl_json, purge_arg]);
        c
    };

    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => return (1, format!("spawn failed: {err}")),
    };

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(UNINSTALL_SCRIPT.as_bytes());
    }

    match child.wait_with_output() {
        Ok(out) => {
            let code = out.status.code().unwrap_or(1);
            let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
            let err = String::from_utf8_lossy(&out.stderr);
            if !err.trim().is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(err.trim_end());
            }
            (code, combined.trim_end().to_string())
        }
        Err(err) => (1, format!("wait failed: {err}")),
    }
}

/// Run `fleet uninstall` (alias `remove`) across selected hosts in parallel.
pub fn run_uninstall(
    cfg: &FleetConfig,
    agents_dir: &Path,
    host_filter: &str,
    positional: &[String],
    only: &str,
    dry_run: bool,
    purge: bool,
) -> Result<bool> {
    let tools = parse_uninstall_tools(cfg, positional, only)?;
    let dry_arg = if dry_run { "1" } else { "0" };
    let purge_arg = if purge { "1" } else { "0" };

    let selected = cfg
        .select_hosts(host_filter)
        .with_context(|| format!("select hosts for filter '{host_filter}'"))?;
    let local_name = cfg
        .resolve_local_host("", agents_dir)
        .map(|(name, _)| name)
        .unwrap_or_default();

    let results: Vec<(String, i32, String)> = thread::scope(|s| {
        let handles: Vec<_> = selected
            .iter()
            .map(|h| {
                let name = h.name.clone();
                let ssh_target = h
                    .ssh
                    .as_deref()
                    .filter(|s| !s.is_empty() && h.name != local_name);
                let (host_tools, skipped) = filter_tools_for_host(cfg, &tools, &name);
                let decl_specs = build_uninstall_specs(cfg, &host_tools, &name);
                let decl_json = serde_json::to_string(&decl_specs)
                    .unwrap_or_else(|_| "{}".to_string());
                let tools_arg = host_tools.join(" ");
                s.spawn(move || {
                    let mut prefix_lines = Vec::new();
                    for t in skipped {
                        prefix_lines.push(format!(
                            "  - {t}: skipped (host {name} not in tools.{t}.hosts)"
                        ));
                    }
                    if host_tools.is_empty() {
                        return (name, 0, prefix_lines.join("\n"));
                    }
                    let (code, output) = run_uninstall_on_host(
                        ssh_target,
                        &tools_arg,
                        dry_arg,
                        &decl_json,
                        purge_arg,
                    );
                    if prefix_lines.is_empty() {
                        (name, code, output)
                    } else if output.is_empty() {
                        (name, code, prefix_lines.join("\n"))
                    } else {
                        prefix_lines.push(output);
                        (name, code, prefix_lines.join("\n"))
                    }
                })
            })
            .collect();

        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| ("unknown".to_string(), 1, "thread panicked".to_string()))
            })
            .collect()
    });

    let mut all_ok = true;
    for (name, code, output) in results {
        let status = if code == 0 {
            "OK".to_string()
        } else {
            all_ok = false;
            format!("ERR({code})")
        };
        println!("=== {name} [{status}] ===");
        if !output.is_empty() {
            println!("{output}");
        }
    }

    Ok(all_ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn load_fixture_cfg() -> FleetConfig {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fleet-cli-uninstall-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let manifest = serde_json::json!({
            "tools": {
                "acme-cli": {
                    "hosts": ["host-a"],
                    "files": [
                        { "target": "~/.config/acme/config.toml", "format": "text" },
                        { "target": "~/.config/acme/linux-only.toml", "format": "text", "hosts": ["host-b"] }
                    ],
                    "uninstall": {
                        "command": "echo remove acme {{os}} {{arch}}",
                        "byOs": {
                            "darwin": "echo brew uninstall acme {{os}} {{arch}}"
                        }
                    }
                },
                "all-cli": {
                    "hosts": "all",
                    "files": [
                        { "target": "~/.config/all/cfg.json", "format": "json" }
                    ],
                    "uninstall": {
                        "command": "echo uninstall all-cli {{os}} {{arch}}"
                    }
                },
                "upgrade-only": {
                    "hosts": "all",
                    "upgrade": {
                        "command": "echo upgrade"
                    }
                }
            },
            "hosts": {
                "host-a": {
                    "ssh": null,
                    "role": "cockpit",
                    "workDir": "/tmp/work",
                    "harnesses": [],
                    "profiles": [],
                    "accounts": {}
                },
                "host-b": {
                    "ssh": "host-b",
                    "role": "worker",
                    "workDir": "/tmp/work",
                    "harnesses": [],
                    "profiles": [],
                    "accounts": {}
                }
            }
        });
        let fp = dir.join("fleet.json");
        fs::write(&fp, serde_json::to_string_pretty(&manifest).unwrap()).unwrap();
        let cfg = FleetConfig::load(&fp).unwrap();
        let _ = fs::remove_dir_all(&dir);
        cfg
    }

    #[test]
    fn parse_uninstall_requires_tool_and_validates() {
        let cfg = load_fixture_cfg();
        // Empty input must fail so we never uninstall everything by accident.
        assert!(parse_uninstall_tools(&cfg, &[], "").is_err());
        assert!(parse_uninstall_tools(&cfg, &[], "  ,  ").is_err());

        // Unknown and upgrade-only tools must fail.
        assert!(parse_uninstall_tools(&cfg, &["missing".into()], "").is_err());
        assert!(parse_uninstall_tools(&cfg, &["upgrade-only".into()], "").is_err());

        // Positional and --only work and deduplicate.
        assert_eq!(
            parse_uninstall_tools(&cfg, &["acme-cli".into()], "all-cli, acme-cli").unwrap(),
            vec!["acme-cli", "all-cli"]
        );
    }

    #[test]
    fn command_resolution_and_template_expansion() {
        let cfg = load_fixture_cfg();
        let uninst = cfg.tools["acme-cli"].uninstall.as_ref().unwrap();
        assert_eq!(
            resolve_uninstall_command(uninst, "darwin"),
            Some("echo brew uninstall acme {{os}} {{arch}}")
        );
        assert_eq!(
            resolve_uninstall_command(uninst, "linux"),
            Some("echo remove acme {{os}} {{arch}}")
        );
        assert_eq!(
            expand_uninstall_template("echo rm {{os}}-{{arch}}", "linux", "arm64"),
            "echo rm linux-arm64"
        );
    }

    #[test]
    fn host_scoping_dry_run_and_purge() {
        let cfg = load_fixture_cfg();
        let tools = vec!["acme-cli".to_string(), "all-cli".to_string()];

        let (a_active, a_skip) = filter_tools_for_host(&cfg, &tools, "host-a");
        assert_eq!(a_active, vec!["acme-cli", "all-cli"]);
        assert!(a_skip.is_empty());

        let (b_active, b_skip) = filter_tools_for_host(&cfg, &tools, "host-b");
        assert_eq!(b_active, vec!["all-cli"]);
        assert_eq!(b_skip, vec!["acme-cli"]);

        // host-a only gets its matching file (not host-b's linux-only.toml).
        let specs = build_uninstall_specs(&cfg, &["acme-cli".to_string()], "host-a");
        assert_eq!(specs["acme-cli"].files, vec!["~/.config/acme/config.toml"]);
        let decl_json = serde_json::to_string(&specs).unwrap();

        // --dry-run without --purge prints uninstall command only.
        let (code, output) = run_uninstall_on_host(None, "acme-cli", "1", &decl_json, "0");
        assert_eq!(code, 0, "unexpected dry-run failure ({code}): {output}");
        assert!(output.contains("[dry-run] acme-cli:"), "unexpected output: {output}");
        assert!(!output.contains("purge:"), "unexpected purge in non-purge run: {output}");

        // --dry-run with --purge also prints rm -f for managed files.
        let (p_code, p_output) = run_uninstall_on_host(None, "acme-cli", "1", &decl_json, "1");
        assert_eq!(p_code, 0, "unexpected purge dry-run failure ({p_code}): {p_output}");
        assert!(
            p_output.contains("[dry-run] acme-cli purge: rm -f "),
            "missing purge line: {p_output}"
        );
        assert!(
            p_output.contains(".config/acme/config.toml"),
            "missing purged target: {p_output}"
        );

        // Actual --purge removes a real temp file.
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_file = std::env::temp_dir().join(format!(
            "fleet-uninstall-purge-{}-{nonce}.tmp",
            std::process::id()
        ));
        fs::write(&tmp_file, "bye").unwrap();
        let purge_spec = serde_json::json!({
            "tmp-cli": {
                "command": "echo removed",
                "files": [tmp_file.to_string_lossy()]
            }
        });
        let (r_code, r_output) =
            run_uninstall_on_host(None, "tmp-cli", "0", &purge_spec.to_string(), "1");
        assert_eq!(r_code, 0, "unexpected purge failure ({r_code}): {r_output}");
        assert!(!tmp_file.exists(), "expected purge target to be deleted");
    }
}
