/** The app root: owns the live snapshot and which slice of it is on screen. */
import { Effect, Schema, Stream } from "effect"
import { Command, Subscription } from "effect/ui"
import { Html, HtmlSubscription } from "effect/ui/html"
import { ALL } from "./derive.ts"
import { Desktop, type ProjectPopoverState } from "./Desktop.ts"
import { FleetSnapshot } from "./domain.ts"
import { feed, requestRefresh } from "./feed.ts"
import { Message, Page, ProjectPRSchema, Tab, Theme } from "./message.ts"
import { Mobile } from "./Mobile.ts"
import { type Freshness, setCustomIcons, ViewSwitch } from "./parts.ts"
import { Vaults } from "./Vaults.ts"

const COMPACT = "(max-width: 819px)"
const THEME_KEY = "fleet-theme"

const readInitialTheme = (): Theme => {
  const attr = document.documentElement.getAttribute("data-theme")
  if (attr === "dark" || attr === "light") return attr
  return window.matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light"
}

const ApplyTheme = Command.make("fleet/ApplyTheme", { args: { theme: Theme } }, ({ theme }) =>
  Effect.sync(() => {
    const root = document.documentElement
    root.setAttribute("data-theme", theme)
    root.style.colorScheme = theme
    const themeColor = document.querySelector('meta[name="theme-color"]')
    if (themeColor) themeColor.setAttribute("content", theme === "dark" ? "#0d0f11" : "#ffffff")
    const colorScheme = document.querySelector('meta[name="color-scheme"]')
    if (colorScheme) colorScheme.setAttribute("content", theme)
    try {
      localStorage.setItem(THEME_KEY, theme)
    } catch {
      // ignore storage errors
    }
  }))

const Refresh = Command.make("fleet/Refresh", {}, () =>
  Effect.map(requestRefresh, (snapshot) => Message.FinishedRefresh({ snapshot }))
)

const ScrollToTop = Command.make("fleet/ScrollToTop", {}, () => Effect.sync(() => window.scrollTo(0, 0)))

const FetchProjectPRs = Command.make("fleet/FetchProjectPRs", {
  args: { id: Schema.String, repo: Schema.String }
}, ({ id, repo }) =>
  Effect.tryPromise({
    try: async () => {
      const res = await fetch(`/api/project-prs?repo=${encodeURIComponent(repo)}`, { cache: "no-store" })
      if (!res.ok) return Message.LoadedProjectPRs({ id, prs: [], error: `HTTP ${res.status}` })
      const data = await res.json() as { prs?: unknown; error?: string }
      const prs = Array.isArray(data.prs) ? data.prs as Array<typeof ProjectPRSchema.Type> : []
      return Message.LoadedProjectPRs({ id, prs, error: data.error ?? null })
    },
    catch: (e) => e
  }).pipe(
    Effect.catch(() => Effect.succeed(Message.LoadedProjectPRs({ id, prs: [], error: "Could not load PRs" })))
  )
)

const VAULTS_HASH = "#vaults"

/** Keeps the open view across a reload. */
const RememberPage = Command.make("fleet/RememberPage", { args: { page: Page } }, ({ page }) =>
  Effect.sync(() => {
    history.replaceState(history.state, "", page === "vaults" ? VAULTS_HASH : location.pathname + location.search)
    window.scrollTo(0, 0)
  }))

