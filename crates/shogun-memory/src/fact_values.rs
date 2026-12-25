//! What sources say about a project's deadline and submission format, and which value stands.
//!
//! An agent that recalls "the Mercury deadline" finds the old brief (June 18) as easily as the mail
//! that moved it (June 24), and a screen capture's time is when the text was *seen*, so "newest
//! wins" picks the old brief as soon as someone reopens it. This module keeps the stated values
//! apart from that: [`extract`] reads them off an event as it is stored (V108 `fact_values`), and
//! [`resolve`] says at read time which one stands.
//!
//! **An explicit change decides; anything less does not.**
//! - "changed from A to B" retires A for good, however often A is seen again, until a later
//!   change says so.
//! - "changed to B" retires what was seen before it.
//! - A labelled line edited in place (the same captured window, "Deadline: A" then "Deadline: B")
//!   retires the earlier line.
//! - Any other disagreement is reported as a conflict with every side's source. It is never
//!   settled by recency.
//!
//! Local rules only: no model call, fixed phrases, one named subject, an absolute date or a known
//! file format. Questions, proposals, negations and conditions are skipped. It would rather miss a
//! change than invent one. The result is a report of what sources say (Low band), never a fact.
//! Events are never edited or deleted here.

use std::collections::BTreeMap;

use rusqlite::{params, Connection};

use crate::actor::ReadScope;

/// Most values read off one event.
const MAX_PER_EVENT: usize = 32;
const MAX_QUOTE_CHARS: usize = 240;
const MAX_SUBJECT_CHARS: usize = 60;
/// Most rows read for one subject; past it the newest are kept.
const MAX_ROWS_PER_SUBJECT: i64 = 400;
/// What a capture watcher writes in front of lines that left the screen: they are not stated now.
const REMOVED_LINES_NOTICE: &str = "Lines no longer shown in this document:";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Attribute {
    Deadline,
    Format,
}

impl Attribute {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deadline => "deadline",
            Self::Format => "format",
        }
    }
}

/// How a value was stated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    /// The source says the value changed.
    Change,
    /// A labelled line ("Deadline: June 18").
    Label,
    /// A sentence ("The Mercury deadline is June 18").
    Statement,
}

impl Form {
    fn as_str(self) -> &'static str {
        match self {
            Self::Change => "change",
            Self::Label => "label",
            Self::Statement => "statement",
        }
    }
}

/// A value as written, with the key two spellings of it share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Value {
    pub text: String,
    pub key: String,
}

impl Value {
    pub fn same_as(&self, other: &Self) -> bool {
        Self::same(&self.key, &other.key)
    }

    /// The same value: equal keys, or the same month and day where one side names no year.
    fn same(a: &str, b: &str) -> bool {
        match (a.split_once('|'), b.split_once('|')) {
            (Some((year_a, day_a)), Some((year_b, day_b))) => {
                day_a == day_b && (year_a == year_b || year_a.is_empty() || year_b.is_empty())
            }
            _ => a == b,
        }
    }
}

/// One stated value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stated {
    /// As written; `None` when neither the sentence nor the document names it.
    pub subject: Option<String>,
    pub attribute: Attribute,
    pub form: Form,
    pub value: Value,
    pub old: Option<Value>,
    pub quote: String,
}

const DEADLINE_JA: &[&str] = &["提出期限", "提出締切", "提出締め切り", "締め切り", "締切日", "締切", "納期", "期限"];
const FORMAT_JA: &[&str] = &["提出形式", "提出フォーマット", "納品形式", "ファイル形式"];
const DEADLINE_EN: &[&str] = &["submission deadline", "submission date", "deadline", "due date"];
const FORMAT_EN: &[&str] = &["submission format", "file format", "format"];

/// Known file formats: (spelling, shared name).
const FORMATS: &[(&str, &str)] = &[
    ("google slides", "Google Slides"), ("google docs", "Google Docs"), ("google sheets", "Google Sheets"),
    ("powerpoint", "PowerPoint"), ("pptx", "PowerPoint"), ("パワーポイント", "PowerPoint"),
    ("microsoft word", "Word"), ("word", "Word"), ("docx", "Word"), ("ワード", "Word"),
    ("excel", "Excel"), ("xlsx", "Excel"), ("エクセル", "Excel"), ("markdown", "Markdown"),
    ("html", "HTML"), ("csv", "CSV"), ("pdf", "PDF"),
];

