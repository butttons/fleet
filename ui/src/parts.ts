/** Small views shared by the desktop board and the mobile tabs. */
import type { Html } from "effect/ui/html"
import {
  type AccountRow,
  ALL,
  type Attention,
  type Cell,
  clock,
  type ExtensionRow,
  filterGroups,
  type ProjectRow,
  type QuotaWindow
} from "./derive.ts"
import type { FleetSnapshot } from "./domain.ts"
import { type Glyph, type GlyphName, glyphs } from "./glyphs.ts"
import { Message, type Page, type Theme } from "./message.ts"

export type H = Html.H<Message>

const pages: ReadonlyArray<{ readonly id: Page; readonly label: string }> = [
  { id: "fleet", label: "Fleet" },
  { id: "vaults", label: "Vaults" }
]

/** The wordmark doubles as the view switch: the open view is the page heading, the other a button. */
export const ViewSwitch = <Msg>(h: Html.H<Msg>, active: Page, pick: (page: Page) => Msg) =>
  h.nav.class("views").attr("aria-label", "Views").children(
    ...pages.map(({ id, label }) =>
      id === active
        ? h.h1.key(id).class("wordmark").children(label)
        : h.button.key(id).class("wordmark", "view-link").attr("type", "button").on("click", pick(id)).children(label)
    )
  )

/** Whether the numbers on screen are current. */
export type Freshness = "live" | "probing" | "stale"

const iconFiles = import.meta.glob<string>("./icons/*.{svg,png}", { eager: true, query: "?url", import: "default" })
let lastCustomIcons: ReadonlyArray<string> | undefined
let customIconSet: ReadonlySet<string> = new Set()

export const setCustomIcons = (icons: ReadonlyArray<string> | undefined) => {
  if (icons === lastCustomIcons) return
  lastCustomIcons = icons
  customIconSet = new Set(icons ?? [])
}

const iconUrl = (name: string) =>
  iconFiles[`./icons/${name}.svg`] ??
  iconFiles[`./icons/${name}.png`] ??
  (customIconSet.has(name) ? `/api/icons/${encodeURIComponent(name)}` : undefined)

export const GlyphIcon = <Msg>(h: Html.H<Msg>, name: GlyphName, size: number, label?: string) => {
  const glyph: Glyph = glyphs[name]
  return h.svg.class("glyph")
    .attrs({
      viewBox: glyph.viewBox,
      width: `${size}`,
      height: `${size}`,
      ...(label === undefined ? { "aria-hidden": "true" } : { role: "img", "aria-label": label })
    })
    .children(...glyph.shapes.map(({ tag, attrs }) => h[tag].attrs(attrs)))
}

/**
 * Unified icon resolver:
 * manifest icon (if present) -> bundled iconFiles -> customIcons (/api/icons/{name}) -> glyphs[name] -> fallback.
 */
const resolveIcon = <Msg>(
  h: Html.H<Msg>,
  name: string,
  size: number,
  options?: {
    readonly manifestIcon?: string | undefined
    readonly fallbackGlyph?: GlyphName | undefined
    readonly label?: string | undefined
  }
) => {
  const candidates = [options?.manifestIcon, name].filter((x): x is string => typeof x === "string" && x.length > 0)
  for (const candidate of candidates) {
    const url = iconUrl(candidate)
    if (url !== undefined) {
      return h.img.class("app-icon").attrs({
        src: url,
        width: `${size}`,
        height: `${size}`,
        alt: options?.label ?? ""
      })
    }
    if (candidate in glyphs) {
      return GlyphIcon(h, candidate as GlyphName, size, options?.label)
    }
  }
  if (options?.fallbackGlyph !== undefined) {
    return GlyphIcon(h, options.fallbackGlyph, size, options?.label)
  }
  return h.span.class("app-icon", "app-icon-letter").style({ width: `${size}px`, height: `${size}px` }).attr("aria-hidden", "true")
    .children((name.charAt(0) || "?").toUpperCase())
}

