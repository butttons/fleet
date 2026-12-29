/** Pure view-model: everything the views show, derived from one snapshot and the active host group. */
import type { Account, FleetSnapshot, HookProjection, Host, Project, ProjectGitMeta, ProjectState, UsageWindow } from "./domain.ts"
import { type GlyphName, glyphs } from "./glyphs.ts"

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

export const anyHostHasServerId = (hosts: ReadonlyArray<HostEntry>): boolean =>
  hosts.some(({ host }) => typeof host.paseo?.serverId === "string" && host.paseo.serverId.length > 0)

export const daemon = (s: FleetSnapshot, id: string): { readonly health: Health; readonly text: string; readonly title?: string } => {
  const status = s.status[id]
  if (status === undefined) return { health: "pending", text: "probing" }
  if (isSleeping(s, id)) {
    const age = lastSeenAge(s, id)
    return { health: "sleeping", text: "sleeping", ...(age !== null ? { title: `Last seen ${age}` } : {}) }
  }
  if (status.error !== undefined) return { health: "down", text: "unreachable", title: status.error }
  const host = s.manifest.hosts[id]
  if (host !== undefined && host.harnesses.includes("paseo")) {
    const paseo = status.services?.paseo ?? "-"
    return { health: paseo.startsWith("up") ? "ok" : "down", text: paseo === "-" ? "no daemon" : paseo }
  }
  const services = status.services ?? {}
  for (const [svc, val] of Object.entries(services)) {
    if (host?.harnesses.includes(svc) && val && val !== "-") {
      return { health: val.startsWith("down") || val === "off" ? "down" : "ok", text: val }
    }
  }
  return { health: "ok", text: "online" }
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
  const shellMatches = wanted === undefined || wanted.default === "" || sh.default === wanted.default
  const missing = wanted && shellMatches ? wanted.plugins.filter((p) => !plugins.includes(p)) : []
  const mismatch = wanted !== undefined && (
    !shellMatches ||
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

const providerGlyphAliases: Record<string, GlyphName> = {
  antigravity: "agy",
  "opencode-go": "opencode"
}
export const providerGlyph = (provider: string): GlyphName | null => {
  const mapped = providerGlyphAliases[provider] ?? provider
  return mapped in glyphs ? (mapped as GlyphName) : null
}

export const profileRows = (s: FleetSnapshot) =>
  Object.entries(s.manifest.profiles).map(([id, p]) => ({
    id,
    name: p.name,
    notes: p.notes,
    glyph: providerGlyph(p.provider),
    model: p.model.split("/").at(-1) ?? p.model
  }))

// ── ADE, Harnesses & Harness Tools (100% manifest-driven) ──────────────────

export interface HarnessRow {
  readonly id: string
  readonly pinned: string
  readonly isTool: boolean
  readonly icon?: string
}

export const adeRows = (s: FleetSnapshot): ReadonlyArray<HarnessRow> => {
  const ades = s.manifest.versions.ades ?? {}
  return Object.entries(ades).map(([id, pinned]) => ({
    id,
    pinned,
    isTool: false,
    icon: typeof s.manifest.harness[id]?.icon === "string" ? s.manifest.harness[id].icon : undefined
  }))
}

export const harnessRows = (s: FleetSnapshot): ReadonlyArray<HarnessRow> => {
  const harnesses = s.manifest.versions.harnesses ?? {}
  return Object.entries(harnesses).map(([id, pinned]) => ({
    id,
    pinned,
    isTool: false,
    icon: typeof s.manifest.harness[id]?.icon === "string" ? s.manifest.harness[id].icon : undefined
  }))
}

export const toolRows = (s: FleetSnapshot): ReadonlyArray<HarnessRow> => {
  const tools = s.manifest.versions.tools ?? {}
  const managedTools = s.manifest.tools ?? {}
  const seen = new Map<string, string>()
  for (const [id, pinned] of Object.entries(tools)) {
    seen.set(id, pinned)
  }
  for (const id of Object.keys(managedTools)) {
    if (!seen.has(id)) {
      seen.set(id, "synced")
    }
  }
  return [...seen.entries()].map(([id, pinned]) => ({ id, pinned, isTool: true }))
}

export const harnessMarkIds = (s: FleetSnapshot): ReadonlyArray<string> =>
  harnessRows(s).map((r) => r.id)

export const shortVersion = (v: string) => v.split("-")[0] ?? v

const githubName = (identity: string) => (identity.startsWith("exe-dev") && identity.endsWith("[bot]") ? "exe.dev bot" : identity)

const signIn = (s: FleetSnapshot, id: string, host: Host, tool: string): string | null => {
  const auth = s.status[id]?.auth
  if (tool === "gh") {
    const account = s.manifest.accounts[host.accounts.gh ?? ""]
    return account === undefined ? null : githubName(account.identity)
  }
  const how = auth?.[tool]
  return how === undefined || how === "ok" || how === "-" ? null : how.replace("+", ", ")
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
  readonly harnesses: ReadonlyArray<string>
}

/** Hooks, plugins and extensions declared by any harness in the manifest. */
export const extensionRows = (s: FleetSnapshot): ReadonlyArray<ExtensionRow> => {
  const hooksByName = new Map<string, Array<string>>()
  const pluginsByName = new Map<string, Array<string>>()
  const kits: Array<ExtensionRow> = []

  const claudeHooksRaw = JSON.stringify(s.manifest.harness.claude?.hooks ?? {})

  for (const [hname, spec] of Object.entries(s.manifest.harness)) {
    if (!spec || typeof spec !== "object") continue

    if (spec.hooks && typeof spec.hooks === "object" && !Array.isArray(spec.hooks)) {
      if (hname === "claude") {
        // Claude hooks are event-keyed (PreToolUse, SessionStart, ...); matched below by command prefix.
      } else {
        for (const hookId of Object.keys(spec.hooks)) {
          const list = hooksByName.get(hookId) ?? []
          if (!list.includes(hname)) list.push(hname)
          if (claudeHooksRaw.includes(hookId.split("-")[0] ?? hookId) && !list.includes("claude")) {
            list.push("claude")
          }
          hooksByName.set(hookId, list)
        }
      }
    }

    if (Array.isArray(spec.plugins)) {
      for (const rawName of spec.plugins as ReadonlyArray<unknown>) {
        if (typeof rawName !== "string" || !rawName) continue
        const name = rawName.split("@")[0] ?? rawName
        const list = pluginsByName.get(name) ?? []
        if (!list.includes(hname)) list.push(hname)
        pluginsByName.set(name, list)
      }
    }

    if (spec.pluginKit !== undefined && spec.pluginKit !== null) {
      const kitId = hname === "paseo"
        ? "paseo-kit"
        : (typeof spec.pluginKit.project === "string" && spec.pluginKit.project.length > 0
            ? spec.pluginKit.project
            : `${hname}-kit`)
      kits.push({ id: kitId, kind: "plugins", harnesses: [hname] })
    }

    if (spec.piKit !== undefined && spec.piKit !== null) {
      kits.push({ id: hname === "pi" ? "pi-kit" : `${hname}-kit`, kind: "extension", harnesses: [hname] })
    }
  }

  const hooks: Array<ExtensionRow> = [...hooksByName.entries()].map(([id, harnesses]) => ({
    id,
    kind: "hook",
    harnesses
  }))
  const plugins: Array<ExtensionRow> = [...pluginsByName.entries()].map(([id, harnesses]) => ({
    id,
    kind: "plugin",
    harnesses
  }))
  return [...hooks, ...plugins, ...kits]
}

/** Short revision for a kit/extension if present in the host's status snapshot. */
export const extensionRev = (s: FleetSnapshot, hostId: string, extId: string): string | null => {
  const st = s.status[hostId]
  if (st === undefined) return null
  const raw =
    extId === "paseo-kit" ? (st.paseo_kit_rev ?? st.versions?.["paseo-kit"])
    : extId === "pi-kit" ? (st.pi_kit_rev ?? st.versions?.["pi-kit"])
    : st.versions?.[extId]
  return typeof raw === "string" && raw.length > 0 ? raw.slice(0, 7) : null
}

// ── Toolchains (100% manifest-driven, OS-aware) ────────────────────────────

export interface ToolchainRow {
  readonly id: string
  readonly pinned: string | null
  readonly pinnedByOs: Readonly<Record<string, string>>
  readonly isPinned: boolean
}

const normalizeOsKey = (os: string | undefined): string => {
  const low = (os ?? "").trim().toLowerCase()
  return low === "macos" ? "darwin" : low
}

export const toolchainRows = (s: FleetSnapshot): ReadonlyArray<ToolchainRow> => {
  const toolchains = s.manifest.versions.toolchains ?? {}
  const toolsByOs = s.manifest.versions.toolsByOs ?? {}
  const orderedIds: Array<string> = []
  const byOsMap = new Map<string, Record<string, string>>()

  for (const id of Object.keys(toolchains)) {
    orderedIds.push(id)
  }
  for (const [osKey, osTools] of Object.entries(toolsByOs)) {
    const normOs = normalizeOsKey(osKey)
    if (!osTools || typeof osTools !== "object") continue
    for (const [id, ver] of Object.entries(osTools)) {
      if (!orderedIds.includes(id)) orderedIds.push(id)
      const entry = byOsMap.get(id) ?? {}
      entry[normOs] = ver
      byOsMap.set(id, entry)
    }
  }

  return orderedIds.map((id) => {
    const crossVer = toolchains[id] ?? null
    const osPins = byOsMap.get(id) ?? {}
    const osVals = Object.values(osPins)
    const displayPinned = crossVer ?? osVals[0] ?? null
    return {
      id,
      pinned: displayPinned,
      pinnedByOs: osPins,
      isPinned: crossVer !== null || osVals.length > 0
    }
  })
}

export const toolchainCell = (s: FleetSnapshot, { id }: HostEntry, row: ToolchainRow): Cell => {
  const status = s.status[id]
  if (status === undefined) return { text: "-", tone: "muted" }
  if (isSleeping(s, id)) return { text: "-", tone: "muted", title: "sleeping" }
  if (status.error !== undefined) return { text: "unreachable", tone: "muted", title: status.error }
  const installed = status.versions?.[row.id] ?? null
  if (installed === null || installed === "") return { text: "-", tone: "muted" }

  const hostOs = normalizeOsKey(status.os)
  const expected = (hostOs && row.pinnedByOs[hostOs])
    ?? (Object.keys(row.pinnedByOs).length === 0 ? row.pinned : (s.manifest.versions.toolchains?.[row.id] ?? null))

  if (expected !== null && installed !== expected) {
    return { text: `${shortVersion(installed)}, not pinned`, tone: "alert", title: `${installed}, expected ${expected}` }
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

// ── Hooks (projected from fleet.json by backend snapshot) ───────────────────

export const hookRows = (s: FleetSnapshot): ReadonlyArray<HookProjection> =>
  s.hooks ?? []

export const shortTarget = (target: string): string => {
  if (!target) return ""
  const parts = target.split("/")
  return parts.length <= 2 ? target : `…/${parts.slice(-2).join("/")}`
}

export const hookCell = (s: FleetSnapshot, { id, host }: HostEntry, row: HookProjection): Cell => {
  if (!host.harnesses.includes(row.harness)) {
    return { text: "-", tone: "muted", title: `${row.harness} not enabled on ${id}` }
  }
  const status = s.status[id]
  if (status === undefined) return { text: "-", tone: "muted" }
  if (isSleeping(s, id)) return { text: "-", tone: "muted", title: "sleeping" }
  if (status.error !== undefined) return { text: "unreachable", tone: "muted", title: status.error }
  const hs = status.hooks?.[row.harness]
  if (hs === undefined) return { text: "pending", tone: "muted", title: row.target }
  const cmdState = hs.commands?.[row.command]
  if (cmdState === "ok") {
    return { text: "ok", tone: "ink", title: `${row.target} · ${row.command}` }
  }
  if (cmdState === "missing") {
    const label = hs.status === "missing" ? "missing" : "drifted"
    return { text: label, tone: "alert", title: `${row.target} · ${hs.detail ?? row.command}` }
  }
  if (hs.status === "ok") {
    return { text: "ok", tone: "ink", title: `${row.target} · ${row.command}` }
  }
  return { text: hs.status, tone: "alert", title: `${row.target} · ${hs.detail ?? row.command}` }
}

export const hooksSummary = (s: FleetSnapshot): string => {
  const rows = hookRows(s)
  if (rows.length === 0) return "None configured"
  const hosts = allHosts(s)
  let issues = 0
  for (const row of rows) {
    for (const h of hosts) {
      if (hookCell(s, h, row).tone === "alert") issues += 1
    }
  }
  return issues === 0 ? `${rows.length} hook${rows.length === 1 ? "" : "s"} ok` : `${issues} alert${issues === 1 ? "" : "s"}`
}

// ── MCP (100% manifest-driven) ─────────────────────────────────────────────

export const mcpHarnesses = (s: FleetSnapshot): ReadonlyArray<string> =>
  Object.entries(s.manifest.harness)
    .filter(([, spec]) => Boolean(spec && typeof spec === "object" && spec.mcpTarget))
    .map(([id]) => id)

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

  const active = mcpHarnesses(s).filter((k) => host.harnesses.includes(k))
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

export const toolsOverviewSummary = (s: FleetSnapshot): { readonly text: string; readonly hasAlert: boolean } => {
  const rows = toolRows(s)
  if (rows.length === 0) return { text: "None configured", hasAlert: false }
  const hosts = allHosts(s)
  let issues = 0
  for (const row of rows) {
    for (const h of hosts) {
      if (harnessCell(s, h, row).tone === "alert") issues += 1
    }
  }
  return issues === 0
    ? { text: `${rows.length} tools ok`, hasAlert: false }
    : { text: `${issues} alert${issues === 1 ? "" : "s"}`, hasAlert: true }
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
  readonly icon: string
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
  for (const [hname, spec] of Object.entries(s.manifest.harness)) {
    if (!spec || typeof spec !== "object") continue
    if (spec.pluginKit !== undefined && spec.pluginKit !== null) {
      const kitId = hname === "paseo" ? "paseo-kit" : `${hname}-kit`
      const withRev = ids.filter((id) => extensionRev(s, id, kitId) !== null)
      const rev = withRev.length > 0 ? extensionRev(s, withRev[0]!, kitId) : null
      items.push({
        id: kitId,
        icon: kitId,
        title: kitId,
        detail: rev !== null
          ? `Rev ${rev}, present on ${withRev.length} of ${ids.length} peers`
          : `Configured on ${ids.filter((id) => s.manifest.hosts[id]?.harnesses.includes(hname)).length} peers`,
        path: kitSignalPath(s, spec.pluginKit.project, kitId),
        time: rev !== null ? rev : "pinned"
      })
    }
    if (spec.piKit !== undefined && spec.piKit !== null) {
      const kitId = hname === "pi" ? "pi-kit" : `${hname}-kit`
      const withRev = ids.filter((id) => extensionRev(s, id, kitId) !== null)
      const rev = withRev.length > 0 ? extensionRev(s, withRev[0]!, kitId) : null
      items.push({
        id: kitId,
        icon: kitId,
        title: kitId,
        detail: rev !== null
          ? `Rev ${rev}, present on ${withRev.length} of ${ids.length} peers`
          : `Configured on ${ids.filter((id) => s.manifest.hosts[id]?.harnesses.includes(hname)).length} peers`,
        path: kitSignalPath(s, spec.piKit.project, kitId),
        time: rev !== null ? rev : "pinned"
      })
    }
  }
  return items
}

export const isSignedOut = (s: FleetSnapshot, id: string, harness: string) =>
  s.status[id]?.auth?.[harness] === "no"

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
  const trimmed = repo.trim().replace(/\/+$/, "").replace(/\.git$/i, "")
  if (!trimmed) return null
  const base = /^https?:\/\//i.test(trimmed) ? trimmed : `https://github.com/${trimmed}`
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

  const signedOut = /^(\S+) (?:not logged in|has no auth|not authenticated)/.exec(problem)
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

// ── Accounts (100% manifest-driven) ────────────────────────────────────────

export type AccountStatus = "signed_out" | "not_fetched" | "no_quota" | null

export interface QuotaWindow {
  readonly label: string
  readonly pct: number
  readonly reset: string
}
export interface AccountRow {
  readonly id: string
  readonly serviceKey: string
  readonly provider: string
  readonly icon: string
  readonly service: string
  readonly plan: string | null
  readonly identity: string
  readonly hosts: ReadonlyArray<string>
  readonly windows: ReadonlyArray<QuotaWindow>
  readonly status: AccountStatus
}

export interface AccountGroup {
  readonly key: string
  readonly provider: string
  readonly name: string
  readonly icon: string
  readonly metered: boolean
  readonly accounts: ReadonlyArray<AccountRow>
}

interface ServiceMeta {
  readonly provider: string
  readonly name: string
  readonly icon: string
  readonly metered: boolean
  readonly order: number
}

const knownServices: Record<string, ServiceMeta> = {
  antigravity: { provider: "antigravity", name: "Antigravity", icon: "agy", metered: true, order: 0 },
  claude: { provider: "claude", name: "Claude", icon: "claude", metered: true, order: 1 },
  "opencode-go": { provider: "opencode-go", name: "OpenCode", icon: "opencode", metered: true, order: 2 },
  github: { provider: "github", name: "GitHub", icon: "gh", metered: false, order: 100 }
}

const serviceMetaFor = (service: string): ServiceMeta =>
  knownServices[service] ?? {
    provider: service,
    name: capitalize(service),
    icon: service,
    metered: true,
    order: 50
  }

export const accountStatusCell = (status: AccountStatus): Cell | null => {
  if (status === "signed_out") return { text: "Signed out", tone: "alert" }
  if (status === "not_fetched") return { text: "Not fetched", tone: "muted" }
  if (status === "no_quota") return { text: "No quota reading", tone: "muted" }
  return null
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

export const accountGroups = (s: FleetSnapshot): ReadonlyArray<AccountGroup> => {
  const hostEntries = allHosts(s)
  const byService = new Map<string, { meta: ServiceMeta; accounts: Array<AccountRow> }>()

  for (const [id, account] of Object.entries(s.manifest.accounts)) {
    const hosts = hostEntries
      .filter(({ host }) => Object.values(host.accounts).includes(id))
      .map((h) => h.id)
    if (hosts.length === 0) continue

    const meta = serviceMetaFor(account.service)
    const reading = hosts
      .map((host) => s.usage[host]?.providers?.find((p) => p.id === meta.provider)?.windows ?? [])
      .find((windows) => windows.length > 0)
    const windows = quotaWindows(reading ?? [], s.generatedAt)
    const allHostsSignedOut = hosts.every((host) => isSignedOut(s, host, meta.icon))
    const anyNotFetched = hosts.some(
      (host) => s.usage[host]?.providers?.find((p) => p.id === meta.provider)?.status === "not_fetched"
    )
    const status: AccountStatus =
      windows.length > 0
        ? null
        : allHostsSignedOut
        ? "signed_out"
        : anyNotFetched
        ? "not_fetched"
        : meta.metered
        ? "no_quota"
        : null

    const row: AccountRow = {
      id,
      serviceKey: account.service,
      provider: meta.provider,
      icon: meta.icon,
      service: meta.name,
      plan: account.plan === undefined ? null : capitalize(account.plan),
      identity: account.identity,
      hosts,
      windows,
      status
    }

    const existing = byService.get(account.service)
    if (existing) {
      existing.accounts.push(row)
    } else {
      byService.set(account.service, { meta, accounts: [row] })
    }
  }

  return [...byService.entries()]
    .sort(([, a], [, b]) => a.meta.order - b.meta.order || a.meta.name.localeCompare(b.meta.name))
    .map(([key, { meta, accounts }]) => ({
      key,
      provider: meta.provider,
      name: meta.name,
      icon: meta.icon,
      metered: meta.metered,
      accounts
    }))
}

// ── Header ──────────────────────────────────────────────────────────────────

/** `14:05`: wall-clock time of the snapshot in the browser's locale. */
export const clock = (iso: string) => new Date(iso).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })
