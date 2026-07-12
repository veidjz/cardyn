//! CPU sampler backed by a long-lived `sysinfo::System`.
//!
//! This is the CPU-only vertical slice. The sampler keeps one `System` and a
//! scoped [`CpuRefreshKind`] alive for the process lifetime so each [`tick`]
//! reuses the same allocation and refresh scope, rather than rebuilding state
//! every sample. Memory, disk, network and GPU reads are added in a later phase.
//!
//! The sampler never sleeps internally: the caller owns timing. CPU usage is a
//! delta between two refreshes, so callers must space ticks by at least
//! [`sysinfo::MINIMUM_CPU_UPDATE_INTERVAL`] (~200 ms) to get meaningful values.
//! Items are `pub` so clippy does not flag dead code while the Tauri wiring that
//! drives the sampler is still to come.
//!
//! [`tick`]: Sampler::tick

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sysinfo::{
    CpuRefreshKind, Disks, MemoryRefreshKind, Networks, ProcessRefreshKind, ProcessesToUpdate,
    System,
};
use tauri::{AppHandle, Emitter, Manager};

use crate::gpu::{GpuProvider, GpuSample};
use crate::metrics::{
    series_value, top_by_cpu, top_by_mem, HistoryMetric, MetricsSnapshot, ProcRow,
};

/// Re-enumerate processes every Nth tick instead of every tick. Process
/// enumeration is the expensive sample (risk #5); the top-N lists are cached
/// between refreshes. Gauges (CPU/mem/disk/net/GPU) still refresh every tick.
const PROCESS_REFRESH_INTERVAL: u64 = 3;

/// Query the GPU every Nth tick; the IOKit read is expensive and util% at this
/// cadence is fine for a glance monitor. Cached between queries.
const GPU_REFRESH_INTERVAL: u64 = 2;

/// Samples CPU utilization and frequency from a long-lived `sysinfo::System`.
pub struct Sampler {
    /// Reused across ticks so CPU usage is computed as a delta between samples.
    system: System,
    /// Scoped refresh kind (CPU usage + frequency only), stored so every tick
    /// refreshes exactly the same fields.
    cpu_refresh: CpuRefreshKind,
    /// Scoped refresh kind (RAM + swap only), stored so every tick refreshes
    /// exactly the same fields.
    mem_refresh: MemoryRefreshKind,
    /// Scoped refresh kind for processes (CPU + memory only), stored so every
    /// tick refreshes exactly those fields. Excludes disk_usage/user/cmd/environ
    /// to keep process enumeration cheap (risk #5, invariant 2).
    proc_refresh: ProcessRefreshKind,
    /// Long-lived disk list, reused across ticks so cumulative I/O counters can
    /// be diffed into a throughput rate.
    disks: Disks,
    /// Previous cumulative bytes read across all disks, for the rate delta.
    prev_disk_read: u64,
    /// Previous cumulative bytes written across all disks, for the rate delta.
    prev_disk_write: u64,
    /// Long-lived network interface list, reused across ticks so cumulative
    /// rx/tx counters can be diffed into a throughput rate.
    networks: Networks,
    /// Previous cumulative bytes received across physical interfaces, for the
    /// rate delta.
    prev_net_rx: u64,
    /// Previous cumulative bytes transmitted across physical interfaces, for the
    /// rate delta.
    prev_net_tx: u64,
    /// Timestamp of the previous I/O sample, epoch milliseconds, for the disk and
    /// network rate deltas' shared `dt`.
    prev_ts_ms: u64,
    /// GPU provider, queried once per tick. The sampler only sees the trait, so
    /// the native macOS reader stays isolated and [`NoGpu`](crate::gpu::NoGpu) is
    /// always a safe fallback. Constructed inside the sampler thread, so no
    /// `Send` bound is needed.
    gpu: Box<dyn GpuProvider>,
    /// Ticks elapsed, drives the process-refresh cadence.
    tick_count: u64,
    /// Cached top-5 by CPU, reused on ticks that skip process enumeration.
    last_top_by_cpu: Vec<ProcRow>,
    /// Cached top-5 by memory, likewise.
    last_top_by_mem: Vec<ProcRow>,
    /// Cached GPU sample, reused on ticks that skip the expensive IOKit query.
    last_gpu: GpuSample,
    /// True when the previous sample was a tray-only [`tick_tray`](Self::tick_tray),
    /// which froze the cumulative-counter baselines (`prev_disk_*`, `prev_net_*`,
    /// `prev_ts_ms`) while the window was closed. The next full [`tick`](Self::tick)
    /// re-seeds those baselines and reports 0 bps for the disk/net rates that one
    /// tick, so the gap is not charted as an average-over-gap spike (CPU/mem stay
    /// continuous). Cleared by `tick`.
    prev_was_tray: bool,
}

