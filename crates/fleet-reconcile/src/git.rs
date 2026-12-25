use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use fleet_core::GitConfig;
use serde::{Deserialize, Serialize};

/// Outcome of a safe fast-forward-only git pull.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PullOutcome {
    Updated { before: String, after: String },
    UpToDate,
    Dirty,
    NonDefaultBranch(String),
    Detached,
    Missing,
    Diverged(String),
}

/// Status returned when installing or refreshing the `~/.local/bin/git` push-signal shim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShimStatus {
    Installed,
    Updated,
    Unchanged,
}

/// Output captured from a subprocess executed with a timeout.
#[derive(Debug, Clone)]
pub(crate) struct CmdOutput {
    pub(crate) success: bool,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) timed_out: bool,
}

impl CmdOutput {
    pub(crate) fn combined_trimmed(&self) -> String {
        let err = self.stderr.trim();
        let out = self.stdout.trim();
        if !err.is_empty() && !out.is_empty() {
            format!("{out}\n{err}")
        } else if !err.is_empty() {
            err.to_string()
        } else {
            out.to_string()
        }
    }
}

/// Run a command with a wall-clock timeout without external async dependencies.
pub(crate) fn run_cmd_timeout(
    program: &str,
    args: &[&str],
    cwd: Option<&Path>,
    envs: &[(&str, &str)],
    timeout: Duration,
) -> Result<CmdOutput> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn {program}"))?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let stdout_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    timed_out = true;
                    let _ = child.kill();
                    break child.wait().ok();
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) => break None,
        }
    };

    let stdout = String::from_utf8_lossy(&stdout_handle.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_handle.join().unwrap_or_default()).into_owned();

    Ok(CmdOutput {
        success: !timed_out && status.is_some_and(|s| s.success()),
        stdout,
        stderr,
        timed_out,
    })
}

fn run_git(dest: &Path, args: &[&str], timeout: Duration) -> Result<CmdOutput> {
    run_cmd_timeout(
        "git",
        args,
        Some(dest),
        &[("FLEET_GIT_SHIM", "1")],
        timeout,
    )
}

fn detect_default_branch(dest: &Path) -> String {
    if let Ok(out) = run_git(
        dest,
        &["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"],
        Duration::from_secs(5),
    ) && out.success
    {
        let raw = out.stdout.trim();
        if let Some(stripped) = raw.strip_prefix("origin/")
            && !stripped.is_empty()
        {
            return stripped.to_string();
        }
        if !raw.is_empty() {
            return raw.to_string();
        }
    }

    for candidate in ["main", "master"] {
        let local_ref = format!("refs/heads/{candidate}");
        if let Ok(out) = run_git(
            dest,
            &["show-ref", "--verify", "--quiet", &local_ref],
            Duration::from_secs(5),
        ) && out.success
        {
            return candidate.to_string();
        }
        let remote_ref = format!("refs/remotes/origin/{candidate}");
        if let Ok(out) = run_git(
            dest,
            &["show-ref", "--verify", "--quiet", &remote_ref],
            Duration::from_secs(5),
        ) && out.success
        {
            return candidate.to_string();
        }
    }

    "main".to_string()
}

