//! What the GridFS tab knows without a window: the files of a bucket as the driver lists them, the request a page asks for, how a
//! file previews, and the small decisions of the selection and the downloads. No GPUI here, so all of it is tested directly.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// Files per page of the list.
pub(in crate::app) const PAGE_SIZE: u64 = 200;
/// The most bytes of a text file a preview reads.
pub(in crate::app) const TEXT_PREVIEW_BYTES: u64 = 2 * 1024 * 1024;
/// The largest image a preview reads (a bigger one is not shown: half an image does not decode).
pub(in crate::app) const IMAGE_PREVIEW_BYTES: u64 = 20 * 1024 * 1024;
/// Lines of a text preview that are drawn (the rest of the bounded prefix stays unread by the screen).
pub(in crate::app) const TEXT_PREVIEW_LINES: usize = 5_000;
/// Characters kept of one line of a text preview.
pub(in crate::app) const TEXT_PREVIEW_LINE_CHARS: usize = 400;
/// The MongoDB driver that has the GridFS operations.
pub(in crate::app) const DRIVER_VERSION: &str = "0.2.10";

/// One file of a bucket, as the driver lists it.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct GridFile {
    /// The file's `_id` as the driver sent it (canonical Extended JSON), to be sent back as it is.
    pub(in crate::app) id: Value,
    /// The id as a person reads it (an ObjectId as its hex).
    pub(in crate::app) id_text: String,
    pub(in crate::app) filename: String,
    pub(in crate::app) length: u64,
    pub(in crate::app) content_type: Option<String>,
    pub(in crate::app) upload_date_ms: Option<i64>,
    /// The file's metadata as compact JSON text.
    pub(in crate::app) metadata: Option<String>,
}

/// A page of a bucket's files.
#[derive(Debug, Clone, PartialEq, Default)]
pub(in crate::app) struct Listing {
    pub(in crate::app) files: Vec<GridFile>,
    /// How many files match the filter, when the server could say.
    pub(in crate::app) total: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(in crate::app) enum SortKey {
    #[default]
    Name,
    Size,
    Date,
}

impl SortKey {
    pub(in crate::app) const ALL: [Self; 3] = [Self::Name, Self::Size, Self::Date];

    pub(in crate::app) fn wire(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Size => "size",
            Self::Date => "date",
        }
    }
}

/// What a page of the list asks for.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(in crate::app) struct ListQuery {
    /// A substring of the filename (empty: every file).
    pub(in crate::app) name: String,
    pub(in crate::app) sort: SortKey,
    pub(in crate::app) descending: bool,
    /// The page, from 0.
    pub(in crate::app) page: u64,
}

impl ListQuery {
    /// The driver's `list` action.
    pub(in crate::app) fn request(&self) -> Value {
        serde_json::json!({
            "action": "list",
            "name": self.name,
            "sort": self.sort.wire(),
            "descending": self.descending,
            "offset": self.page * PAGE_SIZE,
            "limit": PAGE_SIZE,
        })
    }
}

/// The files of a `list` reply.
pub(in crate::app) fn parse_listing(reply: &Value) -> Result<Listing, String> {
    let files = reply["files"].as_array().ok_or("the driver did not answer a list of files")?;
    let files = files
        .iter()
        .map(|file| {
            Ok(GridFile {
                id: file.get("id").filter(|id| !id.is_null()).cloned().ok_or("a file came without its id")?,
                id_text: file["id_text"].as_str().unwrap_or_default().to_owned(),
                filename: file["filename"].as_str().unwrap_or_default().to_owned(),
                length: file["length"].as_u64().unwrap_or(0),
                content_type: file["content_type"].as_str().map(str::to_owned),
                upload_date_ms: file["upload_date_ms"].as_i64(),
                metadata: file["metadata"].as_str().map(str::to_owned),
            })
        })
        .collect::<Result<Vec<_>, &str>>()
        .map_err(str::to_owned)?;
    Ok(Listing { files, total: reply["total"].as_u64() })
}

/// What the preview pane can show of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Preview {
    Image,
    Text,
    /// An image too big to read for a preview.
    TooLarge,
    /// Nothing to show: not an image and not text.
    None,
}

