/** The mobile companion: an overview, plus one tab per board section. */
import {
  type HostEntry,
  accountGroups,
  accountStatusCell,
  adeRows,
  ALL,
  allHosts,
  anyHostHasServerId,
  attention,
  configRev,
  daemon,
  DASH,
  drift,
  driftSummary,
  extensionRows,
  harnessCell,
  harnessMarkIds,
  harnessRows,
  hookCell,
  hookRows,
  hooksSummary,
  hostCompute,
  isSignedOut,
  isSleeping,
  lastSeenAge,
  mcpCell,
  mcpRows,
  mcpSummary,
  meshActivity,
  meshSummary,
  plural,
  profileRows,
  projectGroups,
  projectTotals,
  shellCell,
  shortIdentity,
  shortTarget,
  shortVersion,
  toolchainRows,
  toolchainSummary,
  toolRows,
  toolsOverviewSummary,
  visibleHosts
} from "./derive.ts"
import type { FleetSnapshot } from "./domain.ts"
import { Message, type Tab, type Theme } from "./message.ts"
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
  harnessLabel,
  HostIcon,
  LiveDot,
  MoonIcon,
  ProjectLine,
  QuotaLine,
  RowIcon,
  SectionIcon,
  ThemeToggle,
  ViewSwitch
} from "./parts.ts"

const Header = (h: H, s: FleetSnapshot, freshness: Freshness, refreshing: boolean, theme: Theme) => {
  const mesh = meshSummary(s)
  return h.header.class("m-header").children(
    h.div.class("m-header-row").children(
      h.div.class("m-title").children(ViewSwitch(h, "fleet", (page) => Message.PickedPage({ page })), h.p.class("mono").children(s.rev)),
      h.div.class("m-header-actions").children(
        h.button.class("m-live", refreshing && "is-busy")
          .attrs({ type: "button", "aria-label": `${freshnessText(freshness, s.generatedAt)}. Refresh` })
          .on("click", Message.ClickedRefresh())
          .children(LiveDot(h, freshness), s.generatedAt === null ? "Probing" : freshness === "stale" ? "Stale" : "Live"),
        ThemeToggle(h, theme)
      )
    ),
    h.p.class("m-summary").children(
      `${mesh.text}${mesh.hasSleeping ? " · iroh mesh" : ""} · `,
      h.span.class(s.doctor.length > 0 && "is-alert").children(alertCount(s.doctor.length))
    )
  )
}

const HostIconHeader = (h: H, hosts: ReadonlyArray<HostEntry>, alignProjects = false) =>
  h.div.class("m-dot-head", alignProjects && "is-projects").attrs({ "aria-hidden": "true" }).children(
    ...hosts.map((entry) =>
      h.span.key(entry.id).class("m-dot-slot").attr("title", entry.id).children(HostIcon(h, entry.host.icon, 11))
    )
  )