/// Safely fast-forward-pull a git repository at `dest`.
///
/// Always sets `FLEET_GIT_SHIM=1` on child `git` processes to prevent shim recursion.
pub fn pull_repo_ff_only(dest: &Path, dry_run: bool) -> PullOutcome {
    if !dest.join(".git").exists() {
        return PullOutcome::Missing;
    }

    // 1. Ensure working tree is clean.
    match run_git(dest, &["status", "--porcelain"], Duration::from_secs(10)) {
        Ok(out) if out.success => {
            if !out.stdout.trim().is_empty() {
                return PullOutcome::Dirty;
            }
        }
        Ok(out) => return PullOutcome::Diverged(out.combined_trimmed()),
        Err(e) => return PullOutcome::Diverged(e.to_string()),
    }

    // 2. Check current branch (must not be detached).
    let branch = match run_git(
        dest,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        Duration::from_secs(5),
    ) {
        Ok(out) if out.success && !out.stdout.trim().is_empty() => out.stdout.trim().to_string(),
        _ => return PullOutcome::Detached,
    };

    // 3. Ensure we are on the default branch.
    let default_branch = detect_default_branch(dest);
    if branch != default_branch {
        return PullOutcome::NonDefaultBranch(branch);
    }

    if dry_run {
        return PullOutcome::UpToDate;
    }

    // 4. Record HEAD before pull.
    let before = match run_git(dest, &["rev-parse", "--short", "HEAD"], Duration::from_secs(5)) {
        Ok(out) if out.success => out.stdout.trim().to_string(),
        Ok(out) => return PullOutcome::Diverged(out.combined_trimmed()),
        Err(e) => return PullOutcome::Diverged(e.to_string()),
    };

    // 5. Fast-forward pull only.
    match run_git(
        dest,
        &["pull", "--ff-only", "--quiet"],
        Duration::from_secs(20),
    ) {
        Ok(out) if out.success => {}
        Ok(out) if out.timed_out => {
            return PullOutcome::Diverged("git pull --ff-only timed out".to_string());
        }
        Ok(out) => {
            let msg = out.combined_trimmed();
            return PullOutcome::Diverged(if msg.is_empty() {
                "git pull --ff-only failed".to_string()
            } else {
                msg
            });
        }
        Err(e) => return PullOutcome::Diverged(e.to_string()),
    }

    // 6. Compare HEAD after pull.
    let after = match run_git(dest, &["rev-parse", "--short", "HEAD"], Duration::from_secs(5)) {
        Ok(out) if out.success => out.stdout.trim().to_string(),
        Ok(out) => return PullOutcome::Diverged(out.combined_trimmed()),
        Err(e) => return PullOutcome::Diverged(e.to_string()),
    };

    if !before.is_empty() && !after.is_empty() && before != after {
        PullOutcome::Updated { before, after }
    } else {
        PullOutcome::UpToDate
    }
}

/// Content of the transparent `~/.local/bin/git` push-signal & co-author shim.
pub const GIT_SHIM_SCRIPT: &str = r#"#!/usr/bin/env bash
# Transparent git shim installed by fleet-reconcile.
# Passes all non-push/non-commit invocations directly to the real git binary,
# stamps harness Co-authored-by trailers on commits when configured,
# and emits a detached `fleet emit-push` signal after successful pushes.

SELF_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"

REAL_GIT=""
IFS=':' read -r -a _path_dirs <<< "${PATH:-}"
for _dir in "${_path_dirs[@]}"; do
  [ -z "$_dir" ] && continue
  _resolved="$(cd "$_dir" 2>/dev/null && pwd -P || true)"
  [ "$_resolved" = "$SELF_DIR" ] && continue
  if [ -x "$_dir/git" ] && [ ! -d "$_dir/git" ]; then
    if head -n 5 "$_dir/git" 2>/dev/null | grep -q 'fleet-reconcile'; then
      continue
    fi
    REAL_GIT="$_dir/git"
    break
  fi
done

if [ -z "$REAL_GIT" ]; then
  for _cand in /opt/homebrew/bin/git /usr/local/bin/git /usr/bin/git /bin/git; do
    _cdir="$(cd "$(dirname "$_cand")" 2>/dev/null && pwd -P || true)"
    [ "$_cdir" = "$SELF_DIR" ] && continue
    if [ -x "$_cand" ]; then
      REAL_GIT="$_cand"
      break
    fi
  done
fi

if [ -z "$REAL_GIT" ]; then
  echo "fleet git shim: real git binary not found" >&2
  exit 127
fi

# Prevent recursion when invoked by fleet itself.
if [ "${FLEET_GIT_SHIM:-}" = "1" ]; then
  exec "$REAL_GIT" "$@"
fi