const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "svg"];
const TEXT_EXTENSIONS: &[&str] = &[
    "txt", "md", "markdown", "json", "jsonl", "ndjson", "csv", "tsv", "xml", "html", "htm", "log", "yml", "yaml", "toml", "ini", "cfg", "conf", "sql", "js", "ts", "css", "rs", "py", "rb", "go", "java", "c", "h", "sh", "env", "tex",
];

pub(in crate::app) fn extension(filename: &str) -> Option<String> {
    let (stem, extension) = filename.rsplit_once('.')?;
    (!stem.is_empty() && !extension.is_empty()).then(|| extension.to_ascii_lowercase())
}

/// How a file previews: by its content type, else by its extension.
pub(in crate::app) fn preview_of(filename: &str, content_type: Option<&str>, length: u64) -> Preview {
    let content_type = content_type.map(|text| text.to_ascii_lowercase());
    let extension = extension(filename);
    let image = content_type.as_deref().is_some_and(|text| matches!(text, "image/png" | "image/jpeg" | "image/jpg" | "image/gif" | "image/webp" | "image/svg+xml"))
        || extension.as_deref().is_some_and(|extension| IMAGE_EXTENSIONS.contains(&extension));
    if image {
        return if length > IMAGE_PREVIEW_BYTES { Preview::TooLarge } else { Preview::Image };
    }
    let text = content_type.as_deref().is_some_and(|text| text.starts_with("text/") || text.contains("json") || text.contains("xml") || text.contains("yaml") || text == "application/csv")
        || extension.as_deref().is_some_and(|extension| TEXT_EXTENSIONS.contains(&extension));
    if text {
        Preview::Text
    } else {
        Preview::None
    }
}

/// A content type for a file picked for upload, from its extension (`None`: not one of the common ones).
pub(in crate::app) fn guess_content_type(filename: &str) -> Option<&'static str> {
    Some(match extension(filename)?.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "txt" | "log" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" => "text/javascript",
        "json" => "application/json",
        "xml" => "application/xml",
        "yml" | "yaml" => "application/yaml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "mp3" => "audio/mpeg",
        "mp4" => "video/mp4",
        "wav" => "audio/wav",
        _ => return None,
    })
}

/// The lines of the first bytes of a text file, for the preview: lossy UTF-8, long lines cut, at most [`TEXT_PREVIEW_LINES`] of them.
pub(in crate::app) fn preview_lines(bytes: &[u8]) -> (Vec<String>, bool) {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = Vec::new();
    let mut cut = false;
    for line in text.lines() {
        if lines.len() == TEXT_PREVIEW_LINES {
            cut = true;
            break;
        }
        let line = line.trim_end_matches('\r').replace('\t', "    ");
        let mut chars = line.chars();
        let kept: String = chars.by_ref().take(TEXT_PREVIEW_LINE_CHARS).collect();
        if chars.next().is_some() {
            cut = true;
        }
        lines.push(kept);
    }
    (lines, cut)
}

/// A name that is safe to write in a folder: no path separators, never empty.
pub(in crate::app) fn safe_file_name(name: &str) -> String {
    let cleaned: String = name.chars().map(|ch| if matches!(ch, '/' | '\\' | '\0' | ':') || ch.is_control() { '_' } else { ch }).collect();
    let cleaned = cleaned.trim().trim_start_matches('.').to_owned();
    if cleaned.is_empty() {
        "file".to_owned()
    } else {
        cleaned
    }
}

/// `dir/name`, or `dir/name (2).ext` and on while `taken` says the path is in use: a folder download never overwrites.
pub(in crate::app) fn unique_destination(dir: &Path, name: &str, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let name = safe_file_name(name);
    let first = dir.join(&name);
    if !taken(&first) {
        return first;
    }
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem.to_owned(), format!(".{extension}")),
        _ => (name.clone(), String::new()),
    };
    (2u32..)
        .map(|n| dir.join(format!("{stem} ({n}){extension}")))
        .find(|candidate| !taken(candidate))
        .expect("an unbounded count finds a free name")
}