/** An app icon from bundled/custom icons, or a lettered tile for a project that has none yet. */
export const AppIcon = (h: H, name: string, size: number) => {
  const url = iconUrl(name)
  return url === undefined
    ? h.span.class("app-icon", "app-icon-letter").style({ width: `${size}px`, height: `${size}px` }).attr("aria-hidden", "true")
      .children(name.charAt(0).toUpperCase())
    : h.img.class("app-icon").attrs({ src: url, width: `${size}`, height: `${size}`, alt: "" })
}

export const HostIcon = (h: H, icon: string | undefined, size: number) =>
  resolveIcon(h, icon ?? "", size, { fallbackGlyph: "server" })

export const SectionIcon = (h: H, name: GlyphName, size = 16) => GlyphIcon(h, name, size)

export const ProjectGroupIcon = (h: H, groupId: string, size = 14) =>
  resolveIcon(h, groupId, size, {
    manifestIcon: groupId === "pinned" ? "pin" : undefined,
    fallbackGlyph: "folder"
  })

export const MoonIcon = (h: H, size = 11) => GlyphIcon(h, "moon", size)

const visibilityGlyph = (visibility: string): GlyphName =>
  visibility === "private" ? "lock" : visibility === "internal" ? "internal" : "globe"

export const VisibilityIcon = (h: H, visibility: string, size = 12) =>
  h.span.class("vis-icon").attrs({ title: visibility, role: "img", "aria-label": visibility }).children(
    GlyphIcon(h, visibilityGlyph(visibility), size)
  )

export const VisibilityBadge = (h: H, visibility: string, size = 11) =>
  h.span.class("vis-badge").attrs({ title: `Visibility: ${visibility}` }).children(
    GlyphIcon(h, visibilityGlyph(visibility), size),
    h.span.children(visibility)
  )

const vaultGlyphFallback = (name: string): GlyphName =>
  name === "ssh" ? "key"
  : name === "personal" ? "user"
  : name === "control" ? "internal"
  : "deadbolt"

export const VaultIcon = <Msg>(h: Html.H<Msg>, name: string, size = 13) =>
  resolveIcon(h, name, size, { fallbackGlyph: vaultGlyphFallback(name) })

/** The mark for a harness, tool, toolchain, account, or extension row. */
export const RowIcon = (h: H, id: string, size = 14, manifestIcon?: string, label?: string) =>
  resolveIcon(h, id, size, { manifestIcon, label })

export const Dot = (h: H, tone: "ok" | "down" | "sleeping" | "pending" | "stale") =>
  h.span.class("dot", `dot-${tone}`).attr("aria-hidden", "true")

export const CellText = (h: H, cell: Cell, ...classes: ReadonlyArray<string>) =>
  h.p.class(`tone-${cell.tone}`, ...classes).attrs(cell.title === undefined ? {} : { title: cell.title }).children(cell.text)

export const GroupFilter = (h: H, s: FleetSnapshot, active: string) =>
  h.div.class("filter").attrs({ role: "group", "aria-label": "Filter by project group" }).children(
    ...[ALL, ...filterGroups(s)].map((group) =>
      h.button.key(group).class("filter-item", group === active && "is-active")
        .attrs({ type: "button", "aria-pressed": `${group === active}` })
        .on("click", Message.PickedGroup({ group }))
        .children(group === ALL ? "All hosts" : group)
    )
  )

export const freshnessText = (freshness: Freshness, generatedAt: string | null) =>
  generatedAt === null
    ? "Probing hosts"
    : freshness === "stale" ? `Stale, updated ${clock(generatedAt)}` : `Live, updated ${clock(generatedAt)}`

export const LiveDot = (h: H, freshness: Freshness) =>
  Dot(h, freshness === "live" ? "ok" : freshness === "stale" ? "stale" : "pending")

export const RefreshIcon = (h: H) =>
  h.svg.class("glyph").attrs({
    viewBox: "0 0 24 24",
    width: "14",
    height: "14",
    fill: "none",
    stroke: "currentColor",
    "stroke-width": "2",
    "stroke-linecap": "round",
    "stroke-linejoin": "round",
    "aria-hidden": "true"
  }).children(
    h.path.attr("d", "M21 12a9 9 0 1 1-2.64-6.36L21 8"),
    h.path.attr("d", "M21 3v5h-5")
  )

