/** The Deadbolt vault editor. Secret values live here only while shown or edited, and leave with this component. */
import { Effect, Redacted, Schema, Stream } from "effect"
import { Command, Component, Subscription, UiSchema } from "effect/ui"
import { Html, HtmlCommand, HtmlSubscription } from "effect/ui/html"
import {
  Action,
  blank,
  type Field,
  getItem,
  getItems,
  getStatus,
  Item,
  ItemRow,
  looksLikeEnv,
  parseEnv,
  Provenance,
  refOf,
  reveal,
  Secret,
  send,
  Status
} from "./deadbolt.ts"
import { ViewSwitch, VaultIcon } from "./parts.ts"

const REVEAL_MS = 30_000
const TOAST_MS = 6_000
const UNDO_MS = 12_000
const STATUS_MS = 30_000
const ITEM_TYPES = ["note", "api", "login", "database", "server"] as const

const Str = Schema.String
const Panel = Schema.Literals(["none", "new", "import"])
const Undo = Schema.Struct({ vault: Str, item: Str })

const Model = Schema.Struct({
  phase: Schema.Literals(["loading", "ready", "missing", "unreachable"]),
  status: Schema.NullOr(Status),
  vault: Schema.NullOr(Str),
  items: Schema.NullOr(Schema.Array(ItemRow)),
  itemsError: Schema.NullOr(Str),
  name: Schema.NullOr(Str),
  item: Schema.NullOr(Item),
  itemError: Schema.NullOr(Str),
  /** Narrow screens show the list or the item; this picks the item. */
  open: Schema.Boolean,
  tag: Schema.NullOr(Str),
  query: Str,
  revealed: Schema.Array(Schema.Struct({ field: Str, value: Secret, token: Schema.Number })),
  /** Bumped to stop a reveal that was asked for before the tab lost focus. */
  epoch: Schema.Number,
  edit: Schema.NullOr(Schema.Struct({ field: Str, value: Secret, touched: Schema.Boolean })),
  add: Schema.Struct({ name: Str, value: Secret, isSecret: Schema.Boolean }),
  provenance: Schema.NullOr(Provenance),
  path: Str,
  confirming: Schema.NullOr(Str),
  focused: Schema.NullOr(Str),
  panel: Panel,
  draft: Schema.Struct({ name: Str, tags: Str, type: Str }),
  envText: Secret,
  envPlain: Schema.Array(Str),
  passphrase: Secret,
  unlockError: Schema.NullOr(Str),
  busy: Schema.Array(Str),
  away: Schema.Boolean,
  syncedAt: Schema.NullOr(Schema.Number),
  syncError: Schema.NullOr(Str),
  now: Schema.Number,
  serial: Schema.Number,
  toast: Schema.NullOr(Schema.Struct({ id: Schema.Number, text: Str, bad: Schema.Boolean, undo: Schema.NullOr(Undo) }))
})
type Model = typeof Model.Type

const Message = UiSchema.TaggedEnum({
  GotStatus: { status: Schema.NullOr(Status), code: Schema.Number },
  GotItems: { vault: Str, items: Schema.NullOr(Schema.Array(ItemRow)), why: Str },
  GotItem: { vault: Str, name: Str, item: Schema.NullOr(Item), why: Str },
  Ticked: { now: Schema.Number },
  ClickedRetry: {},
  ClickedFleet: {},
  PickedVault: { vault: Str },
  PickedTag: { tag: Schema.NullOr(Str) },
  UpdatedQuery: { query: Str },
  PickedItem: { name: Str },
  ClickedBack: {},
  ClickedReveal: { field: Str },
  Revealed: { vault: Str, item: Str, field: Str, epoch: Schema.Number, value: Secret },
  ExpiredReveal: { token: Schema.Number },
  ClickedHide: { field: Str },
  LeftTab: {},
  ReturnedToTab: {},
  ClickedCopy: { text: Secret, label: Str },
  ClickedCopySecret: { field: Str },
  Copied: { label: Str },
  Failed: { text: Str },
  FocusedField: { field: Schema.NullOr(Str) },
  ClickedEdit: { field: Str },
  UpdatedEdit: { value: Secret },
  CancelledEdit: {},
  SubmittedEdit: {},
  ClickedDeleteField: { field: Str },
  CancelledDelete: {},
  ConfirmedDelete: { field: Str },
  UpdatedAddName: { name: Str },
  UpdatedAddValue: { value: Secret },
  PastedEnv: { text: Secret },
  ToggledAddSecret: {},
  SubmittedAdd: {},
  UpdatedDescription: { value: Str },
  UpdatedHowTo: { value: Str },
  UpdatedPath: { value: Str },
  AddedPath: {},
  RemovedPath: { path: Str },
  CancelledProvenance: {},
  SubmittedProvenance: {},
  ToggledPanel: { panel: Panel },
  UpdatedDraft: { name: Str, tags: Str, type: Str },
  SubmittedDraft: {},
  UpdatedEnvText: { text: Secret },
  ChoseEnvFile: { file: Schema.instanceOf(File) },
  ToggledEnvPlain: { key: Str },
  SubmittedImport: {},
  ClickedDeleteItem: {},
  ClickedUndo: { vault: Str, item: Str },
  ClickedSync: {},
  ClickedLock: {},
  UpdatedPassphrase: { value: Secret },
  SubmittedPassphrase: {},
  Finished: { action: Action },
  Rejected: { action: Action, code: Schema.Number, why: Str },
  ExpiredToast: { id: Schema.Number },
  DismissedToast: {},
  PressedSearch: {},
  PressedSave: {},
  PressedLock: {},
  PressedMove: { by: Schema.Number },
  PressedEscape: {}
})
type Message = typeof Message.Type

export const VaultsEvents = UiSchema.TaggedEnum({ PickedFleet: {} })

type Ctx = Component.Update<Model, Message, typeof VaultsEvents.Type, {}>
type H = Html.H<Message>

const SearchInput = Html.ref("Vaults.search", "input")
const EditInput = Html.ref("Vaults.edit", "textarea")
const PassInput = Html.ref("Vaults.passphrase", "input")
const NameInput = Html.ref("Vaults.newName", "input")
const EnvInput = Html.ref("Vaults.env", "textarea")
const AddInput = Html.ref("Vaults.addName", "input")
const ItemButton = Html.ref("Vaults.item", "button")
const ValueButton = Html.ref("Vaults.value", "button")
const silent = () => Component.noop

// ── Commands ───────────────────────────────────────────────────────────────

const LoadStatus = Command.make("vaults/LoadStatus", {}, () =>
  Effect.map(Effect.promise(getStatus), (r) =>
    r.ok ? Message.GotStatus({ status: r.value, code: 200 }) : Message.GotStatus({ status: null, code: r.status })))

const LoadItems = Command.make("vaults/LoadItems", { args: { vault: Str } }, ({ vault }) =>
  Effect.map(Effect.promise(() => getItems(vault)), (r) =>
    Message.GotItems({ vault, items: r.ok ? r.value : null, why: r.ok ? "" : r.why })))

const LoadItem = Command.make("vaults/LoadItem", { args: { vault: Str, name: Str } }, ({ vault, name }) =>
  Effect.map(Effect.promise(() => getItem(vault, name)), (r) =>
    Message.GotItem({ vault, name, item: r.ok ? r.value : null, why: r.ok ? "" : r.why })))

