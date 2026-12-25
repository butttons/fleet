use anyhow::{Context, Result, anyhow};
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Canonical filesystem locations under `~/.agents`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    pub agents_dir: PathBuf,
    pub fleet_config: PathBuf,
    pub secrets_config: PathBuf,
    pub local_bin_dir: PathBuf,
    pub fleet_data_dir: PathBuf,
}

impl Default for Paths {
    fn default() -> Self {
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let agents_dir = home.join(".agents");
        let fleet_config = agents_dir.join("fleet.json");
        let secrets_config = agents_dir.join("secrets.json");
        let local_bin_dir = home.join(".local").join("bin");
        let fleet_data_dir = std::env::var_os("XDG_DATA_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local").join("share"))
            .join("fleet");
        Self {
            agents_dir,
            fleet_config,
            secrets_config,
            local_bin_dir,
            fleet_data_dir,
        }
    }
}

/// Pinned ADE, harness, tool, toolchain, and per-OS versions from `fleet.json`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct VersionsConfig {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ades: BTreeMap<String, String>,
    #[serde(default)]
    pub harnesses: BTreeMap<String, String>,
    #[serde(default)]
    pub tools: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub toolchains: BTreeMap<String, String>,
    #[serde(
        default,
        rename = "toolsByOs",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub tools_by_os: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(
        default,
        rename = "versionArgs",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub version_args: BTreeMap<String, Vec<String>>,
}

fn normalize_os_key(os: &str) -> String {
    match os.trim().to_ascii_lowercase().as_str() {
        "macos" => "darwin".to_string(),
        other => other.to_string(),
    }
}

impl VersionsConfig {
    /// Returns the CLI arguments used to query the version of `tool`.
    ///
    /// Respects per-tool `versionArgs` overrides in `fleet.json`, falling back to
    /// a tiny built-in exception map for non-standard flags and `["--version"]` otherwise.
    pub fn version_args_for(&self, tool: &str) -> Vec<String> {
        if let Some(args) = self.version_args.get(tool)
            && !args.is_empty()
        {
            return args.clone();
        }
        match tool {
            "go" => vec!["version".to_string()],
            "rex" => vec!["--version".to_string()],
            "tmux" | "ssh" => vec!["-V".to_string()],
            _ => vec!["--version".to_string()],
        }
    }

    /// Merges pinned versions from `ades`, `harnesses`, `tools`, `toolchains`,
    /// and (when `os` is non-empty) `toolsByOs[os]`.
    pub fn pinned_versions_for_os(&self, os: &str) -> BTreeMap<String, String> {
        let mut merged = BTreeMap::new();
        for map in [&self.ades, &self.harnesses, &self.tools, &self.toolchains] {
            for (k, v) in map {
                merged.insert(k.clone(), v.clone());
            }
        }
        let norm_os = normalize_os_key(os);
        if !norm_os.is_empty() {
            for (os_key, os_map) in &self.tools_by_os {
                if normalize_os_key(os_key) == norm_os {
                    for (k, v) in os_map {
                        merged.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        merged
    }

    /// Returns sorted `(binary, version_args)` pairs for all tools declared in
    /// `ades`, `harnesses`, `tools`, `toolchains`, and `toolsByOs[os]`.
    pub fn all_probe_targets(&self, os: &str) -> Vec<(String, Vec<String>)> {
        let mut names = BTreeSet::new();
        for map in [&self.ades, &self.harnesses, &self.tools, &self.toolchains] {
            for k in map.keys() {
                names.insert(k.clone());
            }
        }
        let norm_os = normalize_os_key(os);
        if !norm_os.is_empty() {
            for (os_key, os_map) in &self.tools_by_os {
                if normalize_os_key(os_key) == norm_os {
                    for k in os_map.keys() {
                        names.insert(k.clone());
                    }
                }
            }
        } else {
            for os_map in self.tools_by_os.values() {
                for k in os_map.keys() {
                    names.insert(k.clone());
                }
            }
        }
        names
            .into_iter()
            .map(|name| {
                let args = self.version_args_for(&name);
                (name, args)
            })
            .collect()
    }
}

/// Optional declarative `shell` section in `fleet.json`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct ShellConfig {
    #[serde(default)]
    pub default: String,
    #[serde(default)]
    pub framework: String,
    #[serde(default)]
    pub theme: String,
    #[serde(default)]
    pub plugins: Vec<String>,
    #[serde(rename = "autoUpdate", default, skip_serializing_if = "Option::is_none")]
    pub auto_update: Option<bool>,
}

/// Optional Paseo UI metadata for a profile.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct PaseoAdapter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

/// Canonical agent profile in `fleet.json`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Profile {
    pub name: String,
    pub provider: String,
    pub model: String,
    pub notes: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(
        rename = "systemPrompt",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<BTreeMap<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paseo: Option<PaseoAdapter>,
}

/// Account entry in `fleet.json`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Account {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    pub identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

/// Secret reference specification in `fleet.json`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct SecretSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(
        rename = "keychainService",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub keychain_service: Option<String>,
    #[serde(rename = "vmEnvFile", default, skip_serializing_if = "Option::is_none")]
    pub vm_env_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault: Option<String>,
    #[serde(rename = "vaultId", default, skip_serializing_if = "Option::is_none")]
    pub vault_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    #[serde(rename = "itemId", default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(default)]
    pub fields: Vec<String>,
}

/// Points to a secret ID and field name on a host.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct HostSecretRef {
    pub id: String,
    pub field: String,
}

/// Optional Paseo serverId and peers metadata for a host.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct HostPaseoMeta {
    #[serde(rename = "serverId", default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<String>,
    #[serde(default)]
    pub peers: Vec<String>,
}

