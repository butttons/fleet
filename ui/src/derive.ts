/** Pure view-model: everything the views show, derived from one snapshot and the active host group. */
import type { Account, FleetSnapshot, Host, Project, ProjectGitMeta, ProjectState, UsageWindow } from "./domain.ts"
import type { GlyphName } from "./glyphs.ts"

export const ALL = "all"
export const DASH = "–"

export type Tone = "ink" | "muted" | "alert"
export interface Cell {
  readonly text: string
  readonly tone: Tone
  readonly title?: string
}
const dash: Cell = { text: DASH, tone: "muted" }

export interface HostEntry {
  readonly id: string
  readonly host: Host
}

export const plural = (n: number, noun: string) => `${n} ${noun}${n === 1 ? "" : "s"}`
export const capitalize = (s: string) => s.charAt(0).toUpperCase() + s.slice(1)

// ── Hosts ───────────────────────────────────────────────────────────────────

export const allHosts = (s: FleetSnapshot): ReadonlyArray<HostEntry> =>
  Object.entries(s.manifest.hosts).map(([id, host]) => ({ id, host }))

/** Every project group: the ones spanning several hosts first, then all-host and single-host groups. */
export const filterGroups = (s: FleetSnapshot): ReadonlyArray<string> => {
  const total = Object.keys(s.manifest.hosts).length
  const order = (hosts: ReadonlyArray<string>) => (hosts.length === 1 ? 2 : hosts.length === total ? 1 : 0)
  return Object.entries(s.manifest.projectGroups).sort(([, a], [, b]) => order(a) - order(b)).map(([id]) => id)
}

export const visibleHosts = (s: FleetSnapshot, group: string): ReadonlyArray<HostEntry> => {
  const members = s.manifest.projectGroups[group]
  return members === undefined ? allHosts(s) : allHosts(s).filter(({ id }) => members.includes(id))
}

export type Health = "ok" | "down" | "sleeping" | "pending"

/** Compact relative age from an ISO timestamp, e.g. `1s ago`, `4h ago`, `2d ago`. */
export const ageText = (iso: string | null | undefined, from: string | null | undefined): string | null => {
  if (!iso) return null
  const t = Date.parse(iso)
  const now = from ? Date.parse(from) : Date.now()
  if (!Number.isFinite(t) || !Number.isFinite(now)) return null
  const sec = Math.max(0, Math.floor((now - t) / 1000))
  if (sec < 60) return `${sec}s ago`
  const min = Math.floor(sec / 60)
  if (min < 60) return `${min}m ago`
  const hrs = Math.floor(min / 60)
  if (hrs < 24) return `${hrs}h ago`
  return `${Math.floor(hrs / 24)}d ago`
}

export const isSleeping = (s: FleetSnapshot, id: string): boolean => {
  const status = s.status[id]
  if (status === undefined) return false
  if (status.sleeping === true) return true
  if (status.error !== undefined && /\bsleep(?:ing)?\b/i.test(status.error)) return true
  return false
}

export const lastSeenAge = (s: FleetSnapshot, id: string): string | null => {
  const status = s.status[id]
  return ageText(status?.last_seen ?? status?.lastSeen, s.generatedAt)
}

export const hostCompute = (s: FleetSnapshot, id: string): string => {
  const host = s.manifest.hosts[id]
  const fromStatus = s.status[id]?.compute
  if (fromStatus) return fromStatus
  if (host?.compute) return host.compute
  if (host?.specs) {
    const parts = [host.specs.cpu !== undefined ? `${host.specs.cpu}c` : null, host.specs.ram ?? null].filter((x) => x !== null)
    if (parts.length > 0) return parts.join(" / ")
  }
  return DASH
}

export const daemon = (s: FleetSnapshot, id: string): { readonly health: Health; readonly text: string; readonly title?: string } => {
  const status = s.status[id]
  if (status === undefined) return { health: "pending", text: "probing" }
  if (isSleeping(s, id)) {
    const age = lastSeenAge(s, id)
    return { health: "sleeping", text: "sleeping", ...(age !== null ? { title: `Last seen ${age}` } : {}) }
  }
  if (status.error !== undefined) return { health: "down", text: "unreachable", title: status.error }
  const host = s.manifest.hosts[id]
  if (host !== undefined && !host.harnesses.includes("paseo")) {
    return { health: "ok", text: "online" }
  }
  const paseo = status.services?.paseo ?? "-"
  return { health: paseo.startsWith("up") ? "ok" : "down", text: paseo === "-" ? "no daemon" : paseo }
}

export const drift = (s: FleetSnapshot, id: string): Cell | null => {
  const issues = s.status[id]?.drift
  if (issues === undefined) return null
  return issues.length === 0
    ? { text: "drift ok", tone: "muted" }
    : { text: plural(issues.length, "drift"), tone: "alert", title: issues.join(", ") }
}

