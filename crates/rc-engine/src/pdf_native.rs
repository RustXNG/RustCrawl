//! Native PDF extraction: xref/object parsing, stream filters, standard-handler
//! decryption, font/encoding resolution, and GFM layout reconstruction.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::rc::Rc;
use std::sync::Arc;

use flate2::read::ZlibDecoder;
use memchr::memmem;

const MAX_PAGE_TREE_NODES: usize = 16_384;
const MAX_FORM_INVOCATIONS: usize = 4096;
const MAX_FILTER_CHAIN: usize = 8;
const MAX_CMAP_ENTRIES: usize = 65_536;
const MAX_EXTRACTED_CHARS: usize = 16 * 1024 * 1024;
const MAX_DECODED_BYTES: usize = 64 * 1024 * 1024;
const MAX_INPUT_BYTES: usize = 64 * 1024 * 1024;
const MAX_STREAM_BYTES: usize = 16 * 1024 * 1024;
const MAX_OBJECTS: usize = 200_000;
const MAX_PAGES: usize = 5_000;
const MAX_XREF_CHAIN: usize = 64;
const MAX_FORM_DEPTH: usize = 16;
/// Bounds lexer recursion so hostile nesting cannot exhaust the stack.
const MAX_OBJ_DEPTH: usize = 64;
/// Caps the content-stream operand stack against unbalanced `[` floods.
const MAX_OPERANDS: usize = 65_536;
const SCANNED_TEXT_CHARS: usize = 16;

#[derive(Debug, thiserror::Error)]
pub enum PdfError {
    #[error("a non-empty password is required")]
    PasswordRequired,
    #[error("all pages are scanned or image-only")]
    ScannedOnly,
    #[error("corrupted PDF: {0}")]
    Corrupted(String),
    #[error("unsupported encoding: {0}")]
    UnsupportedEncoding(String),
    #[error("input exceeds the size cap")]
    TooLarge,
}

#[derive(Debug, Default)]
pub struct PdfOutput {
    pub title: String,
    pub author: String,
    pub markdown: String,
    pub text: String,
    pub pages: usize,
    pub scanned_pages: usize,
    pub tables: usize,
}

/// Checks content type, magic header, or URL extension for a PDF candidate.
pub fn is_pdf_bytes(bytes: &[u8], content_type: &str, url: &str) -> bool {
    let media = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if media == "application/pdf" || media == "application/x-pdf" {
        return true;
    }
    if bytes.len() >= 5 && &bytes[..5] == b"%PDF-" {
        return true;
    }
    let probe = &bytes[..bytes.len().min(1024)];
    if memmem::find(probe, b"%PDF-").is_some() {
        return true;
    }
    let path = url.split(['?', '#']).next().unwrap_or("");
    path.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("pdf"))
}

/// Extracts text and GFM layout from PDF bytes without external tools.
pub fn extract_pdf_native(bytes: &[u8]) -> Result<PdfOutput, PdfError> {
    if bytes.len() > MAX_INPUT_BYTES {
        return Err(PdfError::TooLarge);
    }
    if memmem::find(&bytes[..bytes.len().min(1024)], b"%PDF-").is_none() {
        return Err(PdfError::Corrupted("missing %PDF header".into()));
    }
    let mut doc = Document::parse(bytes)?;
    doc.init_crypt()?;

    let root = doc
        .trailer_value("Root")
        .and_then(|o| doc.resolve(&o))
        .ok_or_else(|| PdfError::Corrupted("missing document catalog".into()))?;
    let Some(root_dict) = root.dict() else {
        return Err(PdfError::Corrupted("catalog is not a dictionary".into()));
    };
    let pages_obj = doc
        .dict_ref(root_dict, "Pages")
        .ok_or_else(|| PdfError::Corrupted("catalog has no /Pages".into()))?;

    let mut pages = Vec::new();
    let empty: Dict = Vec::new();
    collect_pages(&mut doc, &pages_obj, &empty, &mut pages, 0);
    if pages.is_empty() {
        return Err(PdfError::Corrupted("document has no pages".into()));
    }

    let (title, author) = doc.metadata();
    let page_states: Vec<PageState> = pages.iter().map(|p| run_page(&mut doc, p)).collect();

    let mut sizes: Vec<f64> = page_states
        .iter()
        .flat_map(|s| s.spans.iter().map(|r| r.size))
        .collect();
    sizes.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let body = if sizes.is_empty() {
        0.0
    } else {
        sizes[sizes.len() / 2]
    };

    let mut md_parts: Vec<String> = Vec::new();
    let mut text_parts: Vec<String> = Vec::new();
    let mut tables = 0usize;
    let mut scanned_pages = 0usize;

    for state in &page_states {
        let chars: usize = state.spans.iter().map(|s| s.text.chars().count()).sum();
        if state.has_image && chars < SCANNED_TEXT_CHARS {
            scanned_pages += 1;
        }
        let layout = layout_page(&state.spans, body);
        tables += layout.tables;
        md_parts.push(layout.md);
        text_parts.push(layout.text);
    }

    if scanned_pages == page_states.len() {
        return Err(PdfError::ScannedOnly);
    }

    let mut markdown = String::new();
    if !title.is_empty() {
        markdown.push_str("# ");
        markdown.push_str(&title);
        markdown.push_str("\n\n");
    }
    for (i, part) in md_parts.iter().enumerate() {
        if part.trim().is_empty() {
            continue;
        }
        if !markdown.is_empty() && !markdown.ends_with("\n\n") {
            markdown.push_str("\n\n");
        }
        if i > 0 && !markdown.trim().is_empty() {
            markdown.push_str("---\n\n");
        }
        markdown.push_str(part);
    }
    if scanned_pages > 0 {
        markdown.push_str(&format!(
            "\n\n> Note: {scanned_pages} scanned/image-only page(s) omitted.\n"
        ));
    }

    let mut text = text_parts
        .iter()
        .filter(|p| !p.trim().is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n\n");

    text = text
        .lines()
        .map(|l| l.trim_end())
        .collect::<Vec<_>>()
        .join("\n");

    if text.len() > MAX_EXTRACTED_CHARS || markdown.len() > MAX_EXTRACTED_CHARS {
        return Err(PdfError::TooLarge);
    }
    Ok(PdfOutput {
        title,
        author,
        markdown,
        text: text.trim().to_string(),
        pages: pages.len(),
        scanned_pages,
        tables,
    })
}

// ---------------------------------------------------------------------------
// Object model and lexer
// ---------------------------------------------------------------------------

type Dict = Vec<(String, Obj)>;

#[derive(Debug, Clone)]
pub(crate) struct StreamObj {
    pub dict: Dict,
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone)]
pub(crate) enum Obj {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Str(Vec<u8>),
    Name(String),
    Array(Vec<Obj>),
    Dict(Dict),
    Stream(Box<StreamObj>),
    Ref(u32, u16),
}

impl Obj {
    fn dict(&self) -> Option<&Dict> {
        match self {
            Obj::Dict(d) => Some(d),
            Obj::Stream(s) => Some(&s.dict),
            _ => None,
        }
    }

    fn name(&self) -> Option<&str> {
        match self {
            Obj::Name(n) => Some(n),
            _ => None,
        }
    }

    fn int(&self) -> Option<i64> {
        match self {
            Obj::Int(i) => Some(*i),
            Obj::Real(r) if r.fract() == 0.0 => Some(*r as i64),
            _ => None,
        }
    }

    fn num(&self) -> Option<f64> {
        match self {
            Obj::Int(i) => Some(*i as f64),
            Obj::Real(r) => Some(*r),
            _ => None,
        }
    }

    fn bytes(&self) -> Option<&[u8]> {
        match self {
            Obj::Str(s) => Some(s),
            _ => None,
        }
    }
}

fn dict_get<'o>(d: &'o Dict, key: &str) -> Option<&'o Obj> {
    d.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

pub(crate) struct Lexer<'a> {
    buf: &'a [u8],
    pos: usize,
}

const WS: &[u8] = b"\x00\x09\x0a\x0c\x0d\x20";

impl<'a> Lexer<'a> {
    pub(crate) fn new(buf: &'a [u8], pos: usize) -> Self {
        Self { buf, pos }
    }