/// Fleet host entry in `fleet.json`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Host {
    #[serde(skip)]
    pub name: String,
    #[serde(default)]
    pub ssh: Option<String>,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(rename = "workDir", default)]
    pub work_dir: String,
    #[serde(default)]
    pub harnesses: Vec<String>,
    #[serde(default)]
    pub profiles: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paseo: Option<HostPaseoMeta>,
    #[serde(default)]
    pub accounts: BTreeMap<String, Option<String>>,
    #[serde(default)]
    pub secrets: BTreeMap<String, HostSecretRef>,
    #[serde(rename = "exeGateway", default)]
    pub exe_gateway: bool,
    #[serde(rename = "piRoam", default)]
    pub pi_roam: bool,
}

impl Host {
    /// Returns true if this host enables the given harness name.
    pub fn has_harness(&self, name: &str) -> bool {
        self.harnesses.iter().any(|h| h == name)
    }
}

/// Named sub-instance of a project in `fleet.json`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ProjectInstance {
    pub host: String,
    pub path: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    let opt = Option::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

/// Project entry in `fleet.json`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Project {
    #[serde(default)]
    pub group: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default)]
    pub visibility: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(rename = "extraHosts", default)]
    pub extra_hosts: Vec<String>,
    #[serde(rename = "hostPaths", default)]
    pub host_paths: BTreeMap<String, String>,
    #[serde(default)]
    pub instances: BTreeMap<String, ProjectInstance>,
}

/// Describes one declaratively managed file for a CLI tool in `fleet.json`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ToolFile {
    pub target: String,
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosts: Option<serde_json::Value>,
    #[serde(
        rename = "hostOverrides",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub host_overrides: BTreeMap<String, serde_json::Value>,
}

/// Optional declarative upgrade configuration for a CLI tool in `fleet.json`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolUpgrade {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(
        rename = "byOs",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub by_os: BTreeMap<String, String>,
    #[serde(
        rename = "latestCommand",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub latest_command: Option<String>,
}

impl ToolUpgrade {
    /// Returns true if at least one upgrade command template is configured.
    pub fn has_command(&self) -> bool {
        self.command
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || self
                .latest_command
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || self.by_os.values().any(|s| !s.trim().is_empty())
    }
}

/// Optional declarative uninstall configuration for a CLI tool in `fleet.json`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolUninstall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(
        rename = "byOs",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub by_os: BTreeMap<String, String>,
}

impl ToolUninstall {
    /// Returns true if at least one uninstall command template is configured.
    pub fn has_command(&self) -> bool {
        self.command
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || self.by_os.values().any(|s| !s.trim().is_empty())
    }
}

/// Describes a declaratively managed CLI tool in `fleet.json`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ToolConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub hosts: serde_json::Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<ToolFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upgrade: Option<ToolUpgrade>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uninstall: Option<ToolUninstall>,
}