/// Japanese phrases that make a sentence something other than a settled statement.
const NOT_SETTLED_JA: &[&str] = &[
    "かも", "可能性", "ない", "なかった", "ません", "たい", "ください", "下さい", "もし", "たら", "れば", "なら",
    "検討", "予定", "提案", "希望", "べき", "案で", "でしょうか", "ですか", "ますか", "だった", "でした", "以前", "変更前",
    "おらず", "ずに", "場合", "方がい", "ほうがい", "見込み", "かどうか", "たか確認", "たかを", "たか分か", "たかわか", "と思", "される", "はずで",
];
/// Set phrases around a statement that hold a word of the lists above and decide nothing.
const COURTESY: &[&str] = &[
    "ご確認ください", "ご確認下さい", "ご了承ください", "ご了承下さい", "ご注意ください", "ご対応ください", "ご承知おきください",
    "as requested", "as you requested", "as you asked", "as proposed", "as suggested",
    "once again", "once more",
];
/// Common headings inside one project's document, besides [`HEADING_TAIL`] and [`GENERIC_SUBJECTS`].
const SECTIONS: &[&str] = &[
    "details", "dates", "and", "key", "milestones", "next", "steps", "tasks", "todo", "goals", "background", "context",
    "risks", "scope", "deliverables", "requirements", "概要", "日程", "詳細", "スケジュール", "提出", "要件", "予定", "目的", "背景", "進捗",
];
/// A change that has happened.
const CHANGED_JA: &[&str] = &[
    "変更され", "変更した", "変更しました", "変更にな", "変更とな", "変更済", "変更です", "変わりました", "変わった",
    "延期され", "延期した", "延期しました", "延期にな", "延期とな", "延長され", "延長した", "延長しました", "延長にな",
    "前倒しされ", "前倒しにな", "前倒しした", "前倒ししました", "修正され", "修正しました", "更新され", "更新しました",
];
/// Any mention of a change: without [`CHANGED_JA`] the sentence is skipped, not read as a plain value.
const CHANGE_WORDS_JA: &[&str] = &["変更", "変わ", "延期", "延長", "前倒し", "修正", "更新"];
const NOT_SETTLED_EN: &[&str] = &[
    "not", "never", "if", "unless", "might", "could", "would", "should", "can", "cannot", "propose", "proposed",
    "proposing", "proposal's", "suggest", "suggested", "request", "requested", "want", "wants", "ask", "asked",
    "consider", "considering", "maybe", "perhaps", "will", "previously", "originally", "previous", "original", "old", "whether", "once", "pending", "assuming", "tentative", "tentatively", "doubt",
    "unsure", "unclear", "rumored",
];
const CHANGED_EN: &[&str] = &[
    "moved", "changed", "pushed", "extended", "postponed", "rescheduled", "shifted", "updated", "delayed",
];

/// Words that name no particular project.
const GENERIC_SUBJECTS: &[&str] = &[
    "", "it", "this", "that", "these", "those", "the", "a", "an", "our", "their", "my", "your", "his", "her", "its", "new", "current", "final", "next", "update", "plan", "status", "brief", "manager",
    "overview", "summary", "timeline", "schedule", "proposal", "submission", "file", "document", "この", "その", "本件",
    "今回", "新しい", "最新", "提案書", "資料", "書類", "上記", "下記", "旧", "新", "元", "当初", "従来", "前回",
];
/// Subjects that say the value is an earlier one.
const FORMER_SUBJECTS: &[&str] = &["旧", "元", "当初", "従来", "前回", "以前", "変更前"];
/// Words after a project's name in a heading ("Project Mercury brief").
const HEADING_TAIL: &[&str] = &["brief", "plan", "overview", "summary", "status", "update", "proposal", "notes"];

/// The text the rules read: same byte positions are not needed, so digits and marks are folded.
fn fold(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '０'..='９' => char::from_u32(c as u32 - '０' as u32 + '0' as u32).unwrap_or(c),
            '：' => ':',
            '　' | '\n' | '\t' | '\r' => ' ',
            '，' => '、',
            '’' => '\'',
            c => c,
        })
        .collect()
}

/// Sentence spans of `text`. A line that stops on a particle, a comma or a linking word goes on in
/// the next one (window text wraps).
fn sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let next = chars.peek().map(|(_, c)| *c);
        let end = i + c.len_utf8();
        let boundary = match c {
            '\n' => {
                let line = text[start..i].trim_end();
                let lower = line.to_ascii_lowercase();
                !(line.ends_with(['は', 'が', 'を', 'に', 'へ', 'の', '、', ','])
                    || line.ends_with("から")
                    || [" to", " from", " is", " was", " been", " for"].iter().any(|w| lower.ends_with(w)))
            }
            '。' | '！' | '？' => true,
            '.' | '!' | '?' => next.is_none_or(char::is_whitespace),
            _ => false,
        };
        if boundary {
            out.push(text[start..end].trim());
            start = end;
        }
    }
    out.push(text[start..].trim());
    out.retain(|s| !s.is_empty());
    out
}

fn digits(s: &str, max: usize) -> Option<(u32, &str)> {
    let n = s.bytes().take_while(u8::is_ascii_digit).count();
    if n == 0 || n > max {
        return None;
    }
    s[..n].parse().ok().map(|v| (v, &s[n..]))
}

fn month_day(year: Option<u32>, month: u32, day: u32) -> Option<String> {
    let days = [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let longest = *days.get(usize::try_from(month.checked_sub(1)?).ok()?)?;
    if day == 0 || day > longest || year.is_some_and(|y| !(1990..2200).contains(&y)) {
        return None;
    }
    Some(format!("{}|{month:02}-{day:02}", year.map(|y| y.to_string()).unwrap_or_default()))
}

fn english_month(s: &str) -> Option<(u32, &str)> {
    const MONTHS: [&str; 12] = [
        "january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november",
        "december",
    ];
    let n = s.bytes().take_while(u8::is_ascii_alphabetic).count();
    let word = s[..n].to_ascii_lowercase();
    let index = MONTHS.iter().position(|m| n >= 3 && (m.starts_with(&word) || (word == "sept" && *m == "september")))?;
    let rest = s[n..].strip_prefix('.').unwrap_or(&s[n..]);
    Some((u32::try_from(index).ok()? + 1, rest))
}

fn strip_ordinal(s: &str) -> &str {
    let lower = s.get(..2).map(str::to_ascii_lowercase);
    match lower.as_deref() {
        Some("st" | "nd" | "rd" | "th") if !s[2..].starts_with(|c: char| c.is_ascii_alphabetic()) => &s[2..],
        _ => s,
    }
}

/// `s` after a weekday ("Thursday, ", "Wed", "水曜日"), if it starts with one.
fn after_weekday(s: &str) -> Option<&str> {
    const DAYS: [&str; 7] = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];
    if let Some(rest) = s.strip_prefix(['月', '火', '水', '木', '金', '土', '日']) {
        return Some(rest.strip_prefix("曜日").or_else(|| rest.strip_prefix('曜')).unwrap_or(rest));
    }
    let n = s.bytes().take_while(u8::is_ascii_alphabetic).count();
    let word = s[..n].to_ascii_lowercase();
    (n >= 3 && DAYS.iter().any(|day| day.starts_with(&word))).then(|| s[n..].strip_prefix('.').unwrap_or(&s[n..]))
}

