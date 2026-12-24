//! Bottleneck diagnostics: a small, fast sampler for the counters that show whether a stutter
//! comes from memory pressure, the disk, a driver holding the kernel, or a CPU that is throttling.
//!
//! The ordinary sampler runs at the configured update rate (1 s by default) and keeps averages.
//! A 200 ms spike disappears in such an average, which is why this sampler exists beside it:
//! only while the Diagnostics page is open (or while "Keep sampling" is on), from 100 ms to 2 s,
//! it keeps every metric's maximum and threshold hits over the whole run, plus a ring for the
//! last seconds. Page-ins, DPC, interrupts and the DWM composition interval have a 200 ms tier
//! of their own, so a 2 s selected interval does not average a hitch away; the other counters
//! stay slow. Every threshold crossing is also an event (start, peak, samples, the foreground
//! window), so a mark can list what crossed first instead of asking the user to compare 14
//! maxima. A hotkey drops a mark: the 10 s before and the 10 s after are kept as one block,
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
/// The cadence of the signals that are too brief for the page's selected interval: page-ins,
/// DPC/interrupt time and the DWM composition interval. They are published as their own
/// samples, so the rest of the counters can stay at 2 s without averaging a 200 ms hitch away.
pub const FAST_MS: u64 = 200;
/// A composition interval above this is a missed frame (two refreshes at 60 Hz, five at 144 Hz).
pub const FRAME_SLOW_MS: f32 = 33.0;
/// The window either side of a mark in which frame time must rise for the mark to be a hitch
/// rather than background noise.
pub const FRAME_NEAR_SECS: f32 = 0.2;
/// Threshold events kept for the run; the oldest closed one goes first. An event is a few tens
/// of bytes plus the foreground title, so this bounds them at roughly 100 KB.
pub const MAX_EVENTS: usize = 2048;
/// DWM composition intervals kept for raw P99/max and for the marks' ±200 ms windows. About
/// 40 s at 100 Hz; the memory is 32 KB.
pub const FRAME_RING: usize = 4096;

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

/// The three PDH counters the fast tier collects. Frame time comes from the compositor thread
/// instead of PDH.
#[cfg(windows)]
const FAST_COUNTERS: &[(&str, &str)] = &[
    ("pages_input", r"\Memory\Pages Input/sec"),
    ("dpc", r"\Processor(_Total)\% DPC Time"),
    ("interrupt", r"\Processor(_Total)\% Interrupt Time"),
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
    /// The worst DWM composition interval since the previous fast sample, in milliseconds. This
    /// is the compositor's cadence (measured with `DwmFlush`), not a game's
    /// `MsBetweenPresents`: a frame the game misses without stalling the compositor stays out of
    /// this row, and PresentMon remains the tool for that.
    FrameTimeMs,
}

impl Metric {
    pub const COUNT: usize = 15;
    /// The counters that decide whether the machine needs more memory.
    pub const MEMORY: [Metric; 4] = [Metric::CommitPct, Metric::PagefilePct, Metric::PagesInput, Metric::AvailableMb];
    /// Metrics the fast query publishes (frame time comes from the compositor thread, not PDH).
    pub const FAST: [Metric; 4] = [Metric::PagesInput, Metric::DpcPct, Metric::InterruptPct, Metric::FrameTimeMs];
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
        Metric::FrameTimeMs,
    ];

    pub fn index(self) -> usize {
        self as usize
    }

    /// Whether this metric is published at [`FAST_MS`] (its own samples) rather than at the
    /// page's selected interval.
    pub fn is_fast(self) -> bool {
        matches!(self, Metric::PagesInput | Metric::DpcPct | Metric::InterruptPct | Metric::FrameTimeMs)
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
            Metric::FrameTimeMs => "frameTimeMs",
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
            Metric::CpuPerfPct => "CPU frequency (vs base)",
            Metric::DiskQueue => "Disk queue",
            Metric::DiskTimePct => "Disk busy",
            Metric::CpuPct => "CPU busy",
            Metric::BusiestCorePct => "Busiest logical CPU",
            Metric::ProcessorQueue => "Processor queue",
            Metric::BusiestCorePerfPct => "Busiest core frequency",
            Metric::GpuPct => "Busiest GPU engine",
            Metric::FrameTimeMs => "DWM frame interval",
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
            Metric::CpuPerfPct => "< 90% of base clock with CPU > 60%",
            Metric::DiskQueue => "> 2",
            Metric::DiskTimePct => "> 80%",
            Metric::CpuPct => "> 95%",
            Metric::BusiestCorePct => ">= 95%",
            Metric::ProcessorQueue => "> logical processors",
            Metric::BusiestCorePerfPct => "< 90% of base clock while the core is busy",
            Metric::GpuPct => "99% (not a fault by itself)",
            Metric::FrameTimeMs => "> 33 ms (a missed composition)",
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
            Metric::FrameTimeMs => format!("{v:.1} ms"),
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
            Metric::FrameTimeMs => v > FRAME_SLOW_MS,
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
    /// When the worst composition interval of this fast sample happened, which can be up to one
    /// fast interval before `at`. `None` for samples without frame time.
    pub spike_at: Option<f32>,
    /// Composition intervals above [`FRAME_SLOW_MS`] behind this fast sample's frame figure.
    pub frame_bad: u32,
}

