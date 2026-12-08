//! Bottleneck diagnostics: a small, fast sampler for the counters that show whether a stutter
//! comes from memory pressure, the disk, a driver holding the kernel, or a CPU that is throttling.
//!
//! The ordinary sampler runs at the configured update rate (1 s by default) and keeps averages.
//! A 200 ms spike disappears in such an average, which is why this sampler exists beside it:
//! only while the Diagnostics page is open (or while "Keep sampling" is on), from 100 ms to 2 s, and
//! it keeps every metric's maximum and threshold hits over the whole run, plus a ring for the
//! last seconds. A hotkey drops a mark: the 10 s before and the 10 s after are kept as one block,
//! which is what makes "it hitched just now" answerable afterwards.
//!
//! Windows only (PDH). Elsewhere [`Sampler::start`] is `None` and the page is hidden.
//!
//! The counters are Windows' English PDH names, so they work on a localized Windows too:
//! `\Memory\Committed Bytes`, `\Memory\Commit Limit`, `\Paging File(_Total)\% Usage`,
//! `\Memory\Pages Input/sec`, `\Memory\Available MBytes`, `\Processor(_Total)\% DPC Time`,
//! `\Processor(_Total)\% Interrupt Time`, `\Processor(_Total)\% Processor Time`,
//! `\Processor Information(_Total)\% Processor Performance`,
//! `\PhysicalDisk(_Total)\Current Disk Queue Length`, `\PhysicalDisk(_Total)\% Disk Time` and
//! `\GPU Engine(*)\Utilization Percentage` (per engine, not the task manager's total).

use crate::process::format_bytes;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(windows)]
use std::sync::mpsc;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};

/// How many seconds before and after a mark are kept.
pub const PRE_SECS: f32 = 10.0;
pub const POST_SECS: f32 = 10.0;
/// The sampling intervals the page offers (milliseconds), fastest first. The slow ends are for
/// a long, quiet run: at 2 s the 2048-sample ring still covers about an hour.
pub const INTERVALS_MS: [u32; 6] = [100, 200, 250, 500, 1000, 2000];
/// The nearest offered interval; old settings knew only 100–250, a hand-edited file may hold
/// any number.
pub fn nearest_interval(ms: u64) -> u64 {
    let ms = ms.min(u32::MAX as u64) as u32;
    INTERVALS_MS.into_iter().min_by_key(|offer| offer.abs_diff(ms)).unwrap_or(200) as u64
}
/// Samples kept for the page's sparklines and the P99/P1 columns. 2048 samples are about 7
/// minutes at 200 ms; the memory is about 130 KB while the page is open.
pub const RING_SAMPLES: usize = 2048;
/// Marks kept in memory; older marks go first. Each mark is about 100 samples (10 s before and
/// after at 200 ms), so this bounds the mark data at roughly 130 KB.
pub const MAX_MARKS: usize = 12;

/// The PDH counters the sampler reads, by their English names (which work on a localized
/// Windows).
#[cfg(windows)]
const COUNTERS: &[(&str, &str)] = &[
    ("commit", r"\Memory\Committed Bytes"),
    ("commit_limit", r"\Memory\Commit Limit"),
    ("pagefile", r"\Paging File(_Total)\% Usage"),
    ("pages_input", r"\Memory\Pages Input/sec"),
    ("available", r"\Memory\Available MBytes"),
    ("dpc", r"\Processor(_Total)\% DPC Time"),
    ("interrupt", r"\Processor(_Total)\% Interrupt Time"),
    ("cpu", r"\Processor(_Total)\% Processor Time"),
    ("cpu_each", r"\Processor Information(*)\% Processor Time"),
    ("cpu_perf", r"\Processor Information(_Total)\% Processor Performance"),
    ("cpu_perf_each", r"\Processor Information(*)\% Processor Performance"),
    ("processor_queue", r"\System\Processor Queue Length"),
    ("disk_queue", r"\PhysicalDisk(_Total)\Current Disk Queue Length"),
    ("disk_time", r"\PhysicalDisk(_Total)\% Disk Time"),
    ("gpu_engine", r"\GPU Engine(*)\Utilization Percentage"),
];

/// One of the counters the page reads, with the threshold and direction that make it a signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum Metric {
    /// Committed bytes as a share of the commit limit.
    CommitPct,
    /// `\Paging File(_Total)\% Usage`.
    PagefilePct,
    /// `\Memory\Pages Input/sec`: pages read back from disk, which is what swapping costs.
    PagesInput,
    /// `\Memory\Available MBytes`.
    AvailableMb,
    /// `\Processor(_Total)\% DPC Time`.
    DpcPct,
    /// `\Processor(_Total)\% Interrupt Time`.
    InterruptPct,
    /// `\Processor Information(_Total)\% Processor Performance`.
    CpuPerfPct,
    /// `\PhysicalDisk(_Total)\Current Disk Queue Length`.
    DiskQueue,
    /// `\PhysicalDisk(_Total)\% Disk Time`.
    DiskTimePct,
    /// `\Processor(_Total)\% Processor Time`, kept as context for [`Metric::CpuPerfPct`].
    CpuPct,
    /// The busiest logical processor's `% Processor Time`, with its number in
    /// [`DiagSample::busiest_core`]: a single thread at 100% leaves the total low.
    BusiestCorePct,
    /// `\System\Processor Queue Length`: threads ready but waiting for a core.
    ProcessorQueue,
    /// The busiest core's `% Processor Performance`, recorded only while that core is busy.
    BusiestCorePerfPct,
    /// The busiest `\GPU Engine(*)\Utilization Percentage`.
    GpuPct,
}