# Parse leading global flags (notably -C <dir>) to detect subcommand.
_repo_dir="$PWD"
_subcmd=""
_subcmd_idx=-1
_skip_signal=0
_args=("$@")
_i=0
_n=${#_args[@]}

while [ $_i -lt $_n ]; do
  _a="${_args[$_i]}"
  case "$_a" in
    -C)
      _i=$((_i + 1))
      if [ $_i -lt $_n ]; then
        _repo_dir="${_args[$_i]}"
      fi
      ;;
    -C*)
      _repo_dir="${_a#-C}"
      ;;
    -c|--exec-path|--git-dir|--work-tree|--namespace|--config-env)
      _i=$((_i + 1))
      ;;
    --*)
      ;;
    -*)
      ;;
    *)
      _subcmd="$_a"
      _subcmd_idx=$_i
      _i=$((_i + 1))
      break
      ;;
  esac
  _i=$((_i + 1))
done

_detect_harness() {
  if [ -n "${ANTIGRAVITY_AGENT:-}" ] || [ -n "${ANTIGRAVITY_CONVERSATION_ID:-}" ]; then
    printf '%s' "AGY"
    return
  fi
  if [ -n "${CLAUDECODE:-}" ] || [ -n "${CLAUDE_CODE_ENTRYPOINT:-}" ]; then
    printf '%s' "CLAUDE"
    return
  fi
  if [ -n "${PI_SESSION:-}" ] || [ -n "${PI_CODING_AGENT:-}" ]; then
    printf '%s' "PI"
    return
  fi
  local _pid="$PPID"
  local _depth=0
  while [ -n "$_pid" ] && [ "$_pid" -gt 1 ] 2>/dev/null && [ $_depth -lt 6 ]; do
    local _info
    _info="$(ps -o ppid=,comm= -p "$_pid" 2>/dev/null || true)"
    [ -z "$_info" ] && break
    local _ppid _comm _base
    _ppid="$(printf '%s' "$_info" | awk '{print $1}')"
    _comm="$(printf '%s' "$_info" | awk '{$1=""; sub(/^ +/, ""); print}')"
    _base="$(basename "$_comm" 2>/dev/null || printf '%s' "$_comm")"
    case "$_base" in
      agy)
        printf '%s' "AGY"
        return
        ;;
      claude)
        printf '%s' "CLAUDE"
        return
        ;;
      pi)
        printf '%s' "PI"
        return
        ;;
    esac
    [ "$_ppid" = "$_pid" ] && break
    _pid="$_ppid"
    _depth=$((_depth + 1))
  done
}

if [ "$_subcmd" = "commit" ]; then
  if [ "${FLEET_NO_COAUTHOR:-}" != "1" ]; then
    _skip_coauthor=0
    _j=$_i
    while [ $_j -lt $_n ]; do
      _ca="${_args[$_j]}"
      case "$_ca" in
        --)
          break
          ;;
        --help|-h|--dry-run)
          _skip_coauthor=1
          break
          ;;
        -m|--message|--trailer)
          _j=$((_j + 1))
          if [ $_j -lt $_n ]; then
            if printf '%s' "${_args[$_j]}" | grep -iq 'co-authored-by:'; then
              _skip_coauthor=1
              break
            fi
          fi
          ;;
        --message=*|--trailer=*|-m*)
          if printf '%s' "$_ca" | grep -iq 'co-authored-by:'; then
            _skip_coauthor=1
            break
          fi
          ;;
      esac
      _j=$((_j + 1))
    done

    _id_env="${HOME:-}/.config/fleet/git-identity.env"
    if [ $_skip_coauthor -eq 0 ] && [ -f "$_id_env" ]; then
      # shellcheck disable=SC1090
      . "$_id_env"
      if [ -n "${FLEET_SKIP_COAUTHOR_REPOS:-}" ]; then
        _origin_url="$("$REAL_GIT" -C "$_repo_dir" config --get remote.origin.url 2>/dev/null || true)"
        if [ -n "$_origin_url" ]; then
          _norm_slug="$(printf '%s' "$_origin_url" | tr '[:upper:]' '[:lower:]' | sed -E 's#^[a-z]+://([^@/]+@)?[^/]+/##; s#^[^@]+@[^:]+:##; s#\.git/?$##; s#/*$##')"
          for _skip_slug in $FLEET_SKIP_COAUTHOR_REPOS; do
            if [ "$_norm_slug" = "$_skip_slug" ]; then
              _skip_coauthor=1
              break
            fi
          done
        fi
      fi
      if [ $_skip_coauthor -eq 0 ]; then
        _harness="$(_detect_harness)"
        if [ -n "$_harness" ]; then
          _var="FLEET_COAUTHOR_${_harness}"
          _coauthor="${!_var:-}"
          if [ -n "$_coauthor" ]; then
            _pre=("${_args[@]:0:$((_subcmd_idx + 1))}")
            _post=("${_args[@]:$((_subcmd_idx + 1))}")
            exec "$REAL_GIT" "${_pre[@]}" --trailer "Co-authored-by: ${_coauthor}" "${_post[@]}"
          fi
        fi
      fi
    fi
  fi
  exec "$REAL_GIT" "$@"