impl Default for DiagSample {
    fn default() -> Self {
        Self {
            at: 0.0,
            values: [f32::NAN; Metric::COUNT],
            commit_bytes: 0.0,
            commit_limit: 0.0,
            logical: 0,
            busiest_core: u8::MAX,
            spike_at: None,
            frame_bad: 0,
        }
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

/// What had the foreground when a threshold event started. The title is what the user saw;
/// Windows does not always let a non-elevated TMOP read an elevated window's text, in which
/// case only the pid is known.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Foreground {
    pub pid: u32,
    pub title: String,
}

impl Foreground {
    /// "chrome.exe" is not known here, but the title and pid are still enough to say what was
    /// in front: a title, else the pid.
    pub fn label(&self) -> String {
        if self.title.is_empty() {
            if self.pid == 0 { String::new() } else { format!("PID {}", self.pid) }
        } else {
            self.title.clone()
        }
    }
}

/// One composition interval, measured by the DWM thread.
#[derive(Clone, Copy, Debug)]
pub struct FrameTick {
    /// Sampler seconds when the interval completed.
    pub at: f32,
    pub ms: f32,
}

/// Composition intervals since the sampler started.
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameStat {
    pub total: u64,
    /// Intervals above [`FRAME_SLOW_MS`].
    pub bad: u64,
    pub max_ms: f32,
    pub max_at: Option<f32>,
    pub last_ms: f32,
    pub last_at: Option<f32>,
}

/// The frame column's figures for the page.
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameView {
    /// P99 of the raw intervals in the frame ring, not of the per-sample maxima.
    pub p99_ms: Option<f32>,
    pub max_ms: Option<f32>,
    pub max_at: Option<f32>,
    pub bad: u64,
    pub total: u64,
    pub last_ms: Option<f32>,
    /// Intervals arrived, or the compositor is unavailable.
    pub available: bool,
    /// `DwmFlush` failed or composition is off; the page says so instead of showing zeros.
    pub failed: bool,
}

/// One threshold crossing, kept as an event rather than a bare hit count: when it began, what
/// it peaked at, how many samples it lasted and what the user had in front at the time.
#[derive(Clone, Debug)]
pub struct Event {
    pub metric: Metric,
    /// Sampler seconds of the first crossing (for frame time, the frame itself, not the tick).
    pub start: f32,
    /// The sample that ended it; equal to `start` while it is still going on.
    pub end: f32,
    /// The worst value in the run (max, or min for [`Metric::AvailableMb`]).
    pub peak: f32,
    /// Samples that crossed; for frame time, fast samples carrying at least one slow frame.
    pub samples: u32,
    pub fg_pid: u32,
    pub fg_title: String,
    pub ongoing: bool,
}

impl Event {
    /// Whether the event's span intersects `[from, to]`.
    pub fn overlaps(&self, from: f32, to: f32) -> bool {
        self.start <= to && self.end >= from
    }

    /// A line for the report and the event table.
    pub fn fg_label(&self) -> String {
        if self.fg_title.is_empty() {
            if self.fg_pid == 0 { String::new() } else { format!("PID {}", self.fg_pid) }
        } else {
            self.fg_title.clone()
        }
    }
}

/// Frame time around a mark: the 10 s mean before it, the worst interval in ±200 ms, and how
/// many intervals were over the 33 ms line.
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameShift {
    /// Mean interval in the 10 s before the mark, excluding the ±200 ms window.
    pub before_ms: Option<f32>,
    /// Worst interval within ±200 ms of the mark (the compositor's frame time).
    pub near_ms: Option<f32>,
    pub bad_before: u32,
    pub bad_near: u32,
    /// Frame time did not rise at the mark.
    pub flat: bool,
    /// Some intervals were available at all.
    pub sampled: bool,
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
    /// Samples at the selected interval (all counters).
    pub samples: Vec<DiagSample>,
    /// Samples at [`FAST_MS`] (page-ins, DPC, interrupts, frame time); empty when the selected
    /// interval already is that fast.
    pub fast: Vec<DiagSample>,
    /// Raw composition intervals around the mark, for the ±200 ms comparison.
    pub frames: Vec<FrameTick>,
    /// What had the foreground when the mark was pressed.
    pub fg: Foreground,
    /// GPU engines at the mark, busiest first.
    pub engines: Vec<(String, f32)>,
}

/// State shared between the sampler thread and the UI.
#[derive(Clone, Debug, Default)]
pub struct Shared {
    pub seq: u64,
    /// The newest reading of every metric, merged across the fast and the slow tier: a fast
    /// sample only carries page-ins, DPC, interrupts and frame time, and a slow one only the
    /// rest. `at` is the newest sample of either tier.
    pub latest: DiagSample,
    /// Samples at the selected interval (all counters).
    pub ring: VecDeque<DiagSample>,
    /// Samples at [`FAST_MS`]; empty while the selected interval is that fast (one tier).
    pub fast_ring: VecDeque<DiagSample>,
    pub stats: [Stat; Metric::COUNT],
    pub engines: HashMap<String, EngineStat>,
    pub marks: Vec<Mark>,
    /// Every threshold crossing of the run, append-only (oldest closed one trimmed first).
    pub events: Vec<Event>,
    /// Event index still open, by metric.
    open: [Option<usize>; Metric::COUNT],
    /// What is in front now; copied into each new event and each new mark.
    pub foreground: Foreground,
    pub missing: Vec<&'static str>,
    pub interval_ms: u64,
    /// PDH could not be opened; the thread ended without a sample.
    pub failed: bool,
    next_mark: u64,
}

impl Shared {
    /// Whether the fast tier is separate from the selected interval.
    fn split(&self) -> bool {
        self.interval_ms > FAST_MS
    }

