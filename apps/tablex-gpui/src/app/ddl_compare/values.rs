//! Compare two values: two cells of a grid, a cell and the clipboard, a document and another, the editor's text and the
//! clipboard. The diff opens in the Compare tab of `ddl_compare` (the component's `Diff`, split by default; the patch is made by
//! `imara-diff`).
//!
//! What a side holds is read when the compare is started and kept in the tab (a value marked for compare is kept in the app until
//! another one is marked). The diff is made off the UI thread and again whenever a toggle changes: Split / Unified only changes
//! the view, Format JSON, Sort keys, Ignore whitespace and Swap make a new patch of the held values.
//!
//! Limits: a side above 8 MiB is refused with its size (the value is not even kept); a binary value is compared as a hex dump up
//! to 1 MiB a side, above that, and for a single text line above 64 KiB (a word diff of it costs more than it tells), only the
//! sizes, a SHA-256 of each and the offset of the first difference are shown.

use super::*;
use crate::grid::{CellRange, GridSource as _};
use gpui_component::checkbox::Checkbox;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::fmt::Write as _;

/// The largest side a compare takes in; a bigger one is refused (it would cost memory twice: held and diffed).
pub(in crate::app) const MAX_SIDE_BYTES: usize = 8 << 20;
/// The largest binary side shown as a hex dump (one line per 16 bytes).
const HEX_BYTES: usize = 1 << 20;
/// A single text line above this has no word diff, only a summary.
const LONG_LINE_BYTES: usize = 64 << 10;
/// Two single-line values up to this many bytes each are shown as two cards with the changed words marked, not as a diff.
const INLINE_BYTES: usize = 1 << 10;
/// Two values up to this many bytes each are diffed on the UI thread (well under a millisecond), the rest off it.
const SYNC_DIFF_BYTES: usize = 16 << 10;
/// A draft above this is not read per frame to tell whether it differs from the stored value.
const DRAFT_CHECK_BYTES: usize = 64 << 10;

/// One side of a compare: a value (text, bytes or NULL) and what it is called in the legend.
#[derive(Clone, Debug)]
pub(in crate::app) struct ValueSide {
    pub(in crate::app) label: String,
    text: Arc<str>,
    bytes: Option<Arc<[u8]>>,
    /// The length of the value in bytes, also of one that is not held (above [`MAX_SIDE_BYTES`]).
    size: usize,
    pub(in crate::app) null: bool,
    /// The clipboard had no text to take.
    missing: bool,
    /// How the grid reads the column of a cell it shows as a date (an epoch integer is then a date, see
    /// `value_delta::Side::time`); `None` for every other side.
    time: Option<Arc<crate::time_zone::Resolved>>,
    /// The cell is from a binary float column.
    float: bool,
}

impl ValueSide {
    fn blank(label: String) -> Self {
        Self { label, text: Arc::from(""), bytes: None, size: 0, null: false, missing: false, time: None, float: false }
    }

    /// What the column of a grid cell says about how its text reads (see [`Self::time`], [`Self::float`]).
    fn with_column(self, time: Option<Arc<crate::time_zone::Resolved>>, float: bool) -> Self {
        Self { time, float, ..self }
    }

    /// The delta of two sides that are short scalars of one kind; `None` for NULL, binary and clipboard-less ones.
    fn delta_side(&self) -> Option<crate::value_delta::Side<'_>> {
        (!self.null && !self.missing && self.bytes.is_none()).then(|| crate::value_delta::Side { text: &self.text, time: self.time.as_deref(), float: self.float })
    }

    pub(in crate::app) fn text(label: String, text: Arc<str>) -> Self {
        let size = text.len();
        let text = if size > MAX_SIDE_BYTES { Arc::from("") } else { text };
        Self { text, size, ..Self::blank(label) }
    }

    pub(in crate::app) fn bytes(label: String, bytes: &[u8]) -> Self {
        Self { bytes: Some(Arc::from(bytes)), size: bytes.len(), ..Self::blank(label) }
    }

    pub(in crate::app) fn null(label: String) -> Self {
        Self { null: true, ..Self::blank(label) }
    }

    /// A value above the cap: only its size is kept.
    pub(in crate::app) fn oversized(label: String, size: usize) -> Self {
        Self { size, ..Self::blank(label) }
    }

    pub(in crate::app) fn missing(label: String) -> Self {
        Self { missing: true, ..Self::blank(label) }
    }

    /// The bytes of the value; `None` for NULL.
    fn raw(&self) -> Option<&[u8]> {
        if self.null {
            None
        } else {
            Some(self.bytes.as_deref().unwrap_or(self.text.as_bytes()))
        }
    }

    /// What the line diff reads: the text, `NULL` for NULL.
    pub(in crate::app) fn shown(&self) -> &str {
        if self.null {
            "NULL"
        } else {
            &self.text
        }
    }
}

/// What the toolbar of a values compare switches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) struct CompareOptions {
    /// Side by side (the default for values), else one column.
    pub(in crate::app) split: bool,
    /// Re-indent both sides when both are JSON.
    pub(in crate::app) format_json: bool,
    /// Order the keys of every object (needs both sides to be JSON, formatted).
    pub(in crate::app) sort_keys: bool,
    pub(in crate::app) ignore_whitespace: bool,
}

impl Default for CompareOptions {
    fn default() -> Self {
        Self { split: true, format_json: true, sort_keys: false, ignore_whitespace: false }
    }
}

#[derive(Clone, Copy, Debug)]
pub(in crate::app) enum Toggle {
    FormatJson,
    SortKeys,
    IgnoreWhitespace,
}

/// Size and checksum of one side of a summary; `None` for a NULL side.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) struct Digest256 {
    pub(in crate::app) len: usize,
    pub(in crate::app) sha256: String,
}

/// What a compare found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) enum ValueOutcome {
    Identical,
    /// Both texts are the same once the whitespace is collapsed, and Ignore whitespace is on.
    WhitespaceOnly,
    /// One side is NULL, the other is the text `NULL`.
    NullVsText,
    /// The patch of the two (the whitespace was the only difference when `whitespace_only`).
    Patch { patch: String, whitespace_only: bool },
    /// Too big for a line diff: sizes, checksums and the offset of the first difference.
    Summary { binary: bool, left: Option<Digest256>, right: Option<Digest256>, first_difference: usize },
    TooLarge { left: usize, right: usize },
    /// The clipboard held no text.
    ClipboardEmpty,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) struct ValueResult {
    pub(in crate::app) outcome: ValueOutcome,
    /// Both sides are JSON (the Format JSON switch means something).
    pub(in crate::app) json: bool,
    /// For two identical values: a patch with every line as context, so the view shows the value itself instead of an empty
    /// page. `None` for every other outcome (and Copy hands out nothing).
    pub(in crate::app) unchanged: Option<String>,
    /// Two short single-line texts: what each card shows and which of it changed.
    pub(in crate::app) inline: Option<Arc<Inline>>,
}

/// Two short one-line values as the narrow panel shows them: each text with the byte ranges that are not in the other one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::app) struct Inline {
    pub(in crate::app) left: String,
    pub(in crate::app) right: String,
    pub(in crate::app) left_changes: Vec<std::ops::Range<usize>>,
    pub(in crate::app) right_changes: Vec<std::ops::Range<usize>>,
}

/// The words of a line: runs of letters and digits, runs of whitespace, and every other character alone (`2026-03-31 08:14`
/// is `2026`, `-`, `03`, `-`, `31`, ` `, `08`, `:`, `14`): a changed number or name is marked whole, not as stray letters.
fn words(text: &str) -> Vec<&str> {
    let kind = |c: char| if c.is_alphanumeric() || c == '_' { 0 } else if c.is_whitespace() { 1 } else { 2 };
    let mut words = Vec::new();
    let mut start = 0;
    let mut last: Option<u8> = None;
    for (at, c) in text.char_indices() {
        let k = kind(c);
        if last.is_some_and(|last| last != k || k == 2) {
            words.push(&text[start..at]);
            start = at;
        }
        last = Some(k);
    }
    if start < text.len() {
        words.push(&text[start..]);
    }
    words
}

/// What of `left` and of `right` is not in the other: the changed words as byte ranges, two ranges a character apart joined into
/// one. Two texts with less than a quarter in common are changed as a whole (a scatter of marks tells nothing).
fn inline_changes(left: &str, right: &str) -> (Vec<std::ops::Range<usize>>, Vec<std::ops::Range<usize>>) {
    let (a, b) = (words(left), words(right));
    let starts = |words: &[&str]| {
        let mut starts = Vec::with_capacity(words.len() + 1);
        let mut at = 0;
        for word in words {
            starts.push(at);
            at += word.len();
        }
        starts.push(at);
        starts
    };
    let (sa, sb) = (starts(&a), starts(&b));
    let mut input = imara_diff::InternedInput::default();
    input.update_before(a.iter().copied());
    input.update_after(b.iter().copied());
    let mut diff = imara_diff::Diff::compute(imara_diff::Algorithm::Myers, &input);
    diff.postprocess_no_heuristic(&input);
    let (mut left_changes, mut right_changes) = (Vec::new(), Vec::new());
    let push = |ranges: &mut Vec<std::ops::Range<usize>>, range: std::ops::Range<usize>, text: &str| {
        if range.is_empty() {
            return;
        }
        match ranges.last_mut() {
            Some(last) if text[last.end..range.start].chars().count() <= 1 => last.end = range.end,
            _ => ranges.push(range),
        }
    };
    let mut changed = 0;
    for hunk in diff.hunks() {
        let (old, new) = (hunk.before.start as usize..hunk.before.end as usize, hunk.after.start as usize..hunk.after.end as usize);
        changed += sa[old.end] - sa[old.start];
        push(&mut left_changes, sa[old.start]..sa[old.end], left);
        push(&mut right_changes, sb[new.start]..sb[new.end], right);
    }
    let same = left.len() - changed;
    if same * 4 < left.len().max(right.len()) {
        let whole = |text: &str| if text.is_empty() { Vec::new() } else { std::iter::once(0..text.len()).collect() };
        return (whole(left), whole(right));
    }
    (left_changes, right_changes)
}

