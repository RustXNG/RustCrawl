//! Markdown slicing for LLM context: outline, section specs, BM25 retrieval.
//!
//! Retrieval fixes three structural defects of a naive section slicer:
//! sub-sections are included with their parent, heading tokens are scored as a
//! separate field (never folded into body term frequency twice), and GFM tables
//! yield header→value records instead of raw text.

use std::collections::{HashMap, HashSet};

use memchr::memchr;
use rc_native::xxh64;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Character budget used by [`query_markdown`] when `max_chars` is `0`.
pub const DEFAULT_QUERY_CHARS: usize = 3000;

const MAX_QUERY_TOKENS: usize = 200_000;
const BM25_K1: f64 = 1.5;
const BM25_B: f64 = 0.75;
const HEADING_TERM_WEIGHT: f64 = 0.6;
const PHRASE_TERM_WEIGHT: f64 = 0.4;
/// A cut is only accepted when it keeps this share of the requested budget.
const CUT_FLOOR_NUM: usize = 6;
const CUT_FLOOR_DEN: usize = 10;

/// A heading and the span it owns, up to the next heading of any level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadingEntry {
    /// One-based position in document order.
    pub index: usize,
    /// 1 to 6.
    pub level: u8,
    pub title: String,
    /// Unique, stable, GitHub-style anchor.
    pub slug: String,
    /// Characters in the heading plus its body.
    pub char_count: usize,
    pub byte_start: usize,
    pub byte_end: usize,
}

/// A GFM table with three renderings: Markdown, TSV, and header→value records.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedTable {
    pub heading: Option<String>,
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub records: Vec<Map<String, Value>>,
    pub markdown: String,
    pub tsv: String,
}

/// Returns the heading outline, supporting ATX and Setext headings.
///
/// Titles are de-formatted for display; spans always point at the source bytes,
/// so slugs and titles can be shown while extraction still slices the original.
pub fn build_outline(markdown: &str) -> Vec<HeadingEntry> {
    let sections = split_sections(markdown);
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::new();
    for section in sections.iter().filter(|s| s.level > 0) {
        let mut slug = slugify(&section.title);
        if slug.is_empty() {
            slug.push_str("section");
        }
        let count = seen.entry(slug.clone()).or_insert(0);
        let retired = *count;
        *count += 1;
        let slug = if retired == 0 {
            slug
        } else {
            format!("{slug}-{retired}")
        };
        out.push(HeadingEntry {
            index: out.len() + 1,
            level: section.level,
            title: section.title.clone(),
            slug,
            char_count: markdown[section.heading_start..section.end].chars().count(),
            byte_start: section.heading_start,
            byte_end: section.end,
        });
    }
    out
}

/// Renders [`build_outline`] as one indented line per heading.
pub fn format_outline(entries: &[HeadingEntry]) -> String {
    let mut out = String::new();
    for entry in entries {
        for _ in 1..entry.level {
            out.push_str("  ");
        }
        out.push_str(&format!(
            "{}. {} ({} chars, #{})\n",
            entry.index, entry.title, entry.char_count, entry.slug
        ));
    }
    out.trim_end().to_string()
}

