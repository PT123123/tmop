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
//! the GPU engines and the marks. CPU performance and total CPU have no rows of their own: the
//! signals and marks still read them, and the live strip already shows CPU use.

use super::health::{self, app_groups, level_of, AppGroup, Level, CPU_LEVELS, DISK_LEVELS, GPU_LEVELS, MEMORY_LEVELS};
use super::kit;
use super::performance::bytes_pair;
use super::theme;
use super::widgets::{self, Button, ButtonSize, Icon, ScrollArea029 as _};
use super::{App, Device, FrameData, Page};
use crate::i18n::{t, td, tf};
use crate::metrics::diag::{self, Metric, View};
use crate::metrics::Series;
use crate::process::{format_bytes, format_rate};
use crate::tray::{self, Shortcut};
use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Rect, Sense, Stroke};
use std::sync::Arc;
use std::time::Duration;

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
const SPIKE_ROWS: [Metric; 8] = [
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
/// clicking it again turns the order around, as on the Summary page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SortCol {
    #[default]
    Cpu,
    Memory,
    Disk,
    Gpu,
}

impl SortCol {
    fn title(self) -> &'static str {
        match self {
            SortCol::Cpu => "CPU",
            SortCol::Memory => "Memory",
            SortCol::Disk => "Disk",
            SortCol::Gpu => "GPU",
        }
    }

    fn id(self) -> &'static str {
        match self {
            SortCol::Cpu => "cpu",
            SortCol::Memory => "memory",
            SortCol::Disk => "disk",
            SortCol::Gpu => "gpu",
        }
    }

    fn value(self, g: &AppGroup) -> f64 {
        match self {
            SortCol::Cpu => g.cpu as f64,
            SortCol::Memory => g.memory as f64,
            SortCol::Disk => g.io_bps,
            SortCol::Gpu => g.gpu as f64,
        }
    }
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
            consumer_sort: SortCol::Cpu,
            consumer_asc: false,
            consumer_filter: String::new(),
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
        for s in &mut self.series {
            *s = Series::new(SPARK_SAMPLES);
        }
        if !keep {
            self.sampler = None;
            self.failed = false;
            self.selected_mark = None;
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
            let dst = &mut self.series[m.index()];
            dst.values.clear();
            for sample in &v.spark {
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
        let order = consumer_order(groups, &filter, sort, asc);
        // The icons of the rows the card shows; the cache is asked here so the drawing closure
        // only reads them.
        let icons: Vec<Option<super::icons::IconSprite>> = order
            .iter()
            .take(8)
            .map(|g| g.icon.and_then(|i| fd.rows.get(i)).and_then(|r| self.icons.for_process(r.pid, r.path.as_deref())))
            .collect();
        let samples = self.diag.view.as_ref().map_or(0, sample_count);
        let secs = self.diag.view.as_ref().map_or(0.0, |v| v.latest.at);
        let every = interval_text(self.diag_interval_ms() as u64);
        let every = if self.settings.general.game_mode && self.settings.diagnostics.sample_interval_ms < 1000 {
            format!("{every} (game mode)")
        } else {
            every
        };
        let subtitle = if samples == 0 {
            tf("Every {} \u{b7} waiting for the first sample", &[&every])
        } else {
            tf("Every {} \u{b7} {} samples over {} s \u{b7} P99 of the last {} s", &[&every, &samples, &format!("{secs:.0}"), &format!("{:.0}", self.diag.view.as_ref().map_or(0.0, |v| v.ring_secs))])
        };
        let body = self.page_title(ui, &pal, crate::i18n::t("Diagnostics"), &subtitle);
        let mut act = Actions::default();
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
                    let fact_a = Some(tf("Committed {} of {} \u{b7} paging file {} \u{b7} compressed {} (peak {})", &[
                        &format_bytes(v.latest.commit_bytes),
                        &format_bytes(v.latest.commit_limit),
                        &value_text(v.latest.get(Metric::PagefilePct), Metric::PagefilePct),
                        &compressed,
                        &peak,
                    ]));
                    let fact_b = Some(tf("Worst and hits run since the sampler started \u{b7} P99/P1 over {} s \u{b7} {} logical CPUs", &[&format!("{:.0}", v.ring_secs), &v.latest.logical]));
                    if w >= TWO_COL_MIN {
                        let lw = (w - GAP) * 0.5;
                        let ha = self.diag_metric_card(ui, fd, top.x, y, lw, t("A \u{b7} MEMORY CAPACITY"), &right, &Metric::MEMORY, v, fact_a);
                        let hb = self.diag_metric_card(ui, fd, top.x + lw + GAP, y, w - lw - GAP, t("B \u{b7} SPIKE EVIDENCE"), &right, &SPIKE_ROWS, v, fact_b);
                        y += ha.max(hb) + GAP;
                    } else {
                        y += self.diag_metric_card(ui, fd, top.x, y, w, t("A \u{b7} MEMORY CAPACITY"), &right, &Metric::MEMORY, v, fact_a) + GAP;
                        y += self.diag_metric_card(ui, fd, top.x, y, w, t("B \u{b7} SPIKE EVIDENCE"), &right, &SPIKE_ROWS, v, fact_b) + GAP;
                    }
                    if w >= TWO_COL_MIN {
                        let lw = (w - GAP) * 0.58;
                        let hc = Self::diag_consumers_card(ui, fd, top.x, y, lw, groups, &order, &icons, &mut sort, &mut asc, &mut filter, &mut act);
                        let he = self.diag_engine_card(ui, fd, top.x + lw + GAP, y, w - lw - GAP, v);
                        y += hc.max(he) + GAP;
                    } else {
                        y += Self::diag_consumers_card(ui, fd, top.x, y, w, groups, &order, &icons, &mut sort, &mut asc, &mut filter, &mut act) + GAP;
                        y += self.diag_engine_card(ui, fd, top.x, y, w, v) + GAP;
                    }
                    y += self.diag_marks_card(ui, fd, top.x, y, w, v, &mut act) + GAP;
                    if let Some(mark) = self.diag.selected_mark.and_then(|id| v.marks.iter().find(|m| m.id == id)) {
                        y += self.diag_mark_detail(ui, fd, top.x, y, w, mark) + GAP;
                    }
                    if !v.missing.is_empty() {
                        y += self.diag_missing_card(ui, fd, top.x, y, w, &v.missing) + GAP;
                    }
                } else {
                    // The process list is useful before the counters start, too.
                    y += Self::diag_consumers_card(ui, fd, top.x, y, w, groups, &order, &icons, &mut sort, &mut asc, &mut filter, &mut act) + GAP;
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
        self.apply_diag_actions(act, ui.ctx());
        if self.diag.sampler.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(self.diag_interval_ms() as u64));
        }
    }

    /// "12 samples - 34 s" for the two table cards.
    fn diag_samples_right(&self) -> String {
        let Some(v) = &self.diag.view else { return String::new() };
        tf("{} samples \u{b7} {} s run", &[&sample_count(v), &format!("{:.0}", v.latest.at)])
    }

    /// One of the two counter cards. The values carry the threshold state in their colour (white
    /// normal, yellow crossed at some point, red over the threshold now); the threshold itself is
    /// in the row's hover. A and B sit side by side on a wide page.
    #[allow(clippy::too_many_arguments)]
    fn diag_metric_card(&self, ui: &mut egui::Ui, fd: &FrameData<'_>, x: f32, y: f32, w: f32, title: &str, right: &str, metrics: &[Metric], v: &View, fact: Option<String>) -> f32 {
        let pal = fd.pal;
        let status = theme::status(&pal);
        let fact_h = if fact.is_some() { 19.0 } else { 0.0 };
        let h = CARD_HEAD + fact_h + 18.0 + metrics.len() as f32 * ROW_H + CARD_PAD;
        let p = ui.painter().clone();
        let content = kit::section_card(&p, Rect::from_min_size(pos2(x, y), vec2(w, h)), &pal, title, right);
        let mut top = content.top();
        if let Some(fact) = &fact {
            p.with_clip_rect(content).text(pos2(content.left(), top), Align2::LEFT_TOP, fact, theme::ui(11.0), pal.text_faint);
            top += fact_h;
        }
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
        p.text(pos2(spark_head.right(), head_y), Align2::RIGHT_TOP, tf("Last {} samples", &[&v.spark.len()]), head_font, pal.text_faint);
        top += 18.0;
        let logical = v.latest.logical;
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
            clip.text(pos2(x_label + 11.0, cy), Align2::LEFT_CENTER, t(m.label()), theme::ui(12.5), pal.text);
            clip.text(pos2(x_now + num_w - 4.0, cy), Align2::RIGHT_CENTER, current_text(v, *m), theme::mono_medium(12.0), cur_color);
            clip.text(pos2(x_worst + num_w - 4.0, cy), Align2::RIGHT_CENTER, value_text(worst, *m), theme::mono(12.0), worst_color);
            clip.text(pos2(x_p + num_w - 4.0, cy), Align2::RIGHT_CENTER, value_text(pct, *m), theme::mono(12.0), pct_color);
            clip.text(pos2(x_hit + hit_w - 4.0, cy), Align2::RIGHT_CENTER, format!("{}", stat.bad), theme::mono(12.0), hit_color);
            let spark = Rect::from_min_max(pos2(x_spark, cy - 7.0), pos2(content.right(), cy + 7.0));
            if spark.width() > 20.0 {
                let range = spark_range(fd, v, *m);
                widgets::sparkline_unsynced(&p, spark, &[(&self.diag.series[m.index()], metric_color(fd, *m), range)], 0.10);
            }
            p.line_segment([pos2(row.left(), row.bottom()), pos2(row.right(), row.bottom())], Stroke::new(1.0_f32, pal.row_rule()));
            // The value is on the row; the threshold and the times it happened are a hover away.
            let resp = ui.interact(row, ui.scope_id().with(("diag-metric", m.key())), Sense::hover());
            let age = |at: Option<f32>| at.map(|at| format!("{:.1}", (v.latest.at - at).max(0.0))).unwrap_or_else(|| "\u{2014}".into());
            let text = tf("Signal when {}. Worst {} at {} s ago; last crossing {} s ago.", &[&t(m.threshold_text()), &value_text(worst, *m), &age(worst_at), &age(stat.last_bad)]);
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
            let (x_now, x_peak) = (content.left() + content.width() * 0.74, content.left() + content.width() * 0.90);
            let cy = content.top() + 2.0;
            p.text(pos2(content.left(), cy), Align2::LEFT_TOP, t("Engine"), theme::semibold(10.5), pal.text_faint);
            p.text(pos2(x_now + 30.0, cy), Align2::RIGHT_TOP, t("Now"), theme::semibold(10.5), pal.text_faint);
            p.text(pos2(x_peak + 30.0, cy), Align2::RIGHT_TOP, t("Peak"), theme::semibold(10.5), pal.text_faint);
            let mut yy = content.top() + 18.0;
            for (name, e) in v.engines.iter().take(8) {
                let row = Rect::from_min_size(pos2(content.left(), yy), vec2(content.width(), ROW_H));
                let clip = p.with_clip_rect(row);
                clip.text(pos2(content.left(), row.center().y), Align2::LEFT_CENTER, td(name), theme::mono(11.0), pal.text_dim);
                clip.text(pos2(x_now + 30.0, row.center().y), Align2::RIGHT_CENTER, format!("{:.0}%", e.current), theme::mono_medium(12.0), pal.text);
                clip.text(pos2(x_peak + 30.0, row.center().y), Align2::RIGHT_CENTER, format!("{:.0}%", e.peak), theme::mono(12.0), if e.peak >= 99.0 { theme::status(&pal).warn } else { pal.text_dim });
                p.line_segment([pos2(row.left(), row.bottom()), pos2(row.right(), row.bottom())], Stroke::new(1.0_f32, pal.row_rule()));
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
        let (w_gpu, w_disk, w_mem, w_cpu) = (44.0, 76.0, 76.0, 96.0);
        let x_gpu = content.right();
        let x_disk = x_gpu - w_gpu;
        let x_mem = x_disk - w_disk;
        let x_cpu = x_mem - w_mem;
        let app_end = x_cpu - w_cpu;
        let head_y = content.top() + 2.0;
        let head_font = theme::semibold(10.5);
        p.text(pos2(content.left(), head_y), Align2::LEFT_TOP, t("App"), head_font.clone(), pal.text_faint);
        // The numeric headings sort the list; the active one shows its direction.
        for (col, x) in [(SortCol::Cpu, x_cpu), (SortCol::Memory, x_mem), (SortCol::Disk, x_disk), (SortCol::Gpu, x_gpu)] {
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
            let resp = ui
                .interact(row, ui.scope_id().with(("diag-consumer", &g.key)), Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(tf("Click to open {} in Processes", &[&g.name]));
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
            p.text(pos2(x_mem, cy), Align2::RIGHT_CENTER, format_bytes(g.memory as f64), theme::mono(11.5), pal.text_table());
            let disk = if g.io_bps >= 1.0 { format_rate(g.io_bps) } else { "\u{2014}".to_string() };
            p.text(pos2(x_disk, cy), Align2::RIGHT_CENTER, disk, theme::mono(11.5), if g.io_bps >= 1.0 { pal.text_table() } else { pal.text_faint });
            let gpu = if g.gpu >= 0.05 { format!("{:.0}%", g.gpu) } else { "\u{2014}".to_string() };
            p.text(pos2(x_gpu, cy), Align2::RIGHT_CENTER, gpu, theme::mono(11.5), if g.gpu >= 0.05 { pal.text_table() } else { pal.text_faint });
            if resp.clicked() {
                if let Some(r) = fd.rows.get(g.top) {
                    act.select_process = Some((r.pid, r.create_time));
                }
            }
            yy += CONSUMER_ROW_H;
        }
        h
    }

    /// The marks as compact chips; a click shows the 10 s around that moment below. The buttons
    /// on the heading are the page's actions: mark now, copy the report, clear the run.
    #[allow(clippy::too_many_arguments)]
    fn diag_marks_card(&self, ui: &mut egui::Ui, fd: &FrameData<'_>, x: f32, y: f32, w: f32, v: &View, act: &mut Actions) -> f32 {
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
        p.text(pos2(rect.left() + 22.0 + title_w + 12.0, rect.top() + 18.0), Align2::LEFT_TOP, count, theme::mono(11.0), pal.text_faint);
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
            let trailing = if mark.pending { t("capturing\u{2026}").to_string() } else { format!("{} \u{b7} \u{2713}", mark.samples.len()) };
            p.text(pos2(r.right() - 10.0, r.center().y), Align2::RIGHT_CENTER, trailing, theme::mono(10.5), color);
            let resp = resp.on_hover_text(tf("\u{b1}10 s \u{b7} {} samples", &[&mark.samples.len()]));
            if resp.clicked() {
                act.select_mark = Some(mark.id);
            }
        }
        h
    }

    /// One mark, read the way the advice says: the metrics that crossed a threshold in the 10 s
    /// each side, worst and first. Only crossed rows are listed, so the card stays short.
    fn diag_mark_detail(&self, ui: &mut egui::Ui, fd: &FrameData<'_>, x: f32, y: f32, w: f32, mark: &diag::Mark) -> f32 {
        let pal = fd.pal;
        let status = theme::status(&pal);
        let mut rows: Vec<_> = diag::mark_rows(mark).into_iter().filter(|r| r.bad > 0).collect();
        rows.sort_by(|a, b| match (a.first_bad, b.first_bad) {
            (Some(a), Some(b)) => a.total_cmp(&b),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        });
        let text_h = 54.0;
        let table_h = if rows.is_empty() { 0.0 } else { 18.0 + rows.len() as f32 * 24.0 };
        let h = CARD_HEAD + text_h + table_h + CARD_PAD;
        let p = ui.painter().clone();
        let content = kit::section_card(&p, Rect::from_min_size(pos2(x, y), vec2(w, h)), &pal, t("MARK DETAIL"), &mark.label);
        let first = rows.first();
        let (line1, line2) = match first {
            Some(r) => {
                let offset = r.first_bad.unwrap_or(0.0);
                (tf("First threshold crossing: {} at {} s relative to the mark.", &[&t(r.metric.label()), &format!("{offset:+.1}")]), t(mark_hint(r.metric)).to_string())
            }
            None => (t("No threshold was crossed in the 20 s around this mark.").to_string(), t("The hitch may be a frame time or compositor problem: capture MsBetweenPresents with PresentMon.").to_string()),
        };
        let line3 = match diag::busiest_at(mark) {
            Some((core, pct, perf)) => tf("At the mark: core #{} at {}; performance {}.", &[&core, &Metric::BusiestCorePct.format(pct), &value_text(perf, Metric::BusiestCorePerfPct)]),
            None => t("No per-core reading around this mark.").to_string(),
        };
        p.with_clip_rect(content).text(pos2(content.left(), content.top()), Align2::LEFT_TOP, line1, theme::ui(12.5), pal.text);
        p.with_clip_rect(content).text(pos2(content.left(), content.top() + 19.0), Align2::LEFT_TOP, line2, theme::ui(11.0), pal.text_faint);
        p.with_clip_rect(content).text(pos2(content.left(), content.top() + 38.0), Align2::LEFT_TOP, line3, theme::ui(11.0), pal.text_dim);
        if rows.is_empty() {
            return h;
        }
        let head_y = content.top() + text_h;
        let (label_w, num_w, first_w, hit_w) = (content.width() * 0.27, content.width() * 0.145, content.width() * 0.15, content.width() * 0.075);
        let x_before = content.left() + label_w;
        let x_at = x_before + num_w;
        let x_peak = x_at + num_w;
        let x_first = x_peak + num_w;
        let x_hit = x_first + first_w;
        let head_font = theme::semibold(10.5);
        p.text(pos2(content.left(), head_y), Align2::LEFT_TOP, t("Metric"), head_font.clone(), pal.text_faint);
        for (x, label) in [(x_before, t("10 s before")), (x_at, t("At mark")), (x_peak, t("Worst")), (x_first, t("First crossing")), (x_hit, t("Hits"))] {
            let w_col = if x == x_before || x == x_first { first_w } else if x == x_hit { hit_w } else { num_w };
            p.text(pos2(x + w_col - 4.0, head_y), Align2::RIGHT_TOP, label, head_font.clone(), pal.text_faint);
        }
        let mut yy = head_y + 18.0;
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
            (t("Disk queue and disk busy rise together"), t("I/O contention"), t("Move the heavy folder (game, build, target/) to another SSD.")),
            (t("DPC / interrupt time rises"), t("A driver owns the kernel"), t("WPR/WPA or LatencyMon names the .sys; a faster GPU will not help.")),
            (t("CPU performance drops while busy"), t("Power/thermal limit"), t("Cooling first, then PL1/PL2. This is where the 125 W question matters.")),
            (t("One logical CPU pinned at \u{2265}95%"), t("Single-thread limit"), t("Find the process/thread, cap the frame rate; more cores usually do not help.")),
            (t("Processor queue above the core count"), t("All cores saturated"), t("Find the process or reduce parallel jobs; a runaway service can do it too.")),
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
        p.with_clip_rect(content).text(pos2(content.left(), content.top()), Align2::LEFT_TOP, t("These counters say what kind of resource is in the way, not which driver or frame. Naming the .sys needs an ETW trace; a game's hitch needs its frame times."), theme::ui(11.5), pal.text_dim);
        let code = Rect::from_min_size(pos2(content.left(), content.top() + 34.0), vec2((content.width() - 20.0).min(620.0), 64.0));
        kit::code_box(ui, code, &pal, t("WPR (elevated PowerShell)"), "wpr -start GeneralProfile -filemode\nwpr -stop tmop-trace.etl");
        p.with_clip_rect(content).text(pos2(content.left(), code.bottom() + 8.0), Align2::LEFT_TOP, t("PresentMon: log MsBetweenPresents and read its P99 and max. That is the only direct measurement of \u{201c}it hitched\u{201d}; it stays out of this sampler."), theme::ui(11.0), pal.text_faint);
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
            d.push_str(t("If the hitch remains, capture frame time with PresentMon and driver time with WPR."));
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
        let right = v.map_or(String::new(), |v| tf("{} samples \u{b7} P99 over {} s", &[&sample_count(v), &format!("{:.0}", v.ring_secs)]));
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
                combo.response.on_hover_text(t("Sampling interval"));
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
    }
}