/// The cards of two short one-line texts, `None` for anything longer; a NULL side shows no text and marks nothing.
fn inline(left: &ValueSide, right: &ValueSide, l: &str, r: &str) -> Option<Arc<Inline>> {
    // The line diff reads a text without its last line ending, and so do the cards (the collapsed texts end with one).
    let (l, r) = (l.strip_suffix('\n').unwrap_or(l), r.strip_suffix('\n').unwrap_or(r));
    let short = |text: &str| text.len() <= INLINE_BYTES && !text.contains('\n');
    if !short(l) || !short(r) {
        return None;
    }
    let (mut left_changes, mut right_changes) = if l == r { Default::default() } else { inline_changes(l, r) };
    let whole = |text: &str| if text.is_empty() { Vec::new() } else { std::iter::once(0..text.len()).collect() };
    match (left.null, right.null) {
        (true, true) => (left_changes, right_changes) = Default::default(),
        (true, false) => (left_changes, right_changes) = (Vec::new(), whole(r)),
        (false, true) => (left_changes, right_changes) = (whole(l), Vec::new()),
        _ => {}
    }
    let text = |side: &ValueSide, text: &str| if side.null { String::new() } else { text.to_owned() };
    Some(Arc::new(Inline { left: text(left, l), right: text(right, r), left_changes, right_changes }))
}

/// A patch of `text` against itself: one hunk of context lines, no change.
fn unchanged_patch(text: &str) -> String {
    let text = with_final_newline(text);
    let lines = text.lines().count().max(1);
    let range = if lines == 1 { "1".to_owned() } else { format!("1,{lines}") };
    let mut patch = String::with_capacity(text.len() + lines + 48);
    let _ = writeln!(patch, "--- a/left.txt\n+++ b/right.txt\n@@ -{range} +{range} @@");
    for line in text.lines() {
        patch.push(' ');
        patch.push_str(line);
        patch.push('\n');
    }
    patch
}

/// `text` re-indented, every token as it is stored.
fn json_pretty(text: &str) -> Option<String> {
    crate::json_text::pretty(text)
}

/// `text` re-indented with the keys of every object in order. The members are ordered here, not left to the map type: whether
/// `serde_json` keeps the order of a document is a feature of the build, not of this code.
fn json_sorted(text: &str) -> Option<String> {
    serde_json::to_string_pretty(&sort_keys(crate::json_text::exact_value(text)?)).ok()
}

/// `value` with the keys of every object, at any depth, in order.
pub(in crate::app) fn sort_keys(value: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::Object(map) => {
            let mut members: Vec<_> = map.into_iter().collect();
            members.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(members.into_iter().map(|(key, value)| (key, sort_keys(value))).collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sort_keys).collect()),
        other => other,
    }
}

/// Every line with its whitespace runs made one space, and none at its ends.
fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        for (index, word) in line.split_whitespace().enumerate() {
            if index > 0 {
                out.push(' ');
            }
            out.push_str(word);
        }
        out.push('\n');
    }
    out
}

fn digest(bytes: Option<&[u8]>) -> Option<Digest256> {
    bytes.map(|bytes| Digest256 { len: bytes.len(), sha256: hex::encode(Sha256::digest(bytes)) })
}

/// The offset of the first byte in which the two differ (the length of the shorter one when it is a prefix of the other).
fn first_difference(left: Option<&[u8]>, right: Option<&[u8]>) -> usize {
    let (left, right) = (left.unwrap_or_default(), right.unwrap_or_default());
    left.iter().zip(right).position(|(a, b)| a != b).unwrap_or_else(|| left.len().min(right.len()))
}

/// A hex dump of `bytes`, 16 to a line: what a line diff of binary values compares.
fn hex_dump(bytes: &[u8]) -> String {
    use crate::binary_value::{hex_row, hex_row_count, WIDE_ROW_BYTES};
    let mut out = String::with_capacity(bytes.len() * 5 + 16);
    for index in 0..hex_row_count(bytes.len(), WIDE_ROW_BYTES) {
        if let Some(row) = hex_row(bytes, index, WIDE_ROW_BYTES) {
            let _ = writeln!(out, "{}  {}  {}", row.offset, row.hex, row.ascii);
        }
    }
    out
}

/// The diff of two values. Runs off the UI thread (a side can be 8 MiB).
pub(in crate::app) fn compare_values(left: &ValueSide, right: &ValueSide, options: CompareOptions) -> ValueResult {
    let done = |outcome| ValueResult { outcome, json: false, unchanged: None, inline: None };
    if left.missing || right.missing {
        return done(ValueOutcome::ClipboardEmpty);
    }
    if left.size > MAX_SIDE_BYTES || right.size > MAX_SIDE_BYTES {
        return done(ValueOutcome::TooLarge { left: left.size, right: right.size });
    }
    if left.bytes.is_some() || right.bytes.is_some() {
        let outcome = compare_binary(left, right);
        let unchanged = (outcome == ValueOutcome::Identical)
            .then(|| left.raw().filter(|bytes| bytes.len() <= HEX_BYTES).map(|bytes| unchanged_patch(&hex_dump(bytes))))
            .flatten();
        return ValueResult { unchanged, ..done(outcome) };
    }
    compare_text(left, right, options)
}

fn summary(left: &ValueSide, right: &ValueSide, binary: bool) -> ValueOutcome {
    let (l, r) = (left.raw(), right.raw());
    ValueOutcome::Summary { binary, left: digest(l), right: digest(r), first_difference: first_difference(l, r) }
}

fn compare_binary(left: &ValueSide, right: &ValueSide) -> ValueOutcome {
    let (l, r) = (left.raw(), right.raw());
    if l.is_some() && l == r {
        return ValueOutcome::Identical;
    }
    if left.size.max(right.size) > HEX_BYTES {
        return summary(left, right, true);
    }
    let dump = |bytes: Option<&[u8]>| bytes.map_or_else(|| "NULL\n".to_owned(), hex_dump);
    match unified_patch_as(&dump(l), &dump(r), ("a/left.txt", "b/right.txt")) {
        Some(patch) => ValueOutcome::Patch { patch, whitespace_only: false },
        None => ValueOutcome::Identical,
    }
}

fn compare_text(left: &ValueSide, right: &ValueSide, options: CompareOptions) -> ValueResult {
    let (mut l, mut r): (Cow<str>, Cow<str>) = (Cow::Borrowed(left.shown()), Cow::Borrowed(right.shown()));
    // JSON: both sides must be, and small enough to be worth re-indenting (the cell detail's own limit).
    let small = |side: &ValueSide| !side.null && side.size <= crate::cell_detail::MAX_JSON_FORMAT_LENGTH;
    let pretty = if small(left) && small(right) { json_pretty(&l).zip(json_pretty(&r)) } else { None };
    let json = pretty.is_some();
    if let Some((pretty_left, pretty_right)) = pretty.filter(|_| options.format_json) {
        let sorted = |text: &str, pretty: String| if options.sort_keys { json_sorted(text).unwrap_or(pretty) } else { pretty };
        (l, r) = (Cow::Owned(sorted(&l, pretty_left)), Cow::Owned(sorted(&r, pretty_right)));
    }
    let done = |outcome| ValueResult { outcome, json, unchanged: None, inline: None };
    // Identical: the value as the view would have shown it, every line unchanged.
    let same = |shown: &str| ValueResult { unchanged: Some(unchanged_patch(shown)), inline: inline(left, right, shown, shown), ..done(ValueOutcome::Identical) };
    // A single long line has no useful word diff.
    let long_line = |text: &str| text.len() > LONG_LINE_BYTES && !text.contains('\n');
    if long_line(&l) || long_line(&r) {
        return done(summary(left, right, false));
    }
    let Some(patch) = unified_patch_as(&l, &r, ("a/left.txt", "b/right.txt")) else {
        return if left.null == right.null { same(&l) } else { done(ValueOutcome::NullVsText) };
    };
    let (collapsed_left, collapsed_right) = (collapse_whitespace(&l), collapse_whitespace(&r));
    let whitespace_only = collapsed_left == collapsed_right;
    if !options.ignore_whitespace {
        return ValueResult { inline: inline(left, right, &l, &r), ..done(ValueOutcome::Patch { patch, whitespace_only }) };
    }
    if whitespace_only {
        return done(ValueOutcome::WhitespaceOnly);
    }
    // The patch of the collapsed texts; the sides are never empty here, so it exists.
    match unified_patch_as(&collapsed_left, &collapsed_right, ("a/left.txt", "b/right.txt")) {
        Some(patch) => ValueResult { inline: inline(left, right, &collapsed_left, &collapsed_right), ..done(ValueOutcome::Patch { patch, whitespace_only: false }) },
        None => done(ValueOutcome::Identical),
    }
}

/// What a values compare tab holds.
pub(in crate::app) struct ValuesCompare {
    pub(in crate::app) left: ValueSide,
    pub(in crate::app) right: ValueSide,
    pub(in crate::app) options: CompareOptions,
    /// What the last diff found; `None` until the first one is made.
    pub(in crate::app) result: Option<ValueResult>,
    /// How far apart the two values are, when both are short scalars of one kind; made from the held values, so only a
    /// swap changes it.
    pub(in crate::app) delta: Option<crate::value_delta::ValueDelta>,
    /// Reads a date-time without a zone against one that has it: the zone the app shows date-times in.
    display: crate::time_zone::Resolved,
    /// What the chip calls the sides: A and B in the Value panel, whose cards are named so.
    names: crate::value_delta::Names,
}