const Overview = (h: H, s: FleetSnapshot) => {
  const items = attention(s)
  const hosts = allHosts(s)
  const activity = meshActivity(s)
  const totals = projectTotals(projectGroups(s, ALL))
  const groups = accountGroups(s)
  const markIds = harnessMarkIds(s)
  return [
    items.length === 0
      ? null
      : h.section.key("attention").class("m-attention").attr("aria-label", "Needs attention").children(
        h.ul.class("attention-list").children(...items.map((item) => AttentionItem(h, item, false)))
      ),
    h.section.key("hosts").class("m-hosts").children(
      h.div.class("m-head").children(
        h.div.class("m-head-title").children(SectionIcon(h, "hosts", 16), h.h2.children("Hosts")),
        CellText(h, driftSummary(s, hosts), "small")
      ),
      ...hosts.map(({ id, host }) => {
        const state = daemon(s, id)
        const sleeping = isSleeping(s, id)
        const age = lastSeenAge(s, id)
        const compute = hostCompute(s, id)
        const subtitle = compute !== DASH
          ? `${host.role}, ${compute}`
          : [host.role, ...((host.paseo?.peers ?? []).length === 0 ? [] : [plural((host.paseo?.peers ?? []).length, "peer")])].join(", ")
        return h.div.key(id).class("m-host", sleeping && "is-sleeping").children(
          h.div.class("m-host-icon").children(HostIcon(h, host.icon, 18)),
          h.div.class("m-host-text").children(
            h.h3.children(id),
            h.p.class("small", "truncate").children(subtitle)
          ),
          h.div.class("m-host-marks").children(
            ...markIds.filter((x) => host.harnesses.includes(x)).map((x) =>
              h.span.class("mark", !sleeping && isSignedOut(s, id, x) && "tone-alert").children(
                RowIcon(
                  h,
                  x,
                  14,
                  s.manifest.harness[x]?.icon,
                  isSignedOut(s, id, x) ? `${harnessLabel(s, x)}, login needed` : harnessLabel(s, x)
                )
              )
            )
          ),
          sleeping
            ? h.div.class("m-host-sleeping").children(
              h.div.class("m-sleeping-row").children(MoonIcon(h, 11), h.p.children("sleeping")),
              age === null ? null : h.p.class("small").children(age)
            )
            : h.div.class("m-host-daemon").children(
              Dot(h, state.health),
              h.p.class(state.health === "down" && "tone-alert").children(state.health === "down" && state.title !== undefined ? "down" : state.text)
            )
        )
      })
    ),
    (() => {
      const rows = toolRows(s)
      if (rows.length === 0) return null
      const summary = toolsOverviewSummary(s)
      return h.section.key("overview-tools").class("m-section").children(
        h.div.class("m-head").children(
          h.div.class("m-head-title").children(SectionIcon(h, "config", 16), h.h2.children("Tools")),
          h.p.class("small", summary.hasAlert && "tone-alert").children(summary.text)
        ),
        h.div.class("m-dot-head-row").children(
          h.span.class("small", "tone-muted").children("Tool"),
          HostIconHeader(h, hosts)
        ),
        ...rows.map((row) => {
          const alerts = hosts
            .map((entry) => ({ host: entry.id, cell: harnessCell(s, entry, row) }))
            .filter(({ cell }) => cell.tone === "alert")
          return h.div.key(`ov-tool-${row.id}`).class("m-mcp-item").children(
            h.div.class("m-harness-row", "m-tool-row").children(
              h.div.class("row-icon").children(RowIcon(h, row.id)),
              h.p.class("m-harness-name", "truncate").children(row.id),
              h.p.class(row.pinned === "synced" ? "small" : "mono", "m-tool-version", "truncate").children(
                row.pinned === "synced" ? "synced" : shortVersion(row.pinned)
              ),
              h.div.class("host-dots", "m-mcp-dots").attrs({ role: "group", "aria-label": `${row.id} across hosts` }).children(
                ...hosts.map((entry) => {
                  const c = harnessCell(s, entry, row)
                  const cls = c.tone === "alert" ? "is-miss" : c.tone === "ink" ? "is-ok" : ""
                  return h.span.key(entry.id).class("host-dot", cls).attr("title", `${entry.id}: ${c.title ?? c.text}`)
                })
              )
            ),
            alerts.length === 0
              ? null
              : h.p.class("small", "m-mcp-alert").children(
                alerts.map(({ host, cell }) => `${host}: ${cell.text}`).join(" · ")
              )
          )
        }),
        h.p.class("small", "m-mcp-legend").children(`Dots: ${hosts.map(({ id }) => id).join(", ")}`)
      )
    })(),
    h.section.key("activity").class("m-section").children(
      h.div.class("m-head").children(
        h.div.class("m-head-title").children(SectionIcon(h, "mesh", 16), h.h2.children("Mesh activity")),
        h.p.class("small").children(`${totals.ok}/${totals.total} projects ok`)
      ),
      ...activity.map((item) =>
        h.div.key(item.id).class("m-activity").children(
          h.div.class("m-activity-icon").children(
            item.icon === "config" ? SectionIcon(h, "config", 16) : AppIcon(h, item.icon, 16)
          ),
          h.div.class("m-activity-body").children(
            h.div.class("m-activity-head").children(
              h.h3.children(item.title),
              h.p.class("small").children(item.time)
            ),
            h.p.class("small", "truncate").children(item.detail)
          )
        )
      )
    ),
    (() => {
      const rows = mcpRows(s)
      if (rows.length === 0) return null
      const hosts = allHosts(s)
      const summary = mcpSummary(s)
      const hasAlert = summary.includes("alert")
      return h.section.key("mcp").class("m-section").children(
        h.div.class("m-head").children(
          h.div.class("m-head-title").children(SectionIcon(h, "mcp", 16), h.h2.children("MCP")),
          h.p.class("small", hasAlert && "tone-alert").children(summary)
        ),
        h.div.class("m-dot-head-row").children(
          h.span.class("small", "tone-muted").children("Server"),
          HostIconHeader(h, hosts)
        ),
        ...rows.map((row) => {
          const alerts = hosts
            .map((entry) => ({ host: entry.id, cell: mcpCell(s, entry, row) }))
            .filter(({ cell }) => cell.tone === "alert")
          return h.div.key(`mcp-${row.id}`).class("m-mcp-item").children(
            h.div.class("m-harness-row").children(
              h.div.class("row-icon").children(RowIcon(h, row.id)),
              h.p.class("m-harness-name").children(row.id),
              h.p.class("small", "m-harness-version").children(row.transport),
              h.div.class("host-dots", "m-mcp-dots").attrs({ role: "group", "aria-label": `${row.id} across hosts` }).children(
                ...hosts.map((entry) => {
                  const c = mcpCell(s, entry, row)
                  const cls = c.tone === "alert" ? "is-miss" : c.tone === "ink" ? "is-ok" : ""
                  return h.span.key(entry.id).class("host-dot", cls).attr("title", `${entry.id}: ${c.title ?? c.text}`)
                })
              )
            ),
            alerts.length === 0
              ? null
              : h.p.class("small", "m-mcp-alert").children(
                alerts.map(({ host, cell }) => {
                  const detail = (cell.title ?? "")
                    .split(" · ")
                    .filter((part) => /:\s*(err|auth|missing|disabled)$/.test(part) || part === "binary missing")
                    .join(", ")
                  return detail ? `${host} (${detail})` : `${host}: ${cell.text}`
                }).join(" · ")
              )
          )
        }),
        h.p.class("small", "m-mcp-legend").children(`Dots: ${hosts.map(({ id }) => id).join(", ")}`)
      )
    })(),
    h.section.key("toolchains").class("m-section").children(
      h.div.class("m-head").children(
        h.div.class("m-head-title").children(SectionIcon(h, "toolchains", 16), h.h2.children("Toolchains")),
        h.p.class("small").children(toolchainSummary(s))
      ),
      h.div.class("m-toolchain-grid").children(
        ...toolchainRows(s).map((row) =>
          h.div.key(row.id).class("m-toolchain").children(
            h.div.class("row-icon").children(RowIcon(h, row.id)),
            h.p.class("m-toolchain-name").children(row.id),
            h.p.class("mono", row.pinned === null ? "tone-muted" : "tone-ink").children(row.pinned === null ? "-" : shortVersion(row.pinned))
          )
        )
      )
    ),
    h.section.key("quotas").class("m-quotas").children(
      h.div.class("m-head").children(
        h.div.class("m-head-title").children(SectionIcon(h, "accounts", 16), h.h2.children("Accounts")),
        h.p.class("small").children("Remaining, resets in")
      ),
      ...(groups.length === 0 ? [h.p.class("small").children("No accounts configured.")] : groups.map((group) =>
        h.div.key(group.key).class("m-account-group").children(
          h.div.class("account-group-head").children(
            h.span.class("account-group-icon").children(RowIcon(h, group.icon, 14, undefined, group.name)),
            h.h3.class("account-group-name").children(group.name),
            group.accounts.length > 1
              ? h.span.class("small", "tone-muted", "account-group-count").children(`${group.accounts.length}`)
              : null
          ),
          ...group.accounts.map((account) => {
            const statusLine = account.windows.length > 0 ? null : accountStatusCell(account.status)
            const meta = [account.plan, account.hosts.join(", ")].filter((x) => x != null && x.length > 0).join(" · ")
            return h.div.key(account.id).class("m-account", account.windows.length === 0 && "is-compact").children(
              h.div.class("m-account-text").children(
                h.h4.class("truncate").attr("title", account.identity).children(shortIdentity(account.identity)),
                meta ? h.p.class("small", "tone-muted", "truncate").attr("title", meta).children(meta) : null
              ),
              account.windows.length > 0
                ? h.div.class("m-account-windows").children(...account.windows.map((w) => QuotaLine(h, w)))
                : statusLine !== null
                ? h.p.class("small", "m-account-status", `tone-${statusLine.tone}`).children(statusLine.text)
                : null
            )
          })
        )
      ))
    )
  ]
}

