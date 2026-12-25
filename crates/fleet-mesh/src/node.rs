use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result};
use futures_lite::StreamExt;
use iroh::endpoint::presets;
use iroh::protocol::Router;
use iroh::{Endpoint, EndpointId, RelayMode};
use iroh_blobs::store::fs::FsStore;
use iroh_blobs::{ALPN as BLOBS_ALPN, BlobsProtocol, Hash};
use iroh_docs::api::protocol::{AddrInfoOptions, ShareMode};
use iroh_docs::api::{Doc, DocsApi};
use iroh_docs::engine::LiveEvent;
use iroh_docs::protocol::Docs;
use iroh_docs::store::{DownloadPolicy, Query};
use iroh_docs::{ALPN as DOCS_ALPN, AuthorId, ContentStatus, DocTicket, Entry};
use iroh_gossip::ALPN as GOSSIP_ALPN;
use iroh_gossip::net::Gossip;
use tokio::sync::{RwLock, mpsc};
use tracing::{debug, warn};

use crate::keys::{
    FleetDocMeta, KeyCategory, OBSERVED_PREFIX, classify_key, decode_key, desired_key,
    load_or_generate_secret_key, observed_key, repo_signal_key,
};

/// Live events emitted by [`MeshNode::subscribe`] when a remote peer updates a fleet entry
/// and its content blob is available locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeshEvent {
    EntryUpdated {
        key: String,
        content_hash: String,
        category: KeyCategory,
    },
}

#[derive(Clone)]
struct ActiveDoc {
    doc: Doc,
    author: AuthorId,
}

/// P2P mesh & sync engine for `fleetd`, backed by `iroh`, `iroh-blobs`, `iroh-gossip`, and
/// `iroh-docs`.
pub struct MeshNode {
    data_dir: PathBuf,
    router: Router,
    blobs: iroh_blobs::api::Store,
    docs: DocsApi,
    active: RwLock<Option<ActiveDoc>>,
}

impl MeshNode {
    /// Start a production [`MeshNode`] with relay + DNS/Pkarr discovery and persistent storage
    /// under `data_dir`.
    pub async fn start(data_dir: PathBuf) -> Result<Self> {
        let secret_key = load_or_generate_secret_key(&data_dir)?;
        let endpoint = Endpoint::builder(presets::N0)
            .secret_key(secret_key)
            .bind()
            .await
            .context("binding iroh endpoint")?;
        if tokio::time::timeout(Duration::from_secs(10), endpoint.online())
            .await
            .is_err()
        {
            warn!("iroh endpoint did not report online within 10s; continuing startup");
        }
        Self::start_with_endpoint(data_dir, endpoint).await
    }

    /// Start a local-only [`MeshNode`] (no external relay or DNS discovery) for fast,
    /// deterministic localhost integration tests.
    pub async fn start_local(data_dir: PathBuf) -> Result<Self> {
        let secret_key = load_or_generate_secret_key(&data_dir)?;
        let endpoint = Endpoint::builder(presets::Minimal)
            .secret_key(secret_key)
            .relay_mode(RelayMode::Disabled)
            .bind()
            .await
            .context("binding local iroh endpoint")?;
        Self::start_with_endpoint(data_dir, endpoint).await
    }

    async fn start_with_endpoint(data_dir: PathBuf, endpoint: Endpoint) -> Result<Self> {
        let blobs_dir = data_dir.join("blobs");
        let docs_dir = data_dir.join("docs");
        std::fs::create_dir_all(&blobs_dir)
            .with_context(|| format!("creating blobs dir {}", blobs_dir.display()))?;
        std::fs::create_dir_all(&docs_dir)
            .with_context(|| format!("creating docs dir {}", docs_dir.display()))?;

        let fs_store = FsStore::load(&blobs_dir)
            .await
            .with_context(|| format!("loading iroh-blobs FsStore at {}", blobs_dir.display()))?;
        let blobs: iroh_blobs::api::Store = (*fs_store).clone();

        let gossip = Gossip::builder().spawn(endpoint.clone());
        let docs = match Docs::persistent(docs_dir)
            .spawn(endpoint.clone(), blobs.clone(), gossip.clone())
            .await
        {
            Ok(docs) => docs,
            Err(err) => {
                let _ = blobs.shutdown().await;
                return Err(err).context("spawning iroh-docs engine");
            }
        };

        let docs_api = docs.api().clone();
        let router = Router::builder(endpoint)
            .accept(BLOBS_ALPN, BlobsProtocol::new(&blobs, None))
            .accept(GOSSIP_ALPN, gossip)
            .accept(DOCS_ALPN, docs)
            .spawn();

        Ok(Self {
            data_dir,
            router,
            blobs,
            docs: docs_api,
            active: RwLock::new(None),
        })
    }