/// What the tab draws of a [`ValuesCompare`].
pub(in crate::app) struct View {
    pub(in crate::app) options: CompareOptions,
    pub(in crate::app) json: bool,
    /// Which sides are NULL (left, right).
    pub(in crate::app) null: (bool, bool),
    /// The chip of the toolbar.
    pub(in crate::app) delta: Option<crate::value_delta::ValueDelta>,
    /// The diff is shown and the whitespace is the only difference.
    pub(in crate::app) whitespace_only: bool,
    /// What takes the place of the diff: the selector of the note and its lines.
    pub(in crate::app) note: Option<(&'static str, Vec<String>)>,
    /// The two values are the same and the view shows the value, every line unchanged.
    pub(in crate::app) identical: bool,
    /// What the view shows is a line on each side at most: no line numbers, no line counts.
    pub(in crate::app) one_line: bool,
    /// Two short one-line values: the panel shows them as two cards instead of a diff.
    pub(in crate::app) inline: Option<Arc<Inline>>,
}

impl ValuesCompare {
    pub(in crate::app) fn new(left: ValueSide, right: ValueSide, display: crate::time_zone::Resolved, names: crate::value_delta::Names) -> Self {
        let mut values = Self { left, right, options: CompareOptions::default(), result: None, delta: None, display, names };
        values.make_delta();
        values
    }

    fn make_delta(&mut self) {
        self.delta = self.left.delta_side().zip(self.right.delta_side()).and_then(|(left, right)| crate::value_delta::between(&left, &right, &self.display, self.names));
    }

    pub(in crate::app) fn view(&self) -> View {
        let whitespace_only = matches!(self.result.as_ref().map(|result| &result.outcome), Some(ValueOutcome::Patch { whitespace_only: true, .. }));
        View {
            options: self.options,
            json: self.result.as_ref().is_some_and(|result| result.json),
            null: (self.left.null, self.right.null),
            delta: self.delta.clone(),
            whitespace_only,
            note: self.note(),
            identical: self.result.as_ref().is_some_and(|result| result.unchanged.is_some()),
            inline: self.result.as_ref().and_then(|result| result.inline.clone()),
            one_line: self.result.as_ref().is_some_and(|result| {
                let shown = match &result.outcome {
                    ValueOutcome::Patch { patch, .. } => Some(patch.as_str()),
                    _ => result.unchanged.as_deref(),
                };
                shown.is_some_and(|patch| patch.lines().filter(|line| !line.starts_with("--- ") && !line.starts_with("+++ ") && !line.starts_with("@@")).count() <= 2)
            }),
        }
    }

    fn note(&self) -> Option<(&'static str, Vec<String>)> {
        use crate::binary_value::format_size;
        let outcome = &self.result.as_ref()?.outcome;
        let one = |selector, text: Cow<'static, str>| Some((selector, vec![text.into_owned()]));
        match outcome {
            ValueOutcome::Patch { .. } => None,
            // The view shows the value itself, and the legend says it is the same on both sides.
            ValueOutcome::Identical if self.result.as_ref().is_some_and(|result| result.unchanged.is_some()) => None,
            ValueOutcome::Identical => one("compare-identical", t!("ddl.values_identical")),
            ValueOutcome::WhitespaceOnly => one("compare-whitespace-only", t!("ddl.only_whitespace_differs")),
            ValueOutcome::NullVsText => one("compare-null-vs-text", t!("ddl.null_vs_text")),
            ValueOutcome::ClipboardEmpty => one("compare-clipboard-empty", t!("ddl.clipboard_empty")),
            ValueOutcome::TooLarge { left, right } => {
                one("compare-too-large", t!("ddl.value_too_large", left = format_size(*left), right = format_size(*right), max = format_size(MAX_SIDE_BYTES)))
            }
            ValueOutcome::Summary { binary, left, right, first_difference } => {
                let side = |label: &str, digest: &Option<Digest256>| match digest {
                    Some(digest) => t!("ddl.summary_side", label = label, size = format_size(digest.len), bytes = digest.len, sha = digest.sha256.as_str()).into_owned(),
                    None => format!("{label}: NULL"),
                };
                let title = if *binary { t!("ddl.summary_binary") } else { t!("ddl.summary_text") };
                Some((
                    "compare-summary",
                    vec![
                        title.into_owned(),
                        side(&self.left.label, left),
                        side(&self.right.label, right),
                        t!("ddl.summary_first_difference", offset = first_difference).into_owned(),
                    ],
                ))
            }
        }
    }
}

/// A value marked for compare, kept until another one is marked.
pub(in crate::app) struct Marked {
    pub(in crate::app) side: ValueSide,
    /// `column · row n`: what the menu item names it.
    pub(in crate::app) menu: String,
    /// The cell it was read from, outlined in its grid while the rows stay where they were; `None` once they moved (a new page,
    /// a refresh, a sort): the value is still marked, the cell is no longer known.
    pub(in crate::app) cell: Option<MarkedCell>,
}

/// Where a marked value sits: a loaded row (staged rows not counted, so staging one above it does not move it) and a source column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) struct MarkedCell {
    pub(in crate::app) tab_id: u64,
    pub(in crate::app) loaded_row: usize,
    pub(in crate::app) source_column: usize,
}

/// What the cell menu offers for the current selection.
pub(in crate::app) struct CompareMenu {
    /// Exactly two cells are selected.
    pub(in crate::app) two_cells: bool,
    pub(in crate::app) one_cell: bool,
    /// The one selected cell has a change staged on it.
    pub(in crate::app) original: bool,
    /// A document store with exactly two rows selected.
    pub(in crate::app) two_documents: bool,
    /// The name of the marked value, when there is one.
    pub(in crate::app) marked: Option<String>,
    /// The one selected cell is the marked one: its menu clears the mark instead of marking it.
    pub(in crate::app) on_marked: bool,
}

impl CompareMenu {
    pub(in crate::app) fn is_empty(&self) -> bool {
        !(self.two_cells || self.one_cell || self.two_documents)
    }
}

impl AppRoot {
    /// The selection of `tab_id`, normalized.
    fn compare_range(&self, tab_id: u64) -> Option<CellRange> {
        self.view(tab_id).grid_ui.selection.borrow().range.map(CellRange::normalized)
    }

    /// The one selected cell, when exactly one is.
    pub(in crate::app) fn single_selected_cell(&self, tab_id: u64) -> Option<CellPosition> {
        self.compare_range(tab_id).filter(|range| range.start == range.end).map(|range| range.start)
    }

    pub(in crate::app) fn compare_menu(&self, tab_id: u64) -> CompareMenu {
        let (rows, columns) = self.compare_range(tab_id).map_or((0, 0), |range| (range.end.row - range.start.row + 1, range.end.column - range.start.column + 1));
        let document_store = self.workspace.tab(tab_id).is_some_and(|tab| tab.query_mode.is_mongo_find());
        CompareMenu {
            two_cells: rows * columns == 2,
            one_cell: rows * columns == 1,
            original: rows * columns == 1 && self.compare_range(tab_id).is_some_and(|range| self.cell_has_staged_change(tab_id, range.start)),
            two_documents: document_store && rows == 2,
            marked: self.compare_marked.as_ref().map(|marked| marked.menu.clone()),
            on_marked: self.single_selected_cell(tab_id).is_some_and(|position| {
                self.marked_column_in_row(tab_id, position.row).is_some_and(|column| self.source_column_for_display(tab_id, position.column) == Some(column))
            }),
        }
    }

    /// A cell as a side of a compare: its whole value (a Mongo cell from the row read, a binary one as bytes). `with_title`
    /// puts the tab's title in the label, for a compare that crosses tabs.
    fn grid_side(&self, tab: &Tab, position: CellPosition, with_title: bool) -> Result<ValueSide, String> {
        if tab.query_mode.is_mongo_find() && self.mongo_row_loading(tab.id, position.row) {
            return Err(t!("grid.compare_row_loading").into_owned());
        }
        let detail = self.build_cell_detail(tab, position).ok_or_else(|| t!("grid.compare_no_value").into_owned())?;
        let place = format!("{} \u{00B7} {}", detail.column_name, t!("grid.compare_row", row = detail.row_number));
        let label = if with_title { format!("{} \u{00B7} {place}", tab.title) } else { place };
        if detail.is_null {
            return Ok(ValueSide::null(label));
        }
        if let Some(binary) = &detail.binary {
            if binary.len > MAX_SIDE_BYTES {
                return Ok(ValueSide::oversized(label, binary.len));
            }
            if let Some(bytes) = self.cell_detail_bytes(tab.id, &detail) {
                return Ok(ValueSide::bytes(label, bytes));
            }
        }
        // A document or an array of a document store reads as Extended JSON: it parses, so it can be formatted and its keys ordered.
        // (A staged edit of the cell is its own text: the JSON is of the stored value.)
        let text = match detail.formatted_json.as_deref().filter(|_| tab.query_mode.is_mongo_find() && self.pending_cell_text(tab.id, position).is_none()) {
            Some(json) => Arc::from(json),
            None => detail.value.clone(),
        };
        Ok(self.with_column_hints(tab, position, ValueSide::text(label, text)))
    }

    /// `side` with what the column of the cell at `position` says about how its text reads (a date, a float).
    fn with_column_hints(&self, tab: &Tab, position: CellPosition, side: ValueSide) -> ValueSide {
        let (source, grid) = (self.source_column_for_display(tab.id, position.column), self.grid(tab.id));
        let time = source.and_then(|source| grid.source().time_columns()?.get(source).cloned()).map(Arc::new);
        let float = source.and_then(|source| self.resolved_column_type(tab.id, source)).is_some_and(|type_name| super::super::results::column_type::value_kind(&type_name) == super::super::results::column_type::ValueKind::Float);
        side.with_column(time, float)
    }

    /// Whether the cell at display `position` has a change staged on it that Apply would write (a new row has no stored value).
    pub(in crate::app) fn cell_has_staged_change(&self, tab_id: u64, position: CellPosition) -> bool {
        !self.grid(tab_id).is_staged_row(position.row) && self.workspace.runtime(tab_id).is_some_and(|runtime| runtime.pending_cell_text(position).is_some())
    }

