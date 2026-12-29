/** The desktop cockpit: every host as a column, with alerts, activity and quotas in a sticky rail. */
import {
  type AccountRow,
  accountGroups,
  accountStatusCell,
  adeRows,
  anyHostHasServerId,
  attention,
  configRev,
  daemon,
  DASH,
  drift,
  extensionRev,
  extensionRows,
  type HostEntry,
  harnessCell,
  harnessRows,
  hookCell,
  hookRows,
  hooksSummary,
  hostCompute,
  hostProjectTotals,
  isSleeping,
  lastSeenAge,
  mcpHarnesses,
  mcpRows,
  meshActivity,
  meshSummary,
  peerSources,
  profileRows,
  type ProjectCell,
  projectGroups,
  projectTotals,
  repoLinks,
  shellCell,
  shortAge,
  shortTarget,
  shortVersion,
  toolchainCell,
  toolchainRows,
  toolRows,
  visibleHosts
} from "./derive.ts"
import type { FleetSnapshot, ProjectPR } from "./domain.ts"
import type { GlyphName } from "./glyphs.ts"
import { Message, type Theme } from "./message.ts"
import {
  alertCount,
  AppIcon,
  AttentionItem,
  CellText,
  Dot,
  ExtensionIcons,
  type Freshness,
  freshnessText,
  GlyphIcon,
  GroupFilter,
  type H,
  HostIcon,
  LiveDot,
  MoonIcon,
  ProjectGroupIcon,
  QuotaLine,
  RefreshIcon,
  RowIcon,
  SectionIcon,
  ThemeToggle,
  ViewSwitch,
  VisibilityBadge,
  VisibilityIcon
} from "./parts.ts"

const MESH_COL = 210

const TopBar = (h: H, s: FleetSnapshot, group: string, freshness: Freshness, refreshing: boolean, theme: Theme) => {
  const mesh = meshSummary(s)
  return h.header.class("topbar").children(
    h.div.class("topbar-state").children(
      ViewSwitch(h, "fleet", (page) => Message.PickedPage({ page })),
      h.p.class("topbar-rev").children(s.rev),
      h.div.class("topbar-mesh").children(
        h.span.class("topbar-metric", mesh.hasSleeping ? "is-sleeping" : "is-ok").children(
          SectionIcon(h, "mesh", 16),
          h.p.children(mesh.text)
        ),
        h.span.class("topbar-metric", s.doctor.length > 0 ? "is-alert" : "is-muted").children(
          SectionIcon(h, "alert", 16),
          h.p.children(alertCount(s.doctor.length))
        )
      )
    ),
    h.div.class("topbar-controls").children(
      GroupFilter(h, s, group),
      h.div.class("live").children(
        LiveDot(h, freshness),
        h.p.attr("role", "status").children(freshnessText(freshness, s.generatedAt)),
        h.button.class("refresh", refreshing && "is-busy")
          .attrs({ type: "button", "aria-label": "Refresh", title: "Refresh" })
          .on("click", Message.ClickedRefresh())
          .children(RefreshIcon(h))
      ),
      ThemeToggle(h, theme)
    )
  )
}

