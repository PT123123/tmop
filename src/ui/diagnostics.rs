//! Diagnostics page: the 100-250 ms bottleneck counters from [`crate::metrics::diag`], with
//! peak/P99 figures, a mark ring that keeps 10 s before and after, and the signal-to-action
//! table.
//!
//! The sampler lives only while this page is open, unless "Keep sampling" is on; then its mark
//! hotkey stays registered and a week-long run survives page switches and the tray.
//!
//! The page is a dashboard of small cards rather than a long scroll: a compact verdict, a
//! four-value live strip, the two counter tables side by side (with the values themselves
//! coloured by their threshold state, so no "signal when" column is needed), the top consumers,
//! the GPU engines and the marks. Each crossing is drawn as a line on its metric's sparkline,
//! and a mark lists the crossings in time order with the first one marked, plus whether frame
//! time rose with it. CPU performance and total CPU have no rows of their own: the signals and
//! marks still read them, and the live strip already shows CPU use.

use super::health::{self, app_groups, level_of, AppGroup, Level, CPU_LEVELS, DISK_LEVELS, GPU_LEVELS, MEMORY_LEVELS};
use super::kit;
use super::performance::bytes_pair;
use super::theme;
use super::widgets::{self, Button, ButtonSize, Icon, ScrollArea029 as _};
use super::{App, Device, FrameData, Page};
use crate::i18n::{t, td, tf};
use crate::metrics::diag::{self, Event, FrameShift, Metric, View};
use crate::metrics::Series;
use crate::process::{format_bytes, format_rate};
use crate::tray::{self, Shortcut};
use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Rect, Sense, Stroke};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

const GAP: f32 = 12.0;
const ROW_H: f32 = 26.0;
/// The part of a section card above its content: 18 px top padding plus the 22 px heading.
const CARD_HEAD: f32 = 40.0;
/// Matches the 18 px bottom padding `kit::section_card` leaves.
const CARD_PAD: f32 = 18.0;
/// Sparkline columns per metric, kept in step with the newest samples.
const SPARK_SAMPLES: usize = 240;
/// A mark chip in the marks card.
const CHIP_H: f32 = 26.0;
const CHIP_GAP: f32 = 8.0;
const CHIP_W: f32 = 168.0;
const CONSUMER_ROW_H: f32 = 28.0;
/// Below this width the paired cards stack.
const TWO_COL_MIN: f32 = 900.0;
/// One line of the live strip.
const LIVE_H: f32 = 100.0;

/// The spike rows the page draws. Total CPU and `% Processor Performance` stay sampled (the
/// signals, marks and the report use them) but have no chart row of their own.
const SPIKE_ROWS: [Metric; 9] = [
    Metric::FrameTimeMs,
    Metric::BusiestCorePct,
    Metric::ProcessorQueue,
    Metric::BusiestCorePerfPct,
    Metric::DpcPct,
    Metric::InterruptPct,
    Metric::DiskQueue,
    Metric::DiskTimePct,
    Metric::GpuPct,
];

/// The numbers the top-consumers card can be sorted by; clicking a heading selects one and
/// clicking it again turns the order around, as on the Summary page. Faults and commit change
/// are the default: CPU-first hides a kernel/IO process behind a busy 4% system app.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SortCol {
    Cpu,
    Commit,
    CommitDelta,
    #[default]
    Faults,
    WorkingSet,
    Disk,
    Gpu,
}

impl SortCol {
    fn title(self) -> &'static str {
        match self {
            SortCol::Cpu => "CPU",
            SortCol::Commit => "Commit",
            SortCol::CommitDelta => "\u{394} commit/s",
            SortCol::Faults => "Page faults/s",
            SortCol::WorkingSet => "Shared / private",
            SortCol::Disk => "Disk",
            SortCol::Gpu => "GPU",
        }
    }

    fn id(self) -> &'static str {
        match self {
            SortCol::Cpu => "cpu",
            SortCol::Commit => "commit",
            SortCol::CommitDelta => "commit-delta",
            SortCol::Faults => "faults",
            SortCol::WorkingSet => "working-set",
            SortCol::Disk => "disk",
            SortCol::Gpu => "gpu",
        }
    }

    /// The ordering value; `stats` carries the per-app deltas the process list itself does not
    /// have (it is a snapshot, not a rate).
    fn value(self, g: &AppGroup, stats: &HashMap<String, ConsumerStat>) -> f64 {
        match self {
            SortCol::Cpu => g.cpu as f64,
            SortCol::Commit => g.commit as f64,
            SortCol::CommitDelta => stats.get(&g.key).map_or(0.0, |s| s.commit_delta_bps),
            SortCol::Faults => stats.get(&g.key).map_or(0.0, |s| s.faults_per_s),
            // The private part is what the process owns; shared pages are counted again in
            // every process that maps them, so they make a poor ranking key.
            SortCol::WorkingSet => g.memory as f64,
            SortCol::Disk => g.io_bps,
            SortCol::Gpu => g.gpu as f64,
        }
    }
}

/// Per app, the two figures that need a previous snapshot: page faults and commit are
/// cumulative in each process row, so their change over time is what names the cause of a
/// paging spike.
#[derive(Clone, Copy, Debug, Default)]
struct ConsumerStat {
    faults_per_s: f64,
    /// Signed: a process can give memory back.
    commit_delta_bps: f64,
}

/// Page state, including the sampler while it runs.
pub struct DiagUi {
    pub sampler: Option<diag::Sampler>,
    pub view: Option<View>,
    series: Vec<Series>,
    pub selected_mark: Option<u64>,
    pub show_guide: bool,
    /// The hotkey field is waiting for keys.
    pub capturing: bool,
    pub hotkey_message: Option<String>,
    /// The hotkey string last given to Windows, so a refused key is not retried every frame.
    pub hotkey_attempt: Option<String>,
    /// PDH could not be opened (or the sampler thread could not start); the page offers Retry.
    pub failed: bool,
    /// Working set of the Memory Compression process, from the ordinary process list.
    compression: Option<u64>,
    compression_peak: u64,
    /// The app groups of the last ordinary sample, kept while the page is open: the card
    /// redraws at the fast sampler's cadence, the list changes only with the ordinary sample.
    groups: Vec<AppGroup>,
    groups_seq: Option<u64>,
    /// The top-consumers card's sort column and direction, and the name filter.
    consumer_sort: SortCol,
    consumer_asc: bool,
    consumer_filter: String,
    /// Per-app page-fault and commit change, rebuilt from consecutive process snapshots.
    consumer_stats: HashMap<String, ConsumerStat>,
    /// The previous cumulative (faults, commit) of each process, keyed by pid and start time so
    /// a reused pid does not look like a huge change.
    consumer_prev: HashMap<(u32, i64), (u32, u64)>,
    consumer_at: Option<Instant>,
    /// The "kept" count opens the alignment table, one row per mark.
    show_mark_table: bool,
}

impl Default for DiagUi {
    fn default() -> Self {
        Self {
            sampler: None,
            view: None,
            series: (0..Metric::COUNT).map(|_| Series::new(SPARK_SAMPLES)).collect(),
            selected_mark: None,
            show_guide: false,
            capturing: false,
            hotkey_message: None,
            hotkey_attempt: None,
            failed: false,
            compression: None,
            compression_peak: 0,
            groups: Vec::new(),
            groups_seq: None,
            consumer_sort: SortCol::default(),
            consumer_asc: false,
            consumer_filter: String::new(),
            consumer_stats: HashMap::new(),
            consumer_prev: HashMap::new(),
            consumer_at: None,
            // The alignment table is the answer the mark section exists for; it is open when
            // marks are kept, and the "kept" count closes it again.
            show_mark_table: true,
        }
    }
}

impl DiagUi {
    /// Starts or stops the sampler. `want`: the page is open or "Keep sampling" is on.
    pub fn ensure(&mut self, want: bool, interval_ms: u64) {
        if !want {
            self.sampler = None;
            self.view = None;
            self.failed = false;
            for s in &mut self.series {
                *s = Series::new(SPARK_SAMPLES);
            }
            return;
        }
        if self.sampler.is_none() && !self.failed {
            let interval = diag::nearest_interval(interval_ms);
            match diag::Sampler::start(interval) {
                Some(s) => self.sampler = Some(s),
                None => self.failed = true,
            }
        }
        if let Some(s) = &self.sampler {
            s.set_interval(diag::nearest_interval(interval_ms));
        }
    }

    /// Frees what the page keeps: the sampler and all its data unless `keep`, else only the
    /// page's copies (the runs and marks stay in the sampler).
    pub fn release(&mut self, keep: bool) {
        self.view = None;
        self.compression = None;
        self.compression_peak = 0;
        self.groups = Vec::new();
        self.groups_seq = None;
        self.consumer_stats.clear();
        self.consumer_prev.clear();
        self.consumer_at = None;
        for s in &mut self.series {
            *s = Series::new(SPARK_SAMPLES);
        }
        if !keep {
            self.sampler = None;
            self.failed = false;
            self.selected_mark = None;
            self.show_mark_table = false;
        }
    }

    /// Reads the newest sampler view when a new sample arrived.
    pub fn refresh_view(&mut self) -> bool {
        let Some(s) = &self.sampler else { return false };
        let seq = s.seq();
        if self.view.as_ref().is_some_and(|old| old.seq == seq) {
            return false;
        }
        let v = s.view();
        for m in Metric::ALL {
            // A fast metric's 240 samples are the last 48 s at 200 ms; showing it on the slow
            // ring would put four empty slots between every value.
            let spark = if m.is_fast() && v.split { &v.fast_spark } else { &v.spark };
            let dst = &mut self.series[m.index()];
            dst.values.clear();
            for sample in spark {
                dst.push(sample.get(m).unwrap_or(f32::NAN));
            }
        }
        self.view = Some(v);
        true
    }

    /// Adds a mark at the newest sample and selects it.
    pub fn mark_now(&mut self) -> Option<u64> {
        let (_, _, _, h, m, s) = crate::platform::local_time();
        let label = format!("{h:02}:{m:02}:{s:02}");
        let id = self.sampler.as_ref()?.mark(label)?;
        self.selected_mark = Some(id);
        Some(id)
    }

    /// Turns the cumulative page-fault and commit figures of two consecutive process snapshots
    /// into rates per app. A process that is new this snapshot gets no figure (its whole commit
    /// would otherwise read as a spike); one that left simply drops out.
    fn update_consumer_stats(&mut self, rows: &[crate::process::ProcessRow], show_self: bool) {
        let now = Instant::now();
        let dt = self.consumer_at.map_or(0.0, |at| now.duration_since(at).as_secs_f64());
        // A first snapshot, or a page that was away for minutes, has no honest rate.
        let dt = if (0.05..=10.0).contains(&dt) { dt } else { 0.0 };
        let me = std::process::id();
        let mut prev = HashMap::with_capacity(rows.len());
        let mut stats: HashMap<String, ConsumerStat> = HashMap::new();
        for r in rows {
            if r.pid == 0 || (!show_self && r.pid == me) {
                continue;
            }
            let key = (r.pid, r.create_time);
            if let Some(&(faults, commit)) = self.consumer_prev.get(&key) {
                if dt > 0.0 {
                    let e = stats.entry(r.name.to_lowercase()).or_default();
                    e.faults_per_s += r.page_faults.saturating_sub(faults) as f64 / dt;
                    e.commit_delta_bps += (r.commit as i64 - commit as i64) as f64 / dt;
                }
            }
            prev.insert(key, (r.page_faults, r.commit));
        }
        self.consumer_stats = stats;
        self.consumer_prev = prev;
        self.consumer_at = Some(now);
    }

    /// The Memory Compression process's working set (`Get-Process MemCompression`'s value), read
    /// from the ordinary process list rather than another counter.
    fn update_compression(&mut self, rows: &[crate::process::ProcessRow]) {
        let name = |n: &str| n.eq_ignore_ascii_case("Memory Compression") || n.eq_ignore_ascii_case("MemCompression") || n.eq_ignore_ascii_case("Memory_Compression");
        self.compression = rows.iter().find(|r| name(&r.name)).map(|r| r.working_set);
        if let Some(now) = self.compression {
            self.compression_peak = self.compression_peak.max(now);
        }
    }
}

/// What a click on the page asks for, applied after drawing.
#[derive(Default)]
struct Actions {
    mark: bool,
    copy: bool,
    clear: bool,
    retry: bool,
    interval: Option<u32>,
    keep: Option<bool>,
    hotkey_enabled: Option<bool>,
    start_capture: bool,
    guide: Option<bool>,
    select_mark: Option<u64>,
    /// Open Processes with this process selected.
    select_process: Option<(u32, i64)>,
}

impl App {
    /// The Diagnostics sampler's effective interval: game mode caps the fast sampler at 1 s.
    fn diag_interval_ms(&self) -> u32 {
        let configured = diag::nearest_interval(self.settings.diagnostics.sample_interval_ms as u64) as u32;
        if self.settings.general.game_mode { configured.max(1000) } else { configured }
    }

    /// Runs every frame before drawing: the sampler's life, the hotkey's registration, and the
    /// page's copy of the newest sample.
    pub fn sync_diagnostics(&mut self) {
        let active = self.page == Page::Diagnostics && !self.popout_only;
        // Opening a second PDH query on a cold process is slow (the counter cache is built the
        // first time); the ordinary sampler pays that once. Start the fast one after its first
        // sample, so the two do not serialize that cost.
        let system_sampled = self.last_seq > 0 || self.diag.sampler.is_some();
        let want = self.caps.diagnostics && system_sampled && (active || self.settings.diagnostics.keep_sampling);
        let configured = diag::nearest_interval(self.settings.diagnostics.sample_interval_ms as u64) as u32;
        if configured != self.settings.diagnostics.sample_interval_ms {
            self.settings.diagnostics.sample_interval_ms = configured;
            self.settings_dirty = true;
        }
        // Game mode: the 100–250 ms sampler is the most expensive thing TMOP does; 1 s is
        // enough while a game runs. The stored setting stays as the user set it.
        let interval = if self.settings.general.game_mode { configured.max(1000) } else { configured };
        self.diag.ensure(want, interval as u64);
        if active && self.diag.sampler.is_some() {
            self.diag.refresh_view();
        }
        self.sync_diag_hotkey();
    }

    fn sync_diag_hotkey(&mut self) {
        let d = &self.settings.diagnostics;
        let dead = self.diag.view.as_ref().is_some_and(|v| v.failed);
        let wanted = self.caps.diagnostics && self.diag.sampler.is_some() && !dead && d.hotkey_enabled && !self.diag.capturing;
        let shortcut = Shortcut::parse(&d.hotkey).filter(Shortcut::is_valid);
        let Some(s) = shortcut.filter(|_| wanted) else {
            if self.diag.hotkey_attempt.take().is_some() {
                let _ = self.tray_ui.register_mark(None);
            }
            if wanted && shortcut.is_none() && self.diag.hotkey_message.is_none() {
                self.diag.hotkey_message = Some(t("The mark hotkey is not a valid combination.").to_string());
            }
            return;
        };
        let key = s.to_setting();
        if self.diag.hotkey_attempt.as_deref() == Some(key.as_str()) {
            return;
        }
        self.diag.hotkey_attempt = Some(key);
        match self.tray_ui.register_mark(Some(&s)) {
            Ok(()) => self.diag.hotkey_message = None,
            Err(e) => self.diag.hotkey_message = Some(e),
        }
    }

    /// The mark hotkey, the "Mark now" button and a second start all land here.
    pub fn diag_mark(&mut self) {
        if let Some(_id) = self.diag.mark_now() {
            let (_, _, _, h, m, s) = crate::platform::local_time();
            self.status = tf("Marked at {}: 10 s before and after kept", &[&format!("{h:02}:{m:02}:{s:02}")]);
        } else if self.diag.sampler.is_none() {
            self.status = t("Nothing to mark: the diagnostics sampler is not running.").into();
        } else {
            self.status = t("Nothing to mark yet: the sampler has not published a sample.").into();
        }
    }