    /// Return this node's [`EndpointId`].
    pub fn node_id(&self) -> EndpointId {
        self.router.endpoint().id()
    }

    /// Return the node's persistent data directory.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Create a new fleet document + default author, persist metadata in `data_dir`, and return
    /// a shareable write-capable `DocTicket` invite string.
    pub async fn init_fleet(&self) -> Result<String> {
        let doc = self.docs.create().await.context("creating fleet doc")?;
        ensure_download_all(&doc).await?;
        let author = self
            .docs
            .author_default()
            .await
            .context("getting default author")?;
        let ticket = doc
            .share(ShareMode::Write, AddrInfoOptions::RelayAndAddresses)
            .await
            .context("sharing fleet doc")?;
        let ticket_str = ticket.to_string();

        let meta = FleetDocMeta::new(doc.id(), author, Some(ticket_str.clone()));
        meta.save(&self.data_dir)?;

        *self.active.write().await = Some(ActiveDoc { doc, author });
        Ok(ticket_str)
    }

    /// Generate a fresh write-capable `DocTicket` for the active fleet document.
    pub async fn invite_ticket(&self) -> Result<String> {
        let active = self.active_doc().await?;
        let ticket = active
            .doc
            .share(ShareMode::Write, AddrInfoOptions::RelayAndAddresses)
            .await
            .context("sharing fleet doc")?;
        Ok(ticket.to_string())
    }

    /// Parse a `DocTicket`, import/join the fleet document, persist metadata, and start live sync.
    pub async fn join_fleet(&self, ticket: &str) -> Result<()> {
        let parsed = DocTicket::from_str(ticket.trim()).context("parsing fleet DocTicket")?;
        let doc = self
            .docs
            .import(parsed)
            .await
            .context("importing fleet doc from ticket")?;
        ensure_download_all(&doc).await?;
        let author = self
            .docs
            .author_default()
            .await
            .context("getting default author")?;

        let meta = FleetDocMeta::new(doc.id(), author, Some(ticket.trim().to_string()));
        meta.save(&self.data_dir)?;

        *self.active.write().await = Some(ActiveDoc { doc, author });
        Ok(())
    }