/** Lines from each host to the hosts it peers with. Coordinates scale proportionally with `--column`. */
const Mesh = (h: H, hosts: ReadonlyArray<HostEntry>) => {
  const sources = peerSources(hosts)
  if (sources.length === 0) return null
  const base = 22 + 16 * sources.length
  const totalWidth = Math.max(hosts.length, 1) * MESH_COL
  const lines = sources.flatMap(({ index, targets }, k) => {
    const x = (i: number) => 4.5 + MESH_COL * i + 12 * k
    const y = 12.5 + 16 * k
    const start = x(index)
    const ends = targets.map(x)
    const reach = (edge: number) => {
      const side = Math.sign(edge - start)
      return `M${start} ${base - 10}V${y + 4}Q${start} ${y} ${start + 4 * side} ${y}H${edge - 4 * side}Q${edge} ${y} ${edge} ${y + 4}V${base - 7}`
    }
    const left = Math.min(...ends)
    const right = Math.max(...ends)
    const edges = [...(left < start ? [left] : []), ...(right > start ? [right] : [])]
    const drops = ends.filter((e) => !edges.includes(e)).map((e) => `M${e} ${y}V${base - 7}`)
    return [
      h.path.attrs({
        d: [...edges.map(reach), ...drops].join(""),
        fill: "none",
        stroke: "var(--muted)",
        ...(k === 0 ? {} : { "stroke-dasharray": "3 3" })
      }),
      h.path.attrs({
        d: ends.map((e) => `M${e - 3} ${base - 10}L${e} ${base - 6.5}L${e + 3} ${base - 10}`).join(""),
        fill: "none",
        stroke: "var(--muted)"
      }),
      h.circle.attrs({ cx: `${start}`, cy: `${base - 8}`, r: "2.5", fill: "var(--ink)" })
    ]
  })
  return h.div.class("mesh").style({ height: `${base - 2}px` }).children(
    h.div.class("mesh-text", "label-col").children(...sources.map((source) => h.p.class("small").children(source.label))),
    h.svg.class("mesh-lines").attrs({
      viewBox: `0 0 ${totalWidth} ${base}`,
      preserveAspectRatio: "none",
      "aria-hidden": "true"
    }).style({
      width: `calc(var(--column) * ${hosts.length})`,
      height: `${base}px`
    }).children(...lines)
  )
}

const SectionHeading = (h: H, icon: GlyphName, title: string, extra?: string) =>
  h.div.class("section-head-title").children(
    h.span.class("row-icon").children(SectionIcon(h, icon, 16)),
    h.h2.class("section-title").children(title),
    extra === undefined ? null : h.p.class("small").children(extra)
  )

const HostsSection = (h: H, s: FleetSnapshot, hosts: ReadonlyArray<HostEntry>) => {
  const showServerId = anyHostHasServerId(hosts)
  const hostLabels: ReadonlyArray<{ readonly icon: GlyphName; readonly label: string }> = [
    { icon: "tag", label: "Role" },
    { icon: "cpu", label: "Compute" },
    ...(showServerId ? [{ icon: "hash" as const, label: "Server ID" }] : []),
    { icon: "folder", label: "Work dir" },
    { icon: "shell", label: "Shell" },
    { icon: "radio", label: "Mesh peer, last seen" },
    { icon: "pulse", label: "Daemon, drift" },
    { icon: "commit", label: "Desired config rev" }
  ]
  return h.section.class("hosts").attr("aria-label", "Hosts").children(
    h.div.class("label-col").children(
      SectionHeading(h, "hosts", "Hosts"),
      ...hostLabels.map(({ icon, label }) =>
        h.div.class("host-label-row").children(
          h.span.class("row-icon", "tone-muted").children(SectionIcon(h, icon, 14)),
          h.p.class("host-line", "tone-dim").children(label)
        )
      )
    ),
    ...hosts.map(({ id, host }) => {
      const state = daemon(s, id)
      const drifted = drift(s, id)
      const sleeping = isSleeping(s, id)
      const age = lastSeenAge(s, id)
      const compute = hostCompute(s, id)
      const rev = configRev(s, id)
      const sh = shellCell(s, id)
      return h.div.key(id).class("host", sleeping && "is-sleeping").children(
        h.div.class("host-name").children(HostIcon(h, host.icon, 16), h.h3.children(id)),
        h.p.class("host-line", "tone-dim", "truncate").attr("title", host.role).children(host.role),
        h.p.class("host-line", "mono", "tone-soft").children(compute),
        showServerId
          ? h.p.class("host-line", "mono", "tone-ink", "truncate").attr("title", host.paseo?.serverId ?? DASH).children(host.paseo?.serverId ?? DASH)
          : null,
        h.p.class("host-line", "mono", "tone-soft", "truncate").attr("title", host.workDir).children(host.workDir),
        h.p.class("host-line", "mono", sh.tone === "alert" && !sleeping ? "tone-alert" : "tone-soft", "truncate")
          .attrs(sh.title === undefined ? {} : { title: sh.title })
          .children(sh.text),
        h.div.class("host-daemon").children(
          sleeping ? MoonIcon(h, 11) : Dot(h, state.health === "down" ? "down" : state.health === "pending" ? "pending" : "ok"),
          h.p.class("host-line", sleeping ? "tone-dim" : state.health === "down" ? "tone-alert" : "tone-ink")
            .children(sleeping ? "sleeping" : state.health === "down" ? "offline" : state.health === "pending" ? "probing" : "online"),
          age === null ? null : h.p.class("host-line", "tone-dim").children(age)
        ),
        h.div.class("host-daemon").children(
          sleeping ? MoonIcon(h, 11) : Dot(h, state.health),
          h.p.class("host-line", sleeping ? "tone-dim" : state.health === "down" ? "tone-alert" : "tone-ink")
            .attrs(state.title === undefined ? {} : { title: state.title })
            .children(state.text),
          !sleeping && drifted !== null ? h.p.class("host-line", drifted.tone === "alert" ? "tone-alert" : "tone-dim")
            .attrs(drifted.title === undefined ? {} : { title: drifted.title })
            .children(drifted.text) : null
        ),
        h.p.class("host-line", "mono", rev.tone === "alert" && !sleeping ? "tone-alert" : "tone-soft")
          .attrs(rev.title === undefined ? {} : { title: rev.title })
          .children(rev.text)
      )
    })
  )
}