export const App = Html.component({
  name: "App",
  model: Schema.Struct({
    page: Page,
    snapshot: Schema.NullOr(FleetSnapshot),
    /** The last read failed; `snapshot` still holds the one before. */
    failed: Schema.Boolean,
    refreshing: Schema.Boolean,
    group: Schema.String,
    tab: Tab,
    theme: Theme,
    compact: Schema.Boolean,
    openProject: Schema.NullOr(Schema.String),
    prLoading: Schema.Boolean,
    prError: Schema.NullOr(Schema.String),
    prItems: Schema.Array(ProjectPRSchema)
  }),
  message: Message
}).make({
  init: () => ({
    page: location.hash === VAULTS_HASH ? "vaults" as const : "fleet" as const,
    snapshot: null,
    failed: false,
    refreshing: false,
    group: ALL,
    tab: "overview" as const,
    theme: readInitialTheme(),
    compact: window.matchMedia(COMPACT).matches,
    openProject: null,
    prLoading: false,
    prError: null,
    prItems: []
  }),
  update: {
    ReceivedSnapshot: ($, { snapshot }) =>
      snapshot === null ? $.evolve({ failed: true }) : $.evolve({ snapshot, failed: false }),
    ClickedRefresh: ($) => ($.model.refreshing ? $.model : $.evolve({ refreshing: true }).run(Refresh.make({}))),
    FinishedRefresh: ($, { snapshot }) =>
      snapshot === null
        ? $.evolve({ refreshing: false, failed: true })
        : $.evolve({ refreshing: false, failed: false, snapshot }),
    PickedGroup: ($, { group }) => $.evolve({ group }),
    PickedPage: ($, { page }) => $.evolve({ page }).run(RememberPage.make({ page }).pipe(Command.asNoop)),
    PickedTab: ($, { tab }) => $.evolve({ tab }).run(ScrollToTop.make({}).pipe(Command.asNoop)),
    ToggledTheme: ($) => {
      const theme: Theme = $.model.theme === "dark" ? "light" : "dark"
      return $.evolve({ theme }).run(ApplyTheme.make({ theme }).pipe(Command.asNoop))
    },
    ChangedCompact: ($, { compact }) => $.evolve({ compact }),
    PickedProject: ($, { id }) => {
      const repo = $.model.snapshot?.manifest.projects[id]?.repo ?? null
      const base = $.evolve({ openProject: id, prLoading: repo !== null, prError: null, prItems: [] })
      return repo === null ? base : base.run(FetchProjectPRs.make({ id, repo }))
    },
    ClosedProject: ($) => $.evolve({ openProject: null, prLoading: false, prError: null, prItems: [] }),
    LoadedProjectPRs: ($, { id, prs, error }) =>
      $.model.openProject === id
        ? $.evolve({ prLoading: false, prError: error, prItems: prs })
        : $.model
  },
  subscriptions: ({ model }) => [
    Subscription.make("fleet/feed", feed.pipe(Stream.map((snapshot) => Message.ReceivedSnapshot({ snapshot })))),
    HtmlSubscription.onMediaQuery(COMPACT, (compact) =>
      compact === model.compact ? undefined : Message.ChangedCompact({ compact })),
    ...(model.openProject === null
      ? []
      : [HtmlSubscription.onDocument("keydown", (e) => (e.key === "Escape" ? Message.ClosedProject() : undefined))])
  ],
  view: (h, model) => {
    if (model.page === "vaults") {
      return Vaults(h, { props: {}, onEmit: { PickedFleet: () => Message.PickedPage({ page: "fleet" }) } })
    }
    const { snapshot, failed, refreshing, group, tab } = model
    if (snapshot === null) {
      return h.main.class("splash").attr("aria-busy", `${!failed}`).children(
        ViewSwitch(h, "fleet", (page) => Message.PickedPage({ page })),
        failed
          ? h.div.class("splash-error").attr("role", "alert").children(
            h.p.children("Can't reach the fleet server. Retrying every 30 seconds."),
            h.p.class("mono").children("fleet ui"),
            h.button.class("splash-retry").attr("type", "button").on("click", Message.ClickedRefresh())
              .children(refreshing ? "Trying" : "Try now")
          )
          : h.p.class("splash-wait").attr("role", "status").children("Loading the fleet snapshot")
      )
    }
    const freshness: Freshness = failed ? "stale" : snapshot.generatedAt === null ? "probing" : "live"
    setCustomIcons(snapshot.customIcons)
    const popover: ProjectPopoverState = model.openProject === null
      ? null
      : { id: model.openProject, loading: model.prLoading, error: model.prError, prs: model.prItems }
    return model.compact
      ? Mobile(h, snapshot, tab, group, freshness, refreshing, model.theme)
      : Desktop(h, snapshot, group, freshness, refreshing, popover, model.theme)
  }
})
