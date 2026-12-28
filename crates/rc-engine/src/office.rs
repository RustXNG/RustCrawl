//! Native Office Open XML extraction (DOCX/XLSX/PPTX) via a built-in ZIP reader.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
const MAX_XML_DEPTH: usize = 1024;
const MAX_XLSX_CELLS: usize = 500_000;
const MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_TARGETS: usize = 1000;
use std::io::Read;

use flate2::read::DeflateDecoder;
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

const MAX_ENTRY_BYTES: usize = 32 * 1024 * 1024;
const MAX_TOTAL_BYTES: usize = 128 * 1024 * 1024;
const MAX_INPUT_BYTES: usize = 256 * 1024 * 1024;
/// Office packages stay far below this; larger counts indicate a hostile file.
const MAX_ZIP_ENTRIES: usize = 4096;
/// Excel's last column is XFD.
const MAX_XLSX_COLUMNS: usize = 16_384;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OfficeKind {
    #[default]
    Docx,
    Xlsx,
    Pptx,
}

#[derive(Debug, Default)]
pub struct OfficeOutput {
    pub kind: OfficeKind,
    pub title: String,
    pub author: String,
    pub markdown: String,
    pub text: String,
    pub tsv: Option<String>,
    pub sheets_or_slides: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum OfficeError {
    #[error("unsupported office format")]
    Unsupported,
    #[error("corrupted file: {0}")]
    Corrupted(String),
    #[error("input exceeds the size cap")]
    TooLarge,
}

/// Detects the Office flavor from content type, magic bytes, or member names.
pub fn detect_office_kind(
    bytes: &[u8],
    content_type: &str,
    path_or_url: &str,
) -> Option<OfficeKind> {
    let media = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let by_type = match media.as_str() {
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => {
            Some(OfficeKind::Docx)
        }
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => {
            Some(OfficeKind::Xlsx)
        }
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => {
            Some(OfficeKind::Pptx)
        }
        _ => None,
    };
    if let Some(kind) = by_type {
        return Some(kind);
    }
    if bytes.len() < 4 || &bytes[..4] != b"PK\x03\x04" {
        if path_or_url
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .rsplit_once('.')
            .is_some_and(|(_, ext)| {
                ext.eq_ignore_ascii_case("docx")
                    || ext.eq_ignore_ascii_case("xlsx")
                    || ext.eq_ignore_ascii_case("pptx")
            })
        {
            // Extension says Office but the payload is not a ZIP; still trust the
            // caller to have fetched what it claims.
            let ext = path_or_url
                .rsplit('.')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            return match ext.as_str() {
                "docx" => Some(OfficeKind::Docx),
                "xlsx" => Some(OfficeKind::Xlsx),
                "pptx" => Some(OfficeKind::Pptx),
                _ => None,
            };
        }
        return None;
    }
    let names = zip_entry_names(bytes).unwrap_or_default();
    if names.iter().any(|n| n == "word/document.xml") {
        Some(OfficeKind::Docx)
    } else if names.iter().any(|n| n == "xl/workbook.xml") {
        Some(OfficeKind::Xlsx)
    } else if names.iter().any(|n| n == "ppt/presentation.xml") {
        Some(OfficeKind::Pptx)
    } else {
        None
    }
}

/// Extracts text, GFM, and TSV from an Office Open XML package.
pub fn extract_office(bytes: &[u8], kind: OfficeKind) -> Result<OfficeOutput, OfficeError> {
    if bytes.len() > MAX_INPUT_BYTES {
        return Err(OfficeError::TooLarge);
    }
    let files = read_zip(bytes)?;
    let (title, author) = core_properties(&files);
    let mut out = match kind {
        OfficeKind::Docx => extract_docx(&files)?,
        OfficeKind::Xlsx => extract_xlsx(&files)?,
        OfficeKind::Pptx => extract_pptx(&files)?,
    };
    out.kind = kind;
    out.title = title;
    out.author = author;
    Ok(out)
}

// ---------------------------------------------------------------------------
// Built-in ZIP reader
// ---------------------------------------------------------------------------

struct ZipEntry {
    name: String,
    method: u16,
    compressed_size: usize,
    local_offset: usize,
}

fn le16(data: &[u8], pos: usize) -> Option<u16> {
    let b = data.get(pos..pos + 2)?;
    Some(u16::from_le_bytes([b[0], b[1]]))
}

fn le32(data: &[u8], pos: usize) -> Option<u32> {
    let b = data.get(pos..pos + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn safe_name(raw: &[u8]) -> Option<String> {
    // Zip-slip guard: only clean, relative member names are accepted.
    if raw.contains(&b'\\') || raw.first() == Some(&b'/') {
        return None;
    }
    let name = String::from_utf8_lossy(raw).into_owned();
    let segments: Vec<&str> = name.split('/').collect();
    if segments.contains(&"..") {
        return None;
    }
    Some(name)
}

fn central_directory(data: &[u8]) -> Result<Vec<ZipEntry>, OfficeError> {
    let scan = data.len().saturating_sub(65_557);
    let mut eocd = None;
    let mut i = data.len();
    while i > scan {
        i -= 1;
        if data.get(i..).is_some_and(|s| s.starts_with(b"PK\x05\x06")) {
            eocd = Some(i);
            break;
        }
    }
    let eocd = eocd.ok_or_else(|| OfficeError::Corrupted("ZIP end record not found".into()))?;
    let count = le16(data, eocd + 10).unwrap_or(0) as usize;
    if count > MAX_ZIP_ENTRIES {
        return Err(OfficeError::Corrupted("ZIP entry count exceeds cap".into()));
    }
    let cd_offset = le32(data, eocd + 16).unwrap_or(0) as usize;
    let cd_size = le32(data, eocd + 12).unwrap_or(0) as usize;
    if cd_offset
        .checked_add(cd_size)
        .is_none_or(|end| end > data.len())
    {
        return Err(OfficeError::Corrupted("ZIP directory out of range".into()));
    }
    let mut entries = Vec::with_capacity(count.min(64));
    let mut pos = cd_offset;
    for _ in 0..count {
        if !data
            .get(pos..)
            .is_some_and(|s| s.starts_with(b"PK\x01\x02"))
        {
            break;
        }
        let method = le16(data, pos + 10).unwrap_or(0);
        let csize = le32(data, pos + 20).unwrap_or(0) as usize;
        let usize_ = le32(data, pos + 24).unwrap_or(0) as usize;
        let name_len = le16(data, pos + 28).unwrap_or(0) as usize;
        let extra_len = le16(data, pos + 30).unwrap_or(0) as usize;
        let comment_len = le16(data, pos + 32).unwrap_or(0) as usize;
        let local_offset = le32(data, pos + 42).unwrap_or(0) as usize;
        // Header lengths are untrusted; every computed boundary is checked.
        let Some(record_end) = (pos + 46).checked_add(name_len) else {
            break;
        };
        let Some(name_bytes) = data.get(pos + 46..record_end) else {
            break;
        };
        if let Some(name) = safe_name(name_bytes)
            && usize_ <= MAX_ENTRY_BYTES
        {
            entries.push(ZipEntry {
                name,
                method,
                compressed_size: csize,
                local_offset,
            });
        }
        let Some(next) = record_end
            .checked_add(extra_len)
            .and_then(|p| p.checked_add(comment_len))
        else {
            break;
        };
        if next > data.len() {
            break;
        }
        pos = next;
    }
    Ok(entries)
}

/// Lists member names without decompressing any payloads.
fn zip_entry_names(data: &[u8]) -> Result<Vec<String>, OfficeError> {
    Ok(central_directory(data)?
        .into_iter()
        .map(|e| e.name)
        .collect())
}

fn read_zip(data: &[u8]) -> Result<HashMap<String, Vec<u8>>, OfficeError> {
    let entries = central_directory(data)?;
    let mut out = HashMap::with_capacity(entries.len());
    let mut total = 0usize;
    for entry in entries {
        let offset = entry.local_offset;
        if !data
            .get(offset..)
            .is_some_and(|s| s.starts_with(b"PK\x03\x04"))
        {
            continue;
        }
        let name_len = le16(data, offset + 26).unwrap_or(0) as usize;
        let extra_len = le16(data, offset + 28).unwrap_or(0) as usize;
        // Local header lengths are untrusted; compute the payload span in checked steps.
        let Some(data_start) = offset
            .checked_add(30)
            .and_then(|p| p.checked_add(name_len))
            .and_then(|p| p.checked_add(extra_len))
        else {
            continue;
        };
        let data_end = data_start
            .saturating_add(entry.compressed_size)
            .min(data.len());
        if data_start > data.len() || data_start > data_end {
            continue;
        }
        let raw = &data[data_start..data_end];
        let limit = MAX_ENTRY_BYTES.min(MAX_TOTAL_BYTES - total);
        let bytes = match entry.method {
            0 if raw.len() > limit => return Err(OfficeError::TooLarge),
            0 => raw.to_vec(),
            8 => {
                let mut decoder = DeflateDecoder::new(raw);
                let mut buf = Vec::with_capacity(raw.len().saturating_mul(2).min(limit + 1));
                let mut chunk = [0u8; 65_536];
                loop {
                    match decoder.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            if n > limit - buf.len() {
                                return Err(OfficeError::TooLarge);
                            }
                            buf.extend_from_slice(&chunk[..n]);
                        }
                        Err(_) => break,
                    }
                }
                if buf.is_empty() && !raw.is_empty() {
                    return Err(OfficeError::Corrupted(format!(
                        "deflate failed for {}",
                        entry.name
                    )));
                }
                buf
            }
            other => {
                return Err(OfficeError::Corrupted(format!(
                    "ZIP method {other} unsupported"
                )));
            }
        };
        total += bytes.len();
        if total > MAX_TOTAL_BYTES {
            return Err(OfficeError::TooLarge);
        }
        out.insert(entry.name, bytes);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// XML helpers
// ---------------------------------------------------------------------------

type Files = HashMap<String, Vec<u8>>;

fn xml_file<'a>(files: &'a Files, name: &str) -> Option<&'a [u8]> {
    files.get(name).map(Vec::as_slice)
}

struct XmlReader<'a> {
    inner: Reader<&'a [u8]>,
    depth: usize,
}
impl<'a> XmlReader<'a> {
    fn new(xml: &'a [u8]) -> Self {
        Self {
            inner: Reader::from_reader(xml),
            depth: 0,
        }
    }
    fn read_event(&mut self) -> quick_xml::Result<Event<'a>> {
        let event = self.inner.read_event()?;
        match event {
            Event::Start(_) if self.depth >= MAX_XML_DEPTH => return Ok(Event::Eof),
            Event::Start(_) => self.depth += 1,
            Event::End(_) => self.depth = self.depth.saturating_sub(1),
            _ => {}
        }
        Ok(event)
    }
}
fn local_name(e: &BytesStart) -> String {
    e.local_name().as_ref().to_string()
}

