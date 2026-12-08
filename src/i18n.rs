//! UI language: Chinese (the default) or English.
//!
//! The interface is written in English. [`t`], [`td`] and [`tf`] look each text up in
//! the Simplified Chinese dictionary ([`zh`]) and fall back to the English source for
//! anything it does not have, so a page can be translated in parts without breaking
//! the rest.

use std::borrow::Cow;
use std::fmt::Display;
use std::sync::atomic::{AtomicU8, Ordering};

mod zh;

/// The language the interface is drawn in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    Chinese,
    English,
}

impl Language {
    /// The saved `general.applicationLanguage` value: empty or unknown means Chinese,
    /// `en` and `en-US` mean English.
    pub fn from_setting(value: &str) -> Self {
        if value.trim().to_ascii_lowercase().starts_with("en") {
            Self::English
        } else {
            Self::Chinese
        }
    }

    /// What to save in `general.applicationLanguage`.
    pub fn setting_value(self) -> &'static str {
        match self {
            Self::Chinese => "zh-CN",
            Self::English => "en-US",
        }
    }
}

static CURRENT: AtomicU8 = AtomicU8::new(0);

pub fn set_language(language: Language) {
    CURRENT.store(match language {
        Language::Chinese => 0,
        Language::English => 1,
    }, Ordering::Relaxed);
}

pub fn language() -> Language {
    match CURRENT.load(Ordering::Relaxed) {
        1 => Language::English,
        _ => Language::Chinese,
    }
}

pub fn is_chinese() -> bool {
    language() == Language::Chinese
}

/// `english` in `language`, or the English source when the dictionary has no entry.
pub fn translate(language: Language, english: &'static str) -> &'static str {
    match language {
        Language::English => english,
        Language::Chinese => zh::lookup(english).unwrap_or(english),
    }
}

/// A static UI text in the current language.
pub fn t(english: &'static str) -> &'static str {
    translate(language(), english)
}

/// [`t`] for a text built at run time (a translated label from `to_uppercase()`, for
/// example). Exact matches and case-insensitive matches are looked up.
pub fn td(text: &str) -> Cow<'_, str> {
    if !is_chinese() {
        return Cow::Borrowed(text);
    }
    match zh::lookup(text) {
        Some(chinese) => Cow::Borrowed(chinese),
        None => Cow::Borrowed(text),
    }
}

/// A format template in the current language: each `{}` in the template takes the next
/// argument. Numbers are formatted at the call site, so only plain `{}` is needed.
pub fn tf(template: &'static str, args: &[&dyn Display]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = t(template);
    for arg in args {
        let Some(at) = rest.find("{}") else { break };
        out.push_str(&rest[..at]);
        out.push_str(&arg.to_string());
        rest = &rest[at + 2..];
    }
    out.push_str(rest);
    out
}

/// Fixed phrases inside a sentence whose values are formatted in (the Summary's health
/// detail, for example). Values such as process names stay as they are.
pub fn prose(text: &str) -> String {
    prose_for(language(), text)
}

pub fn prose_for(language: Language, text: &str) -> String {
    if language == Language::English {
        return text.to_string();
    }
    if let Some(chinese) = zh::lookup(text) {
        return chinese.to_string();
    }
    let mut out = text.to_string();
    for &(english, chinese) in PHRASES {
        out = out.replace(english, chinese);
    }
    out
}

/// The English phrases [`prose`] replaces; longer phrases come first.
const PHRASES: &[(&str, &str)] = &[
    (" is taken: another program or Windows itself uses it. Choose another combination.", " 已被占用：另一个程序或 Windows 正在使用它。请换一个组合键。"),
    (" cannot be used as a shortcut.", " 不能用作快捷键。"),
    (" is the busiest app right now (", " 是当前占用最高的应用（"),
    ("% CPU).", "% CPU）。"),
    (" of memory is in use, so ", " 的内存正在使用，因此 "),
    (" of memory is in use. ", " 的内存正在使用。"),
    (" moves data to disk to free some, which makes apps feel slow.", " 会将数据移到磁盘以释放内存，导致应用变慢。"),
    (" of the time, so anything waiting for it feels slow.", "，因此等待它的操作会变慢。"),
    (" of the time.", "。"),
    ("The processor is at ", "处理器占用为 "),
    ("The disk is active ", "磁盘活动时间为 "),
    (" This has lasted ", " 此状态已持续 "),
    (" min.", " 分钟。"),
    (" s.", " 秒。"),
    (" No resource is under pressure.", "没有资源处于高压力状态。"),
    ("No resource is under pressure.", "没有资源处于高压力状态。"),
    ("settings: defaults", "设置：默认值"),
    ("settings: ", "设置："),
    ("。 ", "。"),
    ("1 program has ", "有 1 个程序打开了 "),
    (" programs have ", " 个程序打开了 "),
    (" open:", "："),
    ("the system", "系统"),
    ("No program has this file open.", "没有程序打开此文件。"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_unknown_settings_mean_chinese() {
        assert_eq!(Language::from_setting(""), Language::Chinese);
        assert_eq!(Language::from_setting("zh-CN"), Language::Chinese);
        assert_eq!(Language::from_setting("fr"), Language::Chinese);
        assert_eq!(Language::from_setting("en-US"), Language::English);
        assert_eq!(Language::from_setting("EN"), Language::English);
    }

    #[test]
    fn english_keeps_the_source_and_chinese_uses_the_dictionary() {
        assert_eq!(translate(Language::English, "Summary"), "Summary");
        assert_eq!(translate(Language::Chinese, "Summary"), "概览");
        assert_eq!(translate(Language::Chinese, "not translated yet"), "not translated yet");
        assert_eq!(Language::Chinese.setting_value(), "zh-CN");
        assert_eq!(Language::English.setting_value(), "en-US");
    }

    #[test]
    fn templates_fill_every_placeholder() {
        assert_eq!(tf("{} cores · {} threads", &[&8, &16]), "8 核心 · 16 线程");
        assert_eq!(tf("{} of {}", &[&1, &2]), "1 / 2");
    }

    #[test]
    fn prose_translates_fixed_phrases_around_values() {
        assert_eq!(prose_for(Language::English, "chrome.exe is the busiest app right now (18% CPU)."), "chrome.exe is the busiest app right now (18% CPU).");
        assert_eq!(
            prose_for(Language::Chinese, "chrome.exe is the busiest app right now (18% CPU)."),
            "chrome.exe 是当前占用最高的应用（18% CPU）。"
        );
        assert_eq!(prose_for(Language::Chinese, "1 program has report.docx open:"), "有 1 个程序打开了 report.docx：");
    }
}