export const driftSummary = (s: FleetSnapshot, hosts: ReadonlyArray<HostEntry>): Cell => {
  const online = hosts.filter(({ id }) => !isSleeping(s, id))
  const known = online.filter(({ id }) => s.status[id]?.drift !== undefined)
  const drifted = known.filter(({ id }) => s.status[id]!.drift!.length > 0)
  if (known.length === 0) return { text: "", tone: "muted" }
  if (drifted.length > 0) return { text: `drift on ${drifted.map(({ id }) => id).join(", ")}`, tone: "alert" }
  const sleepingCount = hosts.length - online.length
  if (sleepingCount > 0) return { text: `drift ok on ${known.length} online`, tone: "muted" }
  return {
    text: known.length === hosts.length
      ? hosts.length === 1 ? "drift ok" : `drift ok on all ${hosts.length}`
      : `drift ok on ${known.length} of ${hosts.length}`,
    tone: "muted"
  }
}

/** Same rule as `fleet doctor`: a host is synced when it runs the cockpit's exact rev. */
const isSynced = (s: FleetSnapshot, id: string) => s.status[id]?.agents_rev === s.rev

export const configRev = (s: FleetSnapshot, id: string): Cell => {
  const rev = s.status[id]?.agents_rev
  if (rev === undefined) return dash
  return isSynced(s, id) ? { text: rev, tone: "ink" } : { text: `${rev} behind`, tone: "alert", title: `Cockpit is on ${s.rev}` }
}

export const shellCell = (s: FleetSnapshot, id: string): Cell => {
  const sh = s.status[id]?.shell
  if (sh === undefined || (!sh.default && !sh.version && !sh.theme)) return dash
  const wanted = s.manifest.shell
  const base = [sh.default, sh.version].filter(Boolean).join(" ")
  const text = [base, sh.theme].filter(Boolean).join(", ") || DASH
  const plugins = sh.plugins ?? []
  const missing = wanted ? wanted.plugins.filter((p) => !plugins.includes(p)) : []
  const mismatch = wanted !== undefined && (
    (wanted.default !== "" && sh.default !== wanted.default) ||
    (wanted.theme !== "" && sh.theme !== wanted.theme) ||
    missing.length > 0
  )
  const titleParts = [
    base || null,
    sh.theme ? `theme: ${sh.theme}` : null,
    plugins.length > 0 ? `plugins: ${plugins.join(", ")}` : null,
    missing.length > 0 ? `missing: ${missing.join(", ")}` : null
  ].filter((x): x is string => x !== null)
  return { text, tone: mismatch ? "alert" : "ink", title: titleParts.join(" · ") }
}

export const syncSummary = (s: FleetSnapshot) => {
  const ids = Object.keys(s.manifest.hosts)
  return `${ids.filter((id) => isSynced(s, id)).length}/${ids.length} synced`
}

/** Topbar & mobile mesh summary: `5/5 peers · iroh mesh` or `4 online · 1 sleeping`. */
export const meshSummary = (s: FleetSnapshot): { readonly text: string; readonly hasSleeping: boolean; readonly online: number; readonly sleeping: number; readonly total: number } => {
  const ids = Object.keys(s.manifest.hosts)
  const total = ids.length
  const sleeping = ids.filter((id) => isSleeping(s, id)).length
  const online = ids.filter((id) => {
    const st = s.status[id]
    return st !== undefined && !isSleeping(s, id) && st.error === undefined
  }).length
  if (sleeping > 0) {
    return { text: `${online} online · ${sleeping} sleeping`, hasSleeping: true, online, sleeping, total }
  }
  if (total === 1) {
    return { text: online === 1 ? "local · online" : "local · offline", hasSleeping: false, online, sleeping, total }
  }
  return { text: `${online}/${total} peers · iroh mesh`, hasSleeping: false, online, sleeping, total }
}

/** `node-a peers with all 4`, counting only the hosts on screen. */
export const peerSources = (hosts: ReadonlyArray<HostEntry>) =>
  hosts.flatMap(({ id, host }, index) => {
    const targets = (host.paseo?.peers ?? []).map((peer) => hosts.findIndex((h) => h.id === peer)).filter((i) => i >= 0 && i !== index)
    if (targets.length === 0) return []
    const everyone = targets.length > 1 && targets.length === hosts.length - 1
    return [{ id, index, targets, label: `${id} peers with ${everyone ? "all " : ""}${targets.length}` }]
  })

// ── Profiles ────────────────────────────────────────────────────────────────

const providerGlyphs: Record<string, GlyphName> = {
  antigravity: "agy",
  claude: "claude",
  pi: "pi",
  opencode: "opencode",
  "opencode-go": "opencode"
}
export const providerGlyph = (provider: string): GlyphName | null => providerGlyphs[provider] ?? null

export const profileRows = (s: FleetSnapshot) =>
  Object.entries(s.manifest.profiles).map(([id, p]) => ({
    id,
    name: p.name,
    notes: p.notes,
    glyph: providerGlyph(p.provider),
    model: p.model.split("/").at(-1) ?? p.model
  }))

// ── ADE, Harnesses & Harness Tools ──────────────────────────────────────────