const ProfilesSection = (h: H, s: FleetSnapshot, hosts: ReadonlyArray<HostEntry>) => {
  const rows = profileRows(s)
  return h.section.class("block").attr("aria-label", "Profiles").children(
    h.div.class("block-head").children(
      h.div.class("label-col").children(SectionHeading(h, "profiles", "Profiles")),
      ...hosts.map(({ id, host }) => h.p.key(id).class("cell", "small").children(`${host.profiles.length} of ${rows.length}`))
    ),
    ...rows.map((row) =>
      h.div.key(row.id).class("row").children(
        h.p.class("label-col", "row-name").attr("title", row.notes).children(row.name),
        ...hosts.map(({ id, host }) =>
          h.div.key(id).class("cell", "profile-cell").children(
            ...(host.profiles.includes(row.id)
              ? [row.glyph === null ? null : GlyphIcon(h, row.glyph, 14), h.p.class("mono", "tone-soft", "truncate").children(row.model)]
              : [h.p.class("mono", "tone-muted").children(DASH)])
          )
        )
      )
    )
  )
}

const RowLabel = (h: H, id: string, meta: string, mono: boolean, title: string, manifestIcon?: string) =>
  h.div.class("label-col", "row-label").children(
    h.div.class("row-icon").children(RowIcon(h, id, 14, manifestIcon)),
    h.p.class("row-name", "row-id").children(id),
    h.p.class(mono ? "mono" : "small").attr("title", title).children(meta)
  )

const AdeSection = (h: H, s: FleetSnapshot, hosts: ReadonlyArray<HostEntry>) => {
  const rows = adeRows(s)
  if (rows.length === 0) return null
  return h.section.class("block").attr("aria-label", "ADE").children(
    h.div.class("block-head").children(
      h.div.class("label-col").children(SectionHeading(h, "hosts", "ADE")),
      h.p.class("small").children("Agent Development Environments orchestrating hosts and workspaces.")
    ),
    ...rows.map((row) =>
      h.div.key(`ade-${row.id}`).class("row").children(
        RowLabel(h, row.id, shortVersion(row.pinned), true, row.pinned, row.icon),
        ...hosts.map((entry) => CellText(h, harnessCell(s, entry, row), "cell"))
      )
    )
  )
}