impl Metric {
    pub const COUNT: usize = 14;
    /// The counters that decide whether the machine needs more memory.
    pub const MEMORY: [Metric; 4] = [Metric::CommitPct, Metric::PagefilePct, Metric::PagesInput, Metric::AvailableMb];
    pub const ALL: [Metric; Metric::COUNT] = [
        Metric::CommitPct,
        Metric::PagefilePct,
        Metric::PagesInput,
        Metric::AvailableMb,
        Metric::DpcPct,
        Metric::InterruptPct,
        Metric::CpuPerfPct,
        Metric::DiskQueue,
        Metric::DiskTimePct,
        Metric::CpuPct,
        Metric::BusiestCorePct,
        Metric::ProcessorQueue,
        Metric::BusiestCorePerfPct,
        Metric::GpuPct,
    ];

    pub fn index(self) -> usize {
        self as usize
    }

    /// A stable key for exports (`commitPct`, `pagesInput`, ...).
    pub fn key(self) -> &'static str {
        match self {
            Metric::CommitPct => "commitPct",
            Metric::PagefilePct => "pagefilePct",
            Metric::PagesInput => "pagesInput",
            Metric::AvailableMb => "availableMb",
            Metric::DpcPct => "dpcPct",
            Metric::InterruptPct => "interruptPct",
            Metric::CpuPerfPct => "cpuPerfPct",
            Metric::DiskQueue => "diskQueue",
            Metric::DiskTimePct => "diskTimePct",
            Metric::CpuPct => "cpuPct",
            Metric::BusiestCorePct => "busiestCorePct",
            Metric::ProcessorQueue => "processorQueue",
            Metric::BusiestCorePerfPct => "busiestCorePerfPct",
            Metric::GpuPct => "gpuPct",
        }
    }

    /// The name in the table. The page translates it.
    pub fn label(self) -> &'static str {
        match self {
            Metric::CommitPct => "Committed / limit",
            Metric::PagefilePct => "Paging file in use",
            Metric::PagesInput => "Pages read back",
            Metric::AvailableMb => "Available memory",
            Metric::DpcPct => "DPC time",
            Metric::InterruptPct => "Interrupt time",
            Metric::CpuPerfPct => "CPU performance",
            Metric::DiskQueue => "Disk queue",
            Metric::DiskTimePct => "Disk busy",
            Metric::CpuPct => "CPU busy",
            Metric::BusiestCorePct => "Busiest logical CPU",
            Metric::ProcessorQueue => "Processor queue",
            Metric::BusiestCorePerfPct => "Busiest core performance",
            Metric::GpuPct => "Busiest GPU engine",
        }
    }

    /// What a value means, for the threshold column and exports.
    pub fn threshold_text(self) -> &'static str {
        match self {
            Metric::CommitPct => "> 90% of limit",
            Metric::PagefilePct => "> 70%",
            Metric::PagesInput => "> 100 pages/s",
            Metric::AvailableMb => "< 1 GB",
            Metric::DpcPct => "> 5%",
            Metric::InterruptPct => "> 3%",
            Metric::CpuPerfPct => "< 90% with CPU > 60%",
            Metric::DiskQueue => "> 2",
            Metric::DiskTimePct => "> 80%",
            Metric::CpuPct => "> 95%",
            Metric::BusiestCorePct => ">= 95%",
            Metric::ProcessorQueue => "> logical processors",
            Metric::BusiestCorePerfPct => "< 90% while the core is busy",
            Metric::GpuPct => "99% (not a fault by itself)",
        }
    }

    /// Whether a higher value is the bad direction.
    pub fn higher_is_worse(self) -> bool {
        !matches!(self, Metric::AvailableMb | Metric::CpuPerfPct | Metric::BusiestCorePerfPct)
    }

    /// One value in the unit the page shows.
    pub fn format(self, v: f32) -> String {
        match self {
            Metric::AvailableMb => format_bytes(v as f64 * 1_048_576.0),
            Metric::PagesInput => format!("{v:.0}/s"),
            Metric::DiskQueue => format!("{v:.1}"),
            Metric::ProcessorQueue => format!("{v:.0}"),
            Metric::DpcPct | Metric::InterruptPct => format!("{v:.1}%"),
            _ => format!("{v:.0}%"),
        }
    }

    /// Whether `v` crosses this metric's threshold. `logical` is the logical processor count;
    /// only [`Metric::ProcessorQueue`] and its "more runnable threads than cores" rule use it.
    pub fn crosses(self, v: f32, logical: u16) -> bool {
        match self {
            Metric::CommitPct => v >= 90.0,
            Metric::PagefilePct => v >= 70.0,
            Metric::PagesInput => v >= 100.0,
            Metric::AvailableMb => v < 1024.0,
            Metric::DpcPct => v >= 5.0,
            Metric::InterruptPct => v >= 3.0,
            Metric::CpuPerfPct => v < 90.0,
            Metric::DiskQueue => v >= 2.0,
            Metric::DiskTimePct => v >= 80.0,
            Metric::CpuPct => v >= 95.0,
            Metric::BusiestCorePct => v >= 95.0,
            // A multi-group machine sees the system-wide queue here, the figure Task
            // Manager-era guides use too.
            Metric::ProcessorQueue => v > logical.max(1) as f32,
            Metric::BusiestCorePerfPct => v < 90.0,
            // A game at 99% is doing exactly what it should; the page shows it, but does not
            // call it a fault.
            Metric::GpuPct => false,
        }
    }

    /// Whether this sample crossed the metric's threshold. `CPU performance` only counts while
    /// the CPU is busy: a low clock on an idle machine is power saving, not throttling.
    pub fn is_bad(self, s: &DiagSample) -> bool {
        let crossed = s.get(self).is_some_and(|v| self.crosses(v, s.logical));
        match self {
            Metric::CpuPerfPct => s.get(Metric::CpuPct).is_some_and(|cpu| cpu >= 60.0) && crossed,
            _ => crossed,
        }
    }
}