const ADE_ORDER = ["paseo", "rex"] as const
const ADE_SET = new Set<string>(ADE_ORDER)
const HARNESS_ORDER = ["pi", "agy", "claude", "opencode"] as const
const HARNESS_SET = new Set<string>(HARNESS_ORDER)
const TOOL_ORDER = ["hcurl", "tape", "dora", "mote", "deadbolt", "obi", "eas"] as const
const TOOL_SET = new Set<string>(TOOL_ORDER)
const adeRank = (id: string) => (ADE_ORDER.includes(id as (typeof ADE_ORDER)[number]) ? ADE_ORDER.indexOf(id as (typeof ADE_ORDER)[number]) : ADE_ORDER.length)
const harnessRank = (id: string) => (HARNESS_ORDER.includes(id as (typeof HARNESS_ORDER)[number]) ? HARNESS_ORDER.indexOf(id as (typeof HARNESS_ORDER)[number]) : HARNESS_ORDER.length)
const toolRank = (id: string) => (TOOL_ORDER.includes(id as (typeof TOOL_ORDER)[number]) ? TOOL_ORDER.indexOf(id as (typeof TOOL_ORDER)[number]) : TOOL_ORDER.length)

export interface HarnessRow {
  readonly id: string
  readonly pinned: string
  readonly isTool: boolean
}

export const adeRows = (s: FleetSnapshot): ReadonlyArray<HarnessRow> => {
  const { harnesses = {} } = s.manifest.versions
  return Object.entries(harnesses)
    .filter(([id]) => ADE_SET.has(id))
    .map(([id, pinned]) => ({ id, pinned, isTool: false }))
    .sort((a, b) => adeRank(a.id) - adeRank(b.id) || a.id.localeCompare(b.id))
}

export const harnessRows = (s: FleetSnapshot): ReadonlyArray<HarnessRow> => {
  const { harnesses = {}, tools = {} } = s.manifest.versions
  const rows: HarnessRow[] = []
  for (const [id, pinned] of Object.entries(harnesses)) {
    if (!ADE_SET.has(id)) rows.push({ id, pinned, isTool: false })
  }
  for (const [id, pinned] of Object.entries(tools)) {
    if (HARNESS_SET.has(id) && !rows.some((r) => r.id === id)) {
      rows.push({ id, pinned, isTool: true })
    }
  }
  return rows.sort((a, b) => harnessRank(a.id) - harnessRank(b.id) || a.id.localeCompare(b.id))
}

export const toolRows = (s: FleetSnapshot): ReadonlyArray<HarnessRow> => {
  const { tools = {} } = s.manifest.versions
  const toolsByOs = (s.manifest.versions as { toolsByOs?: { darwin?: Record<string, string> } }).toolsByOs?.darwin ?? {}
  const managedTools = s.manifest.tools ?? {}
  const seen = new Map<string, string>()
  for (const id of TOOL_ORDER) {
    const pinned = tools[id] ?? toolsByOs[id] ?? (id in managedTools ? "synced" : undefined)
    if (pinned !== undefined) seen.set(id, pinned)
  }
  for (const id of Object.keys(managedTools)) {
    if (!seen.has(id) && !HARNESS_SET.has(id) && !ADE_SET.has(id)) {
      seen.set(id, tools[id] ?? toolsByOs[id] ?? "synced")
    }
  }
  return [...seen.entries()]
    .filter(([id]) => TOOL_SET.has(id) || id in managedTools)
    .map(([id, pinned]) => ({ id, pinned, isTool: true }))
    .sort((a, b) => toolRank(a.id) - toolRank(b.id) || a.id.localeCompare(b.id))
}

export const shortVersion = (v: string) => v.split("-")[0] ?? v

const githubName = (identity: string) => (identity.startsWith("exe-dev") && identity.endsWith("[bot]") ? "exe.dev bot" : identity)

const signIn = (s: FleetSnapshot, id: string, host: Host, tool: string): string | null => {
  const auth = s.status[id]?.auth
  if (tool === "gh") {
    const account = s.manifest.accounts[host.accounts.gh ?? ""]
    return account === undefined ? null : githubName(account.identity)
  }
  if (tool === "agy" || tool === "pi" || tool === "claude" || tool === "eas") {
    const how = auth?.[tool]
    return how === undefined || how === "ok" || how === "-" ? null : how.replace("+", ", ")
  }
  return null
}