/// The selection after a click on `row`: a plain click selects it alone, a toggle click (⌘ or Ctrl) adds or removes it, a shift click
/// takes the rows from the anchor to it. Returns the new selection and anchor.
pub(in crate::app) fn click_selection(selected: &BTreeSet<usize>, anchor: Option<usize>, row: usize, toggle: bool, range: bool) -> (BTreeSet<usize>, Option<usize>) {
    if range {
        let from = anchor.unwrap_or(row);
        let (low, high) = (from.min(row), from.max(row));
        let mut next = if toggle { selected.clone() } else { BTreeSet::new() };
        next.extend(low..=high);
        return (next, Some(from));
    }
    if toggle {
        let mut next = selected.clone();
        if !next.remove(&row) {
            next.insert(row);
        }
        return (next, Some(row));
    }
    (BTreeSet::from([row]), Some(row))
}

/// "1–200 of 1,234" for the page at `offset` that shows `shown` files out of `total` (unknown: just the range).
pub(in crate::app) fn range_text(offset: u64, shown: usize, total: Option<u64>) -> String {
    let grouped = crate::app::data_import::view::grouped;
    match (shown, total) {
        (0, Some(total)) => format!("0 / {}", grouped(total)),
        (0, None) => "0".to_owned(),
        (shown, Some(total)) => format!("{}\u{2013}{} / {}", grouped(offset + 1), grouped(offset + shown as u64), grouped(total)),
        (shown, None) => format!("{}\u{2013}{}", grouped(offset + 1), grouped(offset + shown as u64)),
    }
}

/// Whether there is a page after the one at `offset` that shows `shown` files.
pub(in crate::app) fn has_next_page(offset: u64, shown: usize, total: Option<u64>) -> bool {
    match total {
        Some(total) => offset + (shown as u64) < total,
        None => shown as u64 == PAGE_SIZE,
    }
}

/// How long the page count is after a delete that took `removed` files from a page of `shown` at `page`: the page to read next (the
/// last one that still has files).
pub(in crate::app) fn page_after_removal(page: u64, shown: usize, removed: usize) -> u64 {
    if page > 0 && removed >= shown {
        page - 1
    } else {
        page
    }
}