const Send = Command.make("vaults/Send", { args: { action: Action } }, ({ action }) =>
  Effect.map(Effect.promise(() => send(action)), (r) =>
    r.ok ? Message.Finished({ action }) : Message.Rejected({ action, code: r.status, why: r.why })))

const Reveal = Command.make(
  "vaults/Reveal",
  { args: { vault: Str, item: Str, field: Str, epoch: Schema.Number } },
  ({ vault, item, field, epoch }) =>
    Effect.map(Effect.promise(() => reveal(vault, item, field)), (r) =>
      r.ok
        ? Message.Revealed({ vault, item, field, epoch, value: r.value })
        : Message.Failed({ text: `Couldn't reveal ${field}. ${r.why}` }))
)

const ExpireReveal = Command.make("vaults/ExpireReveal", { args: { token: Schema.Number } }, ({ token }) =>
  Effect.as(Effect.sleep(REVEAL_MS), Message.ExpiredReveal({ token })))

const ExpireToast = Command.make("vaults/ExpireToast", { args: { id: Schema.Number, ms: Schema.Number } }, ({ id, ms }) =>
  Effect.as(Effect.sleep(ms), Message.ExpiredToast({ id })))

const ReadEnvFile = Command.make("vaults/ReadEnvFile", { args: { file: Schema.instanceOf(File) } }, ({ file }) =>
  Effect.promise(() =>
    file.text().then(
      (text) => Message.UpdatedEnvText({ text: Redacted.make(text) }),
      () => Message.Failed({ text: "Couldn't read that file." })
    )
  ))

const writeClipboard = async (text: string) => {
  // `navigator.clipboard` is missing when the page is served over plain http from another host.
  if (navigator.clipboard !== undefined) return navigator.clipboard.writeText(text)
  const area = document.createElement("textarea")
  const before = document.activeElement
  area.value = text
  area.style.cssText = "position:fixed;opacity:0"
  document.body.append(area)
  area.select()
  const ok = document.execCommand("copy")
  area.remove()
  if (before instanceof HTMLElement) before.focus()
  if (!ok) throw new Error("copy refused")
}

const Copy = Command.make("vaults/Copy", { args: { text: Secret, label: Str } }, ({ text, label }) =>
  Effect.promise(() =>
    writeClipboard(Redacted.value(text)).then(
      () => Message.Copied({ label }),
      () => Message.Failed({ text: "The browser blocked the clipboard." })
    )
  ))

/** Copies without the value ever reaching the Model or the page. */
const CopySecret = Command.make("vaults/CopySecret", { args: { vault: Str, item: Str, field: Str } }, ({ vault, item, field }) =>
  Effect.promise(async () => {
    const r = await reveal(vault, item, field)
    if (!r.ok) return Message.Failed({ text: `Couldn't copy ${field}. ${r.why}` })
    return writeClipboard(Redacted.value(r.value)).then(
      () => Message.Copied({ label: field }),
      () => Message.Failed({ text: "The browser blocked the clipboard." })
    )
  }))

// ── Model helpers ──────────────────────────────────────────────────────────

const emptyAdd = { name: "", value: blank, isSecret: true }
const closed = {
  revealed: [],
  edit: null,
  add: emptyAdd,
  provenance: null,
  path: "",
  confirming: null,
  focused: null
} as const
const noItem = { ...closed, name: null, item: null, itemError: null, open: false } as const
const noPanel = { panel: "none", draft: { name: "", tags: "", type: "note" }, envText: blank, envPlain: [] } as const

const busyKey = (a: Action) => (a._tag === "DeleteField" ? `DeleteField:${a.field}` : a._tag)
const isBusy = (m: Model, key: string) => m.busy.includes(key)
const isEmpty = (s: Secret) => Redacted.value(s) === ""

const isDirty = (m: Model) =>
  m.edit?.touched === true || m.provenance !== null || m.path !== "" || m.add.name !== "" || !isEmpty(m.add.value)

const say = ($: Component.Step<Model, Message, typeof VaultsEvents.Type>, text: string, bad = false, undo: typeof Undo.Type | null = null) => {
  const id = $.model.serial + 1
  return $.evolve({ serial: id, toast: { id, text, bad, undo } })
    .run(ExpireToast.make({ id, ms: undo === null ? TOAST_MS : UNDO_MS }))
}

const unsaved = ($: Ctx) => say($, "Save or cancel your changes first.", true)

const act = ($: Component.Step<Model, Message, typeof VaultsEvents.Type>, action: Action) =>
  isBusy($.model, busyKey(action))
    ? $.evolve({})
    : $.evolve({ busy: (b) => [...b, busyKey(action)] }).run(Send.make({ action }))

const openItem = ($: Ctx, name: string, open: boolean) =>
  $.evolve({ ...noItem, name, open }).run(LoadItem.make({ vault: $.model.vault ?? "", name }))

const fieldOf = (m: Model, name: string): Field | undefined => m.item?.fields.find((f) => f.name === name)