const HostsTab = (h: H, s: FleetSnapshot, group: string) => {
  const profiles = profileRows(s)
  const hosts = visibleHosts(s, group)
  const showServerId = anyHostHasServerId(hosts)
  return [
    h.div.key("filter").class("m-filter").children(GroupFilter(h, s, group)),
    ...hosts.map((entry) => {
      const { id, host } = entry
      const state = daemon(s, id)
      const sleeping = isSleeping(s, id)
      const age = lastSeenAge(s, id)
      const drifted = drift(s, id)
      const compute = hostCompute(s, id)
      const sh = shellCell(s, id)
      const line = (label: string, ...value: ReadonlyArray<ReturnType<typeof CellText> | ReturnType<typeof MoonIcon> | null>) =>
        h.div.class("m-line").children(h.p.class("m-line-label").children(label), h.div.class("m-line-value").children(...value))
      return h.section.key(id).class("m-section", sleeping && "is-sleeping").children(
        h.div.class("m-section-head").children(
          HostIcon(h, host.icon, 18),
          h.h2.children(id),
          h.p.class("small").children(host.role)
        ),
        compute === DASH ? null : line("Compute", h.p.class("mono", "tone-soft").children(compute)),
        showServerId ? line("Server ID", h.p.class("mono", "tone-ink").children(host.paseo?.serverId ?? DASH)) : null,
        line("Work dir", h.p.class("mono", "tone-soft").children(host.workDir)),
        sh.text === DASH ? null : line("Shell", CellText(h, sh, "mono")),
        line(
          "Daemon",
          sleeping ? MoonIcon(h, 11) : null,
          CellText(h, { text: sleeping && age !== null ? `sleeping, ${age}` : state.text, tone: sleeping ? "muted" : state.health === "down" ? "alert" : "ink" }),
          !sleeping && drifted !== null ? CellText(h, drifted) : null
        ),
        line("Config", CellText(h, configRev(s, id), "mono")),
        ...profiles.filter((p) => host.profiles.includes(p.id)).map((p) =>
          h.div.key(p.id).class("m-line").children(
            h.p.class("m-line-label").children(p.name),
            h.div.class("m-line-value", "profile-cell").children(
              p.glyph === null ? null : GlyphIcon(h, p.glyph, 14),
              h.p.class("mono", "tone-soft").children(p.model)
            )
          )
        )
      )
    })
  ]
}