    fn start_diag_capture(&mut self) {
        // The old combination must let go, or Windows consumes it and the field never sees it.
        let _ = self.tray_ui.register_mark(None);
        self.diag.hotkey_attempt = None;
        self.diag.capturing = true;
        self.diag.hotkey_message = None;
    }

    /// Reads this frame's keys into the Diagnostics hotkey field.
    fn capture_diag_hotkey(&mut self, ctx: &egui::Context) {
        let press = ctx.input(|i| {
            i.events.iter().find_map(|e| match e {
                egui::Event::Key { key, pressed: true, modifiers, .. } => Some((*key, *modifiers)),
                _ => None,
            })
        });
        let Some((key, mods)) = press else { return };
        ctx.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Key { .. } | egui::Event::Text(_))));
        match Shortcut::capture(key, mods, tray::win_key_down()) {
            tray::Capture::Done(s) => {
                self.diag.capturing = false;
                self.settings.diagnostics.hotkey = s.to_setting();
                self.settings.diagnostics.hotkey_enabled = true;
                self.diag.hotkey_attempt = None;
                self.settings_dirty = true;
            }
            tray::Capture::Cancel => self.diag.capturing = false,
            tray::Capture::NeedsModifier => {
                self.diag.hotkey_message = Some(tf("{} alone is not a shortcut: hold Ctrl, Alt or the Windows key with it.", &[&key.name()]))
            }
            tray::Capture::Unsupported => {
                self.diag.hotkey_message = Some(tf("{} cannot be used. Use a letter, a digit, a function key or a key such as Home or Page Up.", &[&key.name()]))
            }
        }
    }

    fn apply_diag_actions(&mut self, a: Actions, ctx: &egui::Context) {
        if let Some(ms) = a.interval {
            self.settings.diagnostics.sample_interval_ms = ms;
            if let Some(s) = &self.diag.sampler {
                s.set_interval(ms as u64);
            }
            self.settings_dirty = true;
        }
        if let Some(on) = a.keep {
            self.settings.diagnostics.keep_sampling = on;
            self.settings_dirty = true;
        }
        if let Some(on) = a.hotkey_enabled {
            self.settings.diagnostics.hotkey_enabled = on;
            if !on {
                let _ = self.tray_ui.register_mark(None);
                self.diag.hotkey_attempt = None;
                self.diag.hotkey_message = None;
            }
            self.settings_dirty = true;
        }
        if a.start_capture {
            self.start_diag_capture();
        }
        if a.mark {
            self.diag_mark();
        }
        if a.copy {
            if let Some(v) = &self.diag.view {
                ctx.copy_text(diag::report_json(v));
                self.status = t("Diagnostics report copied").into();
            }
        }
        if a.clear {
            if let Some(s) = &self.diag.sampler {
                s.reset();
            }
            self.diag.view = None;
            self.diag.selected_mark = None;
            for s in &mut self.diag.series {
                *s = Series::new(SPARK_SAMPLES);
            }
            self.status = t("Diagnostics statistics cleared").into();
        }
        if a.retry {
            // A thread that failed inside Pdh::new has ended, but the Sampler object is still
            // there; drop it so the next pass starts a fresh one.
            self.diag.failed = false;
            self.diag.sampler = None;
            self.diag.view = None;
            self.diag.hotkey_message = None;
            self.diag.hotkey_attempt = None;
        }
        if let Some(on) = a.guide {
            self.diag.show_guide = on;
        }
        if let Some(id) = a.select_mark {
            self.diag.selected_mark = Some(id);
        }
        if let Some((pid, created)) = a.select_process {
            self.selected = Some((pid, created));
            self.page = Page::Processes;
        }
    }

    pub fn diagnostics_page(&mut self, ui: &mut egui::Ui, fd: &FrameData<'_>) {
        let pal = fd.pal;
        self.diag.update_compression(fd.rows);
        if self.diag.capturing {
            self.capture_diag_hotkey(ui.ctx());
        }
        // The top-consumers card wants the same averaged groups as Summary (and keeps its sticky
        // order): one app list, whichever page is open. The page redraws at the sampler's cadence,
        // so the groups are rebuilt only for a new ordinary sample.
        if self.diag.groups_seq != Some(fd.snap.seq) {
            self.diag.update_consumer_stats(fd.rows, fd.show_self);
            let raw = app_groups(fd.rows, fd.show_self);
            self.diag.groups = self.summary.steady.update(fd.snap.seq, raw);
            self.diag.groups_seq = Some(fd.snap.seq);
        }
        let groups = &self.diag.groups;
        // The card's list is sorted and filtered like Summary's top consumers; these local
        // copies change while the heading and search widgets are drawn and are stored back
        // after the frame. The order is rebuilt next frame, as on Summary.
        let mut filter = self.diag.consumer_filter.clone();
        let mut sort = self.diag.consumer_sort;
        let mut asc = self.diag.consumer_asc;
        let order = consumer_order(groups, &filter, sort, asc, &self.diag.consumer_stats);
        // The icons of the rows the card shows; the cache is asked here so the drawing closure
        // only reads them.
        let icons: Vec<Option<super::icons::IconSprite>> = order
            .iter()
            .take(8)
            .map(|g| g.icon.and_then(|i| fd.rows.get(i)).and_then(|r| self.icons.for_process(r.pid, r.path.as_deref())))
            .collect();
        let samples = self.diag.view.as_ref().map_or(0, sample_count);
        let secs = self.diag.view.as_ref().map_or(0.0, |v| v.latest.at);
        let view = self.diag.view.as_ref();
        let split = view.is_some_and(|v| v.split);
        let fast_samples = view.map_or(0, |v| Metric::ALL.iter().filter(|m| m.is_fast()).map(|m| v.stats[m.index()].count).max().unwrap_or(0));
        let every = interval_text(self.diag_interval_ms() as u64);
        let every = if self.settings.general.game_mode && self.settings.diagnostics.sample_interval_ms < 1000 {
            format!("{every} (game mode)")
        } else {
            every
        };
        let subtitle = if samples == 0 {
            tf("Every {} \u{b7} waiting for the first sample", &[&every])
        } else if split {
            tf("Every {} \u{b7} {} full + {} fast samples over {} s \u{b7} P99: {} s slow / {} s fast", &[
                &every,
                &samples,
                &fast_samples,
                &format!("{secs:.0}"),
                &format!("{:.0}", view.map_or(0.0, |v| v.ring_secs)),
                &format!("{:.0}", view.map_or(0.0, |v| v.fast_secs)),
            ])
        } else {
            tf("Every {} \u{b7} {} samples over {} s \u{b7} P99 of the last {} s", &[&every, &samples, &format!("{secs:.0}"), &format!("{:.0}", view.map_or(0.0, |v| v.ring_secs))])
        };
        let body = self.page_title(ui, &pal, crate::i18n::t("Diagnostics"), &subtitle);
        let mut act = Actions::default();
        // The count toggles this during the draw, so the table it opens is laid out in the
        // same frame instead of one repaint later.
        let mut show_marks = self.diag.show_mark_table;
        let right = self.diag_samples_right();
        ui.scope_builder(egui::UiBuilder::new().max_rect(body), |ui| {
            egui::ScrollArea::vertical().id_salt("diagnostics-scroll").auto_shrink([false, false]).show_029(ui, [false, true], |ui| {
                let top = ui.cursor().min;
                let w = ui.available_width();
                let mut y = top.y;
                y += self.diag_hero(ui, fd, top.x, y, w) + GAP;
                y += self.diag_live_strip(ui, fd, top.x, y, w) + GAP;
                y += self.diag_controls(ui, fd, top.x, y, w, &mut act) + GAP;
                let started = self.diag.view.as_ref().is_some_and(|v| v.started);
                if started {
                    let v = self.diag.view.as_ref().expect("started");
                    let compressed = self.diag.compression.map(|v| format_bytes(v as f64)).unwrap_or_else(|| "\u{2014}".into());
                    let peak = if self.diag.compression_peak > 0 { format_bytes(self.diag.compression_peak as f64) } else { "\u{2014}".into() };
                    let fact_a = tf("Committed {} of {} \u{b7} paging file {} \u{b7} compressed {} (peak {})", &[
                        &format_bytes(v.latest.commit_bytes),
                        &format_bytes(v.latest.commit_limit),
                        &value_text(v.latest.get(Metric::PagefilePct), Metric::PagefilePct),
                        &compressed,
                        &peak,
                    ]);
                    let fact_b = if v.split {
                        tf("Worst and hits run since the sampler started \u{b7} P99/P1 over {} s slow / {} s fast \u{b7} {} logical CPUs", &[&format!("{:.0}", v.ring_secs), &format!("{:.0}", v.fast_secs), &v.latest.logical])
                    } else {
                        tf("Worst and hits run since the sampler started \u{b7} P99/P1 over {} s \u{b7} {} logical CPUs", &[&format!("{:.0}", v.ring_secs), &v.latest.logical])
                    };
                    let gpu_fact = shared_gpu_text(fd);
                    let frame_fact = frame_text(v);
                    let fast_fact = if v.split {
                        t("Pages, DPC, interrupts and frame time are sampled every 200 ms; the other rows at the interval above.").to_string()
                    } else {
                        t("All rows are sampled at the interval above.").to_string()
                    };
                    let clock_fact = t("The two CPU frequency rows are % of the base clock (turbo can read 180%+), not utilization.").to_string();
                    let facts_a = [fact_a, gpu_fact, fast_fact];
                    let facts_b = [fact_b, frame_fact, clock_fact];
                    if w >= TWO_COL_MIN {
                        let lw = (w - GAP) * 0.5;
                        let ha = self.diag_metric_card(ui, fd, top.x, y, lw, t("A \u{b7} MEMORY CAPACITY"), &right, &Metric::MEMORY, v, &facts_a);
                        let hb = self.diag_metric_card(ui, fd, top.x + lw + GAP, y, w - lw - GAP, t("B \u{b7} SPIKE EVIDENCE"), &right, &SPIKE_ROWS, v, &facts_b);
                        y += ha.max(hb) + GAP;
                    } else {
                        y += self.diag_metric_card(ui, fd, top.x, y, w, t("A \u{b7} MEMORY CAPACITY"), &right, &Metric::MEMORY, v, &facts_a) + GAP;
                        y += self.diag_metric_card(ui, fd, top.x, y, w, t("B \u{b7} SPIKE EVIDENCE"), &right, &SPIKE_ROWS, v, &facts_b) + GAP;
                    }
                    if w >= TWO_COL_MIN {
                        let lw = (w - GAP) * 0.58;
                        let hc = Self::diag_consumers_card(ui, fd, top.x, y, lw, groups, &order, &icons, &mut sort, &mut asc, &mut filter, &mut act, &self.diag.consumer_stats);
                        let he = self.diag_engine_card(ui, fd, top.x + lw + GAP, y, w - lw - GAP, v);
                        y += hc.max(he) + GAP;
                    } else {
                        y += Self::diag_consumers_card(ui, fd, top.x, y, w, groups, &order, &icons, &mut sort, &mut asc, &mut filter, &mut act, &self.diag.consumer_stats) + GAP;
                        y += self.diag_engine_card(ui, fd, top.x, y, w, v) + GAP;
                    }
                    y += self.diag_marks_card(ui, fd, top.x, y, w, v, &mut act, &mut show_marks) + GAP;
                    if show_marks && !v.marks.is_empty() {
                        y += self.diag_mark_alignment(ui, fd, top.x, y, w, v, &mut act) + GAP;
                    }
                    if let Some(mark) = self.diag.selected_mark.and_then(|id| v.marks.iter().find(|m| m.id == id)) {
                        y += self.diag_mark_detail(ui, fd, top.x, y, w, mark, v) + GAP;
                    }
                    if !v.missing.is_empty() {
                        y += self.diag_missing_card(ui, fd, top.x, y, w, &v.missing) + GAP;
                    }
                } else {
                    // The process list is useful before the counters start, too.
                    y += Self::diag_consumers_card(ui, fd, top.x, y, w, groups, &order, &icons, &mut sort, &mut asc, &mut filter, &mut act, &self.diag.consumer_stats) + GAP;
                }
                if self.diag.show_guide {
                    y += self.diag_guide(ui, fd, top.x, y, w) + GAP;
                    y += self.diag_external(ui, fd, top.x, y, w) + GAP;
                }
                ui.allocate_rect(Rect::from_min_size(top, vec2(w, y - top.y)), Sense::hover());
            });
        });
        self.diag.consumer_filter = filter;
        self.diag.consumer_sort = sort;
        self.diag.consumer_asc = asc;
        self.diag.show_mark_table = show_marks;
        self.apply_diag_actions(act, ui.ctx());
        if self.diag.sampler.is_some() {
            // The fast tier is 5 Hz: redraw at that cadence so the 200 ms peaks are not shown
            // two seconds late. Game mode keeps the slower page cadence.
            let split = self.diag.view.as_ref().is_some_and(|v| v.split);
            let ms = if split && !self.settings.general.game_mode { diag::FAST_MS } else { self.diag_interval_ms() as u64 };
            ui.ctx().request_repaint_after(Duration::from_millis(ms));
        }
    }

    /// "12 samples - 34 s" for the two table cards.
    fn diag_samples_right(&self) -> String {
        let Some(v) = &self.diag.view else { return String::new() };
        if v.split {
            let fast = Metric::ALL.iter().filter(|m| m.is_fast()).map(|m| v.stats[m.index()].count).max().unwrap_or(0);
            tf("{} full + {} fast samples \u{b7} {} s run", &[&sample_count(v), &fast, &format!("{:.0}", v.latest.at)])
        } else {
            tf("{} samples \u{b7} {} s run", &[&sample_count(v), &format!("{:.0}", v.latest.at)])
        }
    }

    /// One of the two counter cards. The values carry the threshold state in their colour (white
    /// normal, yellow crossed at some point, red over the threshold now); the threshold itself is
    /// in the row's hover. A and B sit side by side on a wide page.
    #[allow(clippy::too_many_arguments)]
    fn diag_metric_card(&self, ui: &mut egui::Ui, fd: &FrameData<'_>, x: f32, y: f32, w: f32, title: &str, right: &str, metrics: &[Metric], v: &View, facts: &[String]) -> f32 {
        let pal = fd.pal;
        let status = theme::status(&pal);
        let fact_h = facts.len() as f32 * 19.0;
        let h = CARD_HEAD + fact_h + 18.0 + metrics.len() as f32 * ROW_H + CARD_PAD;
        let p = ui.painter().clone();
        let content = kit::section_card(&p, Rect::from_min_size(pos2(x, y), vec2(w, h)), &pal, title, right);
        let mut top = content.top();
        for (i, fact) in facts.iter().enumerate() {
            let y = top + i as f32 * 19.0;
            p.with_clip_rect(content).text(pos2(content.left(), y), Align2::LEFT_TOP, fact, theme::ui(11.0), pal.text_faint);
        }
        top += fact_h;
        let spark_w = (content.width() * 0.20).clamp(56.0, 200.0);
        let cw = content.width() - spark_w - 10.0;
        let label_w = cw * 0.36;
        let num_w = cw * 0.18;
        let hit_w = cw - label_w - 3.0 * num_w;
        let x_label = content.left();
        let x_now = x_label + label_w;
        let x_worst = x_now + num_w;
        let x_p = x_worst + num_w;
        let x_hit = x_p + num_w;
        let x_spark = content.left() + cw + 10.0;
        let head_y = top + 4.0;
        let head_font = theme::semibold(10.5);
        p.text(pos2(x_label + 11.0, head_y), Align2::LEFT_TOP, t("Metric"), head_font.clone(), pal.text_faint);
        for (x, label) in [(x_now, t("Now")), (x_worst, t("Worst")), (x_p, t("P99 / P1")), (x_hit, t("Hits"))] {
            p.text(pos2(x + num_w - 4.0, head_y), Align2::RIGHT_TOP, label, head_font.clone(), pal.text_faint);
        }
        let spark_head = Rect::from_min_size(pos2(x_spark, head_y), vec2(content.right() - x_spark, 12.0));
        let spark_label = if v.split {
            // The two rings cover very different spans; one "last 22" over both would be false
            // for the fast rows.
            tf("{} full \u{b7} {} fast", &[&v.spark.len(), &v.fast_spark.len()])
        } else {
            tf("Last {} samples", &[&v.spark.len()])
        };
        p.text(pos2(spark_head.right(), head_y), Align2::RIGHT_TOP, spark_label, head_font, pal.text_faint);
        top += 18.0;
        let logical = v.latest.logical;
        // The selected mark's 20 s are brighter on every sparkline, so the line the user is
        // reading in the mark detail stands out on the chart it came from.
        let focus = self.diag.selected_mark.and_then(|id| v.marks.iter().find(|mk| mk.id == id)).map(|mk| (mk.at - diag::PRE_SECS, mk.at + diag::POST_SECS));
        for m in metrics {
            let row = Rect::from_min_size(pos2(content.left(), top), vec2(content.width(), ROW_H));
            let cy = row.center().y;
            let stat = &v.stats[m.index()];
            let current = v.latest.get(*m);
            let cur_bad = current.is_some_and(|_| m.is_bad(&v.latest));
            let worst = if m.higher_is_worse() { stat.max_at.map(|_| stat.max) } else { stat.min_at.map(|_| stat.min) };
            let worst_at = if m.higher_is_worse() { stat.max_at } else { stat.min_at };
            let pct = if m.higher_is_worse() { v.p99[m.index()] } else { v.p1[m.index()] };
            let worst_bad = worst.is_some_and(|x| m.crosses(x, logical));
            let pct_bad = pct.is_some_and(|x| m.crosses(x, logical));
            let cur_color = match current {
                None => pal.text_faint,
                Some(_) if cur_bad => status.danger,
                Some(_) => pal.text,
            };
            let worst_color = if worst_bad { status.danger } else { pal.text_dim };
            let pct_color = if pct_bad { status.danger } else { pal.text_dim };
            let hit_color = if stat.bad == 0 { pal.text_faint } else if stat.last_bad.is_some_and(|at| v.latest.at - at <= 3.0) { status.danger } else { status.warn };
            let clip = p.with_clip_rect(Rect::from_min_max(pos2(row.left(), row.top()), pos2(row.right(), row.bottom())));
            // The stripe where the "signal when" column used to be: red over the threshold now,
            // yellow crossed during the run, a quiet bar when normal.
            let stripe = if cur_bad { status.danger } else if stat.bad > 0 { status.warn } else { theme::with_alpha(pal.text, 0.16) };
            p.rect_filled(Rect::from_min_size(pos2(row.left(), cy - 6.0), vec2(3.0, 12.0)), 1.5, stripe);
            let label = if m.is_fast() && v.split {
                tf("{} \u{b7} 200 ms", &[&t(m.label())])
            } else {
                t(m.label()).to_string()
            };
            clip.text(pos2(x_label + 11.0, cy), Align2::LEFT_CENTER, label, theme::ui(12.5), pal.text);
            clip.text(pos2(x_now + num_w - 4.0, cy), Align2::RIGHT_CENTER, current_text(v, *m), theme::mono_medium(12.0), cur_color);
            clip.text(pos2(x_worst + num_w - 4.0, cy), Align2::RIGHT_CENTER, value_text(worst, *m), theme::mono(12.0), worst_color);
            clip.text(pos2(x_p + num_w - 4.0, cy), Align2::RIGHT_CENTER, value_text(pct, *m), theme::mono(12.0), pct_color);
            clip.text(pos2(x_hit + hit_w - 4.0, cy), Align2::RIGHT_CENTER, format!("{}", stat.bad), theme::mono(12.0), hit_color);
            let spark = Rect::from_min_max(pos2(x_spark, cy - 7.0), pos2(content.right(), cy + 7.0));
            if spark.width() > 20.0 {
                let range = spark_range(fd, v, *m);
                widgets::sparkline_unsynced(&p, spark, &[(&self.diag.series[m.index()], metric_color(fd, *m), range)], 0.10);
                if let Some((first, last, left)) = spark_span(v, *m, spark.width()) {
                    diag_event_lines(&p, spark, first, last, left, &v.events, *m, focus, status.danger);
                }
            }
            p.line_segment([pos2(row.left(), row.bottom()), pos2(row.right(), row.bottom())], Stroke::new(1.0_f32, pal.row_rule()));
            // The value is on the row; the threshold, the times it happened and the event count
            // are a hover away.
            let resp = ui.interact(row, ui.scope_id().with(("diag-metric", m.key())), Sense::hover());
            let age = |at: Option<f32>| at.map(|at| format!("{:.1}", (v.latest.at - at).max(0.0))).unwrap_or_else(|| "\u{2014}".into());
            let mut text = tf("Signal when {}. Worst {} at {} s ago; last crossing {} s ago.", &[&t(m.threshold_text()), &value_text(worst, *m), &age(worst_at), &age(stat.last_bad)]);
            let events = v.events.iter().filter(|e| e.metric == *m).count();
            if events > 0 {
                text.push(' ');
                text.push_str(&tf("{} events in this run; the sparkline marks each start.", &[&events]));
            }
            if *m == Metric::FrameTimeMs {
                text.push(' ');
                let every = if v.split { diag::FAST_MS } else { v.interval_ms };
                text.push_str(&tf(
                    "The value is the worst DWM composition interval in the last {} ms, not a game's present time. Raw P99 {} over {} intervals, {} above 33 ms.",
                    &[&every, &format!("{:.1}", v.frame.p99_ms.unwrap_or(0.0)), &v.frame.total, &v.frame.bad],
                ));
            }
            resp.on_hover_text(text);
            top += ROW_H;
        }
        h
    }

    /// The GPU engine table: the per-engine figures Task Manager's total hides.
    fn diag_engine_card(&self, ui: &mut egui::Ui, fd: &FrameData<'_>, x: f32, y: f32, w: f32, v: &View) -> f32 {
        let pal = fd.pal;
        let rows = v.engines.len().min(8);
        let h = CARD_HEAD + 18.0 + rows.max(1) as f32 * ROW_H + CARD_PAD;
        let right = if v.engines.is_empty() { String::new() } else { tf("{} engines \u{b7} busiest first", &[&v.engines.len()]) };
        let p = ui.painter().clone();
        let content = kit::section_card(&p, Rect::from_min_size(pos2(x, y), vec2(w, h)), &pal, t("GPU ENGINES \u{b7} PER ENGINE, NOT A TOTAL"), &right);
        if v.engines.is_empty() {
            kit::empty_state(&p, Rect::from_min_size(content.min, vec2(content.width(), ROW_H)), &pal, t("No GPU Engine counters were reported."));
        } else {
            let (x_now, x_peak, x_age) = (content.left() + content.width() * 0.64, content.left() + content.width() * 0.80, content.left() + content.width() * 0.96);
            let cy = content.top() + 2.0;
            p.text(pos2(content.left(), cy), Align2::LEFT_TOP, t("Engine"), theme::semibold(10.5), pal.text_faint);
            p.text(pos2(x_now + 30.0, cy), Align2::RIGHT_TOP, t("Now"), theme::semibold(10.5), pal.text_faint);
            p.text(pos2(x_peak + 30.0, cy), Align2::RIGHT_TOP, t("Peak"), theme::semibold(10.5), pal.text_faint);
            p.text(pos2(x_age + 30.0, cy), Align2::RIGHT_TOP, t("Peak at"), theme::semibold(10.5), pal.text_faint);
            let mut yy = content.top() + 18.0;
            for (name, e) in v.engines.iter().take(8) {
                let row = Rect::from_min_size(pos2(content.left(), yy), vec2(content.width(), ROW_H));
                let clip = p.with_clip_rect(row);
                clip.text(pos2(content.left(), row.center().y), Align2::LEFT_CENTER, td(name), theme::mono(11.0), pal.text_dim);
                clip.text(pos2(x_now + 30.0, row.center().y), Align2::RIGHT_CENTER, format!("{:.0}%", e.current), theme::mono_medium(12.0), pal.text);
                let peak_bad = e.peak >= 99.0;
                clip.text(pos2(x_peak + 30.0, row.center().y), Align2::RIGHT_CENTER, format!("{:.0}%", e.peak), theme::mono(12.0), if peak_bad { theme::status(&pal).warn } else { pal.text_dim });
                let age = if v.latest.at > 0.0 { format!("{:.0}s", (v.latest.at - e.peak_at).max(0.0)) } else { "\u{2014}".into() };
                clip.text(pos2(x_age + 30.0, row.center().y), Align2::RIGHT_CENTER, age, theme::mono(10.5), pal.text_faint);
                p.line_segment([pos2(row.left(), row.bottom()), pos2(row.right(), row.bottom())], Stroke::new(1.0_f32, pal.row_rule()));
                ui.interact(row, ui.scope_id().with(("diag-engine", name)), Sense::hover())
                    .on_hover_text(tf("Peak {} reached {} s ago. 99% alone is normal for a game; read it with frame time.", &[&format!("{:.1}%", e.peak), &format!("{:.1}", (v.latest.at - e.peak_at).max(0.0))]));
                yy += ROW_H;
            }
        }
        h
    }

    /// The top apps, with the numbers a spike on this page is usually made of. A row opens the
    /// The top apps, with the numbers a spike on this page is usually made of. The numeric
    /// headings sort the list (a second click turns it around) and a name filter narrows it; a
    /// row opens the process in Processes. The averages come from Summary's steady list.
    #[allow(clippy::too_many_arguments)]
    fn diag_consumers_card(
        ui: &mut egui::Ui,
        fd: &FrameData<'_>,
        x: f32,
        y: f32,
        w: f32,
        groups: &[AppGroup],
        order: &[&AppGroup],
        icons: &[Option<super::icons::IconSprite>],
        sort: &mut SortCol,
        asc: &mut bool,
        filter: &mut String,
        act: &mut Actions,
        stats: &HashMap<String, ConsumerStat>,
    ) -> f32 {
        let pal = fd.pal;
        let status = theme::status(&pal);
        let shown = order.len().min(8);
        let h = CARD_HEAD + 18.0 + shown.max(1) as f32 * CONSUMER_ROW_H + CARD_PAD;
        let right = tf("{} / {} apps", &[&shown, &groups.len()]);
        let p = ui.painter().clone();
        let rect = Rect::from_min_size(pos2(x, y), vec2(w, h));
        let content = kit::section_card(&p, rect, &pal, t("Top consumers"), &right);
        // The name filter sits in the heading, left of the count.
        let count_w = widgets::text_width(&p, &right, theme::mono(12.0));
        let search_w = 170.0;
        let search_x = rect.right() - 22.0 - count_w - 10.0 - search_w;
        if search_x > content.left() + 70.0 {
            let search = Rect::from_min_size(pos2(search_x, rect.top() + 2.0), vec2(search_w, 36.0));
            kit::row_ui(ui, search, |ui| {
                widgets::search_box(ui, filter, t("Filter apps"), search_w, &pal);
            });
        }
        let (w_gpu, w_disk, w_ws, w_fault, w_delta, w_commit, w_cpu) = (44.0, 64.0, 108.0, 78.0, 74.0, 76.0, 88.0);
        let x_gpu = content.right();
        let x_disk = x_gpu - w_gpu;
        let x_ws = x_disk - w_disk;
        let x_fault = x_ws - w_ws;
        let x_delta = x_fault - w_fault;
        let x_commit = x_delta - w_delta;
        let x_cpu = x_commit - w_commit;
        let app_end = x_cpu - w_cpu;
        let head_y = content.top() + 2.0;
        let head_font = theme::semibold(10.5);
        p.text(pos2(content.left(), head_y), Align2::LEFT_TOP, t("App"), head_font.clone(), pal.text_faint);
        // The numeric headings sort the list; the active one shows its direction.
        for (col, x) in [
            (SortCol::Cpu, x_cpu),
            (SortCol::Commit, x_commit),
            (SortCol::CommitDelta, x_delta),
            (SortCol::Faults, x_fault),
            (SortCol::WorkingSet, x_ws),
            (SortCol::Disk, x_disk),
            (SortCol::Gpu, x_gpu),
        ] {
            let active = *sort == col;
            let label = if active { format!("{} {}", t(col.title()), if *asc { "\u{2191}" } else { "\u{2193}" }) } else { t(col.title()).to_string() };
            let tw = widgets::text_width(&p, &label, head_font.clone());
            let hr = Rect::from_min_size(pos2(x - tw - 6.0, head_y - 2.0), vec2(tw + 12.0, 18.0));
            let resp = ui.interact(hr, ui.scope_id().with(("diag-consumer-sort", col.id())), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
            let color = if active || resp.hovered() { pal.text_dim } else { pal.text_faint };
            p.text(pos2(x, head_y), Align2::RIGHT_TOP, label, head_font.clone(), color);
            if resp.clicked() {
                if active {
                    *asc = !*asc;
                } else {
                    *sort = col;
                    *asc = false;
                }
            }
        }
        let mut yy = content.top() + 18.0;
        if groups.is_empty() {
            kit::empty_state(&p, Rect::from_min_size(content.min, vec2(content.width(), CONSUMER_ROW_H)), &pal, t("No processes"));
        } else if order.is_empty() {
            kit::empty_state(&p, Rect::from_min_size(content.min, vec2(content.width(), CONSUMER_ROW_H)), &pal, t("No matching apps"));
        }
        for (i, g) in order.iter().take(8).enumerate() {
            let row = Rect::from_min_size(pos2(content.left(), yy), vec2(content.width(), CONSUMER_ROW_H));
            let resp = ui.interact(row, ui.scope_id().with(("diag-consumer", &g.key)), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
            if resp.hovered() {
                p.rect_filled(row, 4.0, pal.hover);
            }
            p.line_segment([pos2(row.left(), row.bottom()), pos2(row.right(), row.bottom())], Stroke::new(1.0_f32, pal.row_rule()));
            let cy = row.center().y;
            let tex = icons.get(i).copied().flatten();
            let icon_rect = Rect::from_center_size(pos2(row.left() + 10.0, cy), vec2(20.0, 20.0));
            if g.system && tex.is_none() {
                p.rect_filled(icon_rect, 4.0, pal.raise(0.08));
            }
            widgets::icon_box(&p, icon_rect, &pal, tex, g.name.chars().next().unwrap_or('?'));
            let sub = if g.count == 1 { t("1 process").to_string() } else { tf("{} processes", &[&g.count]) };
            let sub_w = widgets::text_width(&p, &sub, theme::ui(10.5));
            let name = widgets::text_fit(&p, pos2(row.left() + 24.0, cy), Align2::LEFT_CENTER, &g.name, theme::semibold(12.5), pal.text, (app_end - row.left() - 24.0 - sub_w - 10.0).max(30.0));
            p.text(pos2(name.right() + 6.0, cy), Align2::LEFT_CENTER, sub, theme::ui(10.5), pal.text_faint);
            // CPU: share of the current total, with a bar; the number turns yellow when it is
            // taking most of the machine.
            let cpu_color = if g.cpu >= 50.0 { status.warn } else { pal.text_table() };
            let tr = p.text(pos2(x_cpu, cy), Align2::RIGHT_CENTER, health::cpu_text(g.cpu), theme::mono(11.5), cpu_color);
            let share = (g.cpu / fd.snap.cpu.total_pct.max(g.cpu).max(0.1)).clamp(0.0, 1.0);
            widgets::bar(&p, Rect::from_min_size(pos2((tr.left() - 8.0 - 36.0).max(app_end + 4.0), cy - 1.5), vec2(36.0, 3.0)), share, pal.accent);
            let stat = stats.get(&g.key).copied().unwrap_or_default();
            p.text(pos2(x_commit, cy), Align2::RIGHT_CENTER, compact_bytes(g.commit), theme::mono(11.5), pal.text_table());
            let delta = signed_rate(stat.commit_delta_bps);
            let delta_color = if stat.commit_delta_bps >= 10.0 * 1024.0 * 1024.0 { status.warn } else if stat.commit_delta_bps.abs() < 0.5 { pal.text_faint } else { pal.text_table() };
            p.text(pos2(x_delta, cy), Align2::RIGHT_CENTER, delta, theme::mono(11.5), delta_color);
            let faults = if stat.faults_per_s >= 0.5 { count_rate(stat.faults_per_s) } else { "\u{2014}".to_string() };
            let fault_color = if stat.faults_per_s >= 1000.0 { status.danger } else if stat.faults_per_s >= 100.0 { status.warn } else if stat.faults_per_s >= 0.5 { pal.text_table() } else { pal.text_faint };
            p.text(pos2(x_fault, cy), Align2::RIGHT_CENTER, faults, theme::mono(11.5), fault_color);
            let shared = g.working_set.saturating_sub(g.memory);
            let ws = format!("{}/{}", compact_bytes(shared), compact_bytes(g.memory));
            p.text(pos2(x_ws, cy), Align2::RIGHT_CENTER, ws, theme::mono(11.5), pal.text_dim);
            // The cell is 64 px: "209.0 KB/s" does not fit and would run into the shared /
            // private column, so the disk rate is compact here (the hover has the exact figure).
            let disk = if g.io_bps >= 1.0 { format!("{}/s", compact_bytes(g.io_bps as u64)) } else { "\u{2014}".to_string() };
            p.text(pos2(x_disk, cy), Align2::RIGHT_CENTER, disk, theme::mono(11.5), if g.io_bps >= 1.0 { pal.text_table() } else { pal.text_faint });
            let gpu = if g.gpu >= 0.05 { format!("{:.0}%", g.gpu) } else { "\u{2014}".to_string() };
            p.text(pos2(x_gpu, cy), Align2::RIGHT_CENTER, gpu, theme::mono(11.5), if g.gpu >= 0.05 { pal.text_table() } else { pal.text_faint });
            if resp.clicked() {
                if let Some(r) = fd.rows.get(g.top) {
                    act.select_process = Some((r.pid, r.create_time));
                }
            }
            let hover = tf(
                "Click to open {} in Processes. Commit {} (\u{394} {}/s) \u{b7} page faults {}/s \u{b7} working set {} shared, {} private \u{b7} disk {}.",
                &[
                    &g.name,
                    &format_bytes(g.commit as f64),
                    &signed_rate(stat.commit_delta_bps),
                    &format!("{:.0}", stat.faults_per_s),
                    &format_bytes(shared as f64),
                    &format_bytes(g.memory as f64),
                    &format_rate(g.io_bps),
                ],
            );
            resp.on_hover_text(hover);
            yy += CONSUMER_ROW_H;
        }
        h
    }

    /// The marks as compact chips; a click shows the 10 s around that moment below. The buttons
    /// on the heading are the page's actions: mark now, copy the report, clear the run.
    #[allow(clippy::too_many_arguments)]
    fn diag_marks_card(&self, ui: &mut egui::Ui, fd: &FrameData<'_>, x: f32, y: f32, w: f32, v: &View, act: &mut Actions, show_table: &mut bool) -> f32 {
        let pal = fd.pal;
        let n = v.marks.len();
        let cols = (((w - 44.0 + CHIP_GAP) / (CHIP_W + CHIP_GAP)).floor() as usize).max(1);
        let rows = n.div_ceil(cols).max(1);
        let h = CARD_HEAD + rows as f32 * CHIP_H + (rows - 1) as f32 * CHIP_GAP + CARD_PAD;
        let p = ui.painter().clone();
        let rect = Rect::from_min_size(pos2(x, y), vec2(w, h));
        let content = kit::section_card(&p, rect, &pal, t("MARKS \u{b7} 10 S BEFORE / 10 S AFTER"), "");
        let title_w = kit::section_title_width(&p, crate::i18n::t("MARKS \u{b7} 10 S BEFORE / 10 S AFTER"));
        let count = tf("{} / {} kept", &[&n, &diag::MAX_MARKS]);
        let arrow = if *show_table { "\u{25be}" } else { "\u{25b8}" };
        let count_text = format!("{count} {arrow}");
        let count_pos = pos2(rect.left() + 22.0 + title_w + 12.0, rect.top() + 18.0);
        // A real ghost button, not a strip of hover: the count is the way into the alignment
        // table, and a 26 px hit box around tiny text is a poor target.
        let count_rect = Rect::from_min_size(pos2((count_pos.x - 8.0).max(rect.left() + 22.0 + title_w + 4.0), rect.top() + 8.0), vec2(240.0, 28.0));
        let mut count_resp = None;
        ui.scope_builder(egui::UiBuilder::new().max_rect(count_rect).layout(egui::Layout::left_to_right(egui::Align::Center)), |ui| {
            let resp = Button::ghost(&count_text).size(ButtonSize::Compact).show(ui, &pal);
            if resp.clicked() {
                *show_table = !*show_table;
            }
            count_resp = Some(resp);
        });
        if let Some(resp) = count_resp {
            resp.on_hover_text(t("Open every mark's alignment: first line, frame time and verdict."));
        }
        let actions = Rect::from_min_max(pos2((rect.right() - 22.0 - 290.0).max(rect.left() + 22.0 + title_w + 80.0), rect.top() + 7.0), pos2(rect.right() - 20.0, rect.top() + 35.0));
        ui.scope_builder(egui::UiBuilder::new().max_rect(actions).layout(egui::Layout::right_to_left(egui::Align::Center)), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if Button::ghost(t("Clear")).size(ButtonSize::Compact).show(ui, &pal).clicked() {
                act.clear = true;
            }
            if Button::ghost(t("Copy report")).size(ButtonSize::Compact).show(ui, &pal).clicked() {
                act.copy = true;
            }
            if Button::primary(t("Mark now")).size(ButtonSize::Compact).show(ui, &pal).clicked() {
                act.mark = true;
            }
        });
        if n == 0 {
            kit::empty_state(&p, Rect::from_min_size(content.min, vec2(content.width(), CHIP_H)), &pal, t("Press the mark hotkey at the moment it hitches: the 10 s before and after are kept."));
            return h;
        }
        for (i, mark) in v.marks.iter().rev().enumerate() {
            let (col, row) = (i % cols, i / cols);
            let r = Rect::from_min_size(pos2(content.left() + col as f32 * (CHIP_W + CHIP_GAP), content.top() + row as f32 * (CHIP_H + CHIP_GAP)), vec2(CHIP_W, CHIP_H));
            let id = ui.scope_id().with(("diag-mark", mark.id));
            let resp = ui.interact(r, id, Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
            if self.diag.selected_mark == Some(mark.id) {
                p.rect_filled(r, 6.0, pal.selection);
            } else if resp.hovered() {
                p.rect_filled(r, 6.0, pal.hover);
            } else {
                p.rect_filled(r, 6.0, pal.raise(0.03));
            }
            let color = if mark.pending { theme::status(&pal).warn } else { pal.ok };
            p.circle_filled(pos2(r.left() + 12.0, r.center().y), 3.4, color);
            p.text(pos2(r.left() + 22.0, r.center().y), Align2::LEFT_CENTER, &mark.label, theme::mono_medium(12.0), pal.text);
            let count = mark.samples.len() + mark.fast.len();
            let trailing = if mark.pending { t("capturing\u{2026}").to_string() } else { format!("{} \u{b7} \u{2713}", count) };
            p.text(pos2(r.right() - 10.0, r.center().y), Align2::RIGHT_CENTER, trailing, theme::mono(10.5), color);
            let resp = resp.on_hover_text(tf("\u{b1}10 s \u{b7} {} samples", &[&count]));
            if resp.clicked() {
                act.select_mark = Some(mark.id);
            }
        }
        h
    }

    /// One mark, read the way the advice says: frame time first, then the event stream in time
    /// order with the first line marked, then the per-metric table for the figures behind it.
    #[allow(clippy::too_many_arguments)]
    fn diag_mark_detail(&self, ui: &mut egui::Ui, fd: &FrameData<'_>, x: f32, y: f32, w: f32, mark: &diag::Mark, v: &View) -> f32 {
        let pal = fd.pal;
        let status = theme::status(&pal);
        let events = diag::mark_events(&v.events, mark);
        let shift = diag::frame_shift(mark);
        let mut rows: Vec<_> = diag::mark_rows(mark).into_iter().filter(|r| r.bad > 0).collect();
        rows.sort_by(|a, b| match (a.first_bad, b.first_bad) {
            (Some(a), Some(b)) => a.total_cmp(&b),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        });
        let (line1, line2) = mark_verdict(&events, &shift, mark);
        let tone = if !shift.flat && shift.sampled {
            status.danger
        } else if events.is_empty() {
            pal.text_dim
        } else {
            status.warn
        };
        let line3 = frame_line(&shift);
        let line4 = at_mark_line(mark);
        let text_h = 76.0;
        let shown_events = events.len().min(10);
        let event_h = 18.0 + shown_events as f32 * 24.0 + if events.is_empty() { 24.0 } else { 0.0 } + if events.len() > 10 { 18.0 } else { 0.0 };
        let table_h = if rows.is_empty() { 0.0 } else { 40.0 + rows.len() as f32 * 24.0 };
        let gap = if table_h > 0.0 { 8.0 } else { 0.0 };
        let h = CARD_HEAD + text_h + event_h + gap + table_h + CARD_PAD;
        let p = ui.painter().clone();
        let content = kit::section_card(&p, Rect::from_min_size(pos2(x, y), vec2(w, h)), &pal, t("MARK DETAIL"), &mark.label);
        let clip = p.with_clip_rect(content);
        clip.text(pos2(content.left(), content.top()), Align2::LEFT_TOP, line1, theme::ui(12.5), tone);
        clip.text(pos2(content.left(), content.top() + 19.0), Align2::LEFT_TOP, line2, theme::ui(11.0), pal.text_faint);
        clip.text(pos2(content.left(), content.top() + 38.0), Align2::LEFT_TOP, line3, theme::ui(11.0), pal.text_dim);
        clip.text(pos2(content.left(), content.top() + 57.0), Align2::LEFT_TOP, line4, theme::ui(11.0), pal.text_dim);

        let mut yy = content.top() + text_h;
        p.text(pos2(content.left(), yy), Align2::LEFT_TOP, t("EVENT STREAM \u{b7} \u{b1}10 S \u{b7} FIRST LINE FIRST"), theme::semibold(10.5), pal.text_faint);
        yy += 18.0;
        let time_w = 78.0;
        let event_w = (content.width() * 0.30).max(170.0);
        let peak_w = 92.0;
        let samples_w = 64.0;
        let x_time = content.left();
        let x_event = x_time + time_w;
        let x_peak = x_event + event_w;
        let x_samples = x_peak + peak_w;
        let x_fg = x_samples + samples_w;
        p.text(pos2(x_time, yy), Align2::LEFT_TOP, t("At"), theme::semibold(10.5), pal.text_faint);
        p.text(pos2(x_event, yy), Align2::LEFT_TOP, t("Event"), theme::semibold(10.5), pal.text_faint);
        p.text(pos2(x_peak + peak_w - 4.0, yy), Align2::RIGHT_TOP, t("Peak"), theme::semibold(10.5), pal.text_faint);
        p.text(pos2(x_samples + samples_w - 4.0, yy), Align2::RIGHT_TOP, t("Samples"), theme::semibold(10.5), pal.text_faint);
        p.text(pos2(x_fg, yy), Align2::LEFT_TOP, t("Foreground"), theme::semibold(10.5), pal.text_faint);
        yy += 18.0;
        if events.is_empty() {
            kit::empty_state(&p, Rect::from_min_size(pos2(content.left(), yy), vec2(content.width(), 24.0)), &pal, t("No threshold event in this window."));
            yy += 24.0;
        } else {
            for (i, e) in events.iter().take(10).enumerate() {
                let row = Rect::from_min_size(pos2(content.left(), yy), vec2(content.width(), 24.0));
                if i == 0 {
                    p.rect_filled(row, 3.0, theme::with_alpha(status.danger, 0.07));
                    p.rect_filled(Rect::from_min_size(pos2(row.left(), row.top() + 3.0), vec2(3.0, 18.0)), 1.5, status.danger);
                }
                let c = p.with_clip_rect(row);
                let first = i == 0;
                c.text(pos2(x_time + if first { 9.0 } else { 6.0 }, row.center().y), Align2::LEFT_CENTER, offset_text(e.start - mark.at), theme::mono(11.0), if first { status.danger } else { pal.text_dim });
                let name = t(e.metric.label());
                c.text(pos2(x_event, row.center().y), Align2::LEFT_CENTER, name, theme::ui(12.0), if first { pal.text } else { pal.text_dim });
                c.text(pos2(x_peak + peak_w - 4.0, row.center().y), Align2::RIGHT_CENTER, e.metric.format(e.peak), theme::mono(11.5), if first { status.danger } else { status.warn });
                c.text(pos2(x_samples + samples_w - 4.0, row.center().y), Align2::RIGHT_CENTER, format!("{}", e.samples), theme::mono(11.0), pal.text_dim);
                let fg = e.fg_label();
                widgets::text_fit(&p, pos2(x_fg, row.center().y), Align2::LEFT_CENTER, if fg.is_empty() { "\u{2014}" } else { &fg }, theme::ui(11.0), pal.text_faint, (row.right() - x_fg).max(20.0));
                p.line_segment([pos2(row.left(), row.bottom()), pos2(row.right(), row.bottom())], Stroke::new(1.0_f32, pal.row_rule()));
                let hover = tf(
                    "{} at {} s, ended {} s ({} samples){} \u{b7} {} \u{b7} {}",
                    &[
                        &name,
                        &format!("{:+.1}", e.start - mark.at),
                        &format!("{:+.1}", e.end - mark.at),
                        &e.samples,
                        &if e.ongoing { t(" (still crossing)").to_string() } else { String::new() },
                        &t(e.metric.threshold_text()),
                        &if fg.is_empty() { "\u{2014}".to_string() } else { fg },
                    ],
                );
                ui.interact(row, ui.scope_id().with(("diag-mark-event", mark.id, i)), Sense::hover()).on_hover_text(hover);
                yy += 24.0;
            }
            if events.len() > 10 {
                p.text(pos2(content.left(), yy), Align2::LEFT_TOP, tf("{} more events in this window; Copy report has them all.", &[&(events.len() - 10)]), theme::ui(11.0), pal.text_faint);
                yy += 18.0;
            }
        }
        if rows.is_empty() {
            return h;
        }
        yy += 8.0;
        p.text(pos2(content.left(), yy), Align2::LEFT_TOP, t("THRESHOLDS IN THIS WINDOW \u{b7} BEFORE / AT / PEAK / FIRST"), theme::semibold(10.5), pal.text_faint);
        yy += 22.0;
        let (label_w, num_w, first_w, hit_w) = (content.width() * 0.27, content.width() * 0.145, content.width() * 0.15, content.width() * 0.075);
        let x_before = content.left() + label_w;
        let x_at = x_before + num_w;
        let x_peak = x_at + num_w;
        let x_first = x_peak + num_w;
        let x_hit = x_first + first_w;
        let head_font = theme::semibold(10.5);
        p.text(pos2(content.left(), yy), Align2::LEFT_TOP, t("Metric"), head_font.clone(), pal.text_faint);
        for (x, label) in [(x_before, t("10 s before")), (x_at, t("At mark")), (x_peak, t("Worst")), (x_first, t("First crossing")), (x_hit, t("Hits"))] {
            let w_col = if x == x_before || x == x_first { first_w } else if x == x_hit { hit_w } else { num_w };
            p.text(pos2(x + w_col - 4.0, yy), Align2::RIGHT_TOP, label, head_font.clone(), pal.text_faint);
        }
        yy += 18.0;
        for r in &rows {
            let row = Rect::from_min_size(pos2(content.left(), yy), vec2(content.width(), 24.0));
            let clip = p.with_clip_rect(row);
            clip.text(pos2(content.left(), row.center().y), Align2::LEFT_CENTER, t(r.metric.label()), theme::ui(12.0), pal.text_dim);
            clip.text(pos2(x_before + num_w - 4.0, row.center().y), Align2::RIGHT_CENTER, value_text(r.before, r.metric), theme::mono(11.5), pal.text_faint);
            clip.text(pos2(x_at + num_w - 4.0, row.center().y), Align2::RIGHT_CENTER, value_text(r.at_mark, r.metric), theme::mono(11.5), pal.text);
            clip.text(pos2(x_peak + num_w - 4.0, row.center().y), Align2::RIGHT_CENTER, value_text(r.worst, r.metric), theme::mono(11.5), status.warn);
            let (first_text, first_color) = match r.first_bad {
                Some(o) => (format!("{o:+.1} s"), status.danger),
                None => ("\u{2014}".into(), pal.text_faint),
            };
            clip.text(pos2(x_first + first_w - 4.0, row.center().y), Align2::RIGHT_CENTER, first_text, theme::mono(11.5), first_color);
            clip.text(pos2(x_hit + hit_w - 4.0, row.center().y), Align2::RIGHT_CENTER, format!("{}", r.bad), theme::mono(11.5), status.warn);
            p.line_segment([pos2(row.left(), row.bottom()), pos2(row.right(), row.bottom())], Stroke::new(1.0_f32, pal.row_rule()));
            yy += 24.0;
        }
        h
    }

    /// One row per kept mark: its first line, frame time at the mark versus the 10 s before,
    /// and the verdict that follows from the two. Clicking a row opens the full detail above.
    #[allow(clippy::too_many_arguments)]
    fn diag_mark_alignment(&self, ui: &mut egui::Ui, fd: &FrameData<'_>, x: f32, y: f32, w: f32, v: &View, act: &mut Actions) -> f32 {
        let pal = fd.pal;
        let status = theme::status(&pal);
        let n = v.marks.len();
        let h = CARD_HEAD + 18.0 + n as f32 * 24.0 + CARD_PAD;
        let p = ui.painter().clone();
        let content = kit::section_card(&p, Rect::from_min_size(pos2(x, y), vec2(w, h)), &pal, t("MARK ALIGNMENT \u{b7} ONE ROW PER MARK"), &tf("{} marks", &[&n]));
        let time_w = 76.0;
        let first_w = (content.width() * 0.30).max(200.0);
        let frame_w = 132.0;
        let x_time = content.left();
        let x_first = x_time + time_w;
        let x_frame = x_first + first_w;
        let x_verdict = x_frame + frame_w;
        let head_font = theme::semibold(10.5);
        p.text(pos2(x_time, content.top()), Align2::LEFT_TOP, t("Mark"), head_font.clone(), pal.text_faint);
        p.text(pos2(x_first, content.top()), Align2::LEFT_TOP, t("First line"), head_font.clone(), pal.text_faint);
        p.text(pos2(x_frame, content.top()), Align2::LEFT_TOP, t("\u{b1}200 ms / 10 s mean"), head_font.clone(), pal.text_faint);
        p.text(pos2(x_verdict, content.top()), Align2::LEFT_TOP, t("Verdict"), head_font.clone(), pal.text_faint);
        let mut yy = content.top() + 18.0;
        for mark in v.marks.iter().rev() {
            let events = diag::mark_events(&v.events, mark);
            let shift = diag::frame_shift(mark);
            let (verdict, hint) = mark_verdict(&events, &shift, mark);
            let short = mark_verdict_short(&events, &shift, mark);
            let first = events.first().map_or_else(|| "\u{2014}".to_string(), |e| format!("{} {}", t(e.metric.label()), offset_text(e.start - mark.at)));
            let frame = if shift.sampled {
                format!("{} / {} ms", opt_ms(shift.near_ms), opt_ms(shift.before_ms))
            } else {
                "\u{2014}".to_string()
            };
            let row = Rect::from_min_size(pos2(content.left(), yy), vec2(content.width(), 24.0));
            let resp = ui.interact(row, ui.scope_id().with(("diag-mark-row", mark.id)), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
            if self.diag.selected_mark == Some(mark.id) {
                p.rect_filled(row, 3.0, pal.selection);
            } else if resp.hovered() {
                p.rect_filled(row, 3.0, pal.hover);
            }
            let c = p.with_clip_rect(row);
            c.text(pos2(x_time, row.center().y), Align2::LEFT_CENTER, &mark.label, theme::mono(11.5), pal.text);
            c.text(pos2(x_first, row.center().y), Align2::LEFT_CENTER, first, theme::ui(11.5), pal.text_dim);
            c.text(pos2(x_frame, row.center().y), Align2::LEFT_CENTER, frame, theme::mono(11.5), if shift.flat { pal.text_faint } else { status.warn });
            c.text(pos2(x_verdict, row.center().y), Align2::LEFT_CENTER, short, theme::ui(11.5), if !shift.flat && shift.sampled { status.danger } else { pal.text_faint });
            p.line_segment([pos2(row.left(), row.bottom()), pos2(row.right(), row.bottom())], Stroke::new(1.0_f32, pal.row_rule()));
            if resp.clicked() {
                act.select_mark = Some(mark.id);
            }
            resp.on_hover_text(format!("{verdict} {hint}"));
            yy += 24.0;
        }
        h
    }

    fn diag_missing_card(&self, ui: &mut egui::Ui, fd: &FrameData<'_>, x: f32, y: f32, w: f32, missing: &[&'static str]) -> f32 {
        let pal = fd.pal;
        let h = CARD_HEAD + 10.0 + missing.len() as f32 * 16.0 + CARD_PAD;
        let p = ui.painter().clone();
        let content = kit::section_card(&p, Rect::from_min_size(pos2(x, y), vec2(w, h)), &pal, t("COUNTERS THIS MACHINE DOES NOT HAVE"), &tf("{} missing", &[&missing.len()]));
        p.with_clip_rect(content).text(pos2(content.left(), content.top()), Align2::LEFT_TOP, t("Windows or the driver did not register these PDH counters; their rows stay empty."), theme::ui(11.0), pal.text_faint);
        let mut yy = content.top() + 18.0;
        for path in missing {
            p.with_clip_rect(content).text(pos2(content.left(), yy), Align2::LEFT_TOP, *path, theme::mono(10.5), pal.text_dim);
            yy += 16.0;
        }
        h
    }

    fn diag_guide(&self, ui: &mut egui::Ui, fd: &FrameData<'_>, x: f32, y: f32, w: f32) -> f32 {
        let pal = fd.pal;
        let rows = [
            (t("Pages read back / paging file rises first"), t("Swapping"), t("Add 32 GB first; 64 GB only if the commit limit stays pinned.")),
            (t("Frame time rises with paging first"), t("Memory / shared GPU path"), t("Check the shared GPU cap and browser hardware acceleration; more RAM only if page-ins lead.")),
            (t("Disk queue and disk busy rise together"), t("I/O contention"), t("Move the heavy folder (game, build, target/) to another SSD.")),
            (t("DPC / interrupt time rises"), t("A driver owns the kernel"), t("WPR/WPA or LatencyMon names the .sys; a faster GPU will not help.")),
            (t("Frame time rises, DPC or interrupt first"), t("Decode or driver path"), t("WPR/LatencyMon names the .sys; check the video-decode engine at the hitch.")),
            (t("CPU clock drops below base while busy"), t("Power/thermal limit"), t("Cooling first, then PL1/PL2. This is where the 125 W question matters.")),
            (t("One logical CPU pinned at \u{2265}95%"), t("Single-thread limit"), t("Find the process/thread, cap the frame rate; more cores usually do not help.")),
            (t("Processor queue above the core count"), t("All cores saturated"), t("Find the process or reduce parallel jobs; a runaway service can do it too.")),
            (t("Counters cross, frame time stays flat"), t("Background noise"), t("Do not chase this crossing: it did not reach a composition frame.")),
            (t("All of these flat, only frame time spikes"), t("Peripheral / compositor"), t("Mouse on another port, one refresh rate, try HAGS and overlays off.")),
        ];
        let h = CARD_HEAD + 18.0 + rows.len() as f32 * 44.0 + CARD_PAD;
        let p = ui.painter().clone();
        let content = kit::section_card(&p, Rect::from_min_size(pos2(x, y), vec2(w, h)), &pal, t("HOW TO READ THIS"), "");
        p.text(pos2(content.left(), content.top()), Align2::LEFT_TOP, t("Signal"), theme::semibold(10.5), pal.text_faint);
        p.text(pos2(content.left() + content.width() * 0.46, content.top()), Align2::LEFT_TOP, t("Conclusion"), theme::semibold(10.5), pal.text_faint);
        p.text(pos2(content.left() + content.width() * 0.62, content.top()), Align2::LEFT_TOP, t("What to do"), theme::semibold(10.5), pal.text_faint);
        let mut yy = content.top() + 18.0;
        for (signal, conclusion, action) in rows {
            let row = Rect::from_min_size(pos2(content.left(), yy), vec2(content.width(), 44.0));
            let clip = p.with_clip_rect(row);
            clip.text(pos2(content.left(), row.top() + 4.0), Align2::LEFT_TOP, signal, theme::ui(11.5), pal.text);
            clip.text(pos2(content.left() + content.width() * 0.46, row.top() + 4.0), Align2::LEFT_TOP, conclusion, theme::ui(11.5), pal.text_dim);
            clip.text(pos2(content.left() + content.width() * 0.62, row.top() + 4.0), Align2::LEFT_TOP, action, theme::ui(11.0), pal.text_dim);
            p.line_segment([pos2(row.left(), row.bottom()), pos2(row.right(), row.bottom())], Stroke::new(1.0_f32, pal.row_rule()));
            yy += 44.0;
        }
        h
    }

    fn diag_external(&self, ui: &mut egui::Ui, fd: &FrameData<'_>, x: f32, y: f32, w: f32) -> f32 {
        let pal = fd.pal;
        let h = CARD_HEAD + 34.0 + 64.0 + 30.0 + CARD_PAD;
        let p = ui.painter().clone();
        let content = kit::section_card(&p, Rect::from_min_size(pos2(x, y), vec2(w, h)), &pal, t("WHAT THIS CANNOT SEE"), "");
        p.with_clip_rect(content).text(pos2(content.left(), content.top()), Align2::LEFT_TOP, t("These counters say what kind of resource is in the way, not which driver or app frame. The frame row is DWM's composition interval; per-app presents need PresentMon."), theme::ui(11.5), pal.text_dim);
        let code = Rect::from_min_size(pos2(content.left(), content.top() + 34.0), vec2((content.width() - 20.0).min(620.0), 64.0));
        kit::code_box(ui, code, &pal, t("WPR (elevated PowerShell)"), "wpr -start GeneralProfile -filemode\nwpr -stop tmop-trace.etl");
        p.with_clip_rect(content).text(pos2(content.left(), code.bottom() + 8.0), Align2::LEFT_TOP, t("PresentMon: log MsBetweenPresents for the app's own frame times. This page's frame row measures when the compositor missed a refresh, which is not the same thing."), theme::ui(11.0), pal.text_faint);
        h
    }
}

// ---------------------------------------------------------------------------
// Live context strip and verdict
// ---------------------------------------------------------------------------

impl App {
    /// The verdict, compact: the icon, the headline and at most two lines of detail (the full
    /// text on hover). This is the page's answer; everything below is evidence.
    fn diag_hero(&self, ui: &mut egui::Ui, fd: &FrameData<'_>, x: f32, y: f32, w: f32) -> f32 {
        let pal = fd.pal;
        let st = theme::status(&pal);
        let v = self.diag.view.as_ref();
        let failed = self.diag.failed || v.is_some_and(|v| v.failed);
        let running = self.diag.sampler.is_some();
        let sigs = v.map(findings).unwrap_or_default();
        let level = sigs.iter().map(|s| s.level).max().unwrap_or(0);
        let (headline, detail, color) = if failed {
            (t("The diagnostics sampler could not start").to_string(), t("PDH could not be opened; the counters are not available in this Windows session. Retry below.").to_string(), st.danger)
        } else if !running && self.last_seq == 0 {
            (
                t("Waiting for the first system sample\u{2026}").to_string(),
                t("The ordinary sampler is still starting; the diagnostics sampler follows it so the two do not both build the PDH cache.").to_string(),
                pal.text_dim,
            )
        } else if !running {
            (t("Starting the diagnostics sampler\u{2026}").to_string(), String::new(), pal.text_dim)
        } else if v.is_none_or(|v| !v.started) {
            (t("Waiting for the first sample\u{2026}").to_string(), String::new(), pal.text_dim)
        } else if v.is_some_and(|v| sample_count(v) < 25) {
            (
                t("Collecting a baseline\u{2026}").to_string(),
                t("The first 25 samples set the rate counters; no signal is named before them.").to_string(),
                pal.text_dim,
            )
        } else if sigs.is_empty() {
            let mut d = t("No counter crossed its threshold in this window. Memory capacity is the unlikely cause: page-ins and paging-file use stayed quiet.").to_string();
            if let Some(v) = v {
                if let Some(g) = v.p99[Metric::GpuPct.index()] {
                    d.push(' ');
                    d.push_str(&tf("The busiest GPU engine reached {}.", &[&Metric::GpuPct.format(g)]));
                }
            }
            d.push(' ');
            d.push_str(t("No single core was saturated and the processor queue stayed quiet."));
            d.push(' ');
            d.push_str(t("If the frame row stays flat too, capture the app's own presents with PresentMon; driver time needs WPR."));
            (t("No bottleneck signal in this window").to_string(), d, st.ok)
        } else {
            let mut d = sigs.iter().map(|s| format!("{} {}", s.title, s.detail)).collect::<Vec<_>>().join(" ");
            d.push(' ');
            if sigs.len() == 1 {
                d.push_str(&format!("{} {}", t("Next:"), sigs[0].action));
            } else {
                d.push_str(&format!("{} {}", t("Next:"), t("press the mark hotkey at the hitch; the mark detail shows which threshold crossed first.")));
            }
            if !sigs.iter().any(|s| s.kind == 0) {
                d.push(' ');
                d.push_str(t("Memory looks excluded: page-ins and paging-file use stayed quiet."));
            }
            let title = if sigs.len() == 1 { sigs[0].title.clone() } else { tf("{} bottleneck signals found", &[&sigs.len()]) };
            (title, d, if level >= 2 { st.danger } else { st.warn })
        };
        let p = ui.painter().clone();
        let (pad_x, badge) = (22.0_f32, 42.0_f32);
        let text_w = (w - 2.0 * pad_x - badge - 18.0).max(220.0);
        let h1 = p.layout(headline.clone(), theme::light(21.0), pal.text, text_w);
        let para = (!detail.is_empty()).then(|| paragraph(&p, &detail, theme::ui(12.5), pal.text_dim, text_w, 2));
        let detail_h = para.as_ref().map_or(0.0, |g| g.size().y);
        let text_h = 11.0 + 6.0 + h1.size().y + if para.is_some() { 5.0 + detail_h } else { 0.0 };
        let h = (14.0 + text_h + 14.0).max(76.0);
        let rect = Rect::from_min_size(pos2(x, y), vec2(w, h));
        if level > 0 {
            widgets::tinted_card(&p, rect, &pal, color);
        } else {
            widgets::card(&p, rect, &pal);
        }
        let cx = rect.left() + pad_x + badge / 2.0;
        let cy = rect.top() + h / 2.0;
        p.circle_filled(pos2(cx, cy), badge / 2.0, crate::ui::theme::with_alpha(color, 0.12));
        let glyph = if failed { Icon::Alert } else if !running { Icon::Pulse } else if level == 0 { Icon::Check } else { Icon::Alert };
        widgets::draw_icon(&p, Rect::from_center_size(pos2(cx, cy), vec2(22.0, 22.0)), glyph, color);
        let tx = rect.left() + pad_x + badge + 18.0;
        let mut ty = rect.top() + 14.0;
        widgets::tracked_text(&p, pos2(tx, ty), Align2::LEFT_TOP, t("BOTTLENECK CHECK"), theme::semibold(10.5), pal.text_faint, 0.16);
        ty += 11.0 + 6.0;
        let h1_h = h1.size().y;
        p.galley(pos2(tx, ty), h1, pal.text);
        ty += h1_h;
        if let Some(g) = para {
            ty += 5.0;
            p.galley(pos2(tx, ty), g, pal.text_dim);
        }
        if !detail.is_empty() {
            ui.interact(rect, ui.scope_id().with("diag-hero"), Sense::hover()).on_hover_text(detail);
        }
        rect.height()
    }

    /// The Summary-style resource row, compact: four values with a short timed line each. It is
    /// context on the ordinary sampler's cadence; the 200 ms counters are below.
    fn diag_live_strip(&self, ui: &mut egui::Ui, fd: &FrameData<'_>, x: f32, y: f32, w: f32) -> f32 {
        let pal = fd.pal;
        let st = theme::status(&pal);
        let s = fd.snap;
        let levels = [
            health::settled(level_of(s.cpu.total_pct, CPU_LEVELS), fd.lasting.cpu),
            level_of(s.memory.used_pct, MEMORY_LEVELS),
            health::settled(level_of(s.disk.active_pct, DISK_LEVELS), fd.lasting.disk),
            if s.gpu.available { level_of(s.gpu.utilization_pct, GPU_LEVELS) } else { Level::Good },
        ];
        let ink = |base: Color32, level: Level| match level {
            Level::Good => base,
            Level::Elevated => st.warn,
            Level::Critical => st.danger,
        };
        let cpu_footer = match (
            s.cpu.current_mhz.filter(|_| self.caps.clocks).map(|m| format!("{:.2} GHz", m as f32 / 1000.0)),
            s.thermal.board_max_c().map(|c| self.temp(c)),
        ) {
            (Some(g), Some(t)) => format!("{g} \u{b7} {t}"),
            (Some(g), None) => g,
            (None, Some(t)) => t,
            (None, None) => "\u{2014}".to_string(),
        };
        let gpu_footer = if s.gpu.available || s.gpu.dedicated_used > 0 {
            let vram = match s.gpu.dedicated_total.filter(|t| *t > 0) {
                Some(total) => bytes_pair(s.gpu.dedicated_used, total),
                None => format_bytes(s.gpu.dedicated_used as f64),
            };
            format!("VRAM {vram}")
        } else {
            t("No GPU engine counters").to_string()
        };
        let cells = [
            (Device::Cpu.title(), format!("{:.0}", fd.smooth.cpu), "%", ink(pal.accent, levels[0]), cpu_footer, &fd.hist.cpu),
            (
                Device::Memory.title(),
                format!("{:.0}", fd.smooth.memory),
                "%",
                ink(fd.metric("memory"), levels[1]),
                if s.memory.total > 0 { format!("{} / {}", format_bytes(s.memory.total.saturating_sub(s.memory.available) as f64), format_bytes(s.memory.total as f64)) } else { "\u{2014}".into() },
                &fd.hist.memory,
            ),
            (
                Device::Disk.title(),
                if s.disk_known() { format!("{:.0}", fd.smooth.disk) } else { "\u{2014}".into() },
                if s.disk_known() { "%" } else { "" },
                ink(fd.metric("disk"), levels[2]),
                if s.disk_known() { tf("R {} \u{b7} W {}", &[&format_rate(s.disk.read_bps), &format_rate(s.disk.write_bps)]) } else { "\u{2014}".into() },
                &fd.hist.disk,
            ),
            (
                Device::Gpu.title(),
                if s.gpu.available { format!("{:.0}", fd.smooth.gpu) } else { "\u{2014}".into() },
                if s.gpu.available { "%" } else { "" },
                ink(fd.metric("gpu"), levels[3]),
                gpu_footer,
                &fd.hist.gpu,
            ),
        ];
        let p = ui.painter().clone();
        let rect = Rect::from_min_size(pos2(x, y), vec2(w, LIVE_H));
        widgets::card(&p, rect, &pal);
        widgets::tracked_text(&p, pos2(rect.left() + 18.0, rect.top() + 14.0), Align2::LEFT_TOP, t("LIVE CONTEXT"), theme::semibold(10.5), pal.text_faint, 0.16);
        let right = match self.interval() {
            Some(iv) => tf("ordinary sampler \u{b7} every {} ms", &[&iv.as_millis()]),
            None => t("ordinary sampler \u{b7} paused").to_string(),
        };
        p.text(pos2(rect.right() - 18.0, rect.top() + 14.0), Align2::RIGHT_TOP, right, theme::mono(10.5), pal.text_faint);
        p.line_segment([pos2(rect.left() + 18.0, rect.top() + 36.0), pos2(rect.right() - 18.0, rect.top() + 36.0)], Stroke::new(1.0_f32, pal.row_rule()));
        let content = Rect::from_min_max(pos2(rect.left() + 18.0, rect.top() + 42.0), pos2(rect.right() - 18.0, rect.bottom() - 8.0));
        let cell_w = content.width() / cells.len() as f32;
        for (i, (label, value, unit, color, footer, series)) in cells.iter().enumerate() {
            let left = content.left() + i as f32 * cell_w + if i > 0 { 10.0 } else { 0.0 };
            let right = content.left() + (i + 1) as f32 * cell_w - if i + 1 < cells.len() { 10.0 } else { 0.0 };
            if i > 0 {
                p.line_segment([pos2(left - 5.0, content.top() + 2.0), pos2(left - 5.0, content.bottom() - 2.0)], Stroke::new(1.0_f32, pal.row_rule()));
            }
            let cell = Rect::from_min_max(pos2(left, content.top()), pos2(right, content.bottom()));
            widgets::tracked_text(&p, pos2(cell.left(), cell.top()), Align2::LEFT_TOP, &label.to_uppercase(), theme::ui(10.5), pal.text_faint, 0.14);
            let num = p.text(pos2(cell.left(), cell.top() + 13.0), Align2::LEFT_TOP, value, theme::light(20.0), *color);
            let mut end = num.right();
            if !unit.is_empty() {
                end = p.text(pos2(num.right() + 2.0, num.bottom() - 5.0), Align2::LEFT_BOTTOM, unit, theme::ui(11.0), pal.text_faint).right();
            }
            let spark = Rect::from_min_max(pos2(end + 12.0, cell.top() + 16.0), pos2(cell.right(), cell.top() + 36.0));
            if spark.width() > 24.0 {
                if self.settings.graphs.dashed_summary {
                    widgets::sparkline_dashed(&p, spark, &[(series, *color, (0.0, 100.0))], fd.hist.sample_clock());
                } else {
                    widgets::sparkline_timed(&p, spark, &[(series, *color, (0.0, 100.0))], 0.12, false, fd.hist.sample_clock());
                }
            }
            widgets::text_fit(&p, pos2(cell.left(), cell.top() + 35.0), Align2::LEFT_TOP, footer, theme::mono(10.5), pal.text_faint, cell.width());
        }
        LIVE_H
    }

    /// Sampling status and the hotkey, on one line when the page is wide enough for it.
    fn diag_controls(&self, ui: &mut egui::Ui, fd: &FrameData<'_>, x: f32, y: f32, w: f32, act: &mut Actions) -> f32 {
        let pal = fd.pal;
        let v = self.diag.view.as_ref();
        let right = v.map_or(String::new(), |v| {
            if v.split {
                let fast = Metric::ALL.iter().filter(|m| m.is_fast()).map(|m| v.stats[m.index()].count).max().unwrap_or(0);
                tf("{} full + {} fast \u{b7} P99 over {} s", &[&sample_count(v), &fast, &format!("{:.0}", v.ring_secs)])
            } else {
                tf("{} samples \u{b7} P99 over {} s", &[&sample_count(v), &format!("{:.0}", v.ring_secs)])
            }
        });
        let wide = w >= 980.0;
        let row_h = 30.0;
        let message_h = if self.diag.hotkey_message.is_some() { 20.0 } else { 0.0 };
        let h = CARD_HEAD + if wide { row_h } else { 2.0 * row_h + 6.0 } + message_h + CARD_PAD;
        let rect = Rect::from_min_size(pos2(x, y), vec2(w, h));
        let content = kit::section_card(ui.painter(), rect, &pal, t("SAMPLER"), &right);
        let mut keep = self.settings.diagnostics.keep_sampling;
        let mut hotkey_on = self.settings.diagnostics.hotkey_enabled;
        let interval = self.settings.diagnostics.sample_interval_ms;
        let running = self.diag.sampler.is_some();
        let failed = self.diag.failed || self.diag.view.as_ref().is_some_and(|v| v.failed);
        let stored = Shortcut::parse(&self.settings.diagnostics.hotkey);
        let mark_label = if self.diag.capturing { t("Press the keys\u{2026}") } else { t("Mark now") };
        ui.scope_builder(egui::UiBuilder::new().max_rect(content), |ui| {
            ui.spacing_mut().item_spacing = vec2(10.0, 6.0);
            ui.horizontal(|ui| {
                let color = if failed { theme::status(&pal).danger } else if running { pal.ok } else { pal.text_faint };
                ui.label(egui::RichText::new("\u{25cf}").size(10.0).color(color));
                ui.label(egui::RichText::new(if failed {
                    t("Sampler unavailable")
                } else if running {
                    t("Sampling")
                } else if self.last_seq == 0 {
                    t("Waiting for the system sample")
                } else {
                    t("Stopped")
                }).size(12.5).color(pal.text));
                ui.label(egui::RichText::new(t("Interval")).size(11.5).color(pal.text_dim));
                let current = interval_text(interval as u64);
                let combo = egui::ComboBox::from_id_salt("diag-interval").width(104.0).selected_text(theme::button_text(current)).show_ui(ui, |ui| {
                    for ms in diag::INTERVALS_MS {
                        if ui.selectable_label(ms == interval, theme::button_text(interval_text(ms as u64))).clicked() {
                            act.interval = Some(ms);
                        }
                    }
                });
                combo.response.on_hover_text(t("The interval for the other counters; page-ins, DPC, interrupts and frame time stay at 200 ms."));
                if v.is_some_and(|v| v.split) {
                    ui.label(egui::RichText::new(t("spikes 200 ms")).size(10.5).color(pal.text_faint));
                }
                if widgets::toggle(ui, &mut keep, &pal).changed() {
                    act.keep = Some(keep);
                }
                ui.label(egui::RichText::new(t("Keep sampling after leaving this page")).size(11.5).color(pal.text_dim));
                if Button::primary(mark_label).size(ButtonSize::Compact).show(ui, &pal).clicked() {
                    act.mark = true;
                }
                if failed && Button::new(t("Retry")).size(ButtonSize::Compact).show(ui, &pal).clicked() {
                    act.retry = true;
                }
                if wide {
                    hotkey_controls(ui, &pal, &mut hotkey_on, &stored, self.diag.capturing, running && !self.diag.capturing, act);
                    let mut guide = self.diag.show_guide;
                    if widgets::toggle(ui, &mut guide, &pal).changed() {
                        act.guide = Some(guide);
                    }
                    ui.label(egui::RichText::new(t("How to read this")).size(11.5).color(pal.text_dim));
                }
            });
            if !wide {
                ui.horizontal(|ui| {
                    hotkey_controls(ui, &pal, &mut hotkey_on, &stored, self.diag.capturing, running && !self.diag.capturing, act);
                    let mut guide = self.diag.show_guide;
                    if widgets::toggle(ui, &mut guide, &pal).changed() {
                        act.guide = Some(guide);
                    }
                    ui.label(egui::RichText::new(t("How to read this")).size(11.5).color(pal.text_dim));
                });
            }
            if let Some(m) = &self.diag.hotkey_message {
                ui.label(egui::RichText::new(crate::i18n::prose(m)).size(11.0).color(pal.warn));
            }
        });
        h
    }
}

/// The hotkey switch and its combination, shared by the one- and two-row toolbar. `available`
/// says sampling can take the keys at all; the switch itself decides whether it may.
fn hotkey_controls(ui: &mut egui::Ui, pal: &theme::Palette, hotkey_on: &mut bool, stored: &Option<Shortcut>, capturing: bool, available: bool, act: &mut Actions) {
    if widgets::toggle(ui, hotkey_on, pal).changed() {
        act.hotkey_enabled = Some(*hotkey_on);
    }
    let label = if capturing {
        t("Press the keys\u{2026}").to_string()
    } else {
        stored.as_ref().map(|s| s.label()).unwrap_or_else(|| t("Choose a hotkey").into())
    };
    let clicked = ui.add_enabled_ui(*hotkey_on && available, |ui| Button::new(&label).size(ButtonSize::Compact).show(ui, pal).clicked()).inner;
    if clicked {
        act.start_capture = true;
    }
}

// ---------------------------------------------------------------------------
// Formatting and signals
// ---------------------------------------------------------------------------

fn spark_range(fd: &FrameData<'_>, v: &View, m: Metric) -> (f32, f32) {
    let max = v.stats[m.index()].max;
    let max = if max.is_finite() { max } else { 0.0 };
    match m {
        Metric::AvailableMb => (0.0, (fd.snap.memory.total as f32 / 1_048_576.0).max(1024.0)),
        Metric::PagesInput => (0.0, v.p99[m.index()].unwrap_or(0.0).max(200.0)),
        Metric::DiskQueue => (0.0, v.p99[m.index()].unwrap_or(0.0).max(4.0)),
        Metric::ProcessorQueue => (0.0, max.max(v.latest.logical as f32).max(4.0)),
        Metric::CpuPerfPct | Metric::BusiestCorePerfPct => (0.0, max.max(150.0)),
        Metric::DpcPct | Metric::InterruptPct => (0.0, max.max(10.0)),
        // A 16 ms thread on a 60 Hz display already uses most of the bar; 50 ms keeps a missed
        // frame visible without a single 300 ms spike flattening the rest.
        Metric::FrameTimeMs => (0.0, max.max(50.0)),
        _ => (0.0, 100.0),
    }
}

/// A short line under the mark's first crossing: what to do about that kind of signal.
fn mark_hint(m: Metric) -> &'static str {
    match m {
        Metric::CommitPct | Metric::PagefilePct | Metric::PagesInput | Metric::AvailableMb => "Memory pressure: more RAM helps, 32 GB before 64 GB.",
        Metric::DiskQueue | Metric::DiskTimePct => "I/O contention: move the heavy folder to another SSD.",
        Metric::DpcPct | Metric::InterruptPct => "Driver time: WPR/WPA or LatencyMon names the .sys.",
        Metric::CpuPerfPct | Metric::BusiestCorePerfPct => "Power/thermal limit: cooling, then PL1/PL2.",
        Metric::CpuPct => "CPU load: find the process before buying hardware.",
        Metric::BusiestCorePct => "Single-thread limit: find the process/thread; more cores usually do not help.",
        Metric::ProcessorQueue => "All cores saturated: reduce parallel work, or find the runaway process.",
        Metric::GpuPct => "The GPU is the limit: cap the frame rate or lower settings.",
        Metric::FrameTimeMs => "Compositor time: peripherals, mixed refresh rates and overlays; per-app presents need PresentMon.",
    }
}