/// Expand a leading `~` or `~/` against `home`.
pub fn expand_home_path(raw: &str, home: &Path) -> PathBuf {
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

/// Reports whether `host_name` is included in a host scope (`"all"`, a host name string, or an array of host names).
pub fn matches_host_scope(scope: Option<&serde_json::Value>, host_name: &str) -> bool {
    match scope {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::String(s)) => s == "all" || s == host_name,
        Some(serde_json::Value::Array(arr)) => {
            arr.iter().any(|v| v.as_str() == Some(host_name))
        }
        _ => false,
    }
}

/// Reports whether an MCP server entry applies to `host_name`.
///
/// An omitted or `null` `hosts` field defaults to all hosts for backwards compatibility.
/// When `host_name` is empty, returns `true`.
pub fn matches_mcp_host_scope(scope: Option<&serde_json::Value>, host_name: &str) -> bool {
    if host_name.is_empty() {
        return true;
    }
    match scope {
        None | Some(serde_json::Value::Null) => true,
        Some(_) => matches_host_scope(scope, host_name),
    }
}

const SAFE_SECRET_KEYS: &[&str] = &[
    "provider",
    "account",
    "keychainService",
    "vmEnvFile",
    "vault",
    "vaultId",
    "item",
    "itemId",
    "fields",
];

/// Declarative git user identity in `fleet.json`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct GitUserConfig {
    pub name: String,
    pub email: String,
}

fn default_signing_format() -> String {
    "ssh".to_string()
}

/// Declarative per-host git commit signing settings in `fleet.json`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct GitSigningConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_signing_format")]
    pub format: String,
    #[serde(rename = "defaultKey", default, skip_serializing_if = "Option::is_none")]
    pub default_key: Option<String>,
    #[serde(rename = "hostKeys", default, skip_serializing_if = "BTreeMap::is_empty")]
    pub host_keys: BTreeMap<String, String>,
}

/// Optional declarative `git` section in `fleet.json`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct GitConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<GitUserConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing: Option<GitSigningConfig>,
}

/// Optional declarative `skills` section in `fleet.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillsConfig {
    #[serde(default, rename = "localOnly")]
    pub local_only: Vec<String>,
}

/// Represents `~/.agents/fleet.json` with preserved host/project order and raw JSON.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct FleetConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<ShellConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tools: BTreeMap<String, ToolConfig>,
    #[serde(
        default,
        rename = "toolsLocalOnly",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub tools_local_only: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<GitConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<SkillsConfig>,
    #[serde(default)]
    pub versions: VersionsConfig,
    #[serde(default)]
    pub harness: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
    #[serde(default)]
    pub accounts: BTreeMap<String, Account>,
    #[serde(default)]
    pub secrets: BTreeMap<String, SecretSpec>,
    #[serde(rename = "projectGroups", default)]
    pub project_groups: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub projects: BTreeMap<String, Project>,
    #[serde(default)]
    pub hosts: BTreeMap<String, Host>,

    #[serde(skip)]
    pub host_order: Vec<String>,
    #[serde(skip)]
    pub project_order: Vec<String>,
    #[serde(skip)]
    pub raw: serde_json::Value,
}

