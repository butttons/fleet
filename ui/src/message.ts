import { Schema } from "effect"
import { UiSchema } from "effect/ui"
import { FleetSnapshot } from "./domain.ts"

export const Tab = Schema.Literals(["overview", "hosts", "harnesses", "projects"])
export type Tab = typeof Tab.Type

export const Page = Schema.Literals(["fleet", "vaults"])
export type Page = typeof Page.Type

export const Theme = Schema.Literals(["light", "dark"])
export type Theme = typeof Theme.Type

export const ProjectPRSchema = Schema.Struct({
  number: Schema.Number,
  title: Schema.String,
  url: Schema.String,
  headRefName: Schema.String,
  isDraft: Schema.Boolean
})

export const Message = UiSchema.TaggedEnum({
  ReceivedSnapshot: { snapshot: Schema.NullOr(FleetSnapshot) },
  ClickedRefresh: {},
  FinishedRefresh: { snapshot: Schema.NullOr(FleetSnapshot) },
  PickedGroup: { group: Schema.String },
  PickedPage: { page: Page },
  PickedTab: { tab: Tab },
  ToggledTheme: {},
  ChangedCompact: { compact: Schema.Boolean },
  PickedProject: { id: Schema.String },
  ClosedProject: {},
  LoadedProjectPRs: {
    id: Schema.String,
    prs: Schema.Array(ProjectPRSchema),
    error: Schema.NullOr(Schema.String)
  }
})
export type Message = typeof Message.Type
