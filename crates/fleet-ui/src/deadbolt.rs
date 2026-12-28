use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::RwLock;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::snapshot::{FleetPaths, format_rfc3339_utc};

pub const DEADBOLT_CMD_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEADBOLT_SYNC_TIMEOUT: Duration = Duration::from_secs(45);
pub const DEADBOLT_MASKED_VALUE: &str = "••••••••";
const MAX_JSON_BODY: usize = 4 << 20;

static FIELD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9_-]{0,63}$").unwrap());
static NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9._-]{0,127}$").unwrap());
static TYPE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9-]{0,31}$").unwrap());
static TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9][a-zA-Z0-9._/-]{0,63}$").unwrap());
static SHOW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([a-z][a-z0-9_-]{0,63})\s{2,}(.*)$").unwrap());

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeadboltVaultStatus {
    pub name: String,
    pub id: String,
    pub devices: usize,
    pub peers_connected: usize,
    pub item_count: usize,
    pub is_default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeadboltItemSummary {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub item_type: String,
    pub tags: Vec<String>,
    pub field_count: usize,
    pub project: String,
    pub target_file: String,
    pub description: String,
    pub used_in: Vec<String>,
    pub how_to_obtain: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeadboltField {
    pub name: String,
    pub env_key: String,
    pub is_secret: bool,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeadboltProvenance {
    pub description: String,
    pub used_in: Vec<String>,
    pub how_to_obtain: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeadboltItemDetail {
    pub vault: String,
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub item_type: String,
    pub tags: Vec<String>,
    pub fields: Vec<DeadboltField>,
    pub provenance: DeadboltProvenance,
    pub last_activity: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct SecretsManifestMeta {
    #[serde(default)]
    items: HashMap<String, SecretsManifestItem>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SecretsManifestItem {
    #[serde(default)]
    vault: String,
    #[serde(default)]
    project: String,
    #[serde(default)]
    target_file: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    used_in: Vec<String>,
    #[serde(default)]
    how_to_obtain: String,
    #[serde(default)]
    keys: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadboltLsRow {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedShowItem {
    pub id: String,
    pub name: String,
    pub item_type: String,
    pub tags: Vec<String>,
    pub fields: Vec<DeadboltField>,
    pub description: String,
    pub used_in: Vec<String>,
    pub how_to_obtain: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeadboltSyncPeer {
    pub name: String,
    pub id: String,
    pub ok: bool,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub received: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeadboltSyncState {
    /// "up_to_date" | "drift" | "error" | "unknown"
    pub state: String,
    pub has_drift: bool,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_synced_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default)]
    pub peers_total: usize,
    #[serde(default)]
    pub peers_online: usize,
    #[serde(default)]
    pub parked_count: usize,
    #[serde(default)]
    pub sealed_count: usize,
    #[serde(default)]
    pub vault_errors: Vec<String>,
    #[serde(default)]
    pub peers: Vec<DeadboltSyncPeer>,
}

#[derive(Debug, Default)]
struct SyncTracker {
    last_synced_at: Option<String>,
    last_error: Option<String>,
    last_peers: Vec<DeadboltSyncPeer>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ParsedStatusJson {
    locked: bool,
    version: String,
    peers_total: usize,
    peers_online: usize,
    parked_count: usize,
    sealed_count: usize,
    vault_errors: Vec<String>,
}

#[derive(Clone)]
pub struct DeadboltState {
    paths: FleetPaths,
    sync_tracker: Arc<RwLock<SyncTracker>>,
}

impl DeadboltState {
    pub fn new(paths: FleetPaths) -> Arc<Self> {
        Arc::new(Self {
            paths,
            sync_tracker: Arc::new(RwLock::new(SyncTracker::default())),
        })
    }

    fn exe(&self) -> Result<PathBuf, String> {
        if let Some(bin) = &self.paths.deadbolt_bin
            && let Ok(meta) = std::fs::metadata(bin)
            && meta.is_file()
            && meta.permissions().mode() & 0o111 != 0
        {
            return Ok(bin.clone());
        }
        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let cand = dir.join("deadbolt");
                if let Ok(meta) = std::fs::metadata(&cand)
                    && meta.is_file()
                    && meta.permissions().mode() & 0o111 != 0
                {
                    return Ok(cand);
                }
            }
        }
        Err("deadbolt binary not found".to_string())
    }

    async fn run(
        &self,
        cmd_timeout: Duration,
        stdin_data: Option<&str>,
        args: &[&str],
    ) -> Result<(i32, String, String), String> {
        let bin = self.exe()?;
        let mut cmd = Command::new(bin);
        cmd.args(args);
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        cmd.kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        if let Some(data) = stdin_data
            && let Some(mut stdin) = child.stdin.take()
        {
            let _ = stdin.write_all(data.as_bytes()).await;
            let _ = stdin.shutdown().await;
        }

        let output = timeout(cmd_timeout, child.wait_with_output())
            .await
            .map_err(|_| "command timed out".to_string())?
            .map_err(|e| e.to_string())?;
        let code = output.status.code().unwrap_or(-1);
        Ok((
            code,
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ))
    }

    fn load_secrets_meta(&self) -> SecretsManifestMeta {
        let p = self.paths.agents_dir.join("secrets.json");
        std::fs::read_to_string(p)
            .ok()
            .and_then(|data| serde_json::from_str(&data).ok())
            .unwrap_or_default()
    }

    async fn default_vault(&self) -> Result<String, String> {
        let (code, out, stderr) = self.run(DEADBOLT_CMD_TIMEOUT, None, &["vault", "ls"]).await?;
        if code != 0 {
            return Err(stderr.trim().to_string());
        }
        let vaults = parse_vault_ls(&out);
        if let Some(v) = vaults.iter().find(|v| v.is_default) {
            return Ok(v.name.clone());
        }
        if let Some(v) = vaults.first() {
            return Ok(v.name.clone());
        }
        Err("no deadbolt vaults found".to_string())
    }

    async fn resolve_vault(&self, v: Option<&str>) -> Result<String, String> {
        let v = v.unwrap_or("").trim();
        if v.is_empty() {
            return self.default_vault().await;
        }
        if !NAME_RE.is_match(v) {
            return Err("invalid vault name".to_string());
        }
        Ok(v.to_string())
    }

    async fn last_activity_for_item(&self, vault: &str, name: &str, id: &str) -> String {
        let Ok((0, out, _)) = self
            .run(
                Duration::from_secs(5),
                None,
                &["activity", "--json", "--limit", "100"],
            )
            .await
        else {
            return String::new();
        };
        #[derive(Deserialize)]
        struct ActivityEntry {
            #[serde(default)]
            time: i64,
            #[serde(default)]
            items: Vec<ActivityItem>,
        }
        #[derive(Deserialize)]
        struct ActivityItem {
            #[serde(default)]
            vault: String,
            #[serde(default)]
            id: String,
            #[serde(default)]
            title: String,
        }
        for raw in out.lines() {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(entry) = serde_json::from_str::<ActivityEntry>(line) else {
                continue;
            };
            for it in entry.items {
                if it.vault != vault {
                    continue;
                }
                let name_match = !name.is_empty() && it.title == name;
                let id_match = !id.is_empty() && (it.id == id || it.id.starts_with(id));
                if (name_match || id_match) && entry.time > 0 {
                    return format_rfc3339_utc(entry.time);
                }
            }
        }
        String::new()
    }

    async fn resolve_item_target(&self, vault: &str, name: &str) -> Result<String, Response> {
        let (code, out, stderr) = self
            .run(DEADBOLT_CMD_TIMEOUT, None, &["-v", vault, "ls"])
            .await
            .map_err(|e| json_response(StatusCode::BAD_GATEWAY, json!({"error": e})))?;
        if code != 0 {
            return Err(deadbolt_cmd_error(code, &stderr, "failed to list items"));
        }
        let rows = parse_item_ls(&out);
        resolve_exact_item_id(&rows, name).ok_or_else(|| {
            json_response(
                StatusCode::NOT_FOUND,
                json!({"error": format!("item {name:?} not found in vault {vault:?}")}),
            )
        })
    }

    async fn set_field_stdin(
        &self,
        vault: &str,
        item: &str,
        field: &str,
        value: &str,
        is_secret: bool,
    ) -> Result<(), Response> {
        let spec = if is_secret {
            format!("{field}:secret=-")
        } else {
            format!("{field}=-")
        };
        let input = format!("{value}\n");
        let (code, _, stderr) = self
            .run(
                DEADBOLT_CMD_TIMEOUT,
                Some(&input),
                &["-v", vault, "set", item, &spec],
            )
            .await
            .map_err(|e| json_response(StatusCode::BAD_GATEWAY, json!({"error": e})))?;
        if code != 0 {
            return Err(deadbolt_cmd_error(code, &stderr, "failed to set field"));
        }
        Ok(())
    }
}

pub fn json_response(status: StatusCode, body: Value) -> Response {
    let mut resp = (status, axum::Json(body)).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn deadbolt_cmd_error(exit_code: i32, stderr: &str, fallback: &str) -> Response {
    let mut msg = stderr.trim();
    if msg.is_empty() {
        msg = fallback;
    }
    if let Some((first, _)) = msg.split_once('\n') {
        msg = first.trim();
    }
    match exit_code {
        3 => json_response(
            StatusCode::LOCKED,
            json!({"error": "deadbolt store is locked"}),
        ),
        4 => json_response(StatusCode::FORBIDDEN, json!({"error": msg})),
        _ => json_response(StatusCode::BAD_GATEWAY, json!({"error": msg})),
    }
}

fn now_rfc3339_utc() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format_rfc3339_utc(secs)
}

fn parse_status_json(output: &str) -> Option<ParsedStatusJson> {
    let v: Value = serde_json::from_str(output.trim()).ok()?;
    let st = v.get("status")?.as_object()?;
    let unlocked = st.get("unlocked").and_then(Value::as_bool).unwrap_or(false);
    let version = st
        .get("version")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let peers_total = st.get("peers").and_then(Value::as_u64).unwrap_or(0) as usize;
    let peers_online = st.get("peers_online").and_then(Value::as_u64).unwrap_or(0) as usize;

    let mut parked_count = 0usize;
    let mut sealed_count = 0usize;
    let mut vault_errors = Vec::new();

    if let Some(vaults) = v.get("vaults").and_then(Value::as_array) {
        for entry in vaults {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            if let Some(parked) = obj.get("parked").and_then(Value::as_array) {
                parked_count += parked.len();
            }
            if let Some(sealed) = obj.get("sealed").and_then(Value::as_u64) {
                sealed_count += sealed as usize;
            }
            if let Some(vobj) = obj.get("vault").and_then(Value::as_object)
                && let Some(err) = vobj
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                let name = vobj
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("vault");
                vault_errors.push(format!("{name}: {err}"));
            }
        }
    } else if let Some(vaults) = st.get("vaults").and_then(Value::as_array) {
        for vobj in vaults.iter().filter_map(Value::as_object) {
            if let Some(err) = vobj
                .get("error")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let name = vobj
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("vault");
                vault_errors.push(format!("{name}: {err}"));
            }
        }
    }

    Some(ParsedStatusJson {
        locked: !unlocked,
        version,
        peers_total,
        peers_online,
        parked_count,
        sealed_count,
        vault_errors,
    })
}

fn parse_sync_counts(status: &str) -> (Option<u64>, Option<u64>) {
    let mut sent = None;
    let mut received = None;
    let mut tokens = status.split_whitespace();
    while let Some(tok) = tokens.next() {
        if tok == "sent" {
            sent = tokens.next().and_then(|n| n.parse::<u64>().ok());
        } else if tok == "received" {
            received = tokens.next().and_then(|n| n.parse::<u64>().ok());
        }
    }
    (sent, received)
}

pub fn parse_sync_output(output: &str) -> Vec<DeadboltSyncPeer> {
    let mut peers = Vec::new();
    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let name = parts[0].trim().to_string();
        let id = parts[1].trim().to_string();
        let status = parts[2..].join(" ").trim().to_string();
        if name.is_empty() || status.is_empty() {
            continue;
        }
        let lower = status.to_ascii_lowercase();
        let ok = lower == "ok" || lower.starts_with("ok ");
        let (sent, received) = parse_sync_counts(&lower);
        let error = if ok {
            None
        } else {
            let trimmed = status
                .strip_prefix("error:")
                .or_else(|| status.strip_prefix("err:"))
                .or_else(|| status.strip_prefix("failed:"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&status);
            Some(trimmed.to_string())
        };
        peers.push(DeadboltSyncPeer {
            name,
            id,
            ok,
            status,
            sent,
            received,
            error,
        });
    }
    peers
}

pub fn format_sync_error(
    peers: &[DeadboltSyncPeer],
    stderr: &str,
    stdout: &str,
    fallback: &str,
) -> String {
    let failed: Vec<String> = peers
        .iter()
        .filter(|p| !p.ok)
        .map(|p| {
            let msg = p.error.as_deref().unwrap_or(&p.status);
            format!("{}: {msg}", p.name)
        })
        .collect();
    if !failed.is_empty() {
        return failed.join("; ");
    }
    for text in [stderr, stdout] {
        if let Some(line) = text.lines().map(str::trim).find(|l| !l.is_empty()) {
            return line.to_string();
        }
    }
    fallback.to_string()
}

fn compute_sync_state(
    locked: bool,
    peers_total: usize,
    peers_online: usize,
    parked_count: usize,
    sealed_count: usize,
    vault_errors: &[String],
    tracker: &SyncTracker,
) -> DeadboltSyncState {
    let offline_peers = peers_total.saturating_sub(peers_online);
    let has_drift = parked_count > 0
        || sealed_count > 0
        || !vault_errors.is_empty()
        || (peers_total > 0 && offline_peers > 0);
    let has_peer_err = tracker.last_peers.iter().any(|p| !p.ok);
    let effective_error = tracker.last_error.clone().or_else(|| {
        if has_peer_err {
            Some(format_sync_error(
                &tracker.last_peers,
                "",
                "",
                "peer sync failed",
            ))
        } else {
            None
        }
    });

    let (state, summary) = if locked {
        ("unknown".to_string(), "Locked".to_string())
    } else if let Some(ref err) = effective_error {
        ("error".to_string(), err.clone())
    } else if has_drift {
        let mut parts = Vec::new();
        if !vault_errors.is_empty() {
            parts.push(format!(
                "{} vault {}",
                vault_errors.len(),
                if vault_errors.len() == 1 {
                    "error"
                } else {
                    "errors"
                }
            ));
        }
        if parked_count > 0 {
            parts.push(format!("{parked_count} parked"));
        }
        if sealed_count > 0 {
            parts.push(format!("{sealed_count} sealed"));
        }
        if offline_peers > 0 {
            parts.push(format!(
                "{offline_peers} {} offline",
                if offline_peers == 1 { "peer" } else { "peers" }
            ));
        }
        ("drift".to_string(), parts.join(", "))
    } else if tracker.last_synced_at.is_some() || peers_total > 0 {
        ("up_to_date".to_string(), "Up to date".to_string())
    } else {
        ("unknown".to_string(), "Not synced".to_string())
    };

    DeadboltSyncState {
        state,
        has_drift,
        summary,
        last_synced_at: tracker.last_synced_at.clone(),
        last_error: effective_error,
        peers_total,
        peers_online,
        parked_count,
        sealed_count,
        vault_errors: vault_errors.to_vec(),
        peers: tracker.last_peers.clone(),
    }
}

fn decode_json_bytes<T: for<'de> Deserialize<'de>>(bytes: &Bytes) -> Result<T, Response> {
    if bytes.len() > MAX_JSON_BODY {
        return Err(json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid JSON body"}),
        ));
    }
    serde_json::from_slice(bytes).map_err(|_| {
        json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid JSON body"}),
        )
    })
}

pub fn parse_vault_ls(output: &str) -> Vec<DeadboltVaultStatus> {
    let mut vaults = Vec::new();
    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 2 {
            continue;
        }
        let mut v = DeadboltVaultStatus {
            name: parts[0].trim().to_string(),
            id: parts[1].trim().to_string(),
            devices: 0,
            peers_connected: 0,
            item_count: 0,
            is_default: false,
        };
        for col in &parts[2..] {
            let c = col.trim();
            if c.eq_ignore_ascii_case("default") {
                v.is_default = true;
            } else if c.ends_with("devices") || c.ends_with("device") {
                if let Some(first) = c.split_whitespace().next()
                    && let Ok(n) = first.parse::<usize>()
                {
                    v.devices = n;
                }
            }
        }
        if !v.name.is_empty() {
            vaults.push(v);
        }
    }
    vaults
}

pub fn parse_devices_output(output: &str) -> (usize, usize) {
    let mut total = 0;
    let mut peers_connected = 0;
    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 2 {
            continue;
        }
        total += 1;
        if parts.len() >= 3 && parts[2].trim().eq_ignore_ascii_case("connected") {
            peers_connected += 1;
        }
    }
    (total, peers_connected)
}

pub fn parse_item_ls(output: &str) -> Vec<DeadboltLsRow> {
    let mut rows = Vec::new();
    for raw in output.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 2 {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() >= 2 {
                parts = vec![fields[0], fields[1]];
            } else {
                continue;
            }
        }
        let id = parts[0].trim().to_string();
        let name = parts[1].trim().to_string();
        if !name.is_empty() {
            rows.push(DeadboltLsRow { id, name });
        }
    }
    rows
}