const HarnessesSection = (h: H, s: FleetSnapshot, hosts: ReadonlyArray<HostEntry>) => {
  const rows = harnessRows(s)
  if (rows.length === 0) return null
  return h.section.class("block").attr("aria-label", "Harnesses").children(
    h.div.class("block-head").children(
      h.div.class("label-col").children(SectionHeading(h, "harnesses", "Harnesses")),
      h.p.class("small").children("Coding harnesses: pinned version and auth state.")
    ),
    ...rows.map((row) =>
      h.div.key(row.id).class("row").children(
        RowLabel(h, row.id, shortVersion(row.pinned), true, row.pinned, row.icon),
        ...hosts.map((entry) => CellText(h, harnessCell(s, entry, row), "cell"))
      )
    )
  )
}

const ToolsSection = (h: H, s: FleetSnapshot, hosts: ReadonlyArray<HostEntry>) => {
  const rows = toolRows(s)
  if (rows.length === 0) return null
  return h.section.class("block").attr("aria-label", "Harness Tools").children(
    h.div.class("block-head").children(
      h.div.class("label-col").children(SectionHeading(h, "config", "Harness Tools")),
      h.p.class("small").children("Dev-loop tools and configs synced across hosts for agent consistency.")
    ),
    ...rows.map((row) =>
      h.div.key(`tool-${row.id}`).class("row").children(
        RowLabel(h, row.id, row.pinned === "synced" ? "synced" : shortVersion(row.pinned), row.pinned !== "synced", row.pinned),
        ...hosts.map((entry) => CellText(h, harnessCell(s, entry, row), "cell"))
      )
    )
  )
}

const HarnessConfigSection = (h: H, s: FleetSnapshot, hosts: ReadonlyArray<HostEntry>) => {
  const rows = extensionRows(s)
  if (rows.length === 0) return null
  return h.section.class("block").attr("aria-label", "Harness Config").children(
    h.div.class("block-head").children(
      h.div.class("label-col").children(SectionHeading(h, "pin", "Harness Config")),
      h.p.class("small").children("Hooks, plugins, and extensions loaded into each harness.")
    ),
    ...rows.map((row) =>
      h.div.key(`ext-${row.id}`).class("row").children(
        RowLabel(h, row.id, row.kind, false, row.kind),
        ...hosts.map(({ id, host }) => {
          const rev = extensionRev(s, id, row.id)
          return h.div.key(id).class("cell", "glyph-row").children(
            ...ExtensionIcons(h, s, row, host.harnesses),
            rev === null ? null : h.p.class("mono", "tone-soft").children(rev)
          )
        })
      )
    )
  )
}

const HooksSection = (h: H, s: FleetSnapshot, hosts: ReadonlyArray<HostEntry>) => {
  const rows = hookRows(s)
  if (rows.length === 0) return null
  const summary = hooksSummary(s)
  return h.section.class("block").attr("aria-label", "Hooks").children(
    h.div.class("block-head").children(
      h.div.class("label-col").children(SectionHeading(h, "pin", "Hooks")),
      h.p.class("small", summary.includes("alert") && "tone-alert").children(summary)
    ),
    ...rows.map((row) =>
      h.div.key(`hook-${row.id}`).class("row", "hook-row").children(
        h.div.class("label-col", "hook-label").children(
          h.div.class("hook-head").children(
            h.div.class("row-icon").children(RowIcon(h, row.harness, 14, s.manifest.harness[row.harness]?.icon, row.harness)),
            h.p.class("row-name", "truncate").attr("title", row.name ? `${row.harness} · ${row.name} · ${row.event}` : `${row.harness} · ${row.event}`).children(
              row.name ? `${row.name} · ${row.event}` : row.event
            ),
            row.matcher === undefined ? null : h.span.class("hook-matcher", "mono").attr("title", `matcher: ${row.matcher}`).children(row.matcher)
          ),
          h.div.class("hook-meta").children(
            h.span.class("mono", "hook-cmd", "truncate").attr("title", row.command).children(row.commandLabel),
            row.target ? h.span.class("small", "tone-muted", "truncate").attr("title", row.target).children(shortTarget(row.target)) : null
          )
        ),
        ...hosts.map((entry) => CellText(h, hookCell(s, entry, row), "cell"))
      )
    )
  )
}