export const harnessCell = (s: FleetSnapshot, { id, host }: HostEntry, row: HarnessRow): Cell => {
  const status = s.status[id]
  if (status === undefined) return dash
  if (status.error !== undefined) return { text: "unreachable", tone: "muted", title: status.error }

  // Check declarative tool config status if this tool is managed in manifest.tools
  const toolSpec = s.manifest.tools?.[row.id]
  const configAssigned = toolSpec !== undefined && matchesHostScope(toolSpec.hosts, id)
  const toolProbe = configAssigned ? status.tools?.[row.id] : undefined

  if (row.pinned === "synced") {
    if (!configAssigned) return dash
    if (toolProbe === undefined) return { text: "pending", tone: "muted" }
    const title = toolProbe.detail ? `${toolSpec.files[0]?.target ?? ""} · ${toolProbe.detail}` : (toolSpec.files[0]?.target ?? "")
    if (toolProbe.status === "ok") return { text: "ok", tone: "ink", title }
    return { text: `config ${toolProbe.status}`, tone: "alert", title }
  }

  const installed = status.versions?.[row.id] ?? null
  const managed = row.isTool || host.harnesses.includes(row.id)
  if (!managed) return installed === null ? dash : { text: "unmanaged", tone: "muted", title: installed }
  if (installed === null) {
    if (configAssigned && toolProbe && toolProbe.status !== "ok") {
      return toolProbe.detail
        ? { text: `config ${toolProbe.status}`, tone: "alert", title: toolProbe.detail }
        : { text: `config ${toolProbe.status}`, tone: "alert" }
    }
    return row.isTool ? dash : { text: "Not installed", tone: "alert" }
  }
  const how = signIn(s, id, host, row.id)
  if (how === "no") return { text: "Login needed", tone: "alert" }
  if (installed !== row.pinned) {
    return { text: `${shortVersion(installed)}, not pinned`, tone: "alert", title: `${installed}, pinned ${row.pinned}` }
  }
  if (configAssigned && toolProbe && toolProbe.status !== "ok") {
    const title = `${installed} · config ${toolProbe.status}${toolProbe.detail ? ` (${toolProbe.detail})` : ""}`
    return { text: `config ${toolProbe.status}`, tone: "alert", title }
  }
  return { text: how === null ? "ok" : `ok, ${how}`, tone: "ink", title: installed }
}

export interface ExtensionRow {
  readonly id: string
  readonly kind: "hook" | "plugin" | "plugins" | "extension"
  readonly harnesses: ReadonlyArray<"agy" | "claude" | "pi" | "paseo">
}

/** Hooks, plugins and extensions the manifest installs, with the harnesses that load them. */
export const extensionRows = (s: FleetSnapshot): ReadonlyArray<ExtensionRow> => {
  const { agy, claude, pi, paseo } = s.manifest.harness
  const claudeHooks = JSON.stringify(claude?.hooks ?? {})
  const hooks = Object.keys(agy?.hooks ?? {}).map((id): ExtensionRow => ({
    id,
    kind: "hook",
    // Claude hooks have no names, so match on the command they run (`tape-sync` runs `tape`).
    harnesses: claudeHooks.includes(id.split("-")[0] ?? id) ? ["agy", "claude"] : ["agy"]
  }))
  const plugins = ((agy?.plugins ?? []) as ReadonlyArray<string>).map((name): ExtensionRow => ({
    id: name.split("@")[0] ?? name,
    kind: "plugin",
    harnesses: ["agy"]
  }))
  const paseoKit: ReadonlyArray<ExtensionRow> = paseo?.pluginKit === undefined ? [] : [{ id: "paseo-kit", kind: "plugins", harnesses: ["paseo"] }]
  const piKit: ReadonlyArray<ExtensionRow> = pi?.piKit === undefined ? [] : [{ id: "pi-kit", kind: "extension", harnesses: ["pi"] }]
  return [...hooks, ...plugins, ...paseoKit, ...piKit]
}

/** Short revision for `paseo-kit` / `pi-kit` if present in the host's status snapshot. */
export const extensionRev = (s: FleetSnapshot, hostId: string, extId: string): string | null => {
  const st = s.status[hostId]
  if (st === undefined) return null
  const raw =
    extId === "paseo-kit" ? (st.paseo_kit_rev ?? st.versions?.["paseo-kit"])
    : extId === "pi-kit" ? (st.pi_kit_rev ?? st.versions?.["pi-kit"])
    : st.versions?.[extId]
  return typeof raw === "string" && raw.length > 0 ? raw.slice(0, 7) : null
}

// ── Toolchains ──────────────────────────────────────────────────────────────

export const TOOLCHAINS = ["gh", "node", "python3", "rustc", "go", "pnpm", "bun", "uv", "cf", "playwright-cli", "biome", "jq", "rg", "fd", "tmux", "sqlite3"] as const
export type ToolchainId = (typeof TOOLCHAINS)[number]

export interface ToolchainRow {
  readonly id: ToolchainId
  readonly pinned: string | null
  readonly isPinned: boolean
}

export const toolchainRows = (s: FleetSnapshot): ReadonlyArray<ToolchainRow> => {
  const pinnedMap = s.manifest.versions.toolchains ?? {}
  const toolsMap = s.manifest.versions.tools ?? {}
  const hosts = Object.keys(s.manifest.hosts)
  return TOOLCHAINS.map((id) => {
    const manifestVer = pinnedMap[id] ?? toolsMap[id] ?? null
    if (manifestVer !== null) return { id, pinned: manifestVer, isPinned: true }
    const observed = hosts.map((h) => s.status[h]?.versions?.[id]).find((v) => typeof v === "string" && v.length > 0) ?? null
    return { id, pinned: observed, isPinned: false }
  })
}