pub fn resolve_exact_item_id(rows: &[DeadboltLsRow], name: &str) -> Option<String> {
    if let Some(row) = rows
        .iter()
        .find(|row| row.name == name && !row.id.is_empty())
    {
        return Some(row.id.clone());
    }
    rows.iter()
        .find(|row| row.id == name && !row.id.is_empty())
        .map(|row| row.id.clone())
}

fn parse_split_csv(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(String::from)
        .collect()
}

pub fn parse_deadbolt_show(output: &str) -> ParsedShowItem {
    let mut res = ParsedShowItem {
        id: String::new(),
        name: String::new(),
        item_type: String::new(),
        tags: Vec::new(),
        fields: Vec::new(),
        description: String::new(),
        used_in: Vec::new(),
        how_to_obtain: String::new(),
    };
    for raw in output.lines() {
        let line = raw.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let (key, val) = if let Some(caps) = SHOW_RE.captures(line) {
            (
                caps.get(1).map(|m| m.as_str()).unwrap_or(""),
                caps.get(2).map(|m| m.as_str().trim()).unwrap_or(""),
            )
        } else if let Some((k, v)) = line.split_once('\t') {
            (k.trim(), v.trim())
        } else {
            // Skip continuation lines of multiline plain values.
            continue;
        };
        match key {
            "type" => res.item_type = val.to_string(),
            "label" | "name" | "title" => res.name = val.to_string(),
            "id" => res.id = val.to_string(),
            "tags" => res.tags = parse_split_csv(val),
            "favorite" | "created" | "updated" | "vault" => continue,
            "meta_description" => res.description = val.to_string(),
            "meta_how_to_obtain" => res.how_to_obtain = val.to_string(),
            "meta_used_in" => res.used_in = parse_split_csv(val),
            _ => {
                let is_secret = val.contains("••••");
                let out_val = if is_secret {
                    DEADBOLT_MASKED_VALUE.to_string()
                } else {
                    val.to_string()
                };
                res.fields.push(DeadboltField {
                    name: key.to_string(),
                    env_key: key.to_uppercase(),
                    is_secret,
                    value: out_val,
                });
            }
        }
    }
    res
}

