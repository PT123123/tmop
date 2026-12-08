//! A PDH query with named counters, shared by the ordinary collector and the diagnostics
//! sampler.

use std::collections::HashMap;
use windows::core::PCWSTR;
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhGetFormattedCounterValue, PdhOpenQueryW, PDH_FMT, PDH_FMT_COUNTERVALUE, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_HCOUNTER, PDH_HQUERY,
};

/// PDH_FMT_DOUBLE | PDH_FMT_NOCAP100
const FMT: PDH_FMT = PDH_FMT(0x0000_0200 | 0x0000_8000);
const PDH_MORE_DATA: u32 = 0x8000_07D2;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A PDH query with the counters of `paths` that this machine knows.
pub struct Pdh {
    query: PDH_HQUERY,
    counters: HashMap<&'static str, PDH_HCOUNTER>,
}

impl Pdh {
    /// Opens a query and adds `paths` (PDH's English names, whatever the system language).
    /// Returns `None` when the query itself cannot be opened; a counter this machine does not
    /// have is just missing (see [`Pdh::has`]).
    pub fn new(paths: &[(&'static str, &str)]) -> Option<Self> {
        let mut query = PDH_HQUERY::default();
        if unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) } != 0 {
            return None;
        }
        let mut counters = HashMap::new();
        for (key, path) in paths {
            let w = wide(path);
            let mut c = PDH_HCOUNTER::default();
            if unsafe { PdhAddEnglishCounterW(query, PCWSTR(w.as_ptr()), 0, &mut c) } == 0 {
                counters.insert(*key, c);
            }
        }
        unsafe {
            PdhCollectQueryData(query);
        }
        Some(Self { query, counters })
    }

    pub fn collect(&self) {
        unsafe {
            PdhCollectQueryData(self.query);
        }
    }

    pub fn has(&self, key: &str) -> bool {
        self.counters.contains_key(key)
    }

    pub fn value(&self, key: &str) -> Option<f64> {
        let c = *self.counters.get(key)?;
        let mut v = PDH_FMT_COUNTERVALUE::default();
        let st = unsafe { PdhGetFormattedCounterValue(c, FMT, None, &mut v) };
        if st != 0 || v.CStatus > 1 {
            return None;
        }
        Some(unsafe { v.Anonymous.doubleValue })
    }

    pub fn array(&self, key: &str) -> Vec<(String, f64)> {
        let Some(&c) = self.counters.get(key) else { return Vec::new() };
        let mut size = 0u32;
        let mut count = 0u32;
        let st = unsafe { PdhGetFormattedCounterArrayW(c, FMT, &mut size, &mut count, None) };
        if st != PDH_MORE_DATA || size == 0 {
            return Vec::new();
        }
        // u64 backing keeps the item structs aligned.
        let mut buf = vec![0u64; (size as usize).div_ceil(8) + 1];
        let items = buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
        let st = unsafe { PdhGetFormattedCounterArrayW(c, FMT, &mut size, &mut count, Some(items)) };
        if st != 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count as usize {
            let it = unsafe { &*items.add(i) };
            if it.FmtValue.CStatus > 1 {
                continue;
            }
            let name = unsafe { it.szName.to_string() }.unwrap_or_default();
            out.push((name, unsafe { it.FmtValue.Anonymous.doubleValue }));
        }
        out
    }
}

impl Drop for Pdh {
    fn drop(&mut self) {
        unsafe {
            PdhCloseQuery(self.query);
        }
    }
}