impl Sampler {
    /// Create a sampler with a single discardable warm-up refresh.
    ///
    /// `sysinfo`'s very first CPU sample is always `0` (there is no prior sample
    /// to diff against), so we take and discard one refresh here. The first real
    /// [`tick`](Self::tick) then returns a meaningful delta, provided the caller
    /// waited at least [`sysinfo::MINIMUM_CPU_UPDATE_INTERVAL`] beforehand.
    pub fn new() -> Self {
        // `new` (not `new_all`): we only ever read CPU, so we avoid the upfront
        // cost of enumerating processes, disks and networks.
        let mut system = System::new();
        let cpu_refresh = CpuRefreshKind::nothing().with_cpu_usage().with_frequency();
        let mem_refresh = MemoryRefreshKind::nothing().with_ram().with_swap();
        let proc_refresh = ProcessRefreshKind::nothing().with_cpu().with_memory();
        // Warm-up: prime the baseline so the first tick is a real delta.
        system.refresh_cpu_specifics(cpu_refresh);
        // Warm-up: prime memory so the first tick already has values. Memory is
        // an absolute reading (not a delta), but priming keeps tick uniform.
        system.refresh_memory_specifics(mem_refresh);
        // Warm-up: prime processes so the first tick yields meaningful per-process
        // CPU deltas (mirrors the CPU warm-up). `true` removes dead processes.
        system.refresh_processes_specifics(ProcessesToUpdate::All, true, proc_refresh);
        // Disk list is refreshed on construction, so the cumulative I/O counters
        // are already populated.
        let disks = Disks::new_with_refreshed_list();
        let (prev_disk_read, prev_disk_write) = disk_io_totals(&disks);
        // Interface list is refreshed on construction, so the cumulative rx/tx
        // counters are already populated.
        let networks = Networks::new_with_refreshed_list();
        let (prev_net_rx, prev_net_tx) = net_io_totals(&networks);
        // Select the GPU provider for this platform. `MacGpu` is a unit struct
        // (infallible construction); off macOS there is no native reader, so the
        // all-`None` `NoGpu` fallback keeps every GPU read optional (invariant 13).
        #[cfg(target_os = "macos")]
        let gpu: Box<dyn GpuProvider> = Box::new(crate::gpu::macos::MacGpu);
        #[cfg(not(target_os = "macos"))]
        let gpu: Box<dyn GpuProvider> = Box::new(crate::gpu::NoGpu);
        Self {
            system,
            cpu_refresh,
            mem_refresh,
            proc_refresh,
            disks,
            // Seed from the current cumulative totals so the first tick reports a
            // real rate, not a spike from a zero baseline.
            prev_disk_read,
            prev_disk_write,
            networks,
            // Seed from the current cumulative totals so the first tick reports a
            // real rate, not a spike from a zero baseline.
            prev_net_rx,
            prev_net_tx,
            prev_ts_ms: now_ms(),
            gpu,
            tick_count: 0,
            last_top_by_cpu: Vec::new(),
            last_top_by_mem: Vec::new(),
            // All-`None` GpuSample: the safe "GPU N/A" state until the first
            // refresh tick populates it.
            last_gpu: GpuSample::default(),
            // No tray gap yet: the first tick uses the construction-seeded baselines.
            prev_was_tray: false,
        }
    }