pub fn router(state: Arc<DeadboltState>) -> Router {
    Router::new()
        .route("/api/deadbolt/status", get(handle_status))
        .route("/api/deadbolt/items", get(handle_items))
        .route(
            "/api/deadbolt/item",
            get(handle_item_get)
                .post(handle_item_create)
                .delete(handle_item_delete),
        )
        .route("/api/deadbolt/reveal", post(handle_reveal))
        .route(
            "/api/deadbolt/field",
            post(handle_field_set).delete(handle_field_delete),
        )
        .route("/api/deadbolt/provenance", post(handle_provenance))
        .route("/api/deadbolt/restore", post(handle_restore))
        .route("/api/deadbolt/import-env", post(handle_import_env))
        .route("/api/deadbolt/sync", post(handle_sync))
        .route("/api/deadbolt/lock", post(handle_lock))
        .route("/api/deadbolt/unlock", post(handle_unlock))
        .with_state(state)
}

async fn handle_status(State(h): State<Arc<DeadboltState>>) -> Response {
    let mut version = String::new();
    let mut locked = false;
    let mut peers_total = 0usize;
    let mut peers_online = 0usize;
    let mut parked_count = 0usize;
    let mut sealed_count = 0usize;
    let mut vault_errors: Vec<String> = Vec::new();
    let mut got_json_status = false;

    if let Ok((st_code, st_out, _)) = h
        .run(DEADBOLT_CMD_TIMEOUT, None, &["status", "--json"])
        .await
        && (st_code == 0 || st_code == 3)
        && let Some(parsed) = parse_status_json(&st_out)
    {
        locked = parsed.locked || st_code == 3;
        version = parsed.version;
        peers_total = parsed.peers_total;
        peers_online = parsed.peers_online;
        parked_count = parsed.parked_count;
        sealed_count = parsed.sealed_count;
        vault_errors = parsed.vault_errors;
        got_json_status = true;
    }

    if version.is_empty() {
        let (ver_code, ver_out, _) = match h.run(DEADBOLT_CMD_TIMEOUT, None, &["--version"]).await {
            Ok(r) => r,
            Err(e) => return json_response(StatusCode::BAD_GATEWAY, json!({"error": e})),
        };
        if ver_code == 0 {
            version = ver_out.trim().to_string();
        }
    }

    if !got_json_status {
        let (st_code, st_out, st_err) = match h.run(DEADBOLT_CMD_TIMEOUT, None, &["status"]).await {
            Ok(r) => r,
            Err(e) => return json_response(StatusCode::BAD_GATEWAY, json!({"error": e})),
        };
        locked = st_code == 3;
        for raw in st_out.lines() {
            let line = raw.trim().to_lowercase();
            if line.is_empty() {
                continue;
            }
            if line == "locked" {
                locked = true;
            }
            break;
        }
        if st_code != 0 && st_code != 3 {
            return deadbolt_cmd_error(st_code, &st_err, "failed to read deadbolt status");
        }
    }

    let mut vaults = Vec::new();
    if let Ok((0, v_out, _)) = h.run(DEADBOLT_CMD_TIMEOUT, None, &["vault", "ls"]).await {
        vaults = parse_vault_ls(&v_out);
    }

    if !locked && !vaults.is_empty() {
        let mut set = JoinSet::new();
        for (idx, v) in vaults.iter().enumerate() {
            let st = Arc::clone(&h);
            let vname = v.name.clone();
            set.spawn(async move {
                let mut dev = None;
                let mut peers = 0usize;
                if let Ok((0, d_out, _)) = st
                    .run(DEADBOLT_CMD_TIMEOUT, None, &["-v", &vname, "devices"])
                    .await
                {
                    let (total, p) = parse_devices_output(&d_out);
                    if total > 0 {
                        dev = Some(total);
                    }
                    peers = p;
                }
                let mut count = 0usize;
                if let Ok((0, l_out, _)) = st
                    .run(DEADBOLT_CMD_TIMEOUT, None, &["-v", &vname, "ls"])
                    .await
                {
                    count = parse_item_ls(&l_out).len();
                }
                (idx, dev, peers, count)
            });
        }
        while let Some(Ok((idx, dev, peers, count))) = set.join_next().await {
            if let Some(d) = dev {
                vaults[idx].devices = d;
            }
            vaults[idx].peers_connected = peers;
            vaults[idx].item_count = count;
        }
        if !got_json_status {
            peers_total = vaults
                .iter()
                .map(|v| v.devices.saturating_sub(1))
                .max()
                .unwrap_or(0);
            peers_online = vaults.iter().map(|v| v.peers_connected).max().unwrap_or(0);
        }
    }

    let sync = {
        let tracker = h.sync_tracker.read().await;
        compute_sync_state(
            locked,
            peers_total,
            peers_online,
            parked_count,
            sealed_count,
            &vault_errors,
            &tracker,
        )
    };

    json_response(
        StatusCode::OK,
        json!({
            "locked": locked,
            "version": version,
            "vaults": vaults,
            "sync": sync,
        }),
    )
}