fn metric_color(fd: &FrameData<'_>, m: Metric) -> Color32 {
    match m {
        Metric::CommitPct | Metric::PagefilePct | Metric::PagesInput | Metric::AvailableMb => fd.metric("memory"),
        Metric::DpcPct | Metric::InterruptPct | Metric::CpuPerfPct | Metric::CpuPct | Metric::BusiestCorePct | Metric::ProcessorQueue | Metric::BusiestCorePerfPct => fd.metric("cpu"),
        Metric::DiskQueue | Metric::DiskTimePct => fd.metric("disk"),
        Metric::GpuPct | Metric::FrameTimeMs => fd.metric("gpu"),
    }
}

/// The metrics that mean memory pressure, in the verdict below a mark.
fn is_memory_metric(m: Metric) -> bool {
    matches!(m, Metric::CommitPct | Metric::PagefilePct | Metric::PagesInput | Metric::AvailableMb)
}

/// The video-decode or copy engine of the GPU at a mark, when it is doing real work. A 0% row
/// does not make a hitch a decode problem; the engine has to be busy.
fn decode_engine(mark: &diag::Mark) -> Option<&(String, f32)> {
    mark.engines.iter().find(|(name, v)| {
        *v >= 5.0 && {
            let name = name.to_lowercase();
            name.contains("videodecode") || name.contains("video decode") || name.contains("copy")
        }
    })
}

