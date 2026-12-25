/** The `GET /api/snapshot` contract served by `fleet ui`. */
import { Schema } from "effect"

export interface PaseoProfileAdapter {
  id?: string
  icon?: string
  color?: string
}

export interface Profile {
  name: string
  provider: string
  model: string
  mode?: string
  thinking?: string
  systemPrompt?: string
  options?: Record<string, unknown>
  notes: string
  paseo?: PaseoProfileAdapter
}

export interface Account {
  service: string
  identity: string
  plan?: string
  host?: string
}

export interface HostPaseo {
  serverId?: string
  peers?: string[]
}

export interface Host {
  ssh: string | null
  role: string
  icon?: string
  compute?: string
  specs?: { cpu?: number | string; ram?: string }
  workDir: string
  harnesses: string[]
  profiles: string[]
  paseo?: HostPaseo
  accounts: Record<string, string | null>
}

export interface Project {
  repo: string | null
  group: string
  extraHosts?: string[]
  role: string
  visibility: string
  hostPaths?: Record<string, string>
  instances?: Record<string, unknown>
}

export interface ToolFileManifest {
  target: string
  format: string
  mode?: string
  source?: string
  hosts?: "all" | string[]
}

export interface ToolManifest {
  description?: string
  hosts: "all" | string[]
  files: ToolFileManifest[]
}

export interface HookProjection {
  id: string
  harness: string
  name?: string
  event: string
  matcher?: string
  command: string
  commandLabel: string
  target: string
}

export interface HostHookStatus {
  target: string
  status: string
  detail?: string
  commands?: Record<string, string>
}

export interface HostStatus {
  error?: string
  os?: string
  sleeping?: boolean
  last_seen?: string
  lastSeen?: string
  compute?: string
  agents_rev?: string
  paseo_kit_rev?: string
  pi_kit_rev?: string
  shell?: { default?: string; version?: string; theme?: string; plugins?: string[] }
  versions?: Record<string, string | null>
  auth?: Record<string, string>
  services?: Record<string, string>
  mcp?: {
    servers: Record<string, {
      transport: "stdio" | "http" | string
      binOk: boolean
      harnesses: Record<string, string>
    }>
  }
  hooks?: Record<string, HostHookStatus>
  tools?: Record<string, { status: string; detail?: string }>
  drift?: string[]
}

export interface UsageWindow {
  label: string
  remainingPct: number | null
  resetsAt?: string | null
}

export interface UsageProvider {
  id: string
  label: string
  account?: string | null
  plan?: string | null
  status: string
  windows?: UsageWindow[]
}

export interface HostUsage {
  error?: string
  providers?: UsageProvider[]
}

export type ProjectState = "ok" | "MISS" | "ERR" | "-"

export interface ProjectGitMeta {
  sha: string
  branch?: string
  subject?: string
  ts?: number
  dirty?: boolean
}

export interface ProjectPR {
  number: number
  title: string
  url: string
  headRefName: string
  isDraft: boolean
}

export interface FleetSnapshot {
  /** `null` until the server finishes its first probe. */
  generatedAt: string | null
  rev: string
  manifest: {
    shell?: { default: string; framework: string; theme: string; plugins: string[]; autoUpdate?: boolean }
    tools?: Record<string, ToolManifest>
    versions: {
      ades?: Record<string, string>
      harnesses?: Record<string, string>
      tools?: Record<string, string>
      toolchains?: Record<string, string>
      toolsByOs?: Record<string, Record<string, string>>
      versionArgs?: Record<string, ReadonlyArray<string>>
    }
    harness: Record<string, any>
    profiles: Record<string, Profile>
    accounts: Record<string, Account>
    hosts: Record<string, Host>
    projectGroups: Record<string, string[]>
    projects: Record<string, Project>
  }
  status: Record<string, HostStatus>
  usage: Record<string, HostUsage>
  hooks?: ReadonlyArray<HookProjection>
  projects: Record<string, Record<string, ProjectState>>
  projectMeta?: Record<string, Record<string, ProjectGitMeta>>
  doctor: string[]
  customIcons?: ReadonlyArray<string>
}

const isRecord = (u: unknown): u is Record<string, unknown> => typeof u === "object" && u !== null && !Array.isArray(u)

/** Checks the sections the views index into, so a wrong endpoint reads as a failure instead of a crash. */
export const isFleetSnapshot = (u: unknown): u is FleetSnapshot =>
  isRecord(u) &&
  (u.generatedAt === null || typeof u.generatedAt === "string") &&
  typeof u.rev === "string" &&
  isRecord(u.manifest) &&
  isRecord(u.manifest.versions) &&
  ["harness", "profiles", "accounts", "hosts", "projectGroups", "projects"].every((k) =>
    isRecord((u.manifest as Record<string, unknown>)[k])
  ) &&
  isRecord(u.status) && isRecord(u.usage) && isRecord(u.projects) && Array.isArray(u.doctor)

export const FleetSnapshot = Schema.declare<FleetSnapshot>(isFleetSnapshot)