    /// The stored value of the cell at `position`, as the page holds it: what a staged change or a draft is compared with.
    fn stored_side(&self, tab: &Tab, position: CellPosition, label: String) -> Result<ValueSide, String> {
        let no_value = || t!("grid.compare_no_value").into_owned();
        let grid = self.grid(tab.id);
        let source_column = self.source_column_for_display(tab.id, position.column).ok_or_else(no_value)?;
        let source = CellPosition { row: position.row, column: source_column };
        if tab.query_mode.is_mongo_find() {
            if self.mongo_row_loading(tab.id, position.row) {
                return Err(t!("grid.compare_row_loading").into_owned());
            }
            let fields = self.mongo_row_fields(tab.id, position.row)?;
            let name = grid.column_name(source_column).ok_or_else(no_value)?;
            return Ok(match fields.fields.iter().find(|field| field.name == name) {
                Some(field) if field.value.is_null() => ValueSide::null(label),
                Some(field) => ValueSide::text(label, Arc::from(mongo_detail_value(field))),
                // A field the document does not have: nothing, not NULL.
                None => ValueSide::text(label, Arc::from("")),
            });
        }
        // An attribute the item does not have (DynamoDB): nothing, not the dash the grid draws for it.
        if grid.cell_state(source) == crate::grid::CellState::Missing {
            return Ok(ValueSide::text(label, Arc::from("")));
        }
        if grid.cell_is_null(source) {
            return Ok(ValueSide::null(label));
        }
        if let Some(bytes) = self.stored_bytes(tab, source_column, source) {
            return Ok(if bytes.len() > MAX_SIDE_BYTES { ValueSide::oversized(label, bytes.len()) } else { ValueSide::bytes(label, &bytes) });
        }
        let text = grid.full_cell_text(source).or_else(|| grid.cell_text(source).map(|text| text.to_string())).ok_or_else(no_value)?;
        Ok(self.with_column_hints(tab, position, ValueSide::text(label, Arc::from(text))))
    }

    /// The bytes of a binary cell as the page holds them (real bytes, or PostgreSQL's `\x` text); `None` for any other cell.
    fn stored_bytes(&self, tab: &Tab, source_column: usize, source: CellPosition) -> Option<Vec<u8>> {
        use crate::binary_value::{from_hex_form, HexForm};
        if tab.query_mode.is_mongo() || tab.query_mode.is_redis() {
            return None;
        }
        let grid = self.grid(tab.id);
        if let Some(bytes) = grid.cell_bytes(source) {
            return Some(bytes.to_vec());
        }
        if grid.native_type(source_column) == Some("bytea") {
            return from_hex_form(grid.cell_str(source)?, HexForm::PgBytea);
        }
        None
    }

    /// The cell at `position` as a staged change leaves it against what the page holds: `(Original, Edited)`.
    fn original_sides(&self, tab: &Tab, position: CellPosition) -> Result<(ValueSide, ValueSide), String> {
        let mut edited = self.grid_side(tab, position, false)?;
        let place = std::mem::take(&mut edited.label);
        edited.label = format!("{place} \u{00B7} {}", t!("grid.compare_edited"));
        let stored = self.stored_side(tab, position, format!("{place} \u{00B7} {}", t!("grid.compare_original")))?;
        Ok((stored, edited))
    }

    /// The draft typed in the Value panel's editor of the cell at `position` as a side: bytes when the cell is binary and the draft
    /// reads as bytes, else its text.
    fn draft_side(&self, tab: &Tab, position: CellPosition, draft: &str, label: String) -> ValueSide {
        let source_column = self.source_column_for_display(tab.id, position.column);
        let bytes = source_column.and_then(|column| {
            let source = CellPosition { row: position.row, column };
            let form = self.binary_column_form(tab, position.row, column, self.grid(tab.id).cell_bytes(source).is_some())?;
            self.stored_bytes(tab, column, source)?;
            crate::binary_value::from_hex_form(draft, form)
        });
        match bytes {
            Some(bytes) => ValueSide::bytes(label, &bytes),
            None => self.with_column_hints(tab, position, ValueSide::text(label, Arc::from(draft))),
        }
    }

    /// Whether the draft in the Value panel's editor differs from the stored value of its cell: what the panel's Compare with
    /// Original button needs. A draft of a big value is taken to differ (reading it per frame would cost more than the button).
    pub(in crate::app) fn draft_differs_from_original(&self, tab_id: u64, cx: &gpui::App) -> bool {
        let Some(edit) = self.view(tab_id).detail_ui.edit.as_ref() else { return false };
        if edit.seed_text.len() > DRAFT_CHECK_BYTES {
            return true;
        }
        let Some(tab) = self.workspace.tab(tab_id) else { return false };
        match self.stored_side(tab, edit.position, String::new()) {
            Ok(stored) if stored.bytes.is_some() => true,
            Ok(stored) => edit.editor.value(cx).as_ref() != if stored.null { "" } else { stored.text.as_ref() },
            Err(_) => false,
        }
    }

    /// A row of a document store as a side: the document as relaxed Extended JSON, keys in order.
    fn document_side(&self, tab: &Tab, row: usize) -> Result<ValueSide, String> {
        let fields = self.mongo_row_fields(tab.id, row)?;
        let document = serde_json::Value::Object(fields.fields.iter().map(|field| (field.name.clone(), field.value.clone())).collect());
        let text = serde_json::to_string_pretty(&sort_keys(crate::cell_value::relaxed_ejson(&document))).map_err(|error| error.to_string())?;
        Ok(ValueSide::text(t!("grid.compare_row", row = row + 1).into_owned(), Arc::from(text)))
    }

    fn clipboard_side(cx: &gpui::App) -> ValueSide {
        let label = t!("ddl.clipboard").into_owned();
        match cx.read_from_clipboard().and_then(|item| item.text()) {
            Some(text) if !text.is_empty() => ValueSide::text(label, Arc::from(text)),
            _ => ValueSide::missing(label),
        }
    }

    /// A refusal the user has to see, in the error line of the results.
    fn compare_refused(&mut self, tab_id: u64, error: String, cx: &mut Context<Self>) {
        self.view_mut(tab_id).detail_ui.error = Some(error);
        self.notify_tab(tab_id, cx);
    }

    fn compare_tab_of(&self, tab_id: u64) -> Option<Tab> {
        self.workspace.tab(tab_id).cloned()
    }

    /// Whether the selection `range` of `tab_id` is one `source` compares.
    fn compare_fits(&self, tab_id: u64, source: CompareSource, range: CellRange) -> bool {
        let (rows, columns) = (range.end.row - range.start.row + 1, range.end.column - range.start.column + 1);
        match source {
            CompareSource::TwoCells => rows * columns == 2,
            // A document compare needs a document store.
            CompareSource::Documents => rows == 2 && self.workspace.tab(tab_id).is_some_and(|tab| tab.query_mode.is_mongo_find()),
            CompareSource::Marked => rows * columns == 1 && self.compare_marked.is_some(),
            CompareSource::Clipboard => rows * columns == 1,
            CompareSource::Original => rows * columns == 1 && self.cell_has_staged_change(tab_id, range.start),
        }
    }

    /// The two sides `source` makes of the cells `at` of `tab`.
    fn panel_sides(&self, tab: &Tab, source: CompareSource, at: CellRange, cx: &gpui::App) -> Result<(ValueSide, ValueSide), String> {
        match source {
            CompareSource::TwoCells => Ok((self.grid_side(tab, at.start, false)?, self.grid_side(tab, at.end, false)?)),
            CompareSource::Documents => Ok((self.document_side(tab, at.start.row)?, self.document_side(tab, at.end.row)?)),
            CompareSource::Marked => {
                let marked = self.compare_marked.as_ref().map(|marked| marked.side.clone()).ok_or_else(|| t!("grid.compare_no_value").into_owned())?;
                Ok((marked, self.grid_side(tab, at.start, true)?))
            }
            CompareSource::Clipboard => Ok((self.grid_side(tab, at.start, false)?, Self::clipboard_side(cx))),
            CompareSource::Original => self.original_sides(tab, at.start),
        }
    }

    /// Compares the cells `at` of `tab_id` in the Compare tab of its Value panel. `open` is a command (the panel's Compare tab opens
    /// and is shown); else it is the panel following the selection (the tab stays as it is).
    fn compare_in_panel(&mut self, tab_id: u64, source: CompareSource, at: CellRange, open: bool, cx: &mut Context<Self>) {
        let Some(tab) = self.compare_tab_of(tab_id) else { return };
        match self.panel_sides(&tab, source, at, cx) {
            Ok((left, right)) => self.show_panel_compare(tab_id, source, at, left, right, open, cx),
            Err(error) => self.compare_refused(tab_id, error, cx),
        }
    }

    /// Makes `left` against `right` what the Compare tab of the Value panel of `tab_id` shows, and diffs them.
    #[allow(clippy::too_many_arguments)]
    fn show_panel_compare(&mut self, tab_id: u64, source: CompareSource, at: CellRange, left: ValueSide, right: ValueSide, open: bool, cx: &mut Context<Self>) {
        let Some(connection) = self.workspace.tab(tab_id).map(|tab| tab.connection_id.clone()) else { return };
        let display = self.compare_display_reader(&connection);
        let mut values = ValuesCompare::new(left, right, display, crate::value_delta::Names::AB);
        match self.panel_compares.get_mut(&tab_id) {
            // The view and the toggles stay as the user left them.
            Some(panel) => {
                values.options = panel.state.values.as_ref().map_or(values.options, |held| held.options);
                panel.state.left.label = values.left.label.clone();
                panel.state.right.label = values.right.label.clone();
                panel.state.values = Some(values);
                (panel.source, panel.at) = (source, at);
            }
            // The panel is narrow: it starts in one column.
            None => {
                values.options.split = false;
                let state = DdlCompareState {
                    left: CompareSide { id: None, label: values.left.label.clone() },
                    right: CompareSide { id: None, label: values.right.label.clone() },
                    status: CompareStatus::Loading,
                    patch: None,
                    additions: 0,
                    deletions: 0,
                    diff: None,
                    values: Some(values),
                    fetch: 0,
                    task: None,
                };
                self.panel_compares.insert(tab_id, PanelCompare { state, source, at });
            }
        }
        self.diff_values(CompareKey::Panel(tab_id), cx);
        if open {
            self.open_cell_detail_tab(tab_id, CellDetailTab::Compare, cx);
        } else {
            self.notify_tab(tab_id, cx);
        }
    }