/// ‑0.4 s / +3.2 s, or a marker when the event began outside the saved window.
fn offset_text(rel: f32) -> String {
    if rel < -diag::PRE_SECS {
        "< -10 s".to_string()
    } else if rel > diag::POST_SECS {
        "> +10 s".to_string()
    } else {
        format!("{rel:+.1} s")
    }
}

fn opt_ms(v: Option<f32>) -> String {
    v.map(|x| format!("{x:.1}")).unwrap_or_else(|| "\u{2014}".into())
}

/// The answer under a mark: did frame time rise, and what crossed first? The four cases are the
/// readout table: flat with counters (background noise), paging first, driver/decode first, and
/// frame time alone (peripheral/compositor).
fn mark_verdict(events: &[&Event], shift: &FrameShift, mark: &diag::Mark) -> (String, String) {
    let first = events.first().map(|e| e.metric);
    if !shift.sampled {
        return (
            t("Frame time was not sampled at this mark").to_string(),
            t("DWM composition timing is unavailable, or the run had just started. Read the counters below; per-app frame time still needs PresentMon.").to_string(),
        );
    }
    if !shift.flat {
        // A decode or copy engine at the mark is the third case in the readout table: the
        // counters can cross late, but the engine says what the frame was waiting for.
        if decode_engine(mark).is_some() && matches!(first, None | Some(Metric::FrameTimeMs) | Some(Metric::GpuPct)) {
            return (
                t("Frame time rose with a decode/copy engine busy").to_string(),
                t("Decode or driver path: VideoDecode/Copy is busy at this mark. Check the browser's hardware acceleration or the player, and name the .sys with WPR if it persists.").to_string(),
            );
        }
        return match first {
            Some(m) if is_memory_metric(m) => (
                t("Frame time rose with paging first").to_string(),
                t("Memory or shared-GPU path: check the shared GPU memory cap and the browser's hardware acceleration; more RAM only if page-ins lead.").to_string(),
            ),
            Some(Metric::DpcPct | Metric::InterruptPct) => (
                t("Frame time rose with driver time first").to_string(),
                t("Decode or driver path: name the .sys with WPR or LatencyMon, and check the video-decode engine while it happens.").to_string(),
            ),
            Some(Metric::FrameTimeMs) => (
                t("Frame time rose before any counter").to_string(),
                t("The compositor stalled first: peripheral, mixed refresh rate, overlay or compositor. The counters after it are consequences, not the cause.").to_string(),
            ),
            Some(m) => (
                tf("Frame time rose; the first line is {}", &[&t(m.label())]),
                t(mark_hint(m)).to_string(),
            ),
            None => (
                t("Only frame time rose").to_string(),
                t("The counters stayed clean: peripheral / compositor path. Check the mouse port, overlays, and one refresh rate for every display.").to_string(),
            ),
        };
    }
    match first {
        Some(Metric::FrameTimeMs) => (
            t("Frame time crossed earlier, not at this mark").to_string(),
            t("The 20 s window contains a hitch, but the mark itself stayed at refresh. Pick the moment of the hitch in the event stream.").to_string(),
        ),
        Some(m) => (
            t("Counters crossed but frame time stayed flat").to_string(),
            tf("Background noise for this mark: {} did not reach a composition frame. Do not chase this crossing.", &[&t(m.label())]),
        ),
        None => (t("Nothing crossed and frame time stayed flat").to_string(), t("No evidence in these counters around this mark. If the hitch was real, capture its per-app frame time with PresentMon.").to_string()),
    }
}