impl FleetConfig {
    /// Load and parse `fleet.json` from `path`.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let data = fs::read_to_string(path)
            .with_context(|| format!("read {}", path.display()))?;
        let mut cfg: FleetConfig = serde_json::from_str(&data)
            .with_context(|| format!("parse {}", path.display()))?;
        cfg.raw = serde_json::from_str(&data)
            .with_context(|| format!("parse raw {}", path.display()))?;
        cfg.host_order = ordered_object_keys(&data, "hosts");
        cfg.project_order = ordered_object_keys(&data, "projects");
        for (name, host) in cfg.hosts.iter_mut() {
            host.name = name.clone();
        }
        Ok(cfg)
    }

    /// Returns a copy of raw `fleet.json` with `secrets` restricted to safe metadata keys.
    /// Other top-level keys (including `tools`) pass through unchanged.
    pub fn sanitize_fleet_raw(&self) -> serde_json::Value {
        let Some(raw_obj) = self.raw.as_object() else {
            return serde_json::Value::Object(serde_json::Map::new());
        };
        let mut out = raw_obj.clone();
        let mut clean_secrets = serde_json::Map::new();
        if let Some(raw_secrets) = raw_obj.get("secrets").and_then(|v| v.as_object()) {
            for (sid, meta) in raw_secrets {
                let Some(meta_obj) = meta.as_object() else {
                    continue;
                };
                let mut entry = serde_json::Map::new();
                for &sk in SAFE_SECRET_KEYS {
                    if let Some(val) = meta_obj.get(sk) {
                        entry.insert(sk.to_string(), val.clone());
                    }
                }
                clean_secrets.insert(sid.clone(), serde_json::Value::Object(entry));
            }
        }
        out.insert("secrets".to_string(), serde_json::Value::Object(clean_secrets));
        serde_json::Value::Object(out)
    }

    /// Merges cross-platform pinned versions (`ades`, `harnesses`, `tools`, `toolchains`).
    pub fn pinned_versions(&self) -> BTreeMap<String, String> {
        self.versions.pinned_versions_for_os("")
    }

    /// Merges pinned versions including `toolsByOs[os]`.
    pub fn pinned_versions_for_os(&self, os: &str) -> BTreeMap<String, String> {
        self.versions.pinned_versions_for_os(os)
    }

    /// Returns all supported upgrade tools: built-in `DEFAULT_UPGRADE_TOOLS` followed
    /// by any declarative `tools.<name>` with an `upgrade` block (sorted, deduplicated).
    pub fn upgrade_tools(&self) -> Vec<String> {
        let mut out: Vec<String> = crate::doctor::DEFAULT_UPGRADE_TOOLS
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let mut seen: BTreeSet<String> = out.iter().cloned().collect();
        for (name, tool) in &self.tools {
            if tool.upgrade.as_ref().is_some_and(ToolUpgrade::has_command)
                && seen.insert(name.clone())
            {
                out.push(name.clone());
            }
        }
        out
    }

    /// Returns true if `tool` is either a built-in upgrade tool or a declarative
    /// `tools.<name>` with an `upgrade` block.
    pub fn is_upgrade_tool_for(&self, tool: &str) -> bool {
        crate::doctor::DEFAULT_UPGRADE_TOOLS.contains(&tool)
            || self
                .tools
                .get(tool)
                .and_then(|t| t.upgrade.as_ref())
                .is_some_and(ToolUpgrade::has_command)
    }

    /// Returns all declarative `tools.<name>` entries that define an `uninstall` block (sorted).
    pub fn uninstall_tools(&self) -> Vec<String> {
        self.tools
            .iter()
            .filter(|(_, tool)| {
                tool.uninstall
                    .as_ref()
                    .is_some_and(ToolUninstall::has_command)
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Returns true if `tool` has a declarative `tools.<name>.uninstall` block with a command.
    pub fn is_uninstall_tool_for(&self, tool: &str) -> bool {
        self.tools
            .get(tool)
            .and_then(|t| t.uninstall.as_ref())
            .is_some_and(ToolUninstall::has_command)
    }

    /// Returns all probe targets `(binary, version_args)` for `os`, unioning
    /// `versions.*` categories with all `hosts.<h>.harnesses` keys.
    pub fn all_probe_targets(&self, os: &str) -> Vec<(String, Vec<String>)> {
        let mut names: BTreeSet<String> = self
            .versions
            .all_probe_targets(os)
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        for host in self.hosts.values() {
            for h in &host.harnesses {
                if !h.is_empty() {
                    names.insert(h.clone());
                }
            }
        }
        names
            .into_iter()
            .map(|name| {
                let args = self.versions.version_args_for(&name);
                (name, args)
            })
            .collect()
    }

    /// Resolves a human-readable account label for a host and slot (used in doctor hints).
    pub fn resolve_account_label(&self, host: &Host, slot: &str) -> String {
        let Some(Some(acc_id)) = host.accounts.get(slot) else {
            return String::new();
        };
        if acc_id.is_empty() {
            return String::new();
        }
        if let Some(acc) = self.accounts.get(acc_id) {
            if !acc.identity.is_empty() {
                let mut label = acc.identity.clone();
                if slot == "pi" && host.exe_gateway {
                    label.push_str(" (+ exe-gw)");
                } else if let Some(plan) = acc.plan.as_deref().filter(|s| !s.is_empty()) {
                    label.push_str(&format!(" [{plan}]"));
                }
                return label;
            }
        }
        acc_id.clone()
    }

    /// Returns the ordered list of target host names for a project.
    pub fn project_hosts(&self, proj: &Project) -> Vec<String> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        if let Some(group_hosts) = self.project_groups.get(&proj.group) {
            for h in group_hosts {
                if seen.insert(h.clone()) {
                    out.push(h.clone());
                }
            }
        }
        for h in &proj.extra_hosts {
            if seen.insert(h.clone()) {
                out.push(h.clone());
            }
        }
        out
    }

    /// Returns the union of all project names and project instance names.
    pub fn known_projects_and_instances(&self) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        for (pname, proj) in &self.projects {
            names.insert(pname.clone());
            for iname in proj.instances.keys() {
                names.insert(iname.clone());
            }
        }
        names
    }

    /// Returns hosts matching a comma-separated filter, or all hosts in manifest order.
    pub fn select_hosts(&self, filter: &str) -> Result<Vec<Host>> {
        let order: Vec<&str> = if !self.host_order.is_empty() {
            self.host_order.iter().map(String::as_str).collect()
        } else {
            self.hosts.keys().map(String::as_str).collect()
        };

        if filter.trim().is_empty() {
            let mut res = Vec::with_capacity(order.len());
            for name in order {
                if let Some(h) = self.hosts.get(name) {
                    let mut h = h.clone();
                    h.name = name.to_string();
                    res.push(h);
                }
            }
            return Ok(res);
        }

        let wanted: BTreeSet<&str> = filter
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();

        let mut res = Vec::new();
        for name in &order {
            if wanted.contains(name)
                && let Some(h) = self.hosts.get(*name)
            {
                let mut h = h.clone();
                h.name = (*name).to_string();
                res.push(h);
            }
        }

        if res.is_empty() {
            return Err(anyhow!(
                "Unknown host(s): {}. Valid: {}",
                filter,
                order.join(", ")
            ));
        }
        Ok(res)
    }

    /// Returns the host with `role == "cockpit"`, falling back to the first host key.
    pub fn cockpit_host(&self) -> Option<&str> {
        let order: Vec<&str> = if !self.host_order.is_empty() {
            self.host_order.iter().map(String::as_str).collect()
        } else {
            self.hosts.keys().map(String::as_str).collect()
        };
        order
            .iter()
            .copied()
            .find(|name| self.hosts.get(*name).is_some_and(|h| h.role == "cockpit"))
            .or_else(|| order.first().copied())
    }

    pub(crate) fn match_hostname(&self, order: &[&str], hostname: &str) -> Option<(String, Host)> {
        let short = hostname
            .split('.')
            .next()
            .unwrap_or(hostname)
            .trim()
            .to_lowercase();
        if let Some(h) = self.hosts.get(&short) {
            let mut h = h.clone();
            h.name = short.clone();
            return Some((short, h));
        }
        for name in order {
            if let Some(h) = self.hosts.get(*name)
                && (h.aliases.iter().any(|a| a.eq_ignore_ascii_case(&short))
                    || h.hostname.as_deref().is_some_and(|hn| {
                        let hn_short = hn.split('.').next().unwrap_or(hn);
                        hn.eq_ignore_ascii_case(hostname.trim())
                            || hn_short.eq_ignore_ascii_case(&short)
                    }))
            {
                let mut h = h.clone();
                h.name = (*name).to_string();
                return Some(((*name).to_string(), h));
            }
        }
        None
    }

    /// Resolves which host key corresponds to the current machine.
    ///
    /// Resolution order:
    /// 1. `explicit` argument
    /// 2. `<agents_dir>/.fleet-rev` JSON `{"host": "..."}`
    /// 3. OS hostname (short lowercased, matching host key or `aliases` case-insensitively)
    /// 4. First host whose `workDir` parent equals `$HOME`
    /// 5. Fallback: first host with `ssh == None`, else first host in `host_order`
    pub fn resolve_local_host(&self, explicit: &str, agents_dir: &Path) -> Result<(String, Host)> {
        let order: Vec<&str> = if !self.host_order.is_empty() {
            self.host_order.iter().map(String::as_str).collect()
        } else {
            self.hosts.keys().map(String::as_str).collect()
        };

        if !explicit.is_empty() {
            if let Some(h) = self.hosts.get(explicit) {
                let mut h = h.clone();
                h.name = explicit.to_string();
                return Ok((explicit.to_string(), h));
            }
            return Err(anyhow!(
                "Unknown host for --as: {}. Valid: {}",
                explicit,
                order.join(", ")
            ));
        }

        let rev_path = agents_dir.join(".fleet-rev");
        if let Ok(content) = fs::read_to_string(&rev_path)
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&content)
            && let Some(host_name) = val.get("host").and_then(|v| v.as_str())
            && !host_name.is_empty()
            && let Some(h) = self.hosts.get(host_name)
        {
            let mut h = h.clone();
            h.name = host_name.to_string();
            return Ok((host_name.to_string(), h));
        }

        if let Some(hn) = local_hostname()
            && let Some(matched) = self.match_hostname(&order, &hn)
        {
            return Ok(matched);
        }

        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from) {
            for name in &order {
                if let Some(h) = self.hosts.get(*name)
                    && !h.work_dir.is_empty()
                    && Path::new(&h.work_dir).parent() == Some(home.as_path())
                {
                    let mut h = h.clone();
                    h.name = (*name).to_string();
                    return Ok(((*name).to_string(), h));
                }
            }
        }

        for name in &order {
            if let Some(h) = self.hosts.get(*name)
                && h.ssh.is_none()
            {
                let mut h = h.clone();
                h.name = (*name).to_string();
                return Ok(((*name).to_string(), h));
            }
        }

        if let Some(name) = order.first()
            && let Some(h) = self.hosts.get(*name)
        {
            let mut h = h.clone();
            h.name = (*name).to_string();
            return Ok(((*name).to_string(), h));
        }

        Err(anyhow!("no hosts defined in fleet.json"))
    }

    /// Validates referential integrity of `fleet.json`.
    pub fn validate(&self) -> Vec<String> {
        let mut errors = Vec::new();

        if let Some(raw_profiles) = self.raw.get("profiles").and_then(|v| v.as_object()) {
            let mut keys: Vec<&String> = raw_profiles.keys().collect();
            keys.sort();
            for pkey in keys {
                let pv = &raw_profiles[pkey];
                let Some(p) = pv.as_object() else {
                    errors.push(format!("profiles.{pkey}: must be an object"));
                    continue;
                };
                for req in ["name", "provider", "model", "notes"] {
                    let valid = match p.get(req).and_then(|v| v.as_str()) {
                        Some(s) => req == "notes" || !s.is_empty(),
                        None => false,
                    };
                    if !valid {
                        errors.push(format!(
                            "profiles.{pkey}.{req}: required string missing or invalid"
                        ));
                    }
                }
                for opt in ["mode", "thinking", "systemPrompt"] {
                    if let Some(v) = p.get(opt)
                        && !v.is_string()
                    {
                        errors.push(format!("profiles.{pkey}.{opt}: must be a string"));
                    }
                }
                if let Some(v) = p.get("options")
                    && !v.is_object()
                {
                    errors.push(format!("profiles.{pkey}.options: must be an object"));
                }
                if let Some(v) = p.get("paseo") {
                    if let Some(pa) = v.as_object() {
                        for k in ["id", "icon", "color"] {
                            if let Some(kv) = pa.get(k)
                                && !kv.is_string()
                            {
                                errors.push(format!("profiles.{pkey}.paseo.{k}: must be a string"));
                            }
                        }
                    } else {
                        errors.push(format!("profiles.{pkey}.paseo: must be an object"));
                    }
                }
            }
        }

        let host_order: Vec<&str> = if !self.host_order.is_empty() {
            self.host_order.iter().map(String::as_str).collect()
        } else {
            self.hosts.keys().map(String::as_str).collect()
        };
        let raw_hosts = self.raw.get("hosts").and_then(|v| v.as_object());

        for hname in host_order {
            let Some(h) = self.hosts.get(hname) else {
                continue;
            };
            for p in &h.profiles {
                if !self.profiles.contains_key(p) {
                    errors.push(format!("hosts.{hname}.profiles: unknown profile '{p}'"));
                }
            }
            if let Some(raw_h) = raw_hosts
                .and_then(|m| m.get(hname))
                .and_then(|v| v.as_object())
                && let Some(pm) = raw_h.get("paseo")
                && !pm.is_null()
            {
                if let Some(pm_obj) = pm.as_object() {
                    if let Some(peers) = pm_obj.get("peers").and_then(|v| v.as_array()) {
                        for peer_val in peers {
                            let peer = peer_val.as_str().unwrap_or("");
                            if !self.hosts.contains_key(peer) {
                                errors.push(format!(
                                    "hosts.{hname}.paseo.peers: unknown host '{peer}'"
                                ));
                            } else if peer == hname {
                                errors.push(format!(
                                    "hosts.{hname}.paseo.peers: cannot peer with self"
                                ));
                            }
                        }
                    }
                } else {
                    errors.push(format!("hosts.{hname}.paseo: must be an object"));
                }
            }
            for (slot, acc_opt) in &h.accounts {
                if let Some(acc_id) = acc_opt
                    && !self.accounts.contains_key(acc_id)
                {
                    errors.push(format!(
                        "hosts.{hname}.accounts.{slot}: unknown account '{acc_id}'"
                    ));
                }
            }
            for (slot, sref) in &h.secrets {
                match self.secrets.get(&sref.id) {
                    None => errors.push(format!(
                        "hosts.{hname}.secrets.{slot}: unknown secret '{}'",
                        sref.id
                    )),
                    Some(sec) => {
                        if !sec.fields.iter().any(|f| f == &sref.field) {
                            errors.push(format!(
                                "hosts.{hname}.secrets.{slot}: unknown field '{}' on secret '{}'",
                                sref.field, sref.id
                            ));
                        }
                    }
                }
            }
        }

        for (gname, members) in &self.project_groups {
            for m in members {
                if !self.hosts.contains_key(m) {
                    errors.push(format!("projectGroups.{gname}: unknown host '{m}'"));
                }
            }
        }

        let project_order: Vec<&str> = if !self.project_order.is_empty() {
            self.project_order.iter().map(String::as_str).collect()
        } else {
            self.projects.keys().map(String::as_str).collect()
        };

        for pname in project_order {
            let Some(proj) = self.projects.get(pname) else {
                continue;
            };
            if !self.project_groups.contains_key(&proj.group) {
                errors.push(format!(
                    "projects.{pname}.group: unknown projectGroup '{}'",
                    proj.group
                ));
            }
            for eh in &proj.extra_hosts {
                if !self.hosts.contains_key(eh) {
                    errors.push(format!("projects.{pname}.extraHosts: unknown host '{eh}'"));
                }
            }
            for hp in proj.host_paths.keys() {
                if !self.hosts.contains_key(hp) {
                    errors.push(format!("projects.{pname}.hostPaths: unknown host '{hp}'"));
                }
            }
            for (iname, inst) in &proj.instances {
                if !self.hosts.contains_key(&inst.host) {
                    errors.push(format!(
                        "projects.{pname}.instances.{iname}: unknown host '{}'",
                        inst.host
                    ));
                }
            }
        }

        if let Some(git) = &self.git
            && let Some(signing) = &git.signing
        {
            for hk in signing.host_keys.keys() {
                if !self.hosts.contains_key(hk) {
                    errors.push(format!("git.signing.hostKeys: unknown host '{hk}'"));
                }
            }
        }

        errors
    }
}