    /// The selection of `tab_id` changed: while the Compare tab of its Value panel is open, it compares what the selection now is
    /// by the same source, when the selection is one the source takes and other cells than the ones compared. Any other selection
    /// leaves the last compare shown.
    pub(in crate::app) fn follow_panel_compare(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some((source, at)) = self.panel_compares.get(&tab_id).map(|panel| (panel.source, panel.at)) else { return };
        let Some(range) = self.compare_range(tab_id) else { return };
        if range != at && self.compare_fits(tab_id, source, range) {
            self.compare_in_panel(tab_id, source, range, false, cx);
        }
    }

    /// Drops the compare of the Value panel of `tab_id` once its Compare tab is no longer open.
    pub(in crate::app) fn forget_closed_panel_compare(&mut self, tab_id: u64) {
        if self.panel_compares.is_empty() {
            return;
        }
        let open = self.workspace.runtime(tab_id).is_some_and(|runtime| runtime.cell_detail.open && runtime.cell_detail.opened_tabs.contains(&CellDetailTab::Compare));
        if !open {
            self.panel_compares.remove(&tab_id);
        }
    }

    /// "Compare Values": the two selected cells.
    pub(in crate::app) fn compare_grid_values(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(range) = self.compare_range(tab_id).filter(|range| self.compare_fits(tab_id, CompareSource::TwoCells, *range)) else { return };
        self.compare_in_panel(tab_id, CompareSource::TwoCells, range, true, cx);
    }

    /// "Compare Documents": the two selected rows of a document store.
    pub(in crate::app) fn compare_grid_documents(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(range) = self.compare_range(tab_id).filter(|range| self.compare_fits(tab_id, CompareSource::Documents, *range)) else { return };
        self.compare_in_panel(tab_id, CompareSource::Documents, range, true, cx);
    }

    /// "Compare with Clipboard": the cell at `position` (the cell detail passes its own), else the one selected cell.
    pub(in crate::app) fn compare_grid_with_clipboard(&mut self, tab_id: u64, position: Option<CellPosition>, cx: &mut Context<Self>) {
        let Some(position) = position.or_else(|| self.single_selected_cell(tab_id)) else { return };
        self.compare_in_panel(tab_id, CompareSource::Clipboard, CellRange { start: position, end: position }, true, cx);
    }

    /// "Mark for Compare": keeps the selected cell's value for "Compare with Marked", in this tab or another.
    pub(in crate::app) fn mark_grid_value(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let (Some(tab), Some(position)) = (self.compare_tab_of(tab_id), self.single_selected_cell(tab_id)) else { return };
        match self.grid_side(&tab, position, true) {
            Ok(side) => {
                let menu = side.label.strip_prefix(&format!("{} \u{00B7} ", tab.title)).unwrap_or(&side.label).to_owned();
                let grid = self.grid(tab_id);
                let cell = (!grid.is_staged_row(position.row))
                    .then(|| self.source_column_for_display(tab_id, position.column))
                    .flatten()
                    .map(|source_column| MarkedCell { tab_id, loaded_row: position.row - grid.staged_before(position.row), source_column });
                let previous = self.compare_marked.replace(Marked { side, menu, cell }).and_then(|marked| marked.cell);
                // The outline leaves the cell marked before, in its own tab.
                if let Some(previous) = previous.filter(|previous| previous.tab_id != tab_id) {
                    self.notify_tab(previous.tab_id, cx);
                }
                self.notify_tab(tab_id, cx);
            }
            Err(error) => self.compare_refused(tab_id, error, cx),
        }
    }

    /// "Clear Compare Mark": no value is marked any more, and its cell loses its outline.
    pub(in crate::app) fn clear_compare_mark(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let cell = self.compare_marked.take().and_then(|marked| marked.cell);
        if let Some(cell) = cell.filter(|cell| cell.tab_id != tab_id) {
            self.notify_tab(cell.tab_id, cx);
        }
        self.notify_tab(tab_id, cx);
    }

    /// The rows of `tab_id` moved (a new page, a refresh, a sort): the marked value stays, its outline goes.
    pub(in crate::app) fn forget_marked_cell(&mut self, tab_id: u64) {
        if let Some(marked) = self.compare_marked.as_mut().filter(|marked| marked.cell.is_some_and(|cell| cell.tab_id == tab_id)) {
            marked.cell = None;
        }
    }

    /// The source column of the marked cell in `row` of `tab_id`, when it is there.
    pub(in crate::app) fn marked_column_in_row(&self, tab_id: u64, row: usize) -> Option<usize> {
        let cell = self.compare_marked.as_ref()?.cell.filter(|cell| cell.tab_id == tab_id)?;
        let grid = self.grid(tab_id);
        (!grid.is_staged_row(row) && row - grid.staged_before(row) == cell.loaded_row).then_some(cell.source_column)
    }

    /// "Compare with Marked": the marked value against the selected cell.
    pub(in crate::app) fn compare_grid_with_marked(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(range) = self.compare_range(tab_id).filter(|range| self.compare_fits(tab_id, CompareSource::Marked, *range)) else { return };
        self.compare_in_panel(tab_id, CompareSource::Marked, range, true, cx);
    }

    /// "Compare with Original": the one selected cell with a change staged on it, against its stored value.
    pub(in crate::app) fn compare_grid_with_original(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(range) = self.compare_range(tab_id).filter(|range| self.compare_fits(tab_id, CompareSource::Original, *range)) else { return };
        self.compare_in_panel(tab_id, CompareSource::Original, range, true, cx);
    }

    /// "Compare with Original" of the Value panel's editor: the draft typed there against the stored value of its cell. The sides
    /// are those of the moment of the click (the draft is not followed while it is typed; the button runs it again).
    pub(in crate::app) fn compare_draft_with_original(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let (Some(tab), Some(edit)) = (self.compare_tab_of(tab_id), self.view(tab_id).detail_ui.edit.as_ref()) else { return };
        let (position, draft) = (edit.position, edit.editor.value(cx).to_string());
        let (original, place) = match self.grid_side(&tab, position, false) {
            Ok(side) => (side.label.clone(), side.label),
            Err(error) => return self.compare_refused(tab_id, error, cx),
        };
        let stored = match self.stored_side(&tab, position, format!("{original} \u{00B7} {}", t!("grid.compare_original"))) {
            Ok(stored) => stored,
            Err(error) => return self.compare_refused(tab_id, error, cx),
        };
        let edited = self.draft_side(&tab, position, &draft, format!("{place} \u{00B7} {}", t!("grid.compare_edited")));
        self.show_panel_compare(tab_id, CompareSource::Original, CellRange { start: position, end: position }, stored, edited, true, cx);
    }