/// The alignment table's one-word answer.
fn mark_verdict_short(events: &[&Event], shift: &FrameShift, mark: &diag::Mark) -> String {
    let first = events.first().map(|e| e.metric);
    if !shift.sampled {
        return t("frame not sampled").to_string();
    }
    if !shift.flat {
        if decode_engine(mark).is_some() && matches!(first, None | Some(Metric::FrameTimeMs) | Some(Metric::GpuPct)) {
            return t("decode engine").to_string();
        }
        return match first {
            Some(m) if is_memory_metric(m) => t("paging first").to_string(),
            Some(Metric::DpcPct | Metric::InterruptPct) => t("driver first").to_string(),
            Some(Metric::FrameTimeMs) | None => t("compositor").to_string(),
            Some(m) => tf("frame + {}", &[&t(m.label())]),
        };
    }
    match first {
        Some(Metric::FrameTimeMs) => t("crossing elsewhere").to_string(),
        Some(_) => t("frame flat \u{b7} noise").to_string(),
        None => t("no evidence").to_string(),
    }
}

/// Frame time at the mark, in one line: the ±200 ms worst against the 10 s mean.
fn frame_line(shift: &FrameShift) -> String {
    if !shift.sampled {
        return t("Frame time: no DWM composition interval around this mark (timing unavailable or the run had just started).").to_string();
    }
    let mood = if shift.flat { t("flat") } else { t("rose") };
    tf(
        "Frame time {} (\u{b1}200 ms worst {}, 10 s mean {}); {} intervals over 33 ms at the mark, {} in the 10 s before.",
        &[&mood, &opt_ms(shift.near_ms), &opt_ms(shift.before_ms), &shift.bad_near, &shift.bad_before],
    )
}