    /// Refresh CPU state and return a fresh [`MetricsSnapshot`].
    ///
    /// Does not sleep; the caller controls cadence. Values reflect the interval
    /// since the previous refresh (construction or the prior tick).
    pub fn tick(&mut self) -> MetricsSnapshot {
        self.system.refresh_cpu_specifics(self.cpu_refresh);
        self.system.refresh_memory_specifics(self.mem_refresh);
        // Refresh space + I/O for the existing disks; `true` drops disks that
        // disappeared so stale entries do not skew the I/O sum.
        self.disks.refresh(true);
        // Refresh rx/tx for the existing interfaces; `true` drops interfaces that
        // disappeared so stale entries do not skew the throughput sum.
        self.networks.refresh(true);

        let cpu_total = self.system.global_cpu_usage();
        let cpu_per_core: Vec<f32> = self
            .system
            .cpus()
            .iter()
            .map(|cpu| cpu.cpu_usage())
            .collect();

        // SPACE: system volume mounted at `/`. Missing `/` -> 0/0 sentinel.
        let root = Path::new("/");
        let (disk_used, disk_total) = self
            .disks
            .list()
            .iter()
            .find(|disk| disk.mount_point() == root)
            .map(|disk| {
                let total = disk.total_space();
                (total.saturating_sub(disk.available_space()), total)
            })
            .unwrap_or((0, 0));

        // THROUGHPUT: diff cumulative I/O counters over the elapsed time. Disk
        // and network share the same `dt`, computed once below; `prev_ts_ms` is
        // updated exactly once at the end of the tick.
        let (now_read, now_write) = disk_io_totals(&self.disks);
        let (now_net_rx, now_net_tx) = net_io_totals(&self.networks);
        let snapshot_ts_ms = now_ms();
        let dt_secs = (snapshot_ts_ms.saturating_sub(self.prev_ts_ms)) as f64 / 1000.0;
        // `reseed` is true on the first full tick after a tray-only gap: the
        // baselines were frozen while the window was closed, so diffing them over
        // `dt` would report the byte delta averaged across the whole closed interval
        // - a phantom spike that never happened. `io_rate` reports 0 for that one
        // tick (CPU/mem stay continuous the same way); the baseline re-seed below
        // then resumes real rates on the next tick.
        let reseed = self.prev_was_tray;
        let disk_read_bps = io_rate(reseed, self.prev_disk_read, now_read, dt_secs);
        let disk_write_bps = io_rate(reseed, self.prev_disk_write, now_write, dt_secs);
        let net_rx_bps = io_rate(reseed, self.prev_net_rx, now_net_rx, dt_secs);
        let net_tx_bps = io_rate(reseed, self.prev_net_tx, now_net_tx, dt_secs);
        self.prev_disk_read = now_read;
        self.prev_disk_write = now_write;
        self.prev_net_rx = now_net_rx;
        self.prev_net_tx = now_net_tx;
        self.prev_ts_ms = snapshot_ts_ms;
        self.prev_was_tray = false;

        // GPU: the IOKit read (service match + full property-dictionary copy) is
        // the largest active cost in the main process, so query it only every
        // GPU_REFRESH_INTERVAL ticks and reuse the cached sample otherwise. The
        // gate reads `self.tick_count` before it is incremented below, so tick 0
        // queries fresh (mirrors the process gate). Every field is `Option`, so a
        // failed read degrades to "GPU N/A" rather than panicking the loop
        // (invariant 13).
        if is_refresh_tick(self.tick_count, GPU_REFRESH_INTERVAL) {
            self.last_gpu = self.gpu.sample();
        }
        let gpu = self.last_gpu.clone();

        // PROCESSES: re-enumerate only every PROCESS_REFRESH_INTERVAL ticks -
        // process enumeration is the expensive path (risk #5), so the top-N lists
        // are cached and reused on the skipped ticks while the gauges above still
        // refresh every tick. When it runs: refresh per-process CPU + memory
        // (`true` removes dead processes so the top-N lists never carry stale
        // entries), build one row per process normalizing the summed-across-cores
        // CPU reading to 0..=100 (ADR-013), then cache the top 5 by CPU and by
        // memory in the backend (invariant 3). The full list never ships.
        if is_refresh_tick(self.tick_count, PROCESS_REFRESH_INTERVAL) {
            self.system.refresh_processes_specifics(
                ProcessesToUpdate::All,
                true,
                self.proc_refresh,
            );
            let ncores = self.system.cpus().len();
            let rows: Vec<ProcRow> = self
                .system
                .processes()
                .values()
                .map(|process| ProcRow {
                    pid: process.pid().as_u32(),
                    name: process.name().to_string_lossy().into_owned(),
                    cpu_pct: normalize_cpu(process.cpu_usage(), ncores),
                    mem_bytes: process.memory(),
                })
                .collect();
            self.last_top_by_cpu = top_by_cpu(&rows, 5);
            self.last_top_by_mem = top_by_mem(&rows, 5);
        }
        self.tick_count = self.tick_count.wrapping_add(1);

        MetricsSnapshot {
            cpu_total,
            cpu_per_core,
            cpu_freq_mhz: max_freq_mhz(self.system.cpus().iter().map(|cpu| cpu.frequency())),
            mem_used: self.system.used_memory(),
            mem_total: self.system.total_memory(),
            mem_available: self.system.available_memory(),
            mem_free: self.system.free_memory(),
            swap_used: self.system.used_swap(),
            swap_total: self.system.total_swap(),
            gpu,
            disk_used,
            disk_total,
            disk_read_bps,
            disk_write_bps,
            net_rx_bps,
            net_tx_bps,
            top_by_cpu: self.last_top_by_cpu.clone(),
            top_by_mem: self.last_top_by_mem.clone(),
            ts_ms: snapshot_ts_ms,
        }
    }

