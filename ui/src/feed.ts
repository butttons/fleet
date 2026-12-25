/**
 * The live snapshot source: a fetch on mount, a poll every 30s, and
 * `/api/events` pushes in between. If SSE is missing, polling carries on alone.
 */
import { Cause, Effect, Queue, Stream } from "effect"
import { type FleetSnapshot, isFleetSnapshot } from "./domain.ts"

const POLL_MS = 30_000
const TIMEOUT_MS = 15_000

/** A snapshot, or `null` when the server couldn't be read. */
export type FeedEvent = FleetSnapshot | null

const load = async (url: string): Promise<FeedEvent> => {
  try {
    const response = await fetch(url, { cache: "no-store", signal: AbortSignal.timeout(TIMEOUT_MS) })
    if (!response.ok) return null
    const body: unknown = await response.json()
    return isFleetSnapshot(body) ? body : null
  } catch {
    return null
  }
}

export const fetchSnapshot = Effect.promise(() => load("/api/snapshot"))

/** Returns the cached snapshot and asks the server to probe again; the new one arrives over SSE or the next poll. */
export const requestRefresh = Effect.promise(() => load("/api/snapshot?refresh=1"))

export const feed: Stream.Stream<FeedEvent> = Stream.callback<FeedEvent>((queue: Queue.Queue<FeedEvent, Cause.Done>) =>
  Effect.acquireRelease(
    Effect.sync(() => {
      let stopped = false
      const poll = () => {
        void load("/api/snapshot").then((event) => {
          if (stopped) return
          Queue.offerUnsafe(queue, event)
          // The first probe takes a few seconds; look again soon in case SSE is unavailable.
          if (event !== null && event.generatedAt === null) setTimeout(() => !stopped && poll(), 3_000)
        })
      }
      poll()
      const timer = setInterval(poll, POLL_MS)
      const source = new EventSource("/api/events")
      const onPush = (message: MessageEvent) => {
        try {
          const body: unknown = JSON.parse(String(message.data))
          if (isFleetSnapshot(body)) Queue.offerUnsafe(queue, body)
        } catch {
          // Ignore frames that aren't JSON.
        }
      }
      source.addEventListener("snapshot", onPush)
      source.addEventListener("message", onPush)
      return () => {
        stopped = true
        clearInterval(timer)
        source.close()
      }
    }),
    (stop) => Effect.sync(stop)
  )
)