    fn publish(&mut self, sample: DiagSample, engines: Vec<(String, f32)>, fast: bool, ticks: &[FrameTick]) {
        self.seq = self.seq.wrapping_add(1);
        self.latest.absorb(&sample);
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
                self.open_event(m, &sample, v);
            } else if let Some(i) = self.open[m.index()].take() {
                let e = &mut self.events[i];
                e.end = sample.at;
                e.ongoing = false;
            }
        }
        // Engines arrive with the slow tier; a fast publish must not zero their current use.
        if !fast {
            // An engine that a process stopped using disappears from the counter instances:
            // its current use goes to 0 while its peak stays for the run.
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
        }
        let ring = if fast { &mut self.fast_ring } else { &mut self.ring };
        if ring.len() >= RING_SAMPLES {
            ring.pop_front();
        }
        ring.push_back(sample);
        for mark in &mut self.marks {
            if sample.at > mark.at + POST_SECS {
                mark.pending = false;
            }
            if sample.at > mark.at && sample.at <= mark.at + POST_SECS {
                if fast {
                    mark.fast.push(sample);
                } else {
                    mark.samples.push(sample);
                }
            }
            for tick in ticks {
                if tick.at > mark.at && tick.at <= mark.at + POST_SECS {
                    mark.frames.push(*tick);
                }
            }
        }
        self.trim_events();
    }

    /// Opens or extends the event of `m`. The frame metric starts at the frame itself
    /// (`spike_at`), not at the fast tick that noticed it, so ±200 ms around a mark is honest.
    fn open_event(&mut self, m: Metric, sample: &DiagSample, v: f32) {
        let start = if m == Metric::FrameTimeMs { sample.spike_at.unwrap_or(sample.at) } else { sample.at };
        match self.open[m.index()] {
            Some(i) => {
                let e = &mut self.events[i];
                e.end = sample.at;
                e.peak = if m.higher_is_worse() { e.peak.max(v) } else { e.peak.min(v) };
                e.samples += 1;
            }
            None => {
                self.events.push(Event {
                    metric: m,
                    start,
                    end: sample.at,
                    peak: v,
                    samples: 1,
                    fg_pid: self.foreground.pid,
                    fg_title: self.foreground.title.clone(),
                    ongoing: true,
                });
                self.open[m.index()] = Some(self.events.len() - 1);
            }
        }
    }

    /// Caps the event list without ever dropping an open event (at most one per metric), so an
    /// ongoing long crossing keeps a handle.
    fn trim_events(&mut self) {
        while self.events.len() > MAX_EVENTS {
            let Some(pos) = self.events.iter().position(|e| !e.ongoing) else { break };
            self.events.remove(pos);
            for i in self.open.iter_mut().flatten() {
                if *i > pos {
                    *i -= 1;
                }
            }
        }
    }

    /// The samples of the pre-window (10 s before the mark) of the full tier.
    fn pre_window(&self, at: f32) -> Vec<DiagSample> {
        self.ring.iter().copied().filter(|s| s.at >= at - PRE_SECS).collect()
    }

    /// The samples of the pre-window of the fast tier.
    fn pre_fast_window(&self, at: f32) -> Vec<DiagSample> {
        self.fast_ring.iter().copied().filter(|s| s.at >= at - PRE_SECS).collect()
    }

    /// The GPU engines at `at` (current figures), busiest first.
    fn engine_snapshot(&self) -> Vec<(String, f32)> {
        let mut out: Vec<(String, f32)> = self.engines.iter().map(|(k, e)| (k.clone(), e.current)).collect();
        out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out
    }
}

