use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use fleet_cli::daemon::{handle_mesh_event, now_ms};
use fleet_core::RepoSignal;
use fleet_mesh::MeshNode;
use serde_json::json;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "fleet-e2e-{prefix}-{}-{id}",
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
        .env("GIT_AUTHOR_NAME", "Fleet E2E")
        .env("GIT_AUTHOR_EMAIL", "fleet-e2e@example.com")
        .env("GIT_COMMITTER_NAME", "Fleet E2E")
        .env("GIT_COMMITTER_EMAIL", "fleet-e2e@example.com")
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

#[tokio::test]
async fn e2e_mesh_repo_signal_triggers_ff_pull() {
    let tmp = TempDir::new("mesh-pull");
    let bare = tmp.path().join("remote.git");
    let clone_a = tmp.path().join("clone_a");
    let clone_b = tmp.path().join("clone_b");
    let agents_dir = tmp.path().join("agents");
    let data_a = tmp.path().join("node_a");
    let data_b = tmp.path().join("node_b");

    fs::create_dir_all(&bare).unwrap();
    fs::create_dir_all(&agents_dir).unwrap();

    // 1. Create bare remote + Clone A + Clone B on branch `main`.
    run_git_ok(&bare, &["init", "--bare", "-b", "main"]);
    run_git_ok(
        tmp.path(),
        &["clone", bare.to_str().unwrap(), clone_a.to_str().unwrap()],
    );
    fs::write(clone_a.join("README.md"), "v1\n").unwrap();
    run_git_ok(&clone_a, &["add", "README.md"]);
    run_git_ok(&clone_a, &["commit", "-m", "initial"]);
    run_git_ok(&clone_a, &["branch", "-M", "main"]);
    run_git_ok(&clone_a, &["push", "-u", "origin", "main"]);
    run_git_ok(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);

    run_git_ok(
        tmp.path(),
        &["clone", bare.to_str().unwrap(), clone_b.to_str().unwrap()],
    );

    let initial_sha = run_git_ok(&clone_b, &["rev-parse", "HEAD"]);
    assert_eq!(initial_sha, run_git_ok(&clone_a, &["rev-parse", "HEAD"]));

    // 2. Write minimal fleet.json mapping `acme/demo-repo` to Clone B on `node-b`.
    let fleet_json = json!({
        "projectGroups": {
            "all": ["node-a", "node-b"]
        },
        "projects": {
            "demo-repo": {
                "group": "all",
                "visibility": "private",
                "repo": "https://github.com/acme/demo-repo.git",
                "hostPaths": {
                    "node-a": clone_a.to_string_lossy(),
                    "node-b": clone_b.to_string_lossy()
                }
            }
        },
        "hosts": {
            "node-a": {
                "role": "dev",
                "workDir": tmp.path().to_string_lossy()
            },
            "node-b": {
                "role": "worker",
                "workDir": tmp.path().to_string_lossy()
            }
        }
    });
    fs::write(
        agents_dir.join("fleet.json"),
        serde_json::to_vec_pretty(&fleet_json).unwrap(),
    )
    .unwrap();

    // 3. Start two local iroh MeshNodes and pair via DocTicket.
    let node_a = MeshNode::start_local(data_a).await.expect("start node_a");
    let node_b = Arc::new(MeshNode::start_local(data_b).await.expect("start node_b"));

    let ticket = node_a.init_fleet().await.expect("init fleet on node_a");
    node_b
        .join_fleet(&ticket)
        .await
        .expect("join fleet on node_b");

    // 4. Run Node B's reconciler handler listening to MeshNode::subscribe().
    let mut rx_b = node_b.subscribe().await.expect("subscribe node_b");
    let node_b_task = Arc::clone(&node_b);
    let agents_dir_task = agents_dir.clone();
    let reconciler = tokio::spawn(async move {
        while let Some(ev) = rx_b.recv().await {
            handle_mesh_event(&node_b_task, ev, &agents_dir_task, "node-b")
                .await
                .expect("handle_mesh_event on node-b");
        }
    });

    // Brief pause so gossip/docs subscription is settled before publishing.
    tokio::time::sleep(Duration::from_millis(250)).await;

    // 5. Commit & push from Clone A, then publish RepoSignal from Node A over iroh.
    fs::write(clone_a.join("README.md"), "v2 from node-a\n").unwrap();
    run_git_ok(&clone_a, &["commit", "-am", "v2 update"]);
    run_git_ok(&clone_a, &["push", "origin", "main"]);
    let new_sha = run_git_ok(&clone_a, &["rev-parse", "HEAD"]);
    assert_ne!(new_sha, initial_sha);

    let sig = RepoSignal {
        repo: "acme/demo-repo".to_string(),
        branch: "main".to_string(),
        sha: new_sha.clone(),
        pushed_by: "node-a".to_string(),
        ts_ms: now_ms(),
    };
    node_a
        .publish_repo_signal("acme/demo-repo", serde_json::to_vec(&sig).unwrap())
        .await
        .expect("publish RepoSignal from node_a");

    // 6. Assert Clone B automatically fast-forward pulls to the exact new commit SHA within 10s.
    let pulled = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let head_b = run_git_ok(&clone_b, &["rev-parse", "HEAD"]);
            if head_b == new_sha {
                break head_b;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("Clone B did not fast-forward pull to new commit SHA within 10s");

    assert_eq!(pulled, new_sha);
    assert_eq!(
        fs::read_to_string(clone_b.join("README.md")).unwrap(),
        "v2 from node-a\n"
    );

    reconciler.abort();
    let _ = reconciler.await;
    node_a.shutdown().await.expect("shutdown node_a");
    if let Ok(nb) = Arc::try_unwrap(node_b) {
        nb.shutdown().await.expect("shutdown node_b");
    }
}