/// Deadbolt vault entry in `secrets.json`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Vault {
    #[serde(rename = "vaultId")]
    pub vault_id: String,
    pub hosts: Vec<String>,
    pub description: String,
}

/// Describes an individual environment key in `secrets.json`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct KeyMeta {
    pub what: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub obtain: Option<String>,
    #[serde(rename = "usedIn", default)]
    pub used_in: Vec<String>,
}

/// Secret item entry in `secrets.json`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SecretItem {
    pub vault: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(rename = "targetFile", default, skip_serializing_if = "Option::is_none")]
    pub target_file: Option<String>,
    pub mode: String,
    pub description: String,
    #[serde(rename = "usedIn", default)]
    pub used_in: Vec<String>,
    #[serde(rename = "howToObtain")]
    pub how_to_obtain: String,
    #[serde(rename = "keyMeta", default)]
    pub key_meta: BTreeMap<String, KeyMeta>,
    #[serde(rename = "opSource")]
    pub op_source: serde_json::Value,
    #[serde(default)]
    pub extends: Vec<String>,
    #[serde(rename = "extendsKeys", default)]
    pub extends_keys: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub keys: Vec<String>,
    #[serde(default)]
    pub plain: BTreeMap<String, String>,
}

/// Represents `~/.agents/secrets.json` with preserved item order and raw JSON.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SecretsConfig {
    #[serde(default)]
    pub vaults: BTreeMap<String, Vault>,
    #[serde(default)]
    pub items: BTreeMap<String, SecretItem>,

    #[serde(skip)]
    pub item_order: Vec<String>,
    #[serde(skip)]
    pub raw: serde_json::Value,
}