impl DiagSample {
    /// Copies the values `other` carries into this one, for the merged "current" reading. A
    /// fast sample has values only for the fast metrics; a slow one only for the rest.
    fn absorb(&mut self, other: &DiagSample) {
        for m in Metric::ALL {
            if let Some(v) = other.get(m) {
                self.values[m.index()] = v;
            }
        }
        if other.commit_limit > 0.0 {
            self.commit_bytes = other.commit_bytes;
            self.commit_limit = other.commit_limit;
        }
        if other.logical > 0 {
            self.logical = other.logical;
        }
        if other.busiest_core != u8::MAX {
            self.busiest_core = other.busiest_core;
        }
        if other.get(Metric::FrameTimeMs).is_some() {
            self.spike_at = other.spike_at;
            self.frame_bad = other.frame_bad;
        }
        self.at = other.at;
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
    /// The span and newest samples of the fast tier (page-ins, DPC, interrupts, frame time).
    pub fast_secs: f32,
    pub fast_spark: Vec<DiagSample>,
    /// The newest samples of the selected interval, for the sparklines of the other metrics.
    pub spark: Vec<DiagSample>,
    /// Every threshold crossing still kept, oldest first.
    pub events: Vec<Event>,
    pub frame: FrameView,
    /// What is in front now.
    pub foreground: Foreground,
    pub engines: Vec<(String, EngineStat)>,
    pub marks: Vec<Mark>,
    pub missing: Vec<&'static str>,
    /// The selected interval leaves the fast tier on its own cadence.
    pub split: bool,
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
            for s in mark_stream(mark, m) {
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

/// The stream a metric's mark figures come from: the fast samples for the fast metrics, the
/// selected interval for the rest. When the selected interval is already fast enough there is
/// no separate fast stream, and every metric uses the one stream.
fn mark_stream(mark: &Mark, m: Metric) -> &[DiagSample] {
    if m.is_fast() && !mark.fast.is_empty() { &mark.fast } else { &mark.samples }
}

/// The threshold events of the 20 s around a mark, in time order: the first is the first line
/// the user sees, not the metric that crossed hardest.
pub fn mark_events<'a>(events: &'a [Event], mark: &Mark) -> Vec<&'a Event> {
    let from = mark.at - PRE_SECS;
    let to = mark.at + POST_SECS;
    let mut out: Vec<&Event> = events.iter().filter(|e| e.overlaps(from, to)).collect();
    out.sort_by(|a, b| a.start.total_cmp(&b.start).then_with(|| a.metric.index().cmp(&b.metric.index())));
    out
}

/// Frame time at a mark: the 10 s mean before it and the worst interval in the ±200 ms that
/// decide whether the counters explain the hitch or the hitch is the compositor.
pub fn frame_shift(mark: &Mark) -> FrameShift {
    let at = mark.at;
    let mut before_sum = 0.0f64;
    let mut before_n = 0u32;
    let mut near: Option<f32> = None;
    let mut bad_before = 0u32;
    let mut bad_near = 0u32;
    let mut sampled = false;
    for t in &mark.frames {
        let rel = t.at - at;
        if (-PRE_SECS..-FRAME_NEAR_SECS).contains(&rel) {
            before_sum += t.ms as f64;
            before_n += 1;
            if t.ms > FRAME_SLOW_MS {
                bad_before += 1;
            }
        } else if (-FRAME_NEAR_SECS..=FRAME_NEAR_SECS).contains(&rel) {
            near = Some(near.map_or(t.ms, |n| n.max(t.ms)));
            if t.ms > FRAME_SLOW_MS {
                bad_near += 1;
            }
        }
        sampled = true;
    }
    // A mark taken before the compositor thread started, or after a short run, can have no raw
    // intervals around it. The fast samples still carry the worst interval of their tick.
    if !sampled {
        for s in &mark.fast {
            let Some(v) = s.get(Metric::FrameTimeMs) else { continue };
            let rel = s.at - at;
            sampled = true;
            if (-PRE_SECS..-FRAME_NEAR_SECS).contains(&rel) {
                before_sum += v as f64;
                before_n += 1;
                bad_before += s.frame_bad;
            } else if (-FRAME_NEAR_SECS..=FRAME_NEAR_SECS).contains(&rel) {
                near = Some(near.map_or(v, |n| n.max(v)));
                bad_near += s.frame_bad;
            }
        }
    }
    let before_ms = (before_n > 0).then(|| (before_sum / before_n as f64) as f32);
    let flat = match near {
        None => true,
        Some(n) => !(n > FRAME_SLOW_MS || before_ms.is_some_and(|b| n > b * 1.5 && n > b + 4.0)),
    };
    FrameShift { before_ms, near_ms: near, bad_before, bad_near, flat, sampled }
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
    let event_json = |e: &Event| {
        serde_json::json!({
            "key": e.metric.key(),
            "startSeconds": e.start,
            "endSeconds": e.end,
            "peak": e.peak,
            "samples": e.samples,
            "ongoing": e.ongoing,
            "foregroundPid": e.fg_pid,
            "foregroundTitle": e.fg_title,
        })
    };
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
            let shift = frame_shift(mk);
            let events: Vec<serde_json::Value> = mark_events(&view.events, mk).into_iter().map(event_json).collect();
            serde_json::json!({
                "id": mk.id,
                "time": mk.label,
                "secondsSinceStart": mk.at,
                "pending": mk.pending,
                "samples": mk.samples.len(),
                "fastSamples": mk.fast.len(),
                "foreground": { "pid": mk.fg.pid, "title": mk.fg.title },
                "busiestCore": busiest,
                "frame": {
                    "beforeMeanMs": shift.before_ms,
                    "nearMaxMs": shift.near_ms,
                    "over33Before": shift.bad_before,
                    "over33Near": shift.bad_near,
                    "flat": shift.flat,
                    "sampled": shift.sampled,
                },
                "events": events,
                "gpuEngines": mk.engines.iter().map(|(name, v)| serde_json::json!({
                    "engine": name, "utilization": v,
                })).collect::<Vec<_>>(),
                "metrics": rows,
            })
        })
        .collect();
    let frame = &view.frame;
    serde_json::json!({
        "tool": "TMOP diagnostics",
        "sampledEveryMs": view.interval_ms,
        "fastEveryMs": if view.split { FAST_MS } else { view.interval_ms },
        "observedSeconds": view.latest.at,
        "ringSeconds": view.ring_secs,
        "fastRingSeconds": view.fast_secs,
        "logicalProcessors": view.latest.logical,
        "missingCounters": view.missing,
        "frameTime": {
            "source": "DWM composition (DwmFlush), not MsBetweenPresents",
            "p99Ms": frame.p99_ms,
            "maxMs": frame.max_ms,
            "maxAtSeconds": frame.max_at,
            "over33": frame.bad,
            "intervals": frame.total,
            "lastMs": frame.last_ms,
            "available": frame.available,
            "failed": frame.failed,
        },
        "metrics": metric_rows,
        "gpuEngines": view.engines.iter().map(|(name, e)| serde_json::json!({
            "engine": name, "current": e.current, "peak": e.peak, "peakAtSeconds": e.peak_at,
        })).collect::<Vec<_>>(),
        "events": view.events.iter().rev().take(200).rev().map(event_json).collect::<Vec<_>>(),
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
    /// Composition intervals, written by their own thread; `None` off Windows.
    #[cfg(windows)]
    frame: Option<Arc<Mutex<FrameClock>>>,
}

#[cfg(windows)]
enum Cmd {
    Interval(u64),
    Stop,
}

/// The composition intervals and their running figures. Its own lock keeps the 100 Hz
/// `DwmFlush` thread from waiting on the page's large `Shared` copy.
#[cfg(windows)]
#[derive(Default)]
struct FrameClock {
    ring: VecDeque<FrameTick>,
    stat: FrameStat,
    failed: bool,
}

#[cfg(windows)]
impl FrameClock {
    fn push(&mut self, tick: FrameTick) {
        if self.ring.len() >= FRAME_RING {
            self.ring.pop_front();
        }
        self.ring.push_back(tick);
        self.stat.total += 1;
        self.stat.last_ms = tick.ms;
        self.stat.last_at = Some(tick.at);
        if tick.ms > FRAME_SLOW_MS {
            self.stat.bad += 1;
        }
        if self.stat.max_at.is_none_or(|_| tick.ms > self.stat.max_ms) {
            self.stat.max_ms = tick.ms;
            self.stat.max_at = Some(tick.at);
        }
    }

    /// Intervals published since `last_total`. The ring may have dropped older ones if the
    /// sampler slept through a long gap; the newest are the ones that matter.
    fn drain(&self, last_total: u64) -> Vec<FrameTick> {
        let new = self.stat.total.saturating_sub(last_total) as usize;
        self.ring.iter().rev().take(new.min(self.ring.len())).rev().copied().collect()
    }

    fn view(&self) -> FrameView {
        let mut vals: Vec<f32> = self.ring.iter().map(|t| t.ms).collect();
        let p99_ms = if vals.is_empty() {
            None
        } else {
            vals.sort_by(f32::total_cmp);
            let i = (((vals.len() - 1) as f32) * 0.99).round() as usize;
            vals.get(i).copied()
        };
        FrameView {
            p99_ms,
            max_ms: self.stat.max_at.map(|_| self.stat.max_ms),
            max_at: self.stat.max_at,
            bad: self.stat.bad,
            total: self.stat.total,
            last_ms: self.stat.last_at.map(|_| self.stat.last_ms),
            available: !self.failed && self.stat.total > 0,
            failed: self.failed,
        }
    }

    fn reset(&mut self) {
        self.ring.clear();
        self.stat = FrameStat::default();
    }
}

impl Sampler {
    /// Starts sampling every `interval_ms` (100 ms to 2 s). Page-ins, DPC, interrupts and frame
    /// time get their own [`FAST_MS`] samples when the interval is slower than that. `None` when
    /// PDH is unavailable, or not on Windows.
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
            let frame = Arc::new(Mutex::new(FrameClock::default()));
            let (tx, rx) = mpsc::channel::<Cmd>();
            let stop = Arc::new(AtomicBool::new(false));
            let thread_shared = shared.clone();
            let thread_stop = stop.clone();
            let thread_frame = frame.clone();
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
                    // The compositor thread shares the sampler's timeline, so an interval at 5.2 s
                    // lines up with a mark at 5.2 s.
                    spawn_frame_thread(thread_frame.clone(), thread_stop.clone(), start);
                    let mut interval = Duration::from_millis(interval_ms);
                    let mut split = interval_ms > FAST_MS;
                    let mut fast = split.then(|| Pdh::new(FAST_COUNTERS)).flatten();
                    let fast_interval = Duration::from_millis(FAST_MS);
                    let mut next_slow = std::time::Instant::now() + interval;
                    let mut next_fast = std::time::Instant::now() + fast_interval;
                    let mut warm_slow = 2;
                    let mut warm_fast = if split { 2 } else { 0 };
                    let mut frame_last = 0u64;
                    loop {
                        if thread_stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let due = if split { next_fast.min(next_slow) } else { next_slow };
                        let wait = due.saturating_duration_since(std::time::Instant::now());
                        match rx.recv_timeout(wait.max(Duration::from_millis(1))) {
                            Ok(Cmd::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Ok(Cmd::Interval(ms)) => {
                                let ms = nearest_interval(ms);
                                interval = Duration::from_millis(ms);
                                let now = std::time::Instant::now();
                                next_slow = now + interval;
                                next_fast = now + fast_interval;
                                warm_slow = 1;
                                warm_fast = 1;
                                let next_split = ms > FAST_MS;
                                if next_split != split {
                                    split = next_split;
                                    if split {
                                        fast = Pdh::new(FAST_COUNTERS);
                                    } else {
                                        fast = None;
                                        if let Ok(mut g) = thread_shared.lock() {
                                            g.fast_ring.clear();
                                        }
                                    }
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                        }
                        let now = std::time::Instant::now();
                        // The fast tier: three PDH counters and the compositor. Frames are not
                        // drained while warming up, so the first published sample carries the
                        // intervals seen so far instead of losing the warm-up.
                        if split && now >= next_fast {
                            if let Some(q) = &fast {
                                q.collect();
                            }
                            if warm_fast > 0 {
                                warm_fast -= 1;
                            } else {
                                let (ticks, frame_total) = drain_frames(&thread_frame, frame_last);
                                frame_last = frame_total;
                                let at = start.elapsed().as_secs_f32();
                                let mut sample = DiagSample::new(at);
                                sample.logical = logical;
                                if let Some(q) = &fast {
                                    sample.set(Metric::PagesInput, q.value("pages_input"));
                                    sample.set(Metric::DpcPct, q.value("dpc"));
                                    sample.set(Metric::InterruptPct, q.value("interrupt"));
                                }
                                fill_frame(&mut sample, &ticks);
                                publish(&thread_shared, sample, Vec::new(), true, &ticks, interval);
                            }
                            next_fast += fast_interval;
                            if next_fast <= std::time::Instant::now() {
                                next_fast = std::time::Instant::now() + fast_interval;
                            }
                        }
                        if std::time::Instant::now() >= next_slow {
                            pdh.collect();
                            // The first rate readings of a fresh query can be wild (the
                            // counter's base time predates this thread). Two collections settle
                            // them; they are not published, so they cannot become a false spike.
                            if warm_slow > 0 {
                                warm_slow -= 1;
                                next_slow += interval;
                                if next_slow <= std::time::Instant::now() {
                                    next_slow = std::time::Instant::now() + interval;
                                }
                                continue;
                            }
                            let (ticks, frame_total) = if split {
                                (Vec::new(), frame_last)
                            } else {
                                drain_frames(&thread_frame, frame_last)
                            };
                            frame_last = frame_total;
                            let at = start.elapsed().as_secs_f32();
                            let mut sample = DiagSample::new(at);
                            fill_slow(&mut sample, &pdh, logical, !split);
                            if !split {
                                fill_frame(&mut sample, &ticks);
                            }
                            let engines = gpu_engines(&pdh, &mut sample);
                            publish(&thread_shared, sample, engines, false, &ticks, interval);
                            next_slow += interval;
                            if next_slow <= std::time::Instant::now() {
                                next_slow = std::time::Instant::now() + interval;
                            }
                        }
                    }
                })
                .ok()?;
            Some(Self { shared, tx, stop, frame: Some(frame) })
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
        let (at, samples, fast, fg, engines) = {
            let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if g.ring.is_empty() && g.fast_ring.is_empty() && g.latest.at == 0.0 {
                return None;
            }
            let at = g.latest.at;
            (at, g.pre_window(at), g.pre_fast_window(at), g.foreground.clone(), g.engine_snapshot())
        };
        let frames = self
            .frame
            .as_ref()
            .map(|c| {
                let c = c.lock().unwrap_or_else(|e| e.into_inner());
                // The compositor thread keeps running after the newest published sample, so the
                // pre-window must stop at the mark; later ticks are appended by `publish`.
                c.ring.iter().copied().filter(|t| t.at >= at - PRE_SECS && t.at <= at).collect()
            })
            .unwrap_or_default();
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        g.next_mark += 1;
        let id = g.next_mark;
        g.marks.push(Mark { id, label, at, pending: true, samples, fast, frames, fg, engines });
        while g.marks.len() > MAX_MARKS {
            g.marks.remove(0);
        }
        Some(id)
    }

    /// Starts a new run: clears the samples, stats, engines, events and marks. The next sample
    /// begins a fresh observation window.
    pub fn reset(&self) {
        #[cfg(windows)]
        if let Some(c) = &self.frame {
            c.lock().unwrap_or_else(|e| e.into_inner()).reset();
        }
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        g.ring.clear();
        g.fast_ring.clear();
        g.stats = [Stat::default(); Metric::COUNT];
        g.engines.clear();
        g.marks.clear();
        g.events.clear();
        g.open = [None; Metric::COUNT];
        g.foreground = Foreground::default();
        g.latest = DiagSample::default();
        g.seq = g.seq.wrapping_add(1);
    }

    /// The page's copy of the newest data. Percentiles are computed here, only when the page
    /// asks (so a background sampler costs no sorting).
    pub fn view(&self) -> View {
        // The frame lock is taken and released before the shared one, in that order everywhere,
        // so the compositor thread and the page cannot deadlock.
        let frame = self
            .frame
            .as_ref()
            .map(|c| c.lock().unwrap_or_else(|e| e.into_inner()).view())
            .unwrap_or_default();
        let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let split = g.split();
        let mut v = View {
            seq: g.seq,
            interval_ms: g.interval_ms,
            latest: g.latest,
            stats: g.stats,
            engines: g.engines.iter().map(|(k, e)| (k.clone(), *e)).collect(),
            marks: g.marks.clone(),
            missing: g.missing.clone(),
            events: g.events.clone(),
            frame,
            foreground: g.foreground.clone(),
            split,
            started: !g.ring.is_empty() || !g.fast_ring.is_empty(),
            failed: g.failed,
            ..Default::default()
        };
        v.engines.sort_by(|a, b| b.1.current.total_cmp(&a.1.current).then_with(|| a.0.cmp(&b.0)));
        v.spark = g.ring.iter().rev().take(240).rev().copied().collect();
        v.fast_spark = g.fast_ring.iter().rev().take(240).rev().copied().collect();
        if let (Some(first), Some(last)) = (g.ring.front(), g.ring.back()) {
            v.ring_secs = (last.at - first.at).max(0.0);
        }
        if let (Some(first), Some(last)) = (g.fast_ring.front(), g.fast_ring.back()) {
            v.fast_secs = (last.at - first.at).max(0.0);
        }
        for m in Metric::ALL {
            let ring = if m.is_fast() && split { &g.fast_ring } else { &g.ring };
            v.p99[m.index()] = percentile(ring, m, 0.99);
            v.p1[m.index()] = percentile(ring, m, 0.01);
        }
        v
    }
}

/// Drains the composition intervals since `last_total` and returns them with the clock's new
/// total.
#[cfg(windows)]
fn drain_frames(clock: &Arc<Mutex<FrameClock>>, last_total: u64) -> (Vec<FrameTick>, u64) {
    let c = clock.lock().unwrap_or_else(|e| e.into_inner());
    (c.drain(last_total), c.stat.total)
}

/// Puts the worst interval of `ticks` into `sample`, with the frame it happened at and how many
/// intervals in the tick crossed 33 ms.
fn fill_frame(sample: &mut DiagSample, ticks: &[FrameTick]) {
    let mut worst: Option<&FrameTick> = None;
    let mut first_bad: Option<&FrameTick> = None;
    let mut bad = 0u32;
    for t in ticks {
        if worst.is_none_or(|w| t.ms > w.ms) {
            worst = Some(t);
        }
        if t.ms > FRAME_SLOW_MS {
            if first_bad.is_none() {
                first_bad = Some(t);
            }
            bad += 1;
        }
    }
    if let Some(w) = worst {
        sample.set(Metric::FrameTimeMs, Some(w.ms as f64));
        // An event starts at the first missed composition of the tick, not at its worst: the
        // event stream's "first line" is about order, not severity.
        sample.spike_at = Some(first_bad.unwrap_or(w).at);
        sample.frame_bad = bad;
    }
}

/// Publishes a sample and refreshes the foreground it records. The foreground is read at the
/// sampler's cadence; a title that only changed on an elevated window is left as the pid.
fn publish(shared: &Arc<Mutex<Shared>>, sample: DiagSample, engines: Vec<(String, f32)>, fast: bool, ticks: &[FrameTick], interval: Duration) {
    let fg = foreground_window();
    if let Ok(mut g) = shared.lock() {
        g.interval_ms = interval.as_millis() as u64;
        if g.foreground.pid != fg.pid || g.foreground.title != fg.title {
            g.foreground = fg;
        }
        g.publish(sample, engines, fast, ticks);
    }
}

/// The intervals of the DWM composition, measured by waiting on each composition (`DwmFlush`)
/// on a thread of its own. It is the compositor's cadence, not a game's present time: a game
/// that misses frames without stalling the compositor leaves this flat, which is why
/// PresentMon still exists.
#[cfg(windows)]
fn spawn_frame_thread(clock: Arc<Mutex<FrameClock>>, stop: Arc<AtomicBool>, start: std::time::Instant) {
    let _ = std::thread::Builder::new().name("tmop-frame-time".into()).spawn(move || {
        use windows::Win32::Graphics::Dwm::{DwmFlush, DwmIsCompositionEnabled};
        let enabled = unsafe { DwmIsCompositionEnabled() }.map(|b| b.as_bool()).unwrap_or(false);
        if !enabled {
            if let Ok(mut c) = clock.lock() {
                c.failed = true;
            }
            return;
        }
        let mut prev = std::time::Instant::now();
        let mut errors = 0u32;
        let mut instant = 0u32;
        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            if unsafe { DwmFlush() }.is_err() {
                errors += 1;
                if errors >= 10 {
                    if let Ok(mut c) = clock.lock() {
                        c.failed = true;
                    }
                    break;
                }
                continue;
            }
            errors = 0;
            let now = std::time::Instant::now();
            let ms = now.saturating_duration_since(prev).as_secs_f32() * 1000.0;
            prev = now;
            // A first call can return at once, and a stopped or debugged thread can leave a
            // huge gap that is not a composition at all. If the compositor keeps returning at
            // once, sleep so this thread cannot spin.
            if !(0.5..=1000.0).contains(&ms) {
                instant += 1;
                if instant >= 20 {
                    std::thread::sleep(Duration::from_millis(5));
                    instant = 0;
                }
                continue;
            }
            instant = 0;
            let at = start.elapsed().as_secs_f32();
            if let Ok(mut c) = clock.lock() {
                c.push(FrameTick { at, ms });
            }
        }
    });
}