const McpCellView = (h: H, s: FleetSnapshot, { id, host }: HostEntry, row: { readonly id: string; readonly transport: string }) => {
  const status = s.status[id]
  if (status === undefined || isSleeping(s, id)) {
    return h.div.key(id).class("cell").children(h.p.class("tone-muted").children("-"))
  }
  if (status.error !== undefined) {
    return h.div.key(id).class("cell").children(h.p.class("tone-muted").attr("title", status.error).children("unreachable"))
  }
  const server = status.mcp?.servers?.[row.id]
  if (server === undefined) {
    return h.div.key(id).class("cell").children(h.p.class("tone-muted").children("-"))
  }
  const active = mcpHarnesses(s).filter((k) => host.harnesses.includes(k))
  const details = active.map((k) => `${k}: ${server.harnesses[k] ?? "missing"}`).join(" · ")
  const title = `${row.transport} · ${details}${server.binOk ? "" : " · binary missing"}`
  return h.div.key(id).class("cell", "mcp-cell").attr("title", title).children(
    ...active.map((k) => {
      const st = !server.binOk ? "err" : (server.harnesses[k] ?? "missing")
      const cls = st === "err" || st === "auth" || st === "missing" || st === "disabled"
        ? "is-alert"
        : st === "untrusted"
        ? "is-muted"
        : "is-ok"
      return h.span.key(k).class("mcp-h", cls).attr("title", `${id} · ${k}: ${st}`).children(
        RowIcon(h, k, 13, s.manifest.harness[k]?.icon, `${k}: ${st}`)
      )
    })
  )
}

const McpSection = (h: H, s: FleetSnapshot, hosts: ReadonlyArray<HostEntry>) => {
  const rows = mcpRows(s)
  if (rows.length === 0) return null
  return h.section.class("block").attr("aria-label", "MCP").children(
    h.div.class("block-head").children(
      h.div.class("label-col").children(SectionHeading(h, "mcp", "MCP")),
      h.p.class("small").children("Server × host × harness. Red = error or needs auth.")
    ),
    ...rows.map((row) =>
      h.div.key(`mcp-${row.id}`).class("row").children(
        RowLabel(h, row.id, row.transport, false, `${row.id} (${row.transport})`),
        ...hosts.map((entry) => McpCellView(h, s, entry, row))
      )
    )
  )
}

const ToolchainsSection = (h: H, s: FleetSnapshot, hosts: ReadonlyArray<HostEntry>) => {
  const rows = toolchainRows(s)
  if (rows.length === 0) return null
  return h.section.class("block").attr("aria-label", "Toolchains").children(
    h.div.class("block-head").children(
      h.div.class("label-col").children(SectionHeading(h, "toolchains", "Toolchains")),
      h.p.class("small").children("Same compilers, package managers and CLI staples on every host.")
    ),
    ...rows.map((row) =>
      h.div.key(row.id).class("row").children(
        RowLabel(h, row.id, row.pinned === null ? "-" : shortVersion(row.pinned), true, row.pinned ?? "Not present in snapshot"),
        ...hosts.map((entry) => CellText(h, toolchainCell(s, entry, row), "cell"))
      )
    )
  )
}

const ProjectCellTooltip = (cell: ProjectCell): string => {
  const parts: Array<string> = [cell.host]
  if (cell.git?.branch) parts.push(cell.git.branch)
  if (cell.git?.sha) parts.push(`${cell.git.sha}${cell.git.dirty ? " (dirty)" : ""}`)
  if (cell.git?.subject) parts.push(cell.git.subject)
  const age = shortAge(cell.git?.ts)
  if (age) parts.push(`${age} ago`)
  if (cell.deploys) parts.push(`Deploys to ${cell.deploys}`)
  return parts.join(" · ")
}