const HarnessesTab = (h: H, s: FleetSnapshot) => {
  const hosts = allHosts(s)
  return [
    h.section.key("ade").class("m-section").children(
      h.div.class("m-head").children(
        h.div.class("m-head-title").children(SectionIcon(h, "hosts", 16), h.h2.children("ADE")),
        h.p.class("small").children("Agent environments")
      ),
      ...adeRows(s).map((row) => {
        const cells = hosts.map((entry) => ({ id: entry.id, cell: harnessCell(s, entry, row) }))
        const ok = cells.filter((c) => c.cell.tone === "ink").length
        const alerts = cells.filter((c) => c.cell.tone === "alert")
        return h.div.key(`ade-${row.id}`).class("m-harness").children(
          h.div.class("m-harness-row").children(
            h.div.class("row-icon").children(RowIcon(h, row.id)),
            h.p.class("m-harness-name").children(row.id),
            h.p.class("mono", "tone-ink", "m-harness-version").children(shortVersion(row.pinned)),
            h.p.class("m-harness-count").children(`${ok} of ${ok + alerts.length} ok`)
          ),
          ...alerts.map(({ id, cell }) => h.p.key(id).class("m-harness-alert").children(`${id}: ${cell.text}`))
        )
      })
    ),
    h.section.key("harnesses").class("m-section").children(
      h.div.class("m-head").children(
        h.div.class("m-head-title").children(SectionIcon(h, "harnesses", 16), h.h2.children("Harnesses")),
        h.p.class("small").children("Hosts on the pinned version")
      ),
      ...harnessRows(s).map((row) => {
        const cells = hosts.map((entry) => ({ id: entry.id, cell: harnessCell(s, entry, row) }))
        const ok = cells.filter((c) => c.cell.tone === "ink").length
        const alerts = cells.filter((c) => c.cell.tone === "alert")
        return h.div.key(row.id).class("m-harness").children(
          h.div.class("m-harness-row").children(
            h.div.class("row-icon").children(RowIcon(h, row.id)),
            h.p.class("m-harness-name").children(row.id),
            h.p.class("mono", "tone-ink", "m-harness-version").children(shortVersion(row.pinned)),
            h.p.class("m-harness-count").children(`${ok} of ${ok + alerts.length} ok`)
          ),
          ...alerts.map(({ id, cell }) => h.p.key(id).class("m-harness-alert").children(`${id}: ${cell.text}`))
        )
      })
    ),
    h.section.key("tools").class("m-section").children(
      h.div.class("m-head").children(
        h.div.class("m-head-title").children(SectionIcon(h, "config", 16), h.h2.children("Harness Tools")),
        h.p.class("small").children("Dev-loop tools & configs")
      ),
      ...toolRows(s).map((row) => {
        const cells = hosts.map((entry) => ({ id: entry.id, cell: harnessCell(s, entry, row) }))
        const ok = cells.filter((c) => c.cell.tone === "ink").length
        const alerts = cells.filter((c) => c.cell.tone === "alert")
        return h.div.key(`tool-${row.id}`).class("m-harness").children(
          h.div.class("m-harness-row").children(
            h.div.class("row-icon").children(RowIcon(h, row.id)),
            h.p.class("m-harness-name").children(row.id),
            h.p.class(row.pinned === "synced" ? "small" : "mono", "tone-ink", "m-harness-version").children(row.pinned === "synced" ? "synced" : shortVersion(row.pinned)),
            h.p.class("m-harness-count").children(`${ok} of ${ok + alerts.length} ok`)
          ),
          ...alerts.map(({ id, cell }) => h.p.key(id).class("m-harness-alert").children(`${id}: ${cell.text}`))
        )
      })
    ),
    h.section.key("extensions").class("m-section").children(
      h.div.class("m-head").children(
        h.div.class("m-head-title").children(SectionIcon(h, "pin", 16), h.h2.children("Harness Config")),
        h.p.class("small").children("Loads into")
      ),
      ...extensionRows(s).map((row) =>
        h.div.key(row.id).class("m-harness-row").children(
          h.div.class("row-icon").children(RowIcon(h, row.id)),
          h.p.class("m-harness-name").children(row.id),
          h.p.class("small", "m-harness-version").children(row.kind),
          h.div.class("glyph-row").children(...ExtensionIcons(h, s, row, row.harnesses))
        )
      )
    ),
    (() => {
      const rows = hookRows(s)
      if (rows.length === 0) return null
      const summary = hooksSummary(s)
      const hasAlert = summary.includes("alert")
      return h.section.key("hooks").class("m-section").children(
        h.div.class("m-head").children(
          h.div.class("m-head-title").children(SectionIcon(h, "pin", 16), h.h2.children("Hooks")),
          h.p.class("small", hasAlert && "tone-alert").children(summary)
        ),
        h.div.class("m-dot-head-row").children(
          h.span.class("small", "tone-muted").children("Hook"),
          HostIconHeader(h, hosts)
        ),
        ...rows.map((row) => {
          const alerts = hosts
            .map((entry) => ({ host: entry.id, cell: hookCell(s, entry, row) }))
            .filter(({ cell }) => cell.tone === "alert")
          return h.div.key(`hook-${row.id}`).class("m-hook").children(
            h.div.class("m-hook-head").children(
              h.div.class("row-icon").children(RowIcon(h, row.harness, 14, s.manifest.harness[row.harness]?.icon, row.harness)),
              h.div.class("m-hook-title").children(
                h.p.class("m-hook-name", "truncate").children(row.name ? `${row.name} · ${row.event}` : row.event),
                row.matcher === undefined ? null : h.span.class("hook-matcher", "mono").children(row.matcher)
              ),
              h.div.class("host-dots", "m-mcp-dots").attrs({ role: "group", "aria-label": `${row.event} across hosts` }).children(
                ...hosts.map((entry) => {
                  const c = hookCell(s, entry, row)
                  const cls = c.tone === "alert" ? "is-miss" : c.tone === "ink" ? "is-ok" : ""
                  return h.span.key(entry.id).class("host-dot", cls).attr("title", `${entry.id}: ${c.title ?? c.text}`)
                })
              )
            ),
            h.div.class("m-hook-meta").children(
              h.span.class("mono", "hook-cmd", "truncate").attr("title", row.command).children(row.commandLabel),
              row.target ? h.span.class("small", "tone-muted", "truncate").attr("title", row.target).children(shortTarget(row.target)) : null
            ),
            alerts.length === 0
              ? null
              : h.p.class("small", "m-mcp-alert").children(
                alerts.map(({ host, cell }) => `${host}: ${cell.text}`).join(" · ")
              )
          )
        }),
        h.p.class("small", "m-mcp-legend").children(`Dots: ${hosts.map(({ id }) => id).join(", ")}`)
      )
    })(),
    (() => {
      const rows = mcpRows(s)
      if (rows.length === 0) return null
      const hosts = allHosts(s)
      const summary = mcpSummary(s)
      const hasAlert = summary.includes("alert")
      return h.section.key("mcp").class("m-section").children(
        h.div.class("m-head").children(
          h.div.class("m-head-title").children(SectionIcon(h, "mcp", 16), h.h2.children("MCP")),
          h.p.class("small", hasAlert && "tone-alert").children(summary)
        ),
        h.div.class("m-dot-head-row").children(
          h.span.class("small", "tone-muted").children("Server"),
          HostIconHeader(h, hosts)
        ),
        ...rows.map((row) => {
          const alerts = hosts
            .map((entry) => ({ host: entry.id, cell: mcpCell(s, entry, row) }))
            .filter(({ cell }) => cell.tone === "alert")
          return h.div.key(`mcp-${row.id}`).class("m-mcp-item").children(
            h.div.class("m-harness-row").children(
              h.div.class("row-icon").children(RowIcon(h, row.id)),
              h.p.class("m-harness-name").children(row.id),
              h.p.class("small", "m-harness-version").children(row.transport),
              h.div.class("host-dots", "m-mcp-dots").attrs({ role: "group", "aria-label": `${row.id} across hosts` }).children(
                ...hosts.map((entry) => {
                  const c = mcpCell(s, entry, row)
                  const cls = c.tone === "alert" ? "is-miss" : c.tone === "ink" ? "is-ok" : ""
                  return h.span.key(entry.id).class("host-dot", cls).attr("title", `${entry.id}: ${c.title ?? c.text}`)
                })
              )
            ),
            alerts.length === 0
              ? null
              : h.p.class("small", "m-mcp-alert").children(
                alerts.map(({ host, cell }) => {
                  const detail = (cell.title ?? "")
                    .split(" · ")
                    .filter((part) => /:\s*(err|auth|missing|disabled)$/.test(part) || part === "binary missing")
                    .join(", ")
                  return detail ? `${host} (${detail})` : `${host}: ${cell.text}`
                }).join(" · ")
              )
          )
        }),
        h.p.class("small", "m-mcp-legend").children(`Dots: ${hosts.map(({ id }) => id).join(", ")}`)
      )
    })(),
    h.section.key("toolchains").class("m-section").children(
      h.div.class("m-head").children(
        h.div.class("m-head-title").children(SectionIcon(h, "toolchains", 16), h.h2.children("Toolchains")),
        h.p.class("small").children(toolchainSummary(s))
      ),
      h.div.class("m-toolchain-grid").children(
        ...toolchainRows(s).map((row) =>
          h.div.key(row.id).class("m-toolchain").children(
            h.div.class("row-icon").children(RowIcon(h, row.id)),
            h.p.class("m-toolchain-name").children(row.id),
            h.p.class("mono", row.pinned === null ? "tone-muted" : "tone-ink").children(row.pinned === null ? "-" : shortVersion(row.pinned))
          )
        )
      )
    )
  ]
}