impl SecretsConfig {
    /// Load and parse `secrets.json` from `path`.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let data = fs::read_to_string(path)
            .with_context(|| format!("read {}", path.display()))?;
        let mut cfg: SecretsConfig = serde_json::from_str(&data)
            .with_context(|| format!("parse {}", path.display()))?;
        cfg.raw = serde_json::from_str(&data)
            .with_context(|| format!("parse raw {}", path.display()))?;
        cfg.item_order = ordered_object_keys(&data, "items");
        Ok(cfg)
    }
}

/// Returns the expected filesystem path for a project on a given host.
pub fn expected_project_dest(name: &str, proj: &Project, host: &Host) -> String {
    let home = host.home.as_deref().filter(|s| !s.is_empty());
    let expand = |p: &str| -> String {
        if let Some(h) = home {
            if let Some(rest) = p.strip_prefix("~/") {
                return format!("{}/{}", h.trim_end_matches('/'), rest);
            } else if p == "~" {
                return h.to_string();
            }
        }
        p.to_string()
    };

    let rel = proj
        .host_paths
        .get(&host.name)
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(name);
    let expanded_rel = expand(rel);
    if expanded_rel.starts_with('/') || Path::new(&expanded_rel).is_absolute() {
        return expanded_rel;
    }
    let base_raw = if !host.work_dir.is_empty() {
        expand(&host.work_dir)
    } else if let Some(h) = home {
        h.to_string()
    } else {
        String::new()
    };
    let base = base_raw.trim_end_matches('/');
    let rel_clean = expanded_rel.trim_start_matches('/');
    if base.is_empty() {
        rel_clean.to_string()
    } else {
        format!("{base}/{rel_clean}")
    }
}

