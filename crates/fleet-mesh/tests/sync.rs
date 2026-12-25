use std::collections::HashMap;
use std::time::Duration;

use fleet_mesh::{KeyCategory, MeshEvent, MeshNode, NODE_KEY_FILENAME};
use tempfile::tempdir;

#[tokio::test]
async fn two_nodes_sync_live_events_and_values() -> anyhow::Result<()> {
    let dir_a = tempdir()?;
    let dir_b = tempdir()?;

    let node_a = MeshNode::start_local(dir_a.path().to_path_buf()).await?;
    let node_b = MeshNode::start_local(dir_b.path().to_path_buf()).await?;

    // Verify node.key permissions on Unix (0600).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir_a.path().join(NODE_KEY_FILENAME))?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "node.key must have 0600 permissions");
    }

    // Node A initializes the fleet and produces an invite ticket.
    let ticket = node_a.init_fleet().await?;
    assert!(ticket.starts_with("doc"), "expected doc ticket, got {ticket}");

    // Node B joins the fleet and subscribes to live remote updates.
    node_b.join_fleet(&ticket).await?;
    let mut events_b = node_b.subscribe().await?;

    // Node A publishes all three fleet key categories.
    let desired_payload = br#"{"version":1,"hosts":["node-a","node-b"]}"#.to_vec();
    let signal_payload = br#"{"repo":"acme/kit","sha":"deadbeef"}"#.to_vec();
    let observed_payload = br#"{"host":"node-a","status":"healthy"}"#.to_vec();

    node_a
        .publish_desired("fleet.json", desired_payload.clone())
        .await?;
    node_a
        .publish_repo_signal("acme/kit", signal_payload.clone())
        .await?;
    node_a
        .publish_observed("node-a", observed_payload.clone())
        .await?;

    // Wait up to 10s for Node B to receive all 3 live events.
    let mut seen: HashMap<String, KeyCategory> = HashMap::new();
    let deadline = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(deadline);

    while seen.len() < 3 {
        tokio::select! {
            _ = &mut deadline => {
                anyhow::bail!(
                    "timed out waiting for 3 live events on node B; received: {:?}",
                    seen
                );
            }
            maybe_ev = events_b.recv() => {
                let ev = maybe_ev.ok_or_else(|| anyhow::anyhow!("event channel closed early"))?;
                match ev {
                    MeshEvent::EntryUpdated { key, content_hash, category } => {
                        assert!(!content_hash.is_empty());
                        seen.insert(key, category);
                    }
                }
            }
        }
    }

    assert_eq!(
        seen.get("desired/fleet.json"),
        Some(&KeyCategory::Desired {
            rel_path: "fleet.json".to_string()
        })
    );
    assert_eq!(
        seen.get("signals/repo/acme/kit"),
        Some(&KeyCategory::RepoSignal {
            repo: "acme/kit".to_string()
        })
    );
    assert_eq!(
        seen.get("observed/node-a"),
        Some(&KeyCategory::Observed {
            host: "node-a".to_string()
        })
    );

    // Verify exact bytes on Node B via get_bytes, list_prefix, and list_observed.
    assert_eq!(
        node_b.get_bytes("desired/fleet.json").await?,
        Some(desired_payload.clone())
    );
    assert_eq!(
        node_b
            .get_bytes("signals/repo/acme/kit")
            .await?,
        Some(signal_payload.clone())
    );
    assert_eq!(
        node_b.get_bytes("observed/node-a").await?,
        Some(observed_payload.clone())
    );

    let desired_entries = node_b.list_prefix("desired/").await?;
    assert_eq!(
        desired_entries,
        vec![("desired/fleet.json".to_string(), desired_payload.clone())]
    );

    let observed_map = node_b.list_observed().await?;
    assert_eq!(observed_map.len(), 1);
    assert_eq!(observed_map.get("node-a"), Some(&observed_payload));

    // Verify persistence across restart on Node A.
    let node_a_id = node_a.node_id();
    node_a.shutdown().await?;
    node_b.shutdown().await?;

    let node_a_restarted = MeshNode::start_local(dir_a.path().to_path_buf()).await?;
    assert_eq!(node_a_restarted.node_id(), node_a_id);
    assert!(node_a_restarted.open_existing().await?);
    assert_eq!(
        node_a_restarted.get_bytes("desired/fleet.json").await?,
        Some(desired_payload)
    );
    node_a_restarted.shutdown().await?;

    Ok(())
}

#[tokio::test]
async fn three_node_star_topology_syncs_observed_blobs_between_spokes() -> anyhow::Result<()> {
    let dir_a = tempdir()?;
    let dir_b = tempdir()?;
    let dir_c = tempdir()?;

    let node_a = MeshNode::start_local(dir_a.path().to_path_buf()).await?;
    let node_b = MeshNode::start_local(dir_b.path().to_path_buf()).await?;
    let node_c = MeshNode::start_local(dir_c.path().to_path_buf()).await?;

    // Hub Node A creates the fleet; spokes B and C join only Node A's ticket.
    let ticket = node_a.init_fleet().await?;
    node_b.join_fleet(&ticket).await?;
    node_c.join_fleet(&ticket).await?;

    let events_b = node_b.subscribe().await?;
    let events_c = node_c.subscribe().await?;

    let payload_b = br#"{"host":"b","status":"ok"}"#.to_vec();
    let payload_c = br#"{"host":"c","status":"ok"}"#.to_vec();

    // Wait briefly so both spokes establish gossip subscriptions through Node A,
    // then publish from each spoke.
    tokio::time::sleep(Duration::from_millis(500)).await;
    node_b.publish_observed("b", payload_b.clone()).await?;
    node_c.publish_observed("c", payload_c.clone()).await?;

    let wait_for_key = |mut rx: tokio::sync::mpsc::Receiver<MeshEvent>, expected: &'static str| async move {
        let deadline = tokio::time::sleep(Duration::from_secs(15));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => {
                    anyhow::bail!("timed out waiting for live event {expected:?}");
                }
                maybe_ev = rx.recv() => {
                    let ev = maybe_ev.ok_or_else(|| anyhow::anyhow!("event channel closed early"))?;
                    if let MeshEvent::EntryUpdated { key, .. } = ev
                        && key == expected
                    {
                        return Ok(());
                    }
                }
            }
        }
    };

    tokio::try_join!(
        wait_for_key(events_b, "observed/c"),
        wait_for_key(events_c, "observed/b"),
    )?;

    assert_eq!(node_b.get_bytes("observed/c").await?, Some(payload_c.clone()));
    assert_eq!(node_c.get_bytes("observed/b").await?, Some(payload_b.clone()));

    let observed_b = node_b.list_observed().await?;
    assert_eq!(observed_b.get("b"), Some(&payload_b));
    assert_eq!(observed_b.get("c"), Some(&payload_c));

    let observed_c = node_c.list_observed().await?;
    assert_eq!(observed_c.get("b"), Some(&payload_b));
    assert_eq!(observed_c.get("c"), Some(&payload_c));

    node_a.shutdown().await?;
    node_b.shutdown().await?;
    node_c.shutdown().await?;

    Ok(())
}