#[derive(Deserialize)]
struct VaultQuery {
    #[serde(default)]
    vault: Option<String>,
}

async fn handle_items(
    State(h): State<Arc<DeadboltState>>,
    Query(q): Query<VaultQuery>,
) -> Response {
    let vault = match h.resolve_vault(q.vault.as_deref()).await {
        Ok(v) => v,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e})),
    };
    let (code, out, stderr) = match h
        .run(DEADBOLT_CMD_TIMEOUT, None, &["-v", &vault, "ls"])
        .await
    {
        Ok(r) => r,
        Err(e) => return json_response(StatusCode::BAD_GATEWAY, json!({"error": e})),
    };
    if code != 0 {
        return deadbolt_cmd_error(code, &stderr, "failed to list items");
    }

    let rows = parse_item_ls(&out);
    let meta = Arc::new(h.load_secrets_meta());
    let sem = Arc::new(tokio::sync::Semaphore::new(4));
    let mut items: Vec<DeadboltItemSummary> = rows
        .iter()
        .map(|row| DeadboltItemSummary {
            id: row.id.clone(),
            name: row.name.clone(),
            item_type: String::new(),
            tags: Vec::new(),
            field_count: 0,
            project: String::new(),
            target_file: String::new(),
            description: String::new(),
            used_in: Vec::new(),
            how_to_obtain: String::new(),
        })
        .collect();

    let mut set = JoinSet::new();
    for (idx, row) in rows.into_iter().enumerate() {
        let st = Arc::clone(&h);
        let vault_c = vault.clone();
        let meta_c = Arc::clone(&meta);
        let sem_c = Arc::clone(&sem);
        set.spawn(async move {
            let _permit = sem_c.acquire().await.ok();
            let mut it = DeadboltItemSummary {
                id: row.id,
                name: row.name.clone(),
                item_type: String::new(),
                tags: Vec::new(),
                field_count: 0,
                project: String::new(),
                target_file: String::new(),
                description: String::new(),
                used_in: Vec::new(),
                how_to_obtain: String::new(),
            };
            // Always call show WITHOUT --reveal. Use the exact item ID to avoid substring ambiguity.
            let target = if !it.id.is_empty() {
                &it.id
            } else {
                &it.name
            };
            if let Ok((0, s_out, _)) = st
                .run(DEADBOLT_CMD_TIMEOUT, None, &["-v", &vault_c, "show", target])
                .await
            {
                let parsed = parse_deadbolt_show(&s_out);
                if !parsed.id.is_empty() {
                    it.id = parsed.id;
                }
                it.item_type = parsed.item_type;
                it.tags = parsed.tags;
                it.field_count = parsed.fields.len();
                it.description = parsed.description;
                it.used_in = parsed.used_in;
                it.how_to_obtain = parsed.how_to_obtain;
            }
            if let Some(m) = meta_c.items.get(&row.name)
                && (m.vault.is_empty() || m.vault == vault_c)
            {
                if it.project.is_empty() {
                    it.project = m.project.clone();
                }
                if it.target_file.is_empty() {
                    it.target_file = m.target_file.clone();
                }
                if it.description.is_empty() {
                    it.description = m.description.clone();
                }
                if it.used_in.is_empty() && !m.used_in.is_empty() {
                    it.used_in = m.used_in.clone();
                }
                if it.how_to_obtain.is_empty() {
                    it.how_to_obtain = m.how_to_obtain.clone();
                }
                if it.field_count == 0 && !m.keys.is_empty() {
                    it.field_count = m.keys.len();
                }
            }
            (idx, it)
        });
    }
    while let Some(Ok((idx, it))) = set.join_next().await {
        items[idx] = it;
    }

    json_response(
        StatusCode::OK,
        json!({
            "vault": vault,
            "items": items,
        }),
    )
}