/// The window in front, with its pid and, when Windows lets a non-elevated TMOP read it, its
/// title.
#[cfg(windows)]
fn foreground_window() -> Foreground {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId};
    // SAFETY: the APIs read the window that is in front; no ownership is taken.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return Foreground::default();
        }
        let mut pid = 0u32;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut buf = [0u16; 512];
        let n = GetWindowTextW(hwnd, &mut buf).clamp(0, buf.len() as i32) as usize;
        let title = if n > 0 { String::from_utf16_lossy(&buf[..n]) } else { String::new() };
        Foreground { pid, title }
    }
}

/// The slow tier's counters: everything except the three that the fast query publishes when it
/// runs. `all` is false in split mode, so the fast metrics stay empty here and are counted once.
#[cfg(windows)]
fn fill_slow(sample: &mut DiagSample, pdh: &crate::metrics::pdh::Pdh, logical: u16, all: bool) {
    sample.commit_bytes = pdh.value("commit").unwrap_or(0.0);
    sample.commit_limit = pdh.value("commit_limit").unwrap_or(0.0);
    if sample.commit_limit > 0.0 {
        sample.set(Metric::CommitPct, Some(sample.commit_bytes / sample.commit_limit * 100.0));
    }
    sample.set(Metric::PagefilePct, pdh.value("pagefile"));
    sample.set(Metric::AvailableMb, pdh.value("available"));
    sample.set(Metric::CpuPerfPct, pdh.value("cpu_perf"));
    sample.set(Metric::CpuPct, pdh.value("cpu"));
    sample.logical = logical;
    sample.set(Metric::ProcessorQueue, pdh.value("processor_queue"));
    if all {
        sample.set(Metric::PagesInput, pdh.value("pages_input"));
        sample.set(Metric::DpcPct, pdh.value("dpc"));
        sample.set(Metric::InterruptPct, pdh.value("interrupt"));
    }
    // Per logical processor: the busiest one, and its own performance, so one saturated core
    // is not hidden by the total. Only processor group 0 (the current build's core view).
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
}