const ProjectCellView = (h: H, projectId: string, cell: ProjectCell) => {
  if (cell.state === "-") {
    return h.div.key(cell.host).class("cell", "project-cell").children(
      h.p.class("tone-muted").attr("aria-label", "not assigned").children(DASH)
    )
  }
  if (cell.state === "ok") {
    const sha = cell.git?.sha
    const label = sha ? `${sha.slice(0, 7)}${cell.git?.dirty ? "*" : ""}` : "ok"
    return h.div.key(cell.host).class("cell", "project-cell").children(
      h.button.class("project-cell-btn")
        .attrs({ type: "button", title: ProjectCellTooltip(cell) })
        .on("click", Message.PickedProject({ id: projectId }))
        .children(
          Dot(h, "ok"),
          h.span.class("mono", "project-sha", cell.git?.dirty && "is-dirty").children(label),
          cell.deploys === null ? null : h.span.class("small", "truncate").children(cell.deploys)
        )
    )
  }
  return h.div.key(cell.host).class("cell", "project-cell").children(
    h.button.class("project-cell-btn")
      .attrs({ type: "button", title: cell.state === "ERR" ? "Host unreachable" : "Assigned, but not found on this host" })
      .on("click", Message.PickedProject({ id: projectId }))
      .children(h.span.class("badge", cell.state === "ERR" && "badge-err").children(cell.state))
  )
}

export type ProjectPopoverState = {
  readonly id: string
  readonly loading: boolean
  readonly error: string | null
  readonly prs: ReadonlyArray<ProjectPR>
} | null

const ProjectPopover = (h: H, s: FleetSnapshot, popover: ProjectPopoverState) => {
  if (popover === null) return null
  const project = s.manifest.projects[popover.id]
  if (project === undefined) return null
  const links = repoLinks(project.repo)
  const hostEntries = Object.keys(s.manifest.hosts).flatMap((hostId) => {
    const state = s.projects[popover.id]?.[hostId]
    const git = s.projectMeta?.[popover.id]?.[hostId] ?? null
    if ((state === undefined || state === "-") && git === null) return []
    return [{ hostId, state: state ?? "-", git }]
  })

  return h.div.class("pp-backdrop").children(
    h.div.class("pp-scrim").attr("aria-hidden", "true").on("click", Message.ClosedProject()),
    h.div.class("pp-card").attrs({ role: "dialog", "aria-modal": "true", "aria-label": popover.id }).children(
      h.div.class("pp-head").children(
        h.div.class("pp-title").children(
          AppIcon(h, popover.id, 18),
          h.h2.children(popover.id),
          VisibilityBadge(h, project.visibility, 11)
        ),
        h.button.class("pp-close").attr("type", "button").on("click", Message.ClosedProject()).children("Close")
      ),
      links === null
        ? h.p.class("small").children("Local only, no GitHub repository configured.")
        : h.div.class("pp-links").children(
          h.a.class("pp-link").attrs({ href: links.prs, target: "_blank", rel: "noreferrer" }).children("PRs"),
          h.a.class("pp-link").attrs({ href: links.commits, target: "_blank", rel: "noreferrer" }).children("Commits"),
          h.a.class("pp-link").attrs({ href: links.issues, target: "_blank", rel: "noreferrer" }).children("Issues"),
          h.a.class("pp-link").attrs({ href: links.actions, target: "_blank", rel: "noreferrer" }).children("Actions"),
          h.a.class("pp-link").attrs({ href: links.repo, target: "_blank", rel: "noreferrer" }).children("Repo")
        ),
      h.div.class("pp-section").children(
        h.h3.children("Commits by host"),
        hostEntries.length === 0
          ? h.p.class("small").children("No hosts assigned.")
          : h.div.class("pp-hosts").children(
            ...hostEntries.map(({ hostId, state, git }) => {
              const sha = git?.sha ? `${git.sha.slice(0, 7)}${git.dirty ? "*" : ""}` : state
              const age = shortAge(git?.ts)
              return h.div.key(hostId).class("pp-host-row").children(
                h.span.class("pp-host-id", "truncate").children(
                  Dot(h, state === "ok" ? "ok" : state === "ERR" ? "down" : "pending"),
                  hostId
                ),
                h.span.class("mono", "pp-branch", "truncate").attr("title", git?.branch ?? "").children(git?.branch ?? DASH),
                h.span.class("mono", "project-sha", git?.dirty && "is-dirty").children(sha),
                h.span.class("pp-subject", "truncate").attr("title", git?.subject ?? "").children(git?.subject ?? DASH),
                h.span.class("small", "mono").children(age)
              )
            })
          )
      ),
      links === null
        ? null
        : h.div.class("pp-section").children(
          h.h3.children("Open PRs"),
          popover.loading
            ? h.p.class("small").children("Loading open PRs…")
            : popover.error !== null
            ? h.p.class("small", "tone-alert").children(popover.error)
            : popover.prs.length === 0
            ? h.p.class("small").children("No open PRs.")
            : h.div.class("pp-prs").children(
              ...popover.prs.map((pr) =>
                h.a.key(`${pr.number}`).class("pp-pr").attrs({ href: pr.url, target: "_blank", rel: "noreferrer" }).children(
                  h.span.class("mono", "pp-pr-num").children(`#${pr.number}`),
                  h.span.class("pp-pr-title", "truncate").attr("title", pr.title).children(pr.title),
                  pr.isDraft ? h.span.class("pp-pr-draft").children("Draft") : null,
                  h.span.class("mono", "pp-pr-branch", "truncate").attr("title", pr.headRefName).children(pr.headRefName)
                )
              )
            )
        )
    )
  )
}