const shownItems = (m: Model): ReadonlyArray<ItemRow> => {
  const words = m.query.toLowerCase().split(/\s+/).filter((w) => w !== "")
  return (m.items ?? []).filter((i) => {
    const text = [i.name, i.project, i.targetFile, ...i.tags].join(" ").toLowerCase()
    return (m.tag === null || i.tags.includes(m.tag)) && words.every((w) => text.includes(w.replace(/^#/, "")))
  })
}

/** Imported keys, matched to the item's fields by env name first so a re-import updates instead of duplicating. */
const envEntries = (m: Model) =>
  parseEnv(Redacted.value(m.envText)).map(({ key, value }) => {
    const known = m.item?.fields.find((f) => f.envKey === key || f.name === key.toLowerCase())
    return {
      key,
      field: known?.name ?? key.toLowerCase(),
      value,
      replaces: known !== undefined,
      isSecret: known?.isSecret ?? !m.envPlain.includes(key)
    }
  })

const splitTags = (text: string) => [...new Set(text.split(/[\s,]+/).map((t) => t.replace(/^#/, "")).filter((t) => t !== ""))]

/** Ends every secret on screen. An edit that only shows the stored value ends too; typed text stays, blurred by CSS. */
const mask = (m: Model) => ({
  revealed: [],
  edit: m.edit !== null && !m.edit.touched && fieldOf(m, m.edit.field)?.isSecret !== false ? null : m.edit
})

const editProvenance = ($: Ctx, f: (p: Provenance) => Provenance) =>
  $.model.item === null ? $.evolve({}) : $.evolve({ provenance: f($.model.provenance ?? $.model.item.provenance) })

const addPath = (p: Provenance, path: string): Provenance =>
  path.trim() === "" || p.usedIn.includes(path.trim()) ? p : { ...p, usedIn: [...p.usedIn, path.trim()] }

const submitEdit = ($: Ctx) => {
  const { edit, vault, name } = $.model
  if (edit === null || vault === null || name === null) return $.evolve({})
  const isSecret = fieldOf($.model, edit.field)?.isSecret ?? true
  if (!edit.touched) return $.evolve({ edit: null })
  if (isSecret && isEmpty(edit.value)) return $.evolve({})
  return act($, Action.EditField({ vault, item: name, field: edit.field, value: edit.value, isSecret }))
}

const submitProvenance = ($: Ctx) => {
  const { provenance, item, path, vault } = $.model
  if (item === null || vault === null || (provenance === null && path.trim() === "")) return $.evolve({})
  return act($, Action.SaveProvenance({
    vault,
    item: item.name,
    provenance: addPath(provenance ?? item.provenance, path)
  }))
}

const lock = ($: Ctx) =>
  $.model.status?.locked !== false ? $.run(HtmlCommand.focus(PassInput, silent)) : act($.evolve({ ...closed }), Action.Lock())

// ── Component ──────────────────────────────────────────────────────────────

const definition = Html.component({ name: "Vaults", model: Model, message: Message, events: VaultsEvents })

export const Vaults = definition.make({
  init: ($) =>
    $.set({
      ...noItem,
      ...noPanel,
      phase: "loading",
      status: null,
      vault: null,
      items: null,
      itemsError: null,
      tag: null,
      query: "",
      epoch: 0,
      passphrase: blank,
      unlockError: null,
      busy: [],
      away: false,
      syncedAt: null,
      syncError: null,
      now: 0,
      serial: 0,
      toast: null
    }).run(LoadStatus.make({})),
  update: {
    GotStatus: ($, { status, code }) => {
      const m = $.model
      if (status === null) {
        // One missed poll keeps what is on screen.
        return m.phase === "ready" ? m : $.evolve({ phase: code === 0 ? "unreachable" : "missing" })
      }
      if (status.locked) {
        return $.evolve({ ...noItem, ...noPanel, phase: "ready", status, items: null, itemsError: null, vault: m.vault })
      }
      const serverSyncedMs = status.sync?.lastSyncedAt ? Date.parse(status.sync.lastSyncedAt) : NaN
      const nextSyncedAt = Number.isFinite(serverSyncedMs) ? serverSyncedMs : m.syncedAt
      const nextSyncError = status.sync ? status.sync.lastError : m.syncError
      const vault = status.vaults.find((v) => v.name === m.vault) ?? status.vaults.find((v) => v.isDefault) ?? status.vaults[0]
      const next = $.evolve({
        phase: "ready",
        status,
        vault: vault?.name ?? null,
        syncedAt: nextSyncedAt,
        syncError: nextSyncError
      })
      return vault !== undefined && (m.items === null || vault.name !== m.vault) && m.itemsError === null
        ? next.run(LoadItems.make({ vault: vault.name }))
        : next
    },
    GotItems: ($, { vault, items, why }) => {
      if (vault !== $.model.vault) return $.model
      if (items === null) return $.evolve({ itemsError: why })
      const next = $.evolve({ items, itemsError: null })
      const name = items.some((i) => i.name === $.model.name) ? $.model.name : items[0]?.name ?? null
      if (name === null) return next.evolve(noItem)
      return name === $.model.name
        ? next
        : next.evolve({ ...noItem, name }).run(LoadItem.make({ vault, name }))
    },
    GotItem: ($, { vault, name, item, why }) =>
      vault !== $.model.vault || name !== $.model.name
        ? $.model
        : item === null ? $.evolve({ itemError: why }) : $.evolve({ item, itemError: null }),
    Ticked: ($, { now }) => $.evolve({ now }).run(LoadStatus.make({})),
    ClickedRetry: ($) => {
      const { vault, name, itemsError, itemError, phase } = $.model
      if (phase !== "ready" || vault === null) return $.evolve({ phase: "loading" }).run(LoadStatus.make({}))
      if (itemsError !== null) return $.evolve({ itemsError: null }).run(LoadItems.make({ vault }))
      return itemError !== null && name !== null
        ? $.evolve({ itemError: null }).run(LoadItem.make({ vault, name }))
        : $.model
    },
    ClickedFleet: ($) => (isDirty($.model) ? unsaved($) : $.emit(VaultsEvents.PickedFleet())),
    PickedVault: ($, { vault }) => {
      if (vault === $.model.vault) return $.model
      if (isDirty($.model)) return unsaved($)
      return $.evolve({ ...noItem, ...noPanel, vault, items: null, itemsError: null, tag: null, query: "" })
        .run(LoadItems.make({ vault }))
    },
    PickedTag: ($, { tag }) => $.evolve({ tag }),
    UpdatedQuery: ($, { query }) => $.evolve({ query }),
    PickedItem: ($, { name }) => {
      if (name !== $.model.name) return isDirty($.model) ? unsaved($) : openItem($, name, true)
      // Choosing the open item again steps into its fields.
      const first = $.model.item?.fields[0]
      const next = $.evolve({ open: true })
      return first === undefined ? next : next.run(HtmlCommand.focus(ValueButton.at(first.name), silent))
    },
    ClickedBack: ($) => $.evolve({ open: false }),
    ClickedReveal: ($, { field }) => {
      const { vault, name, epoch } = $.model
      return vault === null || name === null ? $.model : $.run(Reveal.make({ vault, item: name, field, epoch }))
    },
    Revealed: ($, { vault, item, field, epoch, value }) => {
      const m = $.model
      if (vault !== m.vault || item !== m.name || epoch !== m.epoch || m.away) return m
      const token = m.serial + 1
      return $.evolve({ serial: token, revealed: (r) => [...r.filter((x) => x.field !== field), { field, value, token }] })
        .run(ExpireReveal.make({ token }))
    },
    ExpiredReveal: ($, { token }) => {
      const m = $.model
      const gone = m.revealed.find((r) => r.token === token)
      if (gone === undefined) return m
      return $.evolve({
        revealed: (r) => r.filter((x) => x.token !== token),
        edit: m.edit?.field === gone.field ? mask(m).edit : m.edit
      })
    },
    ClickedHide: ($, { field }) => $.evolve({ revealed: (r) => r.filter((x) => x.field !== field) }),
    LeftTab: ($) => $.evolve({ ...mask($.model), away: true, epoch: (n) => n + 1 }),
    ReturnedToTab: ($) => $.evolve({ away: false }),
    ClickedCopy: ($, { text, label }) => $.run(Copy.make({ text, label })),
    ClickedCopySecret: ($, { field }) => {
      const { vault, name } = $.model
      return vault === null || name === null ? $.model : $.run(CopySecret.make({ vault, item: name, field }))
    },
    Copied: ($, { label }) => say($, `Copied ${label}`),
    Failed: ($, { text }) => say($, text, true),
    FocusedField: ($, { field }) => $.evolve({ focused: field }),
    ClickedEdit: ($, { field }) => {
      const m = $.model
      if (m.edit?.touched === true) return m.edit.field === field ? m : unsaved($)
      const found = fieldOf(m, field)
      const shown = m.revealed.find((r) => r.field === field)
      const value = found?.isSecret === false ? Redacted.make(found.value) : shown?.value ?? blank
      return $.evolve({ edit: { field, value, touched: false }, confirming: null })
        .run(HtmlCommand.focus(EditInput, silent))
    },
    UpdatedEdit: ($, { value }) => $.evolve({ edit: (e) => (e === null ? null : { ...e, value, touched: true }) }),
    CancelledEdit: ($) => {
      const field = $.model.edit?.field
      const next = $.evolve({ edit: null })
      return field === undefined ? next : next.run(HtmlCommand.focus(ValueButton.at(field), silent))
    },
    SubmittedEdit: ($) => submitEdit($),
    ClickedDeleteField: ($, { field }) => $.evolve({ confirming: field }),
    CancelledDelete: ($) => $.evolve({ confirming: null }),
    ConfirmedDelete: ($, { field }) => {
      const { vault, name } = $.model
      return vault === null || name === null ? $.model : act($, Action.DeleteField({ vault, item: name, field }))
    },
    UpdatedAddName: ($, { name }) => $.evolve({ add: (a) => ({ ...a, name }) }),
    UpdatedAddValue: ($, { value }) => $.evolve({ add: (a) => ({ ...a, value }) }),
    PastedEnv: ($, { text }) => {
      const entries = parseEnv(Redacted.value(text))
      const [first] = entries
      return entries.length === 1 && first !== undefined
        ? $.evolve({ add: (a) => ({ ...a, name: first.key.toLowerCase(), value: Redacted.make(first.value) }) })
        : $.evolve({ ...noPanel, panel: "import", envText: text }).run(HtmlCommand.focus(EnvInput, silent))
    },
    ToggledAddSecret: ($) => $.evolve({ add: (a) => ({ ...a, isSecret: !a.isSecret }) }),
    SubmittedAdd: ($) => {
      const { add, vault, name } = $.model
      const field = add.name.trim()
      if (vault === null || name === null || field === "" || isEmpty(add.value)) return $.model
      if (fieldOf($.model, field) !== undefined) return say($, `${field} already exists. Edit it instead.`, true)
      return act($, Action.AddField({ vault, item: name, field, value: add.value, isSecret: add.isSecret }))
    },
    UpdatedDescription: ($, { value }) => editProvenance($, (p) => ({ ...p, description: value })),
    UpdatedHowTo: ($, { value }) => editProvenance($, (p) => ({ ...p, howToObtain: value })),
    UpdatedPath: ($, { value }) => $.evolve({ path: value }),
    AddedPath: ($) => ($.model.path.trim() === "" ? $.model : editProvenance($, (p) => addPath(p, $.model.path)).evolve({ path: "" })),
    RemovedPath: ($, { path }) => editProvenance($, (p) => ({ ...p, usedIn: p.usedIn.filter((x) => x !== path) })),
    CancelledProvenance: ($) => $.evolve({ provenance: null, path: "" }),
    SubmittedProvenance: ($) => submitProvenance($),
    ToggledPanel: ($, { panel }) => {
      if (panel === "none" || panel === $.model.panel) return $.evolve(noPanel)
      const next = $.evolve({ ...noPanel, panel, open: true })
      return panel === "new"
        ? next.run(HtmlCommand.focus(NameInput, silent))
        : next.run(HtmlCommand.focus(EnvInput, silent))
    },
    UpdatedDraft: ($, draft) => $.evolve({ draft: { name: draft.name, tags: draft.tags, type: draft.type } }),
    SubmittedDraft: ($) => {
      const { draft, vault, items } = $.model
      const item = draft.name.trim()
      if (vault === null || item === "") return $.model
      if (isDirty($.model)) return unsaved($)
      if (items?.some((i) => i.name === item) === true) return say($, `${item} already exists in ${vault}.`, true)
      return act($, Action.CreateItem({ vault, item, type: draft.type, tags: splitTags(draft.tags) }))
    },
    UpdatedEnvText: ($, { text }) => $.evolve({ envText: text }),
    ChoseEnvFile: ($, { file }) => $.run(ReadEnvFile.make({ file })),
    ToggledEnvPlain: ($, { key }) => $.evolve({ envPlain: (p) => (p.includes(key) ? p.filter((k) => k !== key) : [...p, key]) }),
    SubmittedImport: ($) => {
      const { vault, item } = $.model
      const entries = envEntries($.model)
      return vault === null || item === null || entries.length === 0
        ? $.model
        : act($, Action.ImportEnv({
          vault,
          item: item.name,
          entries: entries.map((e) => ({ field: e.field, value: Redacted.make(e.value), isSecret: e.isSecret }))
        }))
    },
    ClickedDeleteItem: ($) => {
      const { vault, name } = $.model
      return vault === null || name === null ? $.model : act($, Action.DeleteItem({ vault, item: name }))
    },
    ClickedUndo: ($, { vault, item }) => act($, Action.RestoreItem({ vault, item })),
    ClickedSync: ($) => act($, Action.Sync()),
    ClickedLock: ($) => lock($),
    UpdatedPassphrase: ($, { value }) => $.evolve({ passphrase: value, unlockError: null }),
    SubmittedPassphrase: ($) => (isEmpty($.model.passphrase) ? $.model : act($, Action.Unlock({ passphrase: $.model.passphrase }))),
    Finished: ($, { action }) => {
      const m = $.model
      const next = $.evolve({ busy: (b) => b.filter((k) => k !== busyKey(action)) })
      const here = "vault" in action && action.vault === m.vault
      const same = here && "item" in action && action.item === m.name
      const refresh = (step: typeof next) =>
        here && m.vault !== null ? step.run(LoadItems.make({ vault: m.vault }), LoadStatus.make({})) : step.run(LoadStatus.make({}))
      const reload = (step: typeof next) =>
        same && m.vault !== null && m.name !== null
          ? refresh(step).run(LoadItem.make({ vault: m.vault, name: m.name }))
          : refresh(step)
      return Action.match(action, {
        EditField: ({ field }) =>
          say(reload(same && m.edit?.field === field
            ? next.evolve({ edit: null, revealed: (r) => r.filter((x) => x.field !== field) })
            : next), `Saved ${field}`),
        AddField: ({ field }) =>
          say(reload(same ? next.evolve({ add: emptyAdd }).run(HtmlCommand.focus(AddInput, silent)) : next), `Added ${field}`),
        DeleteField: ({ field }) =>
          say(reload(same
            ? next.evolve({
              confirming: null,
              edit: m.edit?.field === field ? null : m.edit,
              revealed: (r) => r.filter((x) => x.field !== field)
            })
            : next), `Deleted ${field}`),
        SaveProvenance: () => say(reload(same ? next.evolve({ provenance: null, path: "" }) : next), "Saved provenance"),
        CreateItem: ({ vault, item }) =>
          say(here
            ? refresh(next.evolve({ ...noItem, ...noPanel, name: item, open: true, tag: null, query: "" }))
              .run(LoadItem.make({ vault, name: item }))
            : refresh(next), `Created ${item}`),
        DeleteItem: ({ vault, item }) => {
          const rows = m.items ?? []
          const left = rows.filter((i) => i.name !== item)
          const neighbour = left[Math.min(rows.findIndex((i) => i.name === item), left.length - 1)]?.name ?? null
          const gone = !here
            ? next
            : !same
            ? next.evolve({ items: left })
            : neighbour === null
            ? next.evolve({ ...noItem, ...noPanel, items: left })
            : next.evolve({ ...noItem, ...noPanel, items: left, name: neighbour }).run(LoadItem.make({ vault, name: neighbour }))
          return say(gone.run(LoadStatus.make({})), `Deleted ${item}`, false, { vault, item })
        },
        RestoreItem: ({ vault, item }) =>
          say(here && !isDirty(m)
            ? refresh(next.evolve({ ...noItem, name: item, open: true })).run(LoadItem.make({ vault, name: item }))
            : refresh(next), `Restored ${item}`),
        ImportEnv: ({ item, entries }) =>
          say(reload(next.evolve({ ...noPanel, revealed: [] })), `Imported ${entries.length} ${entries.length === 1 ? "key" : "keys"} into ${item}`),
        Sync: () => {
          const at = Date.now()
          const step = next.evolve({ syncedAt: at, syncError: null, now: at }).run(LoadStatus.make({}))
          return m.vault === null ? step : step.run(LoadItems.make({ vault: m.vault }))
        },
        Lock: () =>
          next.evolve({
            ...noItem,
            ...noPanel,
            items: null,
            toast: null,
            status: (s) => (s === null ? null : { ...s, locked: true })
          }).run(HtmlCommand.focus(PassInput, silent)),
        Unlock: () => next.evolve({ passphrase: blank, unlockError: null, items: null, itemsError: null }).run(LoadStatus.make({}))
      })
    },
    Rejected: ($, { action, code, why }) => {
      const next = $.evolve({ busy: (b) => b.filter((k) => k !== busyKey(action)) })
      if (action._tag === "Unlock") {
        return next.evolve({ passphrase: blank, unlockError: why }).run(HtmlCommand.focus(PassInput, silent))
      }
      if (action._tag === "Sync") {
        return say(next.evolve({ syncError: why }).run(LoadStatus.make({})), why, true)
      }
      return say(
        next.run(LoadStatus.make({})),
        action._tag === "SaveProvenance" && (code === 404 || code === 405)
          ? "This server can't save provenance yet. Your edits are still here."
          : why,
        true
      )
    },
    ExpiredToast: ($, { id }) => ($.model.toast?.id === id ? $.evolve({ toast: null }) : $.model),
    DismissedToast: ($) => $.evolve({ toast: null }),
    PressedSearch: ($) => $.evolve({ open: false }).run(HtmlCommand.select(SearchInput, silent)),
    PressedSave: ($) => ($.model.edit !== null ? submitEdit($) : submitProvenance($)),
    PressedLock: ($) => lock($),
    PressedMove: ($, { by }) => {
      const m = $.model
      const step = (names: ReadonlyArray<string>, from: string | null) =>
        names[Math.max(0, Math.min(names.length - 1, from === null ? 0 : names.indexOf(from) + by))]
      if (m.focused !== null) {
        const to = step((m.item?.fields ?? []).map((f) => f.name), m.focused)
        return to === undefined ? m : $.run(HtmlCommand.focus(ValueButton.at(to), silent))
      }
      const to = step(shownItems(m).map((i) => i.name), m.name)
      if (to === undefined || to === m.name) return m
      return isDirty(m) ? unsaved($) : openItem($, to, m.open).run(HtmlCommand.focus(ItemButton.at(to), silent))
    },
    PressedEscape: ($) => ($.model.confirming !== null ? $.evolve({ confirming: null }) : $.evolve(noPanel))
  },
  subscriptions: ({ model }) => [
    Subscription.make(
      "vaults/tick",
      Stream.tick(STATUS_MS).pipe(Stream.drop(1), Stream.map(() => Message.Ticked({ now: Date.now() })))
    ),
    HtmlSubscription.onWindow("blur", Message.LeftTab()),
    HtmlSubscription.onWindow("focus", Message.ReturnedToTab()),
    HtmlSubscription.onVisibility((visible) => (visible ? Message.ReturnedToTab() : Message.LeftTab())),
    ...(model.phase !== "ready" ? [] : [HtmlSubscription.onDocument("keydown", (e) => {
      if (e.defaultPrevented || e.composing) return undefined
      if ((e.meta || e.ctrl) && !e.alt && !e.shift) {
        const key = e.key.toLowerCase()
        if (key === "k") return Message.PressedSearch()
        if (key === "s") return Message.PressedSave()
        if (key === "l") return Message.PressedLock()
        if (key === "c" && !e.editable && model.focused !== null && (window.getSelection()?.isCollapsed ?? true)) {
          return Message.ClickedCopy({
            text: Redacted.make(refOf(model.vault ?? "", model.name ?? "", model.focused)),
            label: `${model.focused} reference`
          })
        }
        return undefined
      }
      if (e.key === "Escape" && (model.confirming !== null || model.panel !== "none")) return Message.PressedEscape()
      if (e.editable || e.meta || e.ctrl || e.alt || e.shift || model.panel !== "none") return undefined
      return e.key === "ArrowDown"
        ? Message.PressedMove({ by: 1 })
        : e.key === "ArrowUp" ? Message.PressedMove({ by: -1 }) : undefined
    }, { preventDefault: true })])
  ],
  view: (h, model) => View(h, model)
})

// ── View ───────────────────────────────────────────────────────────────────

const Icon = (h: H, d: string, size: number, box = 24, width = 2) =>
  h.svg.class("glyph").attrs({
    viewBox: `0 0 ${box} ${box}`,
    width: `${size}`,
    height: `${size}`,
    fill: "none",
    stroke: "currentColor",
    "stroke-width": `${width}`,
    "stroke-linecap": "round",
    "stroke-linejoin": "round",
    "aria-hidden": "true"
  }).children(h.path.attr("d", d))

const SEARCH = "M10.5 18a7.5 7.5 0 1 0 0-15 7.5 7.5 0 0 0 0 15ZM16 16l5 5"
const COPY = "M9 9h11v11H9zM15 9V4H4v11h5"
const CROSS = "M1 1l6 6M7 1L1 7"

const button = (h: H, label: string, message: Message, ...classes: ReadonlyArray<string>) =>
  h.button.class(...classes).attr("type", "button").on("click", message).children(label)

const ago = (from: number, now: number) => {
  const s = Math.max(0, Math.round((now - from) / 1000))
  return s < 5 ? "just now" : s < 60 ? `${s}s ago` : s < 3600 ? `${Math.floor(s / 60)}m ago` : `${Math.floor(s / 3600)}h ago`
}

const keys = (n: number) => `${n} ${n === 1 ? "key" : "keys"}`

const TopBar = (h: H, m: Model) => {
  const { status } = m
  const ready = m.phase === "ready" && status !== null
  const unlocked = ready && !status.locked
  const vault = status?.vaults.find((v) => v.name === m.vault)
  const peers = vault?.peers ?? 0
  const syncing = isBusy(m, "Sync")
  const sync = status?.sync ?? null
  const syncErr = m.syncError ?? sync?.lastError ?? null
  const hasError = !syncing && syncErr !== null
  const hasDrift = !syncing && !hasError && sync?.hasDrift === true
  const isUpToDate = !syncing && !hasError && !hasDrift && sync?.state === "up_to_date"
  const peerText = `${peers} ${peers === 1 ? "peer" : "peers"}`
  const syncLabel = syncing
    ? `${peerText} · Syncing`
    : hasError
    ? syncErr
    : hasDrift
    ? `${peerText} · ${sync?.summary || "Out of sync"}`
    : isUpToDate
    ? `${peerText} · Up to date${m.syncedAt === null ? "" : ` · ${ago(m.syncedAt, m.now)}`}`
    : `${peerText}${m.syncedAt === null ? "" : ` · Synced ${ago(m.syncedAt, m.now)}`}`
  const syncTitle = syncing
    ? "Syncing with peers..."
    : hasError
    ? `Sync failed: ${syncErr}`
    : hasDrift
    ? `Pending drift: ${sync?.summary || "out of sync"}`
    : isUpToDate
    ? m.syncedAt === null
      ? "All peers are up to date"
      : `All peers are up to date (last synced ${ago(m.syncedAt, m.now)})`
    : "Sync with peers"
  const syncButtonLabel = syncing ? "Syncing" : hasError ? "Retry" : isUpToDate ? "Up to date" : "Sync"
  const dotClass = hasError ? "dot-down" : hasDrift || peers === 0 ? "dot-stale" : "dot-ok"
  return h.header.class("v-top").children(
    h.div.class("v-brand").children(
      ViewSwitch(h, "vaults", () => Message.ClickedFleet()),
      unlocked
        ? h.label.class("v-search").children(
          Icon(h, SEARCH, 14),
          h.input.ref(SearchInput).attrs({ type: "search", placeholder: "Search", "aria-label": "Search items", autocomplete: "off", spellcheck: "false" })
            .value(m.query)
            .on("input", ({ value }) => Message.UpdatedQuery({ query: value }))
            .on("keydown", ({ key }) => (key === "Escape" ? Message.UpdatedQuery({ query: "" }) : undefined)),
          h.kbd.children("⌘K")
        )
        : null
    ),
    ready
      ? h.div.class("v-controls").children(
        h.div.class("filter").attrs({ role: "group", "aria-label": "Vault" }).children(
          ...status.vaults.map((v) =>
            h.button.key(v.name).class("filter-item", "v-vault", v.name === m.vault && "is-active")
              .attrs({ type: "button", "aria-pressed": `${v.name === m.vault}` })
              .disabled(status.locked)
              .on("click", Message.PickedVault({ vault: v.name }))
              .children(VaultIcon(h, v.name, 13), v.name, status.locked ? null : h.span.class("v-count").children(`${v.itemCount}`))
          )
        ),
        unlocked
          ? h.div.class("v-actions").children(
            h.div.class("v-sync", hasError && "is-error", hasDrift && "is-drift").attr("title", syncTitle).children(
              h.span.class("dot", dotClass).attr("aria-hidden", "true"),
              h.p.attr("role", "status").children(syncLabel),
              h.button.class("v-strong").attrs({ type: "button", title: syncTitle })
                .disabled(syncing || isUpToDate)
                .on("click", Message.ClickedSync())
                .children(syncButtonLabel)
            ),
            h.div.class("v-lock").children(h.p.children("Unlocked"), button(h, "Lock", Message.ClickedLock(), "v-strong")),
            h.div.class("v-create").children(
              h.button.class("v-btn").attr("type", "button").disabled(m.item === null)
                .on("click", Message.ToggledPanel({ panel: "import" })).children("Import .env"),
              button(h, "+ New item", Message.ToggledPanel({ panel: "new" }), "v-btn", "is-primary")
            )
          )
          : null
      )
      : null
  )
}

const Notice = (h: H, title: string, body: string, retry: boolean) =>
  h.div.class("v-notice").attr("role", "status").children(
    h.h2.children(title),
    h.p.children(body),
    retry ? button(h, "Try again", Message.ClickedRetry(), "v-btn") : null
  )

const Unlock = (h: H, m: Model) => {
  const busy = isBusy(m, "Unlock")
  return h.main.class("v-locked").children(
    h.form.class("v-unlock").on("submit", Message.SubmittedPassphrase()).children(
      h.label.attr("for", "v-passphrase").children("Vaults are locked"),
      h.input.ref(PassInput).class("v-input").attrs({
        id: "v-passphrase",
        type: "password",
        placeholder: "Passphrase",
        autocomplete: "current-password",
        "aria-invalid": m.unlockError === null ? "false" : "true"
      }).value(Redacted.value(m.passphrase)).disabled(busy)
        .on("input", ({ value }) => Message.UpdatedPassphrase({ value: Redacted.make(value) })),
      h.button.class("v-btn", "is-primary").attr("type", "submit").disabled(busy || isEmpty(m.passphrase))
        .children(busy ? "Unlocking" : "Unlock"),
      m.unlockError === null ? null : h.p.class("v-error").attr("role", "alert").children(m.unlockError)
    )
  )
}

const Sidebar = (h: H, m: Model) => {
  const counts = new Map<string, number>()
  for (const i of m.items ?? []) for (const t of i.tags) if (!t.startsWith("managed/")) counts.set(t, (counts.get(t) ?? 0) + 1)
  const tags = [...counts].sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0])).map(([t]) => t)
  const rows = shownItems(m)
  return h.nav.class("v-side").attr("aria-label", "Items").children(
    tags.length === 0 ? null : h.div.class("v-tags").attrs({ role: "group", "aria-label": "Filter by tag" }).children(
      ...[null, ...tags].map((tag) =>
        h.button.key(tag ?? "all").class("v-tag", tag === m.tag && "is-active")
          .attrs({ type: "button", "aria-pressed": `${tag === m.tag}` })
          .on("click", Message.PickedTag({ tag })).children(tag === null ? "All" : `#${tag}`)
      )
    ),
    m.itemsError !== null
      ? Notice(h, "Couldn't load this vault", m.itemsError, true)
      : m.items === null
      ? h.p.class("v-empty").attr("role", "status").children("Loading items")
      : rows.length === 0
      ? h.p.class("v-empty").children(m.items.length === 0 ? "This vault is empty. Add the first item." : "No items match.")
      : h.ul.children(...rows.map((i) => {
        const cut = i.name.indexOf("__") + 2
        const active = i.name === m.name
        const tag = i.tags.find((t) => !t.startsWith("managed/")) ?? i.project
        const file = i.targetFile.split("/").pop() ?? ""
        return h.li.key(i.name).children(
          h.button.ref(ItemButton.at(i.name)).class("v-item", active && "is-active")
            .attrs({ type: "button", ...(active ? { "aria-current": "true" } : {}) })
            .on("click", Message.PickedItem({ name: i.name }))
            .children(
              h.span.class("v-item-text").children(
                h.span.class("v-item-name", "truncate").children(cut > 1 ? h.span.children(i.name.slice(0, cut)) : null, i.name.slice(cut > 1 ? cut : 0)),
                h.span.class("v-item-meta", "truncate").children([tag === "" ? "" : `#${tag}`, file].filter((x) => x !== "").join(" · "))
              ),
              h.span.class("v-item-keys").children(keys(i.fieldCount))
            )
        )
      }))
  )
}

/** Return saves and Shift+Return breaks the line, so multi-line keys survive an edit. */
const valueKeys = (submit: Message, cancel: Message | undefined) => (e: { key: string; shift: boolean; composing: boolean }) =>
  e.composing ? undefined : e.key === "Enter" && !e.shift ? submit : e.key === "Escape" ? cancel : undefined

const lines = (s: Secret) => `${Math.min(8, Redacted.value(s).split("\n").length)}`

const FieldRow = (h: H, m: Model, f: Field) => {
  const edit = m.edit?.field === f.name ? m.edit : null
  const shown = m.revealed.find((r) => r.field === f.name)
  const ref = refOf(m.vault ?? "", m.name ?? "", f.name)
  const saving = edit !== null && isBusy(m, "EditField")
  const text = f.isSecret ? shown === undefined ? null : Redacted.value(shown.value) : f.value
  const action = (label: string, message: Message, ...classes: ReadonlyArray<string>) =>
    h.button.key(label).class("v-act", ...classes).attrs({ type: "button", "aria-label": `${label} ${f.name}` }).on("click", message).children(label)
  return h.div.key(f.name).class("v-row").attrs({ role: "group", "aria-label": f.name })
    .on("focusin", Message.FocusedField({ field: f.name }))
    .on("focusout", Message.FocusedField({ field: null }))
    .children(
      h.p.class("v-field", "truncate").attr("title", f.envKey).children(f.name),
      h.div.class("v-type").children(h.span.class("v-kind", !f.isSecret && "is-plain").children(f.isSecret ? "secret" : "plain")),
      edit !== null
        ? h.textarea.key("edit").ref(EditInput).class("v-value", "is-editing", f.isSecret && m.away && "is-away").attrs({
          rows: lines(edit.value),
          "aria-label": `New value for ${f.name}`,
          placeholder: f.isSecret ? "New value" : "",
          autocomplete: "off",
          spellcheck: "false"
        }).value(Redacted.value(edit.value)).disabled(saving)
          .on("input", ({ value }) => Message.UpdatedEdit({ value: Redacted.make(value) }))
          .on("keydown", valueKeys(Message.SubmittedEdit(), Message.CancelledEdit()), { preventDefault: true })
        : h.button.key("value").ref(ValueButton.at(f.name)).class("v-value", text === null && "is-masked")
          .attrs({ type: "button", title: "Edit", "aria-label": text === null ? `Edit ${f.name}, hidden` : `Edit ${f.name}` })
          .on("click", Message.ClickedEdit({ field: f.name }))
          .children(text === null ? "•".repeat(16) : text === "" ? h.span.class("tone-muted").children("Empty") : text),
      h.div.class("v-refcell").children(
        h.button.class("v-ref").attrs({ type: "button", title: ref, "aria-label": `Copy reference ${ref}` })
          .on("click", Message.ClickedCopy({ text: Redacted.make(ref), label: `${f.name} reference` }))
          .children("deadbolt://", Icon(h, COPY, 12))
      ),
      h.div.class("v-acts").children(
        ...(edit !== null
          ? [
            action("Cancel", Message.CancelledEdit(), "is-quiet"),
            h.button.key("save").class("v-btn", "is-primary").attr("type", "button")
              .disabled(saving || (f.isSecret && isEmpty(edit.value))).on("click", Message.SubmittedEdit()).children(saving ? "Saving" : "Save")
          ]
          : m.confirming === f.name
          ? [
            action("Keep", Message.CancelledDelete(), "is-quiet"),
            h.button.key("confirm").class("v-act", "is-danger").attrs({ type: "button", "aria-label": `Delete ${f.name} for good` })
              .disabled(isBusy(m, `DeleteField:${f.name}`))
              .on("click", Message.ConfirmedDelete({ field: f.name })).children("Delete for good")
          ]
          : [
            f.isSecret
              ? shown === undefined
                ? action("Reveal", Message.ClickedReveal({ field: f.name }))
                : action("Hide", Message.ClickedHide({ field: f.name }))
              : null,
            action("Copy", f.isSecret
              ? Message.ClickedCopySecret({ field: f.name })
              : Message.ClickedCopy({ text: Redacted.make(f.value), label: f.name })),
            action("Delete", Message.ClickedDeleteField({ field: f.name }))
          ])
      )
    )
}

const Switch = (h: H, on: boolean, label: string, message: Message) =>
  h.button.class("v-switch").attrs({ type: "button", role: "switch", "aria-checked": `${on}`, "aria-label": label }).on("click", message)
    .children(h.span.class("v-track").attr("aria-hidden", "true"), "Secret")

const AddRow = (h: H, m: Model) => {
  const busy = isBusy(m, "AddField")
  return h.form.class("v-add").on("submit", Message.SubmittedAdd()).children(
    h.input.ref(AddInput).class("v-input", "is-mono").attrs({ placeholder: "field_name", "aria-label": "New field name", autocomplete: "off", autocapitalize: "off", spellcheck: "false" })
      .value(m.add.name).disabled(busy)
      .on("input", ({ value }) => Message.UpdatedAddName({ name: value })),
    Switch(h, m.add.isSecret, "Store as a secret", Message.ToggledAddSecret()),
    h.textarea.class("v-input", m.add.isSecret && m.away && "is-away", !isEmpty(m.add.value) && "is-mono").attrs({
      rows: lines(m.add.value),
      placeholder: "Value, or paste KEY=value",
      "aria-label": "New field value",
      autocomplete: "off",
      spellcheck: "false"
    }).value(Redacted.value(m.add.value)).disabled(busy)
      .on("input", ({ value }) => Message.UpdatedAddValue({ value: Redacted.make(value) }))
      .on("paste", ({ text }) => (m.add.name === "" && looksLikeEnv(text) ? Message.PastedEnv({ text: Redacted.make(text) }) : undefined), { preventDefault: true })
      .on("keydown", valueKeys(Message.SubmittedAdd(), undefined), { preventDefault: true }),
    h.button.class("v-btn", "v-add-btn").attr("type", "submit").disabled(busy || m.add.name.trim() === "" || isEmpty(m.add.value))
      .children(busy ? "Adding" : "+ Add field")
  )
}

const ProvenanceForm = (h: H, m: Model, item: Item) => {
  const p = m.provenance ?? item.provenance
  const busy = isBusy(m, "SaveProvenance")
  const row = (id: string, label: string, control: ReturnType<typeof area> | ReturnType<typeof h.div.class>) =>
    h.div.key(id).class("v-prov-row").children(h.label.attr("for", `v-${id}`).children(label), control)
  const area = (id: string, value: string, placeholder: string, message: (value: string) => Message) =>
    h.textarea.class("v-area").attrs({ id: `v-${id}`, rows: "1", placeholder }).value(value).disabled(busy)
      .on("input", ({ value }) => message(value))
  return h.section.class("v-prov").attr("aria-label", "Provenance").children(
    h.div.class("v-prov-head").children(
      h.h3.class("section-title").children("Provenance"),
      m.provenance === null && m.path === "" ? null : h.div.class("v-acts").children(
        button(h, "Cancel", Message.CancelledProvenance(), "v-act", "is-quiet"),
        h.button.class("v-btn", "is-primary").attr("type", "button").disabled(busy)
          .on("click", Message.SubmittedProvenance()).children(busy ? "Saving" : "Save")
      )
    ),
    row("description", "Description", area("description", p.description, "What this item is for", (value) => Message.UpdatedDescription({ value }))),
    row("path", "Used in", h.div.class("v-paths").children(
      ...p.usedIn.map((path) =>
        h.span.key(path).class("v-path").children(
          path,
          h.button.attrs({ type: "button", "aria-label": `Remove ${path}` }).disabled(busy)
            .on("click", Message.RemovedPath({ path })).children(Icon(h, CROSS, 8, 8, 1.25))
        )
      ),
      h.input.key("add").attrs({ id: "v-path", placeholder: "Add path", autocomplete: "off", spellcheck: "false" }).value(m.path).disabled(busy)
        .on("input", ({ value }) => Message.UpdatedPath({ value }))
        .on("keydown", ({ key, composing }) => (key === "Enter" && !composing ? Message.AddedPath() : undefined), { preventDefault: true })
    )),
    row("obtain", "How to obtain", area("obtain", p.howToObtain, "Where to get or rotate these values", (value) => Message.UpdatedHowTo({ value })))
  )
}

const NewItem = (h: H, m: Model) => {
  const { draft } = m
  const busy = isBusy(m, "CreateItem")
  return h.form.key("new").class("v-panel").on("submit", Message.SubmittedDraft()).children(
    h.div.class("v-prov-head").children(h.h2.class("section-title").children(`New item in ${m.vault ?? ""}`)),
    h.div.class("v-panel-grid").children(
      h.label.children("Name", h.input.ref(NameInput).class("v-input", "is-mono").attrs({ placeholder: "project__sub", autocomplete: "off", autocapitalize: "off", spellcheck: "false" })
        .value(draft.name).on("input", ({ value }) => Message.UpdatedDraft({ ...draft, name: value }))),
      h.label.children("Tags", h.input.class("v-input").attrs({ placeholder: "acme-app, infra", autocomplete: "off", autocapitalize: "off", spellcheck: "false" })
        .value(draft.tags).on("input", ({ value }) => Message.UpdatedDraft({ ...draft, tags: value }))),
      h.label.children("Type", h.select.class("v-input").value(draft.type)
        .on("change", ({ value }) => Message.UpdatedDraft({ ...draft, type: value }))
        .children(...ITEM_TYPES.map((t) => h.option.key(t).attr("value", t).children(t))))
    ),
    h.div.class("v-panel-foot").children(
      h.p.children("Add its fields once it exists."),
      button(h, "Cancel", Message.ToggledPanel({ panel: "none" }), "v-act", "is-quiet"),
      h.button.class("v-btn", "is-primary").attr("type", "submit").disabled(busy || draft.name.trim() === "").children(busy ? "Creating" : "Create item")
    )
  )
}

const ImportEnv = (h: H, m: Model) => {
  const entries = envEntries(m)
  const busy = isBusy(m, "ImportEnv")
  const replaced = entries.filter((e) => e.replaces).length
  return h.form.key("import").class("v-panel").on("submit", Message.SubmittedImport()).children(
    h.div.class("v-prov-head").children(
      h.h2.class("section-title").children(`Import .env into ${m.name ?? ""}`),
      h.label.class("v-file").children(
        "Choose file",
        h.input.attrs({ type: "file" }).value("").on("change", ({ files }) =>
          files[0] === undefined ? undefined : Message.ChoseEnvFile({ file: files[0] }))
      )
    ),
    h.textarea.ref(EnvInput).class("v-area", "v-env", m.away && "is-away").attrs({
      "aria-label": ".env contents",
      placeholder: "Paste KEY=value lines",
      autocomplete: "off",
      spellcheck: "false"
    }).value(Redacted.value(m.envText)).disabled(busy)
      .on("input", ({ value }) => Message.UpdatedEnvText({ text: Redacted.make(value) })),
    entries.length === 0 ? null : h.ul.class("v-entries").children(
      ...entries.map((e) =>
        h.li.key(e.key).children(
          h.span.class("v-field", "truncate").children(e.field),
          h.span.class("small").children(e.replaces ? "Replaces current value" : "New"),
          e.replaces
            ? h.span.class("small").children(e.isSecret ? "Secret" : "Plain")
            : Switch(h, e.isSecret, `Store ${e.field} as a secret`, Message.ToggledEnvPlain({ key: e.key }))
        )
      )
    ),
    h.div.class("v-panel-foot").children(
      h.p.children(
        entries.length === 0 ? "Keys become lowercase field names." : `${keys(entries.length)}${replaced === 0 ? "" : `, ${replaced} replacing current values`}`
      ),
      button(h, "Cancel", Message.ToggledPanel({ panel: "none" }), "v-act", "is-quiet"),
      h.button.class("v-btn", "is-primary").attr("type", "submit").disabled(busy || entries.length === 0 || m.item === null)
        .children(busy ? "Importing" : entries.length === 0 ? "Import" : `Import ${keys(entries.length)}`)
    )
  )
}

const ItemView = (h: H, m: Model) => {
  const { item } = m
  if (m.itemError !== null) return Notice(h, "Couldn't load this item", m.itemError, true)
  if (item === null) return m.name === null ? null : h.p.class("v-empty").attr("role", "status").children("Loading fields")
  const refs = item.fields.map((f) => `${f.envKey}=${refOf(item.vault, item.name, f.name)}`).join("\n")
  return h.div.key(`${item.vault}/${item.name}`).children(
    h.div.class("v-head").children(
      h.div.class("v-title").children(
        h.h2.children(item.name),
        item.tags.length === 0 ? null : h.div.class("v-chips").children(...item.tags.map((t) => h.span.key(t).class("v-chip").children(`#${t}`)))
      ),
      h.div.class("v-head-acts").children(
        h.button.class("v-btn").attr("type", "button").disabled(item.fields.length === 0)
          .on("click", Message.ClickedCopy({ text: Redacted.make(refs), label: `${keys(item.fields.length)} as .env refs` })).children("Copy .env refs"),
        h.button.class("v-btn", "is-danger").attr("type", "button").disabled(isBusy(m, "DeleteItem"))
          .on("click", Message.ClickedDeleteItem()).children("Delete")
      )
    ),
    h.section.class("v-fields").attr("aria-label", "Fields").children(
      h.div.class("v-cols").attr("aria-hidden", "true").children(...["Field", "Type", "Value", "Reference", ""].map((c) => h.p.children(c))),
      ...item.fields.map((f) => FieldRow(h, m, f)),
      AddRow(h, m)
    ),
    ProvenanceForm(h, m, item)
  )
}

const hints = [["↑↓", "Move"], ["↵", "Edit"], ["⌘C", "Copy ref"], ["⌘S", "Save"], ["⌘L", "Lock"]] as const

const View = (h: H, m: Model) => {
  const { toast } = m
  return h.div.class("vaults", m.open && "is-open").children(
    TopBar(h, m),
    m.phase === "loading"
      ? h.main.class("v-locked").children(h.p.class("v-empty").attr("role", "status").children("Loading vaults"))
      : m.phase === "missing"
      ? h.main.class("v-locked").children(Notice(h, "Vaults aren't available here", "This fleet server has no Deadbolt routes. Start the current fleet binary, then try again.", true))
      : m.phase === "unreachable"
      ? h.main.class("v-locked").children(Notice(h, "Can't reach the fleet server", "Check that it's running, then try again.", true))
      : m.status?.locked === true
      ? Unlock(h, m)
      : m.vault === null
      ? h.main.class("v-locked").children(Notice(h, "No vaults on this device", "Create or join one with the deadbolt CLI, then try again.", true))
      : h.div.class("v-body").children(
        Sidebar(h, m),
        h.main.class("v-editor").children(
          button(h, "All items", Message.ClickedBack(), "v-back"),
          m.panel === "new" ? NewItem(h, m) : m.panel === "import" ? ImportEnv(h, m) : null,
          ItemView(h, m)
        )
      ),
    m.phase === "ready" && m.status?.locked === false
      ? h.footer.class("v-foot").children(
        h.p.class("truncate").children(m.item?.lastActivity || "No recent activity"),
        h.div.class("v-hints").children(...hints.map(([key, label]) => h.p.key(key).children(h.kbd.children(key), ` ${label}`)))
      )
      : null,
    h.div.class("v-toasts").attr("role", "status").children(
      toast === null ? null : h.div.key(`${toast.id}`).class("v-toast", toast.bad && "is-bad").children(
        h.p.children(toast.text),
        toast.undo === null ? null : button(h, "Undo", Message.ClickedUndo(toast.undo)),
        h.button.attrs({ type: "button", "aria-label": "Dismiss" }).on("click", Message.DismissedToast()).children(Icon(h, CROSS, 8, 8, 1.25))
      )
    )
  )
}