/// One reading of all counters.
#[derive(Clone, Copy, Debug)]
pub struct DiagSample {
    /// Seconds since the sampler started (monotonic).
    pub at: f32,
    values: [f32; Metric::COUNT],
    /// Committed bytes and the commit limit, for the bytes line above the percentages.
    pub commit_bytes: f64,
    pub commit_limit: f64,
    /// Logical processors, for [`Metric::ProcessorQueue`]'s threshold.
    pub logical: u16,
    /// The number of the busiest logical processor this sample (`u8::MAX`: unknown).
    pub busiest_core: u8,
}

impl Default for DiagSample {
    fn default() -> Self {
        Self { at: 0.0, values: [f32::NAN; Metric::COUNT], commit_bytes: 0.0, commit_limit: 0.0, logical: 0, busiest_core: u8::MAX }
    }
}

impl DiagSample {
    pub fn new(at: f32) -> Self {
        Self { at, ..Default::default() }
    }

    /// A reading; `None` means the counter was missing or invalid for this sample.
    pub fn get(&self, m: Metric) -> Option<f32> {
        let v = self.values[m.index()];
        v.is_finite().then_some(v)
    }

    pub fn set(&mut self, m: Metric, v: Option<f64>) {
        self.values[m.index()] = v.filter(|v| v.is_finite()).map(|v| v as f32).unwrap_or(f32::NAN);
    }

    pub fn values(&self) -> &[f32; Metric::COUNT] {
        &self.values
    }
}

/// Running figures of one metric since the sampler started.
#[derive(Clone, Copy, Debug)]
pub struct Stat {
    /// Samples that carried a value.
    pub count: u64,
    /// Samples that crossed the threshold.
    pub bad: u64,
    /// Time of the last crossing (sampler seconds).
    pub last_bad: Option<f32>,
    /// Highest and lowest value, with when they happened.
    pub max: f32,
    pub max_at: Option<f32>,
    pub min: f32,
    pub min_at: Option<f32>,
}

impl Default for Stat {
    fn default() -> Self {
        Self { count: 0, bad: 0, last_bad: None, max: f32::NAN, max_at: None, min: f32::NAN, min_at: None }
    }
}

/// Current and peak use of one GPU engine instance, folded by engine type and adapter.
#[derive(Clone, Copy, Debug)]
pub struct EngineStat {
    pub current: f32,
    pub peak: f32,
    pub peak_at: f32,
}

/// A hotkey mark: the samples around the moment, plus what the page needs to list it.
#[derive(Clone, Debug)]
pub struct Mark {
    pub id: u64,
    /// Local time, for the list ("14:23:05").
    pub label: String,
    /// When the mark was taken (sampler seconds).
    pub at: f32,
    /// Still collecting the 10 s after the mark.
    pub pending: bool,
    pub samples: Vec<DiagSample>,
}

/// State shared between the sampler thread and the UI.
#[derive(Clone, Debug, Default)]
pub struct Shared {
    pub seq: u64,
    pub latest: DiagSample,
    pub ring: VecDeque<DiagSample>,
    pub stats: [Stat; Metric::COUNT],
    pub engines: HashMap<String, EngineStat>,
    pub marks: Vec<Mark>,
    pub missing: Vec<&'static str>,
    pub interval_ms: u64,
    /// PDH could not be opened; the thread ended without a sample.
    pub failed: bool,
    next_mark: u64,
}

impl Shared {
    fn publish(&mut self, sample: DiagSample, engines: Vec<(String, f32)>) {
        self.seq = self.seq.wrapping_add(1);
        self.latest = sample;
        for m in Metric::ALL {
            let Some(v) = sample.get(m) else { continue };
            let st = &mut self.stats[m.index()];
            st.count += 1;
            if st.max_at.is_none_or(|_| v > st.max) {
                st.max = v;
                st.max_at = Some(sample.at);
            }
            if st.min_at.is_none_or(|_| v < st.min) {
                st.min = v;
                st.min_at = Some(sample.at);
            }
            if m.is_bad(&sample) {
                st.bad += 1;
                st.last_bad = Some(sample.at);
            }
        }
        // An engine that a process stopped using disappears from the counter instances: its
        // current use goes to 0 while its peak stays for the run.
        {
            let seen: HashSet<&str> = engines.iter().map(|(name, _)| name.as_str()).collect();
            for (name, e) in &mut self.engines {
                if !seen.contains(name.as_str()) {
                    e.current = 0.0;
                }
            }
        }
        for (name, v) in engines {
            let e = self.engines.entry(name).or_insert(EngineStat { current: v, peak: v, peak_at: sample.at });
            e.current = v;
            if v > e.peak {
                e.peak = v;
                e.peak_at = sample.at;
            }
        }
        if self.ring.len() >= RING_SAMPLES {
            self.ring.pop_front();
        }
        self.ring.push_back(sample);
        for mark in &mut self.marks {
            if !mark.pending {
                continue;
            }
            if sample.at > mark.at + POST_SECS {
                mark.pending = false;
            } else if sample.at > mark.at {
                mark.samples.push(sample);
            }
        }
    }