const ProjectsTab = (h: H, s: FleetSnapshot, group: string) => [
  h.div.key("filter").class("m-filter").children(
    GroupFilter(h, s, group),
    h.p.class("small").children(`Dots, left to right: ${visibleHosts(s, group).map(({ id }) => id).join(", ")}`)
  ),
  ...projectGroups(s, group).map((g) => {
    const hosts = visibleHosts(s, group)
    return h.section.key(g.id).class("m-section", "m-projects").children(
      h.div.class("m-head").children(h.h2.children(g.id), h.p.class("small").children(`${g.ok}/${g.total}`)),
      h.div.class("m-dot-head-row").children(
        h.span.class("small", "tone-muted").children("Project"),
        HostIconHeader(h, hosts, true)
      ),
      ...g.rows.map((row) => ProjectLine(h, row))
    )
  })
]

const tabs: ReadonlyArray<{ readonly id: Tab; readonly label: string; readonly d: string }> = [
  { id: "overview", label: "Overview", d: "M3 10.5L10 4L17 10.5V16.5H12V12H8V16.5H3Z" },
  { id: "hosts", label: "Hosts", d: "M3 4H17V9H3ZM3 11H17V16H3ZM6 6.5H6.1M6 13.5H6.1" },
  { id: "harnesses", label: "Harnesses", d: "M4 6L8 10L4 14M10 14.5H16" },
  { id: "projects", label: "Projects", d: "M3 5H8L10 7H17V16H3Z" }
]