/** Projects down, hosts across, on the same columns as the sections above. */
const ProjectsSection = (h: H, s: FleetSnapshot, group: string, hosts: ReadonlyArray<HostEntry>) => {
  const groups = projectGroups(s, group)
  const totals = projectTotals(groups)
  return h.section.class("block", "projects").attr("aria-label", "Projects").children(
    h.div.class("block-head").children(
      h.div.class("label-col").children(SectionHeading(h, "projects", "Projects", `${totals.projects}, ${totals.ok}/${totals.total} ok`)),
      ...hosts.map(({ id, host }) => {
        const { ok, total } = hostProjectTotals(groups, id)
        return h.div.key(id).class("cell", "project-host").children(
          HostIcon(h, host.icon, 16),
          h.p.class("project-host-name").children(id),
          h.p.class("small").children(`${ok}/${total}`)
        )
      })
    ),
    ...groups.map((g) =>
      h.div.key(g.id).class("project-group").children(
        h.div.class("project-group-head").children(
          h.span.class("row-icon", "tone-muted").children(ProjectGroupIcon(h, g.id, 14)),
          h.h3.class("project-group-name").children(g.id)
        ),
        ...g.rows.map((row) =>
          h.div.key(row.id).class("row", "project-row").children(
            h.button.class("label-col", "row-label", "project-trigger")
              .attrs({ type: "button", title: row.repo ?? "Local only, no repo" })
              .on("click", Message.PickedProject({ id: row.id }))
              .children(
                h.div.class("row-icon").children(AppIcon(h, row.id, 16)),
                h.p.class("row-name", "project-id", row.problem !== null && "has-problem").children(row.id),
                VisibilityIcon(h, row.visibility, 12)
              ),
            ...row.states.map((cell) => ProjectCellView(h, row.id, cell))
          )
        )
      )
    )
  )
}

const AccountCard = (h: H, account: AccountRow) => {
  const statusLine = account.windows.length > 0 ? null : accountStatusCell(account.status)
  return h.div.key(account.id).class("account-card").children(
    h.div.class("rail-head", "account-card-head").children(
      h.h4.class("account-name", "truncate").attr("title", account.identity).children(account.identity),
      account.plan === null ? null : h.p.class("small", "account-plan").children(account.plan)
    ),
    h.p.class("small", "tone-muted", "truncate").attr("title", account.hosts.join(", ")).children(account.hosts.join(", ")),
    ...account.windows.map((w) => QuotaLine(h, w)),
    statusLine === null ? null : h.p.class("small", "account-status", `tone-${statusLine.tone}`).children(statusLine.text)
  )
}