/// Returns the requested sections, including all of their sub-sections.
///
/// `spec` accepts one-based numbers and ranges (`2`, `2,4-6`), a slug, a title
/// substring, or free text matched fuzzily against headings.
pub fn extract_sections(markdown: &str, spec: &str) -> Option<String> {
    let entries = build_outline(markdown);
    if entries.is_empty() || spec.trim().is_empty() {
        return None;
    }
    let picked = resolve_spec(markdown, &entries, spec.trim());
    if picked.is_empty() {
        return None;
    }
    let mut out = String::new();
    for index in picked {
        let end = subtree_end(&entries, index);
        let text = markdown[entries[index].byte_start..end].trim();
        if text.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(text);
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Returns the best-matching units joined in document order, within `max_chars`.
///
/// Uses BM25 (`k1 = 1.5`, `b = 0.75`) with the section heading as a separate
/// score field, plus a bonus for query terms that co-occur adjacently.
pub fn query_markdown(markdown: &str, query: &str, max_chars: usize) -> Option<String> {
    let query = utf8_prefix(query, 4096).trim();
    if query.is_empty() {
        return None;
    }
    let max_chars = if max_chars == 0 {
        DEFAULT_QUERY_CHARS
    } else {
        max_chars
    };
    let query_terms = tokenize(query);
    if query_terms.is_empty() {
        return None;
    }

    let sections = split_sections(markdown);
    let mut remaining = MAX_QUERY_TOKENS;
    let units = build_units(markdown, &sections, &mut remaining);
    if units.is_empty() {
        return None;
    }

    let mut unique = Vec::new();
    let mut seen = HashSet::new();
    for term in &query_terms {
        let hash = term_hash(term);
        if seen.insert(hash) {
            unique.push(hash);
            if unique.len() == 64 {
                break;
            }
        }
    }
    // Phrase pairs follow the original token order, so "a b a" yields
    // (a,b) and (b,a); deduplicated tokens would miss the second.
    let mut phrase_pairs: Vec<(u64, u64)> = Vec::new();
    let term_hashes: Vec<u64> = query_terms.iter().map(|term| term_hash(term)).collect();
    for pair in term_hashes.windows(2) {
        let pair = (pair[0], pair[1]);
        if seen.contains(&pair.0) && seen.contains(&pair.1) && !phrase_pairs.contains(&pair) {
            phrase_pairs.push(pair);
            if phrase_pairs.len() == 64 {
                break;
            }
        }
    }

    let total = units.len() as f64;
    let avgdl = units.iter().map(|u| u.len as f64).sum::<f64>() / total;
    let mut idf: HashMap<u64, f64> = HashMap::with_capacity(unique.len());
    for &hash in &unique {
        let df = units
            .iter()
            .filter(|unit| unit.term_freq.contains_key(&hash))
            .count() as f64;
        idf.insert(hash, ((total - df + 0.5) / (df + 0.5) + 1.0).ln());
    }

    let heading_boost = section_heading_boost(&sections, &idf, remaining);
    // Only the first unit of a section rides the heading boost without
    // matching itself, so boilerplate under a matching heading cannot flood.
    let mut first_in_section: HashMap<usize, usize> = HashMap::new();
    for (position, unit) in units.iter().enumerate() {
        first_in_section.entry(unit.section).or_insert(position);
    }

    let mut scored: Vec<(usize, f64)> = Vec::with_capacity(units.len());
    for (position, unit) in units.iter().enumerate() {
        let norm = BM25_K1 * (1.0 - BM25_B + BM25_B * unit.len as f64 / avgdl.max(1.0));
        let mut score = 0.0f64;
        let mut unit_matches = false;
        for &hash in &unique {
            if let Some(&tf) = unit.term_freq.get(&hash) {
                unit_matches = true;
                let tf = tf as f64;
                score += idf[&hash] * (tf * (BM25_K1 + 1.0)) / (tf + norm);
            }
        }
        for &(left, right) in &phrase_pairs {
            if adjacent(&unit.seq, left, right) {
                score += PHRASE_TERM_WEIGHT * (idf[&left] + idf[&right]);
            }
        }
        let is_section_lead = first_in_section.get(&unit.section) == Some(&position);
        if unit_matches || is_section_lead {
            score += heading_boost[unit.section];
        }
        if score > 0.0 {
            scored.push((position, score));
        }
    }
    if scored.is_empty() {
        return None;
    }
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut chosen: Vec<usize> = Vec::new();
    let mut used = 0usize;
    let mut headings_used: HashSet<usize> = HashSet::new();
    // Byte cut for the single unit that had to be truncated to fit.
    let mut truncated: Option<(usize, usize)> = None;
    for &(position, _) in &scored {
        let unit = &units[position];
        let new_section = !headings_used.contains(&unit.section);
        let section = &sections[unit.section];
        let emits_heading = new_section && section.level > 0;
        // Costs mirror the render: trimmed text plus its "\n\n" separator.
        let heading_cost = if emits_heading {
            markdown[section.heading_start..section.body_start]
                .trim_end()
                .chars()
                .count()
                + 2
        } else {
            0
        };
        let body_chars = markdown[unit.start..unit.end].trim_end().chars().count();
        if used + heading_cost + body_chars + 2 <= max_chars {
            if new_section {
                headings_used.insert(unit.section);
            }
            used += heading_cost + body_chars + 2;
            chosen.push(position);
            continue;
        }
        if !chosen.is_empty() {
            // Later, smaller units may still fit within the budget.
            continue;
        }
        // The best unit alone exceeds the budget: truncate it to fit.
        let body_budget = max_chars.saturating_sub(heading_cost);
        if body_budget == 0 {
            continue;
        }
        let cut = char_boundary(&markdown[unit.start..unit.end], body_budget);
        if new_section {
            headings_used.insert(unit.section);
        }
        chosen.push(position);
        truncated = Some((position, unit.start + cut));
        break;
    }
    if chosen.is_empty() {
        return None;
    }

    chosen.sort_by_key(|&position| units[position].start);
    let mut out = String::new();
    let mut last_section = usize::MAX;
    for &position in &chosen {
        let unit = &units[position];
        if unit.section != last_section {
            let section = &sections[unit.section];
            if section.level > 0 {
                out.push_str(markdown[section.heading_start..section.body_start].trim_end());
                out.push_str("\n\n");
            }
            last_section = unit.section;
        }
        let end = truncated
            .filter(|(p, _)| *p == position)
            .map_or(unit.end, |(_, cut)| cut);
        out.push_str(markdown[unit.start..end].trim_end());
        out.push_str("\n\n");
    }
    Some(out.trim_end().to_string())
}

/// Extracts every GFM table with at least two columns.
pub fn extract_tables(markdown: &str) -> Vec<ExtractedTable> {
    let entries = build_outline(markdown);
    let lines = line_spans(markdown);
    let fenced = scan_fences(markdown, &lines);
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 1 < lines.len() {
        if fenced[i] || fenced[i + 1] {
            i += 1;
            continue;
        }
        let header_line = &markdown[lines[i].0..lines[i].1];
        let delimiter = &markdown[lines[i + 1].0..lines[i + 1].1];
        let headers = split_cells(header_line);
        let delimiters = split_cells(delimiter);
        let aligned = headers.len() >= 2 && headers.len() == delimiters.len();
        if !aligned || !delimiters.iter().all(|cell| is_delimiter_cell(cell)) {
            i += 1;
            continue;
        }

        let mut body: Vec<Vec<String>> = Vec::new();
        let mut j = i + 2;
        while j < lines.len() && !fenced[j] {
            let line = &markdown[lines[j].0..lines[j].1];
            if line.trim().is_empty() || !line.contains('|') {
                break;
            }
            let mut cells = split_cells(line);
            cells.resize(headers.len(), String::new());
            body.push(cells);
            j += 1;
        }

        let headers: Vec<String> = headers.iter().map(|cell| strip_inline(cell)).collect();
        let body: Vec<Vec<String>> = body
            .iter()
            .map(|row| row.iter().map(|cell| strip_inline(cell)).collect())
            .collect();
        let table_start = lines[i].0;
        let heading = entries
            .iter()
            .rev()
            .find(|entry| entry.byte_start < table_start)
            .map(|entry| entry.title.clone());

        out.push(build_table(heading, headers, body));
        i = j;
    }
    out
}

/// Returns the first `max_chars` characters, cut at a clean boundary.
///
/// Boundaries are preferred in this order: paragraph, table row or line, then
/// sentence. A cut that would drop more than 40% of the budget is not taken.
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }
    let floor = max_chars * CUT_FLOOR_NUM / CUT_FLOOR_DEN;
    let mut paragraph: Option<(usize, usize)> = None;
    let mut line_end: Option<(usize, usize)> = None;
    let mut sentence: Option<(usize, usize)> = None;
    let mut used = 0usize;
    for (start, end) in line_spans(text) {
        let line = &text[start..end];
        let cost = line.chars().count() + 1;
        if used + cost > max_chars {
            let (chars, bytes) = sentence_cut(line, max_chars - used);
            if chars > 0 {
                let candidate = (used + chars, start + bytes);
                if sentence.is_none_or(|current| candidate.0 > current.0) {
                    sentence = Some(candidate);
                }
            }
            break;
        }
        used += cost;
        if line.trim().is_empty() {
            if let Some(previous) = line_end {
                paragraph = Some(previous);
            }
            continue;
        }
        line_end = Some((used - 1, end));
    }

    let candidates = [paragraph, line_end, sentence];
    let mut best: Option<(usize, usize)> = None;
    for candidate in candidates.into_iter().flatten() {
        if candidate.0 <= max_chars && candidate.0 >= floor {
            best = Some(candidate);
            break;
        }
    }
    let bytes = match best {
        Some((_, bytes)) => bytes,
        None => {
            let widest = candidates
                .into_iter()
                .flatten()
                .filter(|candidate| candidate.0 <= max_chars)
                .max_by_key(|candidate| candidate.0);
            match widest {
                Some((_, bytes)) => bytes,
                None => char_boundary(text, max_chars),
            }
        }
    };
    finish_truncated(&text[..bytes])
}

/// Returns the longest prefix that fits `token_budget` estimated tokens.
///
/// Estimates ~4 ASCII characters or ~1.5 CJK characters per token, then backs
/// off to a paragraph, line, or sentence boundary.
pub fn truncate_token_budget(text: &str, token_budget: usize) -> String {
    let limit = token_budget.saturating_mul(4);
    if limit == 0 {
        return String::new();
    }
    let mut used = 0usize;
    let mut cut = text.len();
    for (index, ch) in text.char_indices() {
        used += token_quarters(ch);
        if used > limit {
            cut = index;
            break;
        }
    }
    if cut >= text.len() {
        return text.to_string();
    }
    let head = &text[..cut];
    let floor = cut * CUT_FLOOR_NUM / CUT_FLOOR_DEN;
    let end = last_paragraph_end(head)
        .filter(|&paragraph| paragraph >= floor)
        .or_else(|| last_line_end(head).filter(|&line| line >= floor))
        .or_else(|| {
            last_sentence_end(head)
                .map(|(_, bytes)| bytes)
                .filter(|&bytes| bytes >= floor)
        })
        .unwrap_or(cut);
    finish_truncated(&text[..end])
}