const TabBar = (h: H, active: Tab) =>
  h.nav.class("m-tabs").attr("aria-label", "Sections").children(
    ...tabs.map(({ id, label, d }) =>
      h.button.key(id).class("m-tab", id === active && "is-active")
        .attrs({ type: "button", ...(id === active ? { "aria-current": "page" } : {}) })
        .on("click", Message.PickedTab({ tab: id }))
        .children(
          h.svg.class("glyph").attrs({
            viewBox: "0 0 20 20",
            width: "20",
            height: "20",
            fill: "none",
            stroke: "currentColor",
            "stroke-width": "1.5",
            "stroke-linecap": "round",
            "stroke-linejoin": "round",
            "aria-hidden": "true"
          }).children(h.path.attr("d", d)),
          h.span.children(label)
        )
    )
  )

export const Mobile = (h: H, s: FleetSnapshot, tab: Tab, group: string, freshness: Freshness, refreshing: boolean, theme: Theme = "light") =>
  h.div.class("mobile").children(
    Header(h, s, freshness, refreshing, theme),
    h.main.key(tab).class("m-main").children(
      ...(tab === "overview"
        ? Overview(h, s)
        : tab === "hosts"
        ? HostsTab(h, s, group)
        : tab === "harnesses"
        ? HarnessesTab(h, s)
        : ProjectsTab(h, s, group))
    ),
    TabBar(h, tab)
  )
