use anyhow::{Result, bail};

pub const GUIDE_TOPICS: &[&str] = &[
    "overview",
    "sync",
    "secrets",
    "upgrade",
    "doctor",
    "mesh",
    "list",
];

const GUIDE_OVERVIEW: &str = "\
fleet — declarative P2P fleet orchestrator & reconciler
global: --agents-dir <PATH> (or $FLEET_AGENTS_DIR, default ~/.agents)
commands:
  status [--json] [--refresh] [--data-dir <P>] live host table (compact when piped)
  doctor [--refresh] [--data-dir <P>]          check pins, drift, and auth vs fleet.json
  refresh [--local] [--host <H>] [--data-dir <P>]  re-probe daemon snapshot(s)
  validate                                  validate fleet.json and secrets.json
  sync [--local] [--as <H>] [--host <H>]    rsync ~/.agents & apply fleet.json
  accounts [--host <H>]                     canonical account matrix (compact piped)
  projects status [--host <H>]              checkout & Paseo registration matrix
  projects sync [--host <H>] [--dry-run]    clone missing repos, fix origins, register
  projects pull [name] [--cwd <P>] [--dry-run]  safe fast-forward pull
  upgrade [--host <H>] [--only <T>] [--latest] [--dry-run]
  uninstall [tools...] [--only <T>] [--host <H>] [--dry-run] [--purge]
  secrets <validate|status|sync|backup|hydrate|run|push>
  daemon [--data-dir <P>] [--as <H>]        run iroh mesh + Unix IPC daemon
  init | join <ticket> | invite             bootstrap or inspect mesh DocTicket
  publish-desired [--data-dir <P>]          push desired config files to mesh
  emit-push [--cwd <P>] [--repo R] [--branch B] [--sha S]
  install-git-shim                          install ~/.local/bin/git push-signal shim
  service <install|uninstall|status>        manage LaunchAgent / systemd daemon
  ui [--host H] [--port P] [--as H]         serve telemetry UI (127.0.0.1:4173)
  guide [topic]                             this offline cheat sheet
exit codes:
  0  success / healthy / valid
  1  error, validation failure, drift/doctor issue, or partial host failure