    /// Minimal tick for the tray-only state (no window open): refresh only CPU and
    /// memory and return the three scalars the menu-bar title needs. Skips the
    /// expensive disk/network/GPU/process work, does not emit, and does not advance
    /// the disk/net rate baselines or `tick_count` (full mode owns those). Flags the
    /// gap via `prev_was_tray` so the next full [`tick`](Self::tick) re-seeds those
    /// frozen baselines instead of charting an average-over-gap spike. Returns
    /// (cpu_total, mem_used, mem_total).
    pub fn tick_tray(&mut self) -> (f32, u64, u64) {
        self.system.refresh_cpu_specifics(self.cpu_refresh);
        self.system.refresh_memory_specifics(self.mem_refresh);
        // The rate baselines are now stale (frozen for this closed interval); mark
        // the gap so the next full tick re-seeds them rather than dividing the
        // cumulative delta by the whole closed duration.
        self.prev_was_tray = true;
        (
            self.system.global_cpu_usage(),
            self.system.used_memory(),
            self.system.total_memory(),
        )
    }
}

impl Default for Sampler {
    fn default() -> Self {
        Self::new()
    }
}

/// Spawn the background sampler thread that drives the live metrics feed.
///
/// The thread owns a [`Sampler`], samples at ~0.5 Hz (every 2 s) and pushes every
/// history series into the shared ring buffers (behind the managed
/// [`AppState`](crate::AppState) mutex), then emits a `metrics` event each tick.
/// Nothing here may panic: mutex poisoning and emit errors are tolerated so a
/// transient failure never tears down the loop.
pub fn spawn(app: AppHandle) {
    std::thread::spawn(move || {
        let mut sampler = Sampler::new();
        // Let the warm-up baseline age before the first real read so the first
        // tick is a meaningful delta rather than the sysinfo zero sample.
        std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
        loop {
            // Adaptive sampling: with a window open, do the full sample + emit at
            // 2 s. With no window (tray-only, T6.5a destroys the window on close),
            // nobody is watching the charts - refresh only the two scalars the
            // menu-bar title needs, skip the expensive disk/net/GPU/process work
            // and the emit, and slow the cadence to 3 s. `get_webview_window` is a
            // cheap thread-safe registry lookup.
            if app.get_webview_window("main").is_some() {
                let snapshot = sampler.tick();
                // `State` is fetched per lock rather than bound to a shared local:
                // the `if let` scrutinee temporary borrows it, and inlining keeps
                // the guard and its `State` dropping together (edition 2021 drop
                // order). Lock once, then push every series whose datum is present
                // this tick (absent GPU reads buffer no point).
                if let Ok(mut histories) = app.state::<crate::AppState>().histories.lock() {
                    for m in HistoryMetric::ALL {
                        if let Some(v) = series_value(m, &snapshot) {
                            histories.buffer_mut(m).push(snapshot.ts_ms, v);
                        }
                    }
                }
                // Refresh the menu-bar title before `emit` moves the snapshot.
                crate::tray::update_title(
                    &app,
                    snapshot.cpu_total,
                    snapshot.mem_used,
                    snapshot.mem_total,
                );
                let _ = app.emit("metrics", snapshot);
                std::thread::sleep(Duration::from_secs(2));
            } else {
                let (cpu, mem_used, mem_total) = sampler.tick_tray();
                // Keep only the CPU and Memory series continuous so their charts
                // have no gap on reopen; disk/net/gpu/process series legitimately
                // gap while closed. `Mem` stores `mem_used` bytes (series_value).
                let ts = now_ms();
                if let Ok(mut histories) = app.state::<crate::AppState>().histories.lock() {
                    histories
                        .buffer_mut(HistoryMetric::Cpu)
                        .push(ts, cpu as f64);
                    histories
                        .buffer_mut(HistoryMetric::Mem)
                        .push(ts, mem_used as f64);
                }
                crate::tray::update_title(&app, cpu, mem_used, mem_total);
                // No emit: no frontend is listening while the window is destroyed.
                std::thread::sleep(Duration::from_secs(3));
            }
        }
    });
}