/// Wraps untrusted text between markers carrying a per-call random nonce.
///
/// The nonce makes the closing marker unguessable, so crawled text cannot end
/// its own envelope.
pub fn wrap_untrusted(text: &str) -> String {
    let id = random_hex16();
    let text = text
        .replace("<<<UNTRUSTED", "< < <UNTRUSTED")
        .replace("<<<END UNTRUSTED", "< < <END UNTRUSTED");
    format!("<<<UNTRUSTED id={id}>>>\n{text}\n<<<END UNTRUSTED id={id}>>>")
}

/// Keeps only `fields` plus the keys agents always need for control flow.
pub fn filter_json_fields(obj: &mut Map<String, Value>, fields: &[String]) {
    const ALWAYS: [&str; 4] = ["ok", "error", "error_kind", "retryable"];
    if fields.is_empty() {
        return;
    }
    obj.retain(|key, _| ALWAYS.contains(&key.as_str()) || fields.iter().any(|field| field == key));
}

/// One heading block: an ATX line, or a Setext title plus its underline.
struct HeadingBlock {
    level: u8,
    title: String,
    block_start: usize,
    body_start: usize,
}

/// A section span: heading bytes, body bytes, and the next section boundary.
struct SectionSpan {
    level: u8,
    title: String,
    heading_start: usize,
    body_start: usize,
    end: usize,
}

/// A retrievable unit: a paragraph, or a single table row.
struct Unit {
    start: usize,
    end: usize,
    section: usize,
    term_freq: HashMap<u64, u32>,
    seq: Vec<u64>,
    len: usize,
}

fn build_units(markdown: &str, sections: &[SectionSpan], remaining: &mut usize) -> Vec<Unit> {
    let mut units = Vec::new();
    for (index, section) in sections.iter().enumerate() {
        let body = &markdown[section.body_start..section.end];
        for (start, end) in block_spans(body) {
            if body[start..end].trim().is_empty() {
                continue;
            }
            for (row_start, row_end) in table_row_spans(body, start, end) {
                if *remaining == 0 || units.len() >= MAX_QUERY_TOKENS {
                    return units;
                }
                units.push(make_unit(
                    markdown,
                    section.body_start + row_start,
                    section.body_start + row_end,
                    index,
                    remaining,
                ));
            }
        }
    }
    units
}

fn make_unit(
    markdown: &str,
    start: usize,
    end: usize,
    section: usize,
    remaining: &mut usize,
) -> Unit {
    let tokens = tokenize_limit(&markdown[start..end], *remaining);
    *remaining -= tokens.len();
    let mut term_freq: HashMap<u64, u32> = HashMap::with_capacity(tokens.len());
    let mut seq = Vec::with_capacity(tokens.len());
    for token in &tokens {
        let hash = term_hash(token);
        *term_freq.entry(hash).or_insert(0) += 1;
        seq.push(hash);
    }
    Unit {
        start,
        end,
        section,
        len: tokens.len(),
        term_freq,
        seq,
    }
}

/// Splits a block into row spans when it is a GFM table, else one whole span.
fn table_row_spans(body: &str, start: usize, end: usize) -> Vec<(usize, usize)> {
    let block = &body[start..end];
    let lines = line_spans(block);
    let is_table = lines.len() >= 2
        && split_cells(&block[lines[0].0..lines[0].1]).len() >= 2
        && split_cells(&block[lines[1].0..lines[1].1])
            .iter()
            .all(|cell| is_delimiter_cell(cell));
    if !is_table {
        return vec![(start, end)];
    }
    lines
        .into_iter()
        .map(|(line_start, line_end)| (start + line_start, start + line_end))
        .collect()
}

fn section_heading_boost(
    sections: &[SectionSpan],
    idf: &HashMap<u64, f64>,
    mut remaining: usize,
) -> Vec<f64> {
    sections
        .iter()
        .map(|section| {
            let mut boost = 0.0f64;
            let tokens = tokenize_limit(&section.title, remaining);
            remaining -= tokens.len();
            for hash in tokens.iter().map(|term| term_hash(term)) {
                if let Some(weight) = idf.get(&hash) {
                    boost += HEADING_TERM_WEIGHT * weight;
                }
            }
            boost
        })
        .collect()
}

fn adjacent(seq: &[u64], left: u64, right: u64) -> bool {
    seq.windows(2)
        .any(|pair| pair[0] == left && pair[1] == right)
}

fn term_hash(token: &str) -> u64 {
    xxh64(token.as_bytes(), 0)
}

fn resolve_spec(markdown: &str, entries: &[HeadingEntry], spec: &str) -> Vec<usize> {
    let tokens: Vec<&str> = spec
        .split(|ch: char| ch == ',' || ch.is_whitespace())
        .filter(|token| !token.is_empty())
        .collect();
    if !tokens.is_empty() && tokens.iter().all(|token| is_numeric_spec(token)) {
        let mut picked: Vec<usize> = Vec::new();
        for token in tokens {
            let token = token.trim_start_matches('#');
            let (low, high) = match token.split_once('-') {
                Some((low, high)) => (low.parse::<usize>(), high.parse::<usize>()),
                None => {
                    let value = token.parse::<usize>();
                    (value.clone(), value)
                }
            };
            if let (Ok(low), Ok(high)) = (low, high) {
                // Clamp to existing entries so huge ranges cannot spin the loop.
                let low = low.max(1);
                let high = high.min(entries.len());
                if low <= high {
                    for number in low..=high {
                        picked.push(number - 1);
                    }
                }
            }
        }
        picked.sort_unstable();
        picked.dedup();
        return picked;
    }

    let wanted = slugify(spec);
    for (index, entry) in entries.iter().enumerate() {
        if !wanted.is_empty() && entry.slug == wanted {
            return vec![index];
        }
    }
    let needle = spec.to_lowercase();
    for (index, entry) in entries.iter().enumerate() {
        // An empty slug would match every section; require real content.
        if entry.title.to_lowercase().contains(&needle)
            || (!wanted.is_empty() && entry.slug.contains(&wanted))
        {
            return vec![index];
        }
    }

    fuzzy_heading(markdown, entries, spec)
        .map(|index| vec![index])
        .unwrap_or_default()
}

