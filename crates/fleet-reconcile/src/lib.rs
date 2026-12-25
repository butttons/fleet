//! Local host reconciler, pure-Rust host probe, safe fast-forward git puller,
//! Paseo plugin syncer, and transparent `~/.local/bin/git` push-signal shim.

pub mod git;
pub mod paseo_plugins;
pub mod probe;
pub mod sync_local;
pub mod sync_remote;

pub use git::{
    GIT_SHIM_SCRIPT, PullOutcome, ShimStatus, install_git_shim, pull_repo_ff_only,
    reconcile_git_identity,
};
pub use paseo_plugins::{PluginAction, PluginSyncSummary, reconcile_paseo_plugins};
pub use probe::{
    DeadboltStatus, ExpectedProject, LocalProbeResult, McpServerStatus, McpStatus, ProjectStatus,
    ShellStatus, ToolProbeStatus, probe_local_host, probe_mcp, probe_tools,
};
pub use sync_local::{LocalSyncReport, reconcile_local_config, sync_tools};
pub use sync_remote::{
    RemoteSyncResult, SSH_DEFAULT_OPTS, SYNC_FILES, run_remote_sync, shell_quote, sync_remote,
    sync_remotes_parallel,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "fleet-reconcile-{prefix}-{}-{id}",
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

    fn run_git_ok(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("FLEET_GIT_SHIM", "1")
            .env("GIT_AUTHOR_NAME", "Fleet Test")
            .env("GIT_AUTHOR_EMAIL", "fleet@example.com")
            .env("GIT_COMMITTER_NAME", "Fleet Test")
            .env("GIT_COMMITTER_EMAIL", "fleet@example.com")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} in {} failed:\nstdout: {}\nstderr: {}",
            args,
            cwd.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn setup_bare_and_two_clones(tmp: &TempDir) -> (PathBuf, PathBuf, PathBuf) {
        let bare = tmp.path().join("remote.git");
        let clone_a = tmp.path().join("clone_a");
        let clone_b = tmp.path().join("clone_b");
        fs::create_dir_all(&bare).unwrap();

        run_git_ok(&bare, &["init", "--bare", "-b", "main"]);
        run_git_ok(
            tmp.path(),
            &["clone", bare.to_str().unwrap(), clone_a.to_str().unwrap()],
        );
        fs::write(clone_a.join("README.md"), "initial\n").unwrap();
        run_git_ok(&clone_a, &["add", "README.md"]);
        run_git_ok(&clone_a, &["commit", "-m", "initial"]);
        run_git_ok(&clone_a, &["branch", "-M", "main"]);
        run_git_ok(&clone_a, &["push", "-u", "origin", "main"]);
        run_git_ok(
            &bare,
            &["symbolic-ref", "HEAD", "refs/heads/main"],
        );

        run_git_ok(
            tmp.path(),
            &["clone", bare.to_str().unwrap(), clone_b.to_str().unwrap()],
        );
        (bare, clone_a, clone_b)
    }

    #[test]
    fn pull_repo_missing() {
        let tmp = TempDir::new("missing");
        assert_eq!(
            pull_repo_ff_only(&tmp.path().join("does-not-exist"), false),
            PullOutcome::Missing
        );
    }

    #[test]
    fn pull_repo_up_to_date_and_updated() {
        let tmp = TempDir::new("updated");
        let (_bare, clone_a, clone_b) = setup_bare_and_two_clones(&tmp);

        assert_eq!(pull_repo_ff_only(&clone_b, false), PullOutcome::UpToDate);

        let before = run_git_ok(&clone_b, &["rev-parse", "--short", "HEAD"]);
        fs::write(clone_a.join("README.md"), "updated\n").unwrap();
        run_git_ok(&clone_a, &["commit", "-am", "update"]);
        run_git_ok(&clone_a, &["push", "origin", "main"]);
        let expected_after = run_git_ok(&clone_a, &["rev-parse", "--short", "HEAD"]);

        // Dry run should not advance HEAD.
        assert_eq!(pull_repo_ff_only(&clone_b, true), PullOutcome::UpToDate);
        assert_eq!(run_git_ok(&clone_b, &["rev-parse", "--short", "HEAD"]), before);

        assert_eq!(
            pull_repo_ff_only(&clone_b, false),
            PullOutcome::Updated {
                before,
                after: expected_after,
            }
        );
    }

    #[test]
    fn pull_repo_dirty() {
        let tmp = TempDir::new("dirty");
        let (_bare, _clone_a, clone_b) = setup_bare_and_two_clones(&tmp);
        fs::write(clone_b.join("untracked.txt"), "dirty\n").unwrap();
        assert_eq!(pull_repo_ff_only(&clone_b, false), PullOutcome::Dirty);
    }

    #[test]
    fn pull_repo_non_default_branch() {
        let tmp = TempDir::new("branch");
        let (_bare, _clone_a, clone_b) = setup_bare_and_two_clones(&tmp);
        run_git_ok(&clone_b, &["checkout", "-b", "feature/test"]);
        assert_eq!(
            pull_repo_ff_only(&clone_b, false),
            PullOutcome::NonDefaultBranch("feature/test".to_string())
        );
    }

    #[test]
    fn pull_repo_detached() {
        let tmp = TempDir::new("detached");
        let (_bare, _clone_a, clone_b) = setup_bare_and_two_clones(&tmp);
        let head = run_git_ok(&clone_b, &["rev-parse", "HEAD"]);
        run_git_ok(&clone_b, &["checkout", "--detach", &head]);
        assert_eq!(pull_repo_ff_only(&clone_b, false), PullOutcome::Detached);
    }

    #[test]
    fn pull_repo_diverged() {
        let tmp = TempDir::new("diverged");
        let (_bare, clone_a, clone_b) = setup_bare_and_two_clones(&tmp);

        // Advance remote via clone_a.
        fs::write(clone_a.join("a.txt"), "remote\n").unwrap();
        run_git_ok(&clone_a, &["add", "a.txt"]);
        run_git_ok(&clone_a, &["commit", "-m", "remote commit"]);
        run_git_ok(&clone_a, &["push", "origin", "main"]);

        // Create conflicting local commit in clone_b.
        fs::write(clone_b.join("b.txt"), "local\n").unwrap();
        run_git_ok(&clone_b, &["add", "b.txt"]);
        run_git_ok(&clone_b, &["commit", "-m", "local commit"]);

        match pull_repo_ff_only(&clone_b, false) {
            PullOutcome::Diverged(msg) => assert!(!msg.is_empty()),
            other => panic!("expected Diverged, got {other:?}"),
        }
    }

    #[test]
    fn install_git_shim_idempotent_and_passthrough() {
        let tmp = TempDir::new("shim");
        let bin_dir = tmp.path().join("bin");
        let repo_dir = tmp.path().join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        run_git_ok(&repo_dir, &["init", "-b", "main"]);

        assert_eq!(install_git_shim(&bin_dir).unwrap(), ShimStatus::Installed);
        assert_eq!(install_git_shim(&bin_dir).unwrap(), ShimStatus::Unchanged);

        let shim_path = bin_dir.join("git");
        let mode = fs::metadata(&shim_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);

        let cur_path = std::env::var("PATH").unwrap_or_default();
        let test_path = format!("{}:{cur_path}", bin_dir.display());

        let ver = Command::new(&shim_path)
            .arg("--version")
            .env("PATH", &test_path)
            .env("FLEET_GIT_SHIM", "1")
            .output()
            .expect("shim --version");
        assert!(ver.status.success());
        assert!(
            String::from_utf8_lossy(&ver.stdout)
                .to_lowercase()
                .contains("git version")
        );

        let st = Command::new(&shim_path)
            .args(["-C", repo_dir.to_str().unwrap(), "status", "--porcelain"])
            .env("PATH", &test_path)
            .env("FLEET_GIT_SHIM", "1")
            .output()
            .expect("shim -C status");
        assert!(st.status.success());
    }

    #[test]
    fn reconcile_git_identity_writes_env_and_respects_signing_key() {
        let tmp = TempDir::new("git-identity");
        let fake_home = tmp.path().join("home");
        let ssh_dir = fake_home.join(".ssh");
        fs::create_dir_all(&ssh_dir).unwrap();
        let signing_key = ssh_dir.join("test_signing.pub");
        fs::write(&signing_key, "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAItest\n").unwrap();

        let mut host_keys = std::collections::BTreeMap::new();
        host_keys.insert("node-a".to_string(), "~/.ssh/test_signing.pub".to_string());
        let mut harnesses = std::collections::BTreeMap::new();
        harnesses.insert(
            "agy".to_string(),
            fleet_core::GitCoAuthorHarness {
                label: "agy".to_string(),
                email: "agy@example.com".to_string(),
            },
        );
        harnesses.insert(
            "claude".to_string(),
            fleet_core::GitCoAuthorHarness {
                label: "claude".to_string(),
                email: "claude@example.com".to_string(),
            },
        );
        harnesses.insert(
            "pi".to_string(),
            fleet_core::GitCoAuthorHarness {
                label: "pi".to_string(),
                email: "pi@example.com".to_string(),
            },
        );

        let git_cfg = fleet_core::GitConfig {
            user: Some(fleet_core::GitUserConfig {
                name: "Test User".to_string(),
                email: "user@example.com".to_string(),
            }),
            signing: Some(fleet_core::GitSigningConfig {
                enabled: true,
                format: "ssh".to_string(),
                default_key: Some("~/.ssh/missing.pub".to_string()),
                host_keys,
            }),
            co_author: Some(fleet_core::GitCoAuthorConfig {
                enabled: true,
                skip_public: true,
                harnesses,
            }),
        };

        let skip_repos = vec!["acme/public-repo".to_string()];
        let warnings = reconcile_git_identity("node-a", &fake_home, &git_cfg, &skip_repos).unwrap();
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");

        let env_path = fake_home.join(".config/fleet/git-identity.env");
        let mode = fs::metadata(&env_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        let env_text = fs::read_to_string(&env_path).unwrap();
        assert!(env_text.contains("FLEET_HOST='node-a'"));
        assert!(env_text.contains("FLEET_SKIP_COAUTHOR_REPOS='acme/public-repo'"));
        assert!(env_text.contains("FLEET_COAUTHOR_AGY='agy · node-a <agy@example.com>'"));
        assert!(env_text.contains("FLEET_COAUTHOR_CLAUDE='claude · node-a <claude@example.com>'"));
        assert!(env_text.contains("FLEET_COAUTHOR_PI='pi · node-a <pi@example.com>'"));

        let gitconfig = fs::read_to_string(fake_home.join(".gitconfig")).unwrap();
        assert!(gitconfig.contains("Test User"));
        assert!(gitconfig.contains("user@example.com"));
        assert!(gitconfig.contains("format = ssh"));
        assert!(gitconfig.contains("gpgsign = true"));
        assert!(gitconfig.contains(&signing_key.to_string_lossy().to_string()));

        // Missing signing key on another host warns without failing.
        let warnings_b = reconcile_git_identity("node-b", &fake_home, &git_cfg, &[]).unwrap();
        assert_eq!(warnings_b.len(), 1);
        assert!(warnings_b[0].contains("missing.pub"));

        // When skip_public is false, FLEET_SKIP_COAUTHOR_REPOS is empty.
        let mut no_skip_cfg = git_cfg.clone();
        no_skip_cfg.co_author.as_mut().unwrap().skip_public = false;
        let _ = reconcile_git_identity("node-a", &fake_home, &no_skip_cfg, &skip_repos).unwrap();
        let env_text_no_skip = fs::read_to_string(&env_path).unwrap();
        assert!(env_text_no_skip.contains("FLEET_SKIP_COAUTHOR_REPOS=''"));
    }

    #[test]
    fn git_shim_skips_coauthor_on_public_repos() {
        let tmp = TempDir::new("shim-skip-public");
        let fake_home = tmp.path().join("home");
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(fake_home.join(".config/fleet")).unwrap();

        let env_file = fake_home.join(".config/fleet/git-identity.env");
        fs::write(
            &env_file,
            "FLEET_HOST='test-host'\n\
FLEET_SKIP_COAUTHOR_REPOS='acme/public-repo acme/other-public'\n\
FLEET_COAUTHOR_AGY='agy · test-host <agy@example.com>'\n",
        )
        .unwrap();

        install_git_shim(&bin_dir).unwrap();
        let shim = bin_dir.join("git");
        let cur_path = std::env::var("PATH").unwrap_or_default();
        let test_path = format!("{}:{cur_path}", bin_dir.display());

        let commit_with_origin = |name: &str, origin: &str| -> String {
            let repo_dir = tmp.path().join(name);
            fs::create_dir_all(&repo_dir).unwrap();
            run_git_ok(&repo_dir, &["init", "-b", "main"]);
            run_git_ok(&repo_dir, &["remote", "add", "origin", origin]);
            fs::write(repo_dir.join("file.txt"), "hello\n").unwrap();
            run_git_ok(&repo_dir, &["add", "file.txt"]);
            let out = Command::new(&shim)
                .args(["-C", repo_dir.to_str().unwrap(), "commit", "-m", "test commit"])
                .env("PATH", &test_path)
                .env("HOME", &fake_home)
                .env("GIT_AUTHOR_NAME", "Test User")
                .env("GIT_AUTHOR_EMAIL", "user@example.com")
                .env("GIT_COMMITTER_NAME", "Test User")
                .env("GIT_COMMITTER_EMAIL", "user@example.com")
                .env("ANTIGRAVITY_AGENT", "1")
                .env_remove("FLEET_GIT_SHIM")
                .env_remove("FLEET_NO_COAUTHOR")
                .output()
                .expect("run shim commit");
            assert!(
                out.status.success(),
                "shim commit failed in {name}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            run_git_ok(&repo_dir, &["log", "-1", "--format=%B"])
        };

        let msg_https = commit_with_origin("pub-https", "https://github.com/acme/public-repo.git");
        assert!(
            !msg_https.to_lowercase().contains("co-authored-by:"),
            "expected no trailer for public https repo, got: {msg_https}"
        );

        let msg_ssh = commit_with_origin("pub-ssh", "git@github.com:Acme/Public-Repo.git");
        assert!(
            !msg_ssh.to_lowercase().contains("co-authored-by:"),
            "expected no trailer for public ssh repo, got: {msg_ssh}"
        );

        let msg_priv = commit_with_origin("priv", "https://github.com/acme/private-repo.git");
        assert!(
            msg_priv.contains("Co-authored-by: agy · test-host <agy@example.com>"),
            "expected trailer for private repo, got: {msg_priv}"
        );
    }

    #[test]
    fn git_shim_stamps_coauthor_for_harnesses_and_skips_human_or_existing() {
        let tmp = TempDir::new("shim-coauthor");
        let fake_home = tmp.path().join("home");
        let bin_dir = tmp.path().join("bin");
        let repo_dir = tmp.path().join("repo");
        fs::create_dir_all(fake_home.join(".config/fleet")).unwrap();
        fs::create_dir_all(&repo_dir).unwrap();
        run_git_ok(&repo_dir, &["init", "-b", "main"]);

        let env_file = fake_home.join(".config/fleet/git-identity.env");
        fs::write(
            &env_file,
            "FLEET_HOST='test-host'\n\
FLEET_COAUTHOR_AGY='agy · test-host <agy@example.com>'\n\
FLEET_COAUTHOR_CLAUDE='claude · test-host <claude@example.com>'\n\
FLEET_COAUTHOR_PI='pi · test-host <pi@example.com>'\n",
        )
        .unwrap();

        install_git_shim(&bin_dir).unwrap();
        let shim = bin_dir.join("git");
        let cur_path = std::env::var("PATH").unwrap_or_default();
        let test_path = format!("{}:{cur_path}", bin_dir.display());

        let commit_and_msg = |file: &str, args: &[&str], extra_env: &[(&str, &str)]| -> String {
            fs::write(repo_dir.join(file), "x\n").unwrap();
            run_git_ok(&repo_dir, &["add", file]);
            let mut cmd = Command::new(&shim);
            cmd.args(args)
                .env("PATH", &test_path)
                .env("HOME", &fake_home)
                .env("GIT_AUTHOR_NAME", "Test User")
                .env("GIT_AUTHOR_EMAIL", "user@example.com")
                .env("GIT_COMMITTER_NAME", "Test User")
                .env("GIT_COMMITTER_EMAIL", "user@example.com")
                .env_remove("FLEET_GIT_SHIM")
                .env_remove("FLEET_NO_COAUTHOR")
                .env_remove("ANTIGRAVITY_AGENT")
                .env_remove("ANTIGRAVITY_CONVERSATION_ID")
                .env_remove("CLAUDECODE")
                .env_remove("CLAUDE_CODE_ENTRYPOINT")
                .env_remove("PI_SESSION")
                .env_remove("PI_CODING_AGENT");
            for (k, v) in extra_env {
                cmd.env(k, v);
            }
            let out = cmd.output().expect("run shim commit");
            assert!(
                out.status.success(),
                "shim commit failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            run_git_ok(&repo_dir, &["log", "-1", "--format=%B"])
        };

        let r = repo_dir.to_str().unwrap();

        // AGY env var stamps trailer (with -C before commit).
        let msg_agy = commit_and_msg(
            "a.txt",
            &["-C", r, "commit", "-m", "agy commit"],
            &[("ANTIGRAVITY_AGENT", "1")],
        );
        assert!(msg_agy.contains("Co-authored-by: agy · test-host <agy@example.com>"), "got: {msg_agy}");

        // CLAUDE env var stamps trailer.
        let msg_claude = commit_and_msg(
            "b.txt",
            &["-C", r, "commit", "-m", "claude commit"],
            &[("CLAUDECODE", "1")],
        );
        assert!(msg_claude.contains("Co-authored-by: claude · test-host <claude@example.com>"), "got: {msg_claude}");

        // PI env var stamps trailer.
        let msg_pi = commit_and_msg(
            "c.txt",
            &["-C", r, "commit", "-m", "pi commit"],
            &[("PI_SESSION", "1")],
        );
        assert!(msg_pi.contains("Co-authored-by: pi · test-host <pi@example.com>"), "got: {msg_pi}");

        // Human commit (no harness env var and no harness ancestor process) has no Co-authored-by trailer.
        // Put a stub `ps` first in PATH so this test stays deterministic when run inside agy/claude/pi.
        let human_bin = tmp.path().join("human_bin");
        fs::create_dir_all(&human_bin).unwrap();
        let stub_ps = human_bin.join("ps");
        fs::write(&stub_ps, "#!/bin/sh\necho '1 /bin/zsh'\n").unwrap();
        fs::set_permissions(&stub_ps, fs::Permissions::from_mode(0o755)).unwrap();
        let human_path = format!("{}:{test_path}", human_bin.display());
        let msg_human = commit_and_msg(
            "d.txt",
            &["-C", r, "commit", "-m", "human commit"],
            &[("PATH", &human_path)],
        );
        assert!(!msg_human.to_lowercase().contains("co-authored-by:"), "got: {msg_human}");

        // Existing Co-authored-by trailer is not duplicated.
        let msg_existing = commit_and_msg(
            "e.txt",
            &["-C", r, "commit", "-m", "manual\n\nCo-authored-by: someone <s@example.com>"],
            &[("ANTIGRAVITY_AGENT", "1")],
        );
        assert_eq!(msg_existing.to_lowercase().matches("co-authored-by:").count(), 1, "got: {msg_existing}");

        // FLEET_NO_COAUTHOR=1 opts out.
        let msg_optout = commit_and_msg(
            "f.txt",
            &["-C", r, "commit", "-m", "opt out"],
            &[("ANTIGRAVITY_AGENT", "1"), ("FLEET_NO_COAUTHOR", "1")],
        );
        assert!(!msg_optout.to_lowercase().contains("co-authored-by:"), "got: {msg_optout}");
    }

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("..")
    }

    #[test]
    fn probe_local_host_runs_cleanly() {
        let tmp = TempDir::new("probe");
        let repo = tmp.path().join("sample-proj");
        fs::create_dir_all(&repo).unwrap();
        run_git_ok(&repo, &["init", "-b", "main"]);
        fs::write(repo.join("file.txt"), "hi\n").unwrap();
        run_git_ok(&repo, &["add", "file.txt"]);
        run_git_ok(&repo, &["commit", "-m", "init"]);
        run_git_ok(&repo, &["remote", "add", "origin", "https://example.com/org/sample.git"]);

        let agents_dir = repo_root();
        let expected = vec![ExpectedProject {
            name: "sample-proj".to_string(),
            path: repo.clone(),
            expected_origin: Some("https://example.com/org/sample.git".to_string()),
        }];

        let res = probe_local_host(&agents_dir, "test-host", &expected);
        assert_eq!(res.host_name, "test-host");
        assert!(!res.agents_rev.is_empty());
        assert!(res.versions.contains_key("gh"));
        assert!(res.versions.contains_key("paseo"));
        assert_eq!(res.projects.len(), 1);
        let p = &res.projects[0];
        assert!(p.exists);
        assert!(p.is_git);
        assert_eq!(p.branch.as_deref(), Some("main"));
        assert_eq!(p.origin.as_deref(), Some("https://example.com/org/sample.git"));
        assert!(!p.dirty);
        assert!(p.head_sha.is_some());
    }

    #[test]
    fn reconcile_local_config_instructions_skills_and_paseo_profiles() {
        let tmp = TempDir::new("sync-local");
        let agents_dir_buf = tmp.path().join("agents");
        let agents_dir = agents_dir_buf.as_path();
        let home = tmp.path().join("home");
        fs::create_dir_all(agents_dir.join("skills/skill-a")).unwrap();
        fs::write(agents_dir.join("SYSTEM.md"), "# System\n").unwrap();
        fs::write(agents_dir.join("skills/skill-a/SKILL.md"), "# Skill A\n").unwrap();

        let fleet_json = serde_json::json!({
            "harness": {
                "pi": { "instructionsTarget": "~/.pi/agent/AGENTS.md" },
                "agy": { "instructionsTarget": "~/.gemini/GEMINI.md" },
                "claude": {
                    "instructionsTarget": "~/.claude/CLAUDE.md",
                    "skillsTarget": "~/.claude/skills"
                },
                "codex": { "instructionsTarget": "~/.codex/AGENTS.md" },
                "paseo": { "configTarget": "~/.paseo/config.json" }
            },
            "profiles": {
                "orchestrator": {
                    "name": "Orchestrator",
                    "provider": "test",
                    "model": "test-model",
                    "mode": "full-access",
                    "notes": "Main orchestrator",
                    "paseo": { "id": "agent_profile_orchestrator" }
                },
                "worker": {
                    "name": "Worker",
                    "provider": "test",
                    "model": "test-model",
                    "notes": "Worker",
                    "paseo": { "id": "agent_profile_worker" }
                }
            },
            "hosts": {
                "host-a": {
                    "role": "cockpit",
                    "workDir": "/Users/alice/Work",
                    "piRoam": true,
                    "harnesses": ["paseo", "pi", "agy", "claude"],
                    "profiles": ["orchestrator", "worker"]
                }
            }
        });

        // Pre-populate .paseo/config.json with existing keys that MUST be preserved.
        let paseo_cfg_path = home.join(".paseo").join("config.json");
        fs::create_dir_all(paseo_cfg_path.parent().unwrap()).unwrap();
        let initial_paseo = serde_json::json!({
            "plugins": { "my-plugin": { "enabled": true } },
            "daemon": {
                "serverId": "srv_test_123",
                "agentProfiles": []
            }
        });
        fs::write(
            &paseo_cfg_path,
            serde_json::to_string_pretty(&initial_paseo).unwrap(),
        )
        .unwrap();

        // First run.
        let r1 = reconcile_local_config(agents_dir, &home, &fleet_json, "host-a")
            .expect("first reconcile_local_config");

        // 1. Verify SYSTEM.md symlinks created cleanly.
        let canonical_sys = agents_dir.join("SYSTEM.md");
        for rel in [
            ".gemini/GEMINI.md",
            ".claude/CLAUDE.md",
            ".codex/AGENTS.md",
            ".pi/agent/AGENTS.md",
        ] {
            let link = home.join(rel);
            assert!(
                fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "{rel} should be a symlink"
            );
            assert_eq!(fs::read_link(&link).unwrap(), canonical_sys);
        }
        assert!(r1.instructions_ok >= 4);

        // 2. Verify skills symlinks created cleanly.
        assert_eq!(r1.skills_linked, 1);
        assert!(
            fs::symlink_metadata(home.join(".config/pi/skills"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // 3. Verify .paseo/config.json agentProfiles updated while preserving plugins & serverId.
        let updated_raw = fs::read_to_string(&paseo_cfg_path).unwrap();
        let updated: serde_json::Value = serde_json::from_str(&updated_raw).unwrap();
        assert_eq!(updated["plugins"]["my-plugin"]["enabled"], true);
        assert_eq!(updated["daemon"]["serverId"], "srv_test_123");
        let profiles = updated["daemon"]["agentProfiles"]
            .as_array()
            .expect("agentProfiles array");
        assert_eq!(profiles.len(), 2);
        assert_eq!(r1.profiles_synced, 2);
        assert_eq!(profiles[0]["id"], "agent_profile_orchestrator");

        // Second run must be idempotent.
        let r2 = reconcile_local_config(agents_dir, &home, &fleet_json, "host-a")
            .expect("second reconcile_local_config");
        assert_eq!(r2.instructions_ok, r1.instructions_ok);
        assert_eq!(r2.skills_linked, r1.skills_linked);
        assert_eq!(r2.profiles_synced, r1.profiles_synced);
    }

    #[test]
    fn sync_tools_all_formats_and_modes() {
        let tmp = TempDir::new("sync-tools");
        let agents_dir = tmp.path().join("agents");
        let home = tmp.path().join("home");
        fs::create_dir_all(agents_dir.join("tools")).unwrap();
        fs::create_dir_all(&home).unwrap();

        fs::write(agents_dir.join("tools/hcurl"), "#!/bin/sh\necho ok\n").unwrap();

        // Pre-seed json-merge and toml-merge targets.
        let jm_path = home.join(".config/jm/cfg.json");
        fs::create_dir_all(jm_path.parent().unwrap()).unwrap();
        fs::write(&jm_path, r#"{"keep": true, "override": "old"}"#).unwrap();

        let tm_path = home.join(".config/tm/cfg.toml");
        fs::create_dir_all(tm_path.parent().unwrap()).unwrap();
        fs::write(&tm_path, "# comment\nkeep = 1\nflag = true\n").unwrap();

        let fleet_json = serde_json::json!({
            "tools": {
                "hcurl": {
                    "hosts": "all",
                    "files": [
                        {
                            "target": "~/.local/bin/hcurl",
                            "format": "file",
                            "source": "tools/hcurl",
                            "mode": "0755"
                        }
                    ]
                },
                "txt": {
                    "hosts": ["host-a"],
                    "files": [
                        {
                            "target": "~/.config/txt/note.txt",
                            "format": "text",
                            "content": "default",
                            "hostOverrides": { "host-a": "hello host-a" }
                        }
                    ]
                },
                "js": {
                    "hosts": "all",
                    "files": [
                        {
                            "target": "~/.config/js/cfg.json",
                            "format": "json",
                            "mode": "0644",
                            "content": { "a": 1 },
                            "hostOverrides": { "host-a": { "b": 2 } }
                        }
                    ]
                },
                "jm": {
                    "hosts": "all",
                    "files": [
                        {
                            "target": "~/.config/jm/cfg.json",
                            "format": "json-merge",
                            "content": { "override": "new" }
                        }
                    ]
                },
                "tm": {
                    "hosts": "all",
                    "files": [
                        {
                            "target": "~/.config/tm/cfg.toml",
                            "format": "toml-merge",
                            "mode": "0600",
                            "content": { "flag": false, "extra": "v" }
                        }
                    ]
                },
                "traw": {
                    "hosts": "all",
                    "files": [
                        {
                            "target": "~/.config/traw/cfg.toml",
                            "format": "toml",
                            "content": { "items": ["a", "b"], "n": 42 }
                        }
                    ]
                },
                "skip-me": {
                    "hosts": ["host-b"],
                    "files": [
                        {
                            "target": "~/.config/skip/file.txt",
                            "format": "text",
                            "content": "nope"
                        }
                    ]
                }
            }
        });

        let mut warnings = Vec::new();
        let count = sync_tools(&agents_dir, &home, &fleet_json, "host-a", &mut warnings);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert_eq!(count, 6);

        let hcurl_mode = fs::metadata(home.join(".local/bin/hcurl")).unwrap().permissions().mode() & 0o777;
        assert_eq!(hcurl_mode, 0o755);
        assert_eq!(
            fs::read_to_string(home.join(".config/txt/note.txt")).unwrap(),
            "hello host-a\n"
        );
        let js: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(home.join(".config/js/cfg.json")).unwrap())
                .unwrap();
        assert_eq!(js, serde_json::json!({ "a": 1, "b": 2 }));

        let jm: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&jm_path).unwrap()).unwrap();
        assert_eq!(jm, serde_json::json!({ "keep": true, "override": "new" }));

        let tm_raw = fs::read_to_string(&tm_path).unwrap();
        assert!(tm_raw.contains("# comment"));
        assert!(tm_raw.contains("keep = 1"));
        assert!(tm_raw.contains("flag = false"));
        assert!(tm_raw.contains("extra = \"v\""));
        assert_eq!(fs::metadata(&tm_path).unwrap().permissions().mode() & 0o777, 0o600);

        let traw_raw = fs::read_to_string(home.join(".config/traw/cfg.toml")).unwrap();
        assert!(traw_raw.contains("items = [\"a\", \"b\"]"));
        assert!(traw_raw.contains("n = 42"));
        assert!(!home.join(".config/skip/file.txt").exists());

        // Probe tools against what we just synced.
        fs::write(
            agents_dir.join("fleet.json"),
            serde_json::to_string_pretty(&fleet_json).unwrap(),
        )
        .unwrap();
        let probed = probe_tools(&home, &agents_dir);
        assert_eq!(probed["hcurl"].status, "ok");
        assert_eq!(probed["js"].status, "ok");
        assert_eq!(probed["jm"].status, "ok");
        assert_eq!(probed["tm"].status, "ok");
        assert_eq!(probed["traw"].status, "ok");
        assert_eq!(probed["skip-me"].status, "missing");
    }

    #[test]
    fn sha256_matches_standard_vector() {
        assert_eq!(
            probe::sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("host-a"), "'host-a'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }
}