/// Highest per-core frequency in MHz, or `None` when the iterator yields nothing
/// or every core reports `0` (i.e. the platform did not supply a frequency).
/// Takes the frequencies as an iterator so the caller need not materialize a
/// throwaway `Vec` just to reduce it to a single max.
fn max_freq_mhz(per_core: impl IntoIterator<Item = u64>) -> Option<u64> {
    per_core.into_iter().max().filter(|&m| m > 0)
}

/// Sum of cumulative `(read, written)` bytes across all listed disks, deduped by
/// name. Cumulative since boot; diff two samples over time to get a rate. Not
/// pure (reads the disk list), so timing/IO stays out of [`bytes_per_sec`] and
/// [`sum_distinct_io`].
fn disk_io_totals(disks: &Disks) -> (u64, u64) {
    let named: Vec<(String, u64, u64)> = disks
        .list()
        .iter()
        .map(|disk| {
            let usage = disk.usage();
            (
                disk.name().to_string_lossy().into_owned(),
                usage.total_read_bytes,
                usage.total_written_bytes,
            )
        })
        .collect();
    sum_distinct_io(&named)
}

/// Sum of cumulative `(received, transmitted)` bytes across physical network
/// interfaces. Cumulative since the interface list was created; diff two samples
/// over time to get a rate. Not pure (reads the interface list), so timing/IO
/// stays out of [`is_physical_interface`] and [`sum_physical_net`].
fn net_io_totals(networks: &Networks) -> (u64, u64) {
    let ifaces: Vec<(String, u64, u64)> = networks
        .list()
        .iter()
        .map(|(name, data)| {
            (
                name.clone(),
                data.total_received(),
                data.total_transmitted(),
            )
        })
        .collect();
    sum_physical_net(&ifaces)
}