fn end_name(e: &quick_xml::events::BytesEnd) -> String {
    let qname = e.name();
    let name = qname.as_ref();
    name.rsplit(':').next().unwrap_or(name).to_string()
}

fn attr_by_local(e: &BytesStart, local: &str) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| a.key.local_name().as_ref() == local)
        .map(|a| a.value.clone().into_owned())
}

/// Reads a namespaced attribute such as `r:id`, preferring it over any
/// same-local-name attribute without the prefix.
fn attr_prefixed(e: &BytesStart, prefix: &str, local: &str) -> Option<String> {
    let qname = format!("{prefix}:{local}");
    e.attributes()
        .flatten()
        .find(|a| a.key.as_ref() == qname)
        .map(|a| a.value.clone().into_owned())
}

fn rel_id(e: &BytesStart) -> Option<String> {
    attr_prefixed(e, "r", "id").or_else(|| attr_by_local(e, "id"))
}

/// Appends decoded XML character data from Text, CData, or GeneralRef events.
fn push_xml_text(out: &mut String, event: &Event) {
    match event {
        Event::Text(e) => out.push_str(&e.xml10_content()),
        Event::CData(e) => out.push_str(&e.xml10_content()),
        Event::GeneralRef(e) => match &**e {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                if let Some(c) = e.resolve_char_ref().ok().flatten() {
                    out.push(c);
                }
            }
        },
        _ => {}
    }
}

fn file_or_corrupted<'a>(files: &'a Files, name: &str) -> Result<&'a [u8], OfficeError> {
    xml_file(files, name).ok_or_else(|| OfficeError::Corrupted(format!("missing {name}")))
}