/// An absolute date at the start of `s`, with the weekday written beside it, and what follows.
/// A weekday alone or "tomorrow" is not read: captured text does not say which day it was written.
fn read_date(s: &str) -> Option<(Value, &str)> {
    let s = after_weekday(s).filter(|rest| rest.starts_with([',', ' '])).map_or(s, |rest| rest.trim_start_matches([',', ' ']));
    let (value, rest) = read_plain_date(s)?;
    let after = rest.trim_start().strip_prefix(['(', '（']).and_then(after_weekday).and_then(|r| r.strip_prefix([')', '）']));
    Some((value, after.unwrap_or(rest)))
}

fn read_plain_date(s: &str) -> Option<(Value, &str)> {
    let done = |key: String, rest: &str| {
        let text = s[..s.len() - rest.len()].trim().to_string();
        Some((Value { text, key }, &s[s.len() - rest.len()..]))
    };
    if let Some((first, rest)) = digits(s, 4) {
        // 2026年6月24日 / 6月24日
        let (year, month, rest) = match rest.strip_prefix('年') {
            Some(rest) => {
                let (month, rest) = digits(rest.trim_start(), 2)?;
                (Some(first), month, rest)
            }
            None => (None, first, rest),
        };
        if let Some(rest) = rest.strip_prefix('月') {
            let (day, rest) = digits(rest.trim_start(), 2)?;
            return done(month_day(year, month, day)?, rest.strip_prefix('日')?);
        }
        // 2026-06-24 / 2026/6/24 / 6/24
        for sep in ['-', '/'] {
            let Some((second, tail)) = rest.strip_prefix(sep).and_then(|r| digits(r, 2)) else { continue };
            if let Some((third, tail)) = tail.strip_prefix(sep).and_then(|r| digits(r, 2)) {
                return if first >= 1990 { done(month_day(Some(first), second, third)?, tail) } else { None };
            }
            return if sep == '/' && first <= 12 { done(month_day(None, first, second)?, tail) } else { None };
        }
        // 24 June 2026
        let (month, rest) = english_month(strip_ordinal(rest).strip_prefix(' ')?)?;
        let (year, rest) = english_year(rest);
        return done(month_day(year, month, first)?, rest);
    }
    // June 24, 2026
    let (month, rest) = english_month(s)?;
    let (day, rest) = digits(rest.strip_prefix(' ')?, 2)?;
    let rest = strip_ordinal(rest);
    if rest.starts_with(|c: char| c.is_ascii_alphanumeric()) {
        return None;
    }
    let (year, rest) = english_year(rest);
    done(month_day(year, month, day)?, rest)
}

fn english_year(rest: &str) -> (Option<u32>, &str) {
    let tail = rest.strip_prefix(',').unwrap_or(rest).trim_start();
    match digits(tail, 4) {
        Some((year, after)) if (1990..2200).contains(&year) => (Some(year), after),
        _ => (None, rest),
    }
}

fn read_format(s: &str) -> Option<(Value, &str)> {
    let lower = s.to_ascii_lowercase();
    let (spelling, name) = FORMATS.iter().find(|(spelling, _)| {
        lower.starts_with(spelling)
            && !(spelling.is_ascii() && lower[spelling.len()..].starts_with(|c: char| c.is_ascii_alphanumeric()))
    })?;
    let rest = &s[spelling.len()..];
    let rest = rest.strip_prefix("形式").unwrap_or(rest);
    Some((Value { text: (*name).to_string(), key: name.to_lowercase() }, rest))
}

fn read_value(attribute: Attribute, s: &str) -> Option<(Value, &str)> {
    let mut s = s.trim_start_matches([' ', '「', '"', '(', '（', '*']);
    for filler in ["当初の", "元の", "これまでの", "従来の", "on ", "the "] {
        s = s.strip_prefix(filler).unwrap_or(s);
    }
    match attribute {
        Attribute::Deadline => read_date(s),
        Attribute::Format => read_format(s),
    }
}

/// The first attribute word in `lower`: (attribute, start, end).
fn find_cue(lower: &str) -> Option<(Attribute, usize, usize)> {
    let mut best: Option<(Attribute, usize, usize)> = None;
    for (attribute, cues) in [
        (Attribute::Deadline, DEADLINE_JA), (Attribute::Format, FORMAT_JA),
        (Attribute::Deadline, DEADLINE_EN), (Attribute::Format, FORMAT_EN),
    ] {
        for cue in cues {
            let found = lower.match_indices(cue).find(|(at, cue)| {
                !cue.is_ascii()
                    || (!lower[..*at].ends_with(|c: char| c.is_ascii_alphanumeric())
                        && !lower[at + cue.len()..].starts_with(|c: char| c.is_ascii_alphanumeric()))
            });
            let Some((at, _)) = found else { continue };
            let end = at + cue.len();
            // The earliest, then the longest: 提出期限 before the 期限 inside it.
            if best.is_none_or(|(_, start, stop)| at < start || (at == start && end > stop)) {
                best = Some((attribute, at, end));
            }
        }
    }
    best
}