/// Sum cumulative (read, written) byte counters across disks, counting each
/// distinct disk *name* once. APFS synthetic volumes that share a physical
/// container report the same name ("Macintosh HD" for both `/` and
/// `/System/Volumes/Data`) and roughly the container's cumulative I/O, so
/// summing per volume double-counts; deduping by name collapses the twins
/// while genuinely separate disks (different names) still sum. Per-volume
/// counters can drift a few bytes under load, so an exact-counter key is
/// unreliable; the name is stable.
fn sum_distinct_io(disks: &[(String, u64, u64)]) -> (u64, u64) {
    let mut seen = HashSet::new();
    disks
        .iter()
        .fold((0u64, 0u64), |(r, w), (name, read, written)| {
            if seen.insert(name.as_str()) {
                (r.saturating_add(*read), w.saturating_add(*written))
            } else {
                (r, w)
            }
        })
}

/// Whether a macOS interface name is a physical NIC. Excludes loopback, VPN
/// tunnels and virtual interfaces by name prefix (invariant 9). Heuristic by
/// design (risk #13); the caller falls back to all interfaces if this filters
/// everything out.
fn is_physical_interface(name: &str) -> bool {
    // Case-sensitive macOS prefixes: loopback, VPN tunnels, Apple wireless
    // direct/low-latency, bridges, virtual/VM/host-only interfaces.
    const EXCLUDED_PREFIXES: &[&str] = &[
        "lo", "utun", "ipsec", "ppp", "awdl", "llw", "bridge", "ap", "gif", "stf", "anpi", "vmnet",
        "vmenet", "vboxnet", "feth", "XHC",
    ];
    !EXCLUDED_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// Saturating sum of the `(rx, tx)` cumulative byte counters over a set of
/// interface rows. Extracted so the physical-only and all-interface fallback
/// paths in [`sum_physical_net`] share one copy of the fold. Pure.
fn sum_net<'a>(ifaces: impl Iterator<Item = &'a (String, u64, u64)>) -> (u64, u64) {
    ifaces.fold((0u64, 0u64), |(rx, tx), (_, r, t)| {
        (rx.saturating_add(*r), tx.saturating_add(*t))
    })
}

/// Sum (rx, tx) cumulative byte counters over physical interfaces; if NO
/// interface is classified physical, fall back to summing all of them so the
/// total is never stuck at 0 on a host whose NICs the heuristic misses.
fn sum_physical_net(ifaces: &[(String, u64, u64)]) -> (u64, u64) {
    let physical: Vec<&(String, u64, u64)> = ifaces
        .iter()
        .filter(|(name, _, _)| is_physical_interface(name))
        .collect();
    // Fallback (invariant 9 / risk #13): if the heuristic excluded every
    // interface, sum all of them rather than report a stuck zero.
    if physical.is_empty() {
        return sum_net(ifaces.iter());
    }
    sum_net(physical.into_iter())
}

/// Normalize a sysinfo process CPU reading (0..100*ncores, summed across cores)
/// to 0..100 by dividing by the core count, clamped. Returns 0 if ncores == 0.
fn normalize_cpu(raw: f32, ncores: usize) -> f32 {
    if ncores == 0 {
        return 0.0;
    }
    (raw / ncores as f32).clamp(0.0, 100.0)
}

/// Bytes/second between two cumulative byte counters over `dt_secs`.
/// Returns 0 on counter reset/wrap (now < prev) or non-positive dt.
fn bytes_per_sec(prev: u64, now: u64, dt_secs: f64) -> u64 {
    if dt_secs <= 0.0 {
        return 0;
    }
    if now < prev {
        return 0;
    }
    ((now - prev) as f64 / dt_secs) as u64
}