/// GPU engines, folded by adapter and engine type (a process has one instance per context; the
/// page wants the engine's total). The busiest engine also fills `GpuPct`.
#[cfg(windows)]
fn gpu_engines(pdh: &crate::metrics::pdh::Pdh, sample: &mut DiagSample) -> Vec<(String, f32)> {
    let mut by_engine: HashMap<String, f64> = HashMap::new();
    for (name, v) in pdh.array("gpu_engine") {
        if let Some((_, luid, eng)) = crate::metrics::parse_gpu_instance(&name) {
            *by_engine.entry(format!("{eng} · {}", short_luid(&luid))).or_default() += v;
        }
    }
    let mut engines: Vec<(String, f32)> = by_engine.into_iter().map(|(k, v)| (k, v.min(100.0) as f32)).collect();
    engines.sort_by(|a, b| a.0.cmp(&b.0));
    sample.set(Metric::GpuPct, engines.iter().map(|(_, v)| *v).reduce(f32::max).map(f64::from));
    engines
}

impl Drop for Sampler {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            // Not joined: the thread may still be opening PDH (its first open can take
            // seconds), and leaving the page must not wait for that. It checks `stop` at the
            // top of its loop and exits then. The compositor thread does the same.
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

    fn mk_mark(at: f32, samples: Vec<DiagSample>) -> Mark {
        Mark {
            id: 1,
            label: "12:00:00".into(),
            at,
            pending: false,
            samples,
            fast: Vec::new(),
            frames: Vec::new(),
            fg: Foreground::default(),
            engines: Vec::new(),
        }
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
        assert!(Metric::FrameTimeMs.crosses(33.1, 16));
        assert!(!Metric::FrameTimeMs.crosses(33.0, 16), "33 ms exactly is two 60 Hz frames");
    }