/// The metadata of the transfer the strip shows: "name · 12.3 MB of 30.0 MB".
pub(in crate::app) fn bytes_of(done: u64, total: u64) -> String {
    let human = crate::app::data_import::view::human_bytes;
    format!("{} / {}", human(done), human(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, content_type: Option<&str>, length: u64) -> Preview {
        preview_of(name, content_type, length)
    }

    #[test]
    fn sizes_are_shown_in_binary_units_with_one_decimal() {
        let human = crate::app::data_import::view::human_bytes;
        assert_eq!(human(0), "0 B");
        assert_eq!(human(1023), "1023 B");
        assert_eq!(human(1536), "1.5 KB");
        assert_eq!(human(30 * 1024 * 1024), "30.0 MB");
        assert_eq!(human(5 * 1024 * 1024 * 1024), "5.0 GB");
        assert_eq!(bytes_of(12 * 1024 * 1024, 30 * 1024 * 1024), "12.0 MB / 30.0 MB");
    }

    #[test]
    fn a_list_request_asks_for_one_page_at_its_offset_with_its_filter_and_order() {
        let query = ListQuery { name: "a.b".into(), sort: SortKey::Date, descending: true, page: 3 };
        assert_eq!(query.request(), serde_json::json!({ "action": "list", "name": "a.b", "sort": "date", "descending": true, "offset": 600, "limit": 200 }));
        assert_eq!(ListQuery::default().request(), serde_json::json!({ "action": "list", "name": "", "sort": "name", "descending": false, "offset": 0, "limit": 200 }));
        assert_eq!(SortKey::ALL.map(SortKey::wire), ["name", "size", "date"]);
    }

    #[test]
    fn a_listing_is_read_from_the_driver_reply_and_a_reply_without_files_is_refused() {
        let reply = serde_json::json!({
            "files": [
                { "id": { "$oid": "64b64c8f9d3a4a0c1c2d3e4f" }, "id_text": "64b64c8f9d3a4a0c1c2d3e4f", "filename": "a.png", "length": 12, "content_type": "image/png", "upload_date_ms": 1_700_000_000_000_i64, "chunk_size": 261120, "metadata": "{\"k\":1}" },
                { "id": "x", "id_text": "x", "filename": null, "length": 0, "content_type": null, "upload_date_ms": null, "metadata": null },
            ],
            "total": 2, "total_exact": true,
        });
        let listing = parse_listing(&reply).unwrap();
        assert_eq!(listing.total, Some(2));
        assert_eq!(listing.files[0], GridFile { id: serde_json::json!({ "$oid": "64b64c8f9d3a4a0c1c2d3e4f" }), id_text: "64b64c8f9d3a4a0c1c2d3e4f".into(), filename: "a.png".into(), length: 12, content_type: Some("image/png".into()), upload_date_ms: Some(1_700_000_000_000), metadata: Some("{\"k\":1}".into()) });
        assert_eq!((listing.files[1].filename.as_str(), listing.files[1].content_type.clone(), listing.files[1].metadata.clone()), ("", None, None));
        assert!(parse_listing(&serde_json::json!({ "total": 1 })).is_err());
        assert!(parse_listing(&serde_json::json!({ "files": [{ "filename": "no id" }] })).is_err());
        assert_eq!(parse_listing(&serde_json::json!({ "files": [], "total": null })).unwrap(), Listing::default());
    }

    #[test]
    fn images_text_and_the_rest_are_told_apart_by_content_type_and_by_extension() {
        for name in ["a.png", "A.JPG", "a.jpeg", "a.gif", "a.webp", "a.svg"] {
            assert_eq!(file(name, None, 100), Preview::Image, "{name}");
        }
        assert_eq!(file("noext", Some("image/png"), 100), Preview::Image);
        for name in ["a.txt", "a.json", "a.csv", "a.xml", "a.md", "a.log", "a.yaml"] {
            assert_eq!(file(name, None, 100), Preview::Text, "{name}");
        }
        for content_type in ["text/plain", "text/csv", "application/json", "application/xml", "application/ld+json"] {
            assert_eq!(file("blob", Some(content_type), 100), Preview::Text, "{content_type}");
        }
        for name in ["a.zip", "a.pdf", "a.bin", "noext", ".hidden", "a."] {
            assert_eq!(file(name, None, 100), Preview::None, "{name}");
        }
        assert_eq!(file("a.bin", Some("application/octet-stream"), 100), Preview::None);
    }

    #[test]
    fn an_image_over_the_limit_is_not_read_and_a_large_text_is_read_in_part() {
        assert_eq!(file("a.png", None, IMAGE_PREVIEW_BYTES), Preview::Image);
        assert_eq!(file("a.png", None, IMAGE_PREVIEW_BYTES + 1), Preview::TooLarge);
        assert_eq!(file("a.log", None, 10 * TEXT_PREVIEW_BYTES), Preview::Text);
    }

    #[test]
    fn a_content_type_is_guessed_from_the_extension_of_a_picked_file() {
        assert_eq!(guess_content_type("photo.JPG"), Some("image/jpeg"));
        assert_eq!(guess_content_type("data.json"), Some("application/json"));
        assert_eq!(guess_content_type("report.pdf"), Some("application/pdf"));
        assert_eq!(guess_content_type("archive.tar.gz"), Some("application/gzip"));
        assert_eq!(guess_content_type("README"), None);
        assert_eq!(guess_content_type("weird.zzz"), None);
    }

    #[test]
    fn a_text_preview_is_lossy_cut_by_line_and_by_width() {
        let (lines, cut) = preview_lines(b"one\r\ntwo\tx\n\xff\xfebad\n");
        assert_eq!(lines, ["one", "two    x", "\u{fffd}\u{fffd}bad"]);
        assert!(!cut);
        let long = "x".repeat(TEXT_PREVIEW_LINE_CHARS + 50);
        let (lines, cut) = preview_lines(long.as_bytes());
        assert_eq!((lines[0].chars().count(), cut), (TEXT_PREVIEW_LINE_CHARS, true));
        let many = "l\n".repeat(TEXT_PREVIEW_LINES + 10);
        let (lines, cut) = preview_lines(many.as_bytes());
        assert_eq!((lines.len(), cut), (TEXT_PREVIEW_LINES, true));
        assert_eq!(preview_lines(b""), (Vec::new(), false));
    }

    #[test]
    fn a_file_name_from_the_bucket_cannot_leave_the_folder_it_is_saved_in() {
        assert_eq!(safe_file_name("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(safe_file_name("a/b\\c:d"), "a_b_c_d");
        assert_eq!(safe_file_name("..."), "file");
        assert_eq!(safe_file_name("  "), "file");
        assert_eq!(safe_file_name("\u{fc}n\u{ef}.txt"), "\u{fc}n\u{ef}.txt");
    }

    #[test]
    fn a_download_into_a_folder_never_takes_the_name_of_a_file_that_is_there() {
        let dir = Path::new("/d");
        let taken = |used: &'static [&'static str]| move |path: &Path| used.iter().any(|name| path == dir.join(name));
        assert_eq!(unique_destination(dir, "a.txt", taken(&[])), dir.join("a.txt"));
        assert_eq!(unique_destination(dir, "a.txt", taken(&["a.txt"])), dir.join("a (2).txt"));
        assert_eq!(unique_destination(dir, "a.txt", taken(&["a.txt", "a (2).txt"])), dir.join("a (3).txt"));
        assert_eq!(unique_destination(dir, "noext", taken(&["noext"])), dir.join("noext (2)"));
        assert_eq!(unique_destination(dir, "x/y.bin", taken(&[])), dir.join("x_y.bin"));
    }

    #[test]
    fn a_click_selects_one_a_toggle_click_adds_and_removes_and_a_shift_click_takes_a_range() {
        let none = BTreeSet::new();
        let (one, anchor) = click_selection(&none, None, 3, false, false);
        assert_eq!((one.iter().copied().collect::<Vec<_>>(), anchor), (vec![3], Some(3)));
        let (two, anchor) = click_selection(&one, anchor, 5, true, false);
        assert_eq!((two.iter().copied().collect::<Vec<_>>(), anchor), (vec![3, 5], Some(5)));
        let (less, _) = click_selection(&two, anchor, 3, true, false);
        assert_eq!(less.iter().copied().collect::<Vec<_>>(), vec![5]);
        let (range, anchor) = click_selection(&one, Some(3), 6, false, true);
        assert_eq!((range.iter().copied().collect::<Vec<_>>(), anchor), (vec![3, 4, 5, 6], Some(3)));
        let (upward, _) = click_selection(&one, Some(3), 1, false, true);
        assert_eq!(upward.iter().copied().collect::<Vec<_>>(), vec![1, 2, 3]);
        let (both, _) = click_selection(&BTreeSet::from([0, 9]), Some(9), 7, true, true);
        assert_eq!(both.iter().copied().collect::<Vec<_>>(), vec![0, 7, 8, 9]);
        let (alone, anchor) = click_selection(&two, Some(5), 8, false, false);
        assert_eq!((alone.iter().copied().collect::<Vec<_>>(), anchor), (vec![8], Some(8)));
    }

    #[test]
    fn the_page_range_and_the_next_page_follow_the_total_and_without_one_the_page_being_full() {
        assert_eq!(range_text(0, 200, Some(1234)), "1\u{2013}200 / 1,234");
        assert_eq!(range_text(1200, 34, Some(1234)), "1,201\u{2013}1,234 / 1,234");
        assert_eq!(range_text(0, 0, Some(0)), "0 / 0");
        assert_eq!(range_text(200, 5, None), "201\u{2013}205");
        assert!(has_next_page(0, 200, Some(1234)));
        assert!(!has_next_page(1200, 34, Some(1234)));
        assert!(has_next_page(0, PAGE_SIZE as usize, None));
        assert!(!has_next_page(0, 10, None));
        assert_eq!((page_after_removal(2, 5, 5), page_after_removal(2, 5, 2), page_after_removal(0, 5, 5)), (1, 2, 0));
    }
}