export const toolchainCell = (s: FleetSnapshot, { id }: HostEntry, row: ToolchainRow): Cell => {
  const status = s.status[id]
  if (status === undefined) return { text: "-", tone: "muted" }
  if (isSleeping(s, id)) return { text: "-", tone: "muted", title: "sleeping" }
  if (status.error !== undefined) return { text: "unreachable", tone: "muted", title: status.error }
  const installed = status.versions?.[row.id] ?? null
  if (installed === null || installed === "") return { text: "-", tone: "muted" }
  if (row.isPinned && row.pinned !== null && installed !== row.pinned) {
    return { text: `${shortVersion(installed)}, not pinned`, tone: "alert", title: `${installed}, expected ${row.pinned}` }
  }
  return { text: "ok", tone: "ink", title: installed }
}

export const toolchainSummary = (s: FleetSnapshot): string => {
  const rows = toolchainRows(s)
  const hosts = allHosts(s)
  const anyPresent = rows.some((r) => r.pinned !== null)
  if (!anyPresent) return "Awaiting snapshot"
  const allMatch = rows.every((r) =>
    hosts.every((h) => {
      const c = toolchainCell(s, h, r)
      return c.tone === "ink" || c.text === "-"
    })
  )
  return allMatch ? (hosts.length === 1 ? "All ok" : `Same on all ${hosts.length} hosts`) : "Drift detected"
}

// ── MCP ─────────────────────────────────────────────────────────────────────

export interface McpRow {
  readonly id: string
  readonly transport: string
}

export const mcpRows = (s: FleetSnapshot): ReadonlyArray<McpRow> => {
  const seen = new Map<string, string>()
  for (const status of Object.values(s.status)) {
    const servers = status.mcp?.servers
    if (!servers) continue
    for (const [id, info] of Object.entries(servers)) {
      if (!seen.has(id)) seen.set(id, info.transport || "stdio")
    }
  }
  return [...seen.entries()]
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([id, transport]) => ({ id, transport }))
}

export const mcpCell = (s: FleetSnapshot, { id, host }: HostEntry, row: McpRow): Cell => {
  const status = s.status[id]
  if (status === undefined) return { text: "-", tone: "muted" }
  if (isSleeping(s, id)) return { text: "-", tone: "muted", title: "sleeping" }
  if (status.error !== undefined) return { text: "unreachable", tone: "muted", title: status.error }
  const server = status.mcp?.servers?.[row.id]
  if (server === undefined) return { text: "-", tone: "muted" }

  const active = (["pi", "agy", "claude"] as const).filter((k) => host.harnesses.includes(k))
  const details = active.map((k) => `${k}: ${server.harnesses[k] ?? "missing"}`).join(" · ")
  const title = `${row.transport} · ${details}${server.binOk ? "" : " · binary missing"}`

  if (!server.binOk) return { text: "bin missing", tone: "alert", title }
  const states = active.map((k) => server.harnesses[k] ?? "missing")
  if (states.includes("err")) return { text: "error", tone: "alert", title }
  if (states.includes("auth")) return { text: "needs auth", tone: "alert", title }
  if (states.includes("missing") || states.includes("disabled")) return { text: "drift", tone: "alert", title }
  if (states.length > 0 && states.every((st) => st === "untrusted")) return { text: "untrusted", tone: "muted", title }
  return { text: "ok", tone: "ink", title }
}

export const mcpSummary = (s: FleetSnapshot): string => {
  const rows = mcpRows(s)
  if (rows.length === 0) return "Awaiting snapshot"
  const hosts = allHosts(s)
  let issues = 0
  for (const row of rows) {
    for (const h of hosts) {
      if (mcpCell(s, h, row).tone === "alert") issues += 1
    }
  }
  return issues === 0 ? `${rows.length} servers ok` : `${issues} alert${issues === 1 ? "" : "s"}`
}

// ── Managed Tooling ─────────────────────────────────────────────────────────

export interface ToolConfigRow {
  readonly id: string
  readonly description: string
  readonly hosts: "all" | ReadonlyArray<string>
  readonly target: string
  readonly format: string
}

const matchesHostScope = (scope: "all" | ReadonlyArray<string>, hostId: string): boolean =>
  scope === "all" || scope.includes(hostId)

export const toolConfigRows = (s: FleetSnapshot): ReadonlyArray<ToolConfigRow> => {
  const tools = s.manifest.tools
  if (!tools) return []
  return Object.entries(tools)
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([id, spec]) => ({
      id,
      description: spec.description ?? "",
      hosts: spec.hosts,
      target: spec.files[0]?.target ?? "",
      format: spec.files[0]?.format ?? "",
    }))
}

