//! Texture cache of process / file icons, extracted on a worker thread.
//!
//! The shell icons are 16 px squares, so instead of one GL texture per program (a long-running
//! TMOP meets hundreds, and every texture has driver-side overhead on an iGPU) they live in one
//! small atlas. Its 256 slots are filled on demand and evicted least-recently-used first; a
//! hidden window drops the atlas entirely.

use eframe::egui::{self, pos2, Color32, ColorImage, Rect, TextureHandle, TextureId, TextureOptions};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};

type Done = Arc<Mutex<Vec<(String, Option<crate::pro::icons::IconImage>)>>>;

/// One icon cell in the atlas: the 16 px image and a 1 px transparent gutter, so linear
/// filtering at an edge does not blend the neighbouring icon in.
pub const ICON_PX: usize = 16;
const GUTTER: usize = 1;
const CELL: usize = ICON_PX + 2 * GUTTER;
const COLS: usize = 16;
const ROWS: usize = 16;
const ATLAS_PX: usize = CELL * COLS;
/// Icons kept at once. 256 is far more than a page or the top-consumers card shows; the LRU
/// order makes room for the icons a later page needs.
const SLOTS: usize = COLS * ROWS;

/// The atlas texture and the part of it one icon occupies.
#[derive(Clone, Copy, Debug)]
pub struct IconSprite {
    pub id: TextureId,
    pub uv: Rect,
}

pub struct IconCache {
    /// The shared icon atlas; created when the first icon arrives.
    atlas: Option<TextureHandle>,
    /// Key occupying each slot (`None`: free).
    slots: Vec<Option<String>>,
    /// Key → slot.
    map: HashMap<String, usize>,
    /// Used slots, least recently asked for first.
    lru: VecDeque<usize>,
    /// Slots never used yet.
    free: VecDeque<usize>,
    /// Paths the shell had no icon for: not asked again until the cache is cleared.
    failed: HashSet<String>,
    pending: HashSet<String>,
    tx: Option<Sender<String>>,
    done: Done,
}

