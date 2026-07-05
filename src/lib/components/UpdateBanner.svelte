<script lang="ts">
  import { onMount } from 'svelte'
  import { listen } from '@tauri-apps/api/event'
  import { getVersion } from '@tauri-apps/api/app'
  import { check, type Update } from '@tauri-apps/plugin-updater'
  import { relaunch } from '@tauri-apps/plugin-process'
  import {
    bannerLabel,
    bannerDetail,
    bannerVisible,
    reduceDownload,
    NO_PROGRESS,
    type UpdateState,
    type DownloadProgress,
  } from '$lib/updater'

  // Named `status`, not `state`: a local named `state` collides with the
  // `$state` rune under svelte-check (it is read as a legacy store subscription).
  let status = $state<UpdateState>({ kind: 'idle' })
  // Origin of the current check: a silent launch check hides its no-op outcomes,
  // a manual tray check is verbose. Drives banner visibility via bannerVisible.
  let silent = $state(false)
  // The pending update from a successful check, held so Install can download it.
  let pending: Update | null = null
  // Auto-dismiss timer for the transient up-to-date status.
  let dismissTimer: ReturnType<typeof setTimeout> | undefined

  // Accent color token per status, harmonising the glyph and primary action with
  // the app's metric palette: green when good, blue for an update, amber on a
  // failure (never red), muted while pending. Recomputed inline as status changes.
  function accentFor(kind: UpdateState['kind']): string {
    switch (kind) {
      case 'upToDate':
      case 'ready':
        return 'var(--mem)'
      case 'available':
      case 'downloading':
        return 'var(--cpu)'
      case 'error':
        return 'var(--disk)'
      default:
        return 'var(--muted)'
    }
  }

  function clearDismiss() {
    if (dismissTimer !== undefined) {
      clearTimeout(dismissTimer)
      dismissTimer = undefined
    }
  }

  function dismiss() {
    clearDismiss()
    pending = null
    status = { kind: 'idle' }
  }

  // The app version is only used for the "up to date" line; if the permission is
  // absent we simply omit the version rather than surface an error.
  async function currentVersion(): Promise<string | null> {
    try {
      return await getVersion()
    } catch {
      return null
    }
  }

  async function run(opts: { silent: boolean }) {
    clearDismiss()
    pending = null
    silent = opts.silent
    status = { kind: 'checking' }
    try {
      const update = await check()
      if (!update) {
        status = { kind: 'upToDate', version: await currentVersion() }
        dismissTimer = setTimeout(dismiss, 3000)
        return
      }
      pending = update
      status = { kind: 'available', version: update.version }
    } catch {
      status = { kind: 'error' }
    }
  }

  async function install() {
    if (!pending) return
    // The user chose to install, so switch to verbose: download progress and any
    // failure must show even if this update came from a silent launch check.
    silent = false
    let progress: DownloadProgress = NO_PROGRESS
    status = { kind: 'downloading', progress }
    try {
      await pending.downloadAndInstall((event) => {
        progress = reduceDownload(progress, event)
        status = { kind: 'downloading', progress }
      })
      status = { kind: 'ready' }
    } catch {
      status = { kind: 'error' }
    }
  }

  async function restart() {
    try {
      await relaunch()
    } catch {
      status = { kind: 'error' }
    }
  }

  onMount(() => {
    let unlisten: (() => void) | undefined
    // The tray "Check for Updates…" item emits this; each click reruns the flow
    // verbosely (checking / up-to-date / error all visible).
    listen('updater://check', () => run({ silent: false })).then((stop) => {
      unlisten = stop
    })
    // Automatic launch check: run silently so it only surfaces a real update.
    // The short delay keeps it clear of the first paint and startMetrics.
    const launchCheck = setTimeout(() => run({ silent: true }), 1000)
    return () => {
      clearDismiss()
      clearTimeout(launchCheck)
      unlisten?.()
    }
  })
</script>