    /// Reopen the persisted fleet document on daemon restart. Returns `Ok(false)` if no fleet
    /// metadata has been persisted yet.
    pub async fn open_existing(&self) -> Result<bool> {
        let Some(meta) = FleetDocMeta::load(&self.data_dir)? else {
            return Ok(false);
        };
        let namespace_id = meta.namespace_id()?;
        let author = meta.author_id()?;

        let Some(doc) = self
            .docs
            .open(namespace_id)
            .await
            .context("opening persisted fleet doc")?
        else {
            return Ok(false);
        };
        ensure_download_all(&doc).await?;

        let my_id = self.node_id();
        let peers = meta
            .ticket
            .as_deref()
            .and_then(|t| DocTicket::from_str(t).ok())
            .map(|t| {
                t.nodes
                    .into_iter()
                    .filter(|addr| addr.id != my_id)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        doc.start_sync(peers)
            .await
            .context("starting live sync for reopened fleet doc")?;

        *self.active.write().await = Some(ActiveDoc { doc, author });
        Ok(true)
    }

    /// Write raw bytes to a key in the active fleet document.
    pub async fn set_bytes(&self, key: &str, data: Vec<u8>) -> Result<()> {
        let active = self.active_doc().await?;
        active
            .doc
            .set_bytes(active.author, key.as_bytes().to_vec(), data)
            .await
            .with_context(|| format!("setting doc key {key:?}"))?;
        Ok(())
    }

    /// Read the latest value for a key from the active fleet document.
    pub async fn get_bytes(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let active = self.active_doc().await?;
        let query = Query::single_latest_per_key().key_exact(key.as_bytes());
        let Some(entry) = active
            .doc
            .get_one(query)
            .await
            .with_context(|| format!("querying doc key {key:?}"))?
        else {
            return Ok(None);
        };

        Ok(self.read_blob_optional(key, entry.content_hash()).await)
    }

    /// List all latest entries whose key starts with `prefix`, returning `(key, bytes)` pairs.
    ///
    /// Entries whose content blob is still downloading or not yet locally available are skipped
    /// with a debug/warn log rather than failing the entire listing.
    pub async fn list_prefix(&self, prefix: &str) -> Result<Vec<(String, Vec<u8>)>> {
        let active = self.active_doc().await?;
        let query = Query::single_latest_per_key().key_prefix(prefix.as_bytes());
        let stream = active
            .doc
            .get_many(query)
            .await
            .with_context(|| format!("listing doc keys with prefix {prefix:?}"))?;
        tokio::pin!(stream);

        let mut results = Vec::new();
        while let Some(item) = stream.next().await {
            let entry = item.context("reading entry from doc query stream")?;
            let key = decode_key(entry.key())?;
            if let Some(bytes) = self.read_blob_optional(&key, entry.content_hash()).await {
                results.push((key, bytes));
            }
        }
        Ok(results)
    }

    async fn read_blob_optional(&self, key: &str, hash: Hash) -> Option<Vec<u8>> {
        match self.blobs.get_bytes(hash).await {
            Ok(bytes) => Some(bytes.to_vec()),
            Err(err) => {
                warn!(
                    key = %key,
                    hash = %hash,
                    error = %err,
                    "skipping doc entry whose content blob is not yet locally available"
                );
                None
            }
        }
    }

    /// Publish a desired-state file under `desired/<rel_path>`.
    pub async fn publish_desired(&self, rel_path: &str, bytes: Vec<u8>) -> Result<()> {
        let key = desired_key(rel_path);
        self.set_bytes(&key, bytes).await
    }

    /// Publish a repo signal JSON payload under `signals/repo/<repo>`.
    pub async fn publish_repo_signal(&self, repo: &str, json_bytes: Vec<u8>) -> Result<()> {
        let key = repo_signal_key(repo);
        self.set_bytes(&key, json_bytes).await
    }

    /// Publish a host-observed JSON payload under `observed/<host>`.
    pub async fn publish_observed(&self, host: &str, json_bytes: Vec<u8>) -> Result<()> {
        let key = observed_key(host);
        self.set_bytes(&key, json_bytes).await
    }

    /// List all observed host snapshots as a map from `<host>` to its JSON payload bytes.
    pub async fn list_observed(&self) -> Result<BTreeMap<String, Vec<u8>>> {
        let entries = self.list_prefix(OBSERVED_PREFIX).await?;
        let mut map = BTreeMap::new();
        for (key, bytes) in entries {
            if let Some(host) = key.strip_prefix(OBSERVED_PREFIX) {
                map.insert(host.to_string(), bytes);
            }
        }
        Ok(map)
    }

    /// Subscribe to live remote entry updates on the active fleet document.
    ///
    /// [`MeshEvent::EntryUpdated`] is emitted only once the entry's content blob is locally
    /// complete, so callers can immediately read it with [`Self::get_bytes`].
    pub async fn subscribe(&self) -> Result<mpsc::Receiver<MeshEvent>> {
        let active = self.active_doc().await?;
        let mut stream = active
            .doc
            .subscribe()
            .await
            .context("subscribing to fleet doc live events")?;

        let (tx, rx) = mpsc::channel(256);
        tokio::spawn(async move {
            let mut pending: HashMap<Hash, Vec<Entry>> = HashMap::new();
            while let Some(item) = stream.next().await {
                let event = match item {
                    Ok(ev) => ev,
                    Err(err) => {
                        warn!(error = %err, "fleet doc live event stream error");
                        break;
                    }
                };

                match event {
                    LiveEvent::InsertRemote {
                        entry,
                        content_status,
                        ..
                    } => {
                        if content_status == ContentStatus::Complete {
                            if !emit_entry(&tx, &entry).await {
                                break;
                            }
                        } else {
                            pending
                                .entry(entry.content_hash())
                                .or_default()
                                .push(entry);
                        }
                    }
                    LiveEvent::ContentReady { hash } => {
                        if let Some(entries) = pending.remove(&hash) {
                            for entry in entries {
                                if !emit_entry(&tx, &entry).await {
                                    return;
                                }
                            }
                        }
                    }
                    other => {
                        debug!(?other, "ignoring non-remote-entry live event");
                    }
                }
            }
        });

        Ok(rx)
    }

    /// Gracefully shut down the router, docs/gossip protocols, and blob store.
    pub async fn shutdown(self) -> Result<()> {
        self.router
            .shutdown()
            .await
            .context("shutting down iroh router")?;
        Ok(())
    }

    async fn active_doc(&self) -> Result<ActiveDoc> {
        self.active
            .read()
            .await
            .clone()
            .ok_or_else(|| anyhow::anyhow!("fleet doc is not initialized or joined"))
    }
}

async fn ensure_download_all(doc: &Doc) -> Result<()> {
    doc.set_download_policy(DownloadPolicy::EverythingExcept(Vec::new()))
        .await
        .context("setting doc download policy to download everything")
}

async fn emit_entry(tx: &mpsc::Sender<MeshEvent>, entry: &Entry) -> bool {
    let key = match decode_key(entry.key()) {
        Ok(k) => k,
        Err(err) => {
            warn!(error = %err, "skipping non-UTF-8 remote doc key");
            return true;
        }
    };
    let category = classify_key(&key);
    let event = MeshEvent::EntryUpdated {
        key,
        content_hash: entry.content_hash().to_string(),
        category,
    };
    tx.send(event).await.is_ok()
}
