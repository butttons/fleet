# fleet

Declarative config, skills, MCP servers, git identity, secrets, and telemetry sync for AI coding agent harnesses (`claude`, `agy`, `pi`, `codex`, `paseo`) — starting from a single laptop with one harness and scaling to a multi-host peer-to-peer mesh.

## Overview & Philosophy

AI coding agents scatter instructions, skills, MCP configs, hooks, and settings across different dotfiles on every machine. `fleet` gives you one declarative directory (`~/.agents/` by default) as the single source of truth:

- **Start small:** A single `fleet.json` with one host (`laptop`) and one harness (`claude`) is enough to validate and sync locally.
- **Scale cleanly:** Add remote SSH hosts to push `~/.agents/` across machines, or run the `fleet daemon` OS service for live peer-to-peer state snapshots and fast-forward repo-push signals over an [iroh](https://iroh.computer/) mesh.
- **Zero secret leaks:** Manifests store metadata and `{{ deadbolt://vault/item/field }}` templates — never plaintext secret values.
- **Single-source parity:** Both the `fleet` CLI and the `fleet ui` telemetry dashboard read the same manifest, path resolution, and probing rules from `fleet-core`.

![Fleet Telemetry Dashboard](docs/screenshots/fleet-dashboard.png)

## Architecture

- `crates/fleet-core` — Manifest (`fleet.json`), secrets schema (`secrets.json`), path resolution, validation, and wire types
- `crates/fleet-reconcile` — Local & SSH sync, harness symlinks, `tools` rendering, git identity/signing/co-author shim, and host probing
- `crates/fleet-mesh` — Peer-to-peer iroh mesh for live `ObservedHost` snapshots, desired config publishing, and repo-push signals
- `crates/fleet-ui` — Axum HTTP server (`127.0.0.1:4173`) serving the telemetry UI and Deadbolt vault API
- `crates/fleet-cli` — Unified `fleet` binary
- `ui/` — Vite + TypeScript + Effect UI dashboard

---

## Core Setup

### 1. Build and install `fleet`

```bash
cargo build --release --bin fleet
cp target/release/fleet ~/.local/bin/fleet
```

Ensure `~/.local/bin` is on your `PATH`.

### 2. Initialize your config directory

By default, `fleet` looks for `~/.agents/` (override anytime with `--agents-dir <PATH>` or `FLEET_AGENTS_DIR`).

```bash
mkdir -p ~/.agents/skills ~/.agents/tools
cp examples/fleet.minimal.json ~/.agents/fleet.json
```

Create a canonical `~/.agents/SYSTEM.md` if you want shared instructions symlinked into your configured harnesses. For larger starting points, copy [`examples/fleet.multi-host.json`](examples/fleet.multi-host.json) (2 hosts) or [`examples/fleet.full.json`](examples/fleet.full.json) (every major section across 3 hosts).

### 3. Validate and sync locally

```bash
# Check manifest syntax and referential integrity
fleet validate

# Symlink SYSTEM.md, skills, MCP/settings, git config/shim, and tools locally
fleet sync --local
```

### 4. Optional extensions

#### Telemetry UI (`fleet ui`)

Build the frontend bundle and start the local dashboard (default `http://127.0.0.1:4173`):

```bash
pnpm --dir ui install && pnpm --dir ui build
fleet ui
```

> Note: `fleet ui` looks for `ui/dist` under your `agents_dir` (`~/.agents/ui/dist`).

#### Multi-host sync over SSH

Add remote hosts with `"ssh": "<ssh-alias>"` to `fleet.json`, then sync them all (or filter with `--host`):

```bash
fleet sync
fleet sync --host build-box
```

`fleet sync` rsyncs your config directory to each target host, stamps `.fleet-rev` with that host's key, and runs local reconciliation remotely.

#### Live iroh mesh & daemon service

For real-time cross-host status, drift alerts, and push-triggered fast-forward pulls:

```bash
# On the first machine (cockpit): initialize the mesh and print a DocTicket
fleet init

# On each additional host: join using the printed ticket
fleet join <DOC_TICKET>

# Install and start the OS daemon (LaunchAgent on macOS, systemd on Linux)
fleet service install
fleet service status

# Inspect live status and drift across all joined hosts
fleet status
fleet doctor

# Force an on-demand re-probe (sync and upgrade also refresh local fleetd best-effort)
fleet refresh
fleet status --refresh
fleet doctor --refresh
```

#### Deadbolt secrets (`secrets.json`)

Add a `~/.agents/secrets.json` describing your Deadbolt vaults and items (metadata only, never secret values), then manage them via `fleet secrets`:

```bash
fleet secrets validate
fleet secrets status
fleet secrets sync --dry-run
fleet secrets hydrate my-app
fleet secrets run my-app -- npm test
```

![Fleet Deadbolt Vaults](docs/screenshots/fleet-vaults.png)

---

## `fleet.json` Reference

`FleetConfig::load` accepts minimal manifests by defaulting omitted optional sections. If you validate against [`schemas/fleet.schema.json`](schemas/fleet.schema.json), the schema expects the full set of top-level keys (`versions`, `harness`, `profiles`, `secrets`, `accounts`, `hosts`, `projectGroups`, `projects`).

### `hosts`

Defines each machine in your fleet. Keys are canonical host IDs.

```json
"hosts": {
  "laptop": {
    "ssh": null,
    "role": "cockpit",
    "aliases": ["laptop-local"],
    "icon": "macbook",
    "workDir": "~/code",
    "harnesses": ["claude", "pi"],
    "profiles": ["worker"],
    "accounts": { "gh": "gh-dev" },
    "secrets": {}
  },
  "build-box": {
    "ssh": "build-box",
    "role": "remote builder",
    "icon": "server",
    "workDir": "/home/dev/code",
    "harnesses": ["claude", "pi"],
    "profiles": ["worker"],
    "accounts": { "gh": "gh-dev" },
    "secrets": {}
  }
}
```

- `role: "cockpit"` marks the primary orchestrator host (falls back to the first host key if omitted).
- `ssh`: `null` for the local-only host, or an SSH host alias for remote sync.
- `aliases`: alternate OS hostnames matched case-insensitively during local host detection.
- `icon`: optional UI glyph (`globe`, `server`, `cloud`, `macbook`, `mac-mini`, `mac-studio`, `desktop`).
- `workDir`: base directory used when resolving relative project checkout paths.
- `harnesses`: harnesses enabled on this host (controls sync, doctor checks, and upgrades).
- `profiles`: references to keys under top-level `profiles`.
- `accounts`: map of slot name to account ID under top-level `accounts` (or `null`).
- `paseo`: optional `{ "serverId": "...", "peers": ["build-box"] }` metadata.
- `piRoam`, `exeGateway`: optional boolean host flags.

### `harness`

Configures target paths, defaults, hooks, and plugin kits for each supported harness: `claude`, `agy`, `pi`, `codex`, and `paseo`.

```json
"harness": {
  "claude": {
    "instructionsTarget": "~/.claude/CLAUDE.md",
    "skillsTarget": "~/.claude/skills",
    "agentsTarget": "~/.claude/agents",
    "mcpTarget": "~/.claude.json",
    "settingsTarget": "~/.claude/settings.json",
    "settings": {},
    "hooks": {}
  },
  "agy": {
    "instructionsTarget": "~/.gemini/GEMINI.md",
    "mcpTarget": "~/.gemini/antigravity/mcp_config.json",
    "hooksTarget": "~/.gemini/hooks.json",
    "hooks": {},
    "plugins": []
  },
  "pi": {
    "instructionsTarget": "~/.pi/agent/AGENTS.md",
    "mcpTarget": "~/.pi/agent/mcp.json",
    "settingsTarget": "~/.pi/agent/settings.json",
    "defaultProvider": "anthropic",
    "defaultModel": "claude-sonnet-4-5",
    "defaultThinkingLevel": "medium",
    "enabledModels": ["anthropic/claude-sonnet-4-5"],
    "piKit": {
      "source": "~/.agents/tools/pi-kit",
      "disabledExtensions": []
    }
  },
  "codex": {
    "instructionsTarget": "~/.codex/AGENTS.md"
  },
  "paseo": {
    "configTarget": "~/.paseo/config.json",
    "pluginKit": {
      "project": "paseo-kit",
      "pluginsDir": "~/.paseo/plugins",
      "plugins": ["notify"]
    }
  }
}
```

### `git`

Declarative git author identity, per-host SSH commit signing, and a zero-steering `Co-authored-by` shim reconciled during `fleet sync --local`.

```json
"git": {
  "user": {
    "name": "Dev User",
    "email": "dev@example.com"
  },
  "signing": {
    "enabled": true,
    "format": "ssh",
    "defaultKey": "~/.ssh/id_ed25519.pub",
    "hostKeys": {
      "build-box": "~/.ssh/build_box_ed25519.pub"
    }
  },
  "coAuthor": {
    "enabled": true,
    "skipPublic": true,
    "harnesses": {
      "claude": { "label": "Claude", "email": "claude@example.com" },
      "pi": { "label": "Pi", "email": "pi@example.com" }
    }
  }
}
```

- `signing.format`: `"ssh"` (default), `"openpgp"`, or `"x509"`. Every key in `signing.hostKeys` is validated against `hosts`.
- `coAuthor`: the `~/.local/bin/git` shim stamps `Co-authored-by` trailers automatically when running inside a recognized harness without requiring prompt instructions. Set `skipPublic: true` to automatically skip trailers in repositories marked `"visibility": "public"` in `projects`, or set `FLEET_NO_COAUTHOR=1` to opt out for any single command.

### `skills`

Controls shared skill synchronization from `~/.agents/skills/`.

```json
"skills": {
  "localOnly": ["machine-specific-skill"]
}
```

Skills listed in `skills.localOnly` are excluded when syncing to remote hosts.

### `tools`

Declaratively manages CLI tool config files across hosts.

```json
"tools": {
  "my-cli": {
    "description": "Shared CLI configuration",
    "hosts": "all",
    "files": [
      {
        "target": "~/.config/my-cli/config.toml",
        "format": "toml-merge",
        "mode": "0600",
        "content": {
          "telemetry": false,
          "token": "{{ deadbolt://personal/my-cli/api_token }}"
        },
        "hostOverrides": {
          "build-box": {
            "telemetry": true
          }
        }
      }
    ]
  }
}
```

- `hosts`: `"all"`, a single host ID string, or an array of host IDs (also allowed per entry in `files[]`).
- `format`: `"file"`, `"json"`, `"json-merge"`, `"toml"`, `"toml-merge"`, or `"text"`.
- `source`: optional path to a template/file inside `~/.agents/` (used with `file`/`text` or structured formats).
- `mode`: optional 4-digit octal permission string (e.g. `"0600"`).
- `hostOverrides`: per-host overrides merged into `content` when rendering for that host.
- Templates: `{{ deadbolt://vault/item/field }}` placeholders are resolved from Deadbolt during `fleet sync --local` without storing secrets in `fleet.json`.

### `versions`

Pins harness and tool versions checked by `fleet doctor` and aligned by `fleet upgrade`.

```json
"versions": {
  "harnesses": {
    "claude": "2.1.0",
    "pi": "1.0.0"
  },
  "tools": {
    "gh": "2.65.0",
    "node": "22.14.0",
    "rustc": "1.85.0"
  },
  "toolsByOs": {
    "darwin": {
      "brew-tool": "1.0.0"
    },
    "linux": {
      "apt-tool": "2.0.0"
    }
  }
}
```

### `projects` & `projectGroups`

Maps repositories to host groups, optional extra hosts, and per-host checkout paths.

```json
"projectGroups": {
  "all-hosts": ["laptop", "build-box"],
  "desktop": ["laptop"]
},
"projects": {
  "web-app": {
    "repo": "acme/web-app",
    "group": "all-hosts",
    "role": "main",
    "visibility": "private",
    "hostPaths": {
      "laptop": "apps/web-app"
    },
    "extraHosts": []
  },
  "cli-tool": {
    "repo": "acme/cli-tool",
    "group": "desktop",
    "extraHosts": ["build-box"],
    "role": "main",
    "visibility": "public"
  }
}
```

- Target hosts for a project are `projectGroups[group]` unioned with `extraHosts`.
- Relative `hostPaths[host]` values resolve under that host's `workDir`; absolute paths are used as-is.
- If `hostPaths[host]` is omitted, the destination defaults to `<workDir>/<project-key>`.
- Optional `instances` maps named sub-instances to `{ "host": "...", "path": "..." }` (plus optional metadata like `domain`, `worker`, `repo`).

---

## CLI Command Reference

Global flag (accepted before any subcommand):

- `--agents-dir <PATH>` — override config directory (defaults to `FLEET_AGENTS_DIR` or `~/.agents`).

### Config & Sync

| Command | Description |
| --- | --- |
| `fleet validate` | Validate `fleet.json` (and `secrets.json` if present) for syntax and referential integrity. |
| `fleet sync [--local] [--as <HOST>] [--host <H1,H2>]` | Rsync `~/.agents` across hosts and run local reconciliation. `--local` runs only on the current machine; `--as` overrides local host identity; `--host` filters targets. |
| `fleet install-git-shim` | Install the transparent `~/.local/bin/git` shim for push signals and harness `Co-authored-by` trailers. |

### Telemetry & Diagnostics

| Command | Description |
| --- | --- |
| `fleet status [--json] [--data-dir <PATH>]` | Show live observed versions, auth, drift, and snapshot age across hosts (falls back to local probe if daemon is stopped). |
| `fleet doctor [--data-dir <PATH>]` | Compare observed host snapshots against pinned `versions` and auth status in `fleet.json`. |
| `fleet accounts [--host <H1,H2>]` | Print the canonical account matrix from `fleet.json`. |
| `fleet upgrade [--host <H1,H2>] [--only <T1,T2>] [--latest] [--dry-run]` | Align installed harnesses/tools to pinned versions in `fleet.json`. |
| `fleet ui [--host/--bind <ADDR>] [--port <PORT>] [--as <HOST>]` | Serve the Fleet Telemetry UI HTTP server (defaults to `127.0.0.1:4173`). |

### Projects

| Command | Description |
| --- | --- |
| `fleet projects status [--host <H1,H2>]` | Show project checkout and Paseo registration status across hosts. |
| `fleet projects sync [--host <H1,H2>] [--dry-run]` | Clone missing repos, fix remotes, and register projects in Paseo. |
| `fleet projects pull [NAME] [--cwd <PATH>] [--dry-run]` | Safely fast-forward-pull managed project(s) on this host (skips dirty trees or non-default branches). |

### Secrets (Deadbolt)

| Command | Description |
| --- | --- |
| `fleet secrets validate` | Validate `secrets.json` against `fleet.json`. |
| `fleet secrets status [--host <HOST>]` | Compare Deadbolt vaults/items against `secrets.json` (masked metadata only). |
| `fleet secrets sync [--dry-run] [--vault <VAULT>] [--item <ITEM>]` | Sync secret sources into Deadbolt vaults. |
| `fleet secrets hydrate <TARGET> [--dir <DIR>]` | Inject Deadbolt secrets into an item's `targetFile` via an ephemeral `0600` template. |
| `fleet secrets run <ITEM> -- <CMD...>` | Run a command with secrets injected via `deadbolt run`. |
| `fleet secrets push <VAULT> <ITEM> [--file <PATH>]` | Push `KEY=VALUE` pairs from a file or stdin into Deadbolt as `:secret` fields. |

### Mesh & Daemon

| Command | Description |
| --- | --- |
| `fleet init [--data-dir <PATH>]` | Initialize a new iroh fleet document and print a shareable `DocTicket`. |
| `fleet join <TICKET> [--data-dir <PATH>]` | Join an existing fleet mesh document using a `DocTicket`. |
| `fleet invite [--data-dir <PATH>]` | Print the current fleet `DocTicket` invite. |
| `fleet daemon [--data-dir <PATH>] [--as <HOST>]` | Run the event-driven fleet daemon (iroh mesh + Unix IPC). |
| `fleet service install [--data-dir <PATH>] [--as <HOST>]` | Install and start the daemon OS service (LaunchAgent on macOS, systemd on Linux). |
| `fleet service uninstall` | Stop and remove the fleet daemon OS service. |
| `fleet service status` | Show the fleet daemon OS service status. |
| `fleet publish-desired [--data-dir <PATH>]` | Publish `fleet.json`, `SYSTEM.md`, `secrets.json`, and `skills/` to the running mesh. |
| `fleet emit-push [--cwd <PATH>] [--repo <REPO>] [--branch <BRANCH>] [--sha <SHA>] [--data-dir <PATH>]` | Emit a repository push signal to the local fleet daemon. |

---

## Development

```bash
# Run all Rust tests
cargo test --workspace

# Build and typecheck the telemetry UI
pnpm --dir ui install
pnpm --dir ui typecheck
pnpm --dir ui build
```

See [`AGENTS.md`](AGENTS.md) for repository conventions and architecture notes.
