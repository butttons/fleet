use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::doctor::DoctorShellState;

/// Signal emitted when a repository branch is pushed on a fleet host.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RepoSignal {
    pub repo: String,
    pub branch: String,
    pub sha: String,
    pub pushed_by: String,
    pub ts_ms: i64,
}

/// Observed state of a single plugin installation on a host.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ObservedPlugin {
    pub name: String,
    pub status: String,
    pub path: String,
}

/// Observed state of a single project checkout on a host.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ObservedProject {
    pub name: String,
    pub dest: String,
    pub is_git: bool,
    pub origin: String,
    pub branch: String,
    pub dirty: bool,
    pub head_sha: String,
}

/// Normalized per-harness status for one MCP server.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct McpServerStatus {
    pub transport: String,
    #[serde(rename = "binOk")]
    pub bin_ok: bool,
    #[serde(default)]
    pub harnesses: BTreeMap<String, String>,
}

/// MCP probe section matching `ui/src/domain.ts`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct McpStatus {
    #[serde(default)]
    pub servers: BTreeMap<String, McpServerStatus>,
}

/// Config sync status for one managed tool on a host.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ToolProbeStatus {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Observed mesh/telemetry snapshot of a fleet host.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ObservedHost {
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    pub agents_rev: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<DoctorShellState>,
    pub versions: BTreeMap<String, String>,
    pub auth: BTreeMap<String, String>,
    pub services: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpStatus>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tools: BTreeMap<String, ToolProbeStatus>,
    pub plugins: Vec<ObservedPlugin>,
    pub projects: Vec<ObservedProject>,
    pub drift: Vec<String>,
    pub updated_at_ms: i64,
}