/// The foreground, core and GPU at the mark; the GPU names the decoder when one is busy.
fn at_mark_line(mark: &diag::Mark) -> String {
    let fg = mark.fg.label();
    let core = match diag::busiest_at(mark) {
        Some((core, pct, perf)) => tf(
            "core #{} at {} (clock {})",
            &[&core, &Metric::BusiestCorePct.format(pct), &perf.map(|p| tf("{} of base", &[&format!("{p:.0}%")])).unwrap_or_else(|| "\u{2014}".into())],
        ),
        None => t("no per-core reading").to_string(),
    };
    let gpu = if mark.engines.is_empty() {
        "\u{2014}".to_string()
    } else {
        // The decoder is named even when it is not the top row; it is the engine the verdict
        // may point at.
        let mut names: Vec<&(String, f32)> = Vec::new();
        if let Some(e) = decode_engine(mark) {
            names.push(e);
        }
        for e in &mark.engines {
            if names.len() >= 2 {
                break;
            }
            if !names.iter().any(|(n, _)| n == &e.0) {
                names.push(e);
            }
        }
        names.into_iter().map(|(n, v)| format!("{} {:.0}%", td(n), v)).collect::<Vec<_>>().join(" \u{b7} ")
    };
    tf("At the mark: {} \u{b7} foreground: {} \u{b7} GPU: {}", &[&core, &if fg.is_empty() { "\u{2014}".to_string() } else { fg }, &gpu])
}