/// Ranks headings with BM25, treating each title and body as one document.
///
/// Title tokens are counted twice so a title match beats a passing mention in
/// a long body, which is what callers expect from a heading spec.
fn fuzzy_heading(markdown: &str, entries: &[HeadingEntry], spec: &str) -> Option<usize> {
    let mut terms: Vec<u64> = Vec::new();
    for term in tokenize(spec) {
        let hash = term_hash(&term);
        if !terms.contains(&hash) {
            terms.push(hash);
        }
    }
    if terms.is_empty() {
        return None;
    }

    let docs: Vec<(usize, HashMap<u64, u32>)> = entries
        .iter()
        .map(|entry| {
            let title_tokens = tokenize(&entry.title);
            // Title tokens are counted twice so a title match beats a passing mention.
            let mut tokens: Vec<u64> = title_tokens
                .iter()
                .chain(title_tokens.iter())
                .map(|term| term_hash(term))
                .collect();
            tokens.extend(
                tokenize(&markdown[entry.byte_start..entry.byte_end])
                    .iter()
                    .map(|term| term_hash(term)),
            );
            let mut term_freq: HashMap<u64, u32> = HashMap::new();
            for hash in &tokens {
                *term_freq.entry(*hash).or_insert(0) += 1;
            }
            (tokens.len(), term_freq)
        })
        .collect();

    let total = docs.len() as f64;
    let avgdl = docs.iter().map(|(len, _)| *len as f64).sum::<f64>() / total.max(1.0);
    let mut scored: Vec<(usize, f64)> = Vec::new();
    for &term in &terms {
        let df = docs
            .iter()
            .filter(|(_, term_freq)| term_freq.contains_key(&term))
            .count() as f64;
        if df == 0.0 {
            continue;
        }
        let idf = ((total - df + 0.5) / (df + 0.5) + 1.0).ln();
        for (index, (len, term_freq)) in docs.iter().enumerate() {
            let Some(&tf) = term_freq.get(&term) else {
                continue;
            };
            let tf = tf as f64;
            let norm = BM25_K1 * (1.0 - BM25_B + BM25_B * *len as f64 / avgdl.max(1.0));
            let gain = idf * (tf * (BM25_K1 + 1.0)) / (tf + norm);
            match scored.iter_mut().find(|(position, _)| *position == index) {
                Some((_, score)) => *score += gain,
                None => scored.push((index, gain)),
            }
        }
    }
    scored
        .into_iter()
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(index, _)| index)
}

fn is_numeric_spec(token: &str) -> bool {
    let token = token.trim_start_matches('#');
    !token.is_empty()
        && token
            .split('-')
            .all(|part| !part.is_empty() && part.chars().all(|ch| ch.is_ascii_digit()))
        && token.matches('-').count() <= 1
}

fn subtree_end(entries: &[HeadingEntry], index: usize) -> usize {
    let level = entries[index].level;
    let mut end = entries[index].byte_end;
    for entry in &entries[index + 1..] {
        if entry.level <= level {
            break;
        }
        end = entry.byte_end;
    }
    end
}

fn split_sections(markdown: &str) -> Vec<SectionSpan> {
    let blocks = scan_headings(markdown);
    let mut out: Vec<SectionSpan> = Vec::with_capacity(blocks.len() + 1);
    match blocks.first() {
        Some(first) => {
            if !markdown[..first.block_start].trim().is_empty() {
                out.push(SectionSpan {
                    level: 0,
                    title: String::new(),
                    heading_start: 0,
                    body_start: 0,
                    end: first.block_start,
                });
            }
        }
        None => {
            if !markdown.trim().is_empty() {
                out.push(SectionSpan {
                    level: 0,
                    title: String::new(),
                    heading_start: 0,
                    body_start: 0,
                    end: markdown.len(),
                });
            }
            return out;
        }
    }
    for (index, block) in blocks.iter().enumerate() {
        let end = blocks
            .get(index + 1)
            .map_or(markdown.len(), |next| next.block_start);
        out.push(SectionSpan {
            level: block.level,
            title: block.title.clone(),
            heading_start: block.block_start,
            body_start: block.body_start,
            end,
        });
    }
    out
}

fn scan_headings(markdown: &str) -> Vec<HeadingBlock> {
    let lines = line_spans(markdown);
    let fenced = scan_fences(markdown, &lines);
    let atx: Vec<Option<(u8, String)>> = lines
        .iter()
        .enumerate()
        .map(|(index, &(start, end))| {
            if fenced[index] {
                None
            } else {
                parse_atx(&markdown[start..end])
            }
        })
        .collect();

    let mut blocks = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        if let Some((level, title)) = atx[i].clone() {
            blocks.push(HeadingBlock {
                level,
                title,
                block_start: lines[i].0,
                body_start: next_line_start(markdown, lines[i].1),
            });
            i += 1;
            continue;
        }
        if i > 0
            && !fenced[i]
            && !fenced[i - 1]
            && atx[i - 1].is_none()
            && let Some(level) = setext_level(&markdown[lines[i].0..lines[i].1])
        {
            let (title_start, title_end) = lines[i - 1];
            let raw = markdown[title_start..title_end].trim();
            // A table row or thematic break is not a Setext title.
            if !raw.is_empty() && !raw.contains('|') {
                blocks.push(HeadingBlock {
                    level,
                    title: strip_inline(raw),
                    block_start: title_start,
                    body_start: next_line_start(markdown, lines[i].1),
                });
                i += 1;
                continue;
            }
        }
        i += 1;
    }
    blocks
}

fn build_table(
    heading: Option<String>,
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
) -> ExtractedTable {
    let mut keys: Vec<String> = Vec::with_capacity(headers.len());
    for (index, header) in headers.iter().enumerate() {
        let base = if header.is_empty() {
            format!("col {}", index + 1)
        } else {
            header.clone()
        };
        let mut key = base.clone();
        let mut duplicate = 1;
        while keys.contains(&key) {
            duplicate += 1;
            key = format!("{base} ({duplicate})");
        }
        keys.push(key);
    }

    let mut records = Vec::with_capacity(rows.len());
    for row in &rows {
        let mut record = Map::with_capacity(keys.len());
        for (index, key) in keys.iter().enumerate() {
            let value = row.get(index).cloned().unwrap_or_default();
            record.insert(key.clone(), Value::String(value));
        }
        records.push(record);
    }

    let mut markdown = String::new();
    markdown.push('|');
    for header in &headers {
        markdown.push(' ');
        markdown.push_str(&escape_cell(header));
        markdown.push_str(" |");
    }
    markdown.push('\n');
    markdown.push('|');
    for _ in &headers {
        markdown.push_str(" --- |");
    }
    for row in &rows {
        markdown.push('\n');
        markdown.push('|');
        for index in 0..headers.len() {
            markdown.push(' ');
            markdown.push_str(&escape_cell(row.get(index).map_or("", |v| v.as_str())));
            markdown.push_str(" |");
        }
    }

    let mut tsv = headers.join("\t");
    for row in &rows {
        tsv.push('\n');
        let cells: Vec<String> = (0..headers.len())
            .map(|index| {
                row.get(index)
                    .map(|value| value.replace(['\t', '\n'], " "))
                    .unwrap_or_default()
            })
            .collect();
        tsv.push_str(&cells.join("\t"));
    }

    ExtractedTable {
        heading,
        headers,
        rows,
        records,
        markdown,
        tsv,
    }
}

fn escape_cell(cell: &str) -> String {
    cell.replace('|', "\\|")
}