/// Extracts `owner/repo` (or nested `group/subgroup/repo`) in lowercase from any
/// `scheme://[user@]host[:port]/owner/repo(.git)` or `user@host:owner/repo(.git)` remote URL.
pub fn normalize_repo(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();

    let path_part = if let Some(scheme_idx) = lower.find("://") {
        let after_scheme = &lower[scheme_idx + 3..];
        let Some(slash_idx) = after_scheme.find('/') else {
            return String::new();
        };
        let host_part = &after_scheme[..slash_idx];
        if host_part.is_empty() {
            return String::new();
        }
        &after_scheme[slash_idx + 1..]
    } else if let Some(at_idx) = lower.find('@') {
        let after_at = &lower[at_idx + 1..];
        let Some(colon_idx) = after_at.find(':') else {
            return String::new();
        };
        if colon_idx == 0 {
            return String::new();
        }
        &after_at[colon_idx + 1..]
    } else {
        return String::new();
    };

    let clean = path_part.trim_matches('/');
    let clean = clean.strip_suffix(".git").unwrap_or(clean);
    let clean = clean.trim_matches('/');
    let parts: Vec<&str> = clean.split('/').collect();
    if parts.len() >= 2 && parts.iter().all(|p| !p.is_empty()) {
        parts.join("/")
    } else {
        String::new()
    }
}