    fn peek(&self) -> Option<u8> {
        self.buf.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if WS.contains(&b) {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn skip_ws_comments(&mut self) {
        loop {
            self.skip_ws();
            if self.peek() == Some(b'%') {
                while let Some(b) = self.peek() {
                    self.pos += 1;
                    if b == b'\n' || b == b'\r' {
                        break;
                    }
                }
            } else {
                return;
            }
        }
    }

    fn keyword(&mut self) -> String {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'\'' || b == b'"' || b == b'*' {
                self.pos += 1;
            } else {
                break;
            }
        }
        String::from_utf8_lossy(&self.buf[start..self.pos]).into_owned()
    }

    fn parse_number(&mut self) -> Result<Obj, String> {
        self.skip_ws();
        let start = self.pos;
        if matches!(self.peek(), Some(b'-') | Some(b'+')) {
            self.pos += 1;
        }
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        let mut is_real = false;
        if self.peek() == Some(b'.') {
            is_real = true;
            self.pos += 1;
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        let text = std::str::from_utf8(&self.buf[start..self.pos])
            .map_err(|_| "invalid number encoding".to_string())?;
        if text.is_empty() || text == "-" || text == "+" || text == "." {
            return Err(format!("malformed number at byte {start}"));
        }
        if is_real {
            text.parse::<f64>()
                .map(Obj::Real)
                .map_err(|_| format!("malformed real number `{text}`"))
        } else {
            text.parse::<i64>()
                .map(Obj::Int)
                .map_err(|_| format!("malformed integer `{text}`"))
        }
    }

    fn parse_name(&mut self) -> Result<Obj, String> {
        let mut out = Vec::new();
        while let Some(b) = self.peek() {
            if WS.contains(&b) || matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'/' | b'%')
            {
                break;
            }
            self.pos += 1;
            if b == b'#' {
                let hi = self
                    .buf
                    .get(self.pos)
                    .and_then(|c| (*c as char).to_digit(16))
                    .map(|d| d as u8);
                self.pos += 1;
                let lo = self
                    .buf
                    .get(self.pos)
                    .and_then(|c| (*c as char).to_digit(16))
                    .map(|d| d as u8);
                self.pos += 1;
                match (hi, lo) {
                    (Some(h), Some(l)) => out.push((h << 4) | l),
                    _ => return Err(format!("bad # escape in name at byte {}", self.pos)),
                }
            } else {
                out.push(b);
            }
        }
        if out.is_empty() {
            return Err(format!("empty name at byte {}", self.pos));
        }
        Ok(Obj::Name(String::from_utf8_lossy(&out).into_owned()))
    }

    fn parse_literal_string(&mut self) -> Result<Obj, String> {
        self.pos += 1; // '('
        let mut out = Vec::new();
        let mut depth = 1usize;
        while let Some(b) = self.peek() {
            match b {
                b'(' => {
                    depth += 1;
                    out.push(b);
                    self.pos += 1;
                }
                b')' => {
                    depth -= 1;
                    self.pos += 1;
                    if depth == 0 {
                        return Ok(Obj::Str(out));
                    }
                    out.push(b);
                }
                b'\\' => {
                    self.pos += 1;
                    let Some(esc) = self.peek() else {
                        break;
                    };
                    match esc {
                        b'n' => {
                            out.push(b'\n');
                            self.pos += 1;
                        }
                        b'r' => {
                            out.push(b'\r');
                            self.pos += 1;
                        }
                        b't' => {
                            out.push(b'\t');
                            self.pos += 1;
                        }
                        b'b' => {
                            out.push(8);
                            self.pos += 1;
                        }
                        b'f' => {
                            out.push(12);
                            self.pos += 1;
                        }
                        b'\n' => {
                            self.pos += 1;
                        }
                        b'\r' => {
                            self.pos += 1;
                            if self.peek() == Some(b'\n') {
                                self.pos += 1;
                            }
                        }
                        b'0'..=b'7' => {
                            let mut val = 0u32;
                            for _ in 0..3 {
                                match self.peek() {
                                    Some(d @ b'0'..=b'7') => {
                                        val = (val << 3) | (d - b'0') as u32;
                                        self.pos += 1;
                                    }
                                    _ => break,
                                }
                            }
                            out.push((val & 0xFF) as u8);
                        }
                        other => {
                            out.push(other);
                            self.pos += 1;
                        }
                    }
                }
                _ => {
                    out.push(b);
                    self.pos += 1;
                }
            }
        }
        Err("unterminated literal string".into())
    }

    fn parse_hex_string(&mut self) -> Result<Obj, String> {
        self.pos += 1; // '<'
        let mut nibbles: Vec<u8> = Vec::new();
        while let Some(b) = self.peek() {
            match b {
                b'>' => {
                    self.pos += 1;
                    if nibbles.len() % 2 == 1 {
                        nibbles.push(0);
                    }
                    let mut out = Vec::with_capacity(nibbles.len() / 2);
                    for pair in nibbles.chunks(2) {
                        out.push((pair[0] << 4) | pair[1]);
                    }
                    return Ok(Obj::Str(out));
                }
                b if (b as char).is_ascii_hexdigit() => {
                    nibbles.push((b as char).to_digit(16).unwrap() as u8);
                    self.pos += 1;
                }
                b if WS.contains(&b) => {
                    self.pos += 1;
                }
                _ => return Err(format!("invalid hex string at byte {}", self.pos)),
            }
        }
        Err("unterminated hex string".into())
    }

    fn parse_dict(&mut self, depth: usize) -> Result<Dict, String> {
        // '<<' already peeked by caller
        self.pos += 2;
        let mut out: Dict = Vec::new();
        loop {
            self.skip_ws_comments();
            match self.peek() {
                Some(b'>') => {
                    if self.buf.get(self.pos + 1) == Some(&b'>') {
                        self.pos += 2;
                        return Ok(out);
                    }
                    return Err("unbalanced '>>' in dictionary".into());
                }
                Some(b'/') => {
                    self.pos += 1;
                    let key = match self.parse_name()? {
                        Obj::Name(n) => n,
                        _ => unreachable!(),
                    };
                    let value = self.parse_object(depth + 1)?;
                    out.push((key, value));
                }
                Some(_) => return Err("dictionary key expected".into()),
                None => return Err("unterminated dictionary".into()),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<Obj, String> {
        self.pos += 1; // '['
        let mut out = Vec::new();
        loop {
            self.skip_ws_comments();
            match self.peek() {
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Obj::Array(out));
                }
                Some(_) => {
                    out.push(self.parse_object(depth + 1)?);
                }
                None => return Err("unterminated array".into()),
            }
        }
    }

    pub(crate) fn parse_object(&mut self, depth: usize) -> Result<Obj, String> {
        if depth > MAX_OBJ_DEPTH {
            return Err("object nesting exceeds depth cap".into());
        }
        self.skip_ws_comments();
        let Some(b) = self.peek() else {
            return Err("unexpected end of data".into());
        };
        match b {
            b'[' => self.parse_array(depth),
            b'/' => {
                self.pos += 1;
                self.parse_name()
            }
            b'(' => self.parse_literal_string(),
            b'<' => {
                if self.buf.get(self.pos + 1) == Some(&b'<') {
                    Ok(Obj::Dict(self.parse_dict(depth)?))
                } else {
                    self.parse_hex_string()
                }
            }
            b't' => {
                self.keyword();
                Ok(Obj::Bool(true))
            }
            b'f' => {
                self.keyword();
                Ok(Obj::Bool(false))
            }
            b'n' => {
                self.keyword();
                Ok(Obj::Null)
            }
            b'0'..=b'9' | b'-' | b'+' | b'.' => {
                let number = self.parse_number()?;
                if let Obj::Int(num) = number {
                    let save = self.pos;
                    self.skip_ws();
                    if self.peek().is_some_and(|b| b.is_ascii_digit())
                        && let Ok(Obj::Int(generation)) = self.parse_number()
                    {
                        self.skip_ws();
                        if self.keyword() == "R" {
                            return Ok(Obj::Ref(
                                num.clamp(0, u32::MAX as i64) as u32,
                                generation.clamp(0, u16::MAX as i64) as u16,
                            ));
                        }
                    }
                    self.pos = save;
                }
                Ok(number)
            }
            _ => Err(format!("unexpected byte {b:#x} at offset {}", self.pos)),
        }
    }

    /// Reads "num generation obj" and its body, including a stream via length or scan.
    pub(crate) fn parse_indirect(&mut self) -> Result<(u32, u16, Obj), String> {
        self.skip_ws_comments();
        let num = match self.parse_number()? {
            Obj::Int(i) => i,
            _ => return Err("object header number expected".into()),
        };
        self.skip_ws();
        let generation = match self.parse_number()? {
            Obj::Int(i) => i,
            _ => return Err("object generation expected".into()),
        };
        self.skip_ws();
        let kw = self.keyword();
        if kw != "obj" {
            return Err(format!("'obj' keyword expected, found `{kw}`"));
        }
        let obj = self.parse_object(0)?;
        let num = num.clamp(0, u32::MAX as i64) as u32;
        let generation = generation.clamp(0, u16::MAX as i64) as u16;

        let Obj::Dict(dict) = obj else {
            return Ok((num, generation, obj));
        };
        self.skip_ws();
        if !self.buf[self.pos..].starts_with(b"stream") {
            return Ok((num, generation, Obj::Dict(dict)));
        }
        self.pos += 6;
        match self.peek() {
            Some(b'\r') => {
                self.pos += 1;
                if self.peek() == Some(b'\n') {
                    self.pos += 1;
                }
            }
            Some(b'\n') => {
                self.pos += 1;
            }
            _ => {}
        }
        let data_start = self.pos;
        let data_end = match dict_get(&dict, "Length").and_then(|o| o.int()) {
            Some(len) => {
                // /Length is untrusted; overflow or out-of-range falls back to scanning.
                let bounded = usize::try_from(len)
                    .ok()
                    .and_then(|len| data_start.checked_add(len))
                    .filter(|&end| end <= self.buf.len());
                match bounded {
                    Some(end) => {
                        let probe = &self.buf[end..];
                        if memmem::find(&probe[..probe.len().min(8)], b"endstream").is_some() {
                            end
                        } else {
                            scan_endstream(self.buf, data_start)
                        }
                    }
                    None => scan_endstream(self.buf, data_start),
                }
            }
            None => scan_endstream(self.buf, data_start),
        };
        Ok((
            num,
            generation,
            Obj::Stream(Box::new(StreamObj {
                dict,
                start: data_start,
                end: data_end,
            })),
        ))
    }
}

fn scan_endstream(buf: &[u8], from: usize) -> usize {
    let Some(rel) = memmem::find(&buf[from..], b"endstream") else {
        return buf.len();
    };
    let mut end = from + rel;
    while end > from && matches!(buf[end - 1], b'\r' | b'\n') {
        end -= 1;
    }
    end
}

// ---------------------------------------------------------------------------
// Cross-reference tables and streams
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum XrefEntry {
    Free,
    InUse { offset: u64, generation: u16 },
    ObjStm { stm: u32, index: u32 },
}

pub(crate) struct Document {
    decoded_streams: HashMap<(u32, u16), Arc<[u8]>>,
    decoded_bytes: usize,
    visited_pages: HashSet<(u32, u16)>,
    page_nodes: usize,
    active_forms: HashSet<(u32, u16)>,
    form_calls: usize,
    text_left: usize,
    data: Vec<u8>,
    xref: Vec<XrefEntry>,
    trailer: Dict,
    objects: HashMap<(u32, u16), Obj>,
    loading: HashSet<(u32, u16)>,
    crypt: Option<Crypt>,
    fonts: HashMap<(u32, u16), Rc<Font>>,
}

impl Document {
    fn parse(input: &[u8]) -> Result<Self, PdfError> {
        let data = input.to_vec();
        let tail_start = data.len().saturating_sub(4096);
        // Incremental updates append later startxref markers; the last wins.
        let rel = memmem::rfind(&data[tail_start..], b"startxref")
            .ok_or_else(|| PdfError::Corrupted("startxref not found".into()))?;
        let start = tail_start + rel;
        let mut lexer = Lexer::new(&data, start + b"startxref".len());
        lexer.skip_ws_comments();
        let offset = match lexer.parse_number() {
            Ok(Obj::Int(i)) if i >= 0 => i as u64,
            _ => return Err(PdfError::Corrupted("invalid startxref offset".into())),
        };

        let mut doc = Self {
            decoded_streams: HashMap::new(),
            decoded_bytes: 0,
            visited_pages: HashSet::new(),
            page_nodes: 0,
            active_forms: HashSet::new(),
            form_calls: 0,
            text_left: MAX_EXTRACTED_CHARS,
            data,
            xref: Vec::new(),
            trailer: Vec::new(),
            objects: HashMap::new(),
            loading: HashSet::new(),
            crypt: None,
            fonts: HashMap::new(),
        };
        let mut visited = HashSet::new();
        doc.load_xref(offset, &mut visited, 0)?;
        if doc.xref.len() > MAX_OBJECTS {
            return Err(PdfError::Corrupted("object count exceeds cap".into()));
        }
        Ok(doc)
    }

    fn load_xref(
        &mut self,
        offset: u64,
        visited: &mut HashSet<u64>,
        chain: usize,
    ) -> Result<(), PdfError> {
        if chain >= MAX_XREF_CHAIN || !visited.insert(offset) {
            return Ok(());
        }
        let offset = offset as usize;
        if offset >= self.data.len() {
            return Err(PdfError::Corrupted("xref offset out of range".into()));
        }
        let mut lexer = Lexer::new(&self.data, offset);
        lexer.skip_ws();
        let is_classic = self.data[offset..].starts_with(b"xref");

        let mut entries: Vec<(u32, XrefEntry)> = Vec::new();
        // Both branches assign before the first read; the initializer satisfies
        // definite-initialization analysis for the classic-table loop.
        #[allow(unused_assignments)]
        let mut trailer: Dict = Vec::new();
        let mut prev: Option<u64> = None;
        let mut xref_stm: Option<u64> = None;

        if is_classic {
            lexer.pos += 4;
            loop {
                lexer.skip_ws_comments();
                if self.data[lexer.pos..].starts_with(b"trailer") {
                    lexer.pos += 7;
                    trailer = match lexer.parse_object(0) {
                        Ok(Obj::Dict(d)) => d,
                        Ok(_) => return Err(PdfError::Corrupted("trailer is not a dict".into())),
                        Err(e) => return Err(PdfError::Corrupted(e)),
                    };
                    break;
                }
                let first = match lexer.parse_number() {
                    Ok(Obj::Int(i)) if i >= 0 => i as u32,
                    _ => return Err(PdfError::Corrupted("bad xref subsection header".into())),
                };
                lexer.skip_ws();
                let count = match lexer.parse_number() {
                    Ok(Obj::Int(i)) if i >= 0 => i as usize,
                    _ => return Err(PdfError::Corrupted("bad xref subsection count".into())),
                };
                if first as usize + count > MAX_OBJECTS {
                    return Err(PdfError::Corrupted("xref subsection exceeds cap".into()));
                }
                for i in 0..count {
                    lexer.skip_ws();
                    let entry_offset = lexer.parse_number();
                    lexer.skip_ws();
                    let entry_gen = lexer.parse_number();
                    lexer.skip_ws();
                    let kind = lexer.peek().unwrap_or(b'f');
                    lexer.pos += 1;
                    let (Ok(Obj::Int(o)), Ok(Obj::Int(g))) = (entry_offset, entry_gen) else {
                        return Err(PdfError::Corrupted("bad xref entry".into()));
                    };
                    let entry = if kind == b'n' {
                        XrefEntry::InUse {
                            offset: o.max(0) as u64,
                            generation: g.clamp(0, u16::MAX as i64) as u16,
                        }
                    } else {
                        XrefEntry::Free
                    };
                    // Subsection headers are untrusted; stop instead of wrapping.
                    let Some(num) = first.checked_add(i as u32) else {
                        break;
                    };
                    entries.push((num, entry));
                }
            }
        } else {
            let (_, _, obj) = lexer
                .parse_indirect()
                .map_err(|e| PdfError::Corrupted(format!("bad xref stream header: {e}")))?;
            let Obj::Stream(stream) = obj else {
                return Err(PdfError::Corrupted("xref pointer is not a stream".into()));
            };
            let raw = self
                .data
                .get(stream.start..stream.end)
                .ok_or(PdfError::TooLarge)?
                .to_vec();
            let filter = dict_get(&stream.dict, "Filter")
                .cloned()
                .unwrap_or(Obj::Null);
            let parms = dict_get(&stream.dict, "DecodeParms").cloned();
            let decoded = apply_filters(raw, &filter, parms.as_ref())?;
            trailer = stream.dict.clone();

            let size = dict_get(&trailer, "Size")
                .and_then(|o| o.int())
                .unwrap_or(0)
                .max(0) as u32;
            let widths: Vec<i64> = match dict_get(&trailer, "W") {
                Some(Obj::Array(arr)) => arr.iter().filter_map(|o| o.int()).collect(),
                _ => vec![1, 1, 1],
            };
            let index: Vec<u32> = match dict_get(&trailer, "Index") {
                Some(Obj::Array(arr)) => arr
                    .iter()
                    .filter_map(|o| o.int().map(|i| i.max(0) as u32))
                    .collect(),
                _ => vec![0, size],
            };
            if widths.len() != 3 || widths.iter().any(|&w| !(0..=8).contains(&w)) {
                return Err(PdfError::Corrupted("bad /W in xref stream".into()));
            }
            let entry_width: usize = widths.iter().map(|&w| w.max(0) as usize).sum();
            if entry_width == 0 {
                return Err(PdfError::Corrupted(
                    "xref stream /W has zero total width".into(),
                ));
            }
            let mut pos = 0usize;
            for pair in index.chunks(2) {
                let first = pair.first().copied().unwrap_or(0);
                let declared = pair.get(1).copied().unwrap_or(size.saturating_sub(first));
                // /Index counts are untrusted; entries are capped by the bytes
                // actually present and by the object cap.
                let remaining = decoded.len().saturating_sub(pos) / entry_width;
                let count = (declared as usize).min(remaining).min(MAX_OBJECTS);
                for i in 0..count {
                    let mut fields = [0u64; 3];
                    for (f, w) in widths.iter().enumerate() {
                        fields[f] = read_be(&decoded, &mut pos, (*w).max(0) as usize);
                    }
                    if pos > decoded.len() {
                        return Err(PdfError::Corrupted("xref stream truncated".into()));
                    }
                    let Some(num) = first.checked_add(i as u32) else {
                        break;
                    };
                    if num as usize >= MAX_OBJECTS {
                        break;
                    }
                    let kind = if widths[0] == 0 { 1 } else { fields[0] };
                    let entry = match kind {
                        1 => XrefEntry::InUse {
                            offset: fields[1],
                            generation: u16::try_from(fields[2]).unwrap_or(u16::MAX),
                        },
                        2 => XrefEntry::ObjStm {
                            stm: u32::try_from(fields[1]).unwrap_or(u32::MAX),
                            index: u32::try_from(fields[2]).unwrap_or(u32::MAX),
                        },
                        _ => XrefEntry::Free,
                    };
                    entries.push((num, entry));
                }
            }
        }

        for (num, entry) in entries {
            let num = num as usize;
            // Check before resize so a hostile object number cannot force a huge allocation.
            if num >= MAX_OBJECTS {
                continue;
            }
            if num >= self.xref.len() {
                self.xref.resize(num + 1, XrefEntry::Free);
            }
            if matches!(self.xref[num], XrefEntry::Free) {
                self.xref[num] = entry;
            }
        }
        for (k, v) in trailer {
            match k.as_str() {
                "Prev" => {
                    if let Some(i) = v.int() {
                        prev = Some(i.max(0) as u64);
                    }
                }
                "XRefStm" => {
                    if let Some(i) = v.int() {
                        xref_stm = Some(i.max(0) as u64);
                    }
                }
                _ => {
                    if !self.trailer.iter().any(|(tk, _)| *tk == k) {
                        self.trailer.push((k, v));
                    }
                }
            }
        }

        if let Some(stm) = xref_stm {
            self.load_xref(stm, visited, chain + 1)?;
        }
        if let Some(p) = prev {
            self.load_xref(p, visited, chain + 1)?;
        }
        Ok(())
    }

    fn trailer_value(&self, key: &str) -> Option<Obj> {
        dict_get(&self.trailer, key).cloned()
    }

    fn init_crypt(&mut self) -> Result<(), PdfError> {
        let Some(enc_ref) = self.trailer_value("Encrypt") else {
            return Ok(());
        };
        let enc = self
            .resolve(&enc_ref)
            .ok_or_else(|| PdfError::Corrupted("unresolved /Encrypt".into()))?;
        let Some(d) = enc.dict() else {
            return Err(PdfError::Corrupted("/Encrypt is not a dict".into()));
        };
        let id = self
            .trailer_value("ID")
            .and_then(|o| match o {
                Obj::Array(a) => a.first().cloned(),
                _ => None,
            })
            .and_then(|o| o.bytes().map(|b| b.to_vec()))
            .unwrap_or_default();
        self.crypt = Some(Crypt::standard(d, &id)?);
        Ok(())
    }

    fn metadata(&mut self) -> (String, String) {
        let Some(info_ref) = self.trailer_value("Info") else {
            return (String::new(), String::new());
        };
        let Some(info) = self.resolve(&info_ref) else {
            return (String::new(), String::new());
        };
        let Some(d) = info.dict() else {
            return (String::new(), String::new());
        };
        let title = dict_get(d, "Title")
            .and_then(|o| o.bytes())
            .map(decode_pdf_text_string)
            .unwrap_or_default();
        let author = dict_get(d, "Author")
            .and_then(|o| o.bytes())
            .map(decode_pdf_text_string)
            .unwrap_or_default();
        (title, author)
    }

    fn xref_entry(&self, num: u32) -> Option<XrefEntry> {
        self.xref.get(num as usize).copied()
    }

    fn parse_object_at(&mut self, offset: u64, num: u32, generation: u16) -> Option<Obj> {
        if offset as usize >= self.data.len() {
            return None;
        }
        let mut lexer = Lexer::new(&self.data, offset as usize);
        let (found_num, found_gen, obj) = lexer.parse_indirect().ok()?;
        let _ = (found_num, found_gen);
        if let Some(crypt) = self.crypt.as_ref() {
            let mut obj = obj;
            decrypt_strings(&mut obj, num, generation, crypt, 0);
            return Some(obj);
        }
        Some(obj)
    }

    fn load_from_objstm(&mut self, stm: u32, index: u32, num: u32, generation: u16) -> Option<Obj> {
        let stm_gen = match self.xref_entry(stm) {
            Some(XrefEntry::InUse { generation, .. }) => generation,
            _ => 0,
        };
        let data = self.get_stream_decoded(stm, stm_gen).ok()?;
        let first = {
            let obj = self.get(stm, stm_gen)?;
            let Obj::Stream(s) = &obj else {
                return None;
            };
            dict_get(&s.dict, "First")
                .and_then(|o| o.int())
                .unwrap_or(0)
                .max(0) as usize
        };
        let mut lexer = Lexer::new(&data, 0);
        let mut obj_offset = None;
        for _ in 0..=index {
            let Ok(Obj::Int(n)) = lexer.parse_number() else {
                return None;
            };
            let Ok(Obj::Int(off)) = lexer.parse_number() else {
                return None;
            };
            if n as u32 == num {
                // /First and the pair offset are untrusted; refuse overflow.
                obj_offset = first
                    .checked_add(off.max(0) as usize)
                    .filter(|&offset| offset < data.len());
            }
        }
        let offset = obj_offset?;
        if offset >= data.len() {
            return None;
        }
        let mut inner = Lexer::new(&data, offset);
        let mut obj = inner.parse_object(0).ok()?;
        if let Some(crypt) = self.crypt.as_ref() {
            decrypt_strings(&mut obj, num, generation, crypt, 0);
        }
        Some(obj)
    }

    fn get(&mut self, num: u32, generation: u16) -> Option<Obj> {
        let key = (num, generation);
        if let Some(obj) = self.objects.get(&key) {
            return Some(obj.clone());
        }
        if self.objects.len() > MAX_OBJECTS {
            return None;
        }
        if self.loading.contains(&key) {
            return Some(Obj::Null);
        }
        let entry = self.xref_entry(num)?;
        self.loading.insert(key);
        let parsed = match entry {
            XrefEntry::Free => Some(Obj::Null),
            XrefEntry::InUse { offset, .. } => self.parse_object_at(offset, num, generation),
            XrefEntry::ObjStm { stm, index } => self.load_from_objstm(stm, index, num, generation),
        };
        self.loading.remove(&key);
        let obj = parsed.unwrap_or(Obj::Null);
        self.objects.insert(key, obj.clone());
        Some(obj)
    }

    fn resolve(&mut self, obj: &Obj) -> Option<Obj> {
        match obj {
            Obj::Ref(n, g) => self.get(*n, *g),
            other => Some(other.clone()),
        }
    }

    fn dict_ref(&mut self, d: &Dict, key: &str) -> Option<Obj> {
        dict_get(d, key).cloned()
    }

    /// Returns decoded stream data, applying filters and object-key decryption.
    fn get_stream_decoded(&mut self, num: u32, generation: u16) -> Result<Arc<[u8]>, PdfError> {
        let key = (num, generation);
        if let Some(bytes) = self.decoded_streams.get(&key) {
            return Ok(Arc::clone(bytes));
        }
        if self.decoded_bytes >= MAX_DECODED_BYTES {
            return Err(PdfError::TooLarge);
        }
        let obj = self
            .get(num, generation)
            .ok_or_else(|| PdfError::Corrupted(format!("object {num} is not a stream")))?;
        let Obj::Stream(s) = &obj else {
            return Err(PdfError::Corrupted(format!("object {num} is not a stream")));
        };
        let mut data = self
            .data
            .get(s.start..s.end)
            .ok_or(PdfError::TooLarge)?
            .to_vec();
        if let Some(crypt) = &self.crypt {
            crypt.decrypt_stream(&mut data, num, generation);
        }
        let filter = dict_get(&s.dict, "Filter").cloned().unwrap_or(Obj::Null);
        let parms = dict_get(&s.dict, "DecodeParms").cloned();
        let bytes = apply_filters(data, &filter, parms.as_ref())?;
        if bytes.len() > MAX_DECODED_BYTES - self.decoded_bytes {
            self.decoded_bytes = MAX_DECODED_BYTES;
            return Err(PdfError::TooLarge);
        }
        self.decoded_bytes += bytes.len();
        let bytes: Arc<[u8]> = bytes.into();
        self.decoded_streams.insert(key, Arc::clone(&bytes));
        Ok(bytes)
    }

    fn load_font(&mut self, num: u32, generation: u16) -> Option<Rc<Font>> {
        if let Some(f) = self.fonts.get(&(num, generation)) {
            return Some(Rc::clone(f));
        }
        let obj = self.get(num, generation)?;
        let font = Font::from_dict(self, &obj, num, generation)?;
        let rc = Rc::new(font);
        self.fonts.insert((num, generation), Rc::clone(&rc));
        Some(rc)
    }
}

fn read_be(data: &[u8], pos: &mut usize, width: usize) -> u64 {
    let mut val = 0u64;
    for _ in 0..width {
        let Some(b) = data.get(*pos) else {
            return val;
        };
        val = (val << 8) | *b as u64;
        *pos += 1;
    }
    val
}

fn decrypt_strings(obj: &mut Obj, num: u32, generation: u16, crypt: &Crypt, depth: usize) {
    if depth > MAX_OBJ_DEPTH {
        return;
    }
    match obj {
        Obj::Str(s) => {
            let mut v = std::mem::take(s);
            crypt.decrypt_string(&mut v, num, generation);
            *s = v;
        }
        Obj::Array(items) => {
            for item in items {
                decrypt_strings(item, num, generation, crypt, depth + 1);
            }
        }
        Obj::Dict(d) => {
            for (_, v) in d.iter_mut() {
                decrypt_strings(v, num, generation, crypt, depth + 1);
            }
        }
        Obj::Stream(s) => {
            for (_, v) in s.dict.iter_mut() {
                decrypt_strings(v, num, generation, crypt, depth + 1);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Stream filters
// ---------------------------------------------------------------------------

fn apply_filters(
    mut data: Vec<u8>,
    filter: &Obj,
    parms: Option<&Obj>,
) -> Result<Vec<u8>, PdfError> {
    if data.len() > MAX_STREAM_BYTES {
        return Err(PdfError::TooLarge);
    }
    let steps: Vec<(String, Option<Obj>)> = match filter {
        Obj::Array(arr) if arr.len() > MAX_FILTER_CHAIN => return Err(PdfError::TooLarge),
        Obj::Name(n) => vec![(n.clone(), parms.cloned())],
        Obj::Array(arr) => {
            let parms_list: Vec<Obj> = match parms {
                Some(Obj::Array(list)) => list.clone(),
                Some(other) => vec![other.clone(); arr.len()],
                None => vec![Obj::Null; arr.len()],
            };
            arr.iter()
                .zip(parms_list)
                .filter_map(|(f, p)| f.name().map(|n| (n.to_string(), Some(p))))
                .collect()
        }
        _ => return Ok(data),
    };
    for (name, parms) in steps {
        data = match name.as_str() {
            "FlateDecode" => {
                let inflated = inflate_zlib(&data)?;
                apply_predictor(inflated, parms.as_ref())?
            }
            "LZWDecode" => {
                let early = parms
                    .as_ref()
                    .and_then(|p| p.dict())
                    .and_then(|d| dict_get(d, "EarlyChange"))
                    .and_then(|o| o.int())
                    .unwrap_or(1);
                let decoded = lzw_decode(&data, early)?;
                apply_predictor(decoded, parms.as_ref())?
            }
            "ASCII85Decode" => ascii85_decode(&data)?,
            "ASCIIHexDecode" => ascii_hex_decode(&data)?,
            "RunLengthDecode" => run_length_decode(&data)?,
            other => {
                return Err(PdfError::UnsupportedEncoding(format!(
                    "stream filter {other}"
                )));
            }
        };
    }
    Ok(data)
}

fn inflate_zlib(data: &[u8]) -> Result<Vec<u8>, PdfError> {
    let mut out = Vec::new();
    if data.is_empty() {
        return Ok(out);
    }
    let mut decoder = ZlibDecoder::new(data);
    let mut chunk = [0u8; 65_536];
    loop {
        match decoder.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                out.extend_from_slice(&chunk[..n]);
                if out.len() > MAX_STREAM_BYTES {
                    out.truncate(MAX_STREAM_BYTES);
                    break;
                }
            }
            Err(_) => break,
        }
    }
    if out.is_empty() {
        return Err(PdfError::Corrupted("zlib stream produced no data".into()));
    }
    Ok(out)
}

fn apply_predictor(data: Vec<u8>, parms: Option<&Obj>) -> Result<Vec<u8>, PdfError> {
    let Some(p) = parms else {
        return Ok(data);
    };
    let Some(d) = p.dict() else {
        return Ok(data);
    };
    let predictor = dict_get(d, "Predictor").and_then(|o| o.int()).unwrap_or(1);
    if predictor < 2 {
        return Ok(data);
    }
    // Predictor parameters are untrusted; impossible values are rejected
    // instead of triggering overflow or huge allocations.
    let colors = dict_get(d, "Colors").and_then(|o| o.int()).unwrap_or(1);
    if !(1..=16).contains(&colors) {
        return Err(PdfError::Corrupted("predictor /Colors out of range".into()));
    }
    let bpc = dict_get(d, "BitsPerComponent")
        .and_then(|o| o.int())
        .unwrap_or(8);
    if ![1, 2, 4, 8, 16].contains(&bpc) {
        return Err(PdfError::Corrupted(
            "predictor /BitsPerComponent invalid".into(),
        ));
    }
    let columns = dict_get(d, "Columns").and_then(|o| o.int()).unwrap_or(1);
    if columns < 1 {
        return Err(PdfError::Corrupted(
            "predictor /Columns must be positive".into(),
        ));
    }
    let rowlen = columns
        .checked_mul(colors)
        .and_then(|v| v.checked_mul(bpc))
        .and_then(|v| v.checked_add(7))
        .map(|v| (v / 8) as usize)
        .ok_or_else(|| PdfError::Corrupted("predictor row size overflows".into()))?;
    if rowlen == 0 || rowlen > MAX_STREAM_BYTES {
        return Err(PdfError::Corrupted(
            "predictor row exceeds stream cap".into(),
        ));
    }
    if predictor == 2 {
        // A stream shorter than one row carries nothing to reconstruct.
        if data.len() < rowlen {
            return Ok(data);
        }
        tiff_predict(
            data,
            colors as usize,
            bpc as usize,
            columns as usize,
            rowlen,
        )
    } else if (10..=15).contains(&predictor) {
        if data.len() < rowlen + 1 {
            return Ok(data);
        }
        png_predict(data, colors as usize, bpc as usize, rowlen)
    } else {
        Ok(data)
    }
}

fn tiff_predict(
    data: Vec<u8>,
    colors: usize,
    bpc: usize,
    columns: usize,
    rowlen: usize,
) -> Result<Vec<u8>, PdfError> {
    let mut data = data;
    match bpc {
        8 => {
            for row in data.chunks_mut(rowlen) {
                for i in colors..row.len() {
                    row[i] = row[i].wrapping_add(row[i - colors]);
                }
            }
        }
        16 => {
            let step = colors * 2;
            for row in data.chunks_mut(rowlen) {
                let mut i = step;
                while i + 1 < row.len() {
                    let prev = u16::from_be_bytes([row[i - step], row[i - step + 1]]);
                    let cur = u16::from_be_bytes([row[i], row[i + 1]]);
                    let sum = prev.wrapping_add(cur);
                    row[i] = (sum >> 8) as u8;
                    row[i + 1] = sum as u8;
                    i += 2;
                }
            }
        }
        1 | 2 | 4 => {
            let mask = (1u16 << bpc) - 1;
            let per_row = columns.saturating_mul(colors);
            if per_row > MAX_STREAM_BYTES / 2 {
                return Err(PdfError::TooLarge);
            }
            for row in data.chunks_mut(rowlen) {
                let mut samples = Vec::with_capacity(per_row);
                for i in 0..per_row {
                    samples.push(read_bits(row, i, bpc));
                }
                for i in colors..samples.len() {
                    samples[i] = (samples[i] + samples[i - colors]) & mask;
                }
                for (i, &sample) in samples.iter().enumerate().take(per_row) {
                    write_bits(row, i, bpc, sample);
                }
            }
        }
        _ => {}
    }
    Ok(data)
}

fn read_bits(row: &[u8], index: usize, bpc: usize) -> u16 {
    let bit_pos = index * bpc;
    let byte = bit_pos / 8;
    let shift = 8 - bpc - (bit_pos % 8);
    if byte >= row.len() {
        return 0;
    }
    let mask = ((1u16 << bpc) - 1) as u8;
    ((row[byte] >> shift) & mask) as u16
}

fn write_bits(row: &mut [u8], index: usize, bpc: usize, value: u16) {
    let bit_pos = index * bpc;
    let byte = bit_pos / 8;
    let shift = 8 - bpc - (bit_pos % 8);
    if byte >= row.len() {
        return;
    }
    let mask = (((1u16 << bpc) - 1) as u8) << shift;
    row[byte] = (row[byte] & !mask) | (((value as u8) << shift) & mask);
}

fn png_predict(
    mut data: Vec<u8>,
    colors: usize,
    bpc: usize,
    rowlen: usize,
) -> Result<Vec<u8>, PdfError> {
    let bpp = (colors * bpc).div_ceil(8).max(1);
    let mut out = Vec::with_capacity(data.len());
    let mut prev_row = vec![0u8; rowlen];
    let mut pos = 0usize;
    while pos < data.len() {
        let ft = data[pos];
        pos += 1;
        if pos + rowlen > data.len() {
            break;
        }
        let row = &mut data[pos..pos + rowlen];
        pos += rowlen;
        match ft {
            1 => {
                for i in bpp..rowlen {
                    row[i] = row[i].wrapping_add(row[i - bpp]);
                }
            }
            2 => {
                for i in 0..rowlen {
                    row[i] = row[i].wrapping_add(prev_row[i]);
                }
            }
            3 => {
                for i in 0..rowlen {
                    let left = if i >= bpp { row[i - bpp] as u16 } else { 0 };
                    row[i] = row[i].wrapping_add(((left + prev_row[i] as u16) / 2) as u8);
                }
            }
            4 => {
                for i in 0..rowlen {
                    let a = if i >= bpp { row[i - bpp] as i16 } else { 0 };
                    let b = prev_row[i] as i16;
                    let c = if i >= bpp {
                        prev_row[i - bpp] as i16
                    } else {
                        0
                    };
                    let p = a + b - c;
                    let pa = (p - a).abs();
                    let pb = (p - b).abs();
                    let pc = (p - c).abs();
                    let pred = if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    };
                    row[i] = row[i].wrapping_add(pred as u8);
                }
            }
            _ => {}
        }
        prev_row.copy_from_slice(row);
        out.extend_from_slice(row);
    }
    Ok(out)
}

fn ascii85_decode(data: &[u8]) -> Result<Vec<u8>, PdfError> {
    let mut out = Vec::with_capacity((data.len() / 5 * 4).min(MAX_STREAM_BYTES));
    // Digits accumulate in u64: five maximal digits overflow u32 arithmetic.
    let mut group: [u64; 5] = [0; 5];
    let mut count = 0usize;
    let mut i = 0usize;
    if data.len() > 2 && &data[..2] == b"<~" {
        i = 2;
    }
    while i < data.len() {
        let b = data[i];
        i += 1;
        match b {
            b'~' => break,
            b'z' if count == 0 => {
                if out.len() + 4 > MAX_STREAM_BYTES {
                    return Err(PdfError::TooLarge);
                }
                out.extend_from_slice(&[0, 0, 0, 0]);
            }
            b'\n' | b'\r' | b'\t' | b' ' => continue,
            b'!'..=b'u' => {
                group[count] = (b - b'!') as u64;
                count += 1;
                if count == 5 {
                    let value = group[0] * 85u64.pow(4)
                        + group[1] * 85u64.pow(3)
                        + group[2] * 85 * 85
                        + group[3] * 85
                        + group[4];
                    if value > u32::MAX as u64 {
                        return Err(PdfError::Corrupted("invalid ASCII85 group".into()));
                    }
                    if out.len() + 4 > MAX_STREAM_BYTES {
                        return Err(PdfError::TooLarge);
                    }
                    out.extend_from_slice(&(value as u32).to_be_bytes());
                    count = 0;
                }
            }
            _ => return Err(PdfError::Corrupted("invalid ASCII85 character".into())),
        }
    }
    if count > 0 {
        if count == 1 {
            return Err(PdfError::Corrupted("truncated ASCII85 group".into()));
        }
        let mut value: u64 = 0;
        for g in group.iter().take(count) {
            value = value * 85 + g;
        }
        // Missing characters pad with 'u', the largest digit.
        for _ in count..5 {
            value = value * 85 + 84;
        }
        if value > u32::MAX as u64 {
            return Err(PdfError::Corrupted("invalid ASCII85 group".into()));
        }
        let bytes = (value as u32).to_be_bytes();
        if out.len() + (count - 1) > MAX_STREAM_BYTES {
            return Err(PdfError::TooLarge);
        }
        out.extend_from_slice(&bytes[..count - 1]);
    }
    Ok(out)
}

fn ascii_hex_decode(data: &[u8]) -> Result<Vec<u8>, PdfError> {
    let mut out = Vec::with_capacity((data.len() / 2).min(MAX_STREAM_BYTES));
    let mut hi: Option<u8> = None;
    for &b in data {
        match b {
            b'>' => break,
            b if (b as char).is_ascii_hexdigit() => {
                if out.len() >= MAX_STREAM_BYTES {
                    return Err(PdfError::TooLarge);
                }
                let nib = (b as char).to_digit(16).unwrap() as u8;
                match hi.take() {
                    Some(h) => out.push((h << 4) | nib),
                    None => hi = Some(nib),
                }
            }
            _ => {}
        }
    }
    if let Some(h) = hi {
        out.push(h << 4);
    }
    Ok(out)
}

fn run_length_decode(data: &[u8]) -> Result<Vec<u8>, PdfError> {
    let mut out = Vec::with_capacity(data.len().min(MAX_STREAM_BYTES));
    let mut i = 0usize;
    while i < data.len() {
        let len = data[i] as usize;
        i += 1;
        if len == 128 {
            break;
        }
        if len < 128 {
            let end = (i + len + 1).min(data.len());
            if out.len() + (end - i) > MAX_STREAM_BYTES {
                return Err(PdfError::TooLarge);
            }
            out.extend_from_slice(&data[i..end]);
            i = end;
        } else if i < data.len() {
            let repeat = 257 - len;
            if out.len() + repeat > MAX_STREAM_BYTES {
                return Err(PdfError::TooLarge);
            }
            out.resize(out.len() + repeat, data[i]);
            i += 1;
        }
    }
    Ok(out)
}

fn lzw_decode(data: &[u8], early_change: i64) -> Result<Vec<u8>, PdfError> {
    let mut dict: Vec<Vec<u8>> = (0..=255).map(|i| vec![i as u8]).collect();
    dict.push(Vec::new()); // 256: clear
    dict.push(Vec::new()); // 257: EOD
    let mut width = 9usize;
    let mut bitpos = 0usize;
    let mut prev: Option<u16> = None;
    let mut out = Vec::new();
    let early = if early_change < 0 {
        0
    } else {
        early_change as usize
    };

    loop {
        if bitpos + width > data.len() * 8 {
            break;
        }
        let mut code: u16 = 0;
        for i in 0..width {
            let bit = (data[(bitpos + i) / 8] >> (7 - ((bitpos + i) % 8))) & 1;
            code = (code << 1) | bit as u16;
        }
        bitpos += width;
        if code == 257 {
            break;
        }
        if code == 256 {
            dict.truncate(258);
            width = 9;
            prev = None;
            continue;
        }
        let entry: Vec<u8> = if (code as usize) < dict.len() {
            dict[code as usize].clone()
        } else if let Some(p) = prev.filter(|_| code as usize == dict.len()) {
            let mut e = dict[p as usize].clone();
            e.push(dict[p as usize][0]);
            e
        } else {
            return Err(PdfError::Corrupted("invalid LZW code".into()));
        };
        out.extend_from_slice(&entry);
        if let Some(p) = prev {
            let mut new_entry = dict[p as usize].clone();
            new_entry.push(entry[0]);
            if dict.len() < 4096 {
                dict.push(new_entry);
            }
        }
        prev = Some(code);
        if dict.len() + early >= (1 << width) && width < 12 {
            width += 1;
        }
        if out.len() > MAX_STREAM_BYTES {
            out.truncate(MAX_STREAM_BYTES);
            break;
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Built-in crypto: MD5, RC4, AES-128-CBC, and the Standard security handler
// ---------------------------------------------------------------------------

struct Md5 {
    a: u32,
    b: u32,
    c: u32,
    d: u32,
    buf: [u8; 64],
    buflen: usize,
    total: u64,
}

const MD5_K: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];
const MD5_S: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
    14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15,
    21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

impl Md5 {
    fn new() -> Self {
        Self {
            a: 0x67452301,
            b: 0xefcdab89,
            c: 0x98badcfe,
            d: 0x10325476,
            buf: [0; 64],
            buflen: 0,
            total: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total = self.total.wrapping_add(data.len() as u64);
        if self.buflen > 0 {
            let take = (64 - self.buflen).min(data.len());
            self.buf[self.buflen..self.buflen + take].copy_from_slice(&data[..take]);
            self.buflen += take;
            data = &data[take..];
            if self.buflen == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buflen = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[self.buflen..self.buflen + data.len()].copy_from_slice(data);
            self.buflen += data.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            *word = u32::from_le_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        let (mut a, mut b, mut c, mut d) = (self.a, self.b, self.c, self.d);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(MD5_K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(MD5_S[i]));
            a = temp;
        }
        self.a = self.a.wrapping_add(a);
        self.b = self.b.wrapping_add(b);
        self.c = self.c.wrapping_add(c);
        self.d = self.d.wrapping_add(d);
    }

    fn finalize(mut self) -> [u8; 16] {
        let bits = self.total.wrapping_mul(8);
        self.update(&[0x80]);
        while self.buflen != 56 {
            self.update(&[0]);
        }
        self.update(&bits.to_le_bytes());
        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&self.a.to_le_bytes());
        out[4..8].copy_from_slice(&self.b.to_le_bytes());
        out[8..12].copy_from_slice(&self.c.to_le_bytes());
        out[12..16].copy_from_slice(&self.d.to_le_bytes());
        out
    }
}

fn md5(parts: &[&[u8]]) -> [u8; 16] {
    let mut h = Md5::new();
    for part in parts {
        h.update(part);
    }
    h.finalize()
}

fn rc4(key: &[u8], data: &mut [u8]) {
    let mut s: Vec<u8> = (0..=255u8).collect();
    let mut j: u8 = 0;
    for i in 0..256 {
        j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
        s.swap(i, j as usize);
    }
    let mut i: u8 = 0;
    j = 0;
    for byte in data.iter_mut() {
        i = i.wrapping_add(1);
        j = j.wrapping_add(s[i as usize]);
        s.swap(i as usize, j as usize);
        *byte ^= s[s[i as usize].wrapping_add(s[j as usize]) as usize];
    }
}

/// Computes the AES S-box in GF(2^8) to avoid a typo-prone 256-byte constant.
fn build_aes_sbox() -> [u8; 256] {
    let mut s = [0u8; 256];
    s[0] = 0x63;
    let mut p: u8 = 1;
    let mut q: u8 = 1;
    loop {
        let mut t = p << 1;
        if p & 0x80 != 0 {
            t ^= 0x1B;
        }
        p ^= t;
        let mut r = q;
        r ^= r << 1;
        r ^= r << 2;
        r ^= r << 4;
        if r & 0x80 != 0 {
            r ^= 0x09;
        }
        q = r;
        let x = q ^ q.rotate_left(1) ^ q.rotate_left(2) ^ q.rotate_left(3) ^ q.rotate_left(4);
        s[p as usize] = x ^ 0x63;
        if p == 1 {
            break;
        }
    }
    s
}

fn aes_sbox() -> &'static [u8; 256] {
    static S: std::sync::OnceLock<[u8; 256]> = std::sync::OnceLock::new();
    S.get_or_init(build_aes_sbox)
}

fn aes_inv_sbox() -> &'static [u8; 256] {
    static S: std::sync::OnceLock<[u8; 256]> = std::sync::OnceLock::new();
    S.get_or_init(|| {
        let mut inv = [0u8; 256];
        for (i, &b) in aes_sbox().iter().enumerate() {
            inv[b as usize] = i as u8;
        }
        inv
    })
}

fn aes128_expand(key: &[u8; 16]) -> [[u8; 4]; 44] {
    let mut w = [[0u8; 4]; 44];
    for i in 0..4 {
        w[i].copy_from_slice(&key[i * 4..i * 4 + 4]);
    }
    let sbox = aes_sbox();
    let mut rc: u8 = 1;
    for i in 4..44 {
        let mut temp = w[i - 1];
        if i % 4 == 0 {
            temp = [
                sbox[temp[1] as usize],
                sbox[temp[2] as usize],
                sbox[temp[3] as usize],
                sbox[temp[0] as usize],
            ];
            temp[0] ^= rc;
            rc = if rc == 0x80 { 0x1B } else { rc << 1 };
        }
        for j in 0..4 {
            w[i][j] = w[i - 4][j] ^ temp[j];
        }
    }
    w
}

fn gmul(a: u8, b: u8) -> u8 {
    let mut a = a;
    let mut b = b;
    let mut p = 0u8;
    for _ in 0..8 {
        if b & 1 != 0 {
            p ^= a;
        }
        let hi = a & 0x80;
        a <<= 1;
        if hi != 0 {
            a ^= 0x1B;
        }
        b >>= 1;
    }
    p
}

fn aes128_decrypt_block(w: &[[u8; 4]; 44], block: &mut [u8; 16]) {
    let inv = aes_inv_sbox();
    let mut s = [0u8; 16];
    s.copy_from_slice(block);

    let add_round_key = |s: &mut [u8; 16], round: usize| {
        for i in 0..16 {
            s[i] ^= w[4 * round + i / 4][i % 4];
        }
    };
    add_round_key(&mut s, 10);
    for round in (1..=9).rev() {
        // inv shift rows: row r rotated right by r
        let old = s;
        for c in 0..4 {
            for r in 0..4 {
                s[c * 4 + r] = old[((c + 4 - r) % 4) * 4 + r];
            }
        }
        for b in s.iter_mut() {
            *b = inv[*b as usize];
        }
        add_round_key(&mut s, round);
        for c in 0..4 {
            let col = [s[c * 4], s[c * 4 + 1], s[c * 4 + 2], s[c * 4 + 3]];
            s[c * 4] = gmul(col[0], 14) ^ gmul(col[1], 11) ^ gmul(col[2], 13) ^ gmul(col[3], 9);
            s[c * 4 + 1] = gmul(col[0], 9) ^ gmul(col[1], 14) ^ gmul(col[2], 11) ^ gmul(col[3], 13);
            s[c * 4 + 2] = gmul(col[0], 13) ^ gmul(col[1], 9) ^ gmul(col[2], 14) ^ gmul(col[3], 11);
            s[c * 4 + 3] = gmul(col[0], 11) ^ gmul(col[1], 13) ^ gmul(col[2], 9) ^ gmul(col[3], 14);
        }
    }
    let old = s;
    for c in 0..4 {
        for r in 0..4 {
            s[c * 4 + r] = old[((c + 4 - r) % 4) * 4 + r];
        }
    }
    for b in s.iter_mut() {
        *b = inv[*b as usize];
    }
    add_round_key(&mut s, 0);
    block.copy_from_slice(&s);
}

/// AES-128-CBC with the IV as the first block; strips PKCS-style padding.
fn aes128_cbc_decrypt(key: &[u8; 16], data: &mut Vec<u8>) {
    if data.len() < 32 {
        data.clear();
        return;
    }
    let w = aes128_expand(key);
    let blocks = data.len() / 16;
    let mut out = Vec::with_capacity((blocks - 1) * 16);
    for bi in 1..blocks {
        let mut block = [0u8; 16];
        block.copy_from_slice(&data[bi * 16..(bi + 1) * 16]);
        aes128_decrypt_block(&w, &mut block);
        let prev = &data[(bi - 1) * 16..bi * 16];
        for i in 0..16 {
            out.push(block[i] ^ prev[i]);
        }
    }
    if let Some(&n) = out.last()
        && n >= 1
        && (n as usize) <= 16
        && out.len() >= n as usize
        && out[out.len() - n as usize..].iter().all(|&b| b == n)
    {
        out.truncate(out.len() - n as usize);
    }
    *data = out;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CryptMethod {
    Identity,
    Rc4,
    Aes128,
}

const PADDING: [u8; 32] = [
    0x28, 0xBF, 0x4E, 0x5E, 0x4E, 0x75, 0x8A, 0x41, 0x64, 0x00, 0x4E, 0x56, 0xFF, 0xFA, 0x01, 0x08,
    0x2E, 0x2E, 0x00, 0xB6, 0xD0, 0x68, 0x3E, 0x80, 0x2F, 0x0C, 0xA9, 0xFE, 0x64, 0x53, 0x69, 0x7A,
];

/// Standard security handler for files that open with the empty password.
struct Crypt {
    key: [u8; 16],
    key_len: usize,
    stream: CryptMethod,
    string: CryptMethod,
}

impl Crypt {
    fn standard(enc: &Dict, id: &[u8]) -> Result<Crypt, PdfError> {
        let filter = dict_get(enc, "Filter").and_then(|o| o.name()).unwrap_or("");
        if filter != "Standard" {
            return Err(PdfError::PasswordRequired);
        }
        let v = dict_get(enc, "V").and_then(|o| o.int()).unwrap_or(0);
        let r = dict_get(enc, "R").and_then(|o| o.int()).unwrap_or(0);
        if !(v == 1 || v == 2 || v == 4) || !(2..=4).contains(&r) {
            return Err(PdfError::PasswordRequired);
        }
        let owner = dict_get(enc, "O")
            .and_then(|o| o.bytes())
            .unwrap_or(&[])
            .to_vec();
        let user = dict_get(enc, "U")
            .and_then(|o| o.bytes())
            .unwrap_or(&[])
            .to_vec();
        if owner.len() < 32 || user.len() < 32 {
            return Err(PdfError::Corrupted("short /O or /U entry".into()));
        }
        let p = dict_get(enc, "P").and_then(|o| o.int()).unwrap_or(0);
        let length_bits = dict_get(enc, "Length").and_then(|o| o.int()).unwrap_or(40);
        let encrypt_metadata = !matches!(dict_get(enc, "EncryptMetadata"), Some(Obj::Bool(false)));

        let method = |name: &str| -> CryptMethod {
            let cf = dict_get(enc, "CF").and_then(|o| o.dict());
            match cf.and_then(|d| dict_get(d, name)).and_then(|o| o.dict()) {
                Some(d) => match dict_get(d, "CFM").and_then(|o| o.name()).unwrap_or("") {
                    "V2" => CryptMethod::Rc4,
                    "AESV2" => CryptMethod::Aes128,
                    _ => CryptMethod::Identity,
                },
                None => CryptMethod::Identity,
            }
        };
        let (stream, string) = if v == 4 {
            let stm_f = dict_get(enc, "StmF")
                .and_then(|o| o.name())
                .unwrap_or("StdCF")
                .to_string();
            let str_f = dict_get(enc, "StrF")
                .and_then(|o| o.name())
                .unwrap_or("StdCF")
                .to_string();
            (method(&stm_f), method(&str_f))
        } else {
            (CryptMethod::Rc4, CryptMethod::Rc4)
        };
        if stream == CryptMethod::Identity && string == CryptMethod::Identity {
            return Ok(Crypt {
                key: [0; 16],
                key_len: 5,
                stream,
                string,
            });
        }

        let declared = if v == 1 {
            5
        } else {
            ((length_bits / 8).max(0) as usize).clamp(5, 16)
        };
        // Writers disagree on /Length; the /U check tells which one is right.
        for len in [declared, 16, 5usize] {
            let key = file_key(&PADDING, &owner, p, id, encrypt_metadata, r, len);
            if check_user_entry(r, id, &key[..len], &user) {
                return Ok(Crypt {
                    key,
                    key_len: len,
                    stream,
                    string,
                });
            }
            let recovered = user_password_from_owner(&owner, r, len);
            let key = file_key(&recovered, &owner, p, id, encrypt_metadata, r, len);
            if check_user_entry(r, id, &key[..len], &user) {
                return Ok(Crypt {
                    key,
                    key_len: len,
                    stream,
                    string,
                });
            }
        }
        Err(PdfError::PasswordRequired)
    }

    fn object_key(&self, num: u32, generation: u16, aes: bool) -> ([u8; 16], usize) {
        let mut h = Md5::new();
        h.update(&self.key[..self.key_len]);
        h.update(&num.to_le_bytes()[..3]);
        h.update(&generation.to_le_bytes()[..2]);
        if aes {
            h.update(&[0x73]);
        }
        let digest = h.finalize();
        (digest, if aes { 16 } else { (self.key_len + 5).min(16) })
    }

    fn decrypt_stream(&self, data: &mut Vec<u8>, num: u32, generation: u16) {
        self.decrypt(data, num, generation, self.stream);
    }

    fn decrypt_string(&self, data: &mut Vec<u8>, num: u32, generation: u16) {
        self.decrypt(data, num, generation, self.string);
    }

    fn decrypt(&self, data: &mut Vec<u8>, num: u32, generation: u16, method: CryptMethod) {
        match method {
            CryptMethod::Identity => {}
            CryptMethod::Rc4 => {
                let (key, len) = self.object_key(num, generation, false);
                rc4(&key[..len], data);
            }
            CryptMethod::Aes128 => {
                let (key, _) = self.object_key(num, generation, true);
                aes128_cbc_decrypt(&key, data);
            }
        }
    }
}

/// Algorithm 2: the file key for a (padded) password.
fn file_key(
    pw: &[u8; 32],
    owner: &[u8],
    p: i64,
    id: &[u8],
    encrypt_metadata: bool,
    rev: i64,
    len: usize,
) -> [u8; 16] {
    let p32 = p as u32;
    let mut h = Md5::new();
    h.update(pw);
    h.update(&owner[..32]);
    h.update(&p32.to_le_bytes());
    h.update(id);
    if rev >= 4 && !encrypt_metadata {
        h.update(&[0xFF; 4]);
    }
    let mut key = h.finalize();
    if rev >= 3 {
        for _ in 0..50 {
            key = md5(&[&key[..len]]);
        }
    }
    key
}

fn check_user_entry(rev: i64, id: &[u8], key: &[u8], user: &[u8]) -> bool {
    let expected = user_entry(rev, id, key);
    let checked = if rev == 2 { 32 } else { 16 };
    expected[..checked] == user[..checked]
}

/// Algorithms 4 and 5: the /U value a key implies.
fn user_entry(rev: i64, id: &[u8], key: &[u8]) -> [u8; 32] {
    let mut out = PADDING;
    if rev <= 2 {
        rc4(key, &mut out);
        return out;
    }
    let mut x = md5(&[&PADDING, id]);
    for i in 0u8..20 {
        let mut k = key.to_vec();
        for b in k.iter_mut() {
            *b ^= i;
        }
        rc4(&k, &mut x);
    }
    out[..16].copy_from_slice(&x);
    out
}

/// Algorithm 7: the padded user password, as the empty owner password gives it.
fn user_password_from_owner(owner: &[u8], rev: i64, len: usize) -> [u8; 32] {
    let mut key = md5(&[&PADDING]);
    if rev >= 3 {
        for _ in 0..50 {
            key = md5(&[&key[..len]]);
        }
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&owner[..32]);
    if rev <= 2 {
        rc4(&key[..len], &mut out);
    } else {
        for i in (0u8..20).rev() {
            let mut k = key[..len].to_vec();
            for b in k.iter_mut() {
                *b ^= i;
            }
            rc4(&k, &mut out);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Single-byte encodings, glyph names, and text-string decoding
// ---------------------------------------------------------------------------

const WIN_ANSI_HIGH: [u16; 128] = [
    0x20AC, 0, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0, 0x017D, 0, 0, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC,
    0x2122, 0x0161, 0x203A, 0x0153, 0, 0x017E, 0x0178, 0x00A0, 0x00A1, 0x00A2, 0x00A3, 0x00A4,
    0x00A5, 0x00A6, 0x00A7, 0x00A8, 0x00A9, 0x00AA, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x00AF, 0x00B0,
    0x00B1, 0x00B2, 0x00B3, 0x00B4, 0x00B5, 0x00B6, 0x00B7, 0x00B8, 0x00B9, 0x00BA, 0x00BB, 0x00BC,
    0x00BD, 0x00BE, 0x00BF, 0x00C0, 0x00C1, 0x00C2, 0x00C3, 0x00C4, 0x00C5, 0x00C6, 0x00C7, 0x00C8,
    0x00C9, 0x00CA, 0x00CB, 0x00CC, 0x00CD, 0x00CE, 0x00CF, 0x00D0, 0x00D1, 0x00D2, 0x00D3, 0x00D4,
    0x00D5, 0x00D6, 0x00D7, 0x00D8, 0x00D9, 0x00DA, 0x00DB, 0x00DC, 0x00DD, 0x00DE, 0x00DF, 0x00E0,
    0x00E1, 0x00E2, 0x00E3, 0x00E4, 0x00E5, 0x00E6, 0x00E7, 0x00E8, 0x00E9, 0x00EA, 0x00EB, 0x00EC,
    0x00ED, 0x00EE, 0x00EF, 0x00F0, 0x00F1, 0x00F2, 0x00F3, 0x00F4, 0x00F5, 0x00F6, 0x00F7, 0x00F8,
    0x00F9, 0x00FA, 0x00FB, 0x00FC, 0x00FD, 0x00FE, 0x00FF,
];

const MAC_ROMAN_HIGH: [u16; 128] = [
    0x00C4, 0x00C5, 0x00C7, 0x00C9, 0x00D1, 0x00D6, 0x00DC, 0x00E1, 0x00E0, 0x00E2, 0x00E4, 0x00E3,
    0x00E5, 0x00E7, 0x00E9, 0x00E8, 0x00EA, 0x00EB, 0x00ED, 0x00EC, 0x00EE, 0x00EF, 0x00F1, 0x00F3,
    0x00F2, 0x00F4, 0x00F6, 0x00F5, 0x00FA, 0x00F9, 0x00FB, 0x00FC, 0x2020, 0x00B0, 0x00A2, 0x00A3,
    0x00A7, 0x2022, 0x00B6, 0x00DF, 0x00AE, 0x00A9, 0x2122, 0x00B4, 0x00A8, 0x2260, 0x00C6, 0x00D8,
    0x221E, 0x00B1, 0x2264, 0x2265, 0x00A5, 0x00B5, 0x2202, 0x2211, 0x220F, 0x03C0, 0x222B, 0x00AA,
    0x00BA, 0x03A9, 0x00E6, 0x00F8, 0x00BF, 0x00A1, 0x00AC, 0x221A, 0x0192, 0x2248, 0x2206, 0x00AB,
    0x00BB, 0x2026, 0x00A0, 0x00C0, 0x00C3, 0x00D5, 0x0152, 0x0153, 0x2013, 0x2014, 0x201C, 0x201D,
    0x2018, 0x2019, 0x00F7, 0x25CA, 0x00FF, 0x0178, 0x2044, 0x20AC, 0x2039, 0x203A, 0xFB01, 0xFB02,
    0x2021, 0x00B7, 0x201A, 0x201E, 0x2030, 0x00C2, 0x00CA, 0x00C1, 0x00CB, 0x00C8, 0x00CD, 0x00CE,
    0x00CF, 0x00CC, 0x00D3, 0x00D4, 0xF8FF, 0x00D2, 0x00DA, 0x00DB, 0x00D9, 0x0131, 0x02C6, 0x02DC,
    0x00AF, 0x02D8, 0x02D9, 0x02DA, 0x00B8, 0x02DD, 0x02DB, 0x02C7,
];

/// StandardEncoding: differs from ASCII at these code points (0 elsewhere).
const STANDARD_EXTRAS: &[(u8, u16)] = &[
    (0x27, 0x2019),
    (0x60, 0x2018),
    (0xA1, 0x00A1),
    (0xA2, 0x00A2),
    (0xA3, 0x00A3),
    (0xA4, 0x2044),
    (0xA5, 0x00A5),
    (0xA6, 0x0192),
    (0xA7, 0x00A7),
    (0xA8, 0x00A4),
    (0xA9, 0x0027),
    (0xAA, 0x201C),
    (0xAB, 0x00AB),
    (0xAC, 0x2039),
    (0xAD, 0x203A),
    (0xAE, 0xFB01),
    (0xAF, 0xFB02),
    (0xB1, 0x2013),
    (0xB2, 0x2020),
    (0xB3, 0x2021),
    (0xB4, 0x00B7),
    (0xB6, 0x00B6),
    (0xB7, 0x2022),
    (0xB8, 0x201A),
    (0xB9, 0x201E),
    (0xBA, 0x201D),
    (0xBB, 0x00BB),
    (0xBC, 0x2026),
    (0xBD, 0x2030),
    (0xBF, 0x00BF),
    (0xC1, 0x0060),
    (0xC2, 0x00B4),
    (0xC3, 0x02C6),
    (0xC4, 0x02DC),
    (0xC5, 0x00AF),
    (0xC6, 0x02D8),
    (0xC7, 0x02D9),
    (0xC8, 0x00A8),
    (0xCA, 0x02DA),
    (0xCB, 0x00B8),
    (0xCD, 0x02DD),
    (0xCE, 0x02DB),
    (0xCF, 0x02C7),
    (0xD0, 0x2014),
    (0xE1, 0x00C6),
    (0xE3, 0x00AA),
    (0xE8, 0x0141),
    (0xE9, 0x00D8),
    (0xEA, 0x0152),
    (0xEB, 0x00BA),
    (0xF1, 0x00E6),
    (0xF5, 0x0131),
    (0xF8, 0x0142),
    (0xF9, 0x00F8),
    (0xFA, 0x0153),
    (0xFB, 0x00DF),
];

/// PDFDocEncoding overrides on top of WinAnsi in 0x18..0x1F and 0x80..0xA0.
const PDF_DOC_HIGH: [u16; 32] = [
    0x2022, 0x2020, 0x2021, 0x2026, 0x2014, 0x2013, 0x0192, 0x2044, 0x2039, 0x203A, 0x2212, 0x2030,
    0x201E, 0x201C, 0x201D, 0x2018, 0x2019, 0x201A, 0x2122, 0xFB01, 0xFB02, 0x0141, 0x0152, 0x0160,
    0x0178, 0x017D, 0x0131, 0x0142, 0x0153, 0x0161, 0x017E, 0x20AC,
];
const PDF_DOC_LOW: [u16; 8] = [
    0x02D8, 0x02C7, 0x02C6, 0x02D9, 0x02DD, 0x02DB, 0x02DA, 0x02DC,
];

fn encoding_table(name: &str) -> Option<[u16; 256]> {
    let mut table = [0u16; 256];
    match name {
        "WinAnsiEncoding" | "Windows1252" => {
            for (i, slot) in table.iter_mut().enumerate().take(128) {
                *slot = i as u16;
            }
            for (i, &cp) in WIN_ANSI_HIGH.iter().enumerate() {
                table[128 + i] = cp;
            }
        }
        "MacRomanEncoding" | "MacRoman" => {
            for (i, slot) in table.iter_mut().enumerate().take(128) {
                *slot = i as u16;
            }
            for (i, &cp) in MAC_ROMAN_HIGH.iter().enumerate() {
                table[128 + i] = cp;
            }
        }
        "PDFDocEncoding" => {
            for (i, slot) in table.iter_mut().enumerate().take(128) {
                *slot = i as u16;
            }
            for (i, &cp) in PDF_DOC_LOW.iter().enumerate() {
                table[0x18 + i] = cp;
            }
            for (i, &cp) in PDF_DOC_HIGH.iter().enumerate() {
                table[0x80 + i] = cp;
            }
            for (i, slot) in table.iter_mut().enumerate().skip(0xA0) {
                *slot = i as u16;
            }
        }
        "StandardEncoding" => {
            for (i, slot) in table.iter_mut().enumerate().take(0x7F).skip(0x20) {
                *slot = i as u16;
            }
            for &(code, cp) in STANDARD_EXTRAS {
                table[code as usize] = cp;
            }
        }
        _ => return None,
    }
    Some(table)
}

/// Maps an AGL-style glyph name to Unicode, expanding ligature names.
fn glyph_name_to_unicode(name: &str) -> Option<String> {
    let lig = match name {
        "fi" => "fi",
        "fl" => "fl",
        "ff" => "ff",
        "ffi" => "ffi",
        "ffl" => "ffl",
        "f_i" => "fi",
        "f_l" => "fl",
        _ => "",
    };
    if !lig.is_empty() {
        return Some(lig.to_string());
    }
    let hex = name
        .strip_prefix("uni")
        .or_else(|| name.strip_prefix('u'))
        .filter(|h| h.len() >= 4 && h.len() <= 6 && h.chars().all(|c| c.is_ascii_hexdigit()));
    if let Some(hex) = hex {
        if let Ok(cp) = u32::from_str_radix(hex, 16) {
            return char::from_u32(cp).map(|c| c.to_string());
        }
        return None;
    }
    if name.len() == 1 {
        let c = name.chars().next().unwrap();
        if c.is_ascii_alphanumeric() {
            return Some(c.to_string());
        }
    }
    let single = match name {
        "space" => '\u{0020}',
        "exclam" => '!',
        "quotedbl" => '"',
        "numbersign" => '#',
        "dollar" => '$',
        "percent" => '%',
        "ampersand" => '&',
        "quoteright" | "rsquo" => '\u{2019}',
        "quoteleft" | "lsquo" => '\u{2018}',
        "parenleft" => '(',
        "parenright" => ')',
        "asterisk" => '*',
        "plus" => '+',
        "comma" => ',',
        "hyphen" => '-',
        "period" => '.',
        "slash" => '/',
        "colon" => ':',
        "semicolon" => ';',
        "less" => '<',
        "equal" => '=',
        "greater" => '>',
        "question" => '?',
        "at" => '@',
        "bracketleft" => '[',
        "backslash" => '\\',
        "bracketright" => ']',
        "asciicircum" => '^',
        "underscore" => '_',
        "grave" => '`',
        "braceleft" => '{',
        "bar" => '|',
        "braceright" => '}',
        "asciitilde" => '~',
        "quotesingle" => '\'',
        "emdash" => '\u{2014}',
        "endash" => '\u{2013}',
        "ellipsis" => '\u{2026}',
        "bullet" => '\u{2022}',
        "dagger" => '\u{2020}',
        "doubledagger" => '\u{2021}',
        "quotedblleft" | "ldquo" => '\u{201C}',
        "quotedblright" | "rdquo" => '\u{201D}',
        "guillemotleft" => '\u{00AB}',
        "guillemotright" => '\u{00BB}',
        "guilsinglleft" => '\u{2039}',
        "guilsinglright" => '\u{203A}',
        "perthousand" => '\u{2030}',
        "fraction" => '\u{2044}',
        "florin" => '\u{0192}',
        "euro" => '\u{20AC}',
        "trademark" => '\u{2122}',
        "minus" => '\u{2212}',
        "multiply" => '\u{00D7}',
        "divide" => '\u{00F7}',
        "plusminus" => '\u{00B1}',
        "lessequal" => '\u{2264}',
        "greaterequal" => '\u{2265}',
        "notequal" => '\u{2260}',
        "infinity" => '\u{221E}',
        "partialdiff" => '\u{2202}',
        "summation" => '\u{2211}',
        "product" => '\u{220F}',
        "integral" => '\u{222B}',
        "radical" => '\u{221A}',
        "approxequal" => '\u{2248}',
        "degree" => '\u{00B0}',
        "mu" => '\u{00B5}',
        "micro" => '\u{00B5}',
        "paragraph" => '\u{00B6}',
        "section" => '\u{00A7}',
        "copyright" => '\u{00A9}',
        "registered" => '\u{00AE}',
        "middot" => '\u{00B7}',
        "cent" => '\u{00A2}',
        "sterling" => '\u{00A3}',
        "yen" => '\u{00A5}',
        "currencies" => '\u{00A4}',
        "nbspace" | "nonbreakingspace" => '\u{00A0}',
        "ampersandsmall" => '&',
        "circumflex" => '\u{02C6}',
        "caron" => '\u{02C7}',
        "breve" => '\u{02D8}',
        "dotaccent" => '\u{02D9}',
        "ring" => '\u{02DA}',
        "ogonek" => '\u{02DB}',
        "tilde" => '\u{02DC}',
        "hungarumlaut" => '\u{02DD}',
        "macron" => '\u{00AF}',
        "acute" => '\u{00B4}',
        "grave_accent" => '\u{0060}',
        "Alpha" => '\u{0391}',
        "Beta" => '\u{0392}',
        "Gamma" => '\u{0393}',
        "Delta" => '\u{0394}',
        "pi1" => '\u{03C0}',
        "ohm" => '\u{2126}',
        "lozenge" => '\u{25CA}',
        "sfthyphen" | "softhyphen" => '\u{00AD}',
        _ => return None,
    };
    Some(single.to_string())
}

/// Expands fi/ff/… presentation forms to plain letter sequences.
fn expand_ligatures(text: &str) -> String {
    if !text.chars().any(|c| ('\u{FB00}'..='\u{FB04}').contains(&c)) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\u{FB00}' => out.push_str("ff"),
            '\u{FB01}' => out.push_str("fi"),
            '\u{FB02}' => out.push_str("fl"),
            '\u{FB03}' => out.push_str("ffi"),
            '\u{FB04}' => out.push_str("ffl"),
            other => out.push(other),
        }
    }
    out
}

/// Decodes UTF-16BE (with BOM or not, surrogates paired) to a String.
fn utf16be_to_string(bytes: &[u8]) -> String {
    let mut units: Vec<u16> = Vec::with_capacity(bytes.len() / 2);
    let mut i = 0;
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        i = 2;
    }
    while i + 1 < bytes.len() {
        units.push(u16::from_be_bytes([bytes[i], bytes[i + 1]]));
        i += 2;
    }
    String::from_utf16_lossy(&units)
}

/// Decodes a PDF text string: UTF-16BE with BOM, else PDFDocEncoding.
fn decode_pdf_text_string(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        return utf16be_to_string(bytes);
    }
    let table = encoding_table("PDFDocEncoding").unwrap();
    bytes
        .iter()
        .map(|&b| {
            let cp = table[b as usize];
            if cp == 0 {
                ' '
            } else {
                char::from_u32(cp as u32).unwrap_or(' ')
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Fonts: ToUnicode CMaps, embedded CMaps, and byte decoding
// ---------------------------------------------------------------------------

struct Font {
    cid: bool,
    to_unicode: HashMap<u32, String>,
    simple: Option<[u16; 256]>,
    diffs: HashMap<u8, String>,
    codespace: Vec<(u32, u32, usize)>,
}

impl Font {
    fn from_dict(doc: &mut Document, obj: &Obj, _num: u32, _gen: u16) -> Option<Font> {
        let d = obj.dict()?;
        let subtype = dict_get(d, "Subtype")
            .and_then(|o| o.name())
            .unwrap_or("")
            .to_string();
        let to_unicode = match dict_get(d, "ToUnicode") {
            Some(Obj::Ref(n, g)) => doc
                .get_stream_decoded(*n, *g)
                .ok()
                .map(|data| parse_to_unicode(&data))
                .unwrap_or_default(),
            Some(Obj::Stream(s)) => parse_to_unicode(doc.data.get(s.start..s.end)?),
            _ => HashMap::new(),
        };
        let cid = subtype == "Type0";
        let mut codespace = Vec::new();
        let mut simple: Option<[u16; 256]> = None;
        let mut diffs: HashMap<u8, String> = HashMap::new();

        if cid {
            let identity = matches!(
                dict_get(d, "Encoding").and_then(|o| o.name()),
                Some("Identity-H") | Some("Identity-V")
            );
            if !identity
                && let Some(Obj::Ref(n, g)) = dict_get(d, "Encoding")
                && let Ok(data) = doc.get_stream_decoded(*n, *g)
            {
                codespace = parse_codespace(&data);
            }
        } else {
            let enc_obj = dict_get(d, "Encoding").and_then(|o| doc.resolve(o));
            let base = match &enc_obj {
                Some(Obj::Name(n)) => n.clone(),
                Some(Obj::Dict(ed)) => {
                    if let Some(Obj::Array(items)) = dict_get(ed, "Differences") {
                        let mut code: i64 = 0;
                        for item in items {
                            match item {
                                Obj::Int(i) => code = *i,
                                Obj::Name(g) => {
                                    if (0..=255).contains(&code)
                                        && let Some(s) = glyph_name_to_unicode(g)
                                    {
                                        diffs.insert(code as u8, s);
                                    }
                                    code += 1;
                                }
                                _ => {}
                            }
                        }
                    }
                    dict_get(ed, "BaseEncoding")
                        .and_then(|o| o.name())
                        .unwrap_or("StandardEncoding")
                        .to_string()
                }
                _ => "StandardEncoding".to_string(),
            };
            simple = encoding_table(&base);
        }
        Some(Font {
            cid,
            to_unicode,
            simple,
            diffs,
            codespace,
        })
    }

    /// Decodes encoded bytes to text, applying ligature expansion.
    fn decode(&self, bytes: &[u8], limit: usize) -> String {
        let mut out = String::new();
        if self.cid {
            let mut pos = 0;
            while pos < bytes.len() && out.len() < limit {
                let (code, adv) = self.read_code(bytes, pos);
                if let Some(s) = self.to_unicode.get(&code) {
                    out.push_str(s);
                }
                pos += adv;
            }
        } else {
            for &b in bytes {
                if out.len() >= limit {
                    break;
                }
                if let Some(s) = self.diffs.get(&b) {
                    out.push_str(s);
                    continue;
                }
                if let Some(s) = self.to_unicode.get(&(b as u32)) {
                    out.push_str(s);
                    continue;
                }
                if let Some(table) = &self.simple {
                    let cp = table[b as usize];
                    if cp != 0 {
                        out.push(char::from_u32(cp as u32).unwrap_or(' '));
                        continue;
                    }
                }
                if (0x20..0x7F).contains(&b) {
                    out.push(b as char);
                }
            }
        }
        expand_ligatures(&out)
    }

    fn read_code(&self, bytes: &[u8], pos: usize) -> (u32, usize) {
        for &(lo, hi, n) in &self.codespace {
            if pos + n <= bytes.len() && n > 0 {
                let mut code = 0u32;
                for i in 0..n {
                    code = (code << 8) | bytes[pos + i] as u32;
                }
                if code >= lo && code <= hi {
                    return (code, n);
                }
            }
        }
        // Default for Identity-H/V: two-byte codes (single byte at the tail).
        let n = 2.min(bytes.len() - pos).max(1);
        let mut code = 0u32;
        for i in 0..n {
            code = (code << 8) | bytes[pos + i] as u32;
        }
        (code, n)
    }
}

enum CMapTok {
    Hex(Vec<u8>),
    Str(Vec<u8>),
    Kw(String),
    Open,
    Close,
}

fn cmap_tokens(data: &[u8]) -> Vec<CMapTok> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < data.len() && out.len() < MAX_CMAP_ENTRIES * 4 {
        let b = data[i];
        match b {
            b' ' | b'\n' | b'\r' | b'\t' | b'\x0c' => i += 1,
            b'<' => {
                if data.get(i + 1) == Some(&b'<') {
                    i += 2;
                } else {
                    i += 1;
                    let mut hex = Vec::new();
                    let mut hi: Option<u8> = None;
                    while i < data.len() && data[i] != b'>' {
                        let c = data[i];
                        i += 1;
                        if (c as char).is_ascii_hexdigit() {
                            let nib = (c as char).to_digit(16).unwrap() as u8;
                            match hi.take() {
                                Some(h) => hex.push((h << 4) | nib),
                                None => hi = Some(nib),
                            }
                        }
                    }
                    if let Some(h) = hi {
                        hex.push(h << 4);
                    }
                    i += 1;
                    out.push(CMapTok::Hex(hex));
                }
            }
            b'(' => {
                i += 1;
                let mut s = Vec::new();
                let mut depth = 1usize;
                while i < data.len() {
                    match data[i] {
                        b'(' => {
                            depth += 1;
                            s.push(b'(');
                            i += 1;
                        }
                        b')' => {
                            depth -= 1;
                            i += 1;
                            if depth == 0 {
                                break;
                            }
                            s.push(b')');
                        }
                        b'\\' => {
                            i += 1;
                            if i < data.len() {
                                s.push(data[i]);
                                i += 1;
                            }
                        }
                        other => {
                            s.push(other);
                            i += 1;
                        }
                    }
                }
                out.push(CMapTok::Str(s));
            }
            b'[' => {
                i += 1;
                out.push(CMapTok::Open);
            }
            b']' => {
                i += 1;
                out.push(CMapTok::Close);
            }
            b'/' => {
                i += 1;
                while i < data.len()
                    && !matches!(
                        data[i],
                        b' ' | b'\n' | b'\r' | b'\t' | b'<' | b'>' | b'[' | b']'
                    )
                {
                    i += 1;
                }
            }
            b if b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'-' || b == b'+' => {
                let start = i;
                while i < data.len()
                    && (data[i].is_ascii_alphanumeric()
                        || matches!(data[i], b'_' | b'.' | b'-' | b'+'))
                {
                    i += 1;
                }
                out.push(CMapTok::Kw(
                    String::from_utf8_lossy(&data[start..i]).into_owned(),
                ));
            }
            _ => i += 1,
        }
    }
    out
}

fn hex_value(hex: &[u8]) -> Option<u32> {
    if hex.is_empty() || hex.len() > 4 {
        return None;
    }
    let mut val = 0u32;
    for &b in hex {
        val = (val << 8) | b as u32;
    }
    Some(val)
}

/// Parses `beginbfchar`/`beginbfrange` sections into a code-to-text map.
fn parse_to_unicode(data: &[u8]) -> HashMap<u32, String> {
    let tokens = cmap_tokens(data);
    let mut map: HashMap<u32, String> = HashMap::new();
    let mut remaining = MAX_CMAP_ENTRIES;
    fn insert(map: &mut HashMap<u32, String>, code: u32, mut value: String) {
        value.truncate(crate::slice::utf8_prefix(&value, 64).len());
        map.insert(code, value);
    }
    let mut i = 0usize;
    while i < tokens.len() {
        match &tokens[i] {
            CMapTok::Kw(kw) if kw == "beginbfchar" => {
                i += 1;
                while i < tokens.len() {
                    match &tokens[i] {
                        CMapTok::Kw(k) if k == "endbfchar" => {
                            i += 1;
                            break;
                        }
                        CMapTok::Hex(src) => {
                            if let (Some(code), Some(CMapTok::Hex(d) | CMapTok::Str(d))) =
                                (hex_value(src), tokens.get(i + 1))
                            {
                                if remaining == 0 {
                                    return map;
                                }
                                remaining -= 1;
                                insert(&mut map, code, utf16be_to_string(&d[..d.len().min(128)]));
                                i += 2;
                                continue;
                            }
                            i += 1;
                        }
                        _ => i += 1,
                    }
                }
            }
            CMapTok::Kw(kw) if kw == "beginbfrange" => {
                i += 1;
                while i < tokens.len() {
                    match &tokens[i] {
                        CMapTok::Kw(k) if k == "endbfrange" => {
                            i += 1;
                            break;
                        }
                        CMapTok::Hex(lo) => {
                            let (Some(hi_tok), Some(dst)) = (tokens.get(i + 1), tokens.get(i + 2))
                            else {
                                i += 1;
                                continue;
                            };
                            let (Some(lo_v), Some(CMapTok::Hex(hi))) =
                                (hex_value(lo), Some(hi_tok))
                            else {
                                i += 1;
                                continue;
                            };
                            let Some(hi_v) = hex_value(hi) else {
                                i += 1;
                                continue;
                            };
                            match dst {
                                CMapTok::Hex(d) => {
                                    let count = hi_v.saturating_sub(lo_v).min(1024);
                                    let base: Vec<u16> = d[..d.len().min(128)]
                                        .chunks(2)
                                        .map(|c| {
                                            u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)])
                                        })
                                        .collect();
                                    for off in 0..=count {
                                        let mut units = base.clone();
                                        if let Some(last) = units.last_mut() {
                                            *last = last.wrapping_add(off as u16);
                                        }
                                        if remaining == 0 {
                                            return map;
                                        }
                                        remaining -= 1;
                                        insert(
                                            &mut map,
                                            lo_v.saturating_add(off),
                                            String::from_utf16_lossy(&units),
                                        );
                                    }
                                    i += 3;
                                }
                                CMapTok::Open => {
                                    let mut j = i + 3;
                                    let mut off = 0u32;
                                    while j < tokens.len() {
                                        match &tokens[j] {
                                            CMapTok::Hex(d) => {
                                                if lo_v
                                                    .checked_add(off)
                                                    .is_some_and(|code| code <= hi_v)
                                                {
                                                    if remaining == 0 {
                                                        return map;
                                                    }
                                                    remaining -= 1;
                                                    insert(
                                                        &mut map,
                                                        lo_v + off,
                                                        utf16be_to_string(&d[..d.len().min(128)]),
                                                    );
                                                }
                                                off = off.saturating_add(1);
                                                j += 1;
                                            }
                                            CMapTok::Close => {
                                                j += 1;
                                                break;
                                            }
                                            _ => j += 1,
                                        }
                                    }
                                    i = j;
                                }
                                _ => {
                                    i += 1;
                                }
                            }
                        }
                        _ => i += 1,
                    }
                }
            }
            _ => i += 1,
        }
    }
    map
}

/// Parses `begincodespacerange` into (lo, hi, byte-length) triples.
fn parse_codespace(data: &[u8]) -> Vec<(u32, u32, usize)> {
    let tokens = cmap_tokens(data);
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        if let CMapTok::Kw(k) = &tokens[i]
            && k == "begincodespacerange"
        {
            i += 1;
            while i < tokens.len() {
                match &tokens[i] {
                    CMapTok::Kw(k2) if k2 == "endcodespacerange" => {
                        i += 1;
                        break;
                    }
                    CMapTok::Hex(lo) => {
                        if let Some(CMapTok::Hex(hi)) = tokens.get(i + 1) {
                            let n = lo.len();
                            if (1..=4).contains(&n)
                                && let (Some(lo_v), Some(hi_v)) = (hex_value(lo), hex_value(hi))
                            {
                                out.push((lo_v, hi_v, n));
                            }
                            i += 2;
                            continue;
                        }
                        i += 1;
                    }
                    _ => i += 1,
                }
            }
            continue;
        }
        i += 1;
    }
    out
}

// ---------------------------------------------------------------------------
// Content stream interpreter
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Mat {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    e: f64,
    f: f64,
}

impl Mat {
    fn identity() -> Self {
        Self {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            e: 0.0,
            f: 0.0,
        }
    }

    /// Matrix product `x * y`: apply `x` first, then `y`.
    fn mul(x: Self, y: Self) -> Self {
        Self {
            a: x.a * y.a + x.b * y.c,
            b: x.a * y.b + x.b * y.d,
            c: x.c * y.a + x.d * y.c,
            d: x.c * y.b + x.d * y.d,
            e: x.e * y.a + x.f * y.c + y.e,
            f: x.e * y.b + x.f * y.d + y.f,
        }
    }

    fn translate(tx: f64, ty: f64) -> Self {
        Self {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            e: tx,
            f: ty,
        }
    }
}

#[derive(Clone, Debug)]
struct TextRun {
    text: String,
    x: f64,
    y: f64,
    size: f64,
}

#[derive(Default)]
struct PageState {
    spans: Vec<TextRun>,
    has_image: bool,
}

struct Gfx {
    ctm: Mat,
    stack: Vec<Mat>,
    tm: Mat,
    tlm: Mat,
    font: Option<Rc<Font>>,
    size: f64,
    tw: f64,
    tc: f64,
    tz: f64,
    tl: f64,
}

impl Gfx {
    fn new() -> Self {
        Self {
            ctm: Mat::identity(),
            stack: Vec::new(),
            tm: Mat::identity(),
            tlm: Mat::identity(),
            font: None,
            size: 0.0,
            tw: 0.0,
            tc: 0.0,
            tz: 100.0,
            tl: 0.0,
        }
    }
}

enum CTok {
    Num(f64),
    Str(Vec<u8>),
    Name(String),
    Arr(Vec<CTok>),
    Open,
}

fn cnum(operands: &[CTok], i: usize) -> f64 {
    match operands.get(i) {
        Some(CTok::Num(n)) => *n,
        _ => 0.0,
    }
}

fn est_width(text: &str, size: f64) -> f64 {
    let units: f64 = text
        .chars()
        .map(|c| {
            if ('\u{1100}'..='\u{FFFF}').contains(&c) {
                1.0
            } else {
                0.5
            }
        })
        .sum();
    units * size
}

fn parse_content_string(data: &[u8], pos: &mut usize) -> Vec<u8> {
    *pos += 1;
    let mut out = Vec::new();
    let mut depth = 1usize;
    while *pos < data.len() {
        let b = data[*pos];
        match b {
            b'(' => {
                depth += 1;
                out.push(b);
                *pos += 1;
            }
            b')' => {
                depth -= 1;
                *pos += 1;
                if depth == 0 {
                    return out;
                }
                out.push(b);
            }
            b'\\' => {
                *pos += 1;
                let Some(esc) = data.get(*pos).copied() else {
                    break;
                };
                *pos += 1;
                match esc {
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'b' => out.push(8),
                    b'f' => out.push(12),
                    b'\n' => {}
                    b'\r' => {
                        if data.get(*pos) == Some(&b'\n') {
                            *pos += 1;
                        }
                    }
                    b'0'..=b'7' => {
                        let mut val = (esc - b'0') as u32;
                        for _ in 0..2 {
                            match data.get(*pos) {
                                Some(d @ b'0'..=b'7') => {
                                    val = (val << 3) | (d - b'0') as u32;
                                    *pos += 1;
                                }
                                _ => break,
                            }
                        }
                        out.push((val & 0xFF) as u8);
                    }
                    other => out.push(other),
                }
            }
            other => {
                out.push(other);
                *pos += 1;
            }
        }
    }
    out
}

fn run_content(
    doc: &mut Document,
    data: &[u8],
    resources: Option<&Dict>,
    gfx: &mut Gfx,
    out: &mut PageState,
    depth: usize,
) {
    if depth > MAX_FORM_DEPTH || doc.text_left == 0 {
        return;
    }
    let mut pos = 0usize;
    let mut operands: Vec<CTok> = Vec::new();
    while pos < data.len() && doc.text_left > 0 {
        let b = data[pos];
        match b {
            b' ' | b'\n' | b'\r' | b'\t' | b'\x0c' | b'\x00' => pos += 1,
            b'%' => {
                while pos < data.len() && data[pos] != b'\n' {
                    pos += 1;
                }
            }
            b'(' => {
                let s = parse_content_string(data, &mut pos);
                operands.push(CTok::Str(s));
            }
            b'<' => {
                if data.get(pos + 1) == Some(&b'<') {
                    pos += 2;
                    let mut nesting = 1i32;
                    while pos < data.len() && nesting > 0 {
                        if data[pos..].starts_with(b"<<") {
                            nesting += 1;
                            pos += 2;
                        } else if data[pos..].starts_with(b">>") {
                            nesting -= 1;
                            pos += 2;
                        } else {
                            pos += 1;
                        }
                    }
                } else {
                    pos += 1;
                    let mut hex: Vec<u8> = Vec::new();
                    let mut hi: Option<u8> = None;
                    while pos < data.len() && data[pos] != b'>' {
                        let c = data[pos];
                        pos += 1;
                        if (c as char).is_ascii_hexdigit() {
                            let nib = (c as char).to_digit(16).unwrap() as u8;
                            match hi.take() {
                                Some(h) => hex.push((h << 4) | nib),
                                None => hi = Some(nib),
                            }
                        }
                    }
                    pos += 1;
                    if let Some(h) = hi {
                        hex.push(h << 4);
                    }
                    operands.push(CTok::Str(hex));
                }
            }
            b'[' => {
                // Unbalanced '[' floods cannot grow the stack without bound.
                if operands.len() < MAX_OPERANDS {
                    operands.push(CTok::Open);
                }
                pos += 1;
            }
            b']' => {
                let mut arr: Vec<CTok> = Vec::new();
                while let Some(t) = operands.pop() {
                    match t {
                        CTok::Open => break,
                        other => arr.push(other),
                    }
                }
                arr.reverse();
                operands.push(CTok::Arr(arr));
                pos += 1;
            }
            b'/' => {
                pos += 1;
                let start = pos;
                while pos < data.len()
                    && !matches!(
                        data[pos],
                        b' ' | b'\n'
                            | b'\r'
                            | b'\t'
                            | b'('
                            | b')'
                            | b'<'
                            | b'>'
                            | b'['
                            | b']'
                            | b'/'
                            | b'%'
                    )
                {
                    pos += 1;
                }
                operands.push(CTok::Name(
                    String::from_utf8_lossy(&data[start..pos]).into_owned(),
                ));
            }
            b'0'..=b'9' | b'-' | b'+' | b'.' => {
                let start = pos;
                while pos < data.len()
                    && (data[pos].is_ascii_digit() || matches!(data[pos], b'.' | b'-' | b'+'))
                {
                    pos += 1;
                }
                let text = std::str::from_utf8(&data[start..pos]).unwrap_or("0");
                operands.push(CTok::Num(text.parse().unwrap_or(0.0)));
            }
            b if b.is_ascii_alphabetic() || b == b'\'' || b == b'"' => {
                let start = pos;
                while pos < data.len()
                    && (data[pos].is_ascii_alphanumeric()
                        || matches!(data[pos], b'\'' | b'"' | b'*' | b'_'))
                {
                    pos += 1;
                }
                let op = String::from_utf8_lossy(&data[start..pos]).into_owned();
                dispatch_op(
                    doc,
                    &op,
                    &mut operands,
                    data,
                    &mut pos,
                    resources,
                    gfx,
                    out,
                    depth,
                );
            }
            _ => pos += 1,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_op(
    doc: &mut Document,
    op: &str,
    operands: &mut Vec<CTok>,
    data: &[u8],
    pos: &mut usize,
    resources: Option<&Dict>,
    gfx: &mut Gfx,
    out: &mut PageState,
    depth: usize,
) {
    match op {
        "q" => {
            if gfx.stack.len() < 64 {
                gfx.stack.push(gfx.ctm);
            }
        }
        "Q" => {
            if let Some(m) = gfx.stack.pop() {
                gfx.ctm = m;
            }
        }
        "cm" => {
            let m = Mat {
                a: cnum(operands, 0),
                b: cnum(operands, 1),
                c: cnum(operands, 2),
                d: cnum(operands, 3),
                e: cnum(operands, 4),
                f: cnum(operands, 5),
            };
            gfx.ctm = Mat::mul(m, gfx.ctm);
        }
        "BT" => {
            gfx.tm = Mat::identity();
            gfx.tlm = Mat::identity();
        }
        "Tf" => {
            if let (Some(CTok::Name(name)), Some(CTok::Num(size))) =
                (operands.first(), operands.get(1))
            {
                gfx.size = *size;
                gfx.font = lookup_font(doc, resources, name);
            }
        }
        "TL" => gfx.tl = cnum(operands, 0),
        "Tc" => gfx.tc = cnum(operands, 0),
        "Tw" => gfx.tw = cnum(operands, 0),
        "Tz" => gfx.tz = cnum(operands, 0).max(1.0),
        "Td" => {
            let t = Mat::translate(cnum(operands, 0), cnum(operands, 1));
            gfx.tlm = Mat::mul(t, gfx.tlm);
            gfx.tm = gfx.tlm;
        }
        "TD" => {
            let (tx, ty) = (cnum(operands, 0), cnum(operands, 1));
            gfx.tl = -ty;
            let t = Mat::translate(tx, ty);
            gfx.tlm = Mat::mul(t, gfx.tlm);
            gfx.tm = gfx.tlm;
        }
        "Tm" => {
            let m = Mat {
                a: cnum(operands, 0),
                b: cnum(operands, 1),
                c: cnum(operands, 2),
                d: cnum(operands, 3),
                e: cnum(operands, 4),
                f: cnum(operands, 5),
            };
            gfx.tm = m;
            gfx.tlm = m;
        }
        "T*" => {
            let t = Mat::translate(0.0, -gfx.tl);
            gfx.tlm = Mat::mul(t, gfx.tlm);
            gfx.tm = gfx.tlm;
        }
        "Tj" => {
            if let Some(CTok::Str(s)) = operands.first() {
                show_text(doc, gfx, out, s);
            }
        }
        "TJ" => {
            if let Some(CTok::Arr(items)) = operands.first() {
                for item in items {
                    match item {
                        CTok::Str(s) => show_text(doc, gfx, out, s),
                        CTok::Num(n) => {
                            // Kern/word adjustments displace by -n/1000 em.
                            let dx = -n * gfx.size * gfx.tz / 100_000.0;
                            gfx.tm.e += dx;
                            if -n * gfx.size / 1000.0 > 0.22 * gfx.size
                                && let Some(last) = out.spans.last_mut()
                                && !last.text.ends_with(' ')
                            {
                                last.text.push(' ');
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        "'" => {
            let t = Mat::translate(0.0, -gfx.tl);
            gfx.tlm = Mat::mul(t, gfx.tlm);
            gfx.tm = gfx.tlm;
            if let Some(CTok::Str(s)) = operands.first() {
                show_text(doc, gfx, out, s);
            }
        }
        "\"" => {
            gfx.tw = cnum(operands, 0);
            gfx.tc = cnum(operands, 1);
            let t = Mat::translate(0.0, -gfx.tl);
            gfx.tlm = Mat::mul(t, gfx.tlm);
            gfx.tm = gfx.tlm;
            if let Some(CTok::Str(s)) = operands.get(2) {
                show_text(doc, gfx, out, s);
            }
        }
        "Do" => {
            if let Some(CTok::Name(name)) = operands.first() {
                do_xobject(doc, name, resources, gfx, out, depth);
            }
        }
        "BI" => {
            out.has_image = true;
            skip_inline_image(data, pos);
        }
        _ => {}
    }
    operands.clear();
}

fn show_text(doc: &mut Document, gfx: &mut Gfx, out: &mut PageState, bytes: &[u8]) {
    let Some(font) = gfx.font.clone() else {
        return;
    };
    if doc.text_left == 0 {
        return;
    }
    let mut text = font.decode(bytes, doc.text_left);
    text.truncate(crate::slice::utf8_prefix(&text, doc.text_left).len());
    if text.trim().is_empty() {
        return;
    }
    let combined = Mat::mul(gfx.ctm, gfx.tm);
    let x = combined.e;
    let y = combined.f;
    let scale = ((combined.a * combined.a
        + combined.b * combined.b
        + combined.c * combined.c
        + combined.d * combined.d)
        / 2.0)
        .sqrt();
    let size = (gfx.size * scale).max(0.1);
    if let Some(last) = out.spans.last_mut()
        && (last.y - y).abs() < 0.6 * size.max(last.size)
    {
        let last_end = last.x + est_width(&last.text, last.size);
        if x > last_end + 0.05 * size && !last.text.ends_with(' ') && !text.starts_with(' ') {
            text.insert(0, ' ');
        }
    }
    text.truncate(crate::slice::utf8_prefix(&text, doc.text_left).len());
    doc.text_left -= text.len();
    gfx.tm.e += est_width(&text, gfx.size) * gfx.tz / 100.0;
    out.spans.push(TextRun { text, x, y, size });
}

fn lookup_font(doc: &mut Document, resources: Option<&Dict>, name: &str) -> Option<Rc<Font>> {
    let res = resources?;
    let fonts = dict_get(res, "Font").and_then(|o| o.dict())?;
    let entry = dict_get(fonts, name)?;
    match entry {
        Obj::Ref(n, g) => doc.load_font(*n, *g),
        other => Some(Rc::new(Font::from_dict(doc, other, 0, 0)?)),
    }
}

fn do_xobject(
    doc: &mut Document,
    name: &str,
    resources: Option<&Dict>,
    gfx: &mut Gfx,
    out: &mut PageState,
    depth: usize,
) {
    if doc.form_calls >= MAX_FORM_INVOCATIONS {
        return;
    }
    doc.form_calls += 1;
    let Some(res) = resources else {
        return;
    };
    let Some(xobjs) = dict_get(res, "XObject").and_then(|o| o.dict()) else {
        return;
    };
    let Some(Obj::Ref(num, generation)) = dict_get(xobjs, name) else {
        return;
    };
    let (num, generation) = (*num, *generation);
    if doc.active_forms.contains(&(num, generation)) {
        return;
    }
    let Some(obj) = doc.get(num, generation) else {
        return;
    };
    let Obj::Stream(s) = &obj else {
        return;
    };
    let subtype = dict_get(&s.dict, "Subtype")
        .and_then(|o| o.name())
        .unwrap_or("");
    if subtype == "Image" {
        out.has_image = true;
        return;
    }
    if subtype != "Form" {
        return;
    }
    let Ok(content) = doc.get_stream_decoded(num, generation) else {
        return;
    };
    let form_res = match dict_get(&s.dict, "Resources") {
        Some(r) => doc.resolve(r).and_then(|o| match o {
            Obj::Dict(d) => Some(d),
            _ => None,
        }),
        None => resources.cloned(),
    };
    let matrix = match dict_get(&s.dict, "Matrix") {
        Some(Obj::Array(items)) if items.len() == 6 => {
            let mut vals = [0.0f64; 6];
            for (i, v) in items.iter().take(6).enumerate() {
                vals[i] = v.num().unwrap_or(if i == 0 || i == 3 { 1.0 } else { 0.0 });
            }
            Mat {
                a: vals[0],
                b: vals[1],
                c: vals[2],
                d: vals[3],
                e: vals[4],
                f: vals[5],
            }
        }
        _ => Mat::identity(),
    };
    gfx.stack.push(gfx.ctm);
    gfx.ctm = Mat::mul(matrix, gfx.ctm);
    let (save_tm, save_tlm) = (gfx.tm, gfx.tlm);
    doc.active_forms.insert((num, generation));
    run_content(doc, &content, form_res.as_ref(), gfx, out, depth + 1);
    doc.active_forms.remove(&(num, generation));
    gfx.ctm = gfx.stack.pop().unwrap_or(Mat::identity());
    gfx.tm = save_tm;
    gfx.tlm = save_tlm;
}

fn skip_inline_image(data: &[u8], pos: &mut usize) {
    let mut p = *pos;
    while p + 1 < data.len() {
        if data[p] == b'E' && data[p + 1] == b'I' {
            let prev_ok = p == 0 || (data[p - 1] as char).is_ascii_whitespace();
            let next_ok = data
                .get(p + 2)
                .is_none_or(|&b| !(b.is_ascii_alphanumeric() || b == b'/' || b == b'#'));
            if prev_ok && next_ok {
                *pos = p + 2;
                return;
            }
        }
        p += 1;
    }
    *pos = data.len();
}

// ---------------------------------------------------------------------------
// Page tree and layout
// ---------------------------------------------------------------------------

struct PageEntry {
    resources: Option<Dict>,
    contents: Vec<Obj>,
}

fn collect_pages(
    doc: &mut Document,
    node: &Obj,
    inherited: &Dict,
    out: &mut Vec<PageEntry>,
    depth: usize,
) {
    if depth > 64 || out.len() >= MAX_PAGES || doc.page_nodes >= MAX_PAGE_TREE_NODES {
        return;
    }
    doc.page_nodes += 1;
    if let Obj::Ref(n, g) = node
        && !doc.visited_pages.insert((*n, *g))
    {
        return;
    }
    // Kids arrays hand us references; resolve before inspecting the node.
    let owned = match node {
        Obj::Ref(n, g) => match doc.get(*n, *g) {
            Some(obj) => obj,
            None => return,
        },
        other => other.clone(),
    };
    let Some(d) = owned.dict() else {
        return;
    };
    let kind = dict_get(d, "Type")
        .and_then(|o| o.name())
        .unwrap_or("")
        .to_string();
    let mut res = inherited.clone();
    if let Some(r) = dict_get(d, "Resources")
        && let Some(Obj::Dict(rd)) = doc.resolve(r)
    {
        res = rd;
    }
    if kind == "Pages" || (kind != "Page" && dict_get(d, "Kids").is_some()) {
        if let Some(kids) = dict_get(d, "Kids")
            && let Some(Obj::Array(list)) = doc.resolve(kids)
        {
            for kid in &list {
                if doc.page_nodes >= MAX_PAGE_TREE_NODES || out.len() >= MAX_PAGES {
                    break;
                }
                collect_pages(doc, kid, &res, out, depth + 1);
            }
        }
        return;
    }
    let contents = dict_get(d, "Contents")
        .map(|c| vec![c.clone()])
        .unwrap_or_default();
    out.push(PageEntry {
        resources: Some(res),
        contents,
    });
}

fn run_page(doc: &mut Document, page: &PageEntry) -> PageState {
    let mut out = PageState::default();
    let mut gfx = Gfx::new();
    let contents = page.contents.clone();
    for content in &contents {
        let streams: Vec<(u32, u16)> = match content {
            Obj::Ref(n, g) => vec![(*n, *g)],
            Obj::Array(items) => items
                .iter()
                .filter_map(|i| match i {
                    Obj::Ref(n, g) => Some((*n, *g)),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        for (n, g) in streams {
            if let Ok(data) = doc.get_stream_decoded(n, g) {
                run_content(doc, &data, page.resources.as_ref(), &mut gfx, &mut out, 0);
            }
        }
    }
    out
}

struct Line {
    spans: Vec<TextRun>,
    y: f64,
    size: f64,
}

struct PageLayout {
    md: String,
    text: String,
    tables: usize,
}

fn layout_page(spans: &[TextRun], body: f64) -> PageLayout {
    let mut md = String::new();
    let mut text = String::new();
    let mut tables = 0usize;
    if spans.is_empty() {
        return PageLayout { md, text, tables };
    }
    let mut sorted: Vec<&TextRun> = spans.iter().collect();
    sorted.sort_by(|a, b| {
        b.y.partial_cmp(&a.y)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal))
    });

    let mut lines: Vec<Line> = Vec::new();
    for span in sorted {
        let mut placed = false;
        if let Some(line) = lines.last_mut() {
            let tol = (0.6 * span.size.max(line.size)).max(2.0);
            if (line.y - span.y).abs() <= tol {
                line.spans.push((*span).clone());
                line.size = line.size.max(span.size);
                placed = true;
            }
        }
        if !placed {
            lines.push(Line {
                spans: vec![(*span).clone()],
                y: span.y,
                size: span.size,
            });
        }
    }

    let flush = |para: &mut String, md: &mut String, text: &mut String| {
        if !para.trim().is_empty() {
            md.push_str(para.trim());
            md.push_str("\n\n");
            text.push_str(para.trim());
            text.push_str("\n\n");
        }
        para.clear();
    };

    let mut para = String::new();
    let mut prev_y: Option<f64> = None;
    let mut i = 0usize;
    while i < lines.len() {
        let line = &lines[i];
        let line_text = line_text(line);
        if !line_text.trim().is_empty() {
            if line.spans.len() >= 2
                && let Some(table) = try_table(&lines, i)
            {
                flush(&mut para, &mut md, &mut text);
                let (table_md, table_text) = render_table(&table.cells);
                md.push_str(&table_md);
                md.push_str("\n\n");
                text.push_str(&table_text);
                text.push_str("\n\n");
                tables += 1;
                i += table.rows;
                prev_y = None;
                continue;
            }
            let is_heading =
                body > 0.0 && line.size >= body * 1.18 && line_text.trim().chars().count() <= 120;
            if is_heading {
                flush(&mut para, &mut md, &mut text);
                let level = if line.size >= body * 1.9 {
                    1
                } else if line.size >= body * 1.5 {
                    2
                } else {
                    3
                };
                let hashes = "#".repeat(level + 1);
                md.push_str(&hashes);
                md.push(' ');
                md.push_str(line_text.trim());
                md.push_str("\n\n");
                text.push_str(line_text.trim());
                text.push_str("\n\n");
                i += 1;
                prev_y = None;
                continue;
            }
            let join_para = match prev_y {
                Some(py) => (py - line.y) <= 1.8 * line.size.max(body),
                None => true,
            };
            if join_para && !para.is_empty() {
                para.push(' ');
            }
            para.push_str(line_text.trim());
            prev_y = Some(line.y);
        }
        i += 1;
    }
    flush(&mut para, &mut md, &mut text);
    PageLayout {
        md: md.trim_end().to_string(),
        text: text.trim_end().to_string(),
        tables,
    }
}

fn line_text(line: &Line) -> String {
    let mut spans: Vec<&TextRun> = line.spans.iter().collect();
    spans.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal));
    let mut out = String::new();
    let mut prev_end: Option<f64> = None;
    for span in spans {
        let clean: String = span
            .text
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        if clean.trim().is_empty() {
            continue;
        }
        if let Some(pe) = prev_end {
            // Keep spaces already emitted via TJ word adjustments.
            if !out.ends_with(' ') && !clean.starts_with(' ') && span.x > pe + 0.12 * span.size {
                out.push(' ');
            }
        }
        out.push_str(&clean);
        prev_end = Some(span.x + est_width(&span.text, span.size));
    }
    out.trim().to_string()
}

struct TableMatch {
    rows: usize,
    cells: Vec<Vec<String>>,
}

fn try_table(lines: &[Line], start: usize) -> Option<TableMatch> {
    let first = &lines[start];
    let size = first.size;
    let tol = (0.25 * size).max(3.0);
    let mut columns: Vec<f64> = first.spans.iter().map(|s| s.x).collect();
    let mut row_count = 1usize;
    let mut j = start + 1;
    while j < lines.len() {
        let cand = &lines[j];
        let prev = &lines[j - 1];
        let gap = prev.y - cand.y;
        if gap > 2.5 * cand.size.max(prev.size) || cand.spans.len() < 2 {
            break;
        }
        let aligned = cand
            .spans
            .iter()
            .filter(|s| columns.iter().any(|c| (s.x - c).abs() <= tol))
            .count();
        if aligned < 2 {
            break;
        }
        for s in &cand.spans {
            if !columns.iter().any(|c| (s.x - c).abs() <= tol) {
                columns.push(s.x);
            }
        }
        row_count += 1;
        j += 1;
    }
    if row_count < 2 || columns.len() < 2 {
        return None;
    }
    columns.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    let mut cells: Vec<Vec<String>> = Vec::new();
    for line in &lines[start..start + row_count] {
        let mut row = vec![String::new(); columns.len()];
        for span in &line.spans {
            let mut best = 0usize;
            let mut best_d = f64::MAX;
            for (ci, c) in columns.iter().enumerate() {
                let d = span.x - c;
                if d >= -tol && d.abs() < best_d {
                    best_d = d.abs();
                    best = ci;
                }
            }
            if !row[best].is_empty() {
                row[best].push(' ');
            }
            row[best].push_str(span.text.trim());
        }
        cells.push(row);
    }
    // Drop columns that are empty in every row (alignment noise).
    let keep: Vec<usize> = (0..columns.len())
        .filter(|&ci| cells.iter().any(|r| !r[ci].trim().is_empty()))
        .collect();
    if keep.len() < 2 {
        return None;
    }
    let cells = cells
        .into_iter()
        .map(|r| keep.iter().map(|&ci| r[ci].clone()).collect())
        .collect();
    Some(TableMatch {
        rows: row_count,
        cells,
    })
}

fn render_table(cells: &[Vec<String>]) -> (String, String) {
    let cols = cells.iter().map(|r| r.len()).max().unwrap_or(0).max(1);
    let esc = |s: &str| s.replace('|', "\\|").replace(['\n', '\r'], " ");
    let mut md = String::new();
    let mut text = String::new();
    for (ri, row) in cells.iter().enumerate() {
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
    (md.trim_end().to_string(), text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_pdf(objects: &[(u32, Vec<u8>)], trailer_extra: &str) -> Vec<u8> {
        build_pdf_id(objects, trailer_extra, b"0123456789abcdef")
    }

    fn build_pdf_id(objects: &[(u32, Vec<u8>)], trailer_extra: &str, id: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.4\n");
        let mut offsets: HashMap<u32, u64> = HashMap::new();
        let mut objs = objects.to_vec();
        objs.sort_by_key(|(n, _)| *n);
        for (num, body) in &objs {
            offsets.insert(*num, out.len() as u64);
            out.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref_pos = out.len();
        let max = offsets.keys().copied().max().unwrap_or(0);
        out.extend_from_slice(format!("xref\n0 {}\n", max + 1).as_bytes());
        for i in 0..=max {
            match offsets.get(&i) {
                Some(off) => out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes()),
                None => out.extend_from_slice(b"0000000000 65535 f \n"),
            }
        }
        let id_hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R /ID [<{}> <{}>] {} >>\n",
                max + 1,
                id_hex,
                id_hex,
                trailer_extra
            )
            .as_bytes(),
        );
        out.extend_from_slice(format!("startxref\n{xref_pos}\n%%EOF\n").as_bytes());
        out
    }

    fn content_stream(data: &str) -> Vec<u8> {
        format!("<< /Length {} >>\nstream\n{}endstream", data.len(), data).into_bytes()
    }

    fn simple_pdf(content: &str) -> Vec<u8> {
        build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R /MediaBox [0 0 612 792] >>".to_vec(),
                ),
                (4, content_stream(content)),
                (5, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec()),
            ],
            "",
        )
    }

    #[test]
    fn extracts_simple_text() {
        let pdf = simple_pdf("BT /F1 12 Tf 72 720 Td (Hello World) Tj ET");
        let out = extract_pdf_native(&pdf).unwrap();
        assert_eq!(out.pages, 1);
        assert!(out.markdown.contains("Hello World"), "{}", out.markdown);
        assert!(out.text.contains("Hello World"));
        assert_eq!(out.tables, 0);
    }

    #[test]
    fn rejects_non_pdf_input() {
        assert!(matches!(
            extract_pdf_native(b"not a pdf at all"),
            Err(PdfError::Corrupted(_))
        ));
        assert!(matches!(
            extract_pdf_native(b"%PDF-1.4\nnope"),
            Err(PdfError::Corrupted(_))
        ));
    }

    #[test]
    fn detects_pdf_candidates() {
        assert!(is_pdf_bytes(b"", "application/pdf", "https://x/y"));
        assert!(is_pdf_bytes(b"%PDF-1.7\n", "", ""));
        assert!(is_pdf_bytes(
            b"junk%PDF-1.4",
            "application/octet-stream",
            ""
        ));
        assert!(is_pdf_bytes(b"", "text/html", "https://x/report.PDF?z=1"));
        assert!(!is_pdf_bytes(b"<html>", "text/html", "https://x/y.html"));
    }

    #[test]
    fn builds_headings_and_gfm_tables() {
        let content = "BT /F1 24 Tf 72 750 Td (Quarterly Report) Tj ET\n\
            BT /F1 12 Tf 72 700 Td (Name) Tj ET\n\
            BT /F1 12 Tf 200 700 Td (Score) Tj ET\n\
            BT /F1 12 Tf 72 680 Td (Alice) Tj ET\n\
            BT /F1 12 Tf 200 680 Td (30) Tj ET\n\
            BT /F1 12 Tf 72 660 Td (Bob) Tj ET\n\
            BT /F1 12 Tf 200 660 Td (25) Tj ET";
        let pdf = simple_pdf(content);
        let out = extract_pdf_native(&pdf).unwrap();
        assert!(
            out.markdown.contains("## Quarterly Report"),
            "md: {}",
            out.markdown
        );
        assert_eq!(out.tables, 1, "md: {}", out.markdown);
        assert!(
            out.markdown.contains("| Name | Score |"),
            "md: {}",
            out.markdown
        );
        assert!(
            out.markdown.contains("| --- | --- |"),
            "md: {}",
            out.markdown
        );
        assert!(
            out.markdown.contains("| Alice | 30 |"),
            "md: {}",
            out.markdown
        );
        assert!(out.text.contains("Name\tScore"), "text: {}", out.text);
    }

    #[test]
    fn decodes_flate_content_streams() {
        let raw = b"BT /F1 12 Tf 72 720 Td (Compressed text) Tj ET";
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut enc, raw).unwrap();
        let compressed = enc.finish().unwrap();
        let body = format!(
            "<< /Filter /FlateDecode /Length {} >>\nstream\n",
            compressed.len()
        )
        .into_bytes()
        .into_iter()
        .chain(compressed)
        .chain(b"endstream".to_vec())
        .collect::<Vec<u8>>();
        let pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                ),
                (4, body),
                (5, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec()),
            ],
            "",
        );
        let out = extract_pdf_native(&pdf).unwrap();
        assert!(out.text.contains("Compressed text"), "text: {}", out.text);
    }

    #[test]
    fn reads_xref_streams_and_object_streams() {
        // Layout: header, objects 1..5 at offsets, objstm(5) holds font 6,
        // then xref stream object 7. All addressed via the xref stream.
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.5\n");
        let mut offsets: HashMap<u32, u64> = HashMap::new();
        let content = "BT /F1 12 Tf 72 720 Td (Objstm text) Tj ET";
        let mut add = |out: &mut Vec<u8>, num: u32, body: &[u8]| {
            offsets.insert(num, out.len() as u64);
            out.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        };
        add(&mut out, 1, b"<< /Type /Catalog /Pages 2 0 R >>");
        add(&mut out, 2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>");
        add(
            &mut out,
            3,
            b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 6 0 R >> >> /Contents 4 0 R >>",
        );
        add(&mut out, 4, &content_stream(content));
        let pairs = b"6 0\n";
        let font = b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>";
        let objstm_data_len = pairs.len() + font.len();
        let objstm = format!(
            "<< /Type /ObjStm /N 1 /First {} /Length {} >>\nstream\n",
            pairs.len(),
            objstm_data_len
        );
        offsets.insert(5, out.len() as u64);
        out.extend_from_slice(b"5 0 obj\n");
        out.extend_from_slice(objstm.as_bytes());
        out.extend_from_slice(pairs);
        out.extend_from_slice(font);
        out.extend_from_slice(b"endstream\nendobj\n");

        let xref_pos = out.len();
        offsets.insert(7, xref_pos as u64);
        // Entries for objects 0..8 with W [1 4 2].
        let mut data: Vec<u8> = Vec::new();
        for num in 0u32..8 {
            let entry: Option<(u8, u32, u32)> = match num {
                0 => None,
                6 => Some((2, 5, 0)),
                7 => Some((1, xref_pos as u32, 0)),
                n => offsets.get(&n).map(|o| (1u8, *o as u32, 0u32)),
            };
            match entry {
                Some((t, f2, f3)) => {
                    data.push(t);
                    data.extend_from_slice(&f2.to_be_bytes());
                    data.extend_from_slice(&(f3 as u16).to_be_bytes());
                }
                None => data.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0]),
            }
        }
        let xref_stream = format!(
            "<< /Type /XRef /Size 8 /W [1 4 2] /Root 1 0 R /Length {} >>\nstream\n",
            data.len()
        );
        out.extend_from_slice(b"7 0 obj\n");
        out.extend_from_slice(xref_stream.as_bytes());
        out.extend_from_slice(&data);
        out.extend_from_slice(b"endstream\nendobj\n");
        out.extend_from_slice(format!("startxref\n{xref_pos}\n%%EOF\n").as_bytes());

        let parsed = extract_pdf_native(&out).unwrap();
        assert!(parsed.text.contains("Objstm text"), "text: {}", parsed.text);
        assert_eq!(parsed.pages, 1);
    }

    #[test]
    fn applies_incremental_prev_updates() {
        let mut pdf = simple_pdf("BT /F1 12 Tf 72 720 Td (Original) Tj ET");
        // Append a rewritten object 4 plus a new xref section pointing back.
        let old_xref = String::from_utf8_lossy(&pdf)
            .rsplit_once("startxref\n")
            .map(|(_, tail)| tail.lines().next().unwrap_or("").to_string())
            .unwrap()
            .parse::<u64>()
            .unwrap();
        let replacement = content_stream("BT /F1 12 Tf 72 720 Td (Updated text) Tj ET");
        pdf.extend_from_slice(b"\n");
        let new_offset = pdf.len();
        pdf.extend_from_slice(b"4 0 obj\n");
        pdf.extend_from_slice(&replacement);
        pdf.extend_from_slice(b"\nendobj\n");
        let new_xref = pdf.len();
        pdf.extend_from_slice(format!("xref\n4 1\n{new_offset:010} 00000 n \n").as_bytes());
        pdf.extend_from_slice(
            format!("trailer\n<< /Size 6 /Root 1 0 R /Prev {old_xref} >>\nstartxref\n{new_xref}\n%%EOF\n").as_bytes(),
        );
        let out = extract_pdf_native(&pdf).unwrap();
        assert!(out.text.contains("Updated text"), "text: {}", out.text);
        assert!(!out.text.contains("Original"));
    }

    #[test]
    fn decrypts_rc4_with_empty_password() {
        let id = b"0123456789abcdef";
        let content = b"BT /F1 12 Tf 72 720 Td (Secret text) Tj ET";
        // Algorithm 3 (R2, empty owner password) then algorithm 2/4.
        let owner_key = md5(&[&PADDING]);
        let mut owner = PADDING;
        rc4(&owner_key[..5], &mut owner);
        let p: i64 = -1;
        let key = file_key(&PADDING, &owner, p, id, true, 2, 5);
        let user = user_entry(2, id, &key[..5]);

        let mut encrypted = content.to_vec();
        let crypt = Crypt {
            key,
            key_len: 5,
            stream: CryptMethod::Rc4,
            string: CryptMethod::Rc4,
        };
        crypt.decrypt_stream(&mut encrypted, 4, 0);

        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let stream_body: Vec<u8> = format!(
            "<< /Filter /Standard /V 1 /R 2 /O <{}> /U <{}> /P {} >>",
            hex(&owner),
            hex(&user),
            p
        )
        .into_bytes();
        let mut body: Vec<u8> = format!("<< /Length {} >>\nstream\n", encrypted.len()).into_bytes();
        body.extend_from_slice(&encrypted);
        body.extend_from_slice(b"endstream");
        let pdf = build_pdf_id(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                ),
                (4, body),
                (5, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec()),
                (6, stream_body),
            ],
            "/Encrypt 6 0 R",
            id,
        );
        let out = extract_pdf_native(&pdf).unwrap();
        assert!(out.text.contains("Secret text"), "text: {}", out.text);
    }