    /// The palette's "Compare Cell with Clipboard": the one selected cell of the results the active tab shows.
    pub(in crate::app) fn compare_active_cell_with_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab_id) = self.active_results_tab() else { return };
        if self.single_selected_cell(tab_id).is_none() {
            window.push_notification(t!("grid.compare_select_one_cell"), cx);
            return;
        }
        self.compare_grid_with_clipboard(tab_id, None, cx);
    }

    /// "Compare Selection with Clipboard" in a SQL editor: the selection, else the whole text.
    pub(in crate::app) fn compare_editor_with_clipboard(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.workspace.active_tab().filter(|tab| assistant::is_sql_editor(tab)).cloned() else { return };
        let text = self.editor_text_for_assistant(tab.id, &tab.sql, cx);
        let left = ValueSide::text(tab.title.clone(), Arc::from(text));
        self.open_value_compare(&tab.connection_id, left, Self::clipboard_side(cx), CompareOptions::default(), cx);
    }

    /// Opens the compare tab of `left` and `right` and makes the first diff. A Compare Values tab that is open is used again
    /// (what it held is replaced), so the tabs do not pile up.
    fn open_value_compare(&mut self, connection: &str, left: ValueSide, right: ValueSide, options: CompareOptions, cx: &mut Context<Self>) {
        let title = t!("grid.compare_values").into_owned();
        let display = self.compare_display_reader(connection);
        let reused = self.workspace.tabs().iter().map(|tab| tab.id).find(|id| self.compare_tabs.get(id).is_some_and(|state| state.values.is_some()));
        let tab_id = match reused {
            Some(id) => {
                if let Some(tab) = self.workspace.tab_mut(id) {
                    tab.connection_id = connection.to_owned();
                }
                id
            }
            None => self.workspace.open_compare_tab(connection, &title),
        };
        let mut values = ValuesCompare::new(left, right, display, crate::value_delta::Names::LeftRight);
        values.options = options;
        let state = DdlCompareState {
            left: CompareSide { id: None, label: values.left.label.clone() },
            right: CompareSide { id: None, label: values.right.label.clone() },
            status: CompareStatus::Loading,
            patch: None,
            additions: 0,
            deletions: 0,
            diff: None,
            values: Some(values),
            fetch: 0,
            task: None,
        };
        self.compare_tabs.insert(tab_id, state);
        self.diff_values(CompareKey::Tab(tab_id), cx);
        self.activate_tab_ui(tab_id, cx);
        self.notify_chrome(cx);
        cx.notify();
    }

    /// How a date-time without a zone is read against one with a zone: in the zone the app shows date-times in (UTC when it
    /// shows them as the database returned them).
    fn compare_display_reader(&self, connection: &str) -> crate::time_zone::Resolved {
        use crate::time_zone::{TimeFormat, Zone};
        let zone = match self.default_instant_format(connection).target {
            Zone::Keep => Zone::Utc,
            zone => zone,
        };
        TimeFormat { read_as: zone.clone(), target: zone, ..TimeFormat::default() }.resolve().unwrap_or_else(|_| crate::time_zone::Resolved::utc())
    }

    /// Makes the diff of the values the compare holds, off the UI thread; an older one still running is dropped.
    fn diff_values(&mut self, key: CompareKey, cx: &mut Context<Self>) {
        let Some(state) = self.compare_state_mut(key) else { return };
        let Some(values) = &state.values else { return };
        let (left, right, options) = (values.left.clone(), values.right.clone(), values.options);
        state.fetch += 1;
        let fetch = state.fetch;
        // Two small values are diffed at once: a frame without their result would show the view of the last pair, then this one.
        if left.size.max(right.size) <= SYNC_DIFF_BYTES {
            state.task = None;
            let result = compare_values(&left, &right, options);
            self.values_diffed(key, fetch, result, cx);
            return;
        }
        let work = cx.background_executor().spawn(async move { compare_values(&left, &right, options) });
        state.task = Some(cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| this.values_diffed(key, fetch, result, cx));
        }));
    }

    fn values_diffed(&mut self, key: CompareKey, fetch: u64, result: ValueResult, cx: &mut Context<Self>) {
        let Some(state) = self.compare_state_mut(key).filter(|state| state.fetch == fetch) else { return };
        state.task = None;
        let Some(split) = state.values.as_ref().map(|values| values.options.split) else { return };
        let patch = match &result.outcome {
            ValueOutcome::Patch { patch, .. } => Some(patch.clone()),
            _ => None,
        };
        let unchanged = patch.is_none() && result.unchanged.is_some();
        let mode = if split { DiffMode::Split } else { DiffMode::Unified };
        state.status = match state.show_patch(patch.or_else(|| result.unchanged.clone()), None, mode, cx) {
            Ok(()) => CompareStatus::Ready,
            Err(error) => CompareStatus::Failed(error),
        };
        // The unchanged lines are only shown: there is no patch to copy.
        if unchanged {
            state.patch = None;
        }
        if let Some(values) = state.values.as_mut() {
            values.result = Some(result);
        }
        self.notify_compare(key, cx);
    }

    /// Split / Unified: only the view changes.
    pub(in crate::app) fn set_compare_split(&mut self, key: CompareKey, split: bool, cx: &mut Context<Self>) {
        let Some(state) = self.compare_state_mut(key) else { return };
        let Some(values) = state.values.as_mut() else { return };
        values.options.split = split;
        if let Some(diff) = &state.diff {
            diff.update(cx, |diff, cx| diff.set_mode(if split { DiffMode::Split } else { DiffMode::Unified }, cx));
        }
        self.notify_compare(key, cx);
    }

    pub(in crate::app) fn toggle_compare_option(&mut self, key: CompareKey, toggle: Toggle, cx: &mut Context<Self>) {
        let Some(values) = self.compare_state_mut(key).and_then(|state| state.values.as_mut()) else { return };
        let options = &mut values.options;
        match toggle {
            Toggle::FormatJson => options.format_json = !options.format_json,
            Toggle::SortKeys => options.sort_keys = !options.sort_keys,
            Toggle::IgnoreWhitespace => options.ignore_whitespace = !options.ignore_whitespace,
        }
        self.diff_values(key, cx);
        self.notify_compare(key, cx);
    }

    /// Swap: the left side becomes the right one.
    pub(in crate::app) fn swap_compare_sides(&mut self, key: CompareKey, cx: &mut Context<Self>) {
        let Some(state) = self.compare_state_mut(key) else { return };
        let Some(values) = state.values.as_mut() else { return };
        std::mem::swap(&mut values.left, &mut values.right);
        std::mem::swap(&mut state.left.label, &mut state.right.label);
        values.make_delta();
        self.diff_values(key, cx);
        self.notify_compare(key, cx);
    }

    /// The compare's controls in the Value panel's header: Swap, and a menu of the rest (Unified and Split while a diff is shown,
    /// Format JSON and Sort keys when the values are JSON, Ignore whitespace, Copy the difference). `None` while the panel holds
    /// no values compare.
    pub(in crate::app) fn panel_compare_actions(&self, tab_id: u64, cx: &mut Context<Self>) -> Option<Div> {
        use super::super::results::placement::panel_icon_button;
        let key = CompareKey::Panel(tab_id);
        let state = self.compare_state(key)?;
        let view = state.values.as_ref()?.view();
        let has_patch = state.patch.is_some();
        let (options, json, cards) = (view.options, view.json, view.inline.is_some() && view.note.is_none());
        let chrome = super::super::results::detail_view::chrome_button_variant(false, cx);
        let root = cx.entity().downgrade();
        let menu = panel_icon_button(("compare-options", tab_id), Icon::empty().path("icons/ellipsis.svg"), chrome)
            .tooltip(t!("ddl.compare_options"))
            .dropdown_menu(move |menu, _, _| {
                let item = |selector: &'static str, label: Cow<'static, str>, run: fn(&mut AppRoot, CompareKey, &mut Context<AppRoot>)| {
                    let root = root.clone();
                    let label = label.into_owned();
                    PopupMenuItem::element(move |_, _| {
                        let label = label.clone();
                        div().debug_selector(move || selector.into()).child(label)
                    })
                    .on_click(move |_, _, app| {
                        let _ = root.update(app, |this, cx| run(this, key, cx));
                    })
                };
                // Two cards have no columns to choose between.
                let menu = if cards {
                    menu
                } else {
                    menu.item(item("compare-unified", t!("ddl.unified"), |this, key, cx| this.set_compare_split(key, false, cx)).checked(!options.split))
                        .item(item("compare-split", t!("ddl.split"), |this, key, cx| this.set_compare_split(key, true, cx)).checked(options.split))
                        .separator()
                };
                let menu = if json {
                    menu.item(item("compare-format-json", t!("ddl.format_json"), |this, key, cx| this.toggle_compare_option(key, Toggle::FormatJson, cx)).checked(options.format_json))
                        .when(options.format_json, |menu| {
                            menu.item(item("compare-sort-keys", t!("ddl.sort_keys"), |this, key, cx| this.toggle_compare_option(key, Toggle::SortKeys, cx)).checked(options.sort_keys))
                        })
                } else {
                    menu
                };
                menu.item(item("compare-ignore-whitespace", t!("ddl.ignore_whitespace"), |this, key, cx| this.toggle_compare_option(key, Toggle::IgnoreWhitespace, cx)).checked(options.ignore_whitespace))
                    .separator()
                    .item(item("compare-copy", t!("ddl.copy_patch"), |this, key, cx| this.copy_compare(key, cx)).icon(Icon::empty().path("icons/copy.svg")).disabled(!has_patch))
            });
        Some(
            div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(2.0))
                .child(
                    div().debug_selector(|| "compare-swap".into()).flex_shrink_0().child(
                        panel_icon_button(("compare-swap", tab_id), Icon::empty().path("icons/arrow-left-right.svg"), chrome)
                            .tooltip(t!("ddl.swap"))
                            .on_click(cx.listener(move |this, _, _, cx| this.swap_compare_sides(key, cx))),
                    ),
                )
                .child(div().debug_selector(|| "compare-options".into()).flex_shrink_0().child(menu))
                .child(div().w(px(1.0)).h(px(14.0)).mx(px(4.0)).bg(theme::border())),
        )
    }

    /// Two short one-line values in the Value panel: a card for each, named by a letter and its label, the changed words marked
    /// (red on the left, green on the right), then how far apart they are; two identical values share one card. `None` when the
    /// values are not such a pair (the panel shows the diff).
    pub(super) fn value_cards(key: CompareKey, view: &View, labels: (String, String), cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        use gpui::{Hsla, HighlightStyle, StyledText};
        let inline = view.inline.clone().filter(|_| view.note.is_none())?;
        let tint = |color: gpui::Rgba, opacity: f32| Hsla::from(color).opacity(opacity);
        let name = |letter: &'static str, color: gpui::Rgba, label: String, null: Option<&'static str>| {
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .child(
                    div()
                        .flex_shrink_0()
                        .size(px(16.0))
                        .rounded(px(4.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(tint(color, 0.16))
                        .text_color(color)
                        .text_size(px(10.0))
                        .font_weight(gpui::FontWeight::BOLD)
                        .child(letter),
                )
                .child(div().min_w_0().truncate().text_size(px(11.0)).text_color(theme::text_muted()).child(label))
                .when_some(null, |this, selector| {
                    this.child(
                        div()
                            .debug_selector(move || selector.into())
                            .flex_shrink_0()
                            .px(px(4.0))
                            .rounded(px(3.0))
                            .border_1()
                            .border_color(theme::border())
                            .text_size(px(10.0))
                            .text_color(theme::text_muted())
                            .child("NULL"),
                    )
                })
        };
        let card = |selector: &'static str, text: &str, changes: &[std::ops::Range<usize>], color: gpui::Rgba, null: bool| {
            let quiet = |text: Cow<'static, str>| div().italic().text_color(theme::text_faint()).child(text.into_owned()).into_any_element();
            let body = if null {
                quiet(Cow::Borrowed("NULL"))
            } else if text.is_empty() {
                quiet(t!("ddl.empty_value"))
            } else {
                let mark = HighlightStyle { background_color: Some(tint(color, 0.30)), ..Default::default() };
                StyledText::new(text.to_owned()).with_highlights(changes.iter().map(|range| (range.clone(), mark))).into_any_element()
            };
            div()
                .debug_selector(move || selector.into())
                .rounded(px(6.0))
                .border_1()
                .border_color(theme::border())
                .bg(theme::surface())
                .px(px(10.0))
                .py(px(8.0))
                .font_family("Menlo")
                .text_size(px(12.0))
                .line_height(px(18.0))
                .text_color(theme::text())
                .child(body)
        };
        let (left, right) = labels;
        let (null_left, null_right) = view.null;
        let null = |on: bool, selector: &'static str| on.then_some(selector);
        let identical = view.identical;
        let footer = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .when_some(view.delta.clone(), |this, delta| this.child(Self::delta_chip(key, delta, cx)))
            // A chip that says how far apart the two are already says they are the same ("Same time").
            .when(identical && view.delta.is_none(), |this| {
                this.child(
                    div()
                        .debug_selector(|| "compare-identical-note".into())
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .text_size(px(11.0))
                        .text_color(theme::text_muted())
                        .child(Icon::empty().path("icons/check.svg").size(px(12.0)).text_color(theme::success()))
                        .child(t!("ddl.values_identical_short").into_owned()),
                )
            })
            .when(view.whitespace_only, |this| {
                this.child(div().debug_selector(|| "compare-whitespace-note".into()).text_size(px(11.0)).text_color(theme::text_muted()).child(t!("ddl.only_whitespace_differs").into_owned()))
            });
        let side = |gap: bool| div().flex().flex_col().gap(px(4.0)).when(gap, |this| this.mt(px(6.0)));
        let content = if identical {
            div()
                .child(
                    side(false)
                        .child(name("A", theme::danger(), left, null(null_left, "compare-null-left")))
                        .child(name("B", theme::success(), right, null(null_right, "compare-null-right")))
                        .child(card("compare-card-same", &inline.left, &[], theme::success(), null_left)),
                )
        } else {
            div()
                .child(side(false).child(name("A", theme::danger(), left, null(null_left, "compare-null-left"))).child(card(
                    "compare-card-left",
                    &inline.left,
                    &inline.left_changes,
                    theme::danger(),
                    null_left,
                )))
                .child(side(true).child(name("B", theme::success(), right, null(null_right, "compare-null-right"))).child(card(
                    "compare-card-right",
                    &inline.right,
                    &inline.right_changes,
                    theme::success(),
                    null_right,
                )))
        };
        Some(
            div()
                .id(("compare-cards", key.id()))
                .debug_selector(|| "compare-cards".into())
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .p(px(12.0))
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(content)
                .child(footer)
                .into_any_element(),
        )
    }

    /// Redraws what shows the compare: the workspace tab, or the result tab whose panel it is in.
    fn notify_compare(&mut self, key: CompareKey, cx: &mut Context<Self>) {
        match key {
            CompareKey::Tab(_) => cx.notify(),
            CompareKey::Panel(tab_id) => self.notify_tab(tab_id, cx),
        }
    }

    /// The distance between the two values (`B is 3 h 12 m 5 s later` in the Value panel): a quiet chip after the title; a click copies the exact
    /// value (the duration as ISO 8601, the number as plain decimal), the tooltip has the exact span and both values.
    pub(super) fn delta_chip(key: CompareKey, delta: crate::value_delta::ValueDelta, cx: &mut Context<Self>) -> impl IntoElement {
        let (tooltip, copy) = (delta.tooltip, delta.copy);
        div()
            .id(("compare-delta", key.id()))
            .debug_selector(|| "compare-delta".into())
            .px(px(8.0))
            .py(px(1.0))
            .rounded(px(4.0))
            .bg(theme::accent_surface())
            .text_size(px(11.0))
            .text_color(theme::text())
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(|style| style.bg(theme::selected()))
            .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(tooltip.clone()).build(window, cx))
            .on_click(cx.listener(move |_, _, window, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy.clone()));
                window.push_notification(t!("delta.copied"), cx);
            }))
            .child(delta.text)
    }

    /// The switches of a values compare: Split / Unified, Format JSON, Sort keys, Ignore whitespace, Swap.
    pub(super) fn value_controls(key: CompareKey, view: &View, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.0))
            .child(Self::value_modes(key, view, cx))
            .child(Self::value_checks(key, view, cx))
            .child(Self::swap_button(key, false, cx))
    }

    /// Split and Unified, side by side.
    pub(super) fn value_modes(key: CompareKey, view: &View, cx: &mut Context<Self>) -> Div {
        let (options, tab_id) = (view.options, key.id());
        let segment = |id: &'static str, label: Cow<'static, str>, on: bool, split: bool| {
            div().debug_selector(move || id.into()).child(
                Button::new((id, tab_id)).compact().ghost().selected(on).label(label).on_click(cx.listener(move |this, _, _, cx| this.set_compare_split(key, split, cx))),
            )
        };
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .child(segment("compare-split", t!("ddl.split"), options.split, true))
            .child(segment("compare-unified", t!("ddl.unified"), !options.split, false))
    }

    /// Format JSON, Sort keys and Ignore whitespace.
    pub(super) fn value_checks(key: CompareKey, view: &View, cx: &mut Context<Self>) -> Div {
        let (options, tab_id) = (view.options, key.id());
        let check = |id: &'static str, label: Cow<'static, str>, checked: bool, enabled: bool, toggle: Toggle| {
            div().debug_selector(move || id.into()).child(
                Checkbox::new((id, tab_id))
                    .label(label.into_owned())
                    .checked(checked)
                    .disabled(!enabled)
                    .on_click(cx.listener(move |this, _: &bool, _, cx| this.toggle_compare_option(key, toggle, cx))),
            )
        };
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(px(12.0))
            .gap_y(px(4.0))
            .child(check("compare-format-json", t!("ddl.format_json"), options.format_json && view.json, view.json, Toggle::FormatJson))
            .child(check("compare-sort-keys", t!("ddl.sort_keys"), options.sort_keys && options.format_json && view.json, view.json && options.format_json, Toggle::SortKeys))
            .child(check("compare-ignore-whitespace", t!("ddl.ignore_whitespace"), options.ignore_whitespace, true, Toggle::IgnoreWhitespace))
    }

    /// Swap: labelled in the tab, an icon with a tooltip in the narrow panel.
    pub(super) fn swap_button(key: CompareKey, icon_only: bool, cx: &mut Context<Self>) -> Div {
        let button = Button::new(("compare-swap", key.id()))
            .icon(Icon::empty().path("icons/arrow-left-right.svg").size(px(14.0)))
            .with_size(Size::Small)
            .compact()
            .on_click(cx.listener(move |this, _, _, cx| this.swap_compare_sides(key, cx)));
        let button = if icon_only { button.ghost().tooltip(t!("ddl.swap")) } else { button.outline().label(t!("ddl.swap")) };
        div().debug_selector(|| "compare-swap".into()).child(button)
    }
}