    /// Drops the samples before `at` (the end of a mark) and keeps the newest
    /// [`RING_SAMPLES`]; used when a mark is created to keep its pre-window to 10 s.
    fn pre_window(&self, at: f32) -> Vec<DiagSample> {
        self.ring.iter().copied().filter(|s| s.at >= at - PRE_SECS).collect()
    }
}

/// What the page reads once per new sample.
#[derive(Clone, Debug, Default)]
pub struct View {
    pub seq: u64,
    pub interval_ms: u64,
    pub latest: DiagSample,
    pub stats: [Stat; Metric::COUNT],
    /// P99 of the ring, for metrics where high is worse (P1 is in `low_p1` for the others).
    pub p99: [Option<f32>; Metric::COUNT],
    /// P1 of the ring, for metrics where low is worse.
    pub p1: [Option<f32>; Metric::COUNT],
    pub ring_secs: f32,
    /// The newest samples, for the sparklines.
    pub spark: Vec<DiagSample>,
    pub engines: Vec<(String, EngineStat)>,
    pub marks: Vec<Mark>,
    pub missing: Vec<&'static str>,
    /// Any sample arrived since the sampler started.
    pub started: bool,
    /// PDH could not be opened; no samples will arrive.
    pub failed: bool,
}

/// One row of a mark's analysis.
#[derive(Clone, Debug)]
pub struct MarkRow {
    pub metric: Metric,
    /// Average of the 10 s before the mark.
    pub before: Option<f32>,
    /// The sample nearest to (and not after) the mark.
    pub at_mark: Option<f32>,
    /// The worst value in the 10 s before and after (max or min by direction).
    pub worst: Option<f32>,
    /// When that worst value happened, relative to the mark (negative: before).
    pub worst_offset: Option<f32>,
    /// The first threshold crossing in the window, relative to the mark.
    pub first_bad: Option<f32>,
    /// Crossings in the window.
    pub bad: u32,
}

/// The signal/action table shown under the counters, and the analysis of a mark.
pub fn mark_rows(mark: &Mark) -> Vec<MarkRow> {
    Metric::ALL
        .into_iter()
        .map(|m| {
            let mut worst: Option<(f32, f32)> = None;
            let mut first_bad: Option<f32> = None;
            let mut bad = 0;
            let mut before = (0.0, 0);
            let mut at_mark = None;
            for s in &mark.samples {
                let Some(v) = s.get(m) else { continue };
                let rel = s.at - mark.at;
                if rel < 0.0 {
                    before.0 += v as f64;
                    before.1 += 1;
                }
                // Samples are in time order: the last one not after the mark is the one nearest
                // to it.
                if rel <= 0.0 {
                    at_mark = Some(v);
                }
                let better = |a: f32, b: f32| if m.higher_is_worse() { a > b } else { a < b };
                if worst.is_none_or(|(w, _)| better(v, w)) {
                    worst = Some((v, rel));
                }
                if m.is_bad(s) {
                    bad += 1;
                    if first_bad.is_none_or(|f| rel < f) {
                        first_bad = Some(rel);
                    }
                }
            }
            let before = (before.1 > 0).then(|| (before.0 / before.1 as f64) as f32);
            MarkRow {
                metric: m,
                before,
                at_mark,
                worst: worst.map(|w| w.0),
                worst_offset: worst.map(|w| w.1),
                first_bad,
                bad,
            }
        })
        .collect()
}

/// The busiest logical processor at a mark: its number, its `% Processor Time`, and its
/// `% Processor Performance` (None while the core was too idle to judge throttling).
pub fn busiest_at(mark: &Mark) -> Option<(u8, f32, Option<f32>)> {
    let s = mark.samples.iter().rfind(|s| s.at <= mark.at).or_else(|| mark.samples.first())?;
    if s.busiest_core == u8::MAX {
        return None;
    }
    Some((s.busiest_core, s.get(Metric::BusiestCorePct)?, s.get(Metric::BusiestCorePerfPct)))
}