    #[test]
    fn stats_keep_max_min_and_threshold_hits() {
        let mut g = Shared::default();
        g.publish(sample(0.0, &[(Metric::DpcPct, 1.0)]), vec![], false, &[]);
        g.publish(sample(0.2, &[(Metric::DpcPct, 8.0), (Metric::AvailableMb, 900.0)]), vec![], false, &[]);
        g.publish(sample(0.4, &[(Metric::DpcPct, 2.0), (Metric::AvailableMb, 500.0)]), vec![], false, &[]);
        let st = g.stats[Metric::DpcPct.index()];
        assert_eq!((st.count, st.bad, st.max, st.max_at), (3, 1, 8.0, Some(0.2)));
        assert_eq!(g.stats[Metric::AvailableMb.index()].bad, 2);
        assert_eq!(g.stats[Metric::AvailableMb.index()].min, 500.0);
        assert_eq!(g.seq, 3);
        let dpc = g.events.iter().find(|e| e.metric == Metric::DpcPct).expect("the DPC event");
        assert_eq!(dpc.samples, 1, "the 0.2 sample only; 0.4 was below");
        assert!(!dpc.ongoing);
        assert!(g.events.iter().any(|e| e.metric == Metric::AvailableMb && e.ongoing), "and the memory row has its own event");
    }

