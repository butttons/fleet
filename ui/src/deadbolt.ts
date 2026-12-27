/** The `/api/deadbolt/*` contract: decoding, requests and `.env` parsing. Secret values travel as `Redacted`. */
import { Redacted, Schema } from "effect"
import { UiSchema } from "effect/ui"

export const Secret = Schema.Redacted(Schema.String)
export type Secret = typeof Secret.Type
export const blank: Secret = Redacted.make("")

export const VaultInfo = Schema.Struct({
  name: Schema.String,
  peers: Schema.Number,
  itemCount: Schema.Number,
  isDefault: Schema.Boolean
})
export const SyncPeer = Schema.Struct({
  name: Schema.String,
  id: Schema.String,
  ok: Schema.Boolean,
  status: Schema.String,
  error: Schema.NullOr(Schema.String)
})
export const SyncState = Schema.Struct({
  state: Schema.Literals(["up_to_date", "drift", "error", "unknown"]),
  hasDrift: Schema.Boolean,
  summary: Schema.String,
  lastSyncedAt: Schema.NullOr(Schema.String),
  lastError: Schema.NullOr(Schema.String),
  peersTotal: Schema.Number,
  peersOnline: Schema.Number,
  parkedCount: Schema.Number,
  sealedCount: Schema.Number,
  vaultErrors: Schema.Array(Schema.String),
  peers: Schema.Array(SyncPeer)
})
export type SyncState = typeof SyncState.Type
export const Status = Schema.Struct({
  locked: Schema.Boolean,
  version: Schema.String,
  vaults: Schema.Array(VaultInfo),
  sync: Schema.NullOr(SyncState)
})
export type Status = typeof Status.Type

export const ItemRow = Schema.Struct({
  name: Schema.String,
  tags: Schema.Array(Schema.String),
  fieldCount: Schema.Number,
  project: Schema.String,
  targetFile: Schema.String
})
export type ItemRow = typeof ItemRow.Type

export const Field = Schema.Struct({
  name: Schema.String,
  envKey: Schema.String,
  isSecret: Schema.Boolean,
  /** Only plain fields carry a value; a secret's stays on the server until it is revealed. */
  value: Schema.String
})
export type Field = typeof Field.Type

export const Provenance = Schema.Struct({
  description: Schema.String,
  usedIn: Schema.Array(Schema.String),
  howToObtain: Schema.String
})
export type Provenance = typeof Provenance.Type

export const Item = Schema.Struct({
  vault: Schema.String,
  name: Schema.String,
  type: Schema.String,
  tags: Schema.Array(Schema.String),
  fields: Schema.Array(Field),
  provenance: Provenance,
  lastActivity: Schema.String
})
export type Item = typeof Item.Type

export const Entry = Schema.Struct({ field: Schema.String, value: Secret, isSecret: Schema.Boolean })

/** Every write, as data. */
export const Action = UiSchema.TaggedEnum({
  EditField: { vault: Schema.String, item: Schema.String, field: Schema.String, value: Secret, isSecret: Schema.Boolean },
  AddField: { vault: Schema.String, item: Schema.String, field: Schema.String, value: Secret, isSecret: Schema.Boolean },
  DeleteField: { vault: Schema.String, item: Schema.String, field: Schema.String },
  SaveProvenance: { vault: Schema.String, item: Schema.String, provenance: Provenance },
  CreateItem: { vault: Schema.String, item: Schema.String, type: Schema.String, tags: Schema.Array(Schema.String) },
  DeleteItem: { vault: Schema.String, item: Schema.String },
  RestoreItem: { vault: Schema.String, item: Schema.String },
  ImportEnv: { vault: Schema.String, item: Schema.String, entries: Schema.Array(Entry) },
  Sync: {},
  Lock: {},
  Unlock: { passphrase: Secret }
})
export type Action = typeof Action.Type

export type Reply<A> = { readonly ok: true; readonly value: A } | { readonly ok: false; readonly status: number; readonly why: string }

