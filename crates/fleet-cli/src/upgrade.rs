use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

use anyhow::{Context, Result, bail};
use fleet_core::FleetConfig;
use fleet_reconcile::{SSH_DEFAULT_OPTS, shell_quote};

/// Supported tools for `fleet upgrade`, in execution order.
pub const UPGRADE_TOOL_ORDER: &[&str] = &[
    "pi", "agy", "claude", "paseo", "rex", "opencode", "deadbolt",
];

const UPGRADE_SCRIPT: &str = r#"
set -u
export PATH="$HOME/.local/bin:$HOME/.opencode/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:$HOME/.bun/bin:$HOME/.npm-global/bin:$PATH"
OS="$(uname -s)"
ARCH="$(uname -m)"
TOOLS="$1"
DRY="$2"
PINS_JSON="$3"

pin_for() {
  python3 -c 'import json, sys; print(json.loads(sys.argv[1]).get(sys.argv[2], ""))' "$PINS_JSON" "$1"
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
  esac
done
exit $rc
"#;

/// Parse and validate `--only` tool filter against `UPGRADE_TOOL_ORDER`.
pub fn parse_tool_list(only: &str) -> Result<Vec<String>> {
    if only.trim().is_empty() {
        return Ok(UPGRADE_TOOL_ORDER.iter().map(|s| (*s).to_string()).collect());
    }
    let mut selected = Vec::new();
    let mut invalid = Vec::new();
    for part in only.split(',') {
        let t = part.trim();
        if t.is_empty() {
            continue;
        }
        if UPGRADE_TOOL_ORDER.contains(&t) {
            selected.push(t.to_string());
        } else {
            invalid.push(t.to_string());
        }
    }
    if !invalid.is_empty() {
        bail!(
            "Unknown tool(s): {}. Valid: {}",
            invalid.join(", "),
            UPGRADE_TOOL_ORDER.join(", ")
        );
    }
    Ok(selected)
}

fn run_upgrade_on_host(
    ssh_host: Option<&str>,
    tools_arg: &str,
    dry_arg: &str,
    pins_json: &str,
) -> (i32, String) {
    let mut cmd = if let Some(target) = ssh_host {
        let mut c = Command::new("ssh");
        c.args(SSH_DEFAULT_OPTS);
        c.arg(target);
        c.arg(format!(
            "bash -s -- {} {} {}",
            shell_quote(tools_arg),
            dry_arg,
            shell_quote(pins_json)
        ));
        c
    } else {
        let mut c = Command::new("bash");
        c.args(["-s", "--", tools_arg, dry_arg, pins_json]);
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
    let tools = parse_tool_list(only)?;
    let tools_arg = tools.join(" ");
    let dry_arg = if dry_run { "1" } else { "0" };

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
                let tools_arg = tools_arg.as_str();
                let pins_json = pins_json.as_str();
                s.spawn(move || {
                    let (code, output) =
                        run_upgrade_on_host(ssh_target, tools_arg, dry_arg, pins_json);
                    (name, code, output)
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

    #[test]
    fn parse_tool_list_valid_and_invalid() {
        assert_eq!(parse_tool_list("").unwrap().len(), UPGRADE_TOOL_ORDER.len());
        assert_eq!(parse_tool_list("pi, claude").unwrap(), vec!["pi", "claude"]);
        assert!(parse_tool_list("unknown-tool").is_err());
    }
}