impl IconCache {
    pub fn new(ctx: &egui::Context) -> Self {
        let (tx, rx) = channel::<String>();
        let done: Done = Arc::default();
        let out = done.clone();
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new().name("tmop-icons".into()).spawn(move || {
            #[cfg(windows)]
            // SAFETY: COM must be initialised on the thread that calls SHGetFileInfo.
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
            }
            while let Ok(path) = rx.recv() {
                let img = crate::pro::icons::file_icon(&path);
                if let Ok(mut g) = out.lock() {
                    g.push((path, img));
                }
                ctx.request_repaint();
            }
        });
        Self {
            atlas: None,
            slots: vec![None; SLOTS],
            map: HashMap::new(),
            lru: VecDeque::new(),
            free: (0..SLOTS).collect(),
            failed: HashSet::new(),
            pending: HashSet::new(),
            tx: spawned.ok().map(|_| tx),
            done,
        }
    }

    /// Copies finished icons into the atlas. Call once per frame.
    pub fn poll(&mut self, ctx: &egui::Context) {
        let items: Vec<_> = self.done.lock().map(|mut g| std::mem::take(&mut *g)).unwrap_or_default();
        if items.is_empty() {
            return;
        }
        if self.atlas.is_none() {
            let image = ColorImage::filled([ATLAS_PX, ATLAS_PX], Color32::TRANSPARENT);
            self.atlas = Some(ctx.load_texture("icon-atlas", image, TextureOptions::LINEAR));
        }
        for (path, img) in items {
            self.pending.remove(&path);
            let Some(img) = img else {
                self.failed.insert(path);
                continue;
            };
            self.failed.remove(&path);
            let Some(slot) = self.slot_for(&path) else { continue };
            if img.rgba.len() < img.size * img.size * 4 {
                continue;
            }
            let rgba = if img.size == ICON_PX { img.rgba } else { scale_rgba(&img.rgba, img.size, ICON_PX) };
            let image = super::theme::color_image_unmultiplied([ICON_PX, ICON_PX], &rgba);
            let [x, y] = cell_origin(slot);
            if let Some(atlas) = &mut self.atlas {
                atlas.set_partial([x, y], image, TextureOptions::LINEAR);
            }
        }
    }

    /// The icon of a file, requesting it on first use; `None` until it is extracted.
    pub fn get(&mut self, path: Option<&str>) -> Option<IconSprite> {
        let path = path?;
        if path.is_empty() {
            return None;
        }
        let key = path.to_lowercase();
        if let Some(&slot) = self.map.get(&key) {
            self.touch(slot);
            return self.sprite(slot);
        }
        if self.failed.contains(&key) {
            return None;
        }
        if self.pending.len() < 512 && self.pending.insert(key.clone()) {
            if let Some(tx) = &self.tx {
                let _ = tx.send(key);
            }
        }
        None
    }

    /// Icon for a process: its image, or the kernel's for the built-in system processes.
    pub fn for_process(&mut self, pid: u32, path: Option<&str>) -> Option<IconSprite> {
        match path {
            Some(p) => self.get(Some(p)),
            None if pid == 4 => {
                let k = format!(r"{}\System32\ntoskrnl.exe", std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into()));
                self.get(Some(&k))
            }
            None => None,
        }
    }

    /// Drops every icon texture; the next draw asks for them again. Called while the window is
    /// hidden in the notification area, where no icon is drawn.
    pub fn clear(&mut self) {
        self.atlas = None;
        self.slots.fill(None);
        self.map.clear();
        self.lru.clear();
        self.free = (0..SLOTS).collect();
        self.failed.clear();
    }

    /// The slot for `key`, taking a free one or evicting the least recently used icon.
    fn slot_for(&mut self, key: &str) -> Option<usize> {
        if let Some(&slot) = self.map.get(key) {
            self.touch(slot);
            return Some(slot);
        }
        let slot = match self.free.pop_front() {
            Some(slot) => slot,
            None => {
                let slot = self.lru.pop_front()?;
                if let Some(old) = self.slots[slot].take() {
                    self.map.remove(&old);
                }
                slot
            }
        };
        self.slots[slot] = Some(key.to_string());
        self.map.insert(key.to_string(), slot);
        self.lru.push_back(slot);
        Some(slot)
    }

    /// Marks `slot` as the most recently used.
    fn touch(&mut self, slot: usize) {
        if let Some(i) = self.lru.iter().position(|s| *s == slot) {
            self.lru.remove(i);
        }
        self.lru.push_back(slot);
    }

    fn sprite(&self, slot: usize) -> Option<IconSprite> {
        let atlas = self.atlas.as_ref()?;
        let [x, y] = cell_origin(slot);
        let side = ATLAS_PX as f32;
        let uv = Rect::from_min_max(
            pos2(x as f32 / side, y as f32 / side),
            pos2((x + ICON_PX) as f32 / side, (y + ICON_PX) as f32 / side),
        );
        Some(IconSprite { id: atlas.id(), uv })
    }
}

fn cell_origin(slot: usize) -> [usize; 2] {
    let (col, row) = (slot % COLS, slot / COLS);
    [col * CELL + GUTTER, row * CELL + GUTTER]
}

/// Nearest-neighbour resize of an RGBA icon that the shell reported at another size.
fn scale_rgba(src: &[u8], from: usize, to: usize) -> Vec<u8> {
    let mut out = vec![0; to * to * 4];
    if from == 0 {
        return out;
    }
    for y in 0..to {
        let sy = y * from / to;
        for x in 0..to {
            let sx = x * from / to;
            let si = (sy * from + sx) * 4;
            let di = (y * to + x) * 4;
            out[di..di + 4].copy_from_slice(&src[si..si + 4]);
        }
    }
    out
}