export const toolConfigCell = (s: FleetSnapshot, { id }: HostEntry, row: ToolConfigRow): Cell => {
  if (!matchesHostScope(row.hosts, id)) return { text: "-", tone: "muted", title: "not assigned" }
  const status = s.status[id]
  if (status === undefined) return { text: "-", tone: "muted" }
  if (isSleeping(s, id)) return { text: "-", tone: "muted", title: "sleeping" }
  if (status.error !== undefined) return { text: "unreachable", tone: "muted", title: status.error }
  const info = status.tools?.[row.id]
  if (info === undefined) return { text: "pending", tone: "muted", title: row.target }
  const title = info.detail ? `${row.target} · ${info.detail}` : row.target
  if (info.status === "ok") return { text: "ok", tone: "ink", title }
  return { text: info.status, tone: "alert", title }
}

export const toolConfigSummary = (s: FleetSnapshot): string => {
  const rows = toolConfigRows(s)
  if (rows.length === 0) return "None configured"
  const hosts = allHosts(s)
  let issues = 0
  for (const row of rows) {
    for (const h of hosts) {
      if (toolConfigCell(s, h, row).tone === "alert") issues += 1
    }
  }
  return issues === 0 ? `${rows.length} tools ok` : `${issues} alert${issues === 1 ? "" : "s"}`
}

// ── Mesh activity ───────────────────────────────────────────────────────────

export interface ActivityItem {
  readonly id: string
  readonly icon: "config" | "paseo-kit" | "pi-kit"
  readonly title: string
  readonly detail: string
  readonly path: string
  readonly time: string
}

const kitSignalPath = (s: FleetSnapshot, kitProject: unknown, fallbackName: string): string => {
  const projectName = typeof kitProject === "string" && kitProject.length > 0 ? kitProject : fallbackName
  const repo = s.manifest.projects[projectName]?.repo
  return repo ? `signals/repo/${repo}` : `signals/${projectName}`
}

export const meshActivity = (s: FleetSnapshot): ReadonlyArray<ActivityItem> => {
  const ids = Object.keys(s.manifest.hosts)
  const synced = ids.filter((id) => isSynced(s, id)).length
  const applied = ids.length === 1
    ? (synced === 1 ? "local host" : "0 of 1 host")
    : `${synced === ids.length ? `all ${ids.length}` : `${synced} of ${ids.length}`} hosts`
  const items: Array<ActivityItem> = [
    {
      id: "fleet-config",
      icon: "config",
      title: "Fleet config",
      detail: `Rev ${s.rev}, applied on ${applied}`,
      path: "desired/fleet.json",
      time: s.generatedAt === null ? "pending" : clock(s.generatedAt)
    }
  ]
  if (s.manifest.harness.paseo?.pluginKit !== undefined) {
    const withRev = ids.filter((id) => extensionRev(s, id, "paseo-kit") !== null)
    const rev = withRev.length > 0 ? extensionRev(s, withRev[0]!, "paseo-kit") : null
    items.push({
      id: "paseo-kit",
      icon: "paseo-kit",
      title: "paseo-kit",
      detail: rev !== null ? `Rev ${rev}, present on ${withRev.length} of ${ids.length} peers` : `Configured on ${ids.filter((id) => s.manifest.hosts[id]?.harnesses.includes("paseo")).length} peers`,
      path: kitSignalPath(s, s.manifest.harness.paseo?.pluginKit?.project, "paseo-kit"),
      time: rev !== null ? rev : "pinned"
    })
  }
  if (s.manifest.harness.pi?.piKit !== undefined) {
    const withRev = ids.filter((id) => extensionRev(s, id, "pi-kit") !== null)
    const rev = withRev.length > 0 ? extensionRev(s, withRev[0]!, "pi-kit") : null
    items.push({
      id: "pi-kit",
      icon: "pi-kit",
      title: "pi-kit",
      detail: rev !== null ? `Rev ${rev}, present on ${withRev.length} of ${ids.length} peers` : `Configured on ${ids.filter((id) => s.manifest.hosts[id]?.harnesses.includes("pi")).length} peers`,
      path: kitSignalPath(s, s.manifest.harness.pi?.piKit?.project, "pi-kit"),
      time: rev !== null ? rev : "pinned"
    })
  }
  return items
}

export const isSignedOut = (s: FleetSnapshot, id: string, harness: string) =>
  (s.status[id]?.auth as Record<string, string> | undefined)?.[harness] === "no"

// ── Projects ────────────────────────────────────────────────────────────────

export interface ProjectCell {
  readonly host: string
  readonly state: ProjectState
  /** Where the instances kept on this host deploy to, such as `app.example.com`. */
  readonly deploys: string | null
  /** Latest local git metadata when available from the host probe. */
  readonly git: ProjectGitMeta | null
}
export interface ProjectRow {
  readonly id: string
  readonly repo: string | null
  readonly visibility: string
  readonly states: ReadonlyArray<ProjectCell>
  readonly problem: "MISS" | "ERR" | null
}

export const shortAge = (ts: number | undefined): string => {
  if (!ts || ts <= 0) return ""
  const sec = Math.max(0, Math.floor(Date.now() / 1000 - ts))
  if (sec < 60) return `${sec}s`
  const min = Math.floor(sec / 60)
  if (min < 60) return `${min}m`
  const hr = Math.floor(min / 60)
  if (hr < 48) return `${hr}h`
  return `${Math.floor(hr / 24)}d`
}