    #[test]
    fn rejects_password_protected_files() {
        let id = b"0123456789abcdef";
        let owner_key = md5(&[&PADDING]);
        let mut owner = PADDING;
        rc4(&owner_key[..5], &mut owner);
        let p: i64 = -1;
        let key = file_key(&PADDING, &owner, p, id, true, 3, 5);
        let mut user = user_entry(3, id, &key[..5]);
        // Corrupt the validation half so the empty password no longer opens it.
        user[0] ^= 0xFF;
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let stream_body = format!(
            "<< /Filter /Standard /V 1 /R 3 /Length 40 /O <{}> /U <{}> /P {} >>",
            hex(&owner),
            hex(&user),
            p
        );
        let pdf = build_pdf_id(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                ),
                (4, content_stream("")),
                (5, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec()),
                (6, stream_body.into_bytes()),
            ],
            "/Encrypt 6 0 R",
            id,
        );
        assert!(matches!(
            extract_pdf_native(&pdf),
            Err(PdfError::PasswordRequired)
        ));
    }

    #[test]
    fn reports_scanned_only_pdfs() {
        let pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /Im0 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                ),
                (
                    4,
                    content_stream("q 100 0 0 100 72 720 cm /Im0 Do Q"),
                ),
                (
                    5,
                    b"<< /Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceGray /BitsPerComponent 8 /Length 4 >>\nstream\n\x00\x40\x80\xffendstream".to_vec(),
                ),
            ],
            "",
        );
        assert!(matches!(
            extract_pdf_native(&pdf),
            Err(PdfError::ScannedOnly)
        ));
    }

    #[test]
    fn notes_partial_scanned_pages() {
        let scanned_page = b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /Im0 6 0 R >> >> /Contents 5 0 R >>".to_vec();
        let pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (
                    2,
                    b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_vec(),
                ),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 7 0 R >> >> /Contents 8 0 R >>".to_vec(),
                ),
                (4, scanned_page),
                (5, content_stream("q 100 0 0 100 72 720 cm /Im0 Do Q")),
                (
                    6,
                    b"<< /Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceGray /BitsPerComponent 8 /Length 4 >>\nstream\n\x00\x40\x80\xffendstream".to_vec(),
                ),
                (7, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec()),
                (8, content_stream("BT /F1 12 Tf 72 720 Td (Real page text) Tj ET")),
            ],
            "",
        );
        let out = extract_pdf_native(&pdf).unwrap();
        assert_eq!(out.pages, 2);
        assert_eq!(out.scanned_pages, 1);
        assert!(
            out.markdown.contains("scanned/image-only page(s) omitted"),
            "md: {}",
            out.markdown
        );
        assert!(out.text.contains("Real page text"));
    }

    #[test]
    fn rejects_oversized_input() {
        let mut bytes = vec![0u8; MAX_INPUT_BYTES + 1];
        bytes[..9].copy_from_slice(b"%PDF-1.4\n");
        assert!(matches!(
            extract_pdf_native(&bytes),
            Err(PdfError::TooLarge)
        ));
    }

    #[test]
    fn md5_matches_reference_vectors() {
        assert_eq!(
            md5(&[b""])
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            "d41d8cd98f00b204e9800998ecf8427e"
        );
        assert_eq!(
            md5(&[b"abc"])
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            "900150983cd24fb0d6963f7d28e17f72"
        );
        assert_eq!(
            md5(&[b"abc", b"def"])
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            "e80b5017098950fc58aad83c8c14978e"
        );
    }

    #[test]
    fn rc4_matches_reference_vector() {
        let mut data = b"Plaintext".to_vec();
        rc4(b"Key", &mut data);
        let hex = data.iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(hex, "bbf316e8d940af0ad3");
    }

    #[test]
    fn aes128_matches_fips197_vector() {
        let key: [u8; 16] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let ciphertext: [u8; 16] = [
            0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4,
            0xc5, 0x5a,
        ];
        let expected: [u8; 16] = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        let w = aes128_expand(&key);
        let mut block = ciphertext;
        aes128_decrypt_block(&w, &mut block);
        assert_eq!(block, expected);
    }

    #[test]
    fn aes_sbox_matches_reference_values() {
        let s = aes_sbox();
        assert_eq!(s[0x00], 0x63);
        assert_eq!(s[0x01], 0x7c);
        assert_eq!(s[0x53], 0xed);
        assert_eq!(s[0xff], 0x16);
        let inv = aes_inv_sbox();
        assert_eq!(inv[0x63], 0x00);
        assert_eq!(inv[0xed], 0x53);
    }

    #[test]
    fn lzw_decodes_reference_stream() {
        // ISO 32000-1 7.4.4.2 example: the encoding of "-----A---B".
        let input: Vec<u8> = [0x80, 0x0b, 0x60, 0x50, 0x22, 0x0c, 0x0c, 0x85, 0x01].to_vec();
        let out = lzw_decode(&input, 1).unwrap();
        assert_eq!(String::from_utf8_lossy(&out), "-----A---B");
    }

    #[test]
    fn ascii85_decodes_reference_string() {
        // "Sure" -> ";g!+l", "." -> "/c" (partial group of 2).
        let out = ascii85_decode(b";g!+l/c").unwrap();
        assert_eq!(String::from_utf8_lossy(&out), "Sure.");
        let z = ascii85_decode(b"z").unwrap();
        assert_eq!(z, vec![0, 0, 0, 0]);
    }

    #[test]
    fn ascii_hex_and_run_length_decode() {
        let out = ascii_hex_decode(b"48656C6C6F>").unwrap();
        assert_eq!(out, b"Hello");
        // An odd final nibble pads with a zero on the right.
        let odd = ascii_hex_decode(b"48656C6C6>").unwrap();
        assert_eq!(odd, b"Hell\x60");
        let rl = run_length_decode(&[0x02, b'a', b'b', b'c', 0xFE, b'd', 0x80]).unwrap();
        assert_eq!(String::from_utf8_lossy(&rl), "abcddd");
    }

    #[test]
    fn png_and_tiff_predictors_reconstruct_rows() {
        let parms = Obj::Dict(vec![
            ("Predictor".into(), Obj::Int(12)),
            ("Colors".into(), Obj::Int(1)),
            ("BitsPerComponent".into(), Obj::Int(8)),
            ("Columns".into(), Obj::Int(4)),
        ]);
        let sub = apply_predictor(vec![1, 1, 1, 1, 1], Some(&parms)).unwrap();
        assert_eq!(sub, vec![1, 2, 3, 4]);
        let up = apply_predictor(vec![2, 1, 2, 3, 4], Some(&parms)).unwrap();
        assert_eq!(up, vec![1, 2, 3, 4]);
        let tiff = Obj::Dict(vec![
            ("Predictor".into(), Obj::Int(2)),
            ("Colors".into(), Obj::Int(1)),
            ("BitsPerComponent".into(), Obj::Int(8)),
            ("Columns".into(), Obj::Int(4)),
        ]);
        let delta = apply_predictor(vec![1, 1, 1, 1], Some(&tiff)).unwrap();
        assert_eq!(delta, vec![1, 2, 3, 4]);
    }

    #[test]
    fn parses_tounicode_cmaps() {
        let cmap = b"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
1 beginbfchar
<0041> <D83DDE00>
endbfchar
3 beginbfrange
<0061> <0063> <00410041>
endbfrange
endcmap";
        let map = parse_to_unicode(cmap);
        assert_eq!(map.get(&0x41).map(String::as_str), Some("\u{1F600}"));
        assert_eq!(map.get(&0x61).map(String::as_str), Some("AA"));
        assert_eq!(map.get(&0x62).map(String::as_str), Some("AB"));
        assert_eq!(map.get(&0x63).map(String::as_str), Some("AC"));
    }

    #[test]
    fn decodes_cid_font_with_tounicode() {
        let tounicode = b"/CIDInit /ProcSet findresource begin
begincmap
1 beginbfrange
<0020> <007e> <0020>
endbfrange
endcmap";
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut enc, tounicode).unwrap();
        let tu_data = enc.finish().unwrap();
        let content = "BT /F1 12 Tf 72 720 Td <00480065006C006C006F> Tj ET";
        let mut tu_body: Vec<u8> = format!(
            "<< /Filter /FlateDecode /Length {} >>\nstream\n",
            tu_data.len()
        )
        .into_bytes();
        tu_body.extend_from_slice(&tu_data);
        tu_body.extend_from_slice(b"endstream");
        let pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                ),
                (4, content_stream(content)),
                (
                    5,
                    b"<< /Type /Font /Subtype /Type0 /BaseFont /Test-Identity-H /Encoding /Identity-H /DescendantFonts [] /ToUnicode 6 0 R >>".to_vec(),
                ),
                (6, tu_body),
            ],
            "",
        );
        let out = extract_pdf_native(&pdf).unwrap();
        assert!(out.text.contains("Hello"), "text: {:?}", out.text);
    }

    #[test]
    fn decodes_winansi_and_differences() {
        let content = "BT /F1 12 Tf 72 720 Td <414243E9E9206162E9> Tj ET";
        let pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                ),
                (4, content_stream(content)),
                (
                    5,
                    b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_vec(),
                ),
            ],
            "",
        );
        let out = extract_pdf_native(&pdf).unwrap();
        assert!(out.text.contains("ABCéé abé"), "text: {:?}", out.text);
    }

    #[test]
    fn decodes_form_xobject_text() {
        let form = b"BT /F1 12 Tf 20 20 Td (Form text) Tj ET";
        let mut form_body: Vec<u8> = format!(
            "<< /Type /XObject /Subtype /Form /BBox [0 0 200 100] /Length {} >>\nstream\n",
            form.len()
        )
        .into_bytes();
        form_body.extend_from_slice(form);
        form_body.extend_from_slice(b"endstream");
        let content = "q 1 0 0 1 100 600 cm /Fx0 Do Q\nBT /F1 12 Tf 72 720 Td (Page text) Tj ET";
        let pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> /XObject << /Fx0 6 0 R >> >> /Contents 4 0 R >>".to_vec(),
                ),
                (4, content_stream(content)),
                (5, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec()),
                (6, form_body),
            ],
            "",
        );
        let out = extract_pdf_native(&pdf).unwrap();
        assert!(out.text.contains("Form text"), "text: {}", out.text);
        assert!(out.text.contains("Page text"), "text: {}", out.text);
    }

    #[test]
    fn skips_inline_images() {
        let content = "BT /F1 12 Tf 72 720 Td (Before the inline image appears here) Tj ET\nBI /W 1 /H 1 /CS /G /BPC 8 ID \\x00 EI\nBT /F1 12 Tf 72 700 Td (After the inline image appears here) Tj ET";
        let pdf = simple_pdf(content);
        let out = extract_pdf_native(&pdf).unwrap();
        assert!(out.text.contains("Before the inline"), "text: {}", out.text);
        assert!(out.text.contains("After the inline"), "text: {}", out.text);
    }

    #[test]
    fn extracts_metadata_title_and_author() {
        let pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                ),
                (4, content_stream("BT /F1 12 Tf 72 720 Td (Body) Tj ET")),
                (5, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec()),
                (
                    6,
                    "<< /Title (Test Document) /Author (Jane Doe) >>".as_bytes().to_vec(),
                ),
            ],
            "/Info 6 0 R",
        );
        let out = extract_pdf_native(&pdf).unwrap();
        assert_eq!(out.title, "Test Document");
        assert_eq!(out.author, "Jane Doe");
        assert!(out.markdown.starts_with("# Test Document"));
    }

    #[test]
    fn tj_arrays_split_words_correctly() {
        let content = "BT /F1 12 Tf 72 720 Td [(Ker) 20 (ning)] TJ ET\nBT /F1 12 Tf 72 700 Td [(Word) -350 (spacing)] TJ ET";
        let pdf = simple_pdf(content);
        let out = extract_pdf_native(&pdf).unwrap();
        assert!(out.text.contains("Kerning"), "text: {:?}", out.text);
        assert!(out.text.contains("Word spacing"), "text: {:?}", out.text);
    }

    #[test]
    fn glyph_and_ligature_helpers() {
        assert_eq!(glyph_name_to_unicode("fi").as_deref(), Some("fi"));
        assert_eq!(
            glyph_name_to_unicode("uni20AC").as_deref(),
            Some("\u{20AC}")
        );
        assert_eq!(glyph_name_to_unicode("endash").as_deref(), Some("\u{2013}"));
        assert_eq!(expand_ligatures("\u{FB01}le"), "file");
        assert_eq!(
            utf16be_to_string(&[0xFE, 0xFF, 0xD8, 0x00, 0xDC, 0x00]),
            "\u{10000}"
        );
    }

    /// Builds a document whose objects 1-6 are classic and the xref is a stream
    /// object 5 declares, with caller-controlled /W, /Index, and raw entries.
    fn xref_stream_pdf(widths: &str, index: &str, entries: &[u8]) -> Vec<u8> {
        xref_stream_pdf_parts(widths, index, entries).0
    }

    /// Returns the built PDF plus the object offsets used in its xref entries.
    fn xref_stream_pdf_parts(
        widths: &str,
        index: &str,
        entries: &[u8],
    ) -> (Vec<u8>, HashMap<u32, u64>) {
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.5\n");
        let mut offsets: HashMap<u32, u64> = HashMap::new();
        let content = "BT /F1 12 Tf 72 720 Td (Stream text) Tj ET";
        let mut add = |out: &mut Vec<u8>, num: u32, body: &[u8]| {
            offsets.insert(num, out.len() as u64);
            out.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        };
        add(&mut out, 1, b"<< /Type /Catalog /Pages 2 0 R >>");
        add(&mut out, 2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>");
        add(
            &mut out,
            3,
            b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 4 0 R >> >> /Contents 6 0 R >>",
        );
        add(
            &mut out,
            4,
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        );
        add(&mut out, 6, &content_stream(content));
        let xref_pos = out.len();
        offsets.insert(5, xref_pos as u64);
        let header = format!(
            "<< /Type /XRef /Size 7 /W {widths} /Index {index} /Root 1 0 R /Length {} >>\nstream\n",
            entries.len()
        );
        out.extend_from_slice(b"5 0 obj\n");
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(entries);
        out.extend_from_slice(b"endstream\nendobj\n");
        out.extend_from_slice(format!("startxref\n{xref_pos}\n%%EOF\n").as_bytes());
        (out, offsets)
    }

    /// Xref entries for objects 0..=6 in W [1 4 2] layout.
    fn xref_entries(offsets: &HashMap<u32, u64>, xref_pos: u64) -> Vec<u8> {
        let mut data = Vec::new();
        for num in 0u32..7 {
            let entry: Option<(u8, u32, u32)> = match num {
                0 => None,
                5 => Some((1, xref_pos as u32, 0)),
                n => offsets.get(&n).map(|o| (1u8, *o as u32, 0u32)),
            };
            match entry {
                Some((t, f2, f3)) => {
                    data.push(t);
                    data.extend_from_slice(&f2.to_be_bytes());
                    data.extend_from_slice(&(f3 as u16).to_be_bytes());
                }
                None => data.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0]),
            }
        }
        data
    }

    #[test]
    fn huge_length_falls_back_to_endstream_scan() {
        let content = "BT /F1 12 Tf 72 720 Td (Scanned length) Tj ET";
        let body: Vec<u8> =
            format!("<< /Length 9223372036854775807 >>\nstream\n{content}endstream").into_bytes();
        let pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                ),
                (4, body),
                (5, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec()),
            ],
            "",
        );
        let out = extract_pdf_native(&pdf).unwrap();
        assert!(out.text.contains("Scanned length"), "text: {}", out.text);
    }

    #[test]
    fn rejects_zero_width_xref_stream() {
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.5\n");
        let xref_pos = out.len();
        let data = vec![0u8; 7];
        out.extend_from_slice(b"5 0 obj\n");
        let header = format!(
            "<< /Type /XRef /Size 7 /W [0 0 0] /Root 1 0 R /Length {} >>\nstream\n",
            data.len()
        );
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(&data);
        out.extend_from_slice(b"endstream\nendobj\n");
        out.extend_from_slice(format!("startxref\n{xref_pos}\n%%EOF\n").as_bytes());
        let err = extract_pdf_native(&out).unwrap_err();
        assert!(
            matches!(err, PdfError::Corrupted(ref m) if m.contains("zero total width")),
            "err: {err}"
        );
    }

    #[test]
    fn caps_xref_index_entry_count() {
        // /Index claims 4 billion entries; the decoded stream holds only 7.
        let placeholder = xref_entries(&HashMap::new(), 0);
        let (_, offsets) = xref_stream_pdf_parts("[1 4 2]", "[0 4294967295]", &placeholder);
        let xref_pos = offsets[&5];
        let data = xref_entries(&offsets, xref_pos);
        let pdf = xref_stream_pdf("[1 4 2]", "[0 4294967295]", &data);
        let out = extract_pdf_native(&pdf).unwrap();
        assert!(out.text.contains("Stream text"), "text: {}", out.text);
    }

    #[test]
    fn deep_array_nesting_returns_error() {
        let mut buf = b"1 0 obj\n".to_vec();
        buf.extend(std::iter::repeat_n(b'[', 1000));
        let result = Lexer::new(&buf, 0).parse_indirect();
        assert!(result.is_err(), "deep nesting must fail, got {result:?}");
    }

    #[test]
    fn rejects_impossible_predictor_parameters() {
        let parms = |columns: i64| {
            Obj::Dict(vec![
                ("Predictor".into(), Obj::Int(12)),
                ("Colors".into(), Obj::Int(16)),
                ("BitsPerComponent".into(), Obj::Int(16)),
                ("Columns".into(), Obj::Int(columns)),
            ])
        };
        let huge = apply_predictor(vec![0u8; 8], Some(&parms(4294967295)));
        assert!(huge.is_err(), "huge /Columns must be rejected");
        let overflow = apply_predictor(vec![0u8; 8], Some(&parms(i64::MAX)));
        assert!(overflow.is_err(), "overflowing /Columns must be rejected");
        let bad_colors = Obj::Dict(vec![
            ("Predictor".into(), Obj::Int(12)),
            ("Colors".into(), Obj::Int(99)),
            ("BitsPerComponent".into(), Obj::Int(8)),
            ("Columns".into(), Obj::Int(4)),
        ]);
        assert!(apply_predictor(vec![0u8; 8], Some(&bad_colors)).is_err());
        let bad_bpc = Obj::Dict(vec![
            ("Predictor".into(), Obj::Int(12)),
            ("Colors".into(), Obj::Int(1)),
            ("BitsPerComponent".into(), Obj::Int(3)),
            ("Columns".into(), Obj::Int(4)),
        ]);
        assert!(apply_predictor(vec![0u8; 8], Some(&bad_bpc)).is_err());
        // A stream too small for one row is passed through unchanged.
        let tiny = Obj::Dict(vec![
            ("Predictor".into(), Obj::Int(12)),
            ("Colors".into(), Obj::Int(1)),
            ("BitsPerComponent".into(), Obj::Int(8)),
            ("Columns".into(), Obj::Int(64)),
        ]);
        assert_eq!(
            apply_predictor(vec![1, 2, 3], Some(&tiny)).unwrap(),
            vec![1, 2, 3]
        );
    }

    #[test]
    fn ascii85_rejects_overflowing_groups_without_panicking() {
        // Five 'u' digits exceed 2^32-1; the old u32 math overflowed.
        assert!(ascii85_decode(b"uuuuu").is_err());
        // Padding a partial group with 'u' can also exceed the range.
        assert!(ascii85_decode(b"uuuu").is_err());
        // '~~~~' is four end-of-data markers; decoding stops cleanly.
        assert_eq!(ascii85_decode(b"~~~~").unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn empty_stream_bounds_and_cache() {
        let mut doc = Document::parse(&simple_pdf("")).unwrap();
        let a = doc.get_stream_decoded(4, 0).unwrap();
        assert!(a.is_empty());
        assert!(Arc::ptr_eq(&a, &doc.get_stream_decoded(4, 0).unwrap()));
        assert_eq!(scan_endstream(b"\r\nendstream", 2), 2);
    }
    #[test]
    fn cycles_stop_at_active_form_and_visited_page() {
        let pdf=build_pdf(&[
 (1,b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
 (2,b"<< /Type /Pages /Kids [2 0 R 2 0 R 3 0 R] >>".to_vec()),
 (3,b"<< /Type /Page /Resources << /XObject << /X 5 0 R >> /Font << /F 6 0 R >> >> /Contents 4 0 R >>".to_vec()),
 (4,content_stream("/X Do /X Do")),
 (5,b"<< /Subtype /Form >>\nstream\n/X Do /X Do BT /F 10 Tf (once) Tj ET\nendstream".to_vec()),
 (6,b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec())],"");
        let out = extract_pdf_native(&pdf).unwrap();
        assert_eq!(out.pages, 1);
        assert_eq!(out.text.matches("once").count(), 2);
    }
    #[test]
    fn filter_and_predictor_limits() {
        assert!(matches!(
            apply_filters(vec![], &Obj::Array(vec![Obj::Null; 9]), None),
            Err(PdfError::TooLarge)
        ));
        assert!(tiff_predict(vec![], 1, 1, MAX_STREAM_BYTES, 1).is_err());
        assert!(run_length_decode(&[129, 0].repeat(MAX_STREAM_BYTES / 128 + 1)).is_err());
        assert!(ascii85_decode(&vec![b'z'; MAX_STREAM_BYTES / 4 + 1]).is_err());
    }
    #[test]
    fn unicode_mapping_limits() {
        let mut cmap = format!(
            "beginbfchar <01> <{}> endbfchar beginbfrange ",
            "0041".repeat(128)
        );
        for i in 1..=70 {
            cmap.push_str(&format!(
                "<{:08x}> <{:08x}> <0041> ",
                i * 1024,
                i * 1024 + 1023
            ));
        }
        let map = parse_to_unicode(cmap.as_bytes());
        assert_eq!(map.len(), MAX_CMAP_ENTRIES);
        assert_eq!(map[&1].len(), 64);
    }

    #[test]
    fn text_and_form_budgets_span_pages() {
        let mut doc = Document::parse(&simple_pdf("BT /F1 12 Tf (hello) Tj ET")).unwrap();
        let mut pages = Vec::new();
        collect_pages(&mut doc, &Obj::Ref(2, 0), &Vec::new(), &mut pages, 0);
        doc.text_left = 3;
        assert_eq!(run_page(&mut doc, &pages[0]).spans[0].text, "hel");
        assert!(run_page(&mut doc, &pages[0]).spans.is_empty());
        doc.form_calls = MAX_FORM_INVOCATIONS;
        do_xobject(
            &mut doc,
            "X",
            None,
            &mut Gfx::new(),
            &mut PageState::default(),
            0,
        );
        assert_eq!(doc.form_calls, MAX_FORM_INVOCATIONS);
    }
}