/// The JSON handed to "Copy report": the stats, the GPU engines and every mark's per-metric
/// analysis, enough to read what happened without the app.
pub fn report_json(view: &View) -> String {
    let metric_rows: Vec<serde_json::Value> = Metric::ALL
        .into_iter()
        .map(|m| {
            let st = &view.stats[m.index()];
            let worst = if m.higher_is_worse() { st.max } else { st.min };
            let worst_at = if m.higher_is_worse() { st.max_at } else { st.min_at };
            serde_json::json!({
                "key": m.key(),
                "label": m.label(),
                "current": view.latest.get(m),
                "worst": if worst.is_nan() { None } else { Some(worst) },
                "worstAtSeconds": worst_at,
                "p99": if m.higher_is_worse() { view.p99[m.index()] } else { None },
                "p1": if m.higher_is_worse() { None } else { view.p1[m.index()] },
                "thresholdHits": st.bad,
                "samples": st.count,
                "threshold": m.threshold_text(),
            })
        })
        .collect();
    let marks: Vec<serde_json::Value> = view
        .marks
        .iter()
        .map(|mk| {
            let rows: Vec<serde_json::Value> = mark_rows(mk)
                .into_iter()
                .map(|r| {
                    serde_json::json!({
                        "key": r.metric.key(),
                        "before": r.before,
                        "atMark": r.at_mark,
                        "worst": r.worst,
                        "worstOffsetSeconds": r.worst_offset,
                        "firstThresholdOffsetSeconds": r.first_bad,
                        "thresholdHits": r.bad,
                    })
                })
                .collect();
            let busiest = busiest_at(mk).map(|(core, pct, perf)| serde_json::json!({
                "core": core,
                "processorTime": pct,
                "processorPerformance": perf,
            }));
            serde_json::json!({
                "id": mk.id,
                "time": mk.label,
                "secondsSinceStart": mk.at,
                "pending": mk.pending,
                "samples": mk.samples.len(),
                "busiestCore": busiest,
                "metrics": rows,
            })
        })
        .collect();
    serde_json::json!({
        "tool": "TMOP diagnostics",
        "sampledEveryMs": view.interval_ms,
        "observedSeconds": view.latest.at,
        "ringSeconds": view.ring_secs,
        "logicalProcessors": view.latest.logical,
        "missingCounters": view.missing,
        "metrics": metric_rows,
        "gpuEngines": view.engines.iter().map(|(name, e)| serde_json::json!({
            "engine": name, "current": e.current, "peak": e.peak,
        })).collect::<Vec<_>>(),
        "marks": marks,
    })
    .to_string()
}

/// The diagnostics sampler. Dropping it stops its thread.
pub struct Sampler {
    shared: Arc<Mutex<Shared>>,
    #[cfg(windows)]
    tx: mpsc::Sender<Cmd>,
    #[cfg(windows)]
    stop: Arc<AtomicBool>,
}

#[cfg(windows)]
enum Cmd {
    Interval(u64),
    Stop,
}