#[derive(Deserialize)]
struct ItemQuery {
    #[serde(default)]
    vault: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

async fn handle_item_get(
    State(h): State<Arc<DeadboltState>>,
    Query(q): Query<ItemQuery>,
) -> Response {
    let vault = match h.resolve_vault(q.vault.as_deref()).await {
        Ok(v) => v,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e})),
    };
    let name = q.name.as_deref().unwrap_or("").trim();
    if name.is_empty() || !NAME_RE.is_match(name) {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid or missing item name"}),
        );
    }

    let target = match h.resolve_item_target(&vault, name).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    // Strictly WITHOUT --reveal.
    let (code, out, stderr) = match h
        .run(DEADBOLT_CMD_TIMEOUT, None, &["-v", &vault, "show", &target])
        .await
    {
        Ok(r) => r,
        Err(e) => return json_response(StatusCode::BAD_GATEWAY, json!({"error": e})),
    };
    if code != 0 {
        return deadbolt_cmd_error(code, &stderr, "failed to load item");
    }

    let mut parsed = parse_deadbolt_show(&out);
    if parsed.name.is_empty() {
        parsed.name = name.to_string();
    }
    let mut prov = DeadboltProvenance {
        description: parsed.description,
        used_in: parsed.used_in,
        how_to_obtain: parsed.how_to_obtain,
    };
    let meta = h.load_secrets_meta();
    if let Some(m) = meta.items.get(&parsed.name)
        && (m.vault.is_empty() || m.vault == vault)
    {
        if prov.description.is_empty() {
            prov.description = m.description.clone();
        }
        if prov.used_in.is_empty() && !m.used_in.is_empty() {
            prov.used_in = m.used_in.clone();
        }
        if prov.how_to_obtain.is_empty() {
            prov.how_to_obtain = m.how_to_obtain.clone();
        }
    }

    let last_activity = h
        .last_activity_for_item(&vault, &parsed.name, &parsed.id)
        .await;
    let detail = DeadboltItemDetail {
        vault,
        id: parsed.id,
        name: parsed.name,
        item_type: parsed.item_type,
        tags: parsed.tags,
        fields: parsed.fields,
        provenance: prov,
        last_activity,
    };
    json_response(
        StatusCode::OK,
        serde_json::to_value(detail).unwrap_or_else(|_| json!({})),
    )
}

#[derive(Deserialize)]
struct CreateItemReq {
    #[serde(default)]
    vault: String,
    #[serde(default)]
    name: String,
    #[serde(default, rename = "type")]
    item_type: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    fields: Vec<CreateFieldReq>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateFieldReq {
    #[serde(default)]
    name: String,
    #[serde(default)]
    value: String,
    #[serde(default)]
    is_secret: bool,
}

async fn handle_item_create(State(h): State<Arc<DeadboltState>>, body: Bytes) -> Response {
    let req: CreateItemReq = match decode_json_bytes(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let vault = match h.resolve_vault(Some(&req.vault)).await {
        Ok(v) => v,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e})),
    };
    let name = req.name.trim();
    if name.is_empty() || !NAME_RE.is_match(name) {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid or missing item name"}),
        );
    }
    let item_type = if req.item_type.trim().is_empty() {
        "note"
    } else {
        req.item_type.trim()
    };
    if !TYPE_RE.is_match(item_type) {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid item type"}),
        );
    }
    let mut trimmed_tags = Vec::with_capacity(req.tags.len());
    for t in &req.tags {
        let tag = t.trim();
        if tag.is_empty() || !TAG_RE.is_match(tag) {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({"error": "invalid tag name"}),
            );
        }
        trimmed_tags.push(tag.to_string());
    }
    for f in &req.fields {
        if !FIELD_RE.is_match(&f.name) {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({"error": format!("invalid field name: {:?} (must match [a-z][a-z0-9_-]{{0,63}})", f.name)}),
            );
        }
    }

    let mut args = vec!["-v", &vault, "new", item_type, "--name", name];
    for t in &trimmed_tags {
        args.push("--tag");
        args.push(t);
    }
    let (code, _, stderr) = match h.run(DEADBOLT_CMD_TIMEOUT, None, &args).await {
        Ok(r) => r,
        Err(e) => return json_response(StatusCode::BAD_GATEWAY, json!({"error": e})),
    };
    if code != 0 {
        return deadbolt_cmd_error(code, &stderr, "failed to create item");
    }

    if !req.fields.is_empty() {
        let target = match h.resolve_item_target(&vault, name).await {
            Ok(id) => id,
            Err(resp) => return resp,
        };
        for f in &req.fields {
            if let Err(resp) = h
                .set_field_stdin(&vault, &target, &f.name, &f.value, f.is_secret)
                .await
            {
                return resp;
            }
        }
    }
    json_response(StatusCode::OK, json!({"ok": true, "name": name}))
}