{#if bannerVisible(status, silent)}
  <div
    class="banner"
    role="status"
    aria-live="polite"
    style="--accent: {accentFor(status.kind)}"
  >
    <span class="glyph" aria-hidden="true">
      {#if status.kind === 'checking'}
        <svg class="spin" viewBox="0 0 24 24" fill="none">
          <circle cx="12" cy="12" r="9" stroke-dasharray="42 16" />
        </svg>
      {:else if status.kind === 'upToDate'}
        <svg viewBox="0 0 24 24" fill="none">
          <path d="M20 6 9 17l-5-5" />
        </svg>
      {:else if status.kind === 'available'}
        <svg viewBox="0 0 24 24" fill="none">
          <path d="M12 19V5M6 11l6-6 6 6" />
        </svg>
      {:else if status.kind === 'downloading'}
        <svg viewBox="0 0 24 24" fill="none">
          <path d="M12 5v14M6 13l6 6 6-6" />
        </svg>
      {:else if status.kind === 'ready'}
        <svg viewBox="0 0 24 24" fill="none">
          <path d="M21 12a9 9 0 1 1-2.64-6.36" />
          <path d="M21 4v5h-5" />
        </svg>
      {:else if status.kind === 'error'}
        <svg viewBox="0 0 24 24" fill="none">
          <path
            d="M10.3 4 2 18.3A2 2 0 0 0 3.7 21h16.6a2 2 0 0 0 1.7-2.7L13.7 4a2 2 0 0 0-3.4 0z"
          />
          <path d="M12 9v4M12 17h.01" />
        </svg>
      {/if}
    </span>

    <div class="text">
      <span class="label">{bannerLabel(status)}</span>
      {#if bannerDetail(status)}
        <span class="detail">{bannerDetail(status)}</span>
      {/if}
    </div>

    <div class="actions">
      {#if status.kind === 'available'}
        <button type="button" class="action" onclick={install}>Install</button>
      {:else if status.kind === 'ready'}
        <button type="button" class="action" onclick={restart}
          >Restart now</button
        >
      {:else if status.kind === 'error'}
        <button
          type="button"
          class="ghost"
          onclick={() => run({ silent: false })}>Retry</button
        >
      {/if}
      <button
        type="button"
        class="ghost close"
        aria-label="Dismiss"
        onclick={dismiss}>×</button
      >
    </div>
  </div>
{/if}

<style>
  .banner {
    position: fixed;
    top: 10px;
    left: 10px;
    right: 10px;
    z-index: 50;
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 9px 10px 9px 12px;
    background: var(--panel);
    border: 1px solid var(--hair);
    border-radius: 12px;
    box-shadow: 0 8px 24px rgba(0, 0, 0, 0.32);
    color: var(--text);
    font-size: 0.85rem;
    animation: banner-in 0.18s ease;
  }

  .glyph {
    flex: 0 0 auto;
    display: grid;
    place-items: center;
    color: var(--accent);
  }

  .glyph svg {
    width: 16px;
    height: 16px;
    display: block;
    stroke: currentColor;
    stroke-width: 1.75;
    stroke-linecap: round;
    stroke-linejoin: round;
  }

  .spin {
    animation: spin 0.9s linear infinite;
    transform-origin: center;
  }

  .text {
    flex: 1 1 auto;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 1px;
  }

  .label {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .detail {
    font-size: 0.75rem;
    color: var(--muted);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .actions {
    display: flex;
    align-items: center;
    gap: 6px;
    flex: 0 0 auto;
  }

  .action {
    appearance: none;
    font: inherit;
    font-size: 0.8rem;
    cursor: pointer;
    padding: 5px 12px;
    border-radius: 8px;
    border: 1px solid var(--accent);
    background: transparent;
    color: var(--accent);
  }

  .action:hover {
    background: var(--track);
  }

  .ghost {
    appearance: none;
    font: inherit;
    font-size: 0.8rem;
    line-height: 1;
    cursor: pointer;
    padding: 5px 8px;
    border: none;
    border-radius: 8px;
    background: transparent;
    color: var(--muted);
  }

  .ghost:hover {
    color: var(--text);
  }

  .close {
    font-size: 1.1rem;
    padding: 2px 6px;
  }

  .action:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }

  .ghost:focus-visible {
    outline: 2px solid var(--text);
    outline-offset: 2px;
  }

  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }

  @keyframes banner-in {
    from {
      opacity: 0;
      transform: translateY(-4px);
    }
    to {
      opacity: 1;
      transform: none;
    }
  }
</style>