impl Sampler {
    /// Starts sampling every `interval_ms` (100 ms to 2 s). `None` when PDH is unavailable, or
    /// not on Windows.
    pub fn start(interval_ms: u64) -> Option<Self> {
        #[cfg(not(windows))]
        {
            let _ = interval_ms;
            None
        }
        #[cfg(windows)]
        {
            let interval_ms = nearest_interval(interval_ms);
            let shared = Arc::new(Mutex::new(Shared { interval_ms, ..Default::default() }));
            let (tx, rx) = mpsc::channel::<Cmd>();
            let stop = Arc::new(AtomicBool::new(false));
            let thread_shared = shared.clone();
            let thread_stop = stop.clone();
            std::thread::Builder::new()
                .name("tmop-diagnostics".into())
                .spawn(move || {
                    use crate::metrics::pdh::Pdh;
                    let Some(pdh) = Pdh::new(COUNTERS) else {
                        // Nothing to sample: tell the UI once and stop the thread.
                        if let Ok(mut g) = thread_shared.lock() {
                            g.missing = COUNTERS.iter().map(|(_, path)| *path).collect();
                            g.failed = true;
                        }
                        return;
                    };
                    if let Ok(mut g) = thread_shared.lock() {
                        g.missing = COUNTERS.iter().filter(|(key, _)| !pdh.has(key)).map(|(_, path)| *path).collect();
                    }
                    let mut si = windows::Win32::System::SystemInformation::SYSTEM_INFO::default();
                    // SAFETY: plain system information query.
                    unsafe { windows::Win32::System::SystemInformation::GetSystemInfo(&mut si) };
                    let logical = (si.dwNumberOfProcessors as u16).max(1);
                    let start = std::time::Instant::now();
                    let mut interval = Duration::from_millis(interval_ms);
                    let mut next = std::time::Instant::now() + interval;
                    let mut warmup = 2;
                    loop {
                        if thread_stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let wait = next.saturating_duration_since(std::time::Instant::now());
                        match rx.recv_timeout(wait.max(Duration::from_millis(1))) {
                            Ok(Cmd::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Ok(Cmd::Interval(ms)) => {
                                interval = Duration::from_millis(nearest_interval(ms));
                                next = std::time::Instant::now() + interval;
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                        }
                        if std::time::Instant::now() < next {
                            continue;
                        }
                        pdh.collect();
                        // The first rate readings of a fresh query can be wild (the counter's
                        // base time predates this thread). Two collections settle them; they are
                        // not published, so they cannot become a false spike.
                        if warmup > 0 {
                            warmup -= 1;
                            next += interval;
                            if next <= std::time::Instant::now() {
                                next = std::time::Instant::now() + interval;
                            }
                            continue;
                        }
                        let mut sample = DiagSample::new(start.elapsed().as_secs_f32());
                        sample.commit_bytes = pdh.value("commit").unwrap_or(0.0);
                        sample.commit_limit = pdh.value("commit_limit").unwrap_or(0.0);
                        if sample.commit_limit > 0.0 {
                            sample.set(Metric::CommitPct, Some(sample.commit_bytes / sample.commit_limit * 100.0));
                        }
                        sample.set(Metric::PagefilePct, pdh.value("pagefile"));
                        sample.set(Metric::PagesInput, pdh.value("pages_input"));
                        sample.set(Metric::AvailableMb, pdh.value("available"));
                        sample.set(Metric::DpcPct, pdh.value("dpc"));
                        sample.set(Metric::InterruptPct, pdh.value("interrupt"));
                        sample.set(Metric::CpuPerfPct, pdh.value("cpu_perf"));
                        sample.set(Metric::CpuPct, pdh.value("cpu"));
                        sample.logical = logical;
                        sample.set(Metric::ProcessorQueue, pdh.value("processor_queue"));
                        // Per logical processor: the busiest one, and its own performance, so
                        // one saturated core is not hidden by the total. Only processor group 0
                        // (the current build's core view, like the Performance page).
                        let pcts = pdh.array("cpu_each");
                        let perfs = pdh.array("cpu_perf_each");
                        let mut busiest: Option<(f32, u8, Option<f32>)> = None;
                        for (name, pct) in &pcts {
                            let Some(core) = core_index(name) else { continue };
                            if !pct.is_finite() {
                                continue;
                            }
                            let perf = perfs.iter().find(|(n, _)| n == name).map(|(_, v)| *v as f32).filter(|v| v.is_finite());
                            let pct = (*pct as f32).clamp(0.0, 100.0);
                            if busiest.is_none_or(|(b, ..)| pct > b) {
                                busiest = Some((pct, core, perf));
                            }
                        }
                        if let Some((pct, core, perf)) = busiest {
                            sample.busiest_core = core;
                            sample.set(Metric::BusiestCorePct, Some(pct as f64));
                            if pct >= 60.0 {
                                sample.set(Metric::BusiestCorePerfPct, perf.map(|p| p as f64));
                            }
                        }
                        sample.set(Metric::DiskQueue, pdh.value("disk_queue"));
                        sample.set(Metric::DiskTimePct, pdh.value("disk_time"));
                        // GPU engines, folded by adapter and engine type (a process has one
                        // instance per context; the page wants the engine's total).
                        let mut by_engine: HashMap<String, f64> = HashMap::new();
                        for (name, v) in pdh.array("gpu_engine") {
                            if let Some((_, luid, eng)) = crate::metrics::parse_gpu_instance(&name) {
                                *by_engine.entry(format!("{eng} · {}", short_luid(&luid))).or_default() += v;
                            }
                        }
                        let mut engines: Vec<(String, f32)> = by_engine.into_iter().map(|(k, v)| (k, v.min(100.0) as f32)).collect();
                        engines.sort_by(|a, b| a.0.cmp(&b.0));
                        sample.set(Metric::GpuPct, engines.iter().map(|(_, v)| *v).reduce(f32::max).map(f64::from));
                        if let Ok(mut g) = thread_shared.lock() {
                            g.interval_ms = interval.as_millis() as u64;
                            g.publish(sample, engines);
                        }
                        next += interval;
                        if next <= std::time::Instant::now() {
                            next = std::time::Instant::now() + interval;
                        }
                    }
                })
                .ok()?;
            Some(Self { shared, tx, stop })
        }
    }

    pub fn set_interval(&self, interval_ms: u64) {
        let ms = nearest_interval(interval_ms);
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if g.interval_ms == ms {
            return;
        }
        g.interval_ms = ms;
        drop(g);
        #[cfg(windows)]
        {
            let _ = self.tx.send(Cmd::Interval(ms));
        }
    }

    /// The generation of the newest published sample, without copying the ring.
    pub fn seq(&self) -> u64 {
        self.shared.lock().unwrap_or_else(|e| e.into_inner()).seq
    }

    /// Adds a mark at the newest sample and returns its id. `label` is the local time the mark
    /// was taken.
    pub fn mark(&self, label: String) -> Option<u64> {
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if g.ring.is_empty() && g.latest.at == 0.0 {
            return None;
        }
        let at = g.latest.at;
        g.next_mark += 1;
        let id = g.next_mark;
        let samples = g.pre_window(at);
        g.marks.push(Mark { id, label, at, pending: true, samples });
        while g.marks.len() > MAX_MARKS {
            g.marks.remove(0);
        }
        Some(id)
    }

    /// Starts a new run: clears the samples, stats, engines and marks. The next sample begins
    /// a fresh observation window.
    pub fn reset(&self) {
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        g.ring.clear();
        g.stats = [Stat::default(); Metric::COUNT];
        g.engines.clear();
        g.marks.clear();
        g.latest = DiagSample::default();
        g.seq = g.seq.wrapping_add(1);
    }

    /// The page's copy of the newest data. Percentiles are computed here, only when the page
    /// asks (so a background sampler costs no sorting).
    pub fn view(&self) -> View {
        let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let mut v = View {
            seq: g.seq,
            interval_ms: g.interval_ms,
            latest: g.latest,
            stats: g.stats,
            engines: g.engines.iter().map(|(k, e)| (k.clone(), *e)).collect(),
            marks: g.marks.clone(),
            missing: g.missing.clone(),
            started: !g.ring.is_empty(),
            failed: g.failed,
            ..Default::default()
        };
        v.engines.sort_by(|a, b| b.1.current.total_cmp(&a.1.current).then_with(|| a.0.cmp(&b.0)));
        v.spark = g.ring.iter().rev().take(240).rev().copied().collect();
        if let (Some(first), Some(last)) = (g.ring.front(), g.ring.back()) {
            v.ring_secs = (last.at - first.at).max(0.0);
        }
        for m in Metric::ALL {
            v.p99[m.index()] = percentile(&g.ring, m, 0.99);
            v.p1[m.index()] = percentile(&g.ring, m, 0.01);
        }
        v
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            // Not joined: the thread may still be opening PDH (its first open can take
            // seconds), and leaving the page must not wait for that. It checks `stop` at the
            // top of its loop and exits then.
            self.stop.store(true, Ordering::Relaxed);
            let _ = self.tx.send(Cmd::Stop);
        }
    }
}

#[cfg(windows)]
fn short_luid(luid: &str) -> String {
    // "0x00000000_0x0000D1B5" -> "D1B5"; the high part is the same for almost every GPU.
    luid.rsplit('_').next().unwrap_or(luid).trim_start_matches("0x").trim_start_matches('0').to_string()
}

/// The logical processor number of a `\Processor Information` instance (`"0,7"` -> 7), group 0
/// only; `_Total` and other groups are skipped.
#[cfg(windows)]
fn core_index(name: &str) -> Option<u8> {
    let (group, index) = name.split_once(',')?;
    if group.trim() != "0" {
        return None;
    }
    index.trim().parse::<u32>().ok().map(|n| n.min(255) as u8)
}

fn percentile(ring: &VecDeque<DiagSample>, m: Metric, p: f32) -> Option<f32> {
    let mut vals: Vec<f32> = ring.iter().filter_map(|s| s.get(m)).collect();
    if vals.is_empty() {
        return None;
    }
    vals.sort_by(f32::total_cmp);
    let i = (((vals.len() - 1) as f32) * p).round() as usize;
    vals.get(i).copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(at: f32, pairs: &[(Metric, f32)]) -> DiagSample {
        let mut s = DiagSample::new(at);
        s.commit_limit = 16.0 * 1024.0 * 1024.0 * 1024.0;
        for &(m, v) in pairs {
            s.set(m, Some(v as f64));
        }
        s
    }

    #[test]
    fn the_offered_intervals_go_up_to_two_seconds() {
        assert_eq!(INTERVALS_MS, [100, 200, 250, 500, 1000, 2000]);
        for ms in INTERVALS_MS {
            assert_eq!(nearest_interval(ms as u64), ms as u64);
        }
        assert_eq!(nearest_interval(0), 100);
        assert_eq!(nearest_interval(50), 100);
        assert_eq!(nearest_interval(125), 100);
        assert_eq!(nearest_interval(300), 250, "a hand-edited value lands on a choice");
        assert_eq!(nearest_interval(600), 500);
        assert_eq!(nearest_interval(5000), 2000);
    }

    #[test]
    fn thresholds_follow_the_bad_direction() {
        let mut s = sample(0.0, &[(Metric::AvailableMb, 900.0), (Metric::CpuPerfPct, 80.0), (Metric::CpuPct, 70.0), (Metric::GpuPct, 100.0)]);
        assert!(Metric::AvailableMb.is_bad(&s));
        assert!(Metric::CpuPerfPct.is_bad(&s));
        assert!(!Metric::GpuPct.is_bad(&s), "a busy GPU is not a fault");
        s.set(Metric::CpuPct, Some(20.0));
        assert!(!Metric::CpuPerfPct.is_bad(&s), "a low clock at idle is power saving");
        s.logical = 16;
        s.set(Metric::ProcessorQueue, Some(17.0));
        assert!(Metric::ProcessorQueue.is_bad(&s), "more runnable threads than cores");
        s.set(Metric::ProcessorQueue, Some(16.0));
        assert!(!Metric::ProcessorQueue.is_bad(&s));
        s.set(Metric::BusiestCorePct, Some(97.0));
        assert!(Metric::BusiestCorePct.is_bad(&s));
        s.set(Metric::BusiestCorePerfPct, Some(80.0));
        assert!(Metric::BusiestCorePerfPct.is_bad(&s), "only recorded while the core is busy");
    }

    #[test]
    fn crosses_uses_each_metrics_threshold_and_direction() {
        assert!(Metric::CommitPct.crosses(91.0, 16));
        assert!(!Metric::CommitPct.crosses(89.0, 16));
        assert!(Metric::AvailableMb.crosses(1023.0, 16));
        assert!(!Metric::AvailableMb.crosses(1024.0, 16), "the threshold is strictly below 1 GB");
        assert!(Metric::ProcessorQueue.crosses(17.0, 16), "more runnable threads than cores");
        assert!(!Metric::ProcessorQueue.crosses(16.0, 16));
        assert!(Metric::BusiestCorePerfPct.crosses(89.0, 16), "performance is worse when low");
        assert!(!Metric::BusiestCorePerfPct.crosses(90.0, 16));
        assert!(!Metric::GpuPct.crosses(100.0, 16), "a busy GPU is not a fault");
    }

    #[test]
    fn stats_keep_max_min_and_threshold_hits() {
        let mut g = Shared::default();
        g.publish(sample(0.0, &[(Metric::DpcPct, 1.0)]), vec![]);
        g.publish(sample(0.2, &[(Metric::DpcPct, 8.0), (Metric::AvailableMb, 900.0)]), vec![]);
        g.publish(sample(0.4, &[(Metric::DpcPct, 2.0), (Metric::AvailableMb, 500.0)]), vec![]);
        let st = g.stats[Metric::DpcPct.index()];
        assert_eq!((st.count, st.bad, st.max, st.max_at), (3, 1, 8.0, Some(0.2)));
        assert_eq!(g.stats[Metric::AvailableMb.index()].bad, 2);
        assert_eq!(g.stats[Metric::AvailableMb.index()].min, 500.0);
        assert_eq!(g.seq, 3);
    }

    #[test]
    fn a_mark_keeps_the_ten_seconds_around_it() {
        let mut g = Shared::default();
        for i in 0..80 {
            g.publish(sample(i as f32 * 0.2, &[(Metric::PagesInput, 1.0)]), vec![]);
        }
        let at = g.latest.at;
        let samples = g.pre_window(at);
        assert!(samples.first().unwrap().at >= at - PRE_SECS - 0.001);
        g.next_mark += 1;
        let mark = Mark { id: 1, label: "12:00:00".into(), at, pending: true, samples };
        g.marks.push(mark);
        for i in 0..60 {
            g.publish(sample(at + (i + 1) as f32 * 0.2, &[(Metric::PagesInput, 2.0)]), vec![]);
        }
        let mark = &g.marks[0];
        assert!(!mark.pending, "the 10 s after the mark are complete");
        assert!(mark.samples.last().unwrap().at <= mark.at + POST_SECS);
        assert!(mark.samples.len() <= 101);
    }

    #[test]
    fn mark_rows_name_the_first_spike() {
        let mut samples = Vec::new();
        for i in 0..100 {
            let t = i as f32 * 0.2 - 10.0;
            let pages = if t >= -2.0 { 250.0 } else { 2.0 };
            let s = sample(t, &[(Metric::PagesInput, pages), (Metric::DpcPct, 0.5)]);
            samples.push(s);
        }
        let mark = Mark { id: 1, label: "x".into(), at: 0.0, pending: false, samples };
        let row = mark_rows(&mark).into_iter().find(|r| r.metric == Metric::PagesInput).unwrap();
        assert_eq!(row.first_bad, Some(-2.0));
        assert_eq!(row.worst, Some(250.0));
        assert_eq!(row.worst_offset, Some(-2.0), "the first of the equally high samples");
        assert_eq!(row.at_mark, Some(250.0));
        assert!(row.before.unwrap() > 2.0, "the 10 s before already contain the rise");
    }

    /// The sampler actually collects on Windows. Ignored by default: opening a fresh PDH query
    /// can take seconds (the performance counter cache is cold), and it contends with the live
    /// collector tests when the suite runs in parallel. Run with
    /// `cargo test --lib diagnostics_sampler_collects -- --ignored`.
    #[cfg(windows)]
    #[test]
    #[ignore = "opens a fresh PDH query; run manually"]
    fn diagnostics_sampler_collects() {
        // The app's ordinary sampler normally opens PDH first; pay that cold cost here too.
        let _warm = crate::metrics::Collector::new();
        let s = Sampler::start(200).expect("a sampler");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            std::thread::sleep(Duration::from_millis(50));
            let v = s.view();
            if v.failed {
                panic!("PDH could not be opened");
            }
            if v.started {
                assert!(v.stats[Metric::CpuPct.index()].count > 0, "the processor time counter");
                assert!(v.latest.get(Metric::DpcPct).is_some(), "DPC time");
                assert!(v.latest.get(Metric::DiskQueue).is_some(), "disk queue");
                assert!(v.latest.get(Metric::BusiestCorePct).is_some(), "busiest core");
                assert!(v.latest.get(Metric::ProcessorQueue).is_some(), "processor queue");
                assert!(v.missing.len() < Metric::COUNT, "missing: {:?}", v.missing);
                return;
            }
            assert!(std::time::Instant::now() < deadline, "no sample in 10 s");
        }
    }