/// The A card's shared-memory line: the borrowed system memory against DXGI's cap. This is the
/// number the iGPU driver's shared-memory slider moves; it is not a second RAM count.
fn shared_gpu_text(fd: &FrameData<'_>) -> String {
    match (fd.snap.gpu.shared_used, fd.snap.gpu.shared_total.filter(|t| *t > 0)) {
        (Some(used), Some(total)) => tf(
            "Shared GPU {} / {} ({}% of DXGI's cap; the driver's slider may be lower) \u{b7} borrowed system RAM, not a second bank",
            &[&format_bytes(used as f64), &format_bytes(total as f64), &format!("{:.0}", used as f64 / total as f64 * 100.0)],
        ),
        (Some(used), None) => tf("Shared GPU memory borrowed {}", &[&format_bytes(used as f64)]),
        _ => t("This driver does not report shared GPU memory.").to_string(),
    }
}

/// The B card's frame line: the raw compositor figures behind the row.
fn frame_text(v: &View) -> String {
    if v.frame.failed {
        return t("DWM composition timing is unavailable in this session; the frame row stays empty.").to_string();
    }
    if v.frame.total == 0 {
        return t("Waiting for the compositor's first interval.").to_string();
    }
    tf(
        "DWM frame: P99 {} ms \u{b7} worst {} ms \u{b7} {} of {} over 33 ms (composition, not MsBetweenPresents)",
        &[&format!("{:.1}", v.frame.p99_ms.unwrap_or(0.0)), &format!("{:.1}", v.frame.max_ms.unwrap_or(0.0)), &v.frame.bad, &v.frame.total],
    )
}

/// The time span the visible part of a metric's sparkline covers, and where its left edge is.
/// The widget packs the newest samples at 2 px when the whole ring would be denser than a pixel,
/// so the newest 240 samples are not all on screen; events must use the same window.
fn spark_span(v: &View, m: Metric, width: f32) -> Option<(f32, f32, f32)> {
    let spark = if m.is_fast() && v.split { &v.fast_spark } else { &v.spark };
    if spark.len() < 2 || width < 2.0 {
        return None;
    }
    let visible = widgets::spark_visible(width, spark.len(), SPARK_SAMPLES);
    if visible < 2 {
        return None;
    }
    let n = SPARK_SAMPLES.max(spark.len());
    let px = (width / (n - 1) as f32).max(widgets::SPARK_MIN_PX.min(width));
    let first = spark[spark.len() - visible].at;
    let last = spark[spark.len() - 1].at;
    let left = (width - (visible - 1) as f32 * px).max(0.0);
    (last > first).then_some((first, last, left))
}

/// Draws a line at every threshold event's start on a sparkline, and a faint span to its end.
/// Events inside the selected mark's 20 s are brighter, so the line the detail names is easy to
/// find on the chart.
#[allow(clippy::too_many_arguments)]
fn diag_event_lines(p: &egui::Painter, spark: Rect, first: f32, last: f32, left: f32, events: &[Event], m: Metric, focus: Option<(f32, f32)>, color: Color32) {
    if last <= first || spark.width() < 2.0 || left > spark.width() {
        return;
    }
    // The visible samples are packed from the right; `left` is the px offset of the first one.
    let drawn = Rect::from_min_max(pos2(spark.left() + left, spark.top()), pos2(spark.right(), spark.bottom()));
    let x_of = |t: f32| drawn.left() + ((t - first) / (last - first)).clamp(0.0, 1.0) * drawn.width();
    for e in events.iter().filter(|e| e.metric == m && e.end >= first && e.start <= last) {
        let x0 = x_of(e.start);
        let x1 = x_of(e.end.max(e.start));
        let focused = focus.is_some_and(|(a, b)| e.overlaps(a, b));
        let alpha = if focused { 0.75 } else { 0.32 };
        if x1 > x0 + 1.0 {
            p.rect_filled(Rect::from_min_max(pos2(x0, spark.top()), pos2(x1, spark.bottom())), 0.0, theme::with_alpha(color, if focused { 0.10 } else { 0.05 }));
        }
        p.line_segment([pos2(x0, spark.top()), pos2(x0, spark.bottom())], Stroke::new(if e.ongoing { 1.6 } else { 1.0_f32 }, theme::with_alpha(color, if e.ongoing { 0.9 } else { alpha })));
    }
}

/// "42M" / "1.2G" for a process row's narrow columns.
fn compact_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "K", "M", "G", "T"];
    let (mut v, mut i) = (b as f64, 0);
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{v:.0}{}", U[i])
    } else if v < 10.0 {
        format!("{v:.1}{}", U[i])
    } else {
        format!("{v:.0}{}", U[i])
    }
}

/// A signed commit-change rate for the Δ column; under half a byte per second is quiet.
fn signed_rate(bps: f64) -> String {
    if bps.abs() < 0.5 {
        "\u{2014}".to_string()
    } else {
        format!("{}{}/s", if bps > 0.0 { "+" } else { "-" }, compact_bytes(bps.abs() as u64))
    }
}

/// A page-fault rate for the faults column.
fn count_rate(v: f64) -> String {
    if v >= 10_000.0 {
        format!("{:.1}k/s", v / 1000.0)
    } else if v >= 100.0 {
        // 4975/s stays 4975/s: the difference between 5 000 and 45 000 is the story.
        format!("{v:.0}/s")
    } else {
        format!("{v:.1}/s")
    }
}

/// "200 ms" or "2 s" for the interval control and the page subtitle.
fn interval_text(ms: u64) -> String {
    if ms >= 1000 { tf("{} s", &[&(ms / 1000)]) } else { tf("{} ms", &[&ms]) }
}

fn value_text(v: Option<f32>, m: Metric) -> String {
    v.map(|x| m.format(x)).unwrap_or_else(|| "\u{2014}".into())
}

/// The current cell: the busiest logical processor also names its core.
fn current_text(v: &View, m: Metric) -> String {
    if m == Metric::BusiestCorePct {
        if let (Some(x), true) = (v.latest.get(m), v.latest.busiest_core != u8::MAX) {
            return format!("{} #{}", m.format(x), v.latest.busiest_core);
        }
    }
    value_text(v.latest.get(m), m)
}

/// The top consumers `filter` keeps (name or image, case-insensitive), ranked by `sort`,
/// largest first unless `asc`. Mirrors the Summary page's consumer list.
fn consumer_order<'a>(groups: &'a [AppGroup], filter: &str, sort: SortCol, asc: bool, stats: &HashMap<String, ConsumerStat>) -> Vec<&'a AppGroup> {
    let filter = filter.trim().to_lowercase();
    let mut order: Vec<&AppGroup> = groups
        .iter()
        .filter(|g| filter.is_empty() || g.key.contains(&filter) || g.name.to_lowercase().contains(&filter))
        .collect();
    let desc = !asc;
    order.sort_by(|a, b| {
        let by_value = sort.value(b, stats).total_cmp(&sort.value(a, stats));
        let by = if desc { by_value } else { by_value.reverse() };
        // Equal (e.g. no delta yet on the first snapshot): the busiest app first.
        by.then_with(|| b.cpu.total_cmp(&a.cpu))
    });
    order
}

/// Wrapped text in one font and colour, at most `rows` lines, elided with an ellipsis.
fn paragraph(p: &egui::Painter, text: &str, font: FontId, color: Color32, width: f32, rows: usize) -> Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::single_section(text.to_string(), egui::TextFormat::simple(font, color));
    job.wrap = egui::text::TextWrapping { max_width: width.max(40.0), max_rows: rows, break_anywhere: false, overflow_character: Some('\u{2026}') };
    p.layout_job(job)
}

/// One signal the counters can prove, and what it usually means.
struct Signal {
    kind: u8,
    level: u8,
    title: String,
    detail: String,
    action: String,
}

/// What the observation window shows. The thresholds are the ones in the table; the page only
/// names a signal when an actual sample crossed one.
fn sample_count(v: &View) -> u64 {
    // The selected interval's count (all counters), not the five-per-second fast tier: the
    // "collecting a baseline" rule is about the rate counters.
    Metric::ALL.iter().filter(|m| !m.is_fast()).map(|m| v.stats[m.index()].count).max().unwrap_or(0)
}