pitfalls:
  - piped stdout auto-switches status/doctor/accounts/projects to compact lines
  - --host and --only accept comma-separated values (e.g. --host a,b)
  - doctor checks local host only when fleet daemon is not running
  - never commit secret values; use {{ deadbolt://vault/item/field }} refs
topics: fleet guide <overview|sync|secrets|upgrade|doctor|mesh|list>
";

const GUIDE_SYNC: &str = "\
fleet sync — distribute ~/.agents & reconcile fleet.json locally/remotely
usage:
  fleet sync                                local reconcile + rsync all remote hosts
  fleet sync --local [--as <host>]          local host only (no SSH/rsync)
  fleet sync --host <h1,h2>                 filter target hosts (comma-separated)
  fleet --agents-dir <path> sync --local    use non-default config directory
what local sync applies:
  - SYSTEM.md symlinks into configured harnesses
  - shared skills/ (respects skills.localOnly)
  - profiles, MCP config, settings, and tools.<name>.files templates
  - git identity & signing (or cleans legacy co-author artifacts)
  - writes .fleet-rev stamp with host key
  - best-effort refreshes local fleetd snapshot (silent if daemon absent)
projects sync & pull:
  fleet projects status [--host <h1,h2>]    verify disk git origins & Paseo state
  fleet projects sync [--host <h>] [--dry-run]
  fleet projects pull [name] [--cwd <path>] [--dry-run]
    safe ff-only only; skips dirty trees, detached HEAD, non-default branch
exit codes:
  0  all selected hosts reconciled cleanly
  1  config/load error or one or more remote hosts failed
pitfalls:
  - --as <host> overrides local host detection (used with --local or daemon)
  - remote sync uses SSH with local keys (no interactive agent prompts)
  - run `fleet validate` before syncing after editing fleet.json
  - use `fleet publish-desired` to broadcast desired config over the iroh mesh
next: fleet validate && fleet sync --local
";

const GUIDE_SECRETS: &str = "\
fleet secrets — Deadbolt manifest validation, sync, backup, hydration & run
usage:
  fleet secrets validate                    validate secrets.json against fleet.json
  fleet secrets status [--host <host>]      compare Deadbolt vaults/items (masked only)
  fleet secrets sync [--dry-run] [--vault V] [--item I]
  fleet secrets backup [--dry-run] [--vault V] [--item I] [--force] [--json]
  fleet secrets hydrate <target> [--dir <repo-root>]
  fleet secrets run <item> -- <cmd...>      exec command with injected env vars
  fleet secrets push <vault> <item> [--file <KEY=VALUE>] [--no-backup]
flags:
  --dry-run   preview sync/backup items without writing secret values
  --vault     limit sync/backup to a single Deadbolt vault name
  --item      limit sync/backup to a single item name
  --force     re-write 1Password Secure Notes even when meta_sha256 matches
  --json      emit structured JSON output on backup
  --no-backup skip automatic best-effort cold backup after push
  --dir       override target repo root for hydrate
  --file      read KEY=VALUE pairs from file instead of stdin on push
  --host      target host from fleet.json for status (default: local)
exit codes:
  0  success / manifest valid / all items aligned (or child cmd exit code on run)
  1  validation error, missing vault/item, Deadbolt/op error, or drift
pitfalls:
  - secrets.json stores metadata/refs only — never raw secret values
  - backup uses OP_SERVICE_ACCOUNT_TOKEN from Deadbolt tokenRef (never interactive op)
  - backup never deletes items from 1Password; push auto-mirrors best-effort
  - always pass `--` before command flags in `fleet secrets run <item> -- cmd`
  - push reads stdin if --file is omitted; never echo secrets in terminal logs
next: fleet secrets validate && fleet secrets status
";

const GUIDE_UPGRADE: &str = "\
fleet upgrade / uninstall — align or remove fleet-managed tools
usage:
  fleet upgrade [--host <h1,h2>] [--only <t1,t2>] [--latest] [--dry-run]
  fleet uninstall [tools...] [--only <t1,t2>] [--host <h1,h2>] [--dry-run] [--purge]
  alias: `fleet remove` == `fleet uninstall`
flags:
  --host <h1,h2>   comma-separated host filter from fleet.json
  --only <t1,t2>   comma-separated tool filter (built-in + declarative tools)
  --latest         ignore pinned versions in fleet.json and install latest
  --dry-run        print resolved commands without executing them
  --purge          (uninstall) also rm -f tools.<name>.files targets on each host
version pin precedence (declarative tools):
  1. versions.toolsByOs.<os>.<tool>
  2. versions.toolchains.<tool>
  3. versions.tools.<tool>
command template precedence:
  upgrade:   byOs.<os> > latestCommand (if --latest or unpinned) > command
  uninstall: byOs.<os> > command
exit codes:
  0  all hosts completed with rc 0
  1  unknown tool/host, missing tool on uninstall, or any host failed
pitfalls:
  - uninstall requires at least one tool (never uninstalls all implicitly)
  - only tools with `uninstall` config in fleet.json can be uninstalled
  - tools.<name>.hosts scopes both upgrade and uninstall per host
  - always preview first with --dry-run (and --purge before deleting configs)
next: fleet upgrade --dry-run
";

const GUIDE_DOCTOR: &str = "\
fleet doctor — check observed host snapshots vs fleet.json pins & drift
usage:
  fleet doctor [--refresh] [--data-dir <path>]
  fleet status [--json] [--refresh] [--data-dir <path>]
  fleet refresh [--local] [--host <h1,h2>] [--data-dir <path>]
  fleet validate
what doctor checks:
  - pinned versions (harnesses, ades, tools) vs observed host snapshots
  - config revision drift vs cockpit host's agents_rev
  - auth / service health reported in observed snapshots
data source:
  - queries running fleet daemon via Unix IPC for all mesh hosts
  - --refresh asks local fleetd to re-probe first (silent if daemon absent)
  - sync/upgrade auto-refresh local fleetd best-effort after running
  - if daemon is not running, probes local host only and logs a note to stderr
exit codes:
  0  no issues found across checked hosts
  1  one or more issues/drift detected, or fleet.json failed to load
output format:
  - TTY: human summary (`host: OK` or `N issue(s) found:` + bullet list)
  - piped stdout: compact lines (`ok hosts=...` or `issue: ...`)
common remediation:
  - config drift / stale rev  -> fleet sync (or fleet sync --local)
  - version mismatch          -> fleet upgrade --dry-run --only <tool>
  - manifest schema error     -> fleet validate
  - daemon not running        -> fleet service status | fleet service install
pitfalls:
  - doctor exits 1 on findings — check stdout for exact issues before retrying
  - use `fleet status --json` when scripts need structured per-host snapshots
next: fleet validate
";

const GUIDE_MESH: &str = "\
fleet mesh — iroh peer-to-peer daemon, tickets, desired config & push signals
usage:
  fleet init [--data-dir <path>]              create fleet doc, print DocTicket
  fleet join <ticket> [--data-dir <path>]     join existing mesh with DocTicket
  fleet invite [--data-dir <path>]            print current fleet DocTicket
  fleet daemon [--data-dir <path>] [--as <H>] run mesh node + Unix IPC server
  fleet service install [--data-dir <P>] [--as <H>]
  fleet service uninstall | status
  fleet refresh [--local] [--host <h1,h2>] [--data-dir <P>]  re-probe observed state
  fleet publish-desired [--data-dir <path>]   publish fleet.json, SYSTEM.md, secrets.json, skills/
  fleet emit-push [--cwd <P>] [--repo R] [--branch B] [--sha S] [--data-dir <P>]
  fleet install-git-shim                      install ~/.local/bin/git push-signal shim
  fleet ui [--host H] [--port P] [--as H]     serve dashboard (default 127.0.0.1:4173)
state directory:
  --data-dir overrides $XDG_DATA_HOME/fleet (default ~/.local/share/fleet)
what publish-desired uploads:
  top-level: fleet.json, SYSTEM.md, secrets.json, mcp.json
  dirs:      skills/, icons/, ui/src/icons/ (skips .git, node_modules, .DS_Store)
exit codes:
  0  command succeeded / daemon exited cleanly
  1  missing fleet_doc.json, daemon unreachable, IPC error, or publish failure
pitfalls:
  - `publish-desired` and `emit-push` require a running `fleet daemon`
  - `invite` queries the daemon first, then falls back to saved fleet_doc.json
  - `--as <host>` overrides local host identity on multi-interface machines
  - `service install` sets up LaunchAgent (macOS) or systemd (Linux)
next: fleet service status
";

const GUIDE_LIST: &str = "\
fleet guide topics (offline, zero network/SSH):
  overview  (default) core commands, global flags, exit codes, pitfalls
  sync      fleet sync, projects sync/pull, local reconciliation
  secrets   fleet secrets validate/status/sync/hydrate/run/push
  upgrade   fleet upgrade & uninstall flags, precedence, --purge
  doctor    fleet doctor checks, daemon fallback, remediation
  mesh      iroh init/join/invite, daemon, service, publish-desired, ui
  list      this topic index
usage: fleet guide [topic]
";

/// Return the offline cheat sheet for `topic` (defaults to `"overview"` when empty/None).
pub fn render_guide(topic: Option<&str>) -> Result<&'static str> {
    let key = topic.unwrap_or("overview").trim().to_ascii_lowercase();
    let key = if key.is_empty() { "overview" } else { &key };
    match key {
        "overview" => Ok(GUIDE_OVERVIEW),
        "sync" => Ok(GUIDE_SYNC),
        "secrets" => Ok(GUIDE_SECRETS),
        "upgrade" | "uninstall" => Ok(GUIDE_UPGRADE),
        "doctor" => Ok(GUIDE_DOCTOR),
        "mesh" => Ok(GUIDE_MESH),
        "list" => Ok(GUIDE_LIST),
        other => bail!(
            "Unknown guide topic '{other}'. Valid: {}\nNext: fleet guide list",
            GUIDE_TOPICS.join(", ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guide_default_and_all_topics_succeed() {
        let default = render_guide(None).unwrap();
        let overview = render_guide(Some("overview")).unwrap();
        assert_eq!(default, overview);
        assert_eq!(render_guide(Some("")).unwrap(), overview);

        for topic in GUIDE_TOPICS {
            let text = render_guide(Some(topic)).unwrap();
            assert!(!text.trim().is_empty(), "empty guide for {topic}");
            let lines = text.lines().count();
            if *topic != "list" {
                assert!(
                    (20..=55).contains(&lines),
                    "guide '{topic}' should be compact (20..=55 lines), got {lines}"
                );
            }
        }
    }

    #[test]
    fn guide_case_insensitive_and_uninstall_alias() {
        assert_eq!(
            render_guide(Some("SYNC")).unwrap(),
            render_guide(Some("sync")).unwrap()
        );
        assert_eq!(
            render_guide(Some("uninstall")).unwrap(),
            render_guide(Some("upgrade")).unwrap()
        );
    }

    #[test]
    fn guide_unknown_topic_has_next_hint() {
        let err = render_guide(Some("bogus")).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("Unknown guide topic 'bogus'"), "msg: {msg}");
        assert!(msg.contains("Next: fleet guide list"), "msg: {msg}");
        assert!(msg.contains("overview"), "msg: {msg}");
    }
}