const Rail = (h: H, s: FleetSnapshot) => {
  const items = attention(s)
  const activity = meshActivity(s)
  const groups = accountGroups(s)
  return h.aside.class("rail").attr("aria-label", "Alerts, activity and quotas").children(
    h.section.class("rail-attention").children(
      h.div.class("rail-title").children(
        h.span.class("rail-title-icon").children(SectionIcon(h, "alert", 16)),
        h.h2.class("section-title").children("Needs attention")
      ),
      items.length === 0
        ? h.p.class("small").children(s.generatedAt === null ? "Waiting for the first probe." : "All checks passed across the fleet.")
        : h.ul.class("attention-list").children(...items.map((item) => AttentionItem(h, item, true)))
    ),
    h.section.class("rail-activity").children(
      h.div.class("rail-head").children(
        h.div.class("rail-title").children(
          h.span.class("rail-title-icon").children(SectionIcon(h, "mesh", 16)),
          h.h2.class("section-title").children("Mesh activity")
        ),
        h.p.class("small").children("Auto-pulls and config")
      ),
      ...activity.map((item) =>
        h.div.key(item.id).class("activity-item").children(
          h.div.class("activity-icon").children(
            item.icon === "config" ? SectionIcon(h, "config", 16) : AppIcon(h, item.icon, 16)
          ),
          h.div.class("activity-body").children(
            h.div.class("rail-head").children(
              h.h3.class("activity-name").children(item.title),
              h.p.class("small").children(item.time)
            ),
            h.p.class("small").children(item.detail),
            h.p.class("mono", "activity-path").children(item.path)
          )
        )
      )
    ),
    h.section.class("rail-accounts").children(
      h.div.class("rail-head").children(
        h.div.class("rail-title").children(
          h.span.class("rail-title-icon").children(SectionIcon(h, "accounts", 16)),
          h.h2.class("section-title").children("Accounts")
        ),
        h.p.class("small").children("Remaining, resets in")
      ),
      ...(groups.length === 0
        ? [h.p.class("small").children("No accounts configured.")]
        : groups.map((group) =>
          h.div.key(group.key).class("account-group").children(
            h.div.class("account-group-head").children(
              h.span.class("account-group-icon").children(RowIcon(h, group.icon, 14, undefined, group.name)),
              h.h3.class("account-group-name").children(group.name),
              group.accounts.length > 1
                ? h.span.class("small", "tone-muted", "account-group-count").children(`${group.accounts.length}`)
                : null
            ),
            h.div.class("accounts-grid", group.accounts.length === 1 && "is-single").children(
              ...group.accounts.map((account) => AccountCard(h, account))
            )
          )
        ))
    )
  )
}

export const Desktop = (
  h: H,
  s: FleetSnapshot,
  group: string,
  freshness: Freshness,
  refreshing: boolean,
  popover: ProjectPopoverState = null,
  theme: Theme = "light"
) => {
  const hosts = visibleHosts(s, group)
  return h.div.class("desktop").children(
    TopBar(h, s, group, freshness, refreshing, theme),
    h.div.class("body").children(
      h.main.class("board").children(
        Mesh(h, hosts),
        HostsSection(h, s, hosts),
        ProfilesSection(h, s, hosts),
        AdeSection(h, s, hosts),
        HarnessesSection(h, s, hosts),
        ToolsSection(h, s, hosts),
        HarnessConfigSection(h, s, hosts),
        HooksSection(h, s, hosts),
        McpSection(h, s, hosts),
        ToolchainsSection(h, s, hosts),
        ProjectsSection(h, s, group, hosts)
      ),
      Rail(h, s)
    ),
    ProjectPopover(h, s, popover)
  )
}