    #[test]
    fn busiest_core_at_a_mark_is_the_core_nearest_before_it() {
        let mut mark = Mark { id: 1, label: "x".into(), at: 0.0, pending: false, samples: Vec::new() };
        for (i, core) in [(-0.4, 3u8), (-0.2, 5), (0.0, 7), (0.2, 9)] {
            let mut s = DiagSample::new(i);
            s.busiest_core = core;
            s.logical = 16;
            s.set(Metric::BusiestCorePct, Some(99.0));
            s.set(Metric::BusiestCorePerfPct, Some(80.0));
            mark.samples.push(s);
        }
        assert_eq!(busiest_at(&mark).map(|(c, p, _)| (c, p)), Some((7, 99.0)));
        assert_eq!(busiest_at(&mark).and_then(|(_, _, perf)| perf), Some(80.0));
    }

    #[test]
    fn percentile_is_nearest_rank() {
        let mut ring = VecDeque::new();
        for i in 0..100 {
            ring.push_back(sample(i as f32, &[(Metric::PagesInput, i as f32)]));
        }
        assert_eq!(percentile(&ring, Metric::PagesInput, 0.99), Some(98.0), "the 99th of 100 nearest-rank samples");
        assert_eq!(percentile(&ring, Metric::PagesInput, 0.01), Some(1.0));
    }

    #[test]
    fn report_is_json_with_every_metric() {
        let view = View {
            interval_ms: 200,
            latest: sample(1.0, &[(Metric::DpcPct, 6.0)]),
            ..Default::default()
        };
        let text = report_json(&view);
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["sampledEveryMs"], 200);
        assert_eq!(v["metrics"].as_array().unwrap().len(), Metric::COUNT);
        assert!(text.contains("dpcPct"));
    }
}