export const repoLinks = (repo: string | null) => {
  if (!repo) return null
  const base = `https://github.com/${repo}`
  return { repo: base, prs: `${base}/pulls`, commits: `${base}/commits`, issues: `${base}/issues`, actions: `${base}/actions` }
}
export interface ProjectGroup {
  readonly id: string
  readonly ok: number
  readonly total: number
  readonly rows: ReadonlyArray<ProjectRow>
}

const deploysFrom = (project: Project, host: string): string | null => {
  const targets = Object.values(project.instances ?? {}).flatMap((raw) => {
    const instance = raw as { readonly host?: string; readonly domain?: string; readonly cfProfile?: string }
    if (instance.host !== host) return []
    return [instance.domain ?? (instance.cfProfile === undefined ? "deployed" : `${instance.cfProfile} worker`)]
  })
  return targets.length === 0 ? null : targets.join(", ")
}

export const projectGroups = (s: FleetSnapshot, group: string): ReadonlyArray<ProjectGroup> => {
  const hosts = visibleHosts(s, group)
  const byGroup = new Map<string, Array<ProjectRow>>()
  for (const [id, project] of Object.entries(s.manifest.projects)) {
    if (group !== ALL && project.group !== group) continue
    const states = hosts.map(({ id: host }) => ({
      host,
      state: s.projects[id]?.[host] ?? ("-" as const),
      deploys: deploysFrom(project, host),
      git: s.projectMeta?.[id]?.[host] ?? null
    }))
    const problem = states.some((c) => c.state === "MISS") ? "MISS" : states.some((c) => c.state === "ERR") ? "ERR" : null
    const rows = byGroup.get(project.group) ?? []
    rows.push({ id, repo: project.repo, visibility: project.visibility, states, problem })
    byGroup.set(project.group, rows)
  }
  return [...byGroup].map(([id, rows]) => {
    const cells = rows.flatMap((r) => r.states).filter((c) => c.state !== "-")
    return { id, rows, ok: cells.filter((c) => c.state === "ok").length, total: cells.length }
  })
}

export const projectTotals = (groups: ReadonlyArray<ProjectGroup>) => ({
  projects: groups.reduce((n, g) => n + g.rows.length, 0),
  ok: groups.reduce((n, g) => n + g.ok, 0),
  total: groups.reduce((n, g) => n + g.total, 0)
})

/** How many of the projects assigned to a host are there. */
export const hostProjectTotals = (groups: ReadonlyArray<ProjectGroup>, host: string) => {
  const cells = groups.flatMap((g) => g.rows).flatMap((r) => r.states).filter((c) => c.host === host && c.state !== "-")
  return { ok: cells.filter((c) => c.state === "ok").length, total: cells.length }
}

// ── Needs attention ─────────────────────────────────────────────────────────

export interface Attention {
  readonly key: string
  readonly title: string
  readonly detail: string | null
  readonly command: string | null
}

const planned = (account: Account | undefined) =>
  account === undefined ? null : account.plan === undefined ? account.identity : `${account.identity}, ${capitalize(account.plan)} plan`

/** Turns a `fleet doctor` line, `[host] problem -> run: command`, into a readable item. */
const doctorItem = (s: FleetSnapshot, line: string): Attention => {
  const [, host = "", rest = line] = /^\[([^\]]+)\]\s*(.*)$/.exec(line) ?? []
  const [problem = rest, command = null] = rest.split(/\s*->\s*run:\s*/)
  const item = (title: string, detail: string | null = null): Attention => ({ key: line, title, detail, command })
  const accountFor = (slot: string) => planned(s.manifest.accounts[s.manifest.hosts[host]?.accounts[slot] ?? ""])

  const signedOut = /^(agy|pi|claude) (?:not logged in|has no auth|not authenticated)/.exec(problem)
  if (signedOut) return item(`${signedOut[1]} is logged out on ${host}`, accountFor(signedOut[1]!))
  const rev = /^config rev (\S+) != \S+ (\S+)/.exec(problem)
  if (rev) return item(`${host} config is behind`, `On ${rev[1]}, cockpit is on ${rev[2]}`)
  const down = /^unreachable: (.*)/.exec(problem)
  if (down) return item(`${host} is unreachable`, down[1] ?? null)
  const drifted = /^config drift \((.*)\)/.exec(problem)
  if (drifted) return item(`${host} has config drift`, drifted[1] ?? null)
  const version = /^(\S+) (\S+) != pinned (\S+)/.exec(problem)
  if (version) return item(`${version[1]} is off its pin on ${host}`, `Runs ${version[2]}, pinned ${version[3]}`)
  return host === "" ? item(problem) : item(`${problem}${host === "fleet.json" ? "" : ` on ${host}`}`, host === "fleet.json" ? host : null)
}