    #[test]
    fn a_mark_keeps_the_ten_seconds_around_it() {
        let mut g = Shared::default();
        for i in 0..80 {
            g.publish(sample(i as f32 * 0.2, &[(Metric::PagesInput, 1.0)]), vec![], false, &[]);
        }
        let at = g.latest.at;
        let samples = g.pre_window(at);
        assert!(samples.first().unwrap().at >= at - PRE_SECS - 0.001);
        g.next_mark += 1;
        let mut mark = mk_mark(at, samples);
        mark.pending = true;
        g.marks.push(mark);
        for i in 0..60 {
            g.publish(sample(at + (i + 1) as f32 * 0.2, &[(Metric::PagesInput, 2.0)]), vec![], false, &[]);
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
        let mark = mk_mark(0.0, samples);
        let row = mark_rows(&mark).into_iter().find(|r| r.metric == Metric::PagesInput).unwrap();
        assert_eq!(row.first_bad, Some(-2.0));
        assert_eq!(row.worst, Some(250.0));
        assert_eq!(row.worst_offset, Some(-2.0), "the first of the equally high samples");
        assert_eq!(row.at_mark, Some(250.0));
        assert!(row.before.unwrap() > 2.0, "the 10 s before already contain the rise");
    }

    #[test]
    fn threshold_crossings_become_one_event_with_its_foreground() {
        let mut g = Shared { foreground: Foreground { pid: 4242, title: "Game window".into() }, ..Default::default() };
        g.publish(sample(1.0, &[(Metric::DpcPct, 8.0)]), vec![], false, &[]);
        g.publish(sample(1.2, &[(Metric::DpcPct, 12.0)]), vec![], false, &[]);
        let event = &g.events[0];
        assert_eq!((event.start, event.end, event.peak, event.samples), (1.0, 1.2, 12.0, 2));
        assert!(event.ongoing);
        assert_eq!((event.fg_pid, event.fg_title.as_str()), (4242, "Game window"));
        g.publish(sample(1.4, &[(Metric::DpcPct, 2.0)]), vec![], false, &[]);
        assert!(!g.events[0].ongoing);
        assert_eq!(g.events[0].end, 1.4);
        assert_eq!(g.events.len(), 1, "one crossing, not one event per sample");
    }

    #[test]
    fn a_frame_event_starts_at_the_frame_not_the_tick() {
        let mut g = Shared { foreground: Foreground { pid: 7, title: "Video".into() }, ..Default::default() };
        let mut s = sample(5.2, &[(Metric::FrameTimeMs, 84.0)]);
        s.spike_at = Some(5.03);
        s.frame_bad = 2;
        g.publish(s, vec![], true, &[FrameTick { at: 5.03, ms: 84.0 }]);
        assert_eq!(g.events[0].start, 5.03);
        assert_eq!(g.events[0].metric, Metric::FrameTimeMs);
        assert_eq!(g.events[0].samples, 1);
        assert_eq!(g.events[0].fg_pid, 7);
    }

    #[test]
    fn a_split_publish_keeps_the_two_tiers_apart_but_merges_the_current_reading() {
        let mut g = Shared { interval_ms: 2000, ..Default::default() };
        g.publish(sample(1.0, &[(Metric::CommitPct, 92.0), (Metric::AvailableMb, 900.0)]), vec![], false, &[]);
        g.publish(sample(1.2, &[(Metric::PagesInput, 400.0), (Metric::FrameTimeMs, 40.0)]), vec![], true, &[FrameTick { at: 1.15, ms: 40.0 }]);
        assert!(g.ring.iter().any(|s| s.get(Metric::CommitPct).is_some()));
        assert!(g.fast_ring.iter().all(|s| s.get(Metric::CommitPct).is_none()));
        assert_eq!(g.latest.get(Metric::CommitPct), Some(92.0), "the current reading keeps the slow value");
        assert_eq!(g.latest.get(Metric::PagesInput), Some(400.0), "and takes the fast one");
        assert_eq!(g.latest.get(Metric::FrameTimeMs), Some(40.0));
    }

    #[test]
    fn mark_events_are_in_time_order_and_frame_shift_separates_a_hitch() {
        let mut mark = mk_mark(10.0, Vec::new());
        for (at, ms) in [(0.0, 10.0), (9.0, 11.0), (9.8, 10.5), (9.9, 48.0), (10.1, 50.0), (10.3, 10.2)] {
            mark.frames.push(FrameTick { at, ms });
        }
        let shift = frame_shift(&mark);
        assert!(shift.sampled);
        assert!(shift.near_ms.unwrap() >= 50.0);
        assert_eq!(shift.bad_before, 0);
        assert_eq!(shift.bad_near, 2);
        assert!(!shift.flat, "50 ms in ±200 ms is a rise");

        let mut flat = mk_mark(10.0, Vec::new());
        for (at, ms) in [(0.0, 10.0), (9.0, 11.0), (9.8, 10.5), (10.1, 11.5)] {
            flat.frames.push(FrameTick { at, ms });
        }
        assert!(frame_shift(&flat).flat, "a normal composition interval is not a hitch");

        let events = [
            Event { metric: Metric::DpcPct, start: -5.0, end: -4.0, peak: 8.0, samples: 5, fg_pid: 0, fg_title: String::new(), ongoing: false },
            Event { metric: Metric::PagesInput, start: 9.0, end: 15.0, peak: 900.0, samples: 3, fg_pid: 0, fg_title: String::new(), ongoing: true },
        ];
        assert_eq!(mark_events(&events, &mark).iter().map(|e| e.metric).collect::<Vec<_>>(), vec![Metric::PagesInput]);
        assert!(mark_events(&events, &mk_mark(40.0, Vec::new())).is_empty(), "outside the 20 s window");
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
        // 1 s keeps the fast tier separate: page-ins, DPC, interrupts and frame time come at
        // 200 ms while the disk, core and GPU counters come at 1 s.
        let s = Sampler::start(1000).expect("a sampler");
        let deadline = std::time::Instant::now() + Duration::from_secs(25);
        loop {
            std::thread::sleep(Duration::from_millis(50));
            let v = s.view();
            if v.failed {
                panic!("PDH could not be opened");
            }
            if v.started && v.stats[Metric::CpuPct.index()].count > 0 {
                assert!(v.split, "a 1 s interval leaves the fast tier separate");
                assert!(!v.fast_spark.is_empty(), "the fast tier published samples");
                assert!(v.stats[Metric::CpuPct.index()].count > 0, "the processor time counter");
                assert!(v.latest.get(Metric::DpcPct).is_some(), "DPC time from the fast tier");
                assert!(v.latest.get(Metric::DiskQueue).is_some(), "disk queue");
                assert!(v.latest.get(Metric::BusiestCorePct).is_some(), "busiest core");
                assert!(v.latest.get(Metric::ProcessorQueue).is_some(), "processor queue");
                assert!(v.frame.available || v.frame.failed, "the compositor thread reports a state: {:?}", v.frame);
                assert!(v.missing.len() < Metric::COUNT, "missing: {:?}", v.missing);
                return;
            }
            assert!(std::time::Instant::now() < deadline, "no sample in 25 s");
        }
    }

    #[test]
    fn busiest_core_at_a_mark_is_the_core_nearest_before_it() {
        let mut mark = mk_mark(0.0, Vec::new());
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