/// The key a project's names share: "Project Mercury", "Mercury" and "Mercury案件" are one subject.
pub fn subject_key(subject: &str) -> String {
    let mut s = subject.trim().trim_matches(['「', '」', '"', '\'', '*', '`', '#', ' ']).to_lowercase();
    for prefix in ["the ", "our ", "project ", "プロジェクト"] {
        s = s.strip_prefix(prefix).unwrap_or(&s).trim().to_string();
    }
    for suffix in ["'s", " project", "プロジェクト", "案件"] {
        s = s.strip_suffix(suffix).unwrap_or(&s).trim().to_string();
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `raw` when it can name a project.
fn named(raw: &str) -> Option<String> {
    let raw = raw.trim().trim_matches(['「', '」', '"', '*', '`', '#', '-', '・', ' ']);
    let key = subject_key(raw);
    let ok = !GENERIC_SUBJECTS.contains(&key.as_str())
        && key.chars().count() <= MAX_SUBJECT_CHARS
        && key.split(' ').count() <= 5
        && key.chars().any(char::is_alphabetic);
    let raw = raw.strip_suffix("'s").unwrap_or(raw);
    ok.then(|| raw.to_string())
}

/// The project a heading or a "Project: X" line names.
fn heading(sentence: &str) -> Option<String> {
    let line = sentence.trim_start_matches(['#', '-', '*', '・', '•', ' ']).trim_end_matches(['*', ' ']);
    let lower = line.to_ascii_lowercase();
    for label in ["project name:", "project:", "プロジェクト名:", "プロジェクト:", "案件名:", "案件:"] {
        if lower.starts_with(label) {
            return named(&line[label.len()..]);
        }
    }
    if lower.starts_with("project ") {
        let mut words: Vec<&str> = line.split_whitespace().collect();
        while words.len() > 2 && words.last().is_some_and(|w| HEADING_TAIL.contains(&w.to_ascii_lowercase().as_str())) {
            words.pop();
        }
        // A heading names the project and stops; "Project Mercury is on track" is a sentence.
        return if words.len() <= 3 { named(&words.join(" ")) } else { None };
    }
    if line.ends_with("プロジェクト") && !line.contains(['は', '、', 'を']) {
        return named(line);
    }
    None
}

/// A heading such as "# Overview", under whatever project the document is about.
fn general_heading(lower: &str) -> bool {
    let mut words = lower.split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty());
    words.all(|word| {
        HEADING_TAIL.contains(&word) || GENERIC_SUBJECTS.contains(&word) || SECTIONS.contains(&word)
    })
}

fn has_word(lower: &str, words: &[&str]) -> bool {
    lower.split(|c: char| !(c.is_ascii_alphanumeric() || c == '\'')).any(|w| words.contains(&w) || w.ends_with("n't"))
}

fn settled(lower: &str) -> bool {
    let plain = COURTESY.iter().fold(lower.to_string(), |text, phrase| text.replace(phrase, ""));
    // "変更されましたので、遅れる場合は…": what follows from the change does not make it uncertain.
    let lower = ["ので", "ため、"].iter().filter_map(|so| plain.split_once(so)).map(|(told, _)| told)
        .find(|told| CHANGED_JA.iter().any(|w| told.contains(w))).unwrap_or(&plain);
    !lower.ends_with(['?', '？'])
        && !lower.trim_end_matches(['。', '.', ' ']).ends_with('か')
        && !NOT_SETTLED_JA.iter().any(|p| lower.contains(p))
        && !has_word(lower, NOT_SETTLED_EN)
        && !lower.contains("may be")
        && !lower.contains("may have")
}

enum Subject {
    Named(String),
    /// In brackets before the attribute word: the project, unless a heading names it.
    Tag(String),
    Unnamed,
    /// The text says this is not the current value, or the cue is part of another word.
    Unusable,
}

/// Bracketed tags that name no project ("【重要】Mercuryの提出期限").
const TAGS: &[&str] = &[
    "重要", "至急", "緊急", "連絡", "ご連絡", "業務連絡", "お知らせ", "更新", "共有", "変更", "再送", "リマインド", "リマインダー",
    "注意", "訂正", "確認", "要確認", "社外秘", "社内", "転送", "fyi", "urgent", "important", "reminder", "update",
];

/// `name` without words that say how new the notice is. "New" goes only in lower case: New York.
fn without_notice(mut name: &str) -> &str {
    while let Some((word, rest)) = name.split_once(' ') {
        let notice = ["fyi", "fyi:", "reminder", "reminder:"].contains(&word.to_ascii_lowercase().as_str())
            || ["new", "updated", "revised", "latest", "current"].contains(&word);
        if !notice {
            break;
        }
        name = rest.trim_start();
    }
    name
}

fn subject_before(before: &str) -> Subject {
    // "【重要】Mercuryの…", "Mercury [EXT] …", "【Mercury】…": beside the brackets if anything is.
    let mut before = before;
    if let Some((head, rest)) = before.rsplit_once(['】', ']']) {
        let (outside, tag) = head.rsplit_once(['【', '[']).unwrap_or(("", head));
        if !rest.trim().is_empty() {
            before = rest;
        } else if !outside.trim_matches(['-', '*', '・', '•', '#', ' ']).is_empty() {
            before = outside;
        } else {
            let name = named(tag).filter(|name| before.contains('】') && !TAGS.contains(&name.to_lowercase().as_str()));
            return name.map_or(Subject::Unnamed, Subject::Tag);
        }
    }
    let clause = before.rsplit([':', '、', ',', ';', '「', '」', '。']).next().unwrap_or(before);
    let clause = clause.trim_start_matches(['-', '*', '・', '•', '#', ' ']);
    if clause.trim().is_empty() {
        return Subject::Unnamed;
    }
    let trimmed = clause.trim_end();
    let owner = match trimmed.strip_suffix('の') {
        Some(owner) => owner,
        None if clause.ends_with(' ') => trimmed,
        None => return Subject::Unusable,
    };
    let lower = owner.to_ascii_lowercase();
    if FORMER_SUBJECTS.contains(&owner.trim()) {
        return Subject::Unusable;
    }
    // "I heard the Mercury deadline …": the name follows the article.
    let owner = lower.rfind("the ").filter(|at| *at == 0 || lower[..*at].ends_with(' ')).map_or(owner, |at| &owner[at + 4..]);
    match named(without_notice(owner.trim())) {
        Some(name) => Subject::Named(name),
        None => Subject::Unnamed,
    }
}

/// "We moved the Mercury deadline to …": the text between the verb and the attribute word, when
/// the deadline is what was moved. "We pushed the launch past the Mercury deadline to …" is not.
fn moved_object(before: &str) -> Option<&str> {
    const NOT_DONE: &[&str] = &["nobody", "no", "none", "nearly", "almost", "wrongly", "had"];
    const NOT_THE_OBJECT: &[&str] =
        &["from", "past", "to", "after", "before", "until", "beyond", "for", "with", "and", "or", "by", "ahead", "the", "our", "of"];
    let mut at = 0;
    for word in before.split_inclusive(' ') {
        at += word.len();
        let word = word.trim().to_ascii_lowercase();
        if NOT_DONE.contains(&word.as_str()) {
            return None;
        }
        if CHANGED_EN.contains(&word.as_str()) {
            let object = &before[at..];
            // The article before the name is the only one.
            let plain = object.split_whitespace().skip(1).all(|w| !NOT_THE_OBJECT.contains(&w.to_ascii_lowercase().as_str()));
            return plain.then_some(object);
        }
    }
    None
}

/// One clause that holds an attribute word.
fn read_clause(clause: &str) -> Option<(Subject, Attribute, Form, Value, Option<Value>)> {
    let lower = clause.to_ascii_lowercase();
    let (attribute, start, end) = find_cue(&lower)?;
    let mut subject = subject_before(&clause[..start]);
    let mut after = clause[end..].trim_start_matches(['*', ' ']);
    // "The deadline for Project Mercury is …"
    if let Some(rest) = after.strip_prefix("for ") {
        let lower = rest.to_ascii_lowercase();
        let stop = [" is ", " was ", " has ", " moved ", " changed ", ":"].iter().filter_map(|w| lower.find(w)).min()?;
        subject = named(&rest[..stop]).map_or(Subject::Unnamed, Subject::Named);
        after = rest[stop..].trim_start();
    }
    if matches!(subject, Subject::Unusable) {
        return None;
    }
    let mut verb = false;
    let mut past = false;
    let mut rest = after;
    loop {
        let trimmed = rest.trim_start_matches([' ', ':', '=', '|', '、']);
        let particle = ["は", "が", "を"].iter().find_map(|p| trimmed.strip_prefix(p));
        let word = ["is ", "was ", "has ", "been ", "now ", "just "].iter().find_map(|w| {
            let head = trimmed.get(..w.len())?;
            head.eq_ignore_ascii_case(w).then(|| {
                past |= *w == "was ";
                &trimmed[w.len()..]
            })
        });
        match particle.or(word) {
            Some(next) => {
                verb = true;
                rest = next;
            }
            None => {
                rest = trimmed;
                break;
            }
        }
    }
    // English: "[was] moved [back] [from A] to B [from A]".
    let lower_rest = rest.to_ascii_lowercase();
    let first = lower_rest.split(' ').next().unwrap_or_default();
    // "We moved the deadline [from A] to B": the verb came first.
    let moved = moved_object(&clause[..start]).filter(|_| !verb && ["from", "to", "until"].contains(&first));
    let verb_first = moved.is_some();
    if let Some(object) = moved {
        subject = subject_before(object);
    }
    if verb_first || CHANGED_EN.contains(&first) || lower_rest.starts_with("brought forward") {
        let mut tail = &rest[if verb_first { 0 } else { first.len() }..];
        for filler in [" back", " out", " up", " forward"] {
            tail = tail.strip_prefix(filler).unwrap_or(tail);
        }
        let tail = tail.trim_start();
        if let Some(from) = tail.strip_prefix("from ") {
            let (old, tail) = read_value(attribute, from)?;
            let tail = tail.trim_start_matches([',', ' ']);
            let (new, _) = read_value(attribute, tail.strip_prefix("back ").unwrap_or(tail).strip_prefix("to ")?)?;
            return Some((subject, attribute, Form::Change, new, Some(old)));
        }
        let (new, tail) = read_value(attribute, tail.strip_prefix("to ").or_else(|| tail.strip_prefix("until "))?)?;
        let old = tail.trim_start_matches([',', ' ', '(']).strip_prefix("from ").and_then(|t| read_value(attribute, t));
        return Some((subject, attribute, Form::Change, new, old.map(|(old, _)| old)));
    }
    let (value, tail) = read_value(attribute, rest)?;
    let tail = tail.trim_start();
    // "A → B" is a change as it stands.
    if let Some(next) = ["→", "->", "⇒"].iter().find_map(|arrow| tail.strip_prefix(arrow)) {
        let (new, _) = read_value(attribute, next)?;
        return Some((subject, attribute, Form::Change, new, Some(value)));
    }
    // "June 24 (was June 18)" too.
    let lower_tail = tail.to_ascii_lowercase();
    if let Some(was) = ["(was ", "(formerly ", "(from "].iter().find(|was| lower_tail.starts_with(**was)) {
        let (old, _) = read_value(attribute, &tail[was.len()..])?;
        return Some((subject, attribute, Form::Change, value, Some(old)));
    }
    if CHANGE_WORDS_JA.iter().any(|w| tail.contains(w)) {
        // Japanese: "AからBに変更された" / "Bに変更された"; a change that has not happened is skipped.
        if !(CHANGED_JA.iter().any(|w| tail.contains(w)) || tail.trim_end_matches(['。', ' ']).ends_with("に変更")) {
            return None;
        }
        if let Some(next) = tail.strip_prefix("から") {
            let (new, tail) = read_value(attribute, next.trim_start_matches(['、', ' ']))?;
            return tail.trim_start().starts_with(['に', 'へ']).then_some((subject, attribute, Form::Change, new, Some(value)));
        }
        return tail.starts_with(['に', 'へ']).then_some((subject, attribute, Form::Change, value, None));
    }
    // A plain value: "was June 18" is history, "June 18から" / "June 18 to …" a range.
    if past || tail.starts_with("から") || tail.starts_with("to ") || tail.starts_with(['~', '〜', '-', '–']) {
        return None;
    }
    Some((subject, attribute, if verb { Form::Statement } else { Form::Label }, value, None))
}

/// The deadline and format values `text` states. Pure: no clock, no store.
pub fn extract(text: &str) -> Vec<Stated> {
    let mut out: Vec<Stated> = Vec::new();
    if text.contains(REMOVED_LINES_NOTICE) || find_cue(&fold(text).to_ascii_lowercase()).is_none() {
        return out;
    }
    let mut document: Option<String> = None;
    // How deep the heading that named it is (0: a "Project: X" line, for the whole document).
    let mut depth = 0;
    let mut code = false;
    for sentence in sentences(text) {
        let folded = fold(sentence);
        // A quoted mail repeats what was said before.
        if folded.starts_with('>') {
            continue;
        }
        code ^= folded.starts_with("```");
        let lower = folded.to_ascii_lowercase();
        if find_cue(&lower).is_none() {
            let hashes = folded.bytes().take_while(|b| *b == b'#').count();
            if let Some(name) = heading(&folded) {
                document = Some(name);
                depth = hashes;
            } else if hashes > 0 && hashes <= depth && !code && folded[hashes..].starts_with(' ') && !general_heading(&lower) {
                // Another topic at the same level: what follows is not this project's.
                document = None;
            }
            continue;
        }
        if !settled(lower.trim_end()) {
            continue;
        }
        // One clause per attribute word: "期限は6月18日、形式はPDF".
        let mut clauses: Vec<String> = Vec::new();
        for part in folded.split_inclusive(['、', ',', ';']) {
            let cue = find_cue(&part.to_ascii_lowercase()).is_some();
            match clauses.last_mut() {
                Some(last) if !cue || find_cue(&last.to_ascii_lowercase()).is_none() => last.push_str(part),
                _ => clauses.push(part.to_string()),
            }
        }
        let mut sentence_subject: Option<String> = None;
        for clause in clauses {
            let Some((subject, attribute, form, value, old)) = read_clause(&clause) else { continue };
            let subject = match subject {
                Subject::Named(name) => {
                    sentence_subject = Some(name.clone());
                    Some(name)
                }
                Subject::Tag(name) => sentence_subject.clone().or_else(|| document.clone()).or(Some(name)),
                _ => sentence_subject.clone().or_else(|| document.clone()),
            };
            if old.as_ref().is_some_and(|old| Value::same(&old.key, &value.key)) {
                continue;
            }
            let quote: String = sentence.chars().take(MAX_QUOTE_CHARS).collect();
            let stated = Stated { subject, attribute, form, value, old, quote };
            if !out.contains(&stated) {
                out.push(stated);
            }
            if out.len() >= MAX_PER_EVENT {
                return out;
            }
        }
    }
    out
}

/// Read and store the values one stored event states. `content` is the stored (sanitized) text, so
/// a quote never holds more than the event does. A value whose project nobody names is dropped,
/// except a labelled line in a captured window that already stated one project's (an edit stores
/// only the changed line).
pub fn record_event(conn: &Connection, event_id: i64, content: &str, now: i64) -> Result<usize, rusqlite::Error> {
    let mut written = 0;
    for stated in extract(content) {
        let subject = match (&stated.subject, stated.form) {
            (Some(subject), _) => subject.clone(),
            (None, Form::Label) => match window_subject(conn, event_id, stated.attribute)? {
                Some(subject) => subject,
                None => continue,
            },
            (None, _) => continue,
        };
        written += conn.execute(
            "INSERT INTO fact_values
               (event_id, subject, subject_key, attribute, form, value, value_key, old_value, old_value_key, quote, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                event_id, subject, subject_key(&subject), stated.attribute.as_str(), stated.form.as_str(),
                stated.value.text, stated.value.key,
                stated.old.as_ref().map(|v| &v.text), stated.old.as_ref().map(|v| &v.key),
                stated.quote, now,
            ],
        )?;
    }
    Ok(written)
}

/// The one project whose `attribute` the event's captured window stated before.
fn window_subject(conn: &Connection, event_id: i64, attribute: Attribute) -> Result<Option<String>, rusqlite::Error> {
    let mut stmt = conn.prepare_cached(
        "SELECT f.subject FROM event_log n
           JOIN event_log e ON e.thread_key = n.thread_key AND e.namespace = n.namespace AND e.id < n.id
           JOIN fact_values f ON f.event_id = e.id
          WHERE n.id = ?1 AND n.source = 'capture' AND e.source = 'capture' AND f.attribute = ?2 AND f.form = 'label'
          GROUP BY f.subject_key LIMIT 2",
    )?;
    let subjects = stmt
        .query_map(params![event_id, attribute.as_str()], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(if subjects.len() == 1 { subjects.into_iter().next() } else { None })
}

/// A stored value with where and when it was stated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub event_id: i64,
    pub ts: i64,
    pub source: String,
    /// The captured window, for `capture` rows: a labelled line in it can be edited in place.
    pub window: Option<String>,
    pub subject: String,
    pub subject_key: String,
    pub attribute: Attribute,
    pub form: Form,
    pub value: Value,
    pub old: Option<Value>,
    pub quote: String,
}

/// One side of a revision and the source that states it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Side {
    pub value: Value,
    pub event_id: i64,
    pub ts: i64,
    pub quote: String,
}