/// Reads dc:title and dc:creator from docProps/core.xml.
fn core_properties(files: &Files) -> (String, String) {
    let Some(xml) = xml_file(files, "docProps/core.xml") else {
        return (String::new(), String::new());
    };
    let mut reader = XmlReader::new(xml);
    let mut current = String::new();
    let mut title = String::new();
    let mut author = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => current = local_name(&e),
            Ok(Event::Empty(_)) => current.clear(),
            Ok(Event::End(_)) => current.clear(),
            Ok(event @ (Event::Text(_) | Event::CData(_) | Event::GeneralRef(_))) => {
                match current.as_str() {
                    "title" => push_xml_text(&mut title, &event),
                    "creator" => push_xml_text(&mut author, &event),
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    (title.trim().to_string(), author.trim().to_string())
}

/// Resolves `..` segments against the base directory of a .rels file.
fn normalize_target(base_dir: &str, target: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in base_dir.split('/').chain(target.split('/')) {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

/// Maps relationship ids to package-internal targets under `base_dir`.
fn parse_rels(files: &Files, name: &str, base_dir: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Some(xml) = xml_file(files, name) else {
        return out;
    };
    let mut reader = XmlReader::new(xml);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if local_name(&e) != "Relationship" {
                    continue;
                }
                let Some(id) = attr_by_local(&e, "Id") else {
                    continue;
                };
                let Some(target) = attr_by_local(&e, "Target") else {
                    continue;
                };
                if let Some(stripped) = target.strip_prefix('/') {
                    out.insert(id, stripped.to_string());
                } else if target.starts_with("http://") || target.starts_with("https://") {
                    // External hyperlink targets are the final URL.
                    out.insert(id, target.clone());
                } else {
                    out.insert(id, normalize_target(base_dir, &target));
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    out
}

// ---------------------------------------------------------------------------
// DOCX
// ---------------------------------------------------------------------------

#[derive(Default)]
struct RunState {
    bold: bool,
    italic: bool,
    code: bool,
    text: String,
    link: Option<String>,
}

#[derive(Default)]
struct DocxState {
    markdown: String,
    text: String,
}

fn extract_docx(files: &Files) -> Result<OfficeOutput, OfficeError> {
    let xml = file_or_corrupted(files, "word/document.xml")?;
    let rels = parse_rels(files, "word/_rels/document.xml.rels", "word");
    let mut state = DocxState::default();
    parse_docx_body(xml, &rels, &mut state);

    for (name, marker) in [
        ("word/footnotes.xml", "Footnotes"),
        ("word/endnotes.xml", "Endnotes"),
    ] {
        let Some(notes_xml) = xml_file(files, name) else {
            continue;
        };
        let notes = parse_docx_notes(notes_xml, name.contains("footnotes"));
        let section = render_notes_section(marker, &notes);
        if !section.is_empty() {
            state.markdown.push_str("\n\n");
            state.markdown.push_str(&section);
            state.text.push_str("\n\n");
            state.text.push_str(&section);
        }
    }

    let md = state.markdown.trim().to_string();
    let text = state.text.trim().to_string();
    Ok(OfficeOutput {
        kind: OfficeKind::Docx,
        markdown: md,
        text,
        tsv: None,
        sheets_or_slides: 0,
        ..Default::default()
    })
}

fn render_notes_section(title: &str, notes: &[(String, String)]) -> String {
    let mut out = format!("## {title}\n\n");
    let mut any = false;
    for (marker, body) in notes {
        if body.trim().is_empty() {
            continue;
        }
        any = true;
        out.push_str(&format!("[^{marker}]: {body}\n"));
    }
    if any { out } else { String::new() }
}

/// Returns (marker, text) pairs; endnote markers get an `e` prefix so the
/// GFM footnote ids cannot collide with footnote ids.
fn parse_docx_notes(xml: &[u8], footnotes: bool) -> Vec<(String, String)> {
    let mut reader = XmlReader::new(xml);
    let mut notes = Vec::new();
    let mut in_note: Option<String> = None;
    let mut body = String::new();
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = local_name(&e);
                if name == "footnote" || name == "endnote" {
                    let id = attr_by_local(&e, "id").unwrap_or_default();
                    // Skip the separator/continuation entries (-1 and 0).
                    let numeric = id.parse::<i64>().unwrap_or(1);
                    if numeric > 0 {
                        in_note = Some(id);
                        body.clear();
                    }
                }
            }
            Ok(event @ (Event::Text(_) | Event::CData(_) | Event::GeneralRef(_))) => {
                if in_note.is_some() {
                    push_xml_text(&mut body, &event);
                }
            }
            Ok(Event::End(e)) => {
                let name = end_name(&e);
                if (name == "footnote" || name == "endnote") && in_note.is_some() {
                    let id = in_note.take().unwrap();
                    let marker = if footnotes { id } else { format!("e{id}") };
                    let text = body.split_whitespace().collect::<Vec<_>>().join(" ");
                    notes.push((marker, text));
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    notes
}

fn parse_docx_body(xml: &[u8], rels: &HashMap<String, String>, state: &mut DocxState) {
    let mut reader = XmlReader::new(xml);
    let mut in_t = 0usize;
    let mut in_tbl = 0usize;
    let mut in_tc = 0usize;
    let mut style = String::new();
    let mut in_list = false;
    let mut ilvl = 0usize;
    let mut run: Option<RunState> = None;
    let mut pending_link: Option<String> = None;
    let mut para_runs: Vec<RunState> = Vec::new();
    let mut table: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut cell_text = String::new();
    let mut cell_paras: Vec<String> = Vec::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = local_name(&e);
                match name.as_str() {
                    "p" if in_tbl == 0 => {
                        style.clear();
                        in_list = false;
                        ilvl = 0;
                        para_runs.clear();
                    }
                    "pStyle" => style = attr_by_local(&e, "val").unwrap_or_default(),
                    "numPr" => in_list = true,
                    "ilvl" => {
                        ilvl = attr_by_local(&e, "val")
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(0)
                            .min(16);
                    }
                    "r" => {
                        run = Some(RunState {
                            link: pending_link.clone(),
                            ..RunState::default()
                        });
                    }
                    "b" => {
                        if let Some(r) = run.as_mut() {
                            r.bold = val_true(&e);
                        }
                    }
                    "i" => {
                        if let Some(r) = run.as_mut() {
                            r.italic = val_true(&e);
                        }
                    }
                    "rStyle" => {
                        if let Some(r) = run.as_mut() {
                            let v = attr_by_local(&e, "val")
                                .unwrap_or_default()
                                .to_ascii_lowercase();
                            if v.contains("code") || v.contains("verbatim") {
                                r.code = true;
                            }
                        }
                    }
                    "rFonts" => {
                        if let Some(r) = run.as_mut() {
                            let font = attr_by_local(&e, "ascii")
                                .or_else(|| attr_by_local(&e, "hAnsi"))
                                .unwrap_or_default()
                                .to_ascii_lowercase();
                            if font.contains("courier")
                                || font.contains("consolas")
                                || font.contains("mono")
                            {
                                r.code = true;
                            }
                        }
                    }
                    "hyperlink" => {
                        pending_link = rel_id(&e).and_then(|id| rels.get(&id).cloned());
                    }
                    "tab" => {
                        if let Some(r) = run.as_mut() {
                            r.text.push('\t');
                        }
                    }
                    "br" => {
                        if let Some(r) = run.as_mut() {
                            r.text.push('\n');
                        }
                    }
                    "footnoteReference" => {
                        let id = attr_by_local(&e, "id").unwrap_or_default();
                        if let Some(r) = run.as_mut() {
                            r.text.push_str(&format!("[^{id}]"));
                        }
                    }
                    "endnoteReference" => {
                        let id = attr_by_local(&e, "id").unwrap_or_default();
                        if let Some(r) = run.as_mut() {
                            r.text.push_str(&format!("[^e{id}]"));
                        }
                    }
                    "tbl" => table.clear(),
                    "tr" => row.clear(),
                    "tc" => {
                        cell_text.clear();
                        cell_paras.clear();
                    }
                    _ => {}
                }
                in_t += usize::from(name == "t");
                in_tbl += usize::from(name == "tbl");
                in_tc += usize::from(name == "tc");
            }
            Ok(Event::Empty(e)) => {
                let name = local_name(&e);
                match name.as_str() {
                    "pStyle" => style = attr_by_local(&e, "val").unwrap_or_default(),
                    "numPr" => in_list = true,
                    "ilvl" => {
                        ilvl = attr_by_local(&e, "val")
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(0)
                            .min(16);
                    }
                    "b" => {
                        if let Some(r) = run.as_mut() {
                            r.bold = val_true(&e);
                        }
                    }
                    "i" => {
                        if let Some(r) = run.as_mut() {
                            r.italic = val_true(&e);
                        }
                    }
                    "rStyle" => {
                        if let Some(r) = run.as_mut() {
                            let v = attr_by_local(&e, "val")
                                .unwrap_or_default()
                                .to_ascii_lowercase();
                            if v.contains("code") || v.contains("verbatim") {
                                r.code = true;
                            }
                        }
                    }
                    "rFonts" => {
                        if let Some(r) = run.as_mut() {
                            let font = attr_by_local(&e, "ascii")
                                .or_else(|| attr_by_local(&e, "hAnsi"))
                                .unwrap_or_default()
                                .to_ascii_lowercase();
                            if font.contains("courier")
                                || font.contains("consolas")
                                || font.contains("mono")
                            {
                                r.code = true;
                            }
                        }
                    }
                    "tab" => {
                        if let Some(r) = run.as_mut() {
                            r.text.push('\t');
                        }
                    }
                    "br" => {
                        if let Some(r) = run.as_mut() {
                            r.text.push('\n');
                        }
                    }
                    "footnoteReference" => {
                        let id = attr_by_local(&e, "id").unwrap_or_default();
                        if let Some(r) = run.as_mut() {
                            r.text.push_str(&format!("[^{id}]"));
                        }
                    }
                    "endnoteReference" => {
                        let id = attr_by_local(&e, "id").unwrap_or_default();
                        if let Some(r) = run.as_mut() {
                            r.text.push_str(&format!("[^e{id}]"));
                        }
                    }
                    _ => {}
                }
            }
            Ok(event @ (Event::Text(_) | Event::CData(_) | Event::GeneralRef(_))) => {
                let in_cell = in_tc > 0;
                if in_cell {
                    if in_t > 0 {
                        push_xml_text(&mut cell_text, &event);
                    }
                } else if let Some(r) = run.as_mut() {
                    push_xml_text(&mut r.text, &event);
                }
            }
            Ok(Event::End(e)) => {
                let name = end_name(&e);
                match name.as_str() {
                    "r" => {
                        if let Some(r) = run.take() {
                            para_runs.push(r);
                        }
                    }
                    "hyperlink" => pending_link = None,
                    "p" => {
                        if in_tc > 0 {
                            cell_paras.push(cell_text.trim().to_string());
                            cell_text.clear();
                        } else if in_tbl == 0 {
                            let line = render_docx_paragraph(&para_runs, &style, in_list, ilvl);
                            if !line.trim().is_empty() {
                                state.markdown.push_str(&line);
                                state.markdown.push_str("\n\n");
                                state.text.push_str(line.trim_end());
                                state.text.push('\n');
                            }
                            para_runs.clear();
                        }
                    }
                    "tc" => {
                        let joined = cell_paras
                            .iter()
                            .map(|p| p.split_whitespace().collect::<Vec<_>>().join(" "))
                            .filter(|p| !p.is_empty())
                            .collect::<Vec<_>>()
                            .join(" ");
                        row.push(joined);
                    }
                    "tr" => {
                        if !row.is_empty() {
                            table.push(row.clone());
                        }
                        row.clear();
                    }
                    "tbl" => {
                        if table.len() >= 2 && table.iter().any(|r| r.len() >= 2) {
                            let (md, text) = render_gfm_table(&table);
                            state.markdown.push_str(&md);
                            state.markdown.push_str("\n\n");
                            state.text.push_str(&text);
                            state.text.push('\n');
                        } else if table.len() == 1 {
                            let line = table[0].join(" | ");
                            state.markdown.push_str(&line);
                            state.markdown.push_str("\n\n");
                            state.text.push_str(&line);
                            state.text.push('\n');
                        }
                        table.clear();
                    }
                    _ => {}
                }
                in_t -= usize::from(name == "t");
                in_tbl -= usize::from(name == "tbl");
                in_tc -= usize::from(name == "tc");
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
}

fn val_true(e: &BytesStart) -> bool {
    matches!(
        attr_by_local(e, "val").as_deref(),
        None | Some("" | "1" | "true" | "on")
    )
}

fn render_docx_paragraph(runs: &[RunState], style: &str, in_list: bool, ilvl: usize) -> String {
    let mut line = String::new();
    for r in runs {
        if r.text.is_empty() {
            continue;
        }
        let mut piece = r.text.replace(['\n', '\t'], " ");
        if r.code {
            piece = format!("`{}`", piece.trim());
        } else {
            if r.bold {
                piece = format!("**{}**", piece.trim());
            }
            if r.italic {
                piece = format!("*{}*", piece.trim());
            }
        }
        if let Some(url) = &r.link {
            piece = format!("[{}]({})", piece.trim(), url);
        }
        line.push_str(&piece);
    }
    let heading = if style.eq_ignore_ascii_case("Title") {
        Some(1)
    } else {
        style
            .to_ascii_lowercase()
            .strip_prefix("heading")
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|n| (1..=6).contains(n))
    };
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(level) = heading {
        format!("{} {trimmed}", "#".repeat(level))
    } else if in_list {
        format!("{}- {trimmed}", "    ".repeat(ilvl))
    } else {
        trimmed.to_string()
    }
}

fn render_gfm_table(rows: &[Vec<String>]) -> (String, String) {
    let cols = rows.iter().map(|r| r.len()).max().unwrap_or(0).max(1);
    let esc = |s: &str| s.replace('|', "\\|").replace(['\n', '\r'], " ");
    let mut md = String::new();
    let mut text = String::new();
    for (ri, row) in rows.iter().enumerate() {
        let mut padded: Vec<String> = row.clone();
        padded.resize(cols, String::new());
        md.push('|');
        text.push_str(&padded.join("\t"));
        for cell in &padded {
            md.push(' ');
            md.push_str(&esc(cell.trim()));
            md.push_str(" |");
        }
        md.push('\n');
        if ri == 0 {
            md.push('|');
            for _ in 0..cols {
                md.push_str(" --- |");
            }
            md.push('\n');
        }
    }
    (md.trim_end().to_string(), text.trim_end().to_string())
}

// ---------------------------------------------------------------------------
// XLSX
// ---------------------------------------------------------------------------

/// Returns the zero-based column for an A1-style reference, or None when the
/// reference is malformed or beyond Excel's column range.
fn col_index(reference: &str) -> Option<usize> {
    let letters: String = reference
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    if letters.is_empty() || letters.len() > 3 {
        return None;
    }
    let index = letters.bytes().fold(0usize, |acc, b| {
        acc * 26 + (b.to_ascii_uppercase() - b'A' + 1) as usize
    }) - 1;
    (index < MAX_XLSX_COLUMNS).then_some(index)
}

fn extract_xlsx(files: &Files) -> Result<OfficeOutput, OfficeError> {
    let workbook = file_or_corrupted(files, "xl/workbook.xml")?;
    let rels = parse_rels(files, "xl/_rels/workbook.xml.rels", "xl");
    let shared = shared_strings(files);

    let mut seen = HashSet::new();
    let mut sheets = Vec::new();
    let mut reader = XmlReader::new(workbook);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if local_name(&e) == "sheet" {
                    let name = attr_by_local(&e, "name").unwrap_or_else(|| "Sheet".into());
                    let rid = rel_id(&e).unwrap_or_default();
                    if let Some(target) = rels.get(&rid)
                        && seen.insert(target)
                    {
                        sheets.push((name, target));
                        if sheets.len() >= MAX_TARGETS {
                            break;
                        }
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }

    let mut markdown = String::new();
    let mut text = String::new();
    let mut tsv = String::new();
    let mut cells_left = MAX_XLSX_CELLS;
    let mut count = 0usize;
    for (name, path) in &sheets {
        let Some(xml) = xml_file(files, path) else {
            continue;
        };
        count += 1;
        let rows = parse_sheet_rows(xml, &shared, &mut cells_left)?;
        if rows.is_empty() {
            continue;
        }
        let cols = rows
            .iter()
            .flatten()
            .map(|(col, _)| col + 1)
            .max()
            .unwrap_or(1);
        let pad = cols.saturating_mul(rows.len()) <= MAX_XLSX_CELLS;
        markdown.push_str(&format!("### {name}\n\n"));
        text.push_str(&format!("Sheet: {name}\n"));
        if !tsv.is_empty() {
            tsv.push('\n');
        }
        for (ri, row) in rows.iter().enumerate() {
            let width = if pad {
                cols
            } else {
                row.last().map_or(0, |(col, _)| col + 1)
            };
            let mut cells = row.iter().peekable();
            markdown.push('|');
            for col in 0..width {
                let value = if cells.peek().is_some_and(|(c, _)| *c == col) {
                    cells.next().map_or("", |(_, v)| v.as_ref())
                } else {
                    ""
                };
                if markdown.len() + text.len() + tsv.len() + value.len() * 3 + 6 > MAX_OUTPUT_BYTES
                {
                    return Err(OfficeError::TooLarge);
                }
                if col != 0 {
                    text.push('\t');
                    tsv.push('\t');
                }
                text.push_str(value);
                tsv.push_str(&value.replace(['\t', '\n', '\r'], " "));
                markdown.push(' ');
                markdown.push_str(&value.replace('|', "\\|").replace(['\n', '\r'], " "));
                markdown.push_str(" |");
            }
            markdown.push('\n');
            text.push('\n');
            tsv.push('\n');
            if ri == 0 {
                markdown.push('|');
                markdown.push_str(&" --- |".repeat(width));
                markdown.push('\n');
            }
            if markdown.len() + text.len() + tsv.len() > MAX_OUTPUT_BYTES {
                return Err(OfficeError::TooLarge);
            }
        }
        markdown.push('\n');
    }
    Ok(OfficeOutput {
        kind: OfficeKind::Xlsx,
        markdown: markdown.trim().to_string(),
        text: text.trim().to_string(),
        tsv: (!tsv.is_empty()).then_some(tsv),
        sheets_or_slides: count,
        ..Default::default()
    })
}

fn shared_strings(files: &Files) -> Vec<Arc<str>> {
    let Some(xml) = xml_file(files, "xl/sharedStrings.xml") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut reader = XmlReader::new(xml);
    let mut current = String::new();
    let mut in_si = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = local_name(&e);
                if name == "si" {
                    in_si = true;
                    current.clear();
                }
            }
            Ok(event @ (Event::Text(_) | Event::CData(_) | Event::GeneralRef(_))) => {
                if in_si {
                    push_xml_text(&mut current, &event);
                }
            }
            Ok(Event::End(e)) => {
                if end_name(&e) == "si" {
                    in_si = false;
                    out.push(Arc::from(current.trim()));
                    if out.len() >= MAX_XLSX_CELLS {
                        break;
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    out
}

type SparseRow = Vec<(usize, Arc<str>)>;
fn parse_sheet_rows(
    xml: &[u8],
    shared: &[Arc<str>],
    cells_left: &mut usize,
) -> Result<Vec<SparseRow>, OfficeError> {
    let mut reader = XmlReader::new(xml);
    let mut rows = Vec::new();
    let mut row = SparseRow::new();
    let mut cell_ref_col: Option<usize> = None;
    let mut cell_type = String::new();
    let mut cell_value = String::new();
    let mut in_cell = false;
    let mut in_value = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = local_name(&e);
                match name.as_str() {
                    "row" => row.clear(),
                    "c" => {
                        in_cell = true;
                        cell_value.clear();
                        cell_type = attr_by_local(&e, "t").unwrap_or_default();
                        cell_ref_col = match attr_by_local(&e, "r") {
                            Some(reference) => col_index(&reference),
                            None => (row.len() < MAX_XLSX_COLUMNS).then_some(row.len()),
                        };
                    }
                    "v" | "t" if in_cell => in_value = true,
                    _ => {}
                }
            }
            Ok(event @ (Event::Text(_) | Event::CData(_) | Event::GeneralRef(_))) => {
                if in_value {
                    push_xml_text(&mut cell_value, &event);
                }
            }
            Ok(Event::End(e)) => {
                let name = end_name(&e);
                match name.as_str() {
                    "v" | "t" => in_value = false,
                    "c" => {
                        in_cell = false;
                        // Cells with malformed references are rejected, not remapped.
                        let Some(col) = cell_ref_col else {
                            continue;
                        };
                        let value = cell_value.trim();
                        let value = match cell_type.as_str() {
                            "s" => shared
                                .get(value.parse::<usize>().unwrap_or(usize::MAX))
                                .cloned()
                                .unwrap_or_default(),
                            "b" => {
                                if value == "1" {
                                    "TRUE".into()
                                } else {
                                    "FALSE".into()
                                }
                            }
                            _ => Arc::from(value),
                        };
                        if !value.is_empty() {
                            *cells_left = cells_left.checked_sub(1).ok_or(OfficeError::TooLarge)?;
                            row.push((col, value));
                        }
                    }
                    "row" => {
                        if !row.is_empty() {
                            row.sort_by_key(|(col, _)| *col);
                            row.dedup_by_key(|(col, _)| *col);
                            rows.push(std::mem::take(&mut row));
                        }
                        row.clear();
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    Ok(rows)
}

// ---------------------------------------------------------------------------
// PPTX
// ---------------------------------------------------------------------------

fn extract_pptx(files: &Files) -> Result<OfficeOutput, OfficeError> {
    let presentation = file_or_corrupted(files, "ppt/presentation.xml")?;
    let pres_rels = parse_rels(files, "ppt/_rels/presentation.xml.rels", "ppt");

    let mut slide_order = Vec::new();
    let mut seen = HashSet::new();
    let mut seen_notes = HashSet::new();
    let mut reader = XmlReader::new(presentation);
    let mut in_sld_list = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = local_name(&e);
                if name == "sldIdLst" {
                    in_sld_list = true;
                }
            }
            Ok(Event::Empty(e)) => {
                if in_sld_list
                    && local_name(&e) == "sldId"
                    && let Some(rid) = rel_id(&e)
                    && let Some(target) = pres_rels.get(&rid)
                    && seen.insert(target)
                {
                    slide_order.push(target);
                    if slide_order.len() >= MAX_TARGETS {
                        break;
                    }
                }
            }
            Ok(Event::End(e)) => {
                if end_name(&e) == "sldIdLst" {
                    in_sld_list = false;
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }

    let mut markdown = String::new();
    let mut text = String::new();
    for (index, path) in slide_order.iter().enumerate() {
        let number = index + 1;
        let Some(slide_xml) = xml_file(files, path) else {
            continue;
        };
        let (title, body_md, body_text, table_md, table_text) = parse_slide(slide_xml);
        let heading = if title.trim().is_empty() {
            format!("## Slide {number}")
        } else {
            format!("## {}", title.trim())
        };
        markdown.push_str(&heading);
        markdown.push_str("\n\n");
        text.push_str(heading.trim_start_matches('#').trim());
        text.push('\n');
        if !body_md.trim().is_empty() {
            markdown.push_str(body_md.trim_end());
            markdown.push_str("\n\n");
            text.push_str(body_text.trim());
            text.push('\n');
        }
        if !table_md.is_empty() {
            markdown.push_str(&table_md);
            markdown.push_str("\n\n");
            text.push_str(&table_text);
            text.push('\n');
        }
        // Speaker notes from the slide's own relationships.
        let rels_name = slide_rels_path(path);
        let slide_dir = path.rsplit_once('/').map(|(d, _)| d).unwrap_or("ppt");
        let rels = parse_rels(files, &rels_name, slide_dir);
        for target in rels.values() {
            if seen_notes.len() >= MAX_TARGETS {
                break;
            }
            if !target.contains("notesSlide") || !seen_notes.insert(target.clone()) {
                continue;
            }
            if let Some(notes_xml) = xml_file(files, target) {
                let notes = collect_slide_text(notes_xml, "notes");
                if !notes.trim().is_empty() {
                    markdown.push_str(&format!("**Speaker notes:** {}\n\n", notes.trim()));
                    text.push_str(&format!("Notes: {}\n", notes.trim()));
                }
            }
        }
    }

    Ok(OfficeOutput {
        kind: OfficeKind::Pptx,
        markdown: markdown.trim().to_string(),
        text: text.trim().to_string(),
        tsv: None,
        sheets_or_slides: slide_order.len(),
        ..Default::default()
    })
}

fn slide_rels_path(slide_path: &str) -> String {
    let name = slide_path.rsplit('/').next().unwrap_or("slide1.xml");
    let dir = slide_path.trim_end_matches(name).trim_end_matches('/');
    format!("{dir}/_rels/{name}.rels")
}

/// Collects concatenated text of all `kind` txBody paragraphs on a slide.
fn collect_slide_text(xml: &[u8], kind: &str) -> String {
    let mut reader = XmlReader::new(xml);
    let mut out = String::new();
    let mut in_txbody = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = local_name(&e);
                match name.as_str() {
                    "txBody" => in_txbody = true,
                    "p" if in_txbody && !out.is_empty() => {
                        out.push(' ');
                    }
                    _ => {}
                }
            }
            Ok(event @ (Event::Text(_) | Event::CData(_) | Event::GeneralRef(_))) => {
                if in_txbody {
                    push_xml_text(&mut out, &event);
                }
            }
            Ok(Event::End(e)) => {
                if end_name(&e) == "txBody" {
                    in_txbody = false;
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    let _ = kind;
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Returns (title, body markdown, body text, table md, table text) for a slide.
fn parse_slide(xml: &[u8]) -> (String, String, String, String, String) {
    let mut reader = XmlReader::new(xml);
    let mut title = String::new();
    let mut bullets_md = String::new();
    let mut bullets_text = String::new();
    let mut table_rows: Vec<Vec<String>> = Vec::new();
    let mut in_tbl = 0usize;
    let mut in_tc = 0usize;
    let mut para_text = String::new();
    let mut para_level = 0usize;
    let mut is_title_shape = false;
    let mut cell_text = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = local_name(&e);
                match name.as_str() {
                    "sp" => is_title_shape = false,
                    "p" => {
                        para_text.clear();
                        para_level = 0;
                    }
                    "pPr" => {
                        para_level = attr_by_local(&e, "lvl")
                            .and_then(|v| v.parse().ok())
                            .unwrap_or(0)
                            .min(16);
                    }
                    "tr" if in_tbl > 0 => {
                        table_rows.push(Vec::new());
                    }
                    "tc" => cell_text.clear(),
                    _ => {}
                }
                in_tbl += usize::from(name == "tbl");
                in_tc += usize::from(name == "tc");
            }
            Ok(Event::Empty(e)) => {
                let name = local_name(&e);
                if name == "ph" {
                    let kind = attr_by_local(&e, "type").unwrap_or_default();
                    if kind == "title" || kind == "ctrTitle" {
                        is_title_shape = true;
                    }
                } else if name == "pPr" {
                    para_level = attr_by_local(&e, "lvl")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0)
                        .min(16);
                }
            }
            Ok(event @ (Event::Text(_) | Event::CData(_) | Event::GeneralRef(_))) => {
                if in_tc > 0 {
                    push_xml_text(&mut cell_text, &event);
                }
                push_xml_text(&mut para_text, &event);
            }
            Ok(Event::End(e)) => {
                let name = end_name(&e);
                match name.as_str() {
                    "p" => {
                        let trimmed = para_text.split_whitespace().collect::<Vec<_>>().join(" ");
                        if !trimmed.is_empty() {
                            let in_table = in_tbl > 0;
                            if is_title_shape && title.is_empty() {
                                title.push_str(&trimmed);
                            } else if !in_table {
                                bullets_md.push_str(&format!(
                                    "{}- {trimmed}\n",
                                    "    ".repeat(para_level)
                                ));
                                bullets_text
                                    .push_str(&format!("{}{trimmed}\n", "  ".repeat(para_level)));
                            }
                        }
                        para_text.clear();
                    }
                    "tc" => {
                        let trimmed = cell_text.split_whitespace().collect::<Vec<_>>().join(" ");
                        if let Some(last) = table_rows.last_mut() {
                            last.push(trimmed);
                        }
                        cell_text.clear();
                    }
                    _ => {}
                }
                in_tbl -= usize::from(name == "tbl");
                in_tc -= usize::from(name == "tc");
            }
            Ok(Event::Eof) => break,
            Err(_) => break,
            _ => {}
        }
    }
    if table_rows.iter().any(|r| r.is_empty()) {
        table_rows.retain(|r| !r.is_empty());
    }
    let (table_md, table_text) = if table_rows.len() >= 2 {
        render_gfm_table(&table_rows)
    } else {
        (String::new(), String::new())
    };
    (title, bullets_md, bullets_text, table_md, table_text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal ZIP writer supporting Store and Deflate for test fixtures.
    struct ZipBuilder {
        out: Vec<u8>,
        central: Vec<u8>,
        entries: Vec<(String, u16, usize, usize, usize)>,
    }

    impl ZipBuilder {
        fn new() -> Self {
            Self {
                out: Vec::new(),
                central: Vec::new(),
                entries: Vec::new(),
            }
        }

        fn add(&mut self, name: &str, data: &[u8], deflate: bool) {
            let local_offset = self.out.len();
            let (method, payload): (u16, Vec<u8>) = if deflate {
                let mut enc =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                std::io::Write::write_all(&mut enc, data).unwrap();
                (8, enc.finish().unwrap())
            } else {
                (0, data.to_vec())
            };
            let name_bytes = name.as_bytes();
            self.out.extend_from_slice(b"PK\x03\x04");
            self.out.extend_from_slice(&20u16.to_le_bytes());
            self.out.extend_from_slice(&0u16.to_le_bytes());
            self.out.extend_from_slice(&method.to_le_bytes());
            self.out.extend_from_slice(&0u16.to_le_bytes());
            self.out.extend_from_slice(&0u16.to_le_bytes());
            self.out.extend_from_slice(&0u32.to_le_bytes());
            self.out.extend_from_slice(&0u32.to_le_bytes());
            self.out
                .extend_from_slice(&(payload.len() as u32).to_le_bytes());
            self.out
                .extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            self.out.extend_from_slice(&0u16.to_le_bytes());
            self.out.extend_from_slice(name_bytes);
            self.out.extend_from_slice(&payload);
            self.entries.push((
                name.to_string(),
                method,
                local_offset,
                payload.len(),
                data.len(),
            ));
        }

        fn build(mut self) -> Vec<u8> {
            let cd_offset = self.out.len();
            for (name, method, local_offset, csize, usize_) in &self.entries {
                let name_bytes = name.as_bytes();
                self.central.extend_from_slice(b"PK\x01\x02");
                self.central.extend_from_slice(&20u16.to_le_bytes());
                self.central.extend_from_slice(&20u16.to_le_bytes());
                self.central.extend_from_slice(&0u16.to_le_bytes());
                self.central.extend_from_slice(&method.to_le_bytes());
                self.central.extend_from_slice(&0u16.to_le_bytes());
                self.central.extend_from_slice(&0u16.to_le_bytes());
                self.central.extend_from_slice(&0u32.to_le_bytes());
                self.central
                    .extend_from_slice(&(*csize as u32).to_le_bytes());
                self.central
                    .extend_from_slice(&(*usize_ as u32).to_le_bytes());
                self.central
                    .extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
                self.central.extend_from_slice(&0u16.to_le_bytes());
                self.central.extend_from_slice(&0u16.to_le_bytes());
                self.central.extend_from_slice(&0u16.to_le_bytes());
                self.central.extend_from_slice(&0u16.to_le_bytes());
                self.central.extend_from_slice(&0u32.to_le_bytes());
                self.central
                    .extend_from_slice(&(*local_offset as u32).to_le_bytes());
                self.central.extend_from_slice(name_bytes);
            }
            let cd_size = self.central.len();
            self.out.extend_from_slice(&self.central);
            let count = self.entries.len() as u16;
            self.out.extend_from_slice(b"PK\x05\x06");
            self.out.extend_from_slice(&0u16.to_le_bytes());
            self.out.extend_from_slice(&0u16.to_le_bytes());
            self.out.extend_from_slice(&count.to_le_bytes());
            self.out.extend_from_slice(&count.to_le_bytes());
            self.out.extend_from_slice(&(cd_size as u32).to_le_bytes());
            self.out
                .extend_from_slice(&(cd_offset as u32).to_le_bytes());
            self.out.extend_from_slice(&0u16.to_le_bytes());
            self.out
        }
    }

    fn core_xml(title: &str, author: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/">
<dc:title>{title}</dc:title><dc:creator>{author}</dc:creator>
</cp:coreProperties>"#
        )
    }

    #[test]
    fn zip_reader_handles_store_and_deflate() {
        let mut zip = ZipBuilder::new();
        zip.add("a.txt", b"stored hello", false);
        zip.add(
            "b.txt",
            b"deflated world with some repetition repetition repetition",
            true,
        );
        let bytes = zip.build();
        let files = read_zip(&bytes).unwrap();
        assert_eq!(files["a.txt"], b"stored hello");
        assert_eq!(
            files["b.txt"],
            b"deflated world with some repetition repetition repetition"
        );
    }

    #[test]
    fn zip_reader_rejects_non_zip() {
        assert!(read_zip(b"not a zip file").is_err());
    }

    #[test]
    fn detects_office_kinds() {
        let mut zip = ZipBuilder::new();
        zip.add("word/document.xml", b"<w:document/>", false);
        let docx = zip.build();
        assert_eq!(detect_office_kind(&docx, "", ""), Some(OfficeKind::Docx));
        assert_eq!(
            detect_office_kind(
                b"",
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
                ""
            ),
            Some(OfficeKind::Xlsx)
        );
        assert_eq!(
            detect_office_kind(b"", "", "https://x/report.pptx"),
            Some(OfficeKind::Pptx)
        );
        assert_eq!(
            detect_office_kind(b"<html>", "text/html", "https://x/y"),
            None
        );
    }

    #[test]
    fn extracts_docx_headings_lists_links_and_tables() {
        let document = r#"<?xml version="1.0"?>
<w:document xmlns:w="http://x" xmlns:r="http://r">
<w:body>
<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Doc Title</w:t></w:r></w:p>
<w:p><w:r><w:rPr><w:b/></w:rPr><w:t>Bold intro</w:t></w:r></w:p>
<w:p><w:pPr><w:numPr><w:ilvl w:val="1"/></w:numPr></w:pPr><w:r><w:t>Nested item</w:t></w:r></w:p>
<w:p><w:hyperlink r:id="link1"><w:r><w:t>Site</w:t></w:r></w:hyperlink></w:p>
<w:tbl><w:tr><w:tc><w:p><w:r><w:t>Name</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Qty</w:t></w:r></w:p></w:tc></w:tr>
<w:tr><w:tc><w:p><w:r><w:t>Widget</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>3</w:t></w:r></w:p></w:tc></w:tr></w:tbl>
<w:p><w:r><w:t>Body</w:t></w:r><w:r><w:footnoteReference w:id="1"/></w:r></w:p>
</w:body></w:document>"#;
        let rels = r#"<?xml version="1.0"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="link1" Type="http://x/hyperlink" Target="https://example.com"/>
</Relationships>"#;
        let footnotes = r#"<?xml version="1.0"?>
<w:footnotes xmlns:w="http://x">
<w:footnote w:id="-1" w:type="separator"><w:p><w:r><w:t>sep</w:t></w:r></w:p></w:footnote>
<w:footnote w:id="1"><w:p><w:r><w:t>First footnote text</w:t></w:r></w:p></w:footnote>
</w:footnotes>"#;
        let mut zip = ZipBuilder::new();
        zip.add(
            "docProps/core.xml",
            core_xml("Report", "Alice").as_bytes(),
            false,
        );
        zip.add("word/document.xml", document.as_bytes(), false);
        zip.add("word/_rels/document.xml.rels", rels.as_bytes(), false);
        zip.add("word/footnotes.xml", footnotes.as_bytes(), true);
        let out = extract_office(&zip.build(), OfficeKind::Docx).unwrap();
        assert_eq!(out.title, "Report");
        assert_eq!(out.author, "Alice");
        assert!(out.markdown.contains("# Doc Title"), "md: {}", out.markdown);
        assert!(
            out.markdown.contains("**Bold intro**"),
            "md: {}",
            out.markdown
        );
        assert!(
            out.markdown.contains("    - Nested item"),
            "md: {}",
            out.markdown
        );
        assert!(
            out.markdown.contains("[Site](https://example.com)"),
            "md: {}",
            out.markdown
        );
        assert!(
            out.markdown.contains("| Name | Qty |"),
            "md: {}",
            out.markdown
        );
        assert!(
            out.markdown.contains("| Widget | 3 |"),
            "md: {}",
            out.markdown
        );
        assert!(
            out.markdown.contains("[^1]: First footnote text"),
            "md: {}",
            out.markdown
        );
        assert!(
            out.text.contains("First footnote text"),
            "text: {}",
            out.text
        );
        assert!(out.tsv.is_none());
    }

    #[test]
    fn extracts_xlsx_sheets_shared_strings_and_tsv() {
        let workbook = r#"<?xml version="1.0"?>
<workbook xmlns="http://x" xmlns:r="http://r">
<sheets><sheet name="Data" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#;
        let rels = r#"<?xml version="1.0"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://x/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#;
        let shared = r#"<?xml version="1.0"?>
<sst xmlns="http://x" count="2" uniqueCount="2">
<si><t>Alpha</t></si>
<si><r><t>Beta</t></r><r><t>Gamma</t></r></si>
</sst>"#;
        let sheet = r#"<?xml version="1.0"?>
<worksheet xmlns="http://x">
<sheetData>
<row r="1"><c r="A1"><v>Label</v></c><c r="B1"><v>Score</v></c></row>
<row r="2"><c r="A2" t="s"><v>1</v></c><c r="B2" t="s"><v>0</v></c></row>
<row r="3"><c r="C3" t="b"><v>1</v></c></row>
<row r="4"><c r="A4" t="inlineStr"><is><t>Inline</t></is></c></row>
</sheetData>
</worksheet>"#;
        let mut zip = ZipBuilder::new();
        zip.add("xl/workbook.xml", workbook.as_bytes(), false);
        zip.add("xl/_rels/workbook.xml.rels", rels.as_bytes(), false);
        zip.add("xl/sharedStrings.xml", shared.as_bytes(), false);
        zip.add("xl/worksheets/sheet1.xml", sheet.as_bytes(), true);
        let out = extract_office(&zip.build(), OfficeKind::Xlsx).unwrap();
        assert_eq!(out.sheets_or_slides, 1);
        assert!(out.markdown.contains("### Data"), "md: {}", out.markdown);
        assert!(
            out.markdown.contains("| Label | Score |"),
            "md: {}",
            out.markdown
        );
        assert!(
            out.markdown.contains("| BetaGamma | Alpha |"),
            "md: {}",
            out.markdown
        );
        assert!(
            out.markdown.contains("| Inline |  |  |"),
            "md: {}",
            out.markdown
        );
        assert!(
            out.markdown.contains("|  |  | TRUE |"),
            "md: {}",
            out.markdown
        );
        let tsv = out.tsv.unwrap();
        assert!(tsv.contains("Label\tScore"), "tsv: {tsv}");
        assert!(tsv.contains("BetaGamma\tAlpha"), "tsv: {tsv}");
        assert!(tsv.contains("\t\tTRUE"), "tsv: {tsv}");
    }

    #[test]
    fn extracts_pptx_slides_tables_and_notes() {
        let presentation = r#"<?xml version="1.0"?>
<p:presentation xmlns:p="http://x" xmlns:r="http://r">
<p:sldIdLst><p:sldId id="256" r:id="rId1"/><p:sldId id="257" r:id="rId2"/></p:sldIdLst>
</p:presentation>"#;
        let pres_rels = r#"<?xml version="1.0"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://x/slide" Target="slides/slide1.xml"/>
<Relationship Id="rId2" Type="http://x/slide" Target="slides/slide2.xml"/>
</Relationships>"#;
        let slide1 = r#"<?xml version="1.0"?>
<p:sld xmlns:a="http://a" xmlns:p="http://x">
<p:sp><p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:p><a:r><a:t>Q3 Results</a:t></a:r></a:p></p:txBody></p:sp>
<p:sp><p:txBody><a:p><a:pPr lvl="0"/><a:r><a:t>Revenue up</a:t></a:r></a:p><a:p><a:pPr lvl="1"/><a:r><a:t>details follow</a:t></a:r></a:p></p:txBody></p:sp>
</p:sld>"#;
        let slide2 = r#"<?xml version="1.0"?>
<p:sld xmlns:a="http://a" xmlns:p="http://x">
<p:txBody><a:p><a:r><a:t>Bare slide</a:t></a:r></a:p></p:txBody>
<a:tbl><a:tr><a:tc><a:txBody><a:p><a:r><a:t>Col1</a:t></a:r></a:p></a:txBody></a:tc><a:tc><a:txBody><a:p><a:r><a:t>Col2</a:t></a:r></a:p></a:txBody></a:tc></a:tr>
<a:tr><a:tc><a:txBody><a:p><a:r><a:t>1</a:t></a:r></a:p></a:txBody></a:tc><a:tc><a:txBody><a:p><a:r><a:t>2</a:t></a:r></a:p></a:txBody></a:tc></a:tr></a:tbl>
</p:sld>"#;
        let slide1_rels = r#"<?xml version="1.0"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId9" Type="http://x/notesSlide" Target="../notesSlides/notesSlide1.xml"/>
</Relationships>"#;
        let notes = r#"<?xml version="1.0"?>
<p:notes xmlns:a="http://a" xmlns:p="http://x">
<p:txBody><a:p><a:r><a:t>Remember to mention growth.</a:t></a:r></a:p></p:txBody>
</p:notes>"#;
        let mut zip = ZipBuilder::new();
        zip.add("ppt/presentation.xml", presentation.as_bytes(), false);
        zip.add(
            "ppt/_rels/presentation.xml.rels",
            pres_rels.as_bytes(),
            false,
        );
        zip.add("ppt/slides/slide1.xml", slide1.as_bytes(), false);
        zip.add("ppt/slides/slide2.xml", slide2.as_bytes(), true);
        zip.add(
            "ppt/slides/_rels/slide1.xml.rels",
            slide1_rels.as_bytes(),
            false,
        );
        zip.add("ppt/notesSlides/notesSlide1.xml", notes.as_bytes(), false);
        let out = extract_office(&zip.build(), OfficeKind::Pptx).unwrap();
        assert_eq!(out.sheets_or_slides, 2);
        assert!(
            out.markdown.contains("## Q3 Results"),
            "md: {}",
            out.markdown
        );
        assert!(
            out.markdown.contains("- Revenue up"),
            "md: {}",
            out.markdown
        );
        assert!(
            out.markdown.contains("    - details follow"),
            "md: {}",
            out.markdown
        );
        assert!(
            out.markdown
                .contains("**Speaker notes:** Remember to mention growth."),
            "md: {}",
            out.markdown
        );
        assert!(out.markdown.contains("## Slide 2"), "md: {}", out.markdown);
        assert!(
            out.markdown.contains("| Col1 | Col2 |"),
            "md: {}",
            out.markdown
        );
        assert!(
            out.text.contains("Notes: Remember to mention growth."),
            "text: {}",
            out.text
        );
    }

    #[test]
    fn missing_document_is_corrupted() {
        let mut zip = ZipBuilder::new();
        zip.add("docProps/core.xml", b"<core/>", false);
        let err = extract_office(&zip.build(), OfficeKind::Docx).unwrap_err();
        assert!(matches!(err, OfficeError::Corrupted(ref m) if m.contains("word/document.xml")));
    }

    #[test]
    fn zip_reader_rejects_slip_and_absolute_paths() {
        let mut zip = ZipBuilder::new();
        zip.add("ok.txt", b"fine", false);
        zip.add("../escape.txt", b"evil", false);
        zip.add("a/../../escape.txt", b"evil", false);
        zip.add("/absolute.txt", b"evil", false);
        zip.add("back\\slash.txt", b"evil", false);
        let files = read_zip(&zip.build()).unwrap();
        assert!(files.contains_key("ok.txt"));
        for name in [
            "../escape.txt",
            "a/../../escape.txt",
            "/absolute.txt",
            "back\\slash.txt",
        ] {
            assert!(!files.contains_key(name), "{name} must be rejected");
        }
    }

    #[test]
    fn zip_reader_caps_entry_count() {
        let mut zip = ZipBuilder::new();
        zip.add("word/document.xml", b"<w:document/>", false);
        let mut bytes = zip.build();
        // Overwrite the EOCD entry-count fields with a value beyond the cap.
        let eocd = bytes
            .windows(4)
            .rposition(|w| w == b"PK\x05\x06")
            .expect("eocd");
        let huge = 5000u16.to_le_bytes();
        bytes[eocd + 10..eocd + 12].copy_from_slice(&huge);
        bytes[eocd + 12..eocd + 14].copy_from_slice(&huge);
        assert!(matches!(
            central_directory(&bytes),
            Err(OfficeError::Corrupted(ref m)) if m.contains("entry count")
        ));
    }

    #[test]
    fn xlsx_rejects_giant_column_refs() {
        let sheet = r#"<?xml version="1.0"?>
<worksheet xmlns="http://x">
<sheetData>
<row r="1"><c r="ZZZZZZ1"><v>hostile</v></c><c r="A1"><v>kept</v></c></row>
</sheetData>
</worksheet>"#;
        let rows = parse_sheet_rows(sheet.as_bytes(), &[], &mut 10).unwrap();
        assert_eq!(rows.len(), 1, "the good cell keeps its row: {rows:?}");
        // The hostile ZZZZZZ1 reference is rejected instead of remapping the
        // cell into column A or materializing a giant sparse row.
        assert_eq!(rows[0], vec![(0, Arc::from("kept"))]);
    }

    #[test]
    fn sparse_rows_share_strings_and_obey_budget() {
        let xml = r#"<row><c r="XFD1" t="s"><v>0</v></c></row>"#.repeat(1000);
        let shared = [Arc::<str>::from("a".repeat(1000))];
        let rows = parse_sheet_rows(xml.as_bytes(), &shared, &mut 1000).unwrap();
        assert_eq!(rows[0].len(), 1);
        assert_eq!(rows[0][0].0, 16383);
        assert!(Arc::ptr_eq(&rows[999][0].1, &shared[0]));
        assert!(parse_sheet_rows(xml.as_bytes(), &shared, &mut 999).is_err());
    }
    #[test]
    fn huge_indent_and_depth_are_bounded() {
        let mut state = DocxState::default();
        parse_docx_body(
            br#"<p><numPr/><ilvl val="18446744073709551615"/><r><t>word</t></r></p>"#,
            &HashMap::new(),
            &mut state,
        );
        assert!(state.markdown.contains("word") && state.markdown.len() < 100);
        let xml = format!("{}<p>hidden</p>", "<sp>".repeat(MAX_XML_DEPTH + 1));
        assert!(parse_slide(xml.as_bytes()).1.is_empty());
        assert!(
            parse_slide(br#"<p><pPr lvl="18446744073709551615"/>word</p>"#)
                .1
                .len()
                < 100
        );
    }
    #[test]
    fn duplicate_slide_targets_are_rendered_once() {
        let files = Files::from([
            (
                "ppt/presentation.xml".into(),
                br#"<sldIdLst><sldId r:id="a"/><sldId r:id="a"/></sldIdLst>"#.to_vec(),
            ),
            (
                "ppt/_rels/presentation.xml.rels".into(),
                br#"<Relationship Id="a" Target="slide.xml"/>"#.to_vec(),
            ),
            ("ppt/slide.xml".into(), b"<p>body</p>".to_vec()),
        ]);
        let out = extract_pptx(&files).unwrap();
        assert_eq!(out.sheets_or_slides, 1);
        assert_eq!(out.text.matches("body").count(), 1);
    }
}