fn local_hostname() -> Option<String> {
    if let Ok(hn) = std::env::var("HOSTNAME")
        && !hn.trim().is_empty()
    {
        return Some(hn.trim().to_string());
    }
    if let Ok(out) = Command::new("hostname").output()
        && out.status.success()
    {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }
    if let Ok(s) = fs::read_to_string("/etc/hostname") {
        let s = s.trim().to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

/// Extracts the insertion-ordered keys of a top-level JSON object field.
fn ordered_object_keys(json: &str, field: &str) -> Vec<String> {
    struct KeysVisitor;
    impl<'de> Visitor<'de> for KeysVisitor {
        type Value = Vec<String>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut keys = Vec::new();
            while let Some((k, _)) = map.next_entry::<String, de::IgnoredAny>()? {
                keys.push(k);
            }
            Ok(keys)
        }
    }

    struct KeysSeed;
    impl<'de> DeserializeSeed<'de> for KeysSeed {
        type Value = Vec<String>;

        fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            deserializer.deserialize_map(KeysVisitor)
        }
    }

    struct RootSeed<'a>(&'a str);
    impl<'de, 'a> Visitor<'de> for RootSeed<'a> {
        type Value = Vec<String>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a root JSON object")
        }

        fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut found = Vec::new();
            while let Some(k) = map.next_key::<String>()? {
                if k == self.0 {
                    found = map.next_value_seed(KeysSeed)?;
                } else {
                    let _: de::IgnoredAny = map.next_value()?;
                }
            }
            Ok(found)
        }
    }

    let mut de = serde_json::Deserializer::from_str(json);
    de.deserialize_map(RootSeed(field)).unwrap_or_default()
}