/// Where the sources of one subject's attribute disagree or say it changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revision {
    pub subject: String,
    pub subject_key: String,
    pub attribute: Attribute,
    /// The value that stands. `None`: the sources conflict and nothing says which is right.
    pub current: Option<Side>,
    /// The values still standing against each other when they conflict; empty otherwise.
    pub conflicting: Vec<Side>,
    pub superseded: Vec<Side>,
}

fn side(row: &Row) -> Side {
    Side { value: row.value.clone(), event_id: row.event_id, ts: row.ts, quote: row.quote.clone() }
}

fn add(sides: &mut Vec<Side>, new: Side) {
    // The latest source of each value.
    match sides.iter_mut().find(|s| Value::same(&s.value.key, &new.value.key)) {
        Some(known) if (known.ts, known.event_id) < (new.ts, new.event_id) => *known = new,
        Some(_) => {}
        None => sides.push(new),
    }
}

/// Which value of one subject's attribute stands, by the rules of the module docs. `None` when
/// every source agrees.
fn resolve_one(rows: &[Row]) -> Option<Revision> {
    let first = rows.first()?;
    let mut rows: Vec<&Row> = rows.iter().collect();
    rows.sort_by_key(|r| (r.ts, r.event_id));
    let changes: Vec<&Row> = rows.iter().copied().filter(|r| r.form == Form::Change).collect();
    let same = |a: &Value, b: &Value| Value::same(&a.key, &b.key);
    let mut live: Vec<Side> = Vec::new();
    let mut superseded: Vec<Side> = Vec::new();

    // When a change was first told: the same change again may be the old mail seen again.
    let first_told = |c: &Row| {
        let old = |r: &Row| r.old.as_ref().map(|v| v.key.clone());
        let same_change = |e: &&&Row| same(&e.value, &c.value) && match (&e.old, &c.old) {
            (Some(a), Some(b)) => same(a, b),
            _ => old(e) == old(c),
        };
        changes.iter().find(same_change).map_or((c.ts, c.event_id), |e| (e.ts, e.event_id))
    };
    // The changes' results that no other change moved on from.
    let mut heads: Vec<&Row> = changes
        .iter()
        .copied()
        .filter(|c| !changes.iter().any(|d| d.old.as_ref().is_some_and(|old| same(old, &c.value))))
        .collect();
    if heads.is_empty() {
        // Changed and changed back: the last word stands. When the last word only repeats an
        // earlier change, it may be that old mail seen again, so the last new word stands beside it.
        let repeats = |a: &Row, b: &Row| {
            same(&a.value, &b.value) && a.old.as_ref().zip(b.old.as_ref()).is_some_and(|(a, b)| same(a, b))
        };
        let last_new = changes.iter().enumerate().rev().find(|(i, c)| !changes[..*i].iter().any(|e| repeats(e, c)));
        heads.extend(changes.last().copied());
        heads.extend(last_new.map(|(_, c)| *c));
    }
    // "Extended to July 1" names no old value: it moves on from every change seen before it.
    let last_head = heads.iter().copied().max_by_key(|c| (c.ts, c.event_id));
    if let Some(bare) = heads.iter().filter(|c| c.old.is_none()).map(|c| first_told(c)).max() {
        heads.retain(|c| first_told(c) >= bare);
        // Told again after a newer one: the old notice, or a change back. Both stand.
        heads.extend(last_head.filter(|last| !heads.iter().any(|h| same(&h.value, &last.value))));
    }
    // "Changed to June 18" after a change moved on from June 18, and never told before: the newest
    // word and the change disagree.
    if let Some(back) = changes.iter().copied().max_by_key(|c| first_told(c)) {
        if back.old.is_none() && !heads.iter().any(|h| same(&h.value, &back.value)) {
            heads.push(back);
        }
    }
    for head in &heads {
        add(&mut live, side(head));
    }
    for change in &changes {
        if let Some(old) = &change.old {
            if !live.iter().any(|s| same(&s.value, old)) {
                add(&mut superseded, Side { value: old.clone(), ..side(change) });
            }
        }
        if !live.iter().any(|s| same(&s.value, &change.value)) {
            add(&mut superseded, side(change));
        }
    }
    let last_change = heads.iter().map(|r| first_told(r)).max();
    for row in rows.iter().copied().filter(|r| r.form != Form::Change) {
        if live.iter().any(|s| same(&s.value, &row.value)) && last_change.is_some() {
            continue;
        }
        let retired = superseded.iter().any(|s| same(&s.value, &row.value))
            && last_change.is_some()
            || last_change.is_some_and(|at| (row.ts, row.event_id) < at)
            || edited_in_place(row, &rows);
        if retired {
            add(&mut superseded, side(row));
        } else {
            add(&mut live, side(row));
        }
    }
    // A value one window edited away but another source still states is not settled.
    superseded.retain(|s| !live.iter().any(|l| same(&l.value, &s.value)));
    if live.len() < 2 && superseded.is_empty() {
        return None;
    }
    let newest_first = |s: &Side| std::cmp::Reverse((s.ts, s.event_id));
    live.sort_by_key(newest_first);
    superseded.sort_by_key(newest_first);
    let (current, conflicting) = if live.len() == 1 { (live.pop(), Vec::new()) } else { (None, live) };
    Some(Revision {
        subject: first.subject.clone(),
        subject_key: first.subject_key.clone(),
        attribute: first.attribute,
        current,
        conflicting,
        superseded,
    })
}

