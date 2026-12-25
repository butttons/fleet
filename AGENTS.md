# AGENTS.md

Repository guide for AI coding agents and contributors working in `fleet`.

## Overview

`fleet` is a declarative config, skills, MCP, git-identity, secrets, and telemetry orchestrator for AI coding agent harnesses (`claude`, `agy`, `pi`, `codex`, `paseo`). It scales from a single laptop running one harness to a multi-host fleet synchronized over SSH and a peer-to-peer [iroh](https://iroh.computer/) mesh.

## Crate & Directory Map

| Path | Responsibility |
| --- | --- |
| `crates/fleet-core` | Single source of truth for `fleet.json` (`FleetConfig`), `secrets.json` (`SecretsConfig`), `Paths`, `expected_project_dest`, `normalize_repo`, `matches_host_scope`, and mesh/telemetry wire types (`ObservedHost`, `RepoSignal`, etc.). |
| `crates/fleet-reconcile` | Local & SSH reconciliation: `SYSTEM.md` symlinks, harness/MCP/settings sync, `tools` file/JSON/TOML-merge rendering with `{{ deadbolt://... }}` templates, git identity/signing/co-author shim (`FLEET_NO_COAUTHOR=1`), Paseo plugin syncing, safe fast-forward project pulls, and host probing. |
| `crates/fleet-mesh` | Peer-to-peer iroh mesh node (`iroh`, `iroh-docs`, `iroh-blobs`, `iroh-gossip`, `iroh-tickets`) for live `ObservedHost` snapshots, desired-config publishing, and repo-push signals. |
| `crates/fleet-ui` | Axum HTTP server (`127.0.0.1:4173` by default) serving `ui/dist`, `/api/snapshot`, SSE updates, and Deadbolt vault endpoints. |
| `crates/fleet-cli` | Unified `fleet` binary dispatching all CLI subcommands (`validate`, `sync`, `status`, `doctor`, `projects`, `secrets`, `ui`, `daemon`, `service`, `upgrade`, `accounts`, mesh commands). |
| `ui/` | Vite + TypeScript + Effect UI frontend dashboard for fleet telemetry and Deadbolt vaults. |
| `schemas/` | JSON Schemas (`fleet.schema.json`, `secrets.schema.json`). |
| `examples/` | Generic, validated example manifests (`fleet.minimal.json`, `fleet.multi-host.json`, `fleet.full.json`). |

## Hard Rules

1. **Zero personal or org-specific hardcoding:** Never commit personal hostnames, usernames, emails, GitHub orgs, absolute home paths, or private repo names in Rust, TypeScript, docs, schemas, or examples. All machine-specific values belong in the user's config directory (`~/.agents/fleet.json`, `~/.agents/secrets.json`).
2. **1-to-1 CLI & UI parity via `fleet-core`:** Never duplicate manifest parsing, path resolution, host selection, or validation logic in `fleet-cli` or `fleet-ui`. Put shared logic in `crates/fleet-core` and call it from both surfaces.
3. **Synthetic fixtures only in tests:** Unit and integration tests must use generic placeholders (`host-a`, `host-b`, `laptop`, `build-box`, `alice`, `example.com`, `acme/...`) and temp directories. Never read from a developer's real `~/.agents`.
4. **Never leak secrets:** Never log, print, echo, or commit secret values. Only metadata/references (e.g., `{{ deadbolt://vault/item/field }}`) belong in manifests.

## Dev, Test & Build Commands

```bash
# Run all Rust unit and integration tests
cargo test --workspace

# Build the release binary
cargo build --release --bin fleet

# Install UI dependencies and build the frontend bundle
pnpm --dir ui install && pnpm --dir ui build

# Typecheck the UI
pnpm --dir ui typecheck

# Validate a config directory (defaults to ~/.agents)
fleet validate
fleet --agents-dir ./path/to/config validate
```

## How `fleet` Consumes Your Config Directory

`fleet` resolves its config directory (`agents_dir`) in the following order:

1. Global CLI flag: `--agents-dir <PATH>`
2. Environment variable: `FLEET_AGENTS_DIR`
3. Default `~/.agents` (if `~/.agents/fleet.json` exists)
4. Fallback `./fleet.json` or `../fleet.json` when run from inside a config repo
5. Otherwise defaults to `~/.agents`

Expected layout inside `agents_dir`:

```text
~/.agents/
├── fleet.json          # Required: hosts, harnesses, versions, git, skills, tools, projects
├── secrets.json        # Optional: Deadbolt vault/item metadata (no secret values)
├── SYSTEM.md           # Optional: canonical system instructions symlinked into harnesses
├── skills/             # Optional: shared skill directories (respects skills.localOnly)
├── tools/              # Optional: source files referenced by tools.<name>.files[].source
└── .fleet-rev          # Managed stamp written on sync: {"host": "<host-key>", ...}
```

Runtime daemon/mesh state is stored separately under `$XDG_DATA_HOME/fleet` (default `~/.local/share/fleet`).