type Json = Record<string, unknown>
const isRecord = (u: unknown): u is Json => typeof u === "object" && u !== null && !Array.isArray(u)
const str = (u: unknown): string => (typeof u === "string" ? u : "")
const list = (u: unknown): ReadonlyArray<unknown> => (Array.isArray(u) ? u : [])
const strings = (u: unknown): ReadonlyArray<string> =>
  typeof u === "string" ? (u === "" ? [] : [u]) : list(u).filter((x): x is string => typeof x === "string")
const count = (u: unknown): number => (typeof u === "number" ? u : Array.isArray(u) ? u.length : 0)
const tags = (u: unknown) => strings(u).map((tag) => tag.replace(/^#/, ""))

const call = async <A>(path: string, decode: (body: Json) => A | null, init?: RequestInit, timeout = 20_000): Promise<Reply<A>> => {
  try {
    const response = await fetch(`/api/deadbolt/${path}`, { cache: "no-store", signal: AbortSignal.timeout(timeout), ...init })
    const body: unknown = await response.json().catch(() => null)
    if (!response.ok) {
      const why = isRecord(body) ? str(body.error) || str(body.message) : ""
      return { ok: false, status: response.status, why: why || `The server answered ${response.status}.` }
    }
    // A server without these routes may answer with its index page.
    const value = isRecord(body) ? decode(body) : null
    return value === null ? { ok: false, status: 404, why: "The server sent an unexpected answer." } : { ok: true, value }
  } catch {
    return { ok: false, status: 0, why: "Can't reach the fleet server." }
  }
}

const query = (params: Record<string, string>) => new URLSearchParams(params).toString()
const json = (method: string, body: unknown): RequestInit => ({
  method,
  headers: { "content-type": "application/json" },
  body: JSON.stringify(body)
})

const decodeSyncState = (u: unknown): SyncState | null => {
  if (!isRecord(u)) return null
  const rawState = str(u.state)
  const state: SyncState["state"] =
    rawState === "up_to_date" || rawState === "drift" || rawState === "error" ? rawState : "unknown"
  const lastSyncedAt = typeof u.lastSyncedAt === "string" && u.lastSyncedAt !== "" ? u.lastSyncedAt : null
  const lastError = typeof u.lastError === "string" && u.lastError !== "" ? u.lastError : null
  return {
    state,
    hasDrift: u.hasDrift === true,
    summary: str(u.summary),
    lastSyncedAt,
    lastError,
    peersTotal: count(u.peersTotal),
    peersOnline: count(u.peersOnline),
    parkedCount: count(u.parkedCount),
    sealedCount: count(u.sealedCount),
    vaultErrors: strings(u.vaultErrors),
    peers: list(u.peers).filter(isRecord).map((p) => ({
      name: str(p.name),
      id: str(p.id),
      ok: p.ok === true,
      status: str(p.status),
      error: typeof p.error === "string" && p.error !== "" ? p.error : null
    }))
  }
}

export const getStatus = () =>
  call("status", (b): Status | null =>
    Array.isArray(b.vaults)
      ? {
        locked: b.locked === true,
        version: str(b.version),
        vaults: b.vaults.filter(isRecord).map((v) => ({
          name: str(v.name),
          peers: count(v.peersConnected),
          itemCount: count(v.itemCount),
          isDefault: v.isDefault === true
        })),
        sync: decodeSyncState(b.sync)
      }
      : null)

export const getItems = (vault: string) =>
  call(`items?${query({ vault })}`, (b): ReadonlyArray<ItemRow> =>
    list(b.items).filter(isRecord).map((i) => ({
      name: str(i.name),
      tags: tags(i.tags),
      fieldCount: count(i.fieldCount),
      project: str(i.project),
      targetFile: str(i.targetFile)
    })))

export const getItem = (vault: string, name: string) =>
  call(`item?${query({ vault, name })}`, (b): Item => {
    const p = isRecord(b.provenance) ? b.provenance : {}
    return {
      vault,
      name,
      type: str(b.type),
      tags: tags(b.tags),
      fields: list(b.fields).filter(isRecord).map((f) => {
        const isSecret = f.isSecret !== false
        return { name: str(f.name), envKey: str(f.envKey) || str(f.name).toUpperCase(), isSecret, value: isSecret ? "" : str(f.value) }
      }),
      provenance: { description: str(p.description), usedIn: strings(p.usedIn), howToObtain: str(p.howToObtain) },
      lastActivity: str(b.lastActivity)
    }
  })

export const reveal = (vault: string, item: string, field: string) =>
  call("reveal", (b) => (typeof b.value === "string" ? Redacted.make(b.value) : null), json("POST", { vault, item, field }))

const done = () => true
const fieldBody = ({ vault, item, field, value, isSecret }: { vault: string; item: string; field: string; value: Secret; isSecret: boolean }) =>
  call("field", done, json("POST", { vault, item, field, value: Redacted.value(value), isSecret }))

export const send = (action: Action): Promise<Reply<boolean>> =>
  Action.match(action, {
    EditField: fieldBody,
    AddField: fieldBody,
    DeleteField: ({ vault, item, field }) => call("field", done, json("DELETE", { vault, item, field })),
    // Not in the first server contract: `POST item` could replace fields, so provenance never goes through it.
    SaveProvenance: ({ vault, item, provenance }) => call("provenance", done, json("POST", { vault, name: item, ...provenance })),
    CreateItem: ({ vault, item, type, tags }) => call("item", done, json("POST", { vault, name: item, type, tags, fields: [] })),
    DeleteItem: ({ vault, item }) => call("item", done, json("DELETE", { vault, name: item })),
    RestoreItem: ({ vault, item }) => call("restore", done, json("POST", { vault, name: item })),
    ImportEnv: ({ vault, item, entries }) =>
      call("import-env", done, json("POST", {
        vault,
        item,
        entries: entries.map((e) => ({ field: e.field, value: Redacted.value(e.value), isSecret: e.isSecret }))
      }), 60_000),
    Sync: () => call("sync", done, json("POST", {}), 60_000),
    Lock: () => call("lock", done, json("POST", {})),
    Unlock: ({ passphrase }) => call("unlock", done, json("POST", { passphrase: Redacted.value(passphrase) }), 60_000)
  })

const ENV_LINE = /^[ \t]*(?:export[ \t]+)?([A-Za-z_][\w.-]*)[ \t]*=[ \t]*("(?:\\[\s\S]|[^"\\])*"|'[^']*'|[^\r\n]*)/gm
const ESCAPES: Record<string, string> = { n: "\n", r: "\r", t: "\t" }

const unquote = (raw: string) =>
  raw.length > 1 && raw.startsWith("\"") && raw.endsWith("\"")
    ? raw.slice(1, -1).replace(/\\([nrt"\\$])/g, (_, c: string) => ESCAPES[c] ?? c)
    : raw.length > 1 && raw.startsWith("'") && raw.endsWith("'")
    ? raw.slice(1, -1)
    : raw.replace(/(^|\s+)#.*$/, "").trim()

/** Reads `.env` text, multi-line quoted values included. The last of a repeated key wins. */
export const parseEnv = (text: string): ReadonlyArray<{ readonly key: string; readonly value: string }> => [
  ...new Map([...text.matchAll(ENV_LINE)].map((m) => [m[1]!, unquote(m[2]!)])).entries()
].map(([key, value]) => ({ key, value }))

/** Whether pasted text is `KEY=value` lines, and not a value that happens to hold an equals sign. */
export const looksLikeEnv = (text: string) => /^\s*(?:export\s+)?[A-Z_][A-Z0-9_]*=[^=\s]/.test(text)

export const refOf = (vault: string, item: string, field: string) => `deadbolt://${vault}/${item}/${field}`