/// Whether a later read of the same captured window shows the labelled line with one other value.
fn edited_in_place(row: &Row, rows: &[&Row]) -> bool {
    if row.form != Form::Label || row.window.is_none() {
        return false;
    }
    let later: Vec<&&Row> = rows
        .iter()
        .filter(|r| r.form == Form::Label && r.window == row.window && (r.ts, r.event_id) > (row.ts, row.event_id) && r.event_id != row.event_id)
        .collect();
    let Some(last) = later.last().map(|r| r.event_id) else { return false };
    let mut values = later.iter().filter(|r| r.event_id == last);
    let Some(value) = values.next().map(|r| &r.value) else { return false };
    !Value::same(&value.key, &row.value.key) && values.all(|r| Value::same(&r.value.key, &value.key))
}

/// The revisions in `rows`, by subject and attribute.
pub fn resolve(rows: Vec<Row>) -> Vec<Revision> {
    let mut groups: BTreeMap<(String, Attribute), Vec<Row>> = BTreeMap::new();
    for row in rows {
        groups.entry((row.subject_key.clone(), row.attribute)).or_default().push(row);
    }
    groups.values().filter_map(|rows| resolve_one(rows)).collect()
}

/// Whether the question names the subject `key`.
pub fn asks_about(query: &str, key: &str) -> bool {
    mentions(&query.to_lowercase(), key)
}