fn metric_color(fd: &FrameData<'_>, m: Metric) -> Color32 {
    match m {
        Metric::CommitPct | Metric::PagefilePct | Metric::PagesInput | Metric::AvailableMb => fd.metric("memory"),
        Metric::DpcPct | Metric::InterruptPct | Metric::CpuPerfPct | Metric::CpuPct | Metric::BusiestCorePct | Metric::ProcessorQueue | Metric::BusiestCorePerfPct => fd.metric("cpu"),
        Metric::DiskQueue | Metric::DiskTimePct => fd.metric("disk"),
        Metric::GpuPct => fd.metric("gpu"),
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
fn consumer_order<'a>(groups: &'a [AppGroup], filter: &str, sort: SortCol, asc: bool) -> Vec<&'a AppGroup> {
    let filter = filter.trim().to_lowercase();
    let mut order: Vec<&AppGroup> = groups
        .iter()
        .filter(|g| filter.is_empty() || g.key.contains(&filter) || g.name.to_lowercase().contains(&filter))
        .collect();
    let desc = !asc;
    order.sort_by(|a, b| {
        let by_value = sort.value(b).total_cmp(&sort.value(a));
        let by = if desc { by_value } else { by_value.reverse() };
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
    Metric::ALL.iter().map(|m| v.stats[m.index()].count).max().unwrap_or(0)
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
        let keys = |v: Vec<&AppGroup>| v.iter().map(|g| g.key.clone()).collect::<Vec<_>>();
        // Every column has its own order; CPU with the largest first is the default.
        assert_eq!(keys(consumer_order(&groups, "", SortCol::Cpu, false)), ["a.exe", "c.exe", "b.exe"]);
        assert_eq!(keys(consumer_order(&groups, "", SortCol::Memory, false)), ["b.exe", "c.exe", "a.exe"]);
        assert_eq!(keys(consumer_order(&groups, "", SortCol::Disk, false)), ["b.exe", "c.exe", "a.exe"]);
        assert_eq!(keys(consumer_order(&groups, "", SortCol::Gpu, false)), ["b.exe", "c.exe", "a.exe"]);
        // A second click turns the order around.
        assert_eq!(keys(consumer_order(&groups, "", SortCol::Cpu, true)), ["b.exe", "c.exe", "a.exe"]);
        // The filter sees the image key and the display name, ignoring case.
        assert_eq!(keys(consumer_order(&groups, "BRA", SortCol::Cpu, false)), ["b.exe"]);
        assert_eq!(keys(consumer_order(&groups, "char", SortCol::Cpu, false)), ["c.exe"]);
        assert!(consumer_order(&groups, "nothing", SortCol::Cpu, false).is_empty());
    }

    #[test]
    fn a_mark_names_the_nearest_sample_and_the_first_crossing() {
        let mut mark = diag::Mark { id: 1, label: "12:00:00".into(), at: 0.0, pending: false, samples: Vec::new() };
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
