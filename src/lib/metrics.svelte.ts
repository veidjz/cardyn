import { listen } from '@tauri-apps/api/event'
import { invoke } from '@tauri-apps/api/core'
import { combineSeries } from './chart'
import type { History, HistoryMetric, MetricsSnapshot } from './types'

export const metrics = $state<{
  latest: MetricsSnapshot | null
  history: {
    cpu: number[]
    mem: number[]
    gpu: number[]
    disk: number[]
    net: number[]
  }
}>({ latest: null, history: { cpu: [], mem: [], gpu: [], disk: [], net: [] } })

let unlisten: (() => void) | null = null

function push(arr: number[], v: number): void {
  arr.push(v)
  if (arr.length > 60) arr.shift()
}

async function series(metric: HistoryMetric): Promise<number[]> {
  return (await invoke<History>('get_history', { metric })).v
}

// Backfill the card sparkline history from the backend ring buffers so the cards
// populate at once on window reopen instead of refilling one point every 2 s. The
// webview is fresh after destroy-on-close, so metrics.history starts empty while
// the ring buffers still hold up to 60 points. Matches the live path's units:
// cpu/gpu are percent as stored, disk/net sum their two rates (combineSeries),
// and mem is stored as a percent, so its ring-buffer bytes are divided by the
// snapshot's memTotal (the near-constant divisor; historical points carry none).
// Fetched series are already capped at the backend's 60. Replaces (never merges)
// the arrays, so it can neither duplicate the boundary sample nor grow unbounded.
async function backfillHistory(memTotal: number): Promise<void> {
  const [cpu, mem, gpu, diskRead, diskWrite, netRx, netTx] = await Promise.all([
    series('cpu'),
    series('mem'),
    series('gpuUtil'),
    series('diskRead'),
    series('diskWrite'),
    series('netRx'),
    series('netTx'),
  ])
  metrics.history.cpu = cpu
  if (memTotal > 0) metrics.history.mem = mem.map((b) => (b / memTotal) * 100)
  metrics.history.gpu = gpu
  metrics.history.disk = combineSeries(diskRead, diskWrite)
  metrics.history.net = combineSeries(netRx, netTx)
}

export async function startMetrics(): Promise<() => void> {
  if (unlisten) return unlisten

  // Backfill runs once, on the first live snapshot: it supplies memTotal (the mem
  // divisor) and marks that the backend has produced a sample to read. Live events
  // append as usual after that.
  let backfilled = false

  const stop = await listen<MetricsSnapshot>('metrics', (event) => {
    const p = event.payload
    metrics.latest = p

    push(metrics.history.cpu, p.cpuTotal)
    if (p.memTotal > 0)
      push(metrics.history.mem, (p.memUsed / p.memTotal) * 100)
    if (p.gpu.utilization !== null) push(metrics.history.gpu, p.gpu.utilization)
    push(metrics.history.disk, p.diskReadBps + p.diskWriteBps)
    push(metrics.history.net, p.netRxBps + p.netTxBps)

    if (!backfilled) {
      backfilled = true
      void backfillHistory(p.memTotal)
    }
  })

  unlisten = () => {
    stop()
    unlisten = null
  }

  return unlisten
}