export const attention = (s: FleetSnapshot): ReadonlyArray<Attention> => {
  const missing = Object.entries(s.projects).flatMap(([id, states]) =>
    Object.entries(states).filter(([, state]) => state === "MISS").map(([host]): Attention => {
      const project = s.manifest.projects[id]
      return {
        key: `miss-${id}-${host}`,
        title: `${id} is missing on ${host}`,
        detail: project === undefined ? null : [project.repo ?? "local only", project.group].join(", "),
        command: project?.repo == null ? null : `fleet projects sync --host ${host}`
      }
    })
  )
  // Sign-ins and outages need a person; lead with them, then the routine sync work.
  const items = s.doctor.map((line) => doctorItem(s, line))
  const urgent = (a: Attention) => /logged out|unreachable|down/.test(a.title)
  return [...items.filter(urgent), ...missing, ...items.filter((a) => !urgent(a))]
}

// ── Accounts ────────────────────────────────────────────────────────────────

export interface QuotaWindow {
  readonly label: string
  readonly pct: number
  readonly reset: string
}
export interface AccountRow {
  readonly id: string
  readonly glyph: GlyphName
  readonly service: string
  readonly plan: string | null
  readonly identity: string
  readonly hosts: ReadonlyArray<string>
  readonly windows: ReadonlyArray<QuotaWindow>
}

const services: Record<string, { readonly slot: string; readonly provider: string; readonly name: string; readonly glyph: GlyphName }> = {
  antigravity: { slot: "agy", provider: "antigravity", name: "Antigravity", glyph: "agy" },
  claude: { slot: "claude", provider: "claude", name: "Claude", glyph: "claude" },
  "opencode-go": { slot: "pi", provider: "opencode-go", name: "OpenCode", glyph: "opencode" }
}

/** `alice@example.com` as `alice`, `Acme company key` as `Acme`. */
export const shortIdentity = (identity: string) => identity.split(/[@\s]/)[0] || identity

const windowLabel = (label: string) => {
  const name = label.split(" · ").at(-1) ?? label
  return /session/i.test(name) ? "5h" : /week/i.test(name) ? "Week" : /month/i.test(name) ? "Month" : name
}

/** `3h 5m`, `4d 1h`: time left, measured when the snapshot was taken. */
export const timeUntil = (iso: string | null | undefined, from: string | null) => {
  const minutes = Math.floor((Date.parse(iso ?? "") - Date.parse(from ?? "")) / 60_000)
  if (!Number.isFinite(minutes) || minutes < 0) return DASH
  const days = Math.floor(minutes / 1440)
  const hours = Math.floor((minutes % 1440) / 60)
  return days > 0 ? `${days}d ${hours}h` : hours > 0 ? `${hours}h ${minutes % 60}m` : `${minutes}m`
}

const quotaWindows = (windows: ReadonlyArray<UsageWindow>, from: string | null): ReadonlyArray<QuotaWindow> => {
  // Antigravity also meters third-party models; the fleet only runs Gemini on it.
  const gemini = windows.filter((w) => w.label.startsWith("Gemini"))
  return (gemini.length > 0 ? gemini : windows).flatMap((w) =>
    typeof w.remainingPct !== "number"
      ? []
      : [{ label: windowLabel(w.label), pct: Math.min(100, Math.max(0, Math.round(w.remainingPct))), reset: timeUntil(w.resetsAt, from) }]
  )
}

const SERVICE_ORDER = Object.keys(services)

export const accountRows = (s: FleetSnapshot) => {
  const rows = Object.entries(s.manifest.accounts).flatMap(([id, account]): ReadonlyArray<AccountRow> => {
    const service = services[account.service]
    if (service === undefined) return []
    const hosts = allHosts(s).filter(({ host }) => host.accounts[service.slot] === id).map((h) => h.id)
    if (hosts.length === 0) return []
    const reading = hosts
      .map((host) => s.usage[host]?.providers?.find((p) => p.id === service.provider)?.windows ?? [])
      .find((windows) => windows.length > 0)
    return [{
      id,
      glyph: service.glyph,
      service: service.name,
      plan: account.plan === undefined ? null : capitalize(account.plan),
      identity: account.identity,
      hosts,
      windows: quotaWindows(reading ?? [], s.generatedAt)
    }]
  })
  // The first account of each service leads (the cockpit's own), then the shared ones.
  const read = rows.filter((r) => r.windows.length > 0)
  const isLead = (r: AccountRow) => read.find((o) => o.service === r.service) === r
  const byService = (a: AccountRow, b: AccountRow) =>
    SERVICE_ORDER.findIndex((k) => services[k]!.name === a.service) - SERVICE_ORDER.findIndex((k) => services[k]!.name === b.service)
  return {
    read: [...read.filter(isLead).sort(byService), ...read.filter((r) => !isLead(r)).sort(byService)],
    // A signed-out account is already listed under Needs attention.
    unread: rows.filter((r) => r.windows.length === 0 && !r.hosts.every((host) => isSignedOut(s, host, r.glyph)))
  }
}

// ── Header ──────────────────────────────────────────────────────────────────

export const clock = (iso: string) => {
  const d = new Date(iso)
  return `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`
}
