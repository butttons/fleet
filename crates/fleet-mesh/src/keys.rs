use std::fs;
use std::io::Write;
use std::path::Path;
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use iroh::SecretKey;
use iroh_docs::{AuthorId, NamespaceId};
use serde::{Deserialize, Serialize};

/// Filename for the persisted 32-byte Ed25519 node secret key.
pub const NODE_KEY_FILENAME: &str = "node.key";

/// Filename for the persisted fleet document metadata.
pub const FLEET_DOC_META_FILENAME: &str = "fleet_doc.json";

/// Key prefix for desired fleet configuration files (e.g. `desired/fleet.json`).
pub const DESIRED_PREFIX: &str = "desired/";

/// Key prefix for repository sync signals (e.g. `signals/repo/acme/kit`).
pub const SIGNALS_REPO_PREFIX: &str = "signals/repo/";

/// Key prefix for host-observed state snapshots (e.g. `observed/node-a`).
pub const OBSERVED_PREFIX: &str = "observed/";

/// Parsed category of a key in the single fleet `iroh-docs` namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyCategory {
    /// A desired-state file under `desired/<relpath>`.
    Desired { rel_path: String },
    /// A repository signal under `signals/repo/<owner>/<name>`.
    RepoSignal { repo: String },
    /// A host-observed snapshot under `observed/<host>`.
    Observed { host: String },
    /// Any key outside the standard fleet prefixes.
    Other,
}

/// Build the doc key for a desired-state file (`desired/<relpath>`).
pub fn desired_key(rel_path: &str) -> String {
    let trimmed = rel_path.trim_start_matches('/');
    format!("{DESIRED_PREFIX}{trimmed}")
}

/// Build the doc key for a repo signal (`signals/repo/<owner>/<name>`).
pub fn repo_signal_key(repo: &str) -> String {
    let trimmed = repo.trim_start_matches('/');
    format!("{SIGNALS_REPO_PREFIX}{trimmed}")
}

/// Build the doc key for a host's observed state (`observed/<host>`).
pub fn observed_key(host: &str) -> String {
    let trimmed = host.trim_start_matches('/');
    format!("{OBSERVED_PREFIX}{trimmed}")
}

/// Classify a doc key into its semantic [`KeyCategory`].
pub fn classify_key(key: &str) -> KeyCategory {
    if let Some(rel_path) = key.strip_prefix(DESIRED_PREFIX) {
        KeyCategory::Desired {
            rel_path: rel_path.to_string(),
        }
    } else if let Some(repo) = key.strip_prefix(SIGNALS_REPO_PREFIX) {
        KeyCategory::RepoSignal {
            repo: repo.to_string(),
        }
    } else if let Some(host) = key.strip_prefix(OBSERVED_PREFIX) {
        KeyCategory::Observed {
            host: host.to_string(),
        }
    } else {
        KeyCategory::Other
    }
}

/// Load the persistent node [`SecretKey`] from `<data_dir>/node.key`, or generate and save one
/// with `0600` permissions if it does not yet exist.
pub fn load_or_generate_secret_key(data_dir: &Path) -> Result<SecretKey> {
    fs::create_dir_all(data_dir)
        .with_context(|| format!("creating mesh data dir {}", data_dir.display()))?;
    let key_path = data_dir.join(NODE_KEY_FILENAME);

    if key_path.exists() {
        let raw = fs::read(&key_path)
            .with_context(|| format!("reading node secret key from {}", key_path.display()))?;
        let bytes: [u8; 32] = raw.as_slice().try_into().map_err(|_| {
            anyhow::anyhow!(
                "invalid node key length in {}: expected 32 bytes, got {}",
                key_path.display(),
                raw.len()
            )
        })?;
        return Ok(SecretKey::from_bytes(&bytes));
    }

    let key = SecretKey::generate();
    write_secret_file(&key_path, &key.to_bytes())
        .with_context(|| format!("writing node secret key to {}", key_path.display()))?;
    Ok(key)
}

/// Persisted metadata for the active fleet `iroh-docs` document (`<data_dir>/fleet_doc.json`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FleetDocMeta {
    pub namespace_id: String,
    pub author_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket: Option<String>,
}

impl FleetDocMeta {
    /// Create a new metadata record from typed iroh-docs identifiers.
    pub fn new(namespace_id: NamespaceId, author_id: AuthorId, ticket: Option<String>) -> Self {
        Self {
            namespace_id: namespace_id.to_string(),
            author_id: author_id.to_string(),
            ticket,
        }
    }

    /// Parse the stored [`NamespaceId`].
    pub fn namespace_id(&self) -> Result<NamespaceId> {
        NamespaceId::from_str(&self.namespace_id)
            .with_context(|| format!("parsing namespace_id {:?}", self.namespace_id))
    }

    /// Parse the stored [`AuthorId`].
    pub fn author_id(&self) -> Result<AuthorId> {
        AuthorId::from_str(&self.author_id)
            .with_context(|| format!("parsing author_id {:?}", self.author_id))
    }

    /// Load `<data_dir>/fleet_doc.json` if it exists.
    pub fn load(data_dir: &Path) -> Result<Option<Self>> {
        let path = data_dir.join(FLEET_DOC_META_FILENAME);
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("reading fleet doc metadata from {}", path.display()))?;
        let meta: Self = serde_json::from_str(&raw)
            .with_context(|| format!("parsing fleet doc metadata from {}", path.display()))?;
        Ok(Some(meta))
    }

    /// Atomically persist `<data_dir>/fleet_doc.json` with `0600` permissions.
    pub fn save(&self, data_dir: &Path) -> Result<()> {
        fs::create_dir_all(data_dir)
            .with_context(|| format!("creating mesh data dir {}", data_dir.display()))?;
        let path = data_dir.join(FLEET_DOC_META_FILENAME);
        let tmp_path = data_dir.join(format!(".{FLEET_DOC_META_FILENAME}.tmp"));
        let json = serde_json::to_vec_pretty(self).context("serializing fleet doc metadata")?;
        write_secret_file(&tmp_path, &json)
            .with_context(|| format!("writing temp metadata file {}", tmp_path.display()))?;
        fs::rename(&tmp_path, &path)
            .with_context(|| format!("renaming metadata file to {}", path.display()))?;
        Ok(())
    }
}

fn write_secret_file(path: &Path, bytes: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(())
    }

    #[cfg(not(unix))]
    {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    }
}

/// Decode a doc entry key into UTF-8.
pub(crate) fn decode_key(raw: &[u8]) -> Result<String> {
    match std::str::from_utf8(raw) {
        Ok(s) => Ok(s.to_string()),
        Err(err) => bail!("doc key is not valid UTF-8: {err}"),
    }
}
