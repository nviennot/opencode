import { createEffect, createSignal, onCleanup } from "solid-js"
import type { OpenCodeClient, OpenCodeEvent } from "../promise"

// One key per server. An absent key can be seeded by an existing client; [] is a deliberate close-all.
const space = "opencode.session-tabs.v1"
const key = "open"

type Update = { revision: number; value: string }
type Edit = { before: string[]; after: string[]; sent?: string[] }

function decode(value: string) {
  try {
    const ids: unknown = JSON.parse(value)
    if (Array.isArray(ids) && ids.every((id) => typeof id === "string" && /^ses_[\w-]+$/.test(id)))
      return Array.from(new Set<string>(ids))
  } catch {
    // A malformed space value must never close the user's tabs.
  }
}

function same(a: string[], b: string[]) {
  return a.length === b.length && a.every((id, index) => id === b[index])
}

// On reconnect replay only local edits. Restoring the whole local cache would reopen tabs
// closed elsewhere, or replace the shared list with a single newly routed session.
function merge(remote: string[], before: string[], after: string[]) {
  if (same(remote, before)) return after
  const old = new Set(before)
  const kept = new Set(after)
  const ids = new Set(remote.filter((id) => !old.has(id) || kept.has(id)))
  const added = after.filter((id) => !old.has(id))
  // Keep the server's order unless the user moved a tab or inserted one in the middle.
  if (!same(after, [...before.filter((id) => kept.has(id)), ...added])) {
    return [
      ...after.filter((id) => !old.has(id) || ids.has(id)),
      ...remote.filter((id) => !old.has(id) && !kept.has(id)),
    ]
  }
  for (const id of added) ids.add(id)
  return Array.from(ids)
}

function replay(remote: string[], edit: Edit) {
  // A disconnected write may have committed. Replay subsequent edits separately
  // so closing a just-opened tab still wins if its acknowledgement was lost.
  if (edit.sent && edit.sent !== edit.after) {
    return merge(merge(remote, edit.before, edit.sent), edit.sent, edit.after)
  }
  return merge(remote, edit.before, edit.after)
}

export function createSessionTabSync(input: {
  api: () => OpenCodeClient
  stream: () => string | undefined
  listen: (handler: (event: OpenCodeEvent) => void) => VoidFunction
  read: () => string[]
  // Always adopt `ids`. `current` only tells whether follow-up work such as navigation still applies.
  apply: (ids: string[], current: () => boolean) => void
}) {
  // Keep unacknowledged changes across stream replacement and failed requests.
  let pending: Edit | undefined
  let flush: VoidFunction | undefined
  let target: string[] | undefined
  const [attempt, retry] = createSignal(0)

  createEffect(() => {
    attempt()
    const stream = input.stream()
    if (!stream) return
    const api = input.api().experimental.space
    const controller = new AbortController()
    const signal = controller.signal
    let revision = -1
    let latest: Update | undefined
    let timer: ReturnType<typeof setTimeout> | undefined

    // Both a subscription catch-up and a write's echo can precede the HTTP response.
    // Process the newest buffered revision before sending the next edit.
    function advance() {
      flush = undefined
      const update = latest
      latest = undefined
      if (update && update.revision > revision) {
        revision = update.revision
        const remote = decode(update.value)
        if (remote) {
          const ids = pending ? replay(remote, pending) : remote
          pending = same(ids, remote) ? undefined : { before: remote, after: ids }
          target = ids
          input.apply(ids, () => !signal.aborted && target === ids)
        }
      }
      if (pending) {
        pending.sent = pending.after
        return void write(pending.after).catch(resync)
      }
      flush = advance
    }

    async function write(sent: string[]) {
      const change = { space, key, value: JSON.stringify(sent), ifRevision: revision }
      const result = await api.write({ changes: [change] }, { signal })
      if (signal.aborted) return
      revision = result.spaces[0].revision
      pending = pending && pending.after !== sent ? { before: sent, after: pending.after } : undefined
      advance()
    }

    function resync(error?: unknown) {
      if (signal.aborted) return
      flush = undefined
      controller.abort()
      const conflict = error instanceof Error && "kind" in error && error.kind === "revision_conflict"
      if (conflict && pending) pending.sent = undefined
      timer = setTimeout(() => retry((value) => value + 1), conflict ? 0 : 2000)
    }

    async function start(stream: string) {
      const page = (await api.sync({ spaces: [{ space }] }, { signal })).pages[0]
      if (signal.aborted) return
      await api.subscribe({ stream, spaces: [{ space, cursor: page.cursor }] }, { signal })
      if (signal.aborted) return
      if (latest && latest.revision > page.revision) return advance()
      const entry = page.entries.find((item) => item.key === key)
      latest = entry && { revision: page.revision, value: entry.value }
      if (!entry) {
        revision = page.revision
        const ids = input.read()
        if (!pending && ids.length) pending = { before: ids, after: ids }
      }
      advance()
    }

    const stop = input.listen((event) => {
      if (signal.aborted) return
      if (event.type === "experimental.space.resync" && event.data.space === space) resync()
      if (event.type !== "experimental.space.updated" || event.data.space !== space || event.data.key !== key) return
      if (event.data.revision <= (latest?.revision ?? revision)) return
      latest = event.data
      flush?.()
    })
    void start(stream).catch(resync)
    onCleanup(() => {
      flush = undefined
      stop()
      controller.abort()
      clearTimeout(timer)
    })
  })

  return (after: string[], before: string[]) => {
    if (same(before, after)) return
    target = undefined
    pending = { before: pending?.before ?? before, after, sent: pending?.sent }
    flush?.()
  }
}
