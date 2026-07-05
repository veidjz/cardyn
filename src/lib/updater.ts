import type { DownloadEvent } from '@tauri-apps/plugin-updater'

// Pure logic behind the update banner: state shape, download folding, and the
// text shown for each state. Kept free of Tauri runtime calls so it stays unit
// testable (AD-005: v1 tests only pure logic).

/** Bytes downloaded so far and the total from the update header, if known. */
export interface DownloadProgress {
  downloaded: number
  total: number | null
}

/** Discriminated banner state driving the update UI; `idle` hides the banner. */
export type UpdateState =
  | { kind: 'idle' }
  | { kind: 'checking' }
  | { kind: 'upToDate'; version: string | null }
  | { kind: 'available'; version: string }
  | { kind: 'downloading'; progress: DownloadProgress }
  | { kind: 'ready' }
  | { kind: 'error' }

/** Progress before any download event has been seen. */
export const NO_PROGRESS: DownloadProgress = { downloaded: 0, total: null }

/** Text for the up-to-date state, appending the current version when known. */
export function upToDateLabel(version: string | null): string {
  return version ? `You're up to date · v${version}` : "You're up to date"
}

/** Fold one updater download event into the running byte/total progress. */
export function reduceDownload(
  prev: DownloadProgress,
  event: DownloadEvent,
): DownloadProgress {
  switch (event.event) {
    case 'Started':
      return { downloaded: 0, total: event.data.contentLength ?? null }
    case 'Progress':
      return {
        downloaded: prev.downloaded + event.data.chunkLength,
        total: prev.total,
      }
    case 'Finished':
      return prev
  }
}

/** Whole-percent download progress, or null when the total length is unknown. */
export function downloadPercent(progress: DownloadProgress): number | null {
  if (!progress.total || progress.total <= 0) return null
  const pct = (progress.downloaded / progress.total) * 100
  return Math.min(100, Math.max(0, Math.round(pct)))
}

/**
 * Whether the banner is visible for a given state and check origin.
 *
 * A manual check (tray menu, `silent = false`) is verbose: any non-idle state
 * shows. An automatic launch check (`silent = true`) stays hidden for the
 * transient/no-op outcomes (checking, up-to-date, error) so it never nags on
 * every open, surfacing only once there is a real update to act on. Once the
 * user clicks Install the flow switches to verbose, so download/error states
 * are shown regardless of the original origin.
 */
export function bannerVisible(state: UpdateState, silent: boolean): boolean {
  if (state.kind === 'idle') return false
  if (!silent) return true
  return state.kind === 'available'
}

/** Primary banner label for a state; `idle` has no label. */
export function bannerLabel(state: UpdateState): string {
  switch (state.kind) {
    case 'idle':
      return ''
    case 'checking':
      return 'Checking for updates…'
    case 'upToDate':
      return upToDateLabel(state.version)
    case 'available':
      return `Update available v${state.version}`
    case 'downloading': {
      const pct = downloadPercent(state.progress)
      return pct === null ? 'Downloading…' : `Downloading… ${pct}%`
    }
    case 'ready':
      return 'Update ready'
    case 'error':
      return 'Update check failed'
  }
}

/**
 * Secondary muted line for a state, or null when the state needs only the label.
 * Only the error state carries a detail line today, explaining the failure.
 */
export function bannerDetail(state: UpdateState): string | null {
  return state.kind === 'error' ? "Couldn't reach the update server" : null
}