fi

if [ "$_subcmd" != "push" ]; then
  exec "$REAL_GIT" "$@"
fi

# Check push arguments for dry-run or delete flags.
while [ $_i -lt $_n ]; do
  _a="${_args[$_i]}"
  case "$_a" in
    --dry-run|-n|--delete|-d)
      _skip_signal=1
      break
      ;;
    --)
      break
      ;;
  esac
  _i=$((_i + 1))
done

"$REAL_GIT" "$@"
_rc=$?

if [ $_rc -eq 0 ] && [ $_skip_signal -eq 0 ]; then
  _fleet_bin="$(command -v fleetd 2>/dev/null || command -v fleet 2>/dev/null || printf '%s' "$HOME/.local/bin/fleetd")"
  (FLEET_GIT_SHIM=1 nohup "$_fleet_bin" emit-push --cwd "$_repo_dir" </dev/null >/dev/null 2>&1 &)
fi

exit $_rc
"#;

/// Install (or update if changed) the executable `0755` `git` shim in `local_bin_dir`.
pub fn install_git_shim(local_bin_dir: &Path) -> Result<ShimStatus> {
    fs::create_dir_all(local_bin_dir)
        .with_context(|| format!("failed to create {}", local_bin_dir.display()))?;

    let shim_path: PathBuf = local_bin_dir.join("git");
    let existed = shim_path.exists();

    if existed
        && let Ok(existing) = fs::read_to_string(&shim_path)
        && existing == GIT_SHIM_SCRIPT
    {
        let meta = fs::metadata(&shim_path)?;
        let mode = meta.permissions().mode() & 0o777;
        if mode == 0o755 {
            return Ok(ShimStatus::Unchanged);
        }
        fs::set_permissions(&shim_path, fs::Permissions::from_mode(0o755))?;
        return Ok(ShimStatus::Updated);
    }

    let tmp_path = local_bin_dir.join(".git.fleet-shim.tmp");
    fs::write(&tmp_path, GIT_SHIM_SCRIPT)
        .with_context(|| format!("failed to write {}", tmp_path.display()))?;
    fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o755))
        .with_context(|| format!("failed to chmod {}", tmp_path.display()))?;
    fs::rename(&tmp_path, &shim_path)
        .with_context(|| format!("failed to install {}", shim_path.display()))?;

    if existed {
        Ok(ShimStatus::Updated)
    } else {
        Ok(ShimStatus::Installed)
    }
}

fn expand_home_path(raw: &str, home_dir: &Path) -> PathBuf {
    if raw == "~" {
        return home_dir.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home_dir.join(rest);
    }
    PathBuf::from(raw)
}

