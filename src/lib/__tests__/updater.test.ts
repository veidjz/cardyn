import { describe, it, expect } from 'vitest'
import {
  upToDateLabel,
  reduceDownload,
  downloadPercent,
  bannerLabel,
  bannerDetail,
  bannerVisible,
  NO_PROGRESS,
  type DownloadProgress,
} from '../updater'

describe('upToDateLabel', () => {
  it('appends the version when known', () => {
    expect(upToDateLabel('0.1.0')).toBe("You're up to date · v0.1.0")
  })

  it('omits the version when unknown', () => {
    expect(upToDateLabel(null)).toBe("You're up to date")
  })
})

describe('reduceDownload', () => {
  it('Started seeds the total from contentLength and resets downloaded', () => {
    expect(
      reduceDownload(
        { downloaded: 5, total: 1 },
        {
          event: 'Started',
          data: { contentLength: 1000 },
        },
      ),
    ).toEqual({ downloaded: 0, total: 1000 })
  })

  it('Started with no contentLength leaves the total unknown', () => {
    expect(reduceDownload(NO_PROGRESS, { event: 'Started', data: {} })).toEqual(
      { downloaded: 0, total: null },
    )
  })

  it('Progress accumulates chunk lengths and keeps the total', () => {
    let p: DownloadProgress = { downloaded: 0, total: 1000 }
    p = reduceDownload(p, { event: 'Progress', data: { chunkLength: 300 } })
    p = reduceDownload(p, { event: 'Progress', data: { chunkLength: 200 } })
    expect(p).toEqual({ downloaded: 500, total: 1000 })
  })

  it('Finished leaves progress unchanged', () => {
    const p: DownloadProgress = { downloaded: 500, total: 1000 }
    expect(reduceDownload(p, { event: 'Finished' })).toEqual(p)
  })
})

describe('downloadPercent', () => {
  it('returns null when the total is unknown', () => {
    expect(downloadPercent({ downloaded: 100, total: null })).toBeNull()
  })

  it('returns null when the total is zero', () => {
    expect(downloadPercent({ downloaded: 0, total: 0 })).toBeNull()
  })

  it('rounds to a whole percent', () => {
    expect(downloadPercent({ downloaded: 501, total: 1000 })).toBe(50)
  })

  it('clamps above 100', () => {
    expect(downloadPercent({ downloaded: 1500, total: 1000 })).toBe(100)
  })
})

describe('bannerLabel', () => {
  it('labels the transient and terminal states', () => {
    expect(bannerLabel({ kind: 'idle' })).toBe('')
    expect(bannerLabel({ kind: 'checking' })).toBe('Checking for updates…')
    expect(bannerLabel({ kind: 'upToDate', version: '0.1.0' })).toBe(
      "You're up to date · v0.1.0",
    )
    expect(bannerLabel({ kind: 'available', version: '0.2.0' })).toBe(
      'Update available v0.2.0',
    )
    expect(bannerLabel({ kind: 'ready' })).toBe('Update ready')
    expect(bannerLabel({ kind: 'error' })).toBe('Update check failed')
  })

  it('shows a spinner-style label while the total is unknown', () => {
    expect(
      bannerLabel({
        kind: 'downloading',
        progress: { downloaded: 10, total: null },
      }),
    ).toBe('Downloading…')
  })

  it('shows the percentage once the total is known', () => {
    expect(
      bannerLabel({
        kind: 'downloading',
        progress: { downloaded: 250, total: 1000 },
      }),
    ).toBe('Downloading… 25%')
  })
})

describe('bannerDetail', () => {
  it('gives the error state a muted sub-line', () => {
    expect(bannerDetail({ kind: 'error' })).toBe(
      "Couldn't reach the update server",
    )
  })

  it('has no sub-line for the other states', () => {
    expect(bannerDetail({ kind: 'checking' })).toBeNull()
    expect(bannerDetail({ kind: 'upToDate', version: '0.1.0' })).toBeNull()
    expect(bannerDetail({ kind: 'available', version: '0.2.0' })).toBeNull()
    expect(bannerDetail({ kind: 'ready' })).toBeNull()
  })
})

describe('bannerVisible', () => {
  it('idle is never visible, in either mode', () => {
    expect(bannerVisible({ kind: 'idle' }, true)).toBe(false)
    expect(bannerVisible({ kind: 'idle' }, false)).toBe(false)
  })

  it('silent launch check only surfaces an available update', () => {
    expect(bannerVisible({ kind: 'available', version: '0.2.0' }, true)).toBe(
      true,
    )
    expect(bannerVisible({ kind: 'checking' }, true)).toBe(false)
    expect(bannerVisible({ kind: 'upToDate', version: '0.1.0' }, true)).toBe(
      false,
    )
    expect(bannerVisible({ kind: 'error' }, true)).toBe(false)
  })

  it('manual check shows every non-idle state', () => {
    expect(bannerVisible({ kind: 'checking' }, false)).toBe(true)
    expect(bannerVisible({ kind: 'upToDate', version: '0.1.0' }, false)).toBe(
      true,
    )
    expect(bannerVisible({ kind: 'available', version: '0.2.0' }, false)).toBe(
      true,
    )
    expect(bannerVisible({ kind: 'error' }, false)).toBe(true)
  })
})