/// Bytes/second to report for one cumulative-counter series on a full tick.
/// `reseed` is true on the first full tick after a tray-only gap, where the
/// baseline is stale (frozen while the window was closed) and diffing it would
/// chart the byte delta averaged over the whole closed interval; that tick reports
/// 0 and the caller re-seeds the baseline. Otherwise defers to [`bytes_per_sec`].
/// Pure.
fn io_rate(reseed: bool, prev: u64, now: u64, dt_secs: f64) -> u64 {
    if reseed {
        return 0;
    }
    bytes_per_sec(prev, now, dt_secs)
}

/// Current time in epoch milliseconds. Returns `0` if the system clock is before
/// the UNIX epoch instead of panicking.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Whether this tick is a refresh tick for a throttled sample (processes, GPU).
/// `interval == 0` means "every tick"; otherwise it is a refresh tick when
/// `tick_count` is a multiple of it. Tick 0 always refreshes.
fn is_refresh_tick(tick_count: u64, interval: u64) -> bool {
    interval == 0 || tick_count.is_multiple_of(interval)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_freq_typical() {
        assert_eq!(max_freq_mhz([800, 4800, 2000]), Some(4800));
    }

    #[test]
    fn max_freq_empty_is_none() {
        assert_eq!(max_freq_mhz(std::iter::empty::<u64>()), None);
    }

    #[test]
    fn max_freq_all_zero_is_none() {
        assert_eq!(max_freq_mhz([0, 0]), None);
    }

    #[test]
    fn max_freq_mixed_with_zero() {
        assert_eq!(max_freq_mhz([0, 3000]), Some(3000));
    }

    #[test]
    fn normalize_cpu_full_load_is_100() {
        assert_eq!(normalize_cpu(400.0, 4), 100.0);
    }

    #[test]
    fn normalize_cpu_partial_load() {
        assert_eq!(normalize_cpu(50.0, 10), 5.0);
    }

    #[test]
    fn normalize_cpu_over_100_clamps() {
        assert_eq!(normalize_cpu(1000.0, 4), 100.0);
    }

    #[test]
    fn normalize_cpu_zero_cores_is_zero() {
        assert_eq!(normalize_cpu(50.0, 0), 0.0);
    }

    #[test]
    fn bytes_per_sec_typical_rate() {
        // 2 MiB over 2 s -> 1 MiB/s.
        assert_eq!(bytes_per_sec(1_000_000, 3_097_152, 2.0), 1_048_576);
    }

    #[test]
    fn bytes_per_sec_reset_returns_zero() {
        assert_eq!(bytes_per_sec(5_000, 1_000, 1.0), 0);
    }

    #[test]
    fn bytes_per_sec_zero_dt_returns_zero() {
        assert_eq!(bytes_per_sec(1_000, 5_000, 0.0), 0);
    }

    #[test]
    fn bytes_per_sec_negative_dt_returns_zero() {
        assert_eq!(bytes_per_sec(1_000, 5_000, -1.0), 0);
    }

    #[test]
    fn bytes_per_sec_no_change_returns_zero() {
        assert_eq!(bytes_per_sec(4_096, 4_096, 1.0), 0);
    }

    #[test]
    fn io_rate_reseed_reports_zero() {
        // First full tick after a tray gap: even a huge delta over a huge `dt`
        // reports 0 rather than the average-over-gap spike.
        assert_eq!(io_rate(true, 1_000_000, 500_000_000, 600.0), 0);
    }

    #[test]
    fn io_rate_normal_defers_to_bytes_per_sec() {
        // Steady state: identical to bytes_per_sec (2 MiB over 2 s -> 1 MiB/s).
        assert_eq!(
            io_rate(false, 1_000_000, 3_097_152, 2.0),
            bytes_per_sec(1_000_000, 3_097_152, 2.0)
        );
        assert_eq!(io_rate(false, 1_000_000, 3_097_152, 2.0), 1_048_576);
    }

    fn named(rows: &[(&str, u64, u64)]) -> Vec<(String, u64, u64)> {
        rows.iter()
            .map(|(n, r, w)| (n.to_string(), *r, *w))
            .collect()
    }

    #[test]
    fn sum_distinct_io_collapses_same_name_twins() {
        // Same-name APFS twins collapse; first-seen wins, drifted counter ignored.
        assert_eq!(
            sum_distinct_io(&named(&[
                ("Macintosh HD", 100, 10),
                ("Macintosh HD", 95, 10)
            ])),
            (100, 10)
        );
    }

    #[test]
    fn sum_distinct_io_sums_distinct_names() {
        assert_eq!(
            sum_distinct_io(&named(&[("Macintosh HD", 100, 10), ("Docker", 50, 5)])),
            (150, 15)
        );
    }

    #[test]
    fn sum_distinct_io_empty_is_zero() {
        assert_eq!(sum_distinct_io(&[]), (0, 0));
    }

    #[test]
    fn sum_distinct_io_single_is_itself() {
        assert_eq!(sum_distinct_io(&named(&[("Macintosh HD", 7, 3)])), (7, 3));
    }

    #[test]
    fn sum_distinct_io_mixed_twins_and_distinct() {
        // Two "Macintosh HD" volumes collapse to the first; "Docker" and "Ext" add on.
        assert_eq!(
            sum_distinct_io(&named(&[
                ("Macintosh HD", 100, 10),
                ("Macintosh HD", 95, 10),
                ("Docker", 50, 5),
                ("Ext", 1, 1),
            ])),
            (151, 16)
        );
    }

    #[test]
    fn is_physical_interface_keeps_ethernet_wifi() {
        assert!(is_physical_interface("en0"));
        assert!(is_physical_interface("en1"));
    }

    #[test]
    fn is_physical_interface_excludes_virtual() {
        assert!(!is_physical_interface("lo0"));
        assert!(!is_physical_interface("utun3"));
        assert!(!is_physical_interface("awdl0"));
        assert!(!is_physical_interface("bridge0"));
        assert!(!is_physical_interface("ipsec0"));
        assert!(!is_physical_interface("vmnet1"));
    }

    #[test]
    fn sum_physical_net_sums_only_physical() {
        // en0 counted; lo0 and utun3 excluded.
        assert_eq!(
            sum_physical_net(&named(&[
                ("en0", 1000, 200),
                ("lo0", 5, 5),
                ("utun3", 99, 99),
            ])),
            (1000, 200)
        );
    }

    #[test]
    fn sum_physical_net_falls_back_when_all_virtual() {
        // No physical interface -> sum everything rather than report zero.
        assert_eq!(
            sum_physical_net(&named(&[("lo0", 5, 3), ("utun3", 10, 7)])),
            (15, 10)
        );
    }

    #[test]
    fn sum_physical_net_empty_is_zero() {
        assert_eq!(sum_physical_net(&[]), (0, 0));
    }

    #[test]
    fn sum_physical_net_single_physical_is_itself() {
        assert_eq!(sum_physical_net(&named(&[("en0", 42, 7)])), (42, 7));
    }

    #[test]
    fn is_refresh_tick_first_tick_refreshes() {
        // Tick 0 is a multiple of any interval, so the caches start populated.
        assert!(is_refresh_tick(0, 3));
    }

    #[test]
    fn is_refresh_tick_skips_between_intervals() {
        assert!(!is_refresh_tick(1, 3));
        assert!(!is_refresh_tick(2, 3));
    }

    #[test]
    fn is_refresh_tick_refreshes_on_multiple() {
        assert!(is_refresh_tick(3, 3));
        assert!(is_refresh_tick(6, 3));
    }

    #[test]
    fn is_refresh_tick_interval_zero_is_every_tick() {
        assert!(is_refresh_tick(0, 0));
        assert!(is_refresh_tick(1, 0));
        assert!(is_refresh_tick(7, 0));
    }
}
