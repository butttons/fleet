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

/// Content of the transparent `~/.local/bin/git` push-signal shim.
pub const GIT_SHIM_SCRIPT: &str = r#"#!/usr/bin/env bash
# Transparent git shim installed by fleet-reconcile.
# Passes all non-push invocations directly to the real git binary,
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
      _i=$((_i + 1))
      break
      ;;
  esac
  _i=$((_i + 1))
done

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

/// Clean up any previously installed `git` co-author shim wrapper and
/// `~/.config/fleet/git-identity.env` so commits never receive `Co-authored-by:` trailers.
pub fn cleanup_git_coauthor_artifacts(home_dir: &Path) -> Result<()> {
    let env_path = home_dir.join(".config").join("fleet").join("git-identity.env");
    if env_path.exists() {
        fs::remove_file(&env_path)
            .with_context(|| format!("failed to remove {}", env_path.display()))?;
    }

    let shim_path = home_dir.join(".local").join("bin").join("git");
    if shim_path.is_file()
        && let Ok(content) = fs::read_to_string(&shim_path)
        && content.contains("fleet-reconcile")
        && (content.contains("FLEET_COAUTHOR") || content.contains("Co-authored-by"))
    {
        fs::remove_file(&shim_path)
            .with_context(|| format!("failed to remove {}", shim_path.display()))?;
    }

    Ok(())
}

/// Reconcile declarative git identity (`user.name`/`user.email`) and per-host commit signing,
/// and remove any legacy co-author shim / `git-identity.env` artifacts.
///
/// Returns non-fatal warnings (e.g. missing signing key file on disk).
pub fn reconcile_git_identity(
    host_name: &str,
    home_dir: &Path,
    git_cfg: &GitConfig,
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

    cleanup_git_coauthor_artifacts(home_dir)?;

    Ok(warnings)
}
