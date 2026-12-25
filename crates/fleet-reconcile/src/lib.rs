//! Local host reconciler, pure-Rust host probe, safe fast-forward git puller,
//! Paseo plugin syncer, and transparent `~/.local/bin/git` push-signal shim.

pub mod git;
pub mod paseo_plugins;
pub mod probe;
pub mod sync_local;
pub mod sync_remote;

pub use git::{
    GIT_SHIM_SCRIPT, PullOutcome, ShimStatus, cleanup_git_coauthor_artifacts, install_git_shim,
    pull_repo_ff_only, reconcile_git_identity,
};
pub use paseo_plugins::{PluginAction, PluginSyncSummary, reconcile_paseo_plugins};
pub use probe::{
    DeadboltStatus, ExpectedProject, LocalProbeResult, McpServerStatus, McpStatus, ProjectStatus,
    ShellStatus, ToolProbeStatus, probe_local_host, probe_mcp, probe_mcp_for_host, probe_tools,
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
    fn reconcile_git_identity_sets_signing_and_cleans_coauthor_artifacts() {
        let tmp = TempDir::new("git-identity");
        let fake_home = tmp.path().join("home");
        let ssh_dir = fake_home.join(".ssh");
        let env_dir = fake_home.join(".config/fleet");
        let bin_dir = fake_home.join(".local/bin");
        fs::create_dir_all(&ssh_dir).unwrap();
        fs::create_dir_all(&env_dir).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();

        let signing_key = ssh_dir.join("test_signing.pub");
        fs::write(&signing_key, "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAItest\n").unwrap();

        // Seed legacy co-author artifacts that must be cleaned up on sync.
        let env_path = env_dir.join("git-identity.env");
        fs::write(&env_path, "FLEET_COAUTHOR_AGY='agy <agy@example.com>'\n").unwrap();
        let legacy_shim = bin_dir.join("git");
        fs::write(
            &legacy_shim,
            "#!/usr/bin/env bash\n# fleet-reconcile\n# FLEET_COAUTHOR_AGY\n",
        )
        .unwrap();

        let mut host_keys = std::collections::BTreeMap::new();
        host_keys.insert("node-a".to_string(), "~/.ssh/test_signing.pub".to_string());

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
        };

        let warnings = reconcile_git_identity("node-a", &fake_home, &git_cfg).unwrap();
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert!(!env_path.exists(), "git-identity.env should be removed");
        assert!(!legacy_shim.exists(), "legacy co-author git shim should be removed");

        let gitconfig = fs::read_to_string(fake_home.join(".gitconfig")).unwrap();
        assert!(gitconfig.contains("Test User"));
        assert!(gitconfig.contains("user@example.com"));
        assert!(gitconfig.contains("format = ssh"));
        assert!(gitconfig.contains("gpgsign = true"));
        assert!(gitconfig.contains(&signing_key.to_string_lossy().to_string()));

        // Missing signing key on another host warns without failing.
        let warnings_b = reconcile_git_identity("node-b", &fake_home, &git_cfg).unwrap();
        assert_eq!(warnings_b.len(), 1);
        assert!(warnings_b[0].contains("missing.pub"));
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

        let agents_dir = tmp.path().join("agents");
        fs::create_dir_all(&agents_dir).unwrap();
        fs::write(
            agents_dir.join("fleet.json"),
            r#"{"versions":{"ades":{"paseo":"0.22.0"},"toolchains":{"gh":"2.0.0"}},"hosts":{"test-host":{"workDir":"/tmp","harnesses":["paseo"]}}}"#,
        )
        .unwrap();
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
        let probed = probe_tools(&home, &agents_dir, "host-a");
        assert_eq!(probed["hcurl"].status, "ok");
        assert_eq!(probed["js"].status, "ok");
        assert_eq!(probed["jm"].status, "ok");
        assert_eq!(probed["tm"].status, "ok");
        assert_eq!(probed["traw"].status, "ok");
        assert!(!probed.contains_key("skip-me"), "host-scoped tool must not report missing on other hosts");

        let probed_b = probe_tools(&home, &agents_dir, "host-b");
        assert_eq!(probed_b["skip-me"].status, "missing");
    }

    #[test]
    fn zero_hardcoding_synthetic_reconcile_and_probe() {
        let tmp = TempDir::new("zero-hardcoding");
        let root = tmp.path();
        let agents_dir = root.join("agents");
        let home = root.join("home");
        fs::create_dir_all(agents_dir.join("skills/acme-skill")).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::write(agents_dir.join("SYSTEM.md"), "# Acme System\n").unwrap();
        fs::write(
            agents_dir.join("mcp.json"),
            r#"{"mcpServers":{"acme-mcp":{"url":"https://mcp.acme.example/sse"}}}"#,
        )
        .unwrap();

        let fleet_json = serde_json::json!({
            "versions": {
                "ades": { "acme-hub": "1.2.3" },
                "harnesses": { "acme-agent": "2.4.0" },
                "tools": { "acme-lint": "0.9.1" },
                "toolchains": { "zig": "0.14.0" }
            },
            "harness": {
                "acme-hub": { "label": "Acme Hub" },
                "acme-agent": {
                    "label": "Acme Agent",
                    "instructionsTarget": "~/.acme-agent/INSTRUCTIONS.md",
                    "skillsTarget": "~/.acme-agent/skills",
                    "mcpTarget": "~/.acme-agent/mcp.json",
                    "mcpFormat": "json"
                }
            },
            "tools": {
                "acme-lint": {
                    "hosts": ["node-a"],
                    "files": [
                        {
                            "target": "~/.config/acme-lint/config.json",
                            "format": "json",
                            "content": { "strict": true }
                        }
                    ]
                }
            },
            "accounts": {
                "acme-acct": {
                    "service": "acme-cloud",
                    "identity": "ops@acme.example",
                    "plan": "enterprise"
                }
            },
            "hosts": {
                "node-a": {
                    "ssh": null,
                    "role": "cockpit",
                    "workDir": "/tmp/acme-work",
                    "harnesses": ["acme-hub", "acme-agent"],
                    "profiles": [],
                    "accounts": { "acme-agent": "acme-acct" }
                }
            },
            "projectGroups": {
                "staging": ["node-a"]
            },
            "projects": {
                "acme-service": {
                    "repo": "acme/acme-service",
                    "group": "staging",
                    "role": "main",
                    "visibility": "private"
                }
            }
        });
        fs::write(
            agents_dir.join("fleet.json"),
            serde_json::to_string_pretty(&fleet_json).unwrap(),
        )
        .unwrap();

        let report = reconcile_local_config(&agents_dir, &home, &fleet_json, "node-a").unwrap();
        assert!(report.warnings.is_empty(), "warnings: {:?}", report.warnings);
        assert_eq!(report.instructions_ok, 1);
        assert_eq!(report.skills_linked, 1);
        assert_eq!(report.mcp_synced, 1);
        assert_eq!(report.tools_synced, 1);

        assert!(home.join(".acme-agent/INSTRUCTIONS.md").is_symlink());
        assert!(home.join(".acme-agent/skills/acme-skill").is_symlink());
        assert!(home.join(".acme-agent/mcp.json").is_file());
        assert!(home.join(".config/acme-lint/config.json").is_file());

        let probed_tools = probe_tools(&home, &agents_dir, "node-a");
        assert_eq!(probed_tools["acme-lint"].status, "ok");

        let probed_mcp = probe_mcp(&home, &agents_dir, "/usr/bin:/bin");
        assert!(probed_mcp.servers.contains_key("acme-mcp"));
        assert_eq!(
            probed_mcp.servers["acme-mcp"].harnesses.get("acme-agent").map(String::as_str),
            Some("enabled")
        );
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

    #[test]
    fn portable_mcp_sync_and_host_scoped_probing() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new("portable-mcp");
        let root = tmp.path();
        let agents_dir = root.join("agents");
        let home = root.join("home");
        let local_bin = home.join(".local/bin");
        let custom_bin = home.join("bin");
        fs::create_dir_all(&agents_dir).unwrap();
        fs::create_dir_all(&local_bin).unwrap();
        fs::create_dir_all(&custom_bin).unwrap();

        // Create synthetic executable binaries in ~/.local/bin and ~/bin.
        let bare_exe = local_bin.join("acme-bare-mcp");
        fs::write(&bare_exe, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&bare_exe, fs::Permissions::from_mode(0o755)).unwrap();

        let tilde_exe = custom_bin.join("acme-tilde-mcp");
        fs::write(&tilde_exe, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&tilde_exe, fs::Permissions::from_mode(0o755)).unwrap();

        // Non-executable file must fail binOk.
        let non_exec = custom_bin.join("not-exec-mcp");
        fs::write(&non_exec, "not executable\n").unwrap();
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).unwrap();

        let mcp_json = serde_json::json!({
            "mcpServers": {
                "bare-srv": {
                    "command": "acme-bare-mcp",
                    "args": ["mcp", "~/data/store"]
                },
                "tilde-srv": {
                    "command": "~/bin/acme-tilde-mcp",
                    "args": ["--stdio"]
                },
                "host-a-only": {
                    "hosts": ["host-a"],
                    "command": "acme-bare-mcp",
                    "args": ["only-a"]
                },
                "bad-perm": {
                    "command": "~/bin/not-exec-mcp"
                },
                "http-srv": {
                    "url": "https://mcp.acme.example/http"
                }
            }
        });
        fs::write(
            agents_dir.join("mcp.json"),
            serde_json::to_string_pretty(&mcp_json).unwrap(),
        )
        .unwrap();

        let fleet_json = serde_json::json!({
            "harness": {
                "pi": { "mcpTarget": "~/.pi/agent/mcp.json" },
                "agy": { "mcpTarget": "~/.gemini/config/mcp_config.json", "mcpFormat": "agy" },
                "claude": { "mcpTarget": "~/.claude.json", "mcpFormat": "claude" }
            },
            "hosts": {
                "host-a": {
                    "role": "cockpit",
                    "workDir": "/tmp/work",
                    "harnesses": ["pi", "agy", "claude"]
                },
                "host-b": {
                    "role": "worker",
                    "workDir": "/tmp/work",
                    "harnesses": ["pi", "agy"]
                }
            }
        });
        fs::write(
            agents_dir.join("fleet.json"),
            serde_json::to_string_pretty(&fleet_json).unwrap(),
        )
        .unwrap();

        // Pre-seed ~/.claude.json with a stale server to verify claude is synced on host-a
        // and completely ignored on host-b (where claude is not in hosts.host-b.harnesses).
        fs::write(
            home.join(".claude.json"),
            r#"{"mcpServers":{"host-a-only":{"command":"acme-bare-mcp"}}}"#,
        )
        .unwrap();

        // Sync as host-a.
        let rep_a = reconcile_local_config(&agents_dir, &home, &fleet_json, "host-a").unwrap();
        assert_eq!(rep_a.mcp_synced, 5);

        // Verify pi received a rendered JSON file (not symlink) with expanded paths & stripped "hosts".
        let pi_mcp_path = home.join(".pi/agent/mcp.json");
        assert!(
            !fs::symlink_metadata(&pi_mcp_path).unwrap().file_type().is_symlink(),
            "pi mcp.json should be rendered when paths/hosts are transformed"
        );
        let pi_val: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&pi_mcp_path).unwrap()).unwrap();
        assert_eq!(
            pi_val["mcpServers"]["bare-srv"]["command"],
            bare_exe.to_string_lossy().as_ref()
        );
        assert_eq!(
            pi_val["mcpServers"]["bare-srv"]["args"][1],
            home.join("data/store").to_string_lossy().as_ref()
        );
        assert_eq!(
            pi_val["mcpServers"]["tilde-srv"]["command"],
            tilde_exe.to_string_lossy().as_ref()
        );
        assert!(pi_val["mcpServers"]["host-a-only"].get("hosts").is_none());

        // Verify probe on host-a sees all 5 servers and all 3 harnesses.
        let path_env = format!("{}:/usr/bin:/bin", local_bin.display());
        let probed_a = probe_mcp_for_host(&home, &agents_dir, "host-a", &path_env);
        assert!(probed_a.servers["bare-srv"].bin_ok);
        assert!(probed_a.servers["tilde-srv"].bin_ok);
        assert!(probed_a.servers["host-a-only"].bin_ok);
        assert!(!probed_a.servers["bad-perm"].bin_ok);
        assert!(probed_a.servers["http-srv"].bin_ok);
        assert!(probed_a.servers["bare-srv"].harnesses.contains_key("claude"));
        assert!(probed_a.servers["bare-srv"].harnesses.contains_key("pi"));
        assert!(probed_a.servers["bare-srv"].harnesses.contains_key("agy"));

        // Now sync as host-b: host-a-only must be excluded, and claude must NOT be touched or probed.
        let claude_before = fs::read_to_string(home.join(".claude.json")).unwrap();
        let rep_b = reconcile_local_config(&agents_dir, &home, &fleet_json, "host-b").unwrap();
        assert_eq!(rep_b.mcp_synced, 4);
        assert_eq!(
            fs::read_to_string(home.join(".claude.json")).unwrap(),
            claude_before,
            "claude config must not be modified on hosts without claude harness"
        );

        let pi_val_b: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&pi_mcp_path).unwrap()).unwrap();
        assert!(pi_val_b["mcpServers"].get("host-a-only").is_none());

        let probed_b = probe_mcp_for_host(&home, &agents_dir, "host-b", &path_env);
        assert!(
            !probed_b.servers.contains_key("host-a-only"),
            "host-scoped server must not appear on other hosts even if stale in ~/.claude.json"
        );
        assert!(
            !probed_b.servers["bare-srv"].harnesses.contains_key("claude"),
            "disabled harness must not be reported in probe output"
        );
        assert!(probed_b.servers["bare-srv"].bin_ok);
        assert!(probed_b.servers["tilde-srv"].bin_ok);
        assert!(!probed_b.servers["bad-perm"].bin_ok);
    }
}
