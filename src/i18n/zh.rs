//! The Simplified Chinese dictionary: `lookup` maps the English UI text to its Chinese
//! translation. Entries live next to the page they are used on; text that has no entry
//! stays English.

use std::collections::HashMap;
use std::sync::OnceLock;

mod chrome;
mod diagnostics;
mod dialogs;
mod performance;
mod processes;
mod settings;
mod shared;
mod summary;

pub(super) fn lookup(text: &str) -> Option<&'static str> {
    type Exactly = HashMap<&'static str, &'static str>;
    type Folded = HashMap<String, &'static str>;
    static MAPS: OnceLock<(Exactly, Folded)> = OnceLock::new();
    let (exact, folded) = MAPS.get_or_init(|| {
        let mut exact = Exactly::new();
        let mut folded = Folded::new();
        for entries in [shared::ENTRIES, chrome::ENTRIES, summary::ENTRIES, performance::ENTRIES, processes::ENTRIES, settings::ENTRIES, dialogs::ENTRIES, diagnostics::ENTRIES] {
            for &(english, chinese) in entries {
                exact.entry(english).or_insert(chinese);
                folded.entry(english.to_lowercase()).or_insert(chinese);
            }
        }
        (exact, folded)
    });
    exact.get(text).copied().or_else(|| folded.get(&text.to_lowercase()).copied())
}