#[derive(Deserialize)]
struct VaultNameReq {
    #[serde(default)]
    vault: String,
    #[serde(default)]
    name: String,
}

async fn handle_item_delete(State(h): State<Arc<DeadboltState>>, body: Bytes) -> Response {
    let req: VaultNameReq = match decode_json_bytes(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let vault = match h.resolve_vault(Some(&req.vault)).await {
        Ok(v) => v,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e})),
    };
    let name = req.name.trim();
    if name.is_empty() || !NAME_RE.is_match(name) {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid or missing item name"}),
        );
    }
    let target = match h.resolve_item_target(&vault, name).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let (code, _, stderr) = match h
        .run(DEADBOLT_CMD_TIMEOUT, None, &["-v", &vault, "rm", &target])
        .await
    {
        Ok(r) => r,
        Err(e) => return json_response(StatusCode::BAD_GATEWAY, json!({"error": e})),
    };
    if code != 0 {
        return deadbolt_cmd_error(code, &stderr, "failed to delete item");
    }
    json_response(StatusCode::OK, json!({"ok": true}))
}

#[derive(Deserialize)]
struct RevealReq {
    #[serde(default)]
    vault: String,
    #[serde(default)]
    item: String,
    #[serde(default)]
    field: String,
}

async fn handle_reveal(State(h): State<Arc<DeadboltState>>, body: Bytes) -> Response {
    let req: RevealReq = match decode_json_bytes(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let vault = match h.resolve_vault(Some(&req.vault)).await {
        Ok(v) => v,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e})),
    };
    let item = req.item.trim();
    if item.is_empty() || !NAME_RE.is_match(item) {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid or missing item name"}),
        );
    }
    if !FIELD_RE.is_match(&req.field) {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid field name"}),
        );
    }

    let target = match h.resolve_item_target(&vault, item).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let ref_uri = format!("deadbolt://{vault}/{target}/{}", req.field);
    let (code, out, stderr) = match h
        .run(DEADBOLT_CMD_TIMEOUT, None, &["read", &ref_uri])
        .await
    {
        Ok(r) => r,
        Err(e) => return json_response(StatusCode::BAD_GATEWAY, json!({"error": e})),
    };
    if code != 0 {
        return deadbolt_cmd_error(code, &stderr, "failed to reveal field");
    }
    let val = out
        .strip_suffix('\n')
        .unwrap_or(&out)
        .strip_suffix('\r')
        .unwrap_or_else(|| out.strip_suffix('\n').unwrap_or(&out));
    json_response(StatusCode::OK, json!({"value": val}))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FieldSetReq {
    #[serde(default)]
    vault: String,
    #[serde(default)]
    item: String,
    #[serde(default)]
    field: String,
    #[serde(default)]
    value: String,
    #[serde(default)]
    is_secret: bool,
}

async fn handle_field_set(State(h): State<Arc<DeadboltState>>, body: Bytes) -> Response {
    let req: FieldSetReq = match decode_json_bytes(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let vault = match h.resolve_vault(Some(&req.vault)).await {
        Ok(v) => v,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e})),
    };
    let item = req.item.trim();
    if item.is_empty() || !NAME_RE.is_match(item) {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid or missing item name"}),
        );
    }
    if !FIELD_RE.is_match(&req.field) {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid field name (must match [a-z][a-z0-9_-]{0,63})"}),
        );
    }
    let target = match h.resolve_item_target(&vault, item).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Err(resp) = h
        .set_field_stdin(&vault, &target, &req.field, &req.value, req.is_secret)
        .await
    {
        return resp;
    }
    json_response(StatusCode::OK, json!({"ok": true}))
}

#[derive(Deserialize)]
struct FieldDeleteReq {
    #[serde(default)]
    vault: String,
    #[serde(default)]
    item: String,
    #[serde(default)]
    field: String,
}

async fn handle_field_delete(State(h): State<Arc<DeadboltState>>, body: Bytes) -> Response {
    let req: FieldDeleteReq = match decode_json_bytes(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let vault = match h.resolve_vault(Some(&req.vault)).await {
        Ok(v) => v,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e})),
    };
    let item = req.item.trim();
    if item.is_empty() || !NAME_RE.is_match(item) {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid or missing item name"}),
        );
    }
    if !FIELD_RE.is_match(&req.field) {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid field name"}),
        );
    }
    let target = match h.resolve_item_target(&vault, item).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let (code, _, stderr) = match h
        .run(
            DEADBOLT_CMD_TIMEOUT,
            None,
            &["-v", &vault, "unset", "--field", &req.field, &target],
        )
        .await
    {
        Ok(r) => r,
        Err(e) => return json_response(StatusCode::BAD_GATEWAY, json!({"error": e})),
    };
    if code != 0 {
        return deadbolt_cmd_error(code, &stderr, "failed to unset field");
    }
    json_response(StatusCode::OK, json!({"ok": true}))
}

async fn handle_restore(State(h): State<Arc<DeadboltState>>, body: Bytes) -> Response {
    let req: VaultNameReq = match decode_json_bytes(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let vault = match h.resolve_vault(Some(&req.vault)).await {
        Ok(v) => v,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e})),
    };
    let name = req.name.trim();
    if name.is_empty() || !NAME_RE.is_match(name) {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid or missing item name"}),
        );
    }
    let (code, _, stderr) = match h
        .run(DEADBOLT_CMD_TIMEOUT, None, &["-v", &vault, "restore", name])
        .await
    {
        Ok(r) => r,
        Err(e) => return json_response(StatusCode::BAD_GATEWAY, json!({"error": e})),
    };
    if code != 0 {
        return deadbolt_cmd_error(code, &stderr, "failed to restore item");
    }
    json_response(StatusCode::OK, json!({"ok": true}))
}