fn findings(v: &View) -> Vec<Signal> {
    if sample_count(v) < 25 {
        return Vec::new();
    }
    let p99 = |m: Metric| v.p99[m.index()];
    let p1 = |m: Metric| v.p1[m.index()];
    let hits = |m: Metric| v.stats[m.index()].bad;
    let mut out = Vec::new();
    let pages = p99(Metric::PagesInput);
    let pagefile = p99(Metric::PagefilePct);
    let commit = p99(Metric::CommitPct);
    let avail = p1(Metric::AvailableMb);
    let memory = (pages.is_some_and(|x| x >= 500.0) && hits(Metric::PagesInput) >= 3) || (pages.is_some_and(|x| x >= 100.0) && hits(Metric::PagesInput) >= 10) || pagefile.is_some_and(|x| x >= 70.0) || commit.is_some_and(|x| x >= 90.0) || avail.is_some_and(|x| x < 1024.0);
    if memory {
        let paging = (pages.is_some_and(|x| x >= 500.0) && hits(Metric::PagesInput) >= 3) || (pages.is_some_and(|x| x >= 100.0) && hits(Metric::PagesInput) >= 10) || pagefile.is_some_and(|x| x >= 70.0) || avail.is_some_and(|x| x < 1024.0);
        let bad = paging && (pages.is_some_and(|x| x >= 300.0) || pagefile.is_some_and(|x| x >= 85.0) || avail.is_some_and(|x| x < 512.0));
        out.push(Signal {
            kind: 0,
            level: if bad { 2 } else { 1 },
            title: if paging { t("Memory is paging") } else { t("Committed memory is near its limit") }.into(),
            detail: tf("P99 pages read back {}, paging file {} and available memory {}. Committed {} of {}.", &[
                &value_text(pages, Metric::PagesInput),
                &value_text(pagefile, Metric::PagefilePct),
                &value_text(avail, Metric::AvailableMb),
                &format_bytes(v.latest.commit_bytes),
                &format_bytes(v.latest.commit_limit),
            ]),
            action: if paging {
                t("Add memory: 32 GB is the next step; 64 GB only if the commit limit stays pinned. First close the program that owns the pages.")
            } else {
                t("Close the program with the largest commit, or raise the page-file limit. A stutter without page-ins is not explained by this row.")
            }.into(),
        });
    }
    let queue = p99(Metric::DiskQueue);
    let disk_time = p99(Metric::DiskTimePct);
    if (queue.is_some_and(|x| x >= 2.0) && hits(Metric::DiskQueue) >= 3) || (disk_time.is_some_and(|x| x >= 80.0) && hits(Metric::DiskTimePct) >= 3) {
        let bad = queue.is_some_and(|x| x >= 4.0) || disk_time.is_some_and(|x| x >= 95.0);
        out.push(Signal {
            kind: 1,
            level: if bad { 2 } else { 1 },
            title: t("Disk I/O is queueing").into(),
            detail: tf("Queue length P99 {}, disk busy P99 {}; every operation waits behind the others.", &[&value_text(queue, Metric::DiskQueue), &value_text(disk_time, Metric::DiskTimePct)]),
            action: t("Move the busy folder (a game library, a build or target/ directory) to another SSD, or stop the scan, indexer or backup that owns the disk.").into(),
        });
    }
    let dpc = p99(Metric::DpcPct);
    let interrupt = p99(Metric::InterruptPct);
    if (dpc.is_some_and(|x| x >= 5.0) && hits(Metric::DpcPct) >= 4) || (interrupt.is_some_and(|x| x >= 3.0) && hits(Metric::InterruptPct) >= 4) {
        let bad = dpc.is_some_and(|x| x >= 10.0) || interrupt.is_some_and(|x| x >= 6.0);
        out.push(Signal {
            kind: 2,
            level: if bad { 2 } else { 1 },
            title: t("A driver is holding the kernel").into(),
            detail: tf("DPC time reached {} and interrupt time {} (P99); the UI and games wait while the driver runs.", &[&value_text(dpc, Metric::DpcPct), &value_text(interrupt, Metric::InterruptPct)]),
            action: t("Capture a WPR trace and open it in WPA, or use LatencyMon's Drivers page, to name the .sys. A faster GPU or CPU will not fix this.").into(),
        });
    }
    let perf = p1(Metric::CpuPerfPct);
    let core_perf = p1(Metric::BusiestCorePerfPct);
    let perf_hits = v.stats[Metric::CpuPerfPct.index()].bad.max(v.stats[Metric::BusiestCorePerfPct.index()].bad);
    if perf_hits >= 3 {
        out.push(Signal {
            kind: 3,
            level: if perf.is_some_and(|x| x < 80.0) || core_perf.is_some_and(|x| x < 80.0) { 2 } else { 1 },
            title: t("CPU is throttling").into(),
            detail: tf("CPU performance fell below 90% while busy (total P1 {}, busiest core P1 {}). This is the sustained power/thermal limit, not a driver.", &[&value_text(perf, Metric::CpuPerfPct), &value_text(core_perf, Metric::BusiestCorePerfPct)]),
            action: t("Check cooling, dust and the cooler mount; then the power limits (PL1/PL2) in BIOS. This is where the 125 W question matters.").into(),
        });
    }
    // A single thread at 100% is the most common CPU bottleneck that the total CPU hides.
    let core = p99(Metric::BusiestCorePct);
    if core.is_some_and(|x| x >= 95.0) && hits(Metric::BusiestCorePct) >= 5 {
        out.push(Signal {
            kind: 4,
            level: 1,
            title: t("One CPU core is saturated").into(),
            detail: tf("The busiest logical processor reached {} (P99), while total CPU can stay low. More cores usually do not help a single thread.", &[&value_text(core, Metric::BusiestCorePct)]),
            action: t("Find the process or thread on that core (Processes page), cap the frame rate, or lower draw calls/worker threads.").into(),
        });
    }
    let pqueue = p99(Metric::ProcessorQueue);
    let logical = v.latest.logical;
    if logical > 0 && pqueue.is_some_and(|x| x > logical as f32) && hits(Metric::ProcessorQueue) >= 5 {
        let bad = pqueue.is_some_and(|x| x > 2.0 * logical as f32);
        out.push(Signal {
            kind: 5,
            level: if bad { 2 } else { 1 },
            title: t("Threads are waiting for a CPU").into(),
            detail: tf("Processor queue reached {} (P99) with {} logical processors; runnable threads are waiting behind the running ones.", &[&value_text(pqueue, Metric::ProcessorQueue), &logical]),
            action: t("Find the process that owns the threads and reduce parallel work; a runaway service or a too-high worker count can saturate every core.").into(),
        });
    }
    // Frame time is the only counter that corresponds directly to "it hitched"; a raw interval
    // over 33 ms is a missed composition even when every other row is quiet.
    let frame = &v.frame;
    if frame.available && (frame.bad >= 3 || frame.max_ms.is_some_and(|x| x >= 100.0)) {
        out.push(Signal {
            kind: 6,
            level: if frame.max_ms.is_some_and(|x| x >= 100.0) || frame.bad >= 20 { 2 } else { 1 },
            title: t("The compositor is missing frames").into(),
            detail: tf(
                "DWM composition P99 {}, worst {}; {} of {} intervals over 33 ms. Quiet counters with this row up point at a peripheral, mixed refresh rates or an overlay, not memory.",
                &[&format!("{:.1} ms", frame.p99_ms.unwrap_or(0.0)), &format!("{:.1} ms", frame.max_ms.unwrap_or(0.0)), &frame.bad, &frame.total],
            ),
            action: t("Set one refresh rate for every display, turn overlays off and try another mouse port; use PresentMon to see the app's own presents.").into(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::diag::Stat;

    fn view(count: u64, hits: &[(Metric, u64)], p99: &[(Metric, f32)], p1: &[(Metric, f32)]) -> View {
        let mut v = View::default();
        for m in Metric::ALL {
            v.stats[m.index()] = Stat { count, ..Default::default() };
        }
        for (m, n) in hits {
            v.stats[m.index()].bad = *n;
        }
        for (m, x) in p99 {
            v.p99[m.index()] = Some(*x);
        }
        for (m, x) in p1 {
            v.p1[m.index()] = Some(*x);
        }
        v
    }

    #[test]
    fn no_signal_before_the_baseline_and_none_when_quiet() {
        assert!(findings(&view(24, &[(Metric::PagesInput, 9)], &[(Metric::PagesInput, 600.0)], &[])).is_empty());
        let quiet = view(40, &[], &[(Metric::PagesInput, 20.0), (Metric::CommitPct, 60.0)], &[(Metric::AvailableMb, 8000.0), (Metric::CpuPerfPct, 180.0)]);
        assert!(findings(&quiet).is_empty());
    }

    #[test]
    fn a_sustained_swap_is_memory_paging_but_commit_alone_is_named_so() {
        let swap = view(40, &[(Metric::PagesInput, 4)], &[(Metric::PagesInput, 600.0)], &[]);
        let f = findings(&swap);
        assert_eq!(f.len(), 1);
        assert_eq!((f[0].kind, f[0].level), (0, 2), "one signal, severe paging");
        assert!(f[0].detail.contains("600"), "{}", f[0].detail);

        let commit = view(40, &[(Metric::CommitPct, 40)], &[(Metric::CommitPct, 92.0), (Metric::PagesInput, 5.0)], &[]);
        let f = findings(&commit);
        assert_eq!(f.len(), 1);
        assert!(f[0].title.contains("Committed") || f[0].title.contains("\u{5df2}\u{63d0}\u{4ea4}"), "{}", f[0].title);
    }

    #[test]
    fn driver_disk_and_throttle_need_repeated_samples() {
        let one = view(40, &[(Metric::InterruptPct, 1), (Metric::DiskQueue, 1)], &[(Metric::InterruptPct, 8.0), (Metric::DiskQueue, 4.0)], &[]);
        assert!(findings(&one).is_empty(), "a single spike is not a verdict");
        let driver = view(40, &[(Metric::InterruptPct, 4)], &[(Metric::InterruptPct, 8.0)], &[]);
        assert_eq!(findings(&driver)[0].kind, 2);
        let disk = view(40, &[(Metric::DiskQueue, 3)], &[(Metric::DiskQueue, 4.0)], &[]);
        assert_eq!(findings(&disk)[0].kind, 1);
        let low_clock = view(40, &[(Metric::CpuPerfPct, 3)], &[], &[(Metric::CpuPerfPct, 70.0)]);
        assert_eq!(findings(&low_clock)[0].kind, 3);
    }

    #[test]
    fn cpu_shape_signals_need_a_pinned_core_or_a_real_queue() {
        let core = view(40, &[(Metric::BusiestCorePct, 8)], &[(Metric::BusiestCorePct, 99.0)], &[]);
        let f = findings(&core);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].kind, 4);
        assert!(f[0].detail.contains("99"), "{}", f[0].detail);

        let mut queue = view(40, &[(Metric::ProcessorQueue, 8)], &[(Metric::ProcessorQueue, 20.0)], &[]);
        queue.latest.logical = 16;
        let f = findings(&queue);
        assert_eq!(f[0].kind, 5);
        // Below the core count, threads are not waiting: no signal.
        queue.p99[Metric::ProcessorQueue.index()] = Some(10.0);
        assert!(findings(&queue).is_empty());

        // A single hot sample is not enough for either.
        let brief = view(40, &[(Metric::BusiestCorePct, 2)], &[(Metric::BusiestCorePct, 99.0)], &[]);
        assert!(findings(&brief).is_empty());
    }

    #[test]
    fn the_busiest_core_can_carry_the_throttle_signal_alone() {
        let v = view(40, &[(Metric::BusiestCorePerfPct, 3)], &[], &[(Metric::BusiestCorePerfPct, 70.0)]);
        let f = findings(&v);
        assert_eq!(f.len(), 1);
        assert_eq!((f[0].kind, f[0].level), (3, 2));
        assert!(f[0].detail.contains("70"), "{}", f[0].detail);
        assert!(f[0].detail.contains("\u{2014}") || f[0].detail.contains("P1"), "{}", f[0].detail);
    }

    #[test]
    fn frame_time_alone_names_the_compositor() {
        let mut v = view(40, &[], &[], &[]);
        v.frame = diag::FrameView { available: true, bad: 5, total: 100, max_ms: Some(80.0), max_at: Some(1.0), p99_ms: Some(18.0), last_ms: Some(16.0), failed: false };
        let f = findings(&v);
        assert_eq!(f.len(), 1, "quiet counters, frame time over the line");
        assert_eq!(f[0].kind, 6);
        assert!(f[0].detail.contains("80.0"), "{}", f[0].detail);
        // One 34 ms interval is not enough evidence: it can be a single dropped composition.
        v.frame.bad = 1;
        v.frame.max_ms = Some(34.0);
        assert!(findings(&v).is_empty());
    }

    #[test]
    fn consumers_sort_by_the_clicked_column_and_filter_by_name() {
        let g = |key: &str, name: &str, cpu: f32, memory: u64, io: f64, gpu: f32| AppGroup {
            key: key.into(),
            name: name.into(),
            count: 1,
            cpu,
            memory,
            working_set: memory,
            commit: memory,
            peak: memory,
            io_bps: io,
            gpu,
            has_window: true,
            system: false,
            top: 0,
            root: 0,
            icon: None,
        };
        let groups = [g("a.exe", "Alpha", 90.0, 10, 0.0, 1.0), g("b.exe", "Bravo", 5.0, 900, 10.0, 3.0), g("c.exe", "Charlie", 30.0, 100, 5.0, 2.0)];
        let mut stats = HashMap::new();
        stats.insert("b.exe".to_string(), ConsumerStat { faults_per_s: 900.0, commit_delta_bps: 1_000_000.0 });
        stats.insert("c.exe".to_string(), ConsumerStat { faults_per_s: 100.0, commit_delta_bps: 5_000_000.0 });
        let keys = |v: Vec<&AppGroup>| v.iter().map(|g| g.key.clone()).collect::<Vec<_>>();
        // Every column has its own order; faults with the largest first is the default, because
        // a CPU order hides the small system process that is paging.
        assert_eq!(keys(consumer_order(&groups, "", SortCol::Cpu, false, &stats)), ["a.exe", "c.exe", "b.exe"]);
        assert_eq!(keys(consumer_order(&groups, "", SortCol::Commit, false, &stats)), ["b.exe", "c.exe", "a.exe"]);
        assert_eq!(keys(consumer_order(&groups, "", SortCol::WorkingSet, false, &stats)), ["b.exe", "c.exe", "a.exe"]);
        assert_eq!(keys(consumer_order(&groups, "", SortCol::CommitDelta, false, &stats)), ["c.exe", "b.exe", "a.exe"]);
        assert_eq!(keys(consumer_order(&groups, "", SortCol::Faults, false, &stats)), ["b.exe", "c.exe", "a.exe"]);
        assert_eq!(keys(consumer_order(&groups, "", SortCol::Disk, false, &stats)), ["b.exe", "c.exe", "a.exe"]);
        assert_eq!(keys(consumer_order(&groups, "", SortCol::Gpu, false, &stats)), ["b.exe", "c.exe", "a.exe"]);
        // A second click turns the order around.
        assert_eq!(keys(consumer_order(&groups, "", SortCol::Cpu, true, &stats)), ["b.exe", "c.exe", "a.exe"]);
        assert_eq!(keys(consumer_order(&groups, "", SortCol::Faults, true, &stats)), ["a.exe", "c.exe", "b.exe"]);
        // The filter sees the image key and the display name, ignoring case.
        assert_eq!(keys(consumer_order(&groups, "BRA", SortCol::Cpu, false, &stats)), ["b.exe"]);
        assert_eq!(keys(consumer_order(&groups, "char", SortCol::Cpu, false, &stats)), ["c.exe"]);
        assert!(consumer_order(&groups, "nothing", SortCol::Cpu, false, &stats).is_empty());
    }

    #[test]
    fn a_mark_names_the_nearest_sample_and_the_first_crossing() {
        let mut mark = diag::Mark { id: 1, label: "12:00:00".into(), at: 0.0, pending: false, samples: Vec::new(), fast: Vec::new(), frames: Vec::new(), fg: diag::Foreground::default(), engines: Vec::new() };
        for i in -10..=10 {
            let mut s = diag::DiagSample::new(i as f32 * 0.2);
            let pages = if i >= -2 { 600.0 } else { 5.0 };
            s.set(Metric::PagesInput, Some(pages));
            mark.samples.push(s);
        }
        let rows = diag::mark_rows(&mark);
        let row = rows.iter().find(|r| r.metric == Metric::PagesInput).unwrap();
        assert_eq!(row.first_bad, Some(-0.4));
        assert_eq!(row.at_mark, Some(600.0));
    }
}