/// The compare items of the cell menu, after the foreign-key ones: each one a separate click target for the tests.
pub(in crate::app) fn append_menu(
    menu: gpui_component::menu::PopupMenu,
    items: CompareMenu,
    root: gpui::WeakEntity<AppRoot>,
    tab_id: u64,
) -> gpui_component::menu::PopupMenu {
    use super::super::results::grid::cell_menu_icon;
    if items.is_empty() {
        return menu;
    }
    let item = |selector: &'static str, label: String, run: fn(&mut AppRoot, u64, &mut Context<AppRoot>)| {
        let root = root.clone();
        PopupMenuItem::element(move |_, _| {
            let label = label.clone();
            div().debug_selector(move || selector.into()).child(label)
        })
        .icon(cell_menu_icon("icons/git-compare.svg"))
        .on_click(move |_, _, app| {
            let _ = root.update(app, |this, cx| run(this, tab_id, cx));
        })
    };
    let mut menu = menu.separator();
    if items.two_cells {
        menu = menu.item(item("compare-values", t!("grid.compare_values").into_owned(), AppRoot::compare_grid_values));
    }
    if items.two_documents {
        menu = menu.item(item("compare-documents", t!("grid.compare_documents").into_owned(), AppRoot::compare_grid_documents));
    }
    if items.one_cell {
        menu = menu.item(item("compare-with-clipboard", t!("grid.compare_with_clipboard").into_owned(), |this, tab_id, cx| this.compare_grid_with_clipboard(tab_id, None, cx)));
        // On the marked cell the item clears the mark (and a compare with itself is not offered).
        if items.on_marked {
            menu = menu.item(item("clear-compare-mark", t!("grid.clear_compare_mark").into_owned(), AppRoot::clear_compare_mark));
        } else {
            menu = menu.item(item("mark-for-compare", t!("grid.mark_for_compare").into_owned(), AppRoot::mark_grid_value));
            if let Some(marked) = items.marked {
                menu = menu.item(item("compare-with-marked", t!("grid.compare_with_marked", name = marked).into_owned(), AppRoot::compare_grid_with_marked));
            }
        }
    }
    if items.original {
        menu = menu.item(item("compare-with-original", t!("grid.compare_with_original").into_owned(), AppRoot::compare_grid_with_original));
    }
    menu
}

#[cfg(test)]
mod tests {
    use super::*;

    fn side(text: &str) -> ValueSide {
        ValueSide::text("side".into(), Arc::from(text))
    }

    fn run(left: &ValueSide, right: &ValueSide, options: CompareOptions) -> ValueOutcome {
        compare_values(left, right, options).outcome
    }

    fn patch(outcome: ValueOutcome) -> String {
        match outcome {
            ValueOutcome::Patch { patch, .. } => patch,
            other => panic!("a patch was expected, not {other:?}"),
        }
    }

    #[test]
    fn equal_values_are_identical_and_a_change_is_a_patch_of_the_line() {
        let options = CompareOptions::default();
        assert_eq!(run(&side("same"), &side("same"), options), ValueOutcome::Identical);
        // A final newline or the line ending style is no change.
        assert_eq!(run(&side("a\nb"), &side("a\r\nb\n"), options), ValueOutcome::Identical);
        let changed = patch(run(&side("alpha"), &side("beta"), options));
        assert!(changed.starts_with("--- a/left.txt\n+++ b/right.txt\n@@"), "{changed}");
        assert!(changed.contains("\n-alpha\n") && changed.contains("\n+beta\n"), "{changed}");
        let files = gpui_component::diff::DiffFile::parse(&changed).expect("a patch the view reads");
        assert_eq!((files[0].additions(), files[0].deletions()), (1, 1));
    }

    #[test]
    fn a_whitespace_only_difference_is_told_and_can_be_ignored() {
        let (left, right) = (side("select  1,\n  2"), side("select 1,\n2"));
        let shown = run(&left, &right, CompareOptions::default());
        assert!(matches!(shown, ValueOutcome::Patch { whitespace_only: true, .. }), "{shown:?}");
        let ignored = run(&left, &right, CompareOptions { ignore_whitespace: true, ..CompareOptions::default() });
        assert_eq!(ignored, ValueOutcome::WhitespaceOnly);
        // A real difference stays one with whitespace ignored, and the patch is of the collapsed lines.
        let real = patch(run(&side("a  b\nc"), &side("a b\nd"), CompareOptions { ignore_whitespace: true, ..CompareOptions::default() }));
        assert!(real.contains("\n-c\n") && real.contains("\n+d\n") && !real.contains("a  b"), "{real}");
    }