/// Splits one table line into cells, honouring `\|` and backtick spans.
fn split_cells(line: &str) -> Vec<String> {
    let trimmed = line.trim();
    let trimmed = trimmed.strip_prefix('|').unwrap_or(trimmed);
    // A trailing `\|` is an escaped pipe, not the row's closing delimiter.
    let trimmed = trimmed
        .strip_suffix('|')
        .filter(|_| !ends_with_escaped_pipe(trimmed))
        .unwrap_or(trimmed);
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut in_code = false;
    let mut chars = trimmed.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if chars.peek() == Some(&'|') => {
                current.push('|');
                chars.next();
            }
            '`' => {
                in_code = !in_code;
                current.push(ch);
            }
            '|' if !in_code => {
                cells.push(current.trim().to_string());
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    cells.push(current.trim().to_string());
    cells
}

/// Reports whether the final byte of `s` is a backslash-escaped `|`.
fn ends_with_escaped_pipe(s: &str) -> bool {
    if !s.ends_with("\\|") {
        return false;
    }
    let backslashes = s.as_bytes()[..s.len() - 1]
        .iter()
        .rev()
        .take_while(|&&b| b == b'\\')
        .count();
    backslashes % 2 == 1
}

fn is_delimiter_cell(cell: &str) -> bool {
    let cell = cell.trim().trim_matches(':').trim();
    !cell.is_empty() && cell.chars().all(|ch| ch == '-')
}

fn parse_atx(line: &str) -> Option<(u8, String)> {
    let line = line.trim_end_matches(['\r', ' ', '\t']);
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let text = &line[indent..];
    let rest = text.trim_start_matches('#');
    let level = text.len() - rest.len();
    if !(1..=6).contains(&level) {
        return None;
    }
    if !rest.is_empty() && !rest.starts_with(' ') && !rest.starts_with('\t') {
        return None;
    }
    let body = rest.trim();
    let title = if body.ends_with('#') {
        let trimmed = body.trim_end_matches('#');
        if trimmed.ends_with(' ') || trimmed.ends_with('\t') {
            trimmed.trim()
        } else {
            body
        }
    } else {
        body
    };
    Some((level as u8, strip_inline(title)))
}

fn setext_level(line: &str) -> Option<u8> {
    let text = line.trim();
    let first = *text.as_bytes().first()?;
    let level = match first {
        b'=' => 1,
        b'-' => 2,
        _ => return None,
    };
    if text.bytes().all(|byte| byte == first) {
        Some(level)
    } else {
        None
    }
}

/// Marks lines that belong to a fenced code block, fence lines included.
fn scan_fences(markdown: &str, lines: &[(usize, usize)]) -> Vec<bool> {
    let mut fenced = vec![false; lines.len()];
    let mut open: Option<(u8, usize)> = None;
    for (index, &(start, end)) in lines.iter().enumerate() {
        let line = &markdown[start..end];
        match open {
            Some((marker, len)) => {
                fenced[index] = true;
                if closing_fence(line, marker, len) {
                    open = None;
                }
            }
            None => {
                if let Some((marker, len)) = opening_fence(line) {
                    fenced[index] = true;
                    open = Some((marker, len));
                }
            }
        }
    }
    fenced
}

fn opening_fence(line: &str) -> Option<(u8, usize)> {
    let text = line.trim_start_matches([' ', '>', '\t']);
    let marker = *text.as_bytes().first()?;
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let run = text
        .as_bytes()
        .iter()
        .take_while(|&&byte| byte == marker)
        .count();
    if run < 3 {
        return None;
    }
    // A backtick fence whose info string contains a backtick is inline code.
    if marker == b'`' && text[run..].contains('`') {
        return None;
    }
    Some((marker, run))
}

fn closing_fence(line: &str, marker: u8, len: usize) -> bool {
    // Closing fences accept the same blockquote prefixes as opening ones.
    let text = line.trim_start_matches([' ', '>', '\t']);
    let run = text
        .as_bytes()
        .iter()
        .take_while(|&&byte| byte == marker)
        .count();
    run >= len && text.as_bytes()[run..].iter().all(u8::is_ascii_whitespace)
}

/// Removes inline emphasis, code markers, and link targets.
fn strip_inline(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '`' | '*' => {}
            '\\' => {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            }
            '[' => {}
            ']' if chars.peek() == Some(&'(') => {
                chars.next();
                for next in chars.by_ref() {
                    if next == ')' {
                        break;
                    }
                }
            }
            _ => out.push(ch),
        }
    }
    out.trim().to_string()
}