fn posix_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn set_global_git_config(home_dir: &Path, key: &str, value: &str) -> Result<()> {
    let git_bin = if Path::new("/usr/bin/git").is_file() {
        "/usr/bin/git"
    } else {
        "git"
    };
    let home_str = home_dir.to_string_lossy();
    let out = run_cmd_timeout(
        git_bin,
        &["config", "--global", key, value],
        None,
        &[("FLEET_GIT_SHIM", "1"), ("HOME", &home_str)],
        Duration::from_secs(5),
    )
    .with_context(|| format!("failed to run git config --global {key}"))?;
    if !out.success {
        return Err(anyhow::anyhow!(
            "git config --global {key} failed: {}",
            out.combined_trimmed()
        ));
    }
    Ok(())
}

/// Reconcile declarative git identity, per-host commit signing, and the
/// `~/.config/fleet/git-identity.env` file used by the `git` shim for
/// automatic harness `Co-authored-by` stamping.
///
/// Returns non-fatal warnings (e.g. missing signing key file on disk).
pub fn reconcile_git_identity(
    host_name: &str,
    home_dir: &Path,
    git_cfg: &GitConfig,
    skip_coauthor_repos: &[String],
) -> Result<Vec<String>> {
    let mut warnings = Vec::new();

    if let Some(user) = &git_cfg.user {
        if !user.name.is_empty() {
            set_global_git_config(home_dir, "user.name", &user.name)?;
        }
        if !user.email.is_empty() {
            set_global_git_config(home_dir, "user.email", &user.email)?;
        }
    }

    if let Some(signing) = &git_cfg.signing
        && signing.enabled
    {
        let raw_key = signing
            .host_keys
            .get(host_name)
            .map(String::as_str)
            .or(signing.default_key.as_deref())
            .filter(|s| !s.is_empty());

        match raw_key {
            Some(key_str) => {
                let expanded = expand_home_path(key_str, home_dir);
                if expanded.is_file() {
                    let format = if signing.format.is_empty() {
                        "ssh"
                    } else {
                        signing.format.as_str()
                    };
                    set_global_git_config(home_dir, "gpg.format", format)?;
                    set_global_git_config(home_dir, "commit.gpgsign", "true")?;
                    set_global_git_config(
                        home_dir,
                        "user.signingkey",
                        &expanded.to_string_lossy(),
                    )?;
                } else {
                    warnings.push(format!(
                        "git signing key not found for host '{host_name}': {}",
                        expanded.display()
                    ));
                }
            }
            None => {
                warnings.push(format!(
                    "git signing enabled for host '{host_name}' but no signing key configured"
                ));
            }
        }
    }

    let env_dir = home_dir.join(".config").join("fleet");
    let env_path = env_dir.join("git-identity.env");

    let co_author_enabled = git_cfg.co_author.as_ref().is_some_and(|c| c.enabled);
    if co_author_enabled && let Some(co_author) = &git_cfg.co_author {
        fs::create_dir_all(&env_dir)
            .with_context(|| format!("failed to create {}", env_dir.display()))?;
        let mut lines = Vec::with_capacity(co_author.harnesses.len() + 2);
        lines.push(format!("FLEET_HOST={}", posix_single_quote(host_name)));
        let skip_value = if co_author.skip_public {
            skip_coauthor_repos
                .iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            String::new()
        };
        lines.push(format!(
            "FLEET_SKIP_COAUTHOR_REPOS={}",
            posix_single_quote(&skip_value)
        ));
        for (harness_key, hcfg) in &co_author.harnesses {
            let env_key: String = harness_key
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_uppercase()
                    } else {
                        '_'
                    }
                })
                .collect();
            let value = format!("{} · {} <{}>", hcfg.label, host_name, hcfg.email);
            lines.push(format!(
                "FLEET_COAUTHOR_{}={}",
                env_key,
                posix_single_quote(&value)
            ));
        }
        let mut content = lines.join("\n");
        content.push('\n');
        fs::write(&env_path, content)
            .with_context(|| format!("failed to write {}", env_path.display()))?;
        fs::set_permissions(&env_path, fs::Permissions::from_mode(0o644))
            .with_context(|| format!("failed to chmod {}", env_path.display()))?;
    } else if env_path.exists() {
        fs::remove_file(&env_path)
            .with_context(|| format!("failed to remove {}", env_path.display()))?;
    }

    Ok(warnings)
}