fn mentions(query_lower: &str, key: &str) -> bool {
    query_lower.match_indices(key).any(|(at, _)| {
        !(key.starts_with(|c: char| c.is_ascii_alphanumeric())
            && query_lower[..at].ends_with(|c: char| c.is_ascii_alphanumeric()))
            && !(key.ends_with(|c: char| c.is_ascii_alphanumeric())
                && query_lower[at + key.len()..].starts_with(|c: char| c.is_ascii_alphanumeric()))
    })
}

/// The stated values of every subject the query names or one of `event_ids` speaks about, from
/// events in `scope` whose source `allowed` accepts.
pub fn rows_for(
    conn: &Connection,
    query: &str,
    event_ids: &[i64],
    scope: ReadScope,
    allowed: impl Fn(&str) -> bool,
) -> Result<Vec<Row>, rusqlite::Error> {
    let query = query.to_lowercase();
    let mut keys: Vec<String> = conn
        .prepare_cached("SELECT DISTINCT subject_key FROM fact_values")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    keys.retain(|key| mentions(&query, key));
    let mut of_event = conn.prepare_cached("SELECT DISTINCT subject_key FROM fact_values WHERE event_id = ?1")?;
    for id in event_ids {
        for key in of_event.query_map([id], |r| r.get::<_, String>(0))? {
            let key = key?;
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
    }
    let mut stmt = conn.prepare(&format!(
        "SELECT f.event_id, e.ts, e.source, e.thread_key, f.subject, f.attribute, f.form, f.value, f.value_key,
                f.old_value, f.old_value_key, f.quote
           FROM fact_values f JOIN event_log e ON e.id = f.event_id
          WHERE f.subject_key = ?1 AND ({}) ORDER BY e.ts DESC, f.id DESC LIMIT ?2",
        scope.event_predicate("e.")
    ))?;
    let mut out = Vec::new();
    for key in keys {
        let rows = stmt.query_map(params![key, MAX_ROWS_PER_SUBJECT], |r| {
            let source: String = r.get(2)?;
            let old: (Option<String>, Option<String>) = (r.get(9)?, r.get(10)?);
            Ok(Row {
                event_id: r.get(0)?,
                ts: r.get(1)?,
                window: r.get::<_, Option<String>>(3)?.filter(|_| source == "capture"),
                source,
                subject: r.get(4)?,
                subject_key: key.clone(),
                attribute: if r.get::<_, String>(5)? == "deadline" { Attribute::Deadline } else { Attribute::Format },
                form: match r.get::<_, String>(6)?.as_str() {
                    "change" => Form::Change,
                    "label" => Form::Label,
                    _ => Form::Statement,
                },
                value: Value { text: r.get(7)?, key: r.get(8)? },
                old: old.0.zip(old.1).map(|(text, key)| Value { text, key }),
                quote: r.get(11)?,
            })
        })?;
        for row in rows {
            let row = row?;
            if allowed(&row.source) {
                out.push(row);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
#[path = "fact_values_tests.rs"]
mod tests;