    #[test]
    fn crlf_against_lf_is_identical_with_and_without_ignore_whitespace() {
        let (crlf, lf) = (side("a\r\nb\r\nc"), side("a\nb\nc\n"));
        for ignore_whitespace in [false, true] {
            let options = CompareOptions { ignore_whitespace, ..CompareOptions::default() };
            assert_eq!(run(&crlf, &lf, options), ValueOutcome::Identical, "ignore_whitespace {ignore_whitespace}");
            assert_eq!(run(&lf, &crlf, options), ValueOutcome::Identical, "ignore_whitespace {ignore_whitespace}");
        }
        // With a real change the patch has no carriage return, and the changed line only is in it.
        for ignore_whitespace in [false, true] {
            let options = CompareOptions { ignore_whitespace, ..CompareOptions::default() };
            let changed = patch(run(&side("a\r\nb\r\nc\r\n"), &side("a\nx\nc"), options));
            assert!(changed.contains("\n-b\n+x\n") && !changed.contains('\r'), "{changed}");
        }
    }

    #[test]
    fn json_is_formatted_and_its_keys_sorted_only_when_asked() {
        let (left, right) = (side(r#"{"b":1,"a":{"y":2,"x":[3,{"q":1,"p":2}]}}"#), side(r#"{ "a": {"x": [3, {"p": 2, "q": 1}], "y": 2}, "b": 1 }"#));
        let plain = compare_values(&left, &right, CompareOptions::default());
        assert!(plain.json);
        let shown = patch(plain.outcome);
        assert!(shown.contains("\n-  \"b\": 1,\n") || shown.contains("\n+  \"b\": 1,\n"), "the order of the keys differs: {shown}");
        let sorted = compare_values(&left, &right, CompareOptions { sort_keys: true, ..CompareOptions::default() });
        assert_eq!(sorted.outcome, ValueOutcome::Identical, "reordered keys are the same document once sorted");
        // Without Format JSON the text is compared as it is.
        let raw = patch(run(&left, &right, CompareOptions { format_json: false, ..CompareOptions::default() }));
        assert!(raw.contains("-{\"b\":1"), "{raw}");
        // A side that is not JSON switches the formatting off for both.
        let mixed = compare_values(&left, &side("not json"), CompareOptions::default());
        assert!(!mixed.json);
    }

    #[test]
    fn sorting_orders_the_members_at_every_depth_whatever_the_map_type() {
        let value: serde_json::Value = serde_json::from_str(r#"{"z":1,"a":{"d":[{"y":0,"x":1}],"c":2}}"#).unwrap();
        let text = serde_json::to_string(&sort_keys(value)).unwrap();
        assert_eq!(text, r#"{"a":{"c":2,"d":[{"x":1,"y":0}]},"z":1}"#);
        // A number that would print differently stays as written (as a string), one that does not stays a number.
        assert_eq!(json_sorted(r#"{"b":1.10,"a":12345}"#).unwrap().replace(['\n', ' '], ""), r#"{"a":12345,"b":"1.10"}"#);
    }

    #[test]
    fn a_side_above_the_cap_is_refused_with_both_sizes() {
        let big = ValueSide::oversized("big".into(), MAX_SIDE_BYTES + 1);
        assert_eq!(run(&big, &side("x"), CompareOptions::default()), ValueOutcome::TooLarge { left: MAX_SIDE_BYTES + 1, right: 1 });
        let long_text = ValueSide::text("t".into(), Arc::from("x".repeat(MAX_SIDE_BYTES + 1)));
        assert!(long_text.text.is_empty(), "the text of a refused side is not kept");
        assert_eq!(run(&side("x"), &long_text, CompareOptions::default()), ValueOutcome::TooLarge { left: 1, right: MAX_SIDE_BYTES + 1 });
        // Exactly at the cap is taken in.
        let at_cap = ValueSide::text("t".into(), Arc::from("x".repeat(MAX_SIDE_BYTES)));
        assert!(!matches!(run(&at_cap, &side("x"), CompareOptions::default()), ValueOutcome::TooLarge { .. }));
    }

    #[test]
    fn binary_values_compare_as_hex_and_big_ones_by_checksum_and_first_offset() {
        let blob = |bytes: &[u8]| ValueSide::bytes("b".into(), bytes);
        assert_eq!(run(&blob(&[1, 2, 3]), &blob(&[1, 2, 3]), CompareOptions::default()), ValueOutcome::Identical);
        let small = patch(run(&blob(&[0, 1, 2, 3]), &blob(&[0, 1, 9, 3]), CompareOptions::default()));
        assert!(small.contains("\n-00000000  00 01 02 03") && small.contains("\n+00000000  00 01 09 03"), "{small}");
        // Above 1 MiB: no dump, the first byte that differs and a SHA-256 of each.
        let mut left = vec![7u8; HEX_BYTES + 10];
        let mut right = left.clone();
        right[HEX_BYTES + 3] = 8;
        left.push(1);
        match run(&blob(&left), &blob(&right), CompareOptions::default()) {
            ValueOutcome::Summary { binary: true, left: l, right: r, first_difference } => {
                assert_eq!(first_difference, HEX_BYTES + 3);
                assert_eq!((l.as_ref().map(|d| d.len), r.as_ref().map(|d| d.len)), (Some(HEX_BYTES + 11), Some(HEX_BYTES + 10)));
                assert_eq!(l.unwrap().sha256.len(), 64);
            }
            other => panic!("{other:?}"),
        }
        // One that is a prefix of the other differs where the shorter ends.
        assert_eq!(first_difference(Some(&[1, 2]), Some(&[1, 2, 3])), 2);
        assert_eq!(first_difference(Some(&[1, 2]), Some(&[1, 9, 3])), 1);
    }

    #[test]
    fn a_long_single_line_gets_a_summary_not_a_word_diff() {
        let long = "a".repeat(LONG_LINE_BYTES + 1);
        let other = format!("{}b{}", "a".repeat(100), "a".repeat(LONG_LINE_BYTES - 100));
        match run(&side(&long), &side(&other), CompareOptions::default()) {
            ValueOutcome::Summary { binary: false, first_difference, .. } => assert_eq!(first_difference, 100),
            other => panic!("{other:?}"),
        }
        // The same size in lines is a normal diff.
        let lines = "a\n".repeat(LONG_LINE_BYTES);
        assert!(matches!(run(&side(&lines), &side("a\nb\n"), CompareOptions::default()), ValueOutcome::Patch { .. }));
    }

    #[test]
    fn null_compares_as_the_text_null_but_is_not_the_text() {
        let null = ValueSide::null("n".into());
        let changed = patch(run(&null, &side("x"), CompareOptions::default()));
        assert!(changed.contains("\n-NULL\n") && changed.contains("\n+x\n"), "{changed}");
        assert_eq!(run(&null, &null, CompareOptions::default()), ValueOutcome::Identical);
        assert_eq!(run(&null, &side("NULL"), CompareOptions::default()), ValueOutcome::NullVsText);
        // An empty string is not NULL.
        assert!(matches!(run(&null, &side(""), CompareOptions::default()), ValueOutcome::Patch { .. }));
        assert!(!compare_values(&null, &side("{}"), CompareOptions::default()).json);
    }

    #[test]
    fn an_empty_clipboard_is_its_own_outcome() {
        let result = compare_values(&side("x"), &ValueSide::missing("Clipboard".into()), CompareOptions::default());
        assert_eq!(result.outcome, ValueOutcome::ClipboardEmpty);
    }

    /// The marked text of each side, joined by `|`.
    fn marks(text: &str, ranges: &[std::ops::Range<usize>]) -> String {
        ranges.iter().map(|range| &text[range.clone()]).collect::<Vec<_>>().join("|")
    }

    #[test]
    fn two_short_lines_mark_the_changed_words_whole() {
        let inline = |l: &str, r: &str| compare_values(&side(l), &side(r), CompareOptions::default()).inline.expect("two short lines");
        // A time: the hour and the minutes, joined over the colon between them; the date is the same.
        let found = inline("2026-03-31 08:14:00", "2026-03-31 15:27:00");
        assert_eq!(marks(&found.left, &found.left_changes), "08:14");
        assert_eq!(marks(&found.right, &found.right_changes), "15:27");
        // A word is marked whole, not the letters that happen to differ; what is only on one side is marked there.
        let found = inline("status pending review", "status active review now");
        assert_eq!(marks(&found.left, &found.left_changes), "pending");
        assert_eq!(marks(&found.right, &found.right_changes), "active| now");
        // Little in common: each side as a whole.
        let found = inline("pending", "active");
        assert_eq!((marks(&found.left, &found.left_changes), marks(&found.right, &found.right_changes)), ("pending".to_owned(), "active".to_owned()));
        // The same: nothing marked, one text.
        let found = inline("customer-002", "customer-002");
        assert!(found.left_changes.is_empty() && found.right_changes.is_empty() && found.left == "customer-002");
        // Letters beyond ASCII stay whole characters.
        let found = inline("Hồ Chí Minh", "Hà Nội Minh");
        assert_eq!(marks(&found.right, &found.right_changes), "Hà Nội");
    }

    #[test]
    fn a_null_side_shows_no_text_and_the_other_is_marked_whole() {
        let found = compare_values(&ValueSide::null("n".into()), &side("pending"), CompareOptions::default()).inline.expect("short");
        assert_eq!((found.left.as_str(), found.left_changes.len()), ("", 0));
        assert_eq!(marks(&found.right, &found.right_changes), "pending");
    }

    #[test]
    fn several_lines_long_lines_and_formatted_json_have_no_cards() {
        let options = CompareOptions::default();
        assert!(compare_values(&side("a\nb"), &side("a\nc"), options).inline.is_none());
        assert!(compare_values(&side(&"x".repeat(INLINE_BYTES + 1)), &side("y"), options).inline.is_none());
        // Formatted, a JSON object is several lines.
        assert!(compare_values(&side(r#"{"a":1}"#), &side(r#"{"a":2}"#), options).inline.is_none());
        // Whitespace ignored: the collapsed texts are what is marked.
        let ignore = CompareOptions { ignore_whitespace: true, ..options };
        let found = compare_values(&side("a  b c"), &side("a b d"), ignore).inline.expect("short");
        assert_eq!((found.left.as_str(), marks(&found.right, &found.right_changes).as_str()), ("a b c", "d"));
    }
}