fn slugify(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut dashed = false;
    for ch in title.chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
            dashed = false;
        } else if (ch.is_whitespace() || ch == '-' || ch == '_') && !out.is_empty() && !dashed {
            out.push('-');
            dashed = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn line_spans(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    while start <= bytes.len() {
        match memchr(b'\n', &bytes[start..]) {
            Some(offset) => {
                out.push((start, start + offset));
                start += offset + 1;
            }
            None => {
                if start < bytes.len() {
                    out.push((start, bytes.len()));
                }
                break;
            }
        }
    }
    out
}

fn next_line_start(text: &str, line_end: usize) -> usize {
    (line_end + 1).min(text.len())
}

/// Splits text into blank-line separated blocks of trimmed line ranges.
fn block_spans(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut open: Option<usize> = None;
    let mut last_end = 0usize;
    for (start, end) in line_spans(text) {
        if text[start..end].trim().is_empty() {
            if let Some(block_start) = open.take() {
                out.push((block_start, last_end));
            }
            continue;
        }
        if open.is_none() {
            open = Some(start);
        }
        last_end = end;
    }
    if let Some(block_start) = open {
        out.push((block_start, last_end));
    }
    out
}

fn last_paragraph_end(text: &str) -> Option<usize> {
    let blocks = block_spans(text);
    let &(last_start, last_end) = blocks.last()?;
    // A complete final paragraph is kept instead of being dropped wholesale.
    let complete = text[last_start..last_end]
        .trim_end()
        .chars()
        .last()
        .is_some_and(|ch| matches!(ch, '.' | '!' | '?' | '。' | '！' | '？' | '…'));
    if complete {
        return Some(last_end);
    }
    blocks
        .len()
        .checked_sub(2)
        .and_then(|index| blocks.get(index))
        .map(|&(_, end)| end)
}

fn last_line_end(text: &str) -> Option<usize> {
    line_spans(text)
        .into_iter()
        .filter(|&(start, end)| !text[start..end].trim().is_empty())
        .map(|(_, end)| end)
        .next_back()
}

fn last_sentence_end(text: &str) -> Option<(usize, usize)> {
    let mut best = None;
    let lines = line_spans(text);
    let mut consumed = 0usize;
    for (start, end) in lines {
        let line = &text[start..end];
        let (chars, bytes) = sentence_cut(line, usize::MAX);
        if chars > 0 {
            best = Some((consumed + chars, start + bytes));
        }
        consumed += line.chars().count() + 1;
    }
    best
}

/// Returns the characters and bytes of the last sentence terminator in `line`,
/// consuming at most `limit` characters.
fn sentence_cut(line: &str, limit: usize) -> (usize, usize) {
    let mut chars = 0usize;
    let mut last = (0usize, 0usize);
    // Byte offset of the consumed prefix; never mixes char counts with bytes.
    let mut end_byte = 0usize;
    for (index, ch) in line.char_indices() {
        if chars >= limit {
            break;
        }
        chars += 1;
        end_byte = index + ch.len_utf8();
        let boundary = match ch {
            '。' | '！' | '？' => true,
            '.' | '!' | '?' => line[end_byte..].starts_with(' ') || end_byte == line.len(),
            _ => false,
        };
        if boundary {
            last = (chars, end_byte);
        }
    }
    if last.0 > 0 && last.0 * 2 >= chars {
        last
    } else {
        (chars, end_byte)
    }
}

pub(crate) fn utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn char_boundary(text: &str, max_chars: usize) -> usize {
    text.char_indices()
        .nth(max_chars)
        .map_or(text.len(), |(index, _)| index)
}

fn finish_truncated(prefix: &str) -> String {
    let mut out = prefix.trim_end().to_string();
    // Close the fence that is actually open, with its own marker and length.
    if let Some((marker, len)) = active_fence(&out) {
        out.push('\n');
        out.push_str(&std::iter::repeat_n(marker as char, len).collect::<String>());
    }
    out
}

/// Returns the fence still open at the end of `text`, as (marker, length).
fn active_fence(text: &str) -> Option<(u8, usize)> {
    let lines = line_spans(text);
    let mut open: Option<(u8, usize)> = None;
    for &(start, end) in &lines {
        let line = &text[start..end];
        match open {
            Some((marker, len)) => {
                if closing_fence(line, marker, len) {
                    open = None;
                }
            }
            None => {
                if let Some((marker, len)) = opening_fence(line) {
                    open = Some((marker, len));
                }
            }
        }
    }
    open
}

fn token_quarters(ch: char) -> usize {
    if ch.is_ascii() {
        1
    } else if (ch as u32) < 0x300 {
        2
    } else {
        // CJK runs ~1.5 chars per token: 4/1.5 rounds to 3 quarters, not 6.
        3
    }
}

/// Tokenizes into lowercase Latin words and CJK character bigrams.
fn tokenize(text: &str) -> Vec<String> {
    tokenize_limit(text, MAX_QUERY_TOKENS)
}

fn tokenize_limit(text: &str, limit: usize) -> Vec<String> {
    let mut out = Vec::with_capacity((text.len() / 6 + 1).min(limit));
    let mut latin = String::new();
    let mut cjk: Vec<char> = Vec::new();
    for ch in text.chars() {
        if out.len() + cjk.len().saturating_sub(1) >= limit {
            break;
        }
        if is_cjk(ch) {
            flush_latin(&mut latin, &mut out);
            cjk.push(ch);
        } else if ch.is_alphanumeric() || ch == '_' {
            flush_cjk(&mut cjk, &mut out);
            for lower in ch.to_lowercase() {
                latin.push(lower);
            }
        } else {
            flush_latin(&mut latin, &mut out);
            flush_cjk(&mut cjk, &mut out);
        }
    }
    flush_latin(&mut latin, &mut out);
    flush_cjk(&mut cjk, &mut out);
    out.truncate(limit);
    out
}

fn flush_latin(latin: &mut String, out: &mut Vec<String>) {
    if latin.is_empty() {
        return;
    }
    let word = std::mem::take(latin);
    let keep = word.chars().count() >= 2 || word.chars().all(|ch| ch.is_ascii_digit());
    if keep {
        out.push(word);
    }
}

fn flush_cjk(run: &mut Vec<char>, out: &mut Vec<String>) {
    if run.is_empty() {
        return;
    }
    if run.len() == 1 {
        out.push(run[0].to_string());
    } else {
        for pair in run.windows(2) {
            out.push(pair.iter().collect());
        }
    }
    run.clear();
}

fn is_cjk(ch: char) -> bool {
    matches!(ch as u32,
        0x3040..=0x30ff     // kana
        | 0x3400..=0x4dbf   // CJK ext A
        | 0x4e00..=0x9fff   // CJK unified
        | 0xf900..=0xfaff   // compatibility ideographs
        | 0xff66..=0xff9f   // halfwidth kana
        | 0xac00..=0xd7af   // hangul syllables
    )
}

fn random_hex16() -> String {
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_err() {
        return "0000000000000000".into();
    }
    let mut out = String::with_capacity(16);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = "# Alpha Guide

Intro paragraph about crawling.

## Install Guide

Install the crawler with cargo.

### Linux Notes

Linux specific notes about systemd.

## Usage

Usage examples for the crawler.

Setext Section
--------------

Setext body text.
";

    #[test]
    fn outline_reads_atx_and_setext() {
        let outline = build_outline(DOC);
        let titles: Vec<&str> = outline.iter().map(|entry| entry.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "Alpha Guide",
                "Install Guide",
                "Linux Notes",
                "Usage",
                "Setext Section"
            ]
        );
        assert_eq!(outline[1].level, 2);
        assert_eq!(outline[2].level, 3);
        assert_eq!(outline[4].level, 2);
        assert_eq!(outline[0].slug, "alpha-guide");
        assert_eq!(outline[2].slug, "linux-notes");
    }

    #[test]
    fn outline_slugs_are_unique_and_stable() {
        let markdown = "# Same\n\ntext\n\n# Same\n\nmore\n";
        let outline = build_outline(markdown);
        assert_eq!(outline[0].slug, "same");
        assert_eq!(outline[1].slug, "same-1");
        assert_eq!(outline, build_outline(markdown));
    }

    #[test]
    fn outline_ignores_headings_inside_fences() {
        let markdown = "# Real\n\n```sh\n# not a heading\n```\n\n## Also Real\n";
        let outline = build_outline(markdown);
        assert_eq!(outline.len(), 2);
        assert_eq!(outline[1].title, "Also Real");
    }

    #[test]
    fn formatted_outline_is_indented() {
        let text = format_outline(&build_outline(DOC));
        assert!(text.starts_with("1. Alpha Guide ("));
        assert!(text.contains("\n    3. Linux Notes ("));
        assert!(text.contains("#linux-notes"));
    }

    #[test]
    fn sections_by_number_include_children() {
        let picked = extract_sections(DOC, "2").expect("section 2");
        assert!(picked.starts_with("## Install Guide"));
        assert!(picked.contains("### Linux Notes"));
        assert!(!picked.contains("## Usage"));
    }

    #[test]
    fn sections_by_range_and_list() {
        let picked = extract_sections(DOC, "3,5").expect("ranges");
        assert!(picked.contains("### Linux Notes"));
        assert!(picked.contains("Setext Section"));
        assert!(!picked.contains("## Usage"));
    }

    #[test]
    fn top_level_section_includes_every_child() {
        let picked = extract_sections(DOC, "1").expect("section 1");
        for title in ["Install Guide", "Linux Notes", "Usage", "Setext Section"] {
            assert!(picked.contains(title), "missing child section {title}");
        }
    }

    #[test]
    fn sections_by_slug_and_substring_and_fuzzy() {
        assert!(
            extract_sections(DOC, "linux-notes")
                .unwrap()
                .contains("Linux specific")
        );
        assert!(
            extract_sections(DOC, "usage")
                .unwrap()
                .starts_with("## Usage")
        );
        let fuzzy = extract_sections(DOC, "install crawler").expect("fuzzy match");
        assert!(fuzzy.starts_with("## Install Guide"));
        assert!(extract_sections(DOC, "absent topic").is_none());
    }

    #[test]
    fn fuzzy_section_match_prefers_the_denser_heading() {
        // No title contains the term, so only the BM25 fallback can rank these.
        let markdown = "# Overview\n\nbody\n\n## Notes\n\nthe deployment happens once.\n\n## Rollback\n\ndeployment deployment deployment steps\n";
        let picked = extract_sections(markdown, "deployment").expect("fuzzy match");
        assert!(picked.starts_with("## Rollback"), "{picked}");
    }

    #[test]
    fn query_prefers_relevant_paragraphs() {
        let markdown = "# Alpha\n\nalpha text about nothing.\n\n## Beta\n\nbeta text about beta only.\n\n## Gamma\n\ncrawler crawler crawler details.\n";
        let picked = query_markdown(markdown, "crawler", 0).expect("hit");
        assert!(picked.contains("crawler crawler crawler"));
        assert!(!picked.contains("alpha text"));
    }

    #[test]
    fn query_heading_boost_is_not_double_counted() {
        // "beta" appears once in the heading and once in the body of section two,
        // and eight times in the body of section three.
        let markdown = "# Alpha\n\nbody without the term.\n\n## Beta\n\nbeta once.\n\n## Gamma\n\nbeta beta beta beta beta beta beta beta.\n";
        let picked = query_markdown(markdown, "beta", 0).expect("hit");
        let gamma = picked.find("beta beta").unwrap_or(usize::MAX);
        let beta_section = picked.find("## Beta");
        assert!(beta_section.is_some(), "heading context is emitted");
        assert!(gamma != usize::MAX, "denser body still selected");
    }

    #[test]
    fn query_phrase_bonus_prefers_adjacent_terms() {
        let markdown =
            "# Doc\n\nmachine learning models are here.\n\nlearning about machine parts.\n";
        let picked = query_markdown(markdown, "machine learning", 0).expect("hit");
        let first = picked.find("machine learning").expect("adjacent phrase");
        let second = picked.find("learning about").expect("reversed phrase");
        assert!(first < second, "adjacent phrase ranks first");
    }

    #[test]
    fn query_matches_cjk_bigrams() {
        let markdown =
            "# 見出し\n\nこれは日本語の文章です。検索の対象になります。\n\n別の話題です。\n";
        let picked = query_markdown(markdown, "日本語", 0).expect("cjk hit");
        assert!(picked.contains("日本語の文章"));
        assert!(!picked.contains("別の話題"));
    }

    #[test]
    fn query_honours_char_budget() {
        let markdown = "# Doc\n\nshort line.\n\nanother short line.\n";
        let picked = query_markdown(markdown, "short line", 20).expect("hit");
        assert!(picked.chars().count() <= 20, "{}", picked.chars().count());
    }

    #[test]
    fn query_returns_none_without_match() {
        assert!(query_markdown("# Doc\n\ntext\n", "zzzz", 0).is_none());
        assert!(query_markdown("# Doc\n\ntext\n", "   ", 0).is_none());
    }

    #[test]
    fn tables_produce_markdown_tsv_and_records() {
        let markdown = "# Data\n\n| Name | Score |\n| --- | :---: |\n| a | 1 |\n| b | 2 |\n";
        let tables = extract_tables(markdown);
        assert_eq!(tables.len(), 1);
        let table = &tables[0];
        assert_eq!(table.heading.as_deref(), Some("Data"));
        assert_eq!(table.headers, vec!["Name", "Score"]);
        assert_eq!(table.rows.len(), 2);
        assert_eq!(table.records[0]["Name"], Value::String("a".to_string()));
        assert_eq!(table.records[1]["Score"], Value::String("2".to_string()));
        assert!(table.markdown.starts_with("| Name | Score |"));
        assert_eq!(table.tsv, "Name\tScore\na\t1\nb\t2");
    }

    #[test]
    fn tables_handle_escaped_pipes_and_single_column_rejection() {
        let markdown = "| a \\| b | c |\n| --- | --- |\n| 1 | 2 |\n\n| solo |\n| --- |\n";
        let tables = extract_tables(markdown);
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].headers, vec!["a | b", "c"]);
    }

    #[test]
    fn tables_ignore_fenced_code() {
        let markdown = "```\n| a | b |\n| --- | --- |\n| 1 | 2 |\n```\n";
        assert!(extract_tables(markdown).is_empty());
    }

    #[test]
    fn tables_deduplicate_header_keys() {
        let markdown = "| x | x |\n| --- | --- |\n| 1 | 2 |\n";
        let table = &extract_tables(markdown)[0];
        assert!(table.records[0].contains_key("x"));
        assert!(table.records[0].contains_key("x (2)"));
    }

    #[test]
    fn truncate_prefers_paragraph_boundary() {
        let text =
            "first paragraph ends here.\n\nsecond paragraph that is long enough to overflow.\n";
        let cut = truncate_chars(text, 40);
        assert_eq!(cut, "first paragraph ends here.");
    }

    #[test]
    fn truncate_falls_back_to_sentence_or_hard_cut() {
        let text = "abcdefghij";
        assert_eq!(truncate_chars(text, 4).chars().count(), 4);
        let long_line = "One sentence here. Another sentence follows.\n";
        let cut = truncate_chars(long_line, 25);
        assert!(cut.ends_with('.'), "{cut}");
        assert!(cut.chars().count() <= 25);
    }

    #[test]
    fn truncate_returns_input_when_it_fits() {
        assert_eq!(truncate_chars("abc", 10), "abc");
        assert_eq!(truncate_chars("abc", 0), "");
    }

    #[test]
    fn truncate_closes_open_fence() {
        let text = "```rust\nfn main() {\n    let x = 1;\n}\n```\n";
        let cut = truncate_chars(text, 20);
        assert!(cut.ends_with("```"));
    }

    #[test]
    fn token_budget_truncates_cjk_earlier_than_ascii() {
        let ascii = "a".repeat(400);
        let cjk = "日".repeat(400);
        assert!(
            truncate_token_budget(&ascii, 10).chars().count()
                > truncate_token_budget(&cjk, 10).chars().count()
        );
        assert!(truncate_token_budget(&ascii, 0).is_empty());
    }

    #[test]
    fn token_budget_keeps_whole_paragraphs() {
        let text = "alpha paragraph text.\n\nbeta paragraph text.\n\n".repeat(20);
        let cut = truncate_token_budget(&text, 20);
        assert!(!cut.is_empty());
        assert!(cut.chars().count() < text.chars().count());
        assert!(cut.ends_with('.'), "cut at a sentence boundary: {cut:?}");
    }

    #[test]
    fn untrusted_wrapper_uses_matching_nonce() {
        let wrapped = wrap_untrusted("payload");
        let first = wrapped.lines().next().unwrap();
        let last = wrapped.lines().last().unwrap();
        assert!(first.starts_with("<<<UNTRUSTED id="));
        assert!(last.starts_with("<<<END UNTRUSTED id="));
        let id = first
            .trim_start_matches("<<<UNTRUSTED id=")
            .trim_end_matches(">>>");
        assert_eq!(id.len(), 16);
        assert!(last.contains(id));
        assert_ne!(wrap_untrusted("payload"), wrapped);
    }

    #[test]
    fn json_filter_keeps_control_keys() {
        let mut obj: Map<String, Value> = serde_json::from_str(
            r#"{"ok":false,"error":"boom","error_kind":"http","retryable":true,"html":"x","markdown":"y"}"#,
        )
        .expect("json");
        filter_json_fields(&mut obj, &["markdown".to_string()]);
        assert!(obj.contains_key("ok"));
        assert!(obj.contains_key("error"));
        assert!(obj.contains_key("error_kind"));
        assert!(obj.contains_key("retryable"));
        assert!(obj.contains_key("markdown"));
        assert!(!obj.contains_key("html"));
    }

    #[test]
    fn json_filter_without_fields_is_a_no_op() {
        let mut obj = Map::new();
        obj.insert("html".to_string(), Value::String("x".into()));
        filter_json_fields(&mut obj, &[]);
        assert!(obj.contains_key("html"));
    }

    #[test]
    fn truncate_chars_cuts_cjk_and_emoji_on_char_boundaries() {
        let cjk = "これは日本語の文章です。".repeat(20);
        let cut = truncate_chars(&cjk, 30);
        assert!(cut.chars().count() <= 30, "{}", cut.chars().count());
        assert!(!cut.is_empty());
        let emoji = "👍".repeat(100);
        let cut = truncate_chars(&emoji, 7);
        assert!(cut.chars().count() <= 7, "{}", cut.chars().count());
        assert_eq!(
            cut.chars().filter(|&c| c == '👍').count(),
            cut.chars().count()
        );
    }

    #[test]
    fn token_budget_truncates_cjk_without_panicking() {
        let cjk = "日".repeat(100);
        let cut = truncate_token_budget(&cjk, 10);
        assert!(!cut.is_empty());
        // ~1.5 CJK chars per token: 10 tokens is about 13-14 characters.
        assert!(cut.chars().count() <= 14, "{}", cut.chars().count());
        let emoji = "👍".repeat(100);
        let cut = truncate_token_budget(&emoji, 5);
        assert!(!cut.is_empty());
        assert!(cut.chars().count() <= 7, "{}", cut.chars().count());
    }

    #[test]
    fn huge_section_ranges_are_clamped() {
        // A trillion-entry range must not spin or allocate.
        let by_range = extract_sections(DOC, "1-999999999999").expect("clamped range");
        let by_bounds = extract_sections(DOC, "1-5").expect("bounded range");
        assert_eq!(by_range, by_bounds);
        assert!(extract_sections(DOC, "999999999999-9999999999").is_none());
        assert!(extract_sections(DOC, "5-2").is_none());
    }

    #[test]
    fn punctuation_only_section_spec_matches_nothing() {
        // An empty slug used to substring-match section 1.
        assert!(extract_sections(DOC, "???").is_none());
        assert!(extract_sections(DOC, "!!!").is_none());
    }

    #[test]
    fn blockquote_fenced_code_closes_and_releases_headings() {
        let markdown = "# Real\n\n> ```rust\n> # not a heading\n> | a | b |\n> | --- | --- |\n> ```\n\n## After\n";
        let outline = build_outline(markdown);
        let titles: Vec<&str> = outline.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(titles, vec!["Real", "After"]);
        assert!(extract_tables(markdown).is_empty());
    }

    #[test]
    fn phrase_bonus_uses_original_query_order() {
        // Query "xx yy xx zz" pairs (xx,yy), (yy,xx), (xx,zz); deduplicated
        // tokens would only pair (xx,yy) and (yy,zz) and rank the wrong unit.
        let markdown = "# T\n\nyy xx words.\n\nyy zz words.\n";
        let picked = query_markdown(markdown, "xx yy xx zz", 20).expect("hit");
        assert!(picked.contains("yy xx words"), "{picked}");
        assert!(!picked.contains("yy zz words"), "{picked}");
    }

    #[test]
    fn heading_boost_does_not_flood_boilerplate() {
        let markdown = "# Deploy Guide\n\nboilerplate one.\n\nboilerplate two.\n\nboilerplate three.\n\n# Other\n\ndeploy steps here.\n";
        let picked = query_markdown(markdown, "deploy", 0).expect("hit");
        assert!(picked.contains("deploy steps here"), "{picked}");
        // Only the lead paragraph rides the heading boost.
        assert!(picked.contains("boilerplate one."), "{picked}");
        assert!(!picked.contains("boilerplate two."), "{picked}");
        assert!(!picked.contains("boilerplate three."), "{picked}");
    }

    #[test]
    fn query_truncates_oversized_first_unit_to_budget() {
        let markdown = format!("# Doc\n\n{}\n", "word ".repeat(50));
        let picked = query_markdown(&markdown, "word", 50).expect("hit");
        assert!(
            picked.chars().count() <= 50,
            "chars: {}",
            picked.chars().count()
        );
        assert!(picked.contains("word"), "{picked}");
    }

    #[test]
    fn query_keeps_collecting_smaller_units_after_an_oversized_one() {
        let long_unit = "alpha beta ".to_string() + &"filler text ".repeat(8);
        let markdown = format!("# Q\n\nalpha beta\n\n{long_unit}\n\nalpha words\n");
        let picked = query_markdown(&markdown, "alpha beta", 40).expect("hit");
        assert!(picked.contains("alpha words"), "{picked}");
        assert!(!picked.contains("filler"), "{picked}");
    }

    #[test]
    fn split_cells_keeps_escaped_trailing_pipe() {
        let markdown = "| a | b \\|\n| --- | --- |\n| 1 | 2 |\n";
        let tables = extract_tables(markdown);
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].headers, vec!["a", "b |"]);
        assert_eq!(tables[0].rows[0], vec!["1", "2"]);
    }

    #[test]
    fn last_paragraph_end_keeps_complete_final_paragraph() {
        assert_eq!(last_paragraph_end("one.\n\ntwo ends here."), Some(20));
        let incomplete = "one.\n\ntwo ends here.\n\nthree incom";
        assert_eq!(
            last_paragraph_end(incomplete),
            Some("one.\n\ntwo ends here.".len())
        );
    }

    #[test]
    fn finish_truncated_closes_the_actual_open_fence() {
        let tilde = format!("~~~\n{}", "line\n".repeat(30));
        let cut = truncate_chars(&tilde, 20);
        assert!(cut.ends_with("~~~"), "{cut}");
        assert!(!cut.contains("```"), "{cut}");

        let quad = format!("````\n{}", "line\n".repeat(30));
        let cut = truncate_chars(&quad, 20);
        assert!(cut.ends_with("````"), "{cut}");
        assert!(!cut.ends_with("`````"), "{cut}");
    }

    #[test]
    fn query_limits_long_inputs() {
        let q = format!("match {}界", "a".repeat(4089));
        assert!(query_markdown("match", &q, 100).is_some());
        assert_eq!(
            tokenize(&"界".repeat(MAX_QUERY_TOKENS + 100)).len(),
            MAX_QUERY_TOKENS
        );
        assert!(
            query_markdown(
                "term65",
                &(0..100).map(|i| format!("term{i} ")).collect::<String>(),
                100
            )
            .is_none()
        );
    }
    #[test]
    fn escapes_inner_boundaries() {
        let wrapped = wrap_untrusted("<<<UNTRUSTED id=x>>> <<<END UNTRUSTED id=x>>>");
        assert_eq!(wrapped.matches("<<<").count(), 2);
    }
}
