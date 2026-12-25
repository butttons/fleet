use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

use anyhow::{Context, Result, bail};
use fleet_core::{FleetConfig, ToolUpgrade, matches_host_scope};
use fleet_reconcile::{SSH_DEFAULT_OPTS, shell_quote};
use serde::Serialize;

/// Supported tools for `fleet upgrade`, in execution order (re-exported from `fleet-core`).
pub const UPGRADE_TOOL_ORDER: &[&str] = fleet_core::DEFAULT_UPGRADE_TOOLS;

const UPGRADE_SCRIPT: &str = r#"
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
PINS_JSON="$3"
DECL_JSON="${4-}"
[ -n "$DECL_JSON" ] || DECL_JSON='{}'
LATEST="${5:-0}"

pin_for() {
  python3 -c 'import json, sys; print(json.loads(sys.argv[1]).get(sys.argv[2], ""))' "$PINS_JSON" "$1"
}

resolve_decl_cmd() {
  python3 - "$DECL_JSON" "$1" "$OS_TAG" "$ARCH_TAG" "$LATEST" <<'PY'
import json, sys
decl = json.loads(sys.argv[1])
tool, os_tag, arch_tag, latest_flag = sys.argv[2], sys.argv[3], sys.argv[4], sys.argv[5] == "1"
spec = decl.get(tool)
if not spec:
    sys.exit(2)
pins = spec.get("pins") or {}
if latest_flag:
    ver = ""
else:
    ver = ""
    for k, v in pins.items():
        if k.lower() == os_tag and v:
            ver = v
            break
    if not ver:
        ver = pins.get("default") or ""
by_os = spec.get("byOs") or {}
tmpl = None
for k, v in by_os.items():
    norm = "darwin" if k.strip().lower() == "macos" else k.strip().lower()
    if norm == os_tag and v:
        tmpl = v
        break
if tmpl is None and (latest_flag or not ver) and spec.get("latestCommand"):
    tmpl = spec["latestCommand"]
if tmpl is None and spec.get("command"):
    tmpl = spec["command"]
if not tmpl:
    sys.exit(3)
ver_sub = "latest" if latest_flag else ver
out = tmpl.replace("{{version}}", ver_sub).replace("{{os}}", os_tag).replace("{{arch}}", arch_tag)
sys.stdout.write(out)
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

install_pi_pinned() {
  local ver="$1"
  local os_tag arch_tag url tmp
  case "$OS" in
    Linux) os_tag="linux" ;;
    Darwin) os_tag="darwin" ;;
    *) echo "unsupported OS: $OS"; return 1 ;;
  esac
  case "$ARCH" in
    x86_64|amd64) arch_tag="x64" ;;
    arm64|aarch64) arch_tag="arm64" ;;
    *) echo "unsupported arch: $ARCH"; return 1 ;;
  esac
  url="https://github.com/earendil-works/pi/releases/download/v${ver}/pi-${os_tag}-${arch_tag}.tar.gz"
  tmp=$(mktemp -d)
  curl -fsSL "$url" -o "$tmp/pi.tar.gz" || { rm -rf "$tmp"; return 1; }
  tar -xzf "$tmp/pi.tar.gz" -C "$tmp" || { rm -rf "$tmp"; return 1; }
  rm -rf "$HOME/.local/pi.new"
  if [ -d "$tmp/pi" ]; then
    mv "$tmp/pi" "$HOME/.local/pi.new"
  else
    mkdir -p "$HOME/.local/pi.new" && mv "$tmp"/* "$HOME/.local/pi.new/"
  fi
  rm -rf "$HOME/.local/pi.old"
  [ -d "$HOME/.local/pi" ] && mv "$HOME/.local/pi" "$HOME/.local/pi.old"
  mv "$HOME/.local/pi.new" "$HOME/.local/pi"
  mkdir -p "$HOME/.local/bin"
  ln -sfn "$HOME/.local/pi/pi" "$HOME/.local/bin/pi"
  rm -rf "$tmp" "$HOME/.local/pi.old"
  "$HOME/.local/bin/pi" --version
}

rc=0
for tool in $TOOLS; do
  ver="$(pin_for "$tool")"
  case "$tool" in
    pi)
      if [ -n "$ver" ]; then
        if [ "$DRY" = "1" ]; then
          echo "  [dry-run] pi pinned v${ver}: download pi-${OS}-${ARCH}.tar.gz -> ~/.local/pi"
        else
          echo "  -> pi pinned v${ver}"
          install_pi_pinned "$ver" 2>&1 | sed 's/^/     /' || rc=1
        fi
      elif command -v pi >/dev/null 2>&1; then
        run_step "pi update" pi update || rc=1
      else
        echo "  - pi: not installed (skip)"
      fi
      ;;
    agy)
      if command -v agy >/dev/null 2>&1; then
        run_step "agy update" agy update || rc=1
      else
        echo "  - agy: not installed (skip)"
      fi
      ;;
    claude)
      if command -v claude >/dev/null 2>&1; then
        if [ -n "$ver" ]; then
          run_step "claude install ${ver}" claude install "$ver" || rc=1
        else
          run_step "claude update" claude update || rc=1
        fi
      else
        echo "  - claude: not installed (skip)"
      fi
      ;;
    paseo)
      if [ "$OS" = "Darwin" ]; then
        echo "  - paseo: managed by Paseo.app on macOS (skip)"
      elif command -v npm >/dev/null 2>&1; then
        pkg="@getpaseo/cli@${ver:-latest}"
        if [ -L "$HOME/.local/bin/paseo" ] && readlink "$HOME/.local/bin/paseo" | grep -q "node_modules/@getpaseo/cli"; then
          run_step "paseo ($pkg)" npm install -g --prefix "$HOME/.local" "$pkg" || rc=1
        else
          run_step "paseo ($pkg)" npm install -g "$pkg" || rc=1
        fi
      else
        echo "  - paseo: npm not found (skip)"
      fi
      ;;
    rex)
      if [ "$OS" != "Linux" ]; then
        echo "  - rex: managed by Rex.app on macOS (skip)"
      elif command -v rex >/dev/null 2>&1 && command -v apt-get >/dev/null 2>&1; then
        pkg="rex"
        if [ -n "$ver" ]; then
          apt_ver="${ver/-snapshot./~alpha.}"
          pkg="rex=${apt_ver}*"
        fi
        if [ "$(id -u)" = "0" ]; then
          run_step "rex ($pkg)" bash -c "apt-get update -qq && apt-get install -y --allow-downgrades $pkg" || rc=1
        else
          run_step "rex ($pkg)" bash -c "sudo -n apt-get update -qq && sudo -n apt-get install -y --allow-downgrades $pkg" || rc=1
        fi
      else
        echo "  - rex: not installed (skip)"
      fi
      ;;
    opencode)
      if [ -n "$ver" ]; then
        run_step "opencode (v${ver})" bash -c "curl -fsSL https://opencode.ai/install | bash -s -- --no-modify-path --version ${ver}" || rc=1
      else
        run_step "opencode (latest)" bash -c "curl -fsSL https://opencode.ai/install | bash -s -- --no-modify-path" || rc=1
      fi
      if [ -x "$HOME/.opencode/bin/opencode" ]; then
        mkdir -p "$HOME/.local/bin"
        ln -sfn "$HOME/.opencode/bin/opencode" "$HOME/.local/bin/opencode"
      fi
      ;;
    deadbolt)
      run_step "deadbolt (dev)" bash -c "curl -fsSL https://deadbolt.pw/install | DEADBOLT_CHANNEL=dev sh" || rc=1
      ;;
    *)
      if decl_cmd="$(resolve_decl_cmd "$tool")"; then
        if [ "$DRY" = "1" ]; then
          echo "  [dry-run] $tool: $decl_cmd"
        else
          run_step "$tool" bash -c "$decl_cmd" || rc=1
        fi
      else
        decl_rc=$?
        if [ "$decl_rc" -eq 3 ]; then
          echo "  - $tool: no upgrade command for ${OS_TAG} (skip)"
        else
          echo "  [!] $tool: unknown tool"
          rc=1
        fi
      fi
      ;;
  esac
done
exit $rc
"#;

/// Normalize an OS identifier (`Darwin`, `macos`, `Linux`, ...) to `darwin`/`linux`/lowercased.
pub fn normalize_os_tag(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "darwin" | "macos" => "darwin".to_string(),
        "linux" => "linux".to_string(),
        other => other.to_string(),
    }
}

/// Normalize a CPU architecture (`arm64`, `aarch64`, `x86_64`, `amd64`) to `arm64`/`x64`/lowercased.
pub fn normalize_arch_tag(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "arm64" | "aarch64" => "arm64".to_string(),
        "x86_64" | "amd64" => "x64".to_string(),
        other => other.to_string(),
    }
}

/// Resolve the pinned version for a declarative tool on `os_tag` (empty when `latest` or unpinned).
///
/// Precedence: `versions.toolsByOs[os_tag][tool]` > `versions.toolchains[tool]` > `versions.tools[tool]`.
pub fn resolve_declarative_version(
    cfg: &FleetConfig,
    tool: &str,
    os_tag: &str,
    latest: bool,
) -> String {
    if latest {
        return String::new();
    }
    let norm_os = normalize_os_tag(os_tag);
    if !norm_os.is_empty() {
        for (os_key, os_map) in &cfg.versions.tools_by_os {
            if normalize_os_tag(os_key) == norm_os
                && let Some(ver) = os_map.get(tool)
                && !ver.is_empty()
            {
                return ver.clone();
            }
        }
    }
    if let Some(ver) = cfg.versions.toolchains.get(tool)
        && !ver.is_empty()
    {
        return ver.clone();
    }
    if let Some(ver) = cfg.versions.tools.get(tool)
        && !ver.is_empty()
    {
        return ver.clone();
    }
    String::new()
}

/// Select the command template for a declarative tool upgrade.
///
/// Precedence: `byOs[os_tag]` > `latestCommand` (when `latest` or no pin) > `command`.
pub fn resolve_upgrade_command<'a>(
    upgrade: &'a ToolUpgrade,
    os_tag: &str,
    latest: bool,
    has_pin: bool,
) -> Option<&'a str> {
    let norm_os = normalize_os_tag(os_tag);
    for (k, v) in &upgrade.by_os {
        if normalize_os_tag(k) == norm_os && !v.trim().is_empty() {
            return Some(v.as_str());
        }
    }
    if (latest || !has_pin)
        && let Some(cmd) = upgrade.latest_command.as_deref()
        && !cmd.trim().is_empty()
    {
        return Some(cmd);
    }
    upgrade
        .command
        .as_deref()
        .filter(|s| !s.trim().is_empty())
}

/// Expand `{{version}}`, `{{os}}`, and `{{arch}}` placeholders in an upgrade command template.
pub fn expand_upgrade_template(
    template: &str,
    version: &str,
    os_tag: &str,
    arch_tag: &str,
) -> String {
    template
        .replace("{{version}}", version)
        .replace("{{os}}", os_tag)
        .replace("{{arch}}", arch_tag)
}

#[derive(Serialize)]
struct DeclarativeUpgradeSpec {
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    #[serde(rename = "byOs", skip_serializing_if = "BTreeMap::is_empty")]
    by_os: BTreeMap<String, String>,
    #[serde(rename = "latestCommand", skip_serializing_if = "Option::is_none")]
    latest_command: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pins: BTreeMap<String, String>,
}

fn build_declarative_specs(
    cfg: &FleetConfig,
    tools: &[String],
) -> BTreeMap<String, DeclarativeUpgradeSpec> {
    let mut specs = BTreeMap::new();
    for tool in tools {
        if UPGRADE_TOOL_ORDER.contains(&tool.as_str()) {
            continue;
        }
        let Some(tool_cfg) = cfg.tools.get(tool) else {
            continue;
        };
        let Some(upgrade) = tool_cfg
            .upgrade
            .as_ref()
            .filter(|u| u.has_command())
        else {
            continue;
        };
        let mut pins = BTreeMap::new();
        let default_pin = resolve_declarative_version(cfg, tool, "", false);
        if !default_pin.is_empty() {
            pins.insert("default".to_string(), default_pin);
        }
        for (os_key, os_map) in &cfg.versions.tools_by_os {
            if let Some(ver) = os_map.get(tool)
                && !ver.is_empty()
            {
                pins.insert(normalize_os_tag(os_key), ver.clone());
            }
        }
        specs.insert(
            tool.clone(),
            DeclarativeUpgradeSpec {
                command: upgrade.command.clone(),
                by_os: upgrade.by_os.clone(),
                latest_command: upgrade.latest_command.clone(),
                pins,
            },
        );
    }
    specs
}

/// Filter `tools` for a specific host, returning `(tools_for_host, skipped_tools)`.
fn filter_tools_for_host(
    cfg: &FleetConfig,
    tools: &[String],
    host_name: &str,
) -> (Vec<String>, Vec<String>) {
    let mut active = Vec::new();
    let mut skipped = Vec::new();
    for tool in tools {
        if UPGRADE_TOOL_ORDER.contains(&tool.as_str()) {
            active.push(tool.clone());
            continue;
        }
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

/// Parse and validate `--only` tool filter against `UPGRADE_TOOL_ORDER`.
pub fn parse_tool_list(only: &str) -> Result<Vec<String>> {
    let valid: Vec<String> = UPGRADE_TOOL_ORDER.iter().map(|s| (*s).to_string()).collect();
    parse_tool_list_with_valid(only, &valid)
}

/// Parse and validate `--only` tool filter against built-in + declarative tools in `cfg`.
pub fn parse_tool_list_for(cfg: &FleetConfig, only: &str) -> Result<Vec<String>> {
    let valid = cfg.upgrade_tools();
    parse_tool_list_with_valid(only, &valid)
}

fn parse_tool_list_with_valid(only: &str, valid: &[String]) -> Result<Vec<String>> {
    if only.trim().is_empty() {
        return Ok(valid.to_vec());
    }
    let mut selected = Vec::new();
    let mut invalid = Vec::new();
    for part in only.split(',') {
        let t = part.trim();
        if t.is_empty() {
            continue;
        }
        if valid.iter().any(|v| v == t) {
            selected.push(t.to_string());
        } else {
            invalid.push(t.to_string());
        }
    }
    if !invalid.is_empty() {
        bail!(
            "Unknown tool(s): {}. Valid: {}\nNext: fleet guide upgrade",
            invalid.join(", "),
            valid.join(", ")
        );
    }
    Ok(selected)
}

fn run_upgrade_on_host(
    ssh_host: Option<&str>,
    tools_arg: &str,
    dry_arg: &str,
    pins_json: &str,
    decl_json: &str,
    latest_arg: &str,
) -> (i32, String) {
    let mut cmd = if let Some(target) = ssh_host {
        let mut c = Command::new("ssh");
        c.args(SSH_DEFAULT_OPTS);
        c.arg(target);
        c.arg(format!(
            "bash -s -- {} {} {} {} {}",
            shell_quote(tools_arg),
            dry_arg,
            shell_quote(pins_json),
            shell_quote(decl_json),
            latest_arg
        ));
        c
    } else {
        let mut c = Command::new("bash");
        c.args([
            "-s", "--", tools_arg, dry_arg, pins_json, decl_json, latest_arg,
        ]);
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
        let _ = stdin.write_all(UPGRADE_SCRIPT.as_bytes());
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

/// Run `fleet upgrade` across selected hosts in parallel.
pub fn run_upgrade(
    cfg: &FleetConfig,
    agents_dir: &Path,
    host_filter: &str,
    only: &str,
    latest: bool,
    dry_run: bool,
) -> Result<bool> {
    let explicit_only = !only.trim().is_empty();
    let tools = parse_tool_list_for(cfg, only)?;
    let dry_arg = if dry_run { "1" } else { "0" };
    let latest_arg = if latest { "1" } else { "0" };

    let pins_json = if latest {
        "{}".to_string()
    } else {
        serde_json::to_string(&cfg.pinned_versions()).context("serialize pinned versions")?
    };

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
                let decl_specs = build_declarative_specs(cfg, &host_tools);
                let decl_json = serde_json::to_string(&decl_specs)
                    .unwrap_or_else(|_| "{}".to_string());
                let tools_arg = host_tools.join(" ");
                let pins_json = pins_json.as_str();
                s.spawn(move || {
                    let mut prefix_lines = Vec::new();
                    if explicit_only {
                        for t in skipped {
                            prefix_lines.push(format!(
                                "  - {t}: skipped (host {name} not in tools.{t}.hosts)"
                            ));
                        }
                    }
                    if host_tools.is_empty() {
                        return (name, 0, prefix_lines.join("\n"));
                    }
                    let (code, output) = run_upgrade_on_host(
                        ssh_target,
                        &tools_arg,
                        dry_arg,
                        pins_json,
                        &decl_json,
                        latest_arg,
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
            "fleet-cli-upgrade-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let manifest = serde_json::json!({
            "tools": {
                "acme-cli": {
                    "hosts": ["host-a"],
                    "upgrade": {
                        "command": "curl -fsSL https://example.com/acme/{{version}}/{{os}}-{{arch}}.tar.gz",
                        "byOs": {
                            "darwin": "brew install acme/tap/acme-cli"
                        },
                        "latestCommand": "curl -fsSL https://example.com/acme/latest/{{os}}-{{arch}}.tar.gz"
                    }
                },
                "all-cli": {
                    "hosts": "all",
                    "upgrade": {
                        "command": "echo install all-cli {{version}} {{os}} {{arch}}"
                    }
                }
            },
            "versions": {
                "tools": {
                    "acme-cli": "1.0.0",
                    "all-cli": "2.0.0"
                },
                "toolchains": {
                    "acme-cli": "1.1.0"
                },
                "toolsByOs": {
                    "linux": {
                        "acme-cli": "1.2.0"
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
    fn parse_tool_list_valid_and_invalid() {
        assert_eq!(parse_tool_list("").unwrap().len(), UPGRADE_TOOL_ORDER.len());
        assert_eq!(parse_tool_list("pi, claude").unwrap(), vec!["pi", "claude"]);
        assert!(parse_tool_list("unknown-tool").is_err());

        let cfg = load_fixture_cfg();
        assert_eq!(
            parse_tool_list_for(&cfg, "pi, acme-cli").unwrap(),
            vec!["pi", "acme-cli"]
        );
        assert!(parse_tool_list_for(&cfg, "acme-cli, nope").is_err());
    }

    #[test]
    fn normalize_and_template_expansion() {
        assert_eq!(normalize_os_tag("Darwin"), "darwin");
        assert_eq!(normalize_os_tag("macOS"), "darwin");
        assert_eq!(normalize_os_tag("Linux"), "linux");
        assert_eq!(normalize_arch_tag("aarch64"), "arm64");
        assert_eq!(normalize_arch_tag("arm64"), "arm64");
        assert_eq!(normalize_arch_tag("x86_64"), "x64");
        assert_eq!(normalize_arch_tag("amd64"), "x64");

        let expanded = expand_upgrade_template(
            "https://example.com/{{os}}/{{arch}}/tool-{{version}}.tgz",
            "1.2.3",
            "darwin",
            "arm64",
        );
        assert_eq!(expanded, "https://example.com/darwin/arm64/tool-1.2.3.tgz");
    }

    #[test]
    fn version_and_command_resolution_precedence() {
        let cfg = load_fixture_cfg();
        assert_eq!(resolve_declarative_version(&cfg, "acme-cli", "linux", false), "1.2.0");
        assert_eq!(resolve_declarative_version(&cfg, "acme-cli", "darwin", false), "1.1.0");
        assert_eq!(resolve_declarative_version(&cfg, "acme-cli", "linux", true), "");
        assert_eq!(resolve_declarative_version(&cfg, "all-cli", "darwin", false), "2.0.0");

        let up = cfg.tools["acme-cli"].upgrade.as_ref().unwrap();
        assert_eq!(
            resolve_upgrade_command(up, "darwin", false, true),
            Some("brew install acme/tap/acme-cli")
        );
        assert_eq!(
            resolve_upgrade_command(up, "linux", false, true),
            Some("curl -fsSL https://example.com/acme/{{version}}/{{os}}-{{arch}}.tar.gz")
        );
        assert_eq!(
            resolve_upgrade_command(up, "linux", true, false),
            Some("curl -fsSL https://example.com/acme/latest/{{os}}-{{arch}}.tar.gz")
        );
        assert_eq!(
            resolve_upgrade_command(up, "linux", false, false),
            Some("curl -fsSL https://example.com/acme/latest/{{os}}-{{arch}}.tar.gz")
        );
    }

    #[test]
    fn host_scoping_and_dry_run_execution() {
        let cfg = load_fixture_cfg();
        let tools = vec!["pi".to_string(), "acme-cli".to_string(), "all-cli".to_string()];
        let (a_active, a_skip) = filter_tools_for_host(&cfg, &tools, "host-a");
        assert_eq!(a_active, vec!["pi", "acme-cli", "all-cli"]);
        assert!(a_skip.is_empty());

        let (b_active, b_skip) = filter_tools_for_host(&cfg, &tools, "host-b");
        assert_eq!(b_active, vec!["pi", "all-cli"]);
        assert_eq!(b_skip, vec!["acme-cli"]);

        let decl_specs = build_declarative_specs(&cfg, &["all-cli".to_string()]);
        let decl_json = serde_json::to_string(&decl_specs).unwrap();
        let (code, output) = run_upgrade_on_host(None, "all-cli", "1", "{}", &decl_json, "0");
        assert_eq!(code, 0, "unexpected dry-run failure ({code}): {output}");
        assert!(
            output.contains("[dry-run] all-cli: echo install all-cli 2.0.0 "),
            "unexpected dry-run output: {output}"
        );

        let (latest_code, latest_output) =
            run_upgrade_on_host(None, "all-cli", "1", "{}", &decl_json, "1");
        assert_eq!(latest_code, 0, "unexpected latest dry-run failure ({latest_code}): {latest_output}");
        assert!(
            latest_output.contains("[dry-run] all-cli: echo install all-cli latest "),
            "unexpected latest dry-run output: {latest_output}"
        );
    }
}
