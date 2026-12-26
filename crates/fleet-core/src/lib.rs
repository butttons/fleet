pub mod doctor;
pub mod manifest;
pub mod types;

pub use doctor::{
    DEFAULT_UPGRADE_TOOLS, DoctorHostState, DoctorShellState, SECRETS_BACKUP_MAX_AGE_HOURS,
    SecretsBackupState, VaultBackupState, default_backup_state_path, evaluate_backup_staleness,
    evaluate_doctor, is_upgrade_tool, load_backup_state, save_backup_state,
};
pub use manifest::{
    Account, FleetConfig, GitConfig, GitSigningConfig, GitUserConfig, Host, HostPaseoMeta,
    KeyMeta, PaseoAdapter, Paths, Profile, Project, ProjectInstance, SecretItem,
    SecretsConfig, ShellConfig, SkillsConfig, ToolConfig, ToolFile, ToolUninstall,
    ToolUpgrade, Vault, VaultBackupConfig,
    VersionsConfig, expand_home_path, expected_project_dest, matches_host_scope,
    matches_mcp_host_scope, normalize_repo, parse_deadbolt_ref,
};
pub use types::{
    McpServerStatus, McpStatus, ObservedHost, ObservedPlugin, ObservedProject, RepoSignal,
    ToolProbeStatus,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "fleet-core-{prefix}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn synthetic_fleet_json() -> serde_json::Value {
        serde_json::json!({
            "skills": {
                "localOnly": ["private-ops"]
            },
            "tools": {
                "deadbolt": {
                    "hosts": "all",
                    "files": [
                        {
                            "target": "~/.config/deadbolt/config.toml",
                            "format": "toml-merge",
                            "mode": "0600",
                            "content": { "lock_on_sleep": false },
                            "hostOverrides": {
                                "host-a": { "unlock_method": "touch-id" }
                            }
                        }
                    ]
                },
                "sim": {
                    "hosts": ["host-a", "host-c"],
                    "files": [
                        {
                            "target": "~/.config/sim/hosts.json",
                            "format": "json",
                            "content": []
                        }
                    ]
                }
            },
            "versions": {
                "harnesses": { "paseo": "0.22.4", "pi": "1.10.0" },
                "tools": { "tape": "0.3.0", "deadbolt": "0.1.0" }
            },
            "harness": {
                "pi": {},
                "agy": {},
                "claude": {},
                "paseo": {}
            },
            "profiles": {
                "worker": {
                    "name": "Worker",
                    "provider": "test",
                    "model": "test-model",
                    "notes": "General worker"
                }
            },
            "accounts": {
                "gh-alice": {
                    "service": "github",
                    "identity": "alice",
                    "host": "github.com"
                }
            },
            "hosts": {
                "host-a": {
                    "ssh": null,
                    "role": "cockpit",
                    "workDir": "/Users/alice/Work",
                    "harnesses": ["paseo", "pi"],
                    "profiles": ["worker"],
                    "accounts": { "gh": "gh-alice" }
                },
                "host-b": {
                    "ssh": "host-b",
                    "role": "sim host",
                    "aliases": ["sim-box"],
                    "workDir": "/Users/alice/agent",
                    "harnesses": ["paseo", "pi"],
                    "profiles": ["worker"],
                    "accounts": { "gh": "gh-alice" }
                },
                "host-c": {
                    "ssh": "host-c",
                    "role": "remote vm",
                    "workDir": "/root/code",
                    "harnesses": ["paseo", "pi"],
                    "profiles": ["worker"],
                    "accounts": {}
                }
            },
            "projectGroups": {
                "cockpit": ["host-a", "host-b"],
                "core": ["host-a", "host-b", "host-c"]
            },
            "projects": {
                "agents-docs": {
                    "repo": "acme/agents.dotfiles",
                    "group": "cockpit",
                    "role": "main",
                    "visibility": "private",
                    "hostPaths": {
                        "host-a": "/Users/alice/.agents",
                        "host-b": "personal/agents-docs"
                    }
                },
                "app": {
                    "repo": "org-a/app",
                    "group": "core",
                    "role": "deployed",
                    "visibility": "private",
                    "hostPaths": {
                        "host-a": "org-a/app",
                        "host-b": "org-a/app"
                    }
                },
                "tool": {
                    "repo": "acme/tool",
                    "group": "cockpit",
                    "extraHosts": ["host-c"],
                    "role": "main",
                    "visibility": "public",
                    "hostPaths": {}
                }
            }
        })
    }

    fn load_synthetic_fleet() -> FleetConfig {
        let dir = make_temp_dir("fixture");
        let path = dir.join("fleet.json");
        fs::write(
            &path,
            serde_json::to_string_pretty(&synthetic_fleet_json()).unwrap(),
        )
        .unwrap();
        let cfg = FleetConfig::load(&path).expect("load synthetic fleet.json");
        let _ = fs::remove_dir_all(&dir);
        cfg
    }

    #[test]
    fn loads_and_validates_synthetic_fleet_json() {
        let cfg = load_synthetic_fleet();

        assert_eq!(cfg.host_order, vec!["host-a", "host-b", "host-c"]);
        assert_eq!(cfg.project_order, vec!["agents-docs", "app", "tool"]);
        assert!(cfg.harness.contains_key("pi"));
        assert!(cfg.harness.contains_key("agy"));
        assert!(cfg.harness.contains_key("claude"));
        assert!(cfg.harness.contains_key("paseo"));

        let errors = cfg.validate();
        assert!(errors.is_empty(), "expected 0 validation errors, got: {errors:?}");

        let versions = cfg.pinned_versions();
        assert!(versions.contains_key("paseo"));
        assert!(versions.contains_key("pi"));
        assert!(versions.contains_key("tape"));
        assert!(versions.contains_key("deadbolt"));
    }

    #[test]
    fn loads_synthetic_secrets_json() {
        let dir = make_temp_dir("secrets");
        let path = dir.join("secrets.json");
        let content = serde_json::json!({
            "vaults": {
                "org-a": {
                    "vaultId": "v_org_a",
                    "hosts": ["host-a", "host-b"],
                    "description": "Org A secrets"
                },
                "personal": {
                    "vaultId": "v_personal",
                    "hosts": ["host-a"],
                    "description": "Personal secrets"
                }
            },
            "items": {
                "app-env": {
                    "vault": "org-a",
                    "mode": "env",
                    "description": "App environment",
                    "howToObtain": "Ask team admin",
                    "opSource": {},
                    "keys": ["API_KEY"]
                }
            }
        });
        fs::write(&path, serde_json::to_string_pretty(&content).unwrap()).unwrap();
        let scfg = SecretsConfig::load(&path).expect("load synthetic secrets.json");
        let _ = fs::remove_dir_all(&dir);

        assert!(scfg.vaults.contains_key("org-a"));
        assert!(scfg.vaults.contains_key("personal"));
        assert_eq!(scfg.item_order, vec!["app-env"]);
        assert_eq!(scfg.item_order.len(), scfg.items.len());
    }

    #[test]
    fn parses_skills_local_only() {
        let cfg = load_synthetic_fleet();
        let skills = cfg.skills.expect("skills config parsed");
        assert_eq!(skills.local_only, vec!["private-ops"]);
    }

    #[test]
    fn cockpit_host_prefers_role_and_falls_back_to_first() {
        let cfg = load_synthetic_fleet();
        assert_eq!(cfg.cockpit_host(), Some("host-a"));

        let dir = make_temp_dir("cockpit-fallback");
        let path = dir.join("fleet.json");
        let content = serde_json::json!({
            "hosts": {
                "host-x": { "role": "worker", "workDir": "/tmp/x" },
                "host-y": { "role": "builder", "workDir": "/tmp/y" }
            }
        });
        fs::write(&path, serde_json::to_string_pretty(&content).unwrap()).unwrap();
        let fallback_cfg = FleetConfig::load(&path).unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(fallback_cfg.cockpit_host(), Some("host-x"));
    }

    #[test]
    fn select_hosts_order_and_filter() {
        let cfg = load_synthetic_fleet();
        let all = cfg.select_hosts("").unwrap();
        let names: Vec<&str> = all.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, vec!["host-a", "host-b", "host-c"]);

        let subset = cfg.select_hosts("host-c, host-a").unwrap();
        let subset_names: Vec<&str> = subset.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(subset_names, vec!["host-a", "host-c"]);

        assert!(cfg.select_hosts("does-not-exist").is_err());
    }

    #[test]
    fn expected_project_dest_for_hosts() {
        let cfg = load_synthetic_fleet();
        let host_a = &cfg.hosts["host-a"];
        let host_b = &cfg.hosts["host-b"];
        let host_c = &cfg.hosts["host-c"];

        let agents_docs = &cfg.projects["agents-docs"];
        assert_eq!(
            expected_project_dest("agents-docs", agents_docs, host_a),
            "/Users/alice/.agents"
        );
        assert_eq!(
            expected_project_dest("agents-docs", agents_docs, host_b),
            "/Users/alice/agent/personal/agents-docs"
        );

        let app = &cfg.projects["app"];
        assert_eq!(
            expected_project_dest("app", app, host_a),
            "/Users/alice/Work/org-a/app"
        );
        assert_eq!(
            expected_project_dest("app", app, host_b),
            "/Users/alice/agent/org-a/app"
        );
        assert_eq!(
            expected_project_dest("app", app, host_c),
            "/root/code/app"
        );
    }

    #[test]
    fn project_hosts_merges_group_and_extra_hosts() {
        let cfg = load_synthetic_fleet();
        let tool = &cfg.projects["tool"];
        assert_eq!(cfg.project_hosts(tool), vec!["host-a", "host-b", "host-c"]);
    }

    #[test]
    fn normalize_repo_variants() {
        assert_eq!(normalize_repo("git@github.com:Org-A/app.git"), "org-a/app");
        assert_eq!(
            normalize_repo("https://github.com/acme/agents.dotfiles"),
            "acme/agents.dotfiles"
        );
        assert_eq!(
            normalize_repo("https://github.int.exe.xyz/AcmeOrg/service.git"),
            "acmeorg/service"
        );
        assert_eq!(
            normalize_repo("  ssh://git@github.int.exe.xyz/Org-A/toolkit.git  "),
            "org-a/toolkit"
        );
        assert_eq!(
            normalize_repo("https://gitlab.com/org/repo.git"),
            "org/repo"
        );
        assert_eq!(
            normalize_repo("git@git.acme.internal:platform/sub/service.git"),
            "platform/sub/service"
        );
        assert_eq!(normalize_repo(""), "");
    }

    #[test]
    fn resolve_local_host_explicit_fleet_rev_and_aliases() {
        let cfg = load_synthetic_fleet();
        let tmp = make_temp_dir("resolve");

        let (name, host) = cfg.resolve_local_host("host-b", &tmp).unwrap();
        assert_eq!(name, "host-b");
        assert_eq!(host.name, "host-b");
        assert!(cfg.resolve_local_host("nope", &tmp).is_err());

        let order: Vec<&str> = cfg.host_order.iter().map(String::as_str).collect();
        let (alias_name, alias_host) = cfg
            .match_hostname(&order, "SIM-BOX.local")
            .expect("alias matches case-insensitively against short hostname");
        assert_eq!(alias_name, "host-b");
        assert_eq!(alias_host.name, "host-b");

        fs::write(tmp.join(".fleet-rev"), r#"{"host":"host-c"}"#).unwrap();
        let (name, host) = cfg.resolve_local_host("", &tmp).unwrap();
        assert_eq!(name, "host-c");
        assert_eq!(host.name, "host-c");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn wire_types_round_trip_json() {
        let sig = RepoSignal {
            repo: "acme/agents.dotfiles".into(),
            branch: "main".into(),
            sha: "abc1234".into(),
            pushed_by: "host-a".into(),
            ts_ms: 1_700_000_000_000,
        };
        let sig_json = serde_json::to_string(&sig).unwrap();
        assert_eq!(serde_json::from_str::<RepoSignal>(&sig_json).unwrap(), sig);

        let mut versions = BTreeMap::new();
        versions.insert("paseo".into(), "0.22.4".into());
        let mut auth = BTreeMap::new();
        auth.insert("gh".into(), "ok".into());
        let mut services = BTreeMap::new();
        services.insert("paseo".into(), "active".into());

        let obs = ObservedHost {
            host: "host-c".into(),
            os: Some("linux".into()),
            agents_rev: "deadbeef".into(),
            shell: None,
            versions,
            auth,
            services,
            mcp: None,
            tools: BTreeMap::new(),
            plugins: vec![ObservedPlugin {
                name: "bg-watch".into(),
                status: "ok".into(),
                path: "/root/.paseo/plugins/bg-watch".into(),
            }],
            projects: vec![ObservedProject {
                name: "app".into(),
                dest: "/root/code/app".into(),
                is_git: true,
                origin: "git@github.com:org-a/app.git".into(),
                branch: "main".into(),
                dirty: false,
                head_sha: "1234567".into(),
            }],
            drift: vec![],
            updated_at_ms: 1_700_000_001_000,
        };
        let obs_json = serde_json::to_string(&obs).unwrap();
        assert_eq!(
            serde_json::from_str::<ObservedHost>(&obs_json).unwrap(),
            obs
        );
    }

    #[test]
    fn default_paths_under_home() {
        let paths = Paths::default();
        assert!(paths.agents_dir.ends_with(".agents"));
        assert!(paths.fleet_config.ends_with(".agents/fleet.json"));
        assert!(paths.secrets_config.ends_with(".agents/secrets.json"));
        assert!(paths.local_bin_dir.ends_with(".local/bin"));
        assert!(paths.fleet_data_dir.ends_with("fleet"));
    }

    #[test]
    fn parses_tools_and_matches_host_scope() {
        let cfg = load_synthetic_fleet();
        assert!(cfg.tools.contains_key("deadbolt"));
        assert!(cfg.tools.contains_key("sim"));

        let deadbolt = &cfg.tools["deadbolt"];
        assert!(matches_host_scope(Some(&deadbolt.hosts), "host-a"));
        assert!(matches_host_scope(Some(&deadbolt.hosts), "host-c"));
        assert_eq!(deadbolt.files[0].format, "toml-merge");
        assert!(deadbolt.files[0].host_overrides.contains_key("host-a"));

        let sim = &cfg.tools["sim"];
        assert!(matches_host_scope(Some(&sim.hosts), "host-a"));
        assert!(matches_host_scope(Some(&sim.hosts), "host-c"));
        assert!(!matches_host_scope(Some(&sim.hosts), "host-b"));

        assert!(!matches_host_scope(None, "host-a"));
        assert!(!matches_host_scope(Some(&serde_json::Value::Null), "host-a"));
        assert!(matches_host_scope(Some(&serde_json::json!("host-a")), "host-a"));
        assert!(!matches_host_scope(Some(&serde_json::json!("host-a")), "host-b"));

        assert!(cfg.raw.get("tools").and_then(|v| v.as_object()).is_some());
        assert!(cfg.raw["tools"].get("deadbolt").is_some());
        assert!(cfg.raw["tools"].get("sim").is_some());
    }

    #[test]
    fn validates_git_signing_host_keys() {
        let dir = make_temp_dir("git-test");
        let path = dir.join("fleet.json");
        let content = serde_json::json!({
            "hosts": {
                "node-a": {
                    "role": "dev",
                    "workDir": "/home/user/code",
                    "harnesses": ["agy"]
                }
            },
            "git": {
                "user": { "name": "Test User", "email": "user@example.com" },
                "signing": {
                    "enabled": true,
                    "defaultKey": "~/.ssh/default.pub",
                    "hostKeys": {
                        "node-a": "~/.ssh/a.pub",
                        "ghost": "~/.ssh/ghost.pub"
                    }
                }
            }
        });
        fs::write(&path, serde_json::to_string_pretty(&content).unwrap()).unwrap();
        let cfg = FleetConfig::load(&path).unwrap();
        let _ = fs::remove_dir_all(&dir);

        let git = cfg.git.as_ref().expect("git config parsed");
        assert_eq!(git.signing.as_ref().unwrap().format, "ssh");
        let errs = cfg.validate();
        assert!(
            errs.iter()
                .any(|e| e.contains("git.signing.hostKeys: unknown host 'ghost'")),
            "expected unknown host error, got: {errs:?}"
        );
    }

    #[test]
    fn loads_and_validates_example_manifests() {
        let examples_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples");
        for name in [
            "fleet.minimal.json",
            "fleet.multi-host.json",
            "fleet.full.json",
        ] {
            let path = examples_dir.join(name);
            let cfg = FleetConfig::load(&path)
                .unwrap_or_else(|e| panic!("failed to load {name}: {e:#}"));
            let errs = cfg.validate();
            assert!(
                errs.is_empty(),
                "expected {name} to have 0 validation errors, got: {errs:?}"
            );
        }
    }

    #[test]
    fn zero_hardcoding_synthetic_manifest_and_doctor() {
        let dir = make_temp_dir("zero-hardcoding");
        let fleet_path = dir.join("fleet.json");
        let secrets_path = dir.join("secrets.json");

        let fleet_json = serde_json::json!({
            "shell": {
                "default": "zsh",
                "framework": "oh-my-zsh",
                "theme": "minimal",
                "plugins": ["git"]
            },
            "versions": {
                "ades": { "acme-hub": "1.2.3" },
                "harnesses": { "acme-agent": "2.4.0" },
                "tools": { "acme-lint": "0.9.1" },
                "toolchains": { "zig": "0.14.0" },
                "toolsByOs": {
                    "darwin": { "brew": "4.4.0" },
                    "linux": { "systemd": "255" }
                },
                "versionArgs": {
                    "acme-lint": ["-v"]
                }
            },
            "harness": {
                "acme-hub": { "label": "Acme Hub" },
                "acme-agent": {
                    "label": "Acme Agent",
                    "instructionsTarget": "~/.acme-agent/INSTRUCTIONS.md",
                    "mcpTarget": "~/.acme-agent/mcp.json"
                }
            },
            "tools": {
                "acme-lint": {
                    "hosts": ["stage-a"],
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
                "acme-ops": {
                    "service": "acme-cloud",
                    "identity": "ops@acme.example",
                    "plan": "team"
                }
            },
            "hosts": {
                "stage-a": {
                    "ssh": null,
                    "role": "cockpit",
                    "icon": "custom-rack",
                    "workDir": "/srv/staging",
                    "harnesses": ["acme-hub", "acme-agent"],
                    "profiles": [],
                    "accounts": { "acme-agent": "acme-ops" }
                },
                "stage-b": {
                    "ssh": "stage-b",
                    "role": "worker",
                    "workDir": "/srv/staging",
                    "harnesses": ["acme-agent"],
                    "profiles": [],
                    "accounts": {}
                }
            },
            "projectGroups": {
                "staging": ["stage-a", "stage-b"]
            },
            "projects": {
                "acme-api": {
                    "repo": "https://git.acme.example/platform/acme-api.git",
                    "group": "staging",
                    "role": "main",
                    "visibility": "private"
                }
            }
        });
        fs::write(
            &fleet_path,
            serde_json::to_string_pretty(&fleet_json).unwrap(),
        )
        .unwrap();

        let secrets_json = serde_json::json!({
            "vaults": {
                "ops": {
                    "vaultId": "v_ops",
                    "hosts": ["stage-a", "stage-b"],
                    "description": "Operations vault"
                }
            },
            "items": {
                "acme-api": {
                    "vault": "ops",
                    "mode": "env",
                    "description": "API keys",
                    "howToObtain": "Ops admin",
                    "opSource": {},
                    "keys": ["ACME_TOKEN"]
                }
            }
        });
        fs::write(
            &secrets_path,
            serde_json::to_string_pretty(&secrets_json).unwrap(),
        )
        .unwrap();

        let cfg = FleetConfig::load(&fleet_path).unwrap();
        let scfg = SecretsConfig::load(&secrets_path).unwrap();
        assert!(cfg.validate().is_empty());
        assert!(scfg.vaults.contains_key("ops"));

        let darwin_targets = cfg.all_probe_targets("darwin");
        assert!(darwin_targets.contains(&("acme-hub".into(), vec!["--version".into()])));
        assert!(darwin_targets.contains(&("acme-agent".into(), vec!["--version".into()])));
        assert!(darwin_targets.contains(&("acme-lint".into(), vec!["-v".into()])));
        assert!(darwin_targets.contains(&("zig".into(), vec!["--version".into()])));
        assert!(darwin_targets.contains(&("brew".into(), vec!["--version".into()])));
        assert!(!darwin_targets.iter().any(|(k, _)| k == "systemd"));

        let mut states = BTreeMap::new();
        states.insert(
            "stage-a".into(),
            DoctorHostState {
                error: None,
                os: Some("darwin".into()),
                agents_rev: "aaa1111".into(),
                versions: BTreeMap::from([
                    ("acme-hub".into(), "1.2.3".into()),
                    ("acme-agent".into(), "2.4.0".into()),
                    ("acme-lint".into(), "0.9.1".into()),
                    ("zig".into(), "0.14.0".into()),
                    ("brew".into(), "4.4.0".into()),
                ]),
                auth: BTreeMap::from([("acme-agent".into(), "ok".into())]),
                services: BTreeMap::new(),
                tools: BTreeMap::from([(
                    "acme-lint".into(),
                    ToolProbeStatus {
                        status: "ok".into(),
                        detail: None,
                    },
                )]),
                drift: vec![],
                shell: Some(DoctorShellState {
                    default: Some("zsh".into()),
                    version: Some("5.9".into()),
                    theme: Some("minimal".into()),
                    plugins: vec!["git".into()],
                }),
            },
        );
        states.insert(
            "stage-b".into(),
            DoctorHostState {
                error: None,
                os: Some("linux".into()),
                agents_rev: "aaa1111".into(),
                versions: BTreeMap::from([
                    ("acme-agent".into(), "2.4.0".into()),
                    ("zig".into(), "0.14.0".into()),
                    ("systemd".into(), "255".into()),
                ]),
                auth: BTreeMap::new(),
                services: BTreeMap::new(),
                tools: BTreeMap::new(),
                drift: vec![],
                shell: Some(DoctorShellState {
                    default: Some("bash".into()),
                    version: Some("5.2".into()),
                    theme: None,
                    plugins: vec![],
                }),
            },
        );

        let alerts = evaluate_doctor(&cfg, &states, Some("aaa1111"), None);
        // Only bash != zsh should fire on stage-b; theme/plugins must NOT fire when login shell != zsh.
        assert_eq!(alerts, vec!["[stage-b] shell bash != configured zsh"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn expand_home_path_and_mcp_host_scope() {
        let home = PathBuf::from("/home/alice");
        assert_eq!(expand_home_path("~", &home), PathBuf::from("/home/alice"));
        assert_eq!(
            expand_home_path("~/.local/bin/tool", &home),
            PathBuf::from("/home/alice/.local/bin/tool")
        );
        assert_eq!(
            expand_home_path("/usr/local/bin/tool", &home),
            PathBuf::from("/usr/local/bin/tool")
        );
        assert_eq!(expand_home_path("tool", &home), PathBuf::from("tool"));

        // Omitted or null defaults to all hosts.
        assert!(matches_mcp_host_scope(None, "host-a"));
        assert!(matches_mcp_host_scope(Some(&serde_json::Value::Null), "host-a"));
        assert!(matches_mcp_host_scope(Some(&serde_json::json!("all")), "host-a"));
        assert!(matches_mcp_host_scope(Some(&serde_json::json!("host-a")), "host-a"));
        assert!(!matches_mcp_host_scope(Some(&serde_json::json!("host-a")), "host-b"));
        assert!(matches_mcp_host_scope(
            Some(&serde_json::json!(["host-a", "host-c"])),
            "host-c"
        ));
        assert!(!matches_mcp_host_scope(
            Some(&serde_json::json!(["host-a", "host-c"])),
            "host-b"
        ));
        // Empty host_name matches everything (unscoped fallback).
        assert!(matches_mcp_host_scope(Some(&serde_json::json!(["host-a"])), ""));
    }

    #[test]
    fn tool_upgrade_manifest_and_doctor_hint() {
        let dir = make_temp_dir("tool-upgrade");
        let manifest = serde_json::json!({
            "tools": {
                "zeta-cli": {
                    "hosts": "all",
                    "upgrade": {
                        "command": "curl -fsSL https://example.com/zeta/{{version}}/{{os}}-{{arch}} | sh",
                        "byOs": {
                            "darwin": "brew install acme/tap/zeta"
                        },
                        "latestCommand": "curl -fsSL https://example.com/zeta/latest | sh"
                    },
                    "uninstall": {
                        "command": "rm -f ~/.local/bin/zeta",
                        "byOs": {
                            "darwin": "brew uninstall acme/tap/zeta"
                        }
                    }
                },
                "alpha-cli": {
                    "hosts": ["host-a"],
                    "upgrade": {
                        "command": "echo install alpha {{version}}"
                    }
                },
                "static-only": {
                    "hosts": "all",
                    "files": []
                },
                "empty-upgrade": {
                    "hosts": "all",
                    "upgrade": {},
                    "uninstall": {}
                }
            },
            "versions": {
                "tools": {
                    "alpha-cli": "1.2.0",
                    "static-only": "0.5.0"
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
                }
            }
        });
        let fp = dir.join("fleet.json");
        fs::write(&fp, serde_json::to_string_pretty(&manifest).unwrap()).unwrap();
        let cfg = FleetConfig::load(&fp).unwrap();

        let zeta = &cfg.tools["zeta-cli"];
        assert!(zeta.files.is_empty());
        let zeta_up = zeta.upgrade.as_ref().unwrap();
        assert_eq!(
            zeta_up.command.as_deref(),
            Some("curl -fsSL https://example.com/zeta/{{version}}/{{os}}-{{arch}} | sh")
        );
        assert_eq!(
            zeta_up.by_os.get("darwin").map(String::as_str),
            Some("brew install acme/tap/zeta")
        );
        assert_eq!(
            zeta_up.latest_command.as_deref(),
            Some("curl -fsSL https://example.com/zeta/latest | sh")
        );

        let all_tools = cfg.upgrade_tools();
        let expected_prefix: Vec<String> = DEFAULT_UPGRADE_TOOLS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        assert_eq!(&all_tools[..expected_prefix.len()], expected_prefix.as_slice());
        assert_eq!(
            &all_tools[expected_prefix.len()..],
            &["alpha-cli".to_string(), "zeta-cli".to_string()]
        );

        assert!(cfg.is_upgrade_tool_for("pi"));
        assert!(cfg.is_upgrade_tool_for("alpha-cli"));
        assert!(cfg.is_upgrade_tool_for("zeta-cli"));
        assert!(!cfg.is_upgrade_tool_for("static-only"));
        assert!(!cfg.is_upgrade_tool_for("empty-upgrade"));
        assert!(!cfg.is_upgrade_tool_for("nonexistent"));

        let zeta_uninst = zeta.uninstall.as_ref().unwrap();
        assert_eq!(zeta_uninst.command.as_deref(), Some("rm -f ~/.local/bin/zeta"));
        assert_eq!(
            zeta_uninst.by_os.get("darwin").map(String::as_str),
            Some("brew uninstall acme/tap/zeta")
        );
        assert_eq!(cfg.uninstall_tools(), vec!["zeta-cli".to_string()]);
        assert!(cfg.is_uninstall_tool_for("zeta-cli"));
        assert!(!cfg.is_uninstall_tool_for("alpha-cli"));
        assert!(!cfg.is_uninstall_tool_for("empty-upgrade"));
        assert!(!cfg.is_uninstall_tool_for("pi"));

        let mut states = BTreeMap::new();
        states.insert(
            "host-a".to_string(),
            DoctorHostState {
                error: None,
                os: Some("linux".into()),
                agents_rev: "aaa1111".into(),
                versions: BTreeMap::from([
                    ("alpha-cli".into(), "1.1.0".into()),
                    ("static-only".into(), "0.4.0".into()),
                ]),
                auth: BTreeMap::new(),
                services: BTreeMap::new(),
                tools: BTreeMap::new(),
                drift: vec![],
                shell: None,
            },
        );

        let alerts = evaluate_doctor(&cfg, &states, Some("aaa1111"), None);
        assert!(alerts.contains(&"[host-a] alpha-cli 1.1.0 != pinned 1.2.0 -> run: fleet upgrade --host host-a --only alpha-cli".to_string()));
        assert!(alerts.contains(&"[host-a] static-only 0.4.0 != pinned 0.5.0".to_string()));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn vault_backup_config_deserialization_and_deadbolt_ref_parse() {
        let dir = make_temp_dir("vault-backup");
        let path = dir.join("secrets.json");
        let json = serde_json::json!({
            "vaults": {
                "org-a": {
                    "vaultId": "v_org_a",
                    "hosts": ["host-a"],
                    "description": "Org A",
                    "backup": {
                        "opVault": "backup-org-a",
                        "tokenRef": "deadbolt://control/op-backup/org_a_token"
                    }
                },
                "plain": {
                    "vaultId": "v_plain",
                    "hosts": ["host-a"],
                    "description": "No backup"
                }
            },
            "items": {}
        });
        fs::write(&path, serde_json::to_string_pretty(&json).unwrap()).unwrap();
        let scfg = SecretsConfig::load(&path).unwrap();
        let _ = fs::remove_dir_all(&dir);

        let backup = scfg.vaults["org-a"].backup.as_ref().expect("backup present");
        assert_eq!(backup.op_vault, "backup-org-a");
        assert_eq!(backup.token_ref, "deadbolt://control/op-backup/org_a_token");
        assert!(scfg.vaults["plain"].backup.is_none());

        assert_eq!(
            parse_deadbolt_ref(&backup.token_ref),
            Some(("control", "op-backup", "org_a_token"))
        );
        assert_eq!(parse_deadbolt_ref("op://vault/item/field"), None);
        assert_eq!(parse_deadbolt_ref("deadbolt://only/two"), None);
        assert_eq!(parse_deadbolt_ref("deadbolt://a/b/c/d"), None);
        assert_eq!(parse_deadbolt_ref("deadbolt://a//c"), None);
    }

    #[test]
    fn backup_state_round_trip_and_staleness_threshold() {
        let dir = make_temp_dir("backup-state");
        let state_path = dir.join("state").join("secrets-backup.json");
        assert!(load_backup_state(&state_path).unwrap().is_none());

        let now = chrono::DateTime::parse_from_rfc3339("2026-12-20T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let fresh_ts = (now - chrono::Duration::hours(120)).to_rfc3339();
        let stale_ts = (now - chrono::Duration::hours(169)).to_rfc3339();

        let state = SecretsBackupState {
            last_backup_at: fresh_ts.clone(),
            vaults: BTreeMap::from([(
                "org-a".to_string(),
                VaultBackupState {
                    last_backup_at: fresh_ts.clone(),
                    backed_up: 3,
                    unchanged: 7,
                },
            )]),
        };
        save_backup_state(&state_path, &state).unwrap();
        let loaded = load_backup_state(&state_path).unwrap().expect("saved state");
        assert_eq!(loaded, state);

        let secrets_path = dir.join("secrets.json");
        let scfg_json = serde_json::json!({
            "vaults": {
                "org-a": {
                    "vaultId": "v_org_a",
                    "hosts": ["host-a"],
                    "description": "Org A",
                    "backup": {
                        "opVault": "backup-org-a",
                        "tokenRef": "deadbolt://control/op-backup/org_a_token"
                    }
                }
            },
            "items": {}
        });
        fs::write(&secrets_path, serde_json::to_string_pretty(&scfg_json).unwrap()).unwrap();
        let scfg = SecretsConfig::load(&secrets_path).unwrap();

        // Missing state -> stale (never)
        let msg = evaluate_backup_staleness(&scfg, "host-a", None, now, SECRETS_BACKUP_MAX_AGE_HOURS);
        assert_eq!(
            msg.as_deref(),
            Some("secrets cold backup stale (last: never) -> run: fleet secrets backup")
        );

        // Fresh state (5d old) -> None
        assert!(
            evaluate_backup_staleness(&scfg, "host-a", Some(&loaded), now, SECRETS_BACKUP_MAX_AGE_HOURS)
                .is_none()
        );

        // Stale state (>7d old) -> issue with days ago
        let mut stale_state = loaded.clone();
        stale_state.last_backup_at = stale_ts;
        let stale_msg = evaluate_backup_staleness(
            &scfg,
            "host-a",
            Some(&stale_state),
            now,
            SECRETS_BACKUP_MAX_AGE_HOURS,
        );
        assert_eq!(
            stale_msg.as_deref(),
            Some("secrets cold backup stale (last: 7d ago) -> run: fleet secrets backup")
        );

        // Unrelated host without backup vault or control vault -> None
        assert!(
            evaluate_backup_staleness(&scfg, "host-b", None, now, SECRETS_BACKUP_MAX_AGE_HOURS)
                .is_none()
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
