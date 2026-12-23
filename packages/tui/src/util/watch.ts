import { unwatchFile, watch, watchFile, type Stats, type WatchListener } from "node:fs"
import path from "node:path"

// Bun synchronously reconfigures FSEvents when opening and closing watches on macOS.
// This can stall the terminal for seconds. Poll only the paths the TUI reads.
export const polling = process.platform === "darwin" && !!process.versions.bun

export function safeWatchFile(file: string, listener: WatchListener<string>, onError?: () => void) {
  return safeWatch(polling ? file : path.dirname(file), listener, onError)
}

/**
 * Watch a path without letting a failed watch take down the TUI. fs.watch throws
 * synchronously when the host cannot allocate one (e.g. ENOSPC/EMFILE when the
 * inotify budget is exhausted) and emits "error" later if the watch breaks; an
 * unhandled "error" event crashes the process. Losing live-reload is recoverable,
 * so both paths close the watch and log. Honors the server's disable switch.
 */
export function safeWatch(target: string, listener: WatchListener<string>, onError?: () => void) {
  const disabled =
    process.env.OPENCODE_FILEWATCHER_DISABLE ??
    process.env.OPENCODE_DISABLE_FILEWATCHER ??
    process.env.OPENCODE_EXPERIMENTAL_DISABLE_FILEWATCHER
  if (disabled === "1" || disabled?.toLowerCase() === "true") return
  try {
    if (polling) {
      const changed = (current: Stats, previous: Stats) => {
        // watchFile also reports missing paths on registration.
        if (current.nlink || previous.nlink) listener("change", null)
      }
      watchFile(target, { interval: 250, persistent: false }, changed)
      return { close: () => unwatchFile(target, changed) }
    }
    const watcher = watch(target, listener)
    watcher.on("error", (error) => {
      watcher.close()
      onError?.()
      console.error("Watch failed, live-reload disabled", { target, error })
    })
    return watcher
  } catch (error) {
    console.error("Failed to watch path, live-reload disabled", { target, error })
    return
  }
}