export const ThemeToggle = (h: H, theme: Theme) => {
  const next = theme === "dark" ? "light" : "dark"
  const label = `Switch to ${next} mode`
  return h.button.class("theme-toggle")
    .attrs({ type: "button", "aria-label": label, title: label, "aria-pressed": `${theme === "dark"}` })
    .on("click", Message.ToggledTheme())
    .children(GlyphIcon(h, theme === "dark" ? "sun" : "moon", 14))
}

export const alertCount = (n: number) => (n === 0 ? "no doctor alerts" : `${n} doctor alert${n === 1 ? "" : "s"}`)

export const AttentionItem = (h: H, item: Attention, withDetail: boolean) =>
  h.li.key(item.key).class("attention-item").children(
    h.span.class("attention-mark").children(Dot(h, "down")),
    h.div.class("attention-body").children(
      h.p.class("attention-title").children(item.title),
      withDetail && item.detail !== null ? h.p.class("attention-detail").children(item.detail) : null,
      item.command === null ? null : h.p.class("attention-command").children(item.command)
    )
  )

const meterTone = (pct: number) => (pct <= 10 ? "is-out" : pct < 30 ? "is-low" : "")

export const QuotaLine = (h: H, w: QuotaWindow) =>
  h.div.class("quota-line").children(
    h.p.class("quota-label").children(w.label),
    h.div.class("meter").attr("aria-hidden", "true").children(
      h.div.class("meter-fill", meterTone(w.pct)).style({ width: `${w.pct}%` })
    ),
    h.p.class("quota-pct").children(`${w.pct}%`),
    h.p.class("quota-reset").children(w.reset)
  )

export const UnreadAccount = (h: H, account: AccountRow) =>
  h.div.key(account.id).class("account").children(
    h.div.class("account-icon").children(RowIcon(h, account.icon, 16, undefined, account.service)),
    h.div.children(
      h.p.class("account-key").children(account.identity),
      h.p.class("small").children(account.hosts.join(", "))
    )
  )

const stateWords = { ok: "ok", MISS: "missing", ERR: "unreachable", "-": "not assigned" } as const
const stateClass = { ok: "is-ok", MISS: "is-miss", ERR: "is-err", "-": "" } as const

export const ProjectLine = (h: H, row: ProjectRow) =>
  h.div.key(row.id).class("project", row.problem !== null && "has-problem").children(
    AppIcon(h, row.id, 16),
    h.div.class("project-name").children(
      h.p.children(row.id),
      ...(["MISS", "ERR"] as const).flatMap((state) => {
        const hosts = row.states.filter((c) => c.state === state).map((c) => c.host)
        return hosts.length === 0
          ? []
          : [h.p.key(state).class("project-problem", state === "ERR" && "is-err").children(`${stateWords[state] === "missing" ? "Missing on" : "Can't reach"} ${hosts.join(", ")}`)]
      })
    ),
    h.div.class("host-dots").attrs({
      role: "img",
      "aria-label": row.states.map((c) => `${c.host} ${stateWords[c.state]}`).join(", ")
    }).children(
      ...row.states.map((c) => h.span.class("host-dot", stateClass[c.state]).attr("title", `${c.host}: ${stateWords[c.state]}`))
    )
  )

export const harnessLabel = (s: FleetSnapshot, id: string): string => {
  const custom = s.manifest.harness[id]?.label
  if (typeof custom === "string" && custom.length > 0) return custom
  return id
}

export const ExtensionIcons = (h: H, s: FleetSnapshot, row: ExtensionRow, harnesses: ReadonlyArray<string>) =>
  row.harnesses
    .filter((id) => harnesses.includes(id))
    .map((id) => RowIcon(h, id, 14, s.manifest.harness[id]?.icon, harnessLabel(s, id)))