#[derive(Deserialize)]
struct ImportEnvReq {
    #[serde(default)]
    vault: String,
    #[serde(default)]
    item: String,
    #[serde(default)]
    entries: Vec<ImportEnvEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportEnvEntry {
    #[serde(default)]
    field: String,
    #[serde(default)]
    value: String,
    #[serde(default)]
    is_secret: bool,
}

async fn handle_import_env(State(h): State<Arc<DeadboltState>>, body: Bytes) -> Response {
    let req: ImportEnvReq = match decode_json_bytes(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let vault = match h.resolve_vault(Some(&req.vault)).await {
        Ok(v) => v,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e})),
    };
    let item = req.item.trim();
    if item.is_empty() || !NAME_RE.is_match(item) {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid or missing item name"}),
        );
    }
    for e in &req.entries {
        if !FIELD_RE.is_match(&e.field) {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({"error": format!("invalid field name: {:?} (must match [a-z][a-z0-9_-]{{0,63}})", e.field)}),
            );
        }
    }
    if !req.entries.is_empty() {
        let target = match h.resolve_item_target(&vault, item).await {
            Ok(id) => id,
            Err(resp) => return resp,
        };
        for e in &req.entries {
            if let Err(resp) = h
                .set_field_stdin(&vault, &target, &e.field, &e.value, e.is_secret)
                .await
            {
                return resp;
            }
        }
    }
    json_response(
        StatusCode::OK,
        json!({"ok": true, "count": req.entries.len()}),
    )
}

async fn handle_sync(State(h): State<Arc<DeadboltState>>) -> Response {
    let (code, out, stderr) = match h.run(DEADBOLT_SYNC_TIMEOUT, None, &["sync"]).await {
        Ok(r) => r,
        Err(e) => {
            let sync = {
                let mut tracker = h.sync_tracker.write().await;
                tracker.last_error = Some(e.clone());
                compute_sync_state(false, 0, 0, 0, 0, &[], &tracker)
            };
            return json_response(
                StatusCode::BAD_GATEWAY,
                json!({"error": e, "sync": sync}),
            );
        }
    };
    let peers = parse_sync_output(&out);
    let has_failed_peer = peers.iter().any(|p| !p.ok);
    if code != 0 || has_failed_peer {
        let msg = if code == 3 {
            "deadbolt store is locked".to_string()
        } else {
            format_sync_error(&peers, &stderr, &out, "deadbolt sync failed")
        };
        let status = match code {
            3 => StatusCode::LOCKED,
            4 => StatusCode::FORBIDDEN,
            _ => StatusCode::BAD_GATEWAY,
        };
        let sync = {
            let mut tracker = h.sync_tracker.write().await;
            tracker.last_error = Some(msg.clone());
            if !peers.is_empty() {
                tracker.last_peers = peers.clone();
            }
            let total = peers.len();
            let online = peers.iter().filter(|p| p.ok).count();
            compute_sync_state(code == 3, total, online, 0, 0, &[], &tracker)
        };
        return json_response(
            status,
            json!({"error": msg, "peers": peers, "sync": sync}),
        );
    }

    let output = if !out.trim().is_empty() {
        out.trim()
    } else {
        stderr.trim()
    };
    let now = now_rfc3339_utc();
    let sync = {
        let mut tracker = h.sync_tracker.write().await;
        tracker.last_synced_at = Some(now);
        tracker.last_error = None;
        tracker.last_peers = peers.clone();
        let total = peers.len();
        compute_sync_state(false, total, total, 0, 0, &[], &tracker)
    };
    json_response(
        StatusCode::OK,
        json!({"ok": true, "output": output, "peers": peers, "sync": sync}),
    )
}

async fn handle_lock(State(h): State<Arc<DeadboltState>>) -> Response {
    let (code, _, stderr) = match h.run(DEADBOLT_CMD_TIMEOUT, None, &["lock"]).await {
        Ok(r) => r,
        Err(e) => return json_response(StatusCode::BAD_GATEWAY, json!({"error": e})),
    };
    if code != 0 {
        return deadbolt_cmd_error(code, &stderr, "failed to lock deadbolt");
    }
    json_response(StatusCode::OK, json!({"ok": true}))
}

#[derive(Deserialize)]
struct UnlockReq {
    #[serde(default)]
    passphrase: String,
}

async fn handle_unlock(State(h): State<Arc<DeadboltState>>, body: Bytes) -> Response {
    let req: UnlockReq = match decode_json_bytes(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if req.passphrase.is_empty() {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "passphrase is required"}),
        );
    }
    let input = format!("{}\n", req.passphrase);
    let (code, _, stderr) = match h
        .run(
            DEADBOLT_CMD_TIMEOUT,
            Some(&input),
            &["unlock", "--passphrase-stdin", "--timeout", "never"],
        )
        .await
    {
        Ok(r) => r,
        Err(e) => return json_response(StatusCode::BAD_GATEWAY, json!({"error": e})),
    };
    if code != 0 {
        return deadbolt_cmd_error(code, &stderr, "failed to unlock deadbolt");
    }
    json_response(StatusCode::OK, json!({"ok": true}))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProvenanceReq {
    #[serde(default)]
    vault: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    used_in: Vec<String>,
    #[serde(default)]
    how_to_obtain: String,
}

async fn handle_provenance(State(h): State<Arc<DeadboltState>>, body: Bytes) -> Response {
    let req: ProvenanceReq = match decode_json_bytes(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let vault = match h.resolve_vault(Some(&req.vault)).await {
        Ok(v) => v,
        Err(e) => return json_response(StatusCode::BAD_REQUEST, json!({"error": e})),
    };
    let item = req.name.trim();
    if item.is_empty() || !NAME_RE.is_match(item) {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({"error": "invalid or missing item name"}),
        );
    }
    let used_in: Vec<&str> = req
        .used_in
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let fields = [
        ("meta_description", req.description.trim().to_string()),
        ("meta_used_in", used_in.join(", ")),
        ("meta_how_to_obtain", req.how_to_obtain.trim().to_string()),
    ];
    let non_empty: Vec<(&str, String)> = fields
        .into_iter()
        .filter(|(_, val)| !val.is_empty())
        .collect();
    if !non_empty.is_empty() {
        let target = match h.resolve_item_target(&vault, item).await {
            Ok(id) => id,
            Err(resp) => return resp,
        };
        for (key, val) in non_empty {
            if let Err(resp) = h.set_field_stdin(&vault, &target, key, &val, false).await {
                return resp;
            }
        }
    }
    json_response(StatusCode::OK, json!({"ok": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_vault_ls() {
        let out = "team-a\t88442bf5\t4 devices\tdefault\npersonal\t299e992c\t3 devices\n";
        let vaults = parse_vault_ls(out);
        assert_eq!(vaults.len(), 2);
        assert_eq!(vaults[0].name, "team-a");
        assert_eq!(vaults[0].id, "88442bf5");
        assert_eq!(vaults[0].devices, 4);
        assert!(vaults[0].is_default);
        assert_eq!(vaults[1].name, "personal");
        assert_eq!(vaults[1].devices, 3);
        assert!(!vaults[1].is_default);
    }

    #[test]
    fn test_parse_devices_output() {
        let out = "node-a\te22f1d15\tthis device\nnode-b\t40f065a1\tconnected\nnode-c\tab46a4c2\tconnected\nnode-d\tc5f8a7aa\toffline\n";
        let (total, peers) = parse_devices_output(out);
        assert_eq!(total, 4);
        assert_eq!(peers, 2);
    }

    #[test]
    fn test_parse_deadbolt_show() {
        let out = "\
type                    note
label                   acme-app__api-worker
id                      0816
tags                    acme-app, managed/fleet
android_private_key     ••••••••
public_endpoint         https://api.example.com
meta_description        Primary API worker
meta_how_to_obtain      1Password vault
meta_used_in            acme-app, api-worker
";
        let got = parse_deadbolt_show(out);
        assert_eq!(got.id, "0816");
        assert_eq!(got.name, "acme-app__api-worker");
        assert_eq!(got.item_type, "note");
        assert_eq!(got.tags, vec!["acme-app", "managed/fleet"]);
        assert_eq!(got.fields.len(), 2);
        assert_eq!(got.fields[0].name, "android_private_key");
        assert_eq!(got.fields[0].env_key, "ANDROID_PRIVATE_KEY");
        assert!(got.fields[0].is_secret);
        assert_eq!(got.fields[0].value, DEADBOLT_MASKED_VALUE);
        assert_eq!(got.fields[1].name, "public_endpoint");
        assert_eq!(got.fields[1].env_key, "PUBLIC_ENDPOINT");
        assert!(!got.fields[1].is_secret);
        assert_eq!(got.fields[1].value, "https://api.example.com");
        assert_eq!(got.description, "Primary API worker");
        assert_eq!(got.how_to_obtain, "1Password vault");
        assert_eq!(got.used_in.len(), 2);
    }

    #[test]
    fn test_validation_regexes() {
        assert!(FIELD_RE.is_match("api_key"));
        assert!(!FIELD_RE.is_match("API_KEY"));
        assert!(!FIELD_RE.is_match("1abc"));
        assert!(NAME_RE.is_match("acme-app__api-worker"));
        assert!(!NAME_RE.is_match("../evil"));
        assert!(TYPE_RE.is_match("note"));
        assert!(!TYPE_RE.is_match("Note"));
        assert!(TAG_RE.is_match("managed/fleet"));
        assert!(!TAG_RE.is_match("bad tag"));
    }

    #[test]
    fn test_resolve_exact_item_id_disambiguates_substrings() {
        let rows = parse_item_ls(
            "ace3\thodor-app\n\
             38b4\tapp\n\
             9e1b\tapp-infra\n\
             72f8\tacme-canvas\n",
        );
        assert_eq!(resolve_exact_item_id(&rows, "app").as_deref(), Some("38b4"));
        assert_eq!(
            resolve_exact_item_id(&rows, "hodor-app").as_deref(),
            Some("ace3")
        );
        assert_eq!(
            resolve_exact_item_id(&rows, "app-infra").as_deref(),
            Some("9e1b")
        );
        assert_eq!(
            resolve_exact_item_id(&rows, "acme-canvas").as_deref(),
            Some("72f8")
        );
        // Lookup by exact ID also resolves cleanly.
        assert_eq!(
            resolve_exact_item_id(&rows, "38b4").as_deref(),
            Some("38b4")
        );
        // Substring-only queries must NOT match another item.
        assert_eq!(resolve_exact_item_id(&rows, "hodor"), None);
        assert_eq!(resolve_exact_item_id(&rows, "missing"), None);
    }

    #[test]
    fn test_resolve_exact_item_id_skips_empty_ids() {
        let rows = vec![DeadboltLsRow {
            id: String::new(),
            name: "app".to_string(),
        }];
        assert_eq!(resolve_exact_item_id(&rows, "app"), None);
    }

    #[test]
    fn test_parse_sync_output_and_format_error() {
        let out = "\
host-a\t40f065a1\tok sent 2 received 1
host-b\tc5f8a7aa\ttimeout after 10s
host-c\te22f1d15\terror: connection refused
";
        let peers = parse_sync_output(out);
        assert_eq!(peers.len(), 3);
        assert!(peers[0].ok);
        assert_eq!(peers[0].sent, Some(2));
        assert_eq!(peers[0].received, Some(1));
        assert_eq!(peers[0].error, None);
        assert!(!peers[1].ok);
        assert_eq!(peers[1].error.as_deref(), Some("timeout after 10s"));
        assert!(!peers[2].ok);
        assert_eq!(peers[2].error.as_deref(), Some("connection refused"));

        let err = format_sync_error(&peers, "", out, "fallback");
        assert_eq!(
            err,
            "host-b: timeout after 10s; host-c: connection refused"
        );
    }

    #[test]
    fn test_parse_status_json_and_compute_sync_state() {
        let raw = r#"{
            "status": {
                "unlocked": true,
                "version": "0.0.0-test",
                "peers": 3,
                "peers_online": 2,
                "vaults": [
                    {"name": "app", "error": null}
                ]
            },
            "vaults": [
                {"parked": ["frame-1"], "sealed": 2, "vault": {"name": "app", "error": null}}
            ]
        }"#;
        let parsed = parse_status_json(raw).expect("valid status json");
        assert!(!parsed.locked);
        assert_eq!(parsed.version, "0.0.0-test");
        assert_eq!(parsed.peers_total, 3);
        assert_eq!(parsed.peers_online, 2);
        assert_eq!(parsed.parked_count, 1);
        assert_eq!(parsed.sealed_count, 2);
        assert!(parsed.vault_errors.is_empty());

        let clean = compute_sync_state(false, 3, 3, 0, 0, &[], &SyncTracker::default());
        assert_eq!(clean.state, "up_to_date");
        assert!(!clean.has_drift);
        assert_eq!(clean.summary, "Up to date");

        let drifted = compute_sync_state(false, 3, 2, 1, 2, &[], &SyncTracker::default());
        assert_eq!(drifted.state, "drift");
        assert!(drifted.has_drift);
        assert_eq!(drifted.summary, "1 parked, 2 sealed, 1 peer offline");

        let errored = compute_sync_state(
            false,
            3,
            3,
            0,
            0,
            &[],
            &SyncTracker {
                last_synced_at: Some("2026-01-01T00:00:00Z".into()),
                last_error: Some("host-b: timeout after 10s".into()),
                last_peers: Vec::new(),
            },
        );
        assert_eq!(errored.state, "error");
        assert_eq!(errored.summary, "host-b: timeout after 10s");
    }
}
