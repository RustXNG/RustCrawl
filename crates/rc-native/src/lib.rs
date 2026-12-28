//! Safe Rust bindings to the zero-DOM C11 + x86_64 AVX2/FMA/BMI1/POPCNT engine.
//!
//! All `unsafe` FFI code in RustCrawl lives exclusively in this crate.

use std::sync::OnceLock;

mod fallback;
use fallback::{raw_close, scalar_parse_html, skip_nested};

/// Output of the single-pass zero-DOM HTML→Markdown + metadata + links parser.
#[derive(Debug, Clone, Default)]
pub struct ParsedHtml {
    pub markdown: String,
    pub title: String,
    pub description: String,
    pub canonical: String,
    pub base_href: String,
    pub language: String,
    pub author: String,
    pub published: String,
    pub modified: String,
    pub image: String,
    pub robots: String,
    pub meta_refresh: String,
    pub links: Vec<(bool, String)>,
    pub json_ld: Vec<String>,
    pub feeds: Vec<String>,
    pub alternates: Vec<(String, String)>,
    pub site_name: String,
    pub og_type: String,
    pub og_url: String,
    pub section: String,
    pub tag_count: u64,
    pub anchor_count: u64,
    pub script_count: u64,
    pub script_bytes: u64,
    pub text_bytes: u64,
    pub link_text_bytes: u64,
    pub max_tag_attrs: u64,
    pub has_spa_root: bool,
    pub has_json_ld: bool,
    pub has_main_tag: bool,
    pub noindex: bool,
    pub nofollow: bool,
    pub truncated: bool,
}

impl ParsedHtml {
    pub fn looks_like_spa(&self) -> bool {
        let tiny_text = self.text_bytes < 400;
        let script_heavy =
            self.script_count >= 2 && self.script_bytes > self.text_bytes.saturating_mul(2);
        (self.has_spa_root && tiny_text)
            || (self.text_bytes < 160 && self.script_count >= 3 && script_heavy)
    }

    pub fn link_density(&self) -> f32 {
        if self.text_bytes == 0 {
            0.0
        } else {
            (self.link_text_bytes as f32 / self.text_bytes as f32).clamp(0.0, 1.0)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelCaps {
    pub compiled_native: bool,
    pub avx2_fma: bool,
    pub popcnt: bool,
    pub bmi1: bool,
    pub bmi2: bool,
}

pub fn caps() -> KernelCaps {
    static CAPS: OnceLock<KernelCaps> = OnceLock::new();
    *CAPS.get_or_init(|| {
        #[cfg(target_arch = "x86_64")]
        let (avx2_fma, popcnt, bmi1, bmi2) = (
            std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma"),
            std::arch::is_x86_feature_detected!("popcnt"),
            std::arch::is_x86_feature_detected!("bmi1"),
            std::arch::is_x86_feature_detected!("bmi2"),
        );
        #[cfg(not(target_arch = "x86_64"))]
        let (avx2_fma, popcnt, bmi1, bmi2) = (false, false, false, false);
        KernelCaps {
            compiled_native: cfg!(rc_has_native_kernels),
            avx2_fma,
            popcnt,
            bmi1,
            bmi2,
        }
    })
}

#[inline]
pub fn native_active() -> bool {
    let c = caps();
    // Only the x86_64 build contains instructions that need runtime detection.
    c.compiled_native
        && (cfg!(target_arch = "aarch64") || (c.avx2_fma && c.popcnt && c.bmi1 && c.bmi2))
}

#[cfg(rc_has_native_kernels)]
mod ffi {
    #[repr(C)]
    pub(crate) struct RcBuf {
        pub data: *mut u8,
        pub len: usize,
        pub cap: usize,
        pub limit: usize,
        pub truncated: i32,
    }

    #[repr(C)]
    #[derive(Default)]
    pub(crate) struct RcDoc {
        pub markdown: RcBuf,
        pub title: RcBuf,
        pub description: RcBuf,
        pub canonical: RcBuf,
        pub base_href: RcBuf,
        pub language: RcBuf,
        pub author: RcBuf,
        pub published: RcBuf,
        pub modified: RcBuf,
        pub image: RcBuf,
        pub robots: RcBuf,
        pub meta_refresh: RcBuf,
        pub links: RcBuf,
        pub json_ld: RcBuf,
        pub feeds: RcBuf,
        pub alternates: RcBuf,
        pub site_name: RcBuf,
        pub og_type: RcBuf,
        pub og_url: RcBuf,
        pub section: RcBuf,
        pub tag_count: u64,
        pub anchor_count: u64,
        pub script_count: u64,
        pub script_bytes: u64,
        pub text_bytes: u64,
        pub link_text_bytes: u64,
        pub max_tag_attrs: u64,
        pub has_spa_root: u8,
        pub has_json_ld: u8,
        pub has_main_tag: u8,
        pub noindex: u8,
        pub nofollow: u8,
        pub capture_truncated: u8,
    }

    // Mirrors the `_Static_assert`s in md_engine.h.
    const _: () = assert!(size_of::<RcBuf>() == 40 && align_of::<RcBuf>() == 8);
    const _: () = assert!(size_of::<RcDoc>() == 864 && align_of::<RcDoc>() == 8);

    impl Default for RcBuf {
        fn default() -> Self {
            Self {
                data: std::ptr::null_mut(),
                len: 0,
                cap: 0,
                limit: 0,
                truncated: 0,
            }
        }
    }

    pub(crate) struct DocGuard(pub RcDoc);

    impl Drop for DocGuard {
        fn drop(&mut self) {
            // SAFETY: `rc_doc_free` handles NULL buffers safely and runs exactly once.
            unsafe { rc_doc_free(&mut self.0) };
        }
    }

    fn buf_as_bytes(b: &RcBuf) -> &[u8] {
        if b.data.is_null() || b.len == 0 {
            return &[];
        }
        // SAFETY: `b.data` is valid for `b.len` initialized bytes until `DocGuard` drops.
        unsafe { std::slice::from_raw_parts(b.data, b.len) }
    }

    pub(crate) fn buf_as_str(b: &RcBuf) -> std::borrow::Cow<'_, str> {
        let bytes = buf_as_bytes(b);
        // Whole-slice validation is cheaper than the chunked lossy walk for valid output.
        std::str::from_utf8(bytes).map_or_else(
            |_| String::from_utf8_lossy(bytes),
            std::borrow::Cow::Borrowed,
        )
    }

    pub(crate) fn buf_to_string(b: &RcBuf) -> String {
        buf_as_str(b).into_owned()
    }

    unsafe extern "C" {
        pub(crate) fn rc_asm_scan_marks(buf: *const u8, len: usize) -> u32;
        pub(crate) fn rc_asm_weigh_utf8(buf: *const u8, len: usize, chars: *mut usize) -> u64;
        pub(crate) fn rc_asm_word_count(buf: *const u8, len: usize) -> usize;
        pub(crate) fn rc_asm_find_byte(buf: *const u8, len: usize, needle: u8) -> usize;
        pub(crate) fn rc_asm_find_html_delim(buf: *const u8, len: usize) -> usize;
        pub(crate) fn rc_asm_find_text_break(buf: *const u8, len: usize) -> usize;
        pub(crate) fn rc_asm_find_json_escape(buf: *const u8, len: usize) -> usize;
        pub(crate) fn rc_asm_find_prose_special(buf: *const u8, len: usize) -> usize;
        pub(crate) fn rc_asm_ascii_lower(src: *const u8, len: usize, dst: *mut u8);
        pub(crate) fn rc_asm_dot_f32(a: *const f32, b: *const f32, n: usize) -> f32;
        pub(crate) fn rc_asm_norm2_f32(a: *const f32, n: usize) -> f32;
        pub(crate) fn rc_c_xxh64(buf: *const u8, len: usize, seed: u64) -> u64;
        pub(crate) fn rc_c_simhash64(buf: *const u8, len: usize) -> u64;
        pub(crate) fn rc_c_strip_html_fast(
            src: *const u8,
            src_len: usize,
            dst: *mut u8,
            dst_cap: usize,
            out_len: *mut usize,
        ) -> i32;
        pub(crate) fn rc_doc_parse_html(
            html: *const u8,
            len: usize,
            only_main: i32,
            max_md_bytes: usize,
            out: *mut RcDoc,
        ) -> i32;
        pub(crate) fn rc_doc_parse_html_text(
            html: *const u8,
            len: usize,
            only_main: i32,
            max_md_bytes: usize,
            out: *mut RcDoc,
        ) -> i32;
        pub(crate) fn rc_doc_free(doc: *mut RcDoc);
    }
}

/// Parses HTML into Markdown, metadata, links, JSON-LD, and SPA stats in a single O(N) pass.
pub fn parse_html_to_doc(
    html: &str,
    only_main: bool,
    max_md_bytes: usize,
) -> Result<ParsedHtml, &'static str> {
    parse_document(html, only_main, max_md_bytes, false)
}

/// Like [`parse_html_to_doc`], but `markdown` holds plain text.
pub fn parse_html_to_text(
    html: &str,
    only_main: bool,
    max_bytes: usize,
) -> Result<ParsedHtml, &'static str> {
    parse_document(html, only_main, max_bytes, true)
}

fn parse_document(
    html: &str,
    only_main: bool,
    max_md_bytes: usize,
    plain_text: bool,
) -> Result<ParsedHtml, &'static str> {
    #[cfg(rc_has_native_kernels)]
    if native_active() {
        let parse = if plain_text {
            ffi::rc_doc_parse_html_text
        } else {
            ffi::rc_doc_parse_html
        };
        let mut guard = ffi::DocGuard(ffi::RcDoc::default());
        // SAFETY: `html` is valid for `html.len()` bytes; `guard` frees all buffers on drop.
        let rc = unsafe {
            parse(
                html.as_ptr(),
                html.len(),
                i32::from(only_main),
                max_md_bytes,
                &mut guard.0,
            )
        };
        if rc != 0 {
            return Err("HTML tag exceeds maximum attribute limit (256)");
        }
        let d = &guard.0;
        let links_raw = ffi::buf_as_str(&d.links);
        let mut links = Vec::with_capacity(links_raw.bytes().filter(|&b| b == b'\n').count());
        for line in links_raw.lines() {
            if let Some((nf, href)) = line.split_once('\t') {
                links.push((nf == "1", href.to_string()));
            }
        }
        let json_ld_raw = ffi::buf_as_str(&d.json_ld);
        let json_ld = json_ld_raw
            .split('\x1e')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let feeds_raw = ffi::buf_as_str(&d.feeds);
        let feeds = feeds_raw
            .lines()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let alt_raw = ffi::buf_as_str(&d.alternates);
        let alternates = alt_raw
            .lines()
            .filter_map(|line| {
                let (lang, href) = line.split_once('\t')?;
                Some((lang.to_string(), href.to_string()))
            })
            .collect();

        return Ok(ParsedHtml {
            markdown: ffi::buf_to_string(&d.markdown),
            title: ffi::buf_to_string(&d.title),
            description: ffi::buf_to_string(&d.description),
            canonical: ffi::buf_to_string(&d.canonical),
            base_href: ffi::buf_to_string(&d.base_href),
            language: ffi::buf_to_string(&d.language),
            author: ffi::buf_to_string(&d.author),
            published: ffi::buf_to_string(&d.published),
            modified: ffi::buf_to_string(&d.modified),
            image: ffi::buf_to_string(&d.image),
            robots: ffi::buf_to_string(&d.robots),
            meta_refresh: ffi::buf_to_string(&d.meta_refresh),
            links,
            json_ld,
            feeds,
            alternates,
            site_name: ffi::buf_to_string(&d.site_name),
            og_type: ffi::buf_to_string(&d.og_type),
            og_url: ffi::buf_to_string(&d.og_url),
            section: ffi::buf_to_string(&d.section),
            tag_count: d.tag_count,
            anchor_count: d.anchor_count,
            script_count: d.script_count,
            script_bytes: d.script_bytes,
            text_bytes: d.text_bytes,
            link_text_bytes: d.link_text_bytes,
            max_tag_attrs: d.max_tag_attrs,
            has_spa_root: d.has_spa_root != 0,
            has_json_ld: d.has_json_ld != 0,
            has_main_tag: d.has_main_tag != 0,
            noindex: d.noindex != 0,
            nofollow: d.nofollow != 0,
            truncated: d.capture_truncated != 0
                || [
                    &d.markdown,
                    &d.title,
                    &d.description,
                    &d.canonical,
                    &d.base_href,
                    &d.language,
                    &d.author,
                    &d.published,
                    &d.modified,
                    &d.image,
                    &d.robots,
                    &d.meta_refresh,
                    &d.links,
                    &d.json_ld,
                    &d.feeds,
                    &d.alternates,
                    &d.site_name,
                    &d.og_type,
                    &d.og_url,
                    &d.section,
                ]
                .iter()
                .any(|b| b.truncated != 0),
        });
    }
    scalar_parse_html(html, only_main, max_md_bytes, plain_text)
}

/// Strips HTML to normalized plain text without constructing a Markdown tree.
pub fn strip_html_fast(html: &str, max_bytes: usize) -> (String, bool) {
    #[cfg(rc_has_native_kernels)]
    if native_active() {
        let cap = max_bytes.min(html.len().saturating_add(16));
        let mut dst = Vec::with_capacity(cap);
        let mut out_len = 0usize;
        // SAFETY: `dst` has `cap` writable spare bytes and `out_len` is valid.
        let rc = unsafe {
            ffi::rc_c_strip_html_fast(
                html.as_ptr(),
                html.len(),
                dst.as_mut_ptr(),
                cap,
                &mut out_len,
            )
        };
        let written = out_len.min(cap);
        // SAFETY: `rc_c_strip_html_fast` initialized `0..written` in `dst`.
        unsafe { dst.set_len(written) };
        let text = String::from_utf8(dst)
            .unwrap_or_else(|e| String::from_utf8_lossy(&e.into_bytes()).into_owned());
        return (text, rc != 0);
    }
    scalar_strip_html(html, max_bytes)
}

/// Converts `bytes` into a `String` using SIMD UTF-8 validation.
pub fn vec_into_utf8(bytes: Vec<u8>) -> Result<String, Vec<u8>> {
    if simdutf8::basic::from_utf8(&bytes).is_ok() {
        // SAFETY: `simdutf8::basic::from_utf8` verified valid UTF-8 across the full slice.
        Ok(unsafe { String::from_utf8_unchecked(bytes) })
    } else {
        Err(bytes)
    }
}

#[inline]
pub fn find_byte(buf: &[u8], needle: u8) -> usize {
    #[cfg(rc_has_native_kernels)]
    if native_active() {
        // SAFETY: `buf` is valid for `buf.len()` bytes.
        return unsafe { ffi::rc_asm_find_byte(buf.as_ptr(), buf.len(), needle) };
    }
    buf.iter().position(|&b| b == needle).unwrap_or(buf.len())
}

#[inline]
pub fn find_html_delim(buf: &[u8]) -> usize {
    #[cfg(rc_has_native_kernels)]
    if native_active() {
        // SAFETY: `buf` is valid for `buf.len()` bytes.
        return unsafe { ffi::rc_asm_find_html_delim(buf.as_ptr(), buf.len()) };
    }
    buf.iter()
        .position(|&b| matches!(b, b'<' | b'>' | b'&' | 0))
        .unwrap_or(buf.len())
}

#[inline]
pub fn find_text_break(buf: &[u8]) -> usize {
    #[cfg(rc_has_native_kernels)]
    if native_active() {
        // SAFETY: `buf` is valid for `buf.len()` bytes.
        return unsafe { ffi::rc_asm_find_text_break(buf.as_ptr(), buf.len()) };
    }
    buf.iter()
        .position(|&b| matches!(b, b'<' | b'&' | 0))
        .unwrap_or(buf.len())
}

/// Returns the index of the first byte in `buf` that requires JSON escaping.
#[inline]
pub fn find_json_escape(buf: &[u8]) -> usize {
    #[cfg(rc_has_native_kernels)]
    if native_active() {
        // SAFETY: `buf` is valid for `buf.len()` bytes.
        return unsafe { ffi::rc_asm_find_json_escape(buf.as_ptr(), buf.len()) };
    }
    fallback::find_json_escape(buf)
}

#[inline]
pub fn find_prose_special(buf: &[u8]) -> usize {
    #[cfg(rc_has_native_kernels)]
    if native_active() {
        // SAFETY: `buf` is valid for `buf.len()` bytes.
        return unsafe { ffi::rc_asm_find_prose_special(buf.as_ptr(), buf.len()) };
    }
    scalar::find_prose_special(buf)
}

/// Below this length the FFI and feature-check overhead outweighs SIMD.
#[cfg(rc_has_native_kernels)]
const MIN_FFI_LOWER_LEN: usize = 64;

#[inline]
pub fn ascii_lower_into(src: &[u8], dst: &mut [u8]) {
    assert!(dst.len() >= src.len(), "dst buffer smaller than src");
    #[cfg(rc_has_native_kernels)]
    if src.len() >= MIN_FFI_LOWER_LEN && native_active() {
        // SAFETY: `src` is valid for `src.len()` bytes and `dst` is valid for `src.len()` writable bytes.
        unsafe { ffi::rc_asm_ascii_lower(src.as_ptr(), src.len(), dst.as_mut_ptr()) };
        return;
    }
    let dst = &mut dst[..src.len()];
    dst.copy_from_slice(src);
    dst.make_ascii_lowercase();
}

#[inline]
pub fn ascii_lower_in_place(buf: &mut [u8]) {
    #[cfg(rc_has_native_kernels)]
    if buf.len() >= MIN_FFI_LOWER_LEN && native_active() {
        let len = buf.len();
        let ptr = buf.as_mut_ptr();
        // SAFETY: byte-independent loop supports in-place operation.
        unsafe { ffi::rc_asm_ascii_lower(ptr, len, ptr) };
        return;
    }
    buf.make_ascii_lowercase();
}

#[inline]
pub fn hamming64(a: u64, b: u64) -> u32 {
    // Not worth an FFI call: the dispatch costs more than the popcount.
    (a ^ b).count_ones()
}

#[inline]
pub(crate) fn xxh64_with(buf: &[u8], seed: u64, native: bool) -> u64 {
    #[cfg(rc_has_native_kernels)]
    if native {
        // SAFETY: `buf` is valid for `buf.len()` bytes.
        return unsafe { ffi::rc_c_xxh64(buf.as_ptr(), buf.len(), seed) };
    }
    let _ = native;
    scalar_xxh64(buf, seed)
}

#[inline]
pub fn xxh64(buf: &[u8], seed: u64) -> u64 {
    xxh64_with(buf, seed, native_active())
}

#[inline]
pub fn simhash64(buf: &[u8]) -> u64 {
    #[cfg(rc_has_native_kernels)]
    if native_active() {
        // SAFETY: `buf` is valid for `buf.len()` bytes.
        return unsafe { ffi::rc_c_simhash64(buf.as_ptr(), buf.len()) };
    }
    scalar_simhash64(buf)
}

#[inline]
pub fn dot_f32(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    #[cfg(rc_has_native_kernels)]
    if native_active() {
        // SAFETY: both pointers are valid for `n` floats.
        return unsafe { ffi::rc_asm_dot_f32(a.as_ptr(), b.as_ptr(), n) };
    }
    a[..n].iter().zip(&b[..n]).map(|(x, y)| x * y).sum()
}

#[inline]
pub fn norm2_f32(a: &[f32]) -> f32 {
    #[cfg(rc_has_native_kernels)]
    if native_active() {
        // SAFETY: pointer is valid for `a.len()` floats.
        return unsafe { ffi::rc_asm_norm2_f32(a.as_ptr(), a.len()) };
    }
    a.iter().map(|x| x * x).sum()
}

/// Scalar baselines exposed for `rustcrawl bench`.
pub mod scalar {
    use super::*;

    pub fn find_byte(buf: &[u8], needle: u8) -> usize {
        buf.iter().position(|&b| b == needle).unwrap_or(buf.len())
    }
    pub fn find_text_break(buf: &[u8]) -> usize {
        buf.iter()
            .position(|&b| matches!(b, b'<' | b'&' | 0))
            .unwrap_or(buf.len())
    }
    pub fn find_json_escape(buf: &[u8]) -> usize {
        fallback::find_json_escape(buf)
    }
    pub fn find_prose_special(buf: &[u8]) -> usize {
        buf.iter()
            .position(|&b| matches!(b, b' ' | b'\n' | b'\t' | b'\r' | b'\x0c' | b'|'))
            .unwrap_or(buf.len())
    }
    pub fn ascii_lower(src: &[u8], dst: &mut [u8]) {
        for (o, &b) in dst.iter_mut().zip(src.iter()) {
            *o = if b.is_ascii_uppercase() { b | 0x20 } else { b };
        }
    }
    pub fn xxh64(buf: &[u8], seed: u64) -> u64 {
        scalar_xxh64(buf, seed)
    }
    pub fn simhash64(buf: &[u8]) -> u64 {
        scalar_simhash64(buf)
    }
    pub fn strip_html(html: &str, max_bytes: usize) -> (String, bool) {
        scalar_strip_html(html, max_bytes)
    }
    pub fn dot_f32(a: &[f32], b: &[f32]) -> f32 {
        a.iter().zip(b).map(|(x, y)| x * y).sum()
    }
}

/// Computes the same fingerprint as `rc_c_simhash64`, so hashes stay portable.
fn scalar_simhash64(buf: &[u8]) -> u64 {
    const SEED: u64 = 0x51A7_A540;
    const MAX_TOKEN: usize = 64;
    let is_sep = |b: u8| b <= 0x20 || b",.;:!?()[]{}\"'/\\|<>=+*".contains(&b);
    // Bit-sliced counters: plane `k` holds bit `k` of all 64 per-bit counts.
    let mut planes = [0u64; 48];
    let mut features = 0u64;
    let mut add_hash = |h: u64| {
        let mut carry = h;
        for plane in &mut planes {
            if carry == 0 {
                break;
            }
            let next = *plane & carry;
            *plane ^= carry;
            carry = next;
        }
        features += 1;
    };
    let mut i = 0;
    while i < buf.len() {
        let start = i;
        if buf[i] >= 0x80 {
            while i < buf.len() && buf[i] >= 0x80 {
                i += 1;
            }
            let run = &buf[start..i];
            // Longer CJK runs advance one 3-byte character at a time.
            let step = if run.len() > 6 { 3 } else { 1 };
            for trigram in run.windows(3).step_by(step) {
                let x = (u64::from(trigram[0])
                    | (u64::from(trigram[1]) << 8)
                    | (u64::from(trigram[2]) << 16))
                    ^ SEED;
                let x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                let x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                add_hash(x ^ (x >> 31));
            }
        } else if is_sep(buf[i]) {
            i += 1;
        } else {
            while i < buf.len() && buf[i] < 0x80 && !is_sep(buf[i]) {
                i += 1;
            }
            let raw = &buf[start..i.min(start + MAX_TOKEN)];
            if raw.len() >= 2 {
                // Stack buffer keeps the per-token path allocation-free.
                let mut token = [0u8; MAX_TOKEN];
                let token = &mut token[..raw.len()];
                token.copy_from_slice(raw);
                token.make_ascii_lowercase();
                add_hash(scalar_xxh64(token, SEED));
            }
        }
    }
    if features == 0 {
        return scalar_xxh64(buf, 0);
    }
    (0..64).fold(0, |out, bit| {
        let ones = planes
            .iter()
            .enumerate()
            .fold(0u64, |n, (k, plane)| n | (((plane >> bit) & 1) << k));
        out | (u64::from(ones > features / 2) << bit)
    })
}

fn scalar_xxh64(buf: &[u8], seed: u64) -> u64 {
    const P1: u64 = 0x9E37_79B1_85EB_CA87;
    const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
    const P3: u64 = 0x1656_67B1_9E37_79F9;
    const P4: u64 = 0x85EB_CA77_C2B2_AE63;
    const P5: u64 = 0x27D4_EB2F_1656_67C5;
    let round = |acc: u64, inp: u64| {
        acc.wrapping_add(inp.wrapping_mul(P2))
            .rotate_left(31)
            .wrapping_mul(P1)
    };
    let read64 = |i: usize| u64::from_le_bytes(buf[i..i + 8].try_into().unwrap());
    let read32 = |i: usize| u32::from_le_bytes(buf[i..i + 4].try_into().unwrap());
    let len = buf.len();
    let mut i = 0;
    let mut h = if len >= 32 {
        let mut v1 = seed.wrapping_add(P1).wrapping_add(P2);
        let mut v2 = seed.wrapping_add(P2);
        let mut v3 = seed;
        let mut v4 = seed.wrapping_sub(P1);
        while i + 32 <= len {
            v1 = round(v1, read64(i));
            v2 = round(v2, read64(i + 8));
            v3 = round(v3, read64(i + 16));
            v4 = round(v4, read64(i + 24));
            i += 32;
        }
        let mut h = v1
            .rotate_left(1)
            .wrapping_add(v2.rotate_left(7))
            .wrapping_add(v3.rotate_left(12))
            .wrapping_add(v4.rotate_left(18));
        for v in [v1, v2, v3, v4] {
            h ^= round(0, v);
            h = h.wrapping_mul(P1).wrapping_add(P4);
        }
        h
    } else {
        seed.wrapping_add(P5)
    };
    h = h.wrapping_add(len as u64);
    while i + 8 <= len {
        h ^= round(0, read64(i));
        h = h.rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
        i += 8;
    }
    if i + 4 <= len {
        h ^= (read32(i) as u64).wrapping_mul(P1);
        h = h.rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
        i += 4;
    }
    while i < len {
        h ^= (buf[i] as u64).wrapping_mul(P5);
        h = h.rotate_left(11).wrapping_mul(P1);
        i += 1;
    }
    h ^= h >> 33;
    h = h.wrapping_mul(P2);
    h ^= h >> 29;
    h = h.wrapping_mul(P3);
    h ^= h >> 32;
    h
}

const NAMED_ENTITIES: [(&str, char); 34] = [
    ("amp", '&'),
    ("lt", '<'),
    ("gt", '>'),
    ("quot", '"'),
    ("apos", '\''),
    ("nbsp", ' '),
    ("mdash", '—'),
    ("ndash", '–'),
    ("hellip", '…'),
    ("copy", '©'),
    ("reg", '®'),
    ("trade", '™'),
    ("laquo", '«'),
    ("raquo", '»'),
    ("lsquo", '‘'),
    ("rsquo", '’'),
    ("ldquo", '“'),
    ("rdquo", '”'),
    ("times", '×'),
    ("divide", '÷'),
    ("plusmn", '±'),
    ("euro", '€'),
    ("pound", '£'),
    ("yen", '¥'),
    ("cent", '¢'),
    ("bull", '•'),
    ("middot", '·'),
    ("larr", '←'),
    ("uarr", '↑'),
    ("rarr", '→'),
    ("darr", '↓'),
    ("deg", '°'),
    ("sect", '§'),
    ("para", '¶'),
];

/// HTML5 maps numeric C1 references through Windows-1252.
const CP1252_C1: [u16; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x008D, 0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178,
];

fn is_html_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
}

/// Decodes the reference at `src[0] == b'&'`, returning it and the bytes used.
fn scalar_entity(src: &[u8]) -> (char, usize) {
    let literal = ('&', 1);
    let end = src
        .iter()
        .take(16)
        .skip(1)
        .position(|&b| matches!(b, b';' | b'&' | b'<') || is_html_ws(b));
    let Some(semi) = end.map(|i| i + 1).filter(|&i| src[i] == b';') else {
        return literal;
    };
    let name = &src[1..semi];
    if name.len() >= 2 && name[0] == b'#' {
        let hex = matches!(name[1], b'x' | b'X');
        let base = if hex { 16 } else { 10 };
        let digits = &name[if hex { 2 } else { 1 }..];
        let value = digits.iter().try_fold(0u32, |cp, &b| {
            let d = char::from(b).to_digit(base)?;
            // Saturate above the Unicode range so later digits cannot wrap back.
            Some(if cp <= 0x10_FFFF { cp * base + d } else { cp })
        });
        if let Some(mut cp) = value.filter(|_| !digits.is_empty()) {
            if cp == 0 {
                cp = 0xFFFD;
            } else if (0x80..=0x9F).contains(&cp) {
                cp = u32::from(CP1252_C1[(cp - 0x80) as usize]);
            }
            return (char::from_u32(cp).unwrap_or('\u{FFFD}'), semi + 1);
        }
    }
    NAMED_ENTITIES
        .iter()
        .find(|(n, _)| n.as_bytes() == name)
        .map_or(literal, |&(_, c)| (c, semi + 1))
}

#[derive(Default)]
struct StripOut {
    buf: Vec<u8>,
    cap: usize,
    pending_space: bool,
    pending_nl: u8,
    truncated: bool,
}

impl StripOut {
    fn put(&mut self, b: u8, keep_nl: bool) {
        if self.truncated {
            return;
        }
        if is_html_ws(b) {
            if b == b'\n' && keep_nl {
                self.pending_nl = (self.pending_nl + 1).min(2);
            } else {
                self.pending_space = true;
            }
            return;
        }
        let sep: &[u8] = match (self.buf.is_empty(), self.pending_nl, self.pending_space) {
            (true, ..) | (false, 0, false) => b"",
            (false, 0, true) => b" ",
            (false, 1, _) => b"\n",
            (false, ..) => b"\n\n",
        };
        self.pending_nl = 0;
        self.pending_space = false;
        for &byte in sep.iter().chain(std::iter::once(&b)) {
            if self.buf.len() >= self.cap {
                self.truncated = true;
                return;
            }
            self.buf.push(byte);
        }
    }

    fn finish(mut self) -> (String, bool) {
        if self.truncated {
            // Input is UTF-8, so only a split trailing character can be invalid.
            if let Err(e) = std::str::from_utf8(&self.buf) {
                self.buf.truncate(e.valid_up_to());
            }
            while self.buf.last().is_some_and(|&b| is_html_ws(b)) {
                self.buf.pop();
            }
        }
        let text = String::from_utf8_lossy(&self.buf).into_owned();
        (text, self.truncated)
    }
}

/// Returns the index past the comment opened at `start`.
fn skip_comment(src: &[u8], start: usize) -> usize {
    let from = start + 4;
    let body = &src[from..];
    if body.starts_with(b">") {
        return from + 1;
    }
    if body.starts_with(b"->") {
        return from + 2;
    }
    (0..body.len())
        .find_map(|i| {
            let rest = &body[i..];
            if rest.starts_with(b"-->") {
                Some(from + i + 3)
            } else if rest.starts_with(b"--!>") {
                Some(from + i + 4)
            } else {
                None
            }
        })
        .unwrap_or(src.len())
}

/// Portable twin of `rc_c_strip_html_fast`; output must stay byte-identical.
fn scalar_strip_html(html: &str, max_bytes: usize) -> (String, bool) {
    let src = html.as_bytes();
    let mut out = StripOut {
        cap: max_bytes,
        ..Default::default()
    };
    let mut i = 0;
    while i < src.len() && !out.truncated {
        match src[i] {
            0 => i += 1,
            b'&' => {
                let (c, used) = scalar_entity(&src[i..]);
                for &b in c.encode_utf8(&mut [0; 4]).as_bytes() {
                    out.put(b, false);
                }
                i += used;
            }
            b'<' if src[i..].starts_with(b"<!--") => i = skip_comment(src, i),
            b'<' => {
                let is_close = src.get(i + 1) == Some(&b'/');
                let ns = i + 1 + usize::from(is_close);
                let ne = src[ns..]
                    .iter()
                    .position(|&b| !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'-')))
                    .map_or(src.len(), |n| ns + n);
                if ne == ns && !is_close && !matches!(src.get(ns), Some(b'!' | b'?')) {
                    out.put(b'<', false);
                    i += 1;
                    continue;
                }
                let gt = src[ne..]
                    .iter()
                    .position(|&b| b == b'>')
                    .map_or(src.len(), |n| ne + n);
                let after = (gt + 1).min(src.len());
                let self_close = gt > ne && gt < src.len() && src[gt - 1] == b'/';
                let name = &src[ns..ne];
                let is = |tag: &str| name.eq_ignore_ascii_case(tag.as_bytes());
                if !is_close
                    && !self_close
                    && ["script", "style", "textarea", "noscript", "svg", "template"]
                        .into_iter()
                        .any(is)
                {
                    i = if is("svg") || is("template") {
                        skip_nested(src, after, name)
                    } else {
                        raw_close(src, after, name).1
                    };
                    continue;
                }
                let heading = matches!(name, [b'h' | b'H', b'1'..=b'6']);
                if heading || ["p", "div", "br", "li", "hr"].into_iter().any(is) {
                    out.pending_nl = out.pending_nl.max(1);
                }
                i = after;
            }
            b => {
                out.put(b, true);
                i += 1;
            }
        }
    }
    out.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn zero_dom_c11_engine_extracts_markdown_meta_links_jsonld_tables_and_code() {
        let html = r#"<!DOCTYPE html><html lang="ja">
<head>
  <title>RustCrawl Engine &amp; Bench</title>
  <meta name="description" content="Zero-DOM C11+ASM engine">
  <meta name="author" content="team">
  <link rel="canonical" href="https://example.com/post">
  <link rel="alternate" hreflang="en" href="https://example.com/en/post">
  <link rel="alternate" type="application/rss+xml" href="https://example.com/rss.xml">
  <script type="application/ld+json">{"@type":"Article","name":"ZeroDOM"}</script>
  <style>body{color:red}</style>
</head>
<body>
  <nav><a href="/nav">Menu</a></nav>
  <main>
    <h1>見出し &mdash; Title</h1>
    <p>Hello <strong>world</strong> and <em>日本語</em> with <code>`inline`</code>.</p>
    <p>Visit <a href="/docs" rel="nofollow">docs</a> and <img src="/pic.png" alt="a [pic]">.</p>
    <ul>
      <li>One<ul><li>Sub</li></ul></li>
      <li>Two</li>
    </ul>
    <ol start="3">
      <li>Three</li>
      <li>Four</li>
    </ol>
    <pre><code class="language-python">def hi():
    return "ok"</code></pre>
    <table>
      <tr><th>Col A</th><th>Col B</th></tr>
      <tr><td>1 | 2</td><td>val</td></tr>
    </table>
    <blockquote>Quote line</blockquote>
  </main>
  <footer>Bye</footer>
</body></html>"#;

        let doc = parse_html_to_doc(html, true, 1024 * 1024).unwrap();
        assert_eq!(doc.title, "RustCrawl Engine & Bench");
        assert_eq!(doc.description, "Zero-DOM C11+ASM engine");
        assert_eq!(doc.language, "ja");
        assert_eq!(doc.author, "team");
        assert_eq!(doc.canonical, "https://example.com/post");
        assert_eq!(
            doc.alternates,
            vec![("en".into(), "https://example.com/en/post".into())]
        );
        assert_eq!(doc.feeds, vec!["https://example.com/rss.xml".to_string()]);
        assert_eq!(doc.json_ld.len(), 1);
        assert!(doc.json_ld[0].contains("ZeroDOM"));
        assert!(doc.has_main_tag);
        assert!(doc.links.iter().any(|(nf, u)| *nf && u == "/docs"));
        assert!(doc.links.iter().any(|(nf, u)| !*nf && u == "/nav"));

        let md = &doc.markdown;
        assert!(md.contains("# 見出し — Title"), "md:\n{md}");
        assert!(md.contains("**world**"), "md:\n{md}");
        assert!(md.contains("*日本語*"), "md:\n{md}");
        assert!(md.contains("`` `inline` ``"), "md:\n{md}");
        assert!(md.contains("[docs](/docs)"), "md:\n{md}");
        assert!(md.contains("![a \\[pic\\]](/pic.png)"), "md:\n{md}");
        assert!(md.contains("  - Sub"), "nested list indent missing:\n{md}");
        assert!(md.contains("3. Three"), "ol start missing:\n{md}");
        assert!(md.contains("4. Four"), "ol counter missing:\n{md}");
        assert!(
            md.contains("```python\ndef hi():\n    return \"ok\"\n```"),
            "code block broken:\n{md}"
        );
        assert!(
            md.contains("| Col A | Col B |\n| --- | --- |\n| 1 \\| 2 | val |"),
            "table broken:\n{md}"
        );
        assert!(md.contains("> Quote line"), "blockquote missing:\n{md}");
        assert!(!md.contains("Menu"), "nav should be excluded");
        assert!(!md.contains("Bye"), "footer should be excluded");
        assert!(!md.contains("color:red"), "style leaked");
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn rejects_attribute_dos_and_truncates_utf8_cleanly() {
        let mut hostile = String::from("<div");
        for i in 0..300 {
            hostile.push_str(&format!(" a{i}=\"{i}\""));
        }
        hostile.push_str(">x</div>");
        assert!(parse_html_to_doc(&hostile, true, 1024).is_err());

        let ja = "<p>日本語テスト文字列が長く続きます。</p>";
        for cap in 1..24 {
            let doc = parse_html_to_doc(ja, true, cap).unwrap();
            assert!(doc.markdown.len() <= cap);
            assert!(std::str::from_utf8(doc.markdown.as_bytes()).is_ok());
        }

        // Exact-cap whitespace flush cases (ASan regression for rc_c_strip_html_fast).
        for sample in ["abcde\nx", "abcde x", "abcde<p>\nx"] {
            let (text, trunc) = strip_html_fast(sample, 5);
            assert_eq!(text, "abcde");
            assert!(trunc);
        }

        // Truncated multibyte <pre> buffer must not inject partial UTF-8.
        let long_pre = format!("<pre>{}</pre>", "あいうえお".repeat(20_000));
        let doc = parse_html_to_doc(&long_pre, true, 512 * 1024).unwrap();
        assert!(
            !doc.markdown.contains('\u{FFFD}'),
            "invalid UTF-8 leaked from <pre>"
        );

        // Regression: md_ensure_nl must not go quadratic on trailing newlines.
        let mut br_dos = "<br>".repeat(50_000);
        br_dos.push_str(&"<div></div>".repeat(2_000));
        let t0 = std::time::Instant::now();
        let _ = parse_html_to_doc(&br_dos, true, 128 * 1024).unwrap();
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(500),
            "quadratic md_ensure_nl regression: {:?}",
            t0.elapsed()
        );

        // Regression: frame overflow at RC_MAX_DEPTH (512) must not desync skip_chrome_depth.
        let deep = format!("{}<nav>NAV</nav><p>AFTER</p>", "<span>".repeat(512));
        let doc = parse_html_to_doc(&deep, true, 4096).unwrap();
        assert!(doc.markdown.contains("AFTER"), "md: {:?}", doc.markdown);
        let under = format!("{}<nav>NAV</nav><p>AFTER</p>", "<span>".repeat(511));
        let doc = parse_html_to_doc(&under, true, 4096).unwrap();
        assert!(doc.markdown.contains("AFTER"), "md: {:?}", doc.markdown);
        assert!(!doc.markdown.contains("NAV"), "md: {:?}", doc.markdown);

        // Regression: meta description entities decoded consistently.
        let meta = r#"<meta name="description" content="a &amp; b">"#;
        let doc = parse_html_to_doc(meta, true, 4096).unwrap();
        assert_eq!(doc.description, "a & b");

        // Regression: anchor inside <pre> must not leak stray href outside code fence.
        let pre_a = r#"<pre>code<a href="/u">link</a>tail</pre>"#;
        let doc = parse_html_to_doc(pre_a, true, 4096).unwrap();
        assert!(!doc.markdown.starts_with("/u"), "md: {:?}", doc.markdown);
    }

    #[cfg(rc_has_native_kernels)]
    fn parse(html: &str) -> ParsedHtml {
        parse_html_to_doc(html, true, 1024 * 1024).unwrap()
    }

    #[cfg(rc_has_native_kernels)]
    fn md(html: &str) -> String {
        parse(html).markdown
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn blockquotes_prefix_every_line() {
        assert_eq!(
            md("<blockquote><p>one</p><p>two</p></blockquote>"),
            "> one\n>\n> two"
        );
        assert_eq!(
            md("<p>a</p><blockquote>q<br>r<blockquote>deep</blockquote></blockquote><p>b</p>"),
            "a\n\n> q\n> r\n>\n> > deep\n\nb"
        );
        assert_eq!(
            md("<blockquote><pre>x\n\ny</pre></blockquote>"),
            "> ```\n> x\n>\n> y\n> ```"
        );
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn list_items_keep_paragraphs_and_ordered_indent() {
        assert_eq!(
            md("<ul><li><p>a</p></li><li><p>b</p></li></ul>"),
            "- a\n- b"
        );
        assert_eq!(
            md("<ol><li> <p>a</p> <p>more</p> </li><li>b</li></ol>"),
            "1. a\n\n   more\n2. b"
        );
        assert_eq!(
            md(r#"<ol start="0"><li>zero<ol><li>in</li></ol></li><li>one</li></ol>"#),
            "0. zero\n   1. in\n1. one"
        );
        assert_eq!(md("<ul><li>a<ul><li>b</li></ul></li></ul>"), "- a\n  - b");
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn table_cells_stay_on_one_line() {
        let out = md(concat!(
            "<table><tr><th>a<br>b</th><th><p>c</p><p>d</p></th></tr>",
            r#"<tr><td><code>x|y</code></td><td><a href="/p|q">l|m</a></td></tr>"#,
            "<tr><td><pre>1\n2</pre></td><td><ul><li>i</li><li>j</li></ul></td></tr></table>"
        ));
        assert_eq!(
            out,
            "| a<br>b | c d |\n| --- | --- |\n| `x\\|y` | [l\\|m](/p%7Cq) |\n| `1 2` | i j |"
        );
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn card_links_flatten_blocks_into_link_text() {
        assert_eq!(
            md(r#"<p>x</p><a href="/post"><h2>Title</h2><p>desc</p></a><p>y</p>"#),
            "x\n\n[Title desc](/post)\n\ny"
        );
        assert_eq!(
            md(r#"a<a href="/u"> link </a>b <code><a href="/c">c</a></code>"#),
            "a [link](/u) b `c`"
        );
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn emphasis_skips_empty_pairs_and_moves_edge_spaces_out() {
        assert_eq!(md("<strong></strong><em> </em><del></del>"), "");
        assert_eq!(md(r#"<i class="icon"></i>Save"#), "Save");
        assert_eq!(md("a<strong> Note</strong> b"), "a **Note** b");
        assert_eq!(md("a<em>x </em>b"), "a*x* b");
        assert_eq!(md("<b><strong>once</strong></b>"), "**once**");
        assert_eq!(md(r#"<b><a href="/u">x</a></b>"#), "**[x](/u)**");
        assert_eq!(md(r#"<a href="/u"><b>x</b></a>"#), "[**x**](/u)");
        assert_eq!(md("<dl><dt>k<dd>v<dt></dt></dl>"), "**k**: v");
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn link_text_and_urls_are_sanitized() {
        let doc = parse(concat!(
            r#"<link rel="canonical" href=" /c d ">"#,
            "<link rel=\"alternate\" hreflang=\"en\n\" href=\"/e\nn\">",
            "<link rel=\"alternate\" type=\"application/rss+xml\" href=\"/r\r\n\ts s&#10;.xml\">",
            "<a href=\"/a\nb\tc d\">[x]</a> ",
            "<a href=\" JavaScript:alert(1)\">js</a> ",
            "<a href=\"java&#9;script:alert(1)\">js2</a>"
        ));
        assert_eq!(doc.markdown, "[\\[x\\]](/abc%20d) js js2");
        assert_eq!(doc.links, vec![(false, "/abc%20d".to_string())]);
        assert_eq!(doc.canonical, "/c%20d");
        assert_eq!(doc.alternates, vec![("en".into(), "/en".into())]);
        assert_eq!(doc.feeds, vec!["/rs%20s.xml".to_string()]);
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn implicit_end_tags_close_siblings() {
        assert_eq!(md("<ul><li>a<li>b</ul><p>c<p>d"), "- a\n- b\n\nc\n\nd");
        assert_eq!(
            md("<table><tr><th>a<th>b<tr><td>1<td>2</table>"),
            "| a | b |\n| --- | --- |\n| 1 | 2 |"
        );
        assert_eq!(md("<p><b>x<p>y"), "**x**\n\ny");
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn deep_nesting_never_leaks_chrome() {
        for depth in [511, 512, 600] {
            for tag in ["nav", "footer", "aside", "header"] {
                let html = format!(
                    "{}<{tag}><{tag}>IN</{tag}><a href=\"/n\">NAV</a></{tag}><p>AFTER</p>",
                    "<span>".repeat(depth)
                );
                let doc = parse(&html);
                assert_eq!(doc.markdown, "AFTER", "{tag} at {depth}");
                assert_eq!(doc.links, vec![(false, "/n".to_string())]);
            }
            let html = format!(
                "{}<script>S</script><style>T</style>ok",
                "<span>".repeat(depth)
            );
            assert_eq!(md(&html), "ok");
        }
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn closed_elements_release_frames_and_hidden_blocks_end() {
        let html = format!("{}<h2>T</h2>", "<span>x</span>".repeat(600));
        assert!(md(&html).ends_with("\n\n## T"));
        assert_eq!(
            md(r#"<div aria-hidden="true"><div>h</div>h</div><p>shown</p>"#),
            "shown"
        );
        assert_eq!(
            md(r#"<span aria-hidden="true"><span>h</span>h</span>shown"#),
            "shown"
        );
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn hidden_regions_end_despite_unclosed_or_implicit_children() {
        for html in [
            "<nav><div><ul><li>h</nav><p>shown</p>",
            "<nav><table><tr><td>h</nav><p>shown</p>",
            r#"<p aria-hidden="true">h<p>shown</p>"#,
        ] {
            assert_eq!(md(html), "shown", "{html}");
        }
        assert_eq!(
            md(r#"<ul><li aria-hidden="true">h<li>shown</ul>"#),
            "- shown"
        );
        assert_eq!(md("<ul><li><a href=/u>a<li>b</ul>"), "- [a](/u)\n- b");
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn entities_cover_common_names_and_numeric_edges() {
        assert_eq!(
            md(
                "&times;&divide;&plusmn;&euro;&pound;&yen;&cent;&copy;&reg;&trade;&bull;&middot;&hellip;"
            ),
            "×÷±€£¥¢©®™•·…"
        );
        assert_eq!(
            md(
                "&mdash;&ndash;&lsquo;&rsquo;&ldquo;&rdquo;&laquo;&raquo;&larr;&rarr;&uarr;&darr;&deg;&sect;&para;"
            ),
            "—–‘’“”«»←→↑↓°§¶"
        );
        assert_eq!(md("&#x1100000;|&#99999999999;"), "\u{FFFD}|\u{FFFD}");
        assert_eq!(md("&#128;&#x93;&#150;&#159;"), "€“–Ÿ");
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn code_language_is_detected_from_wrappers_and_attributes() {
        for html in [
            r#"<div class="highlight highlight-source-rust"><pre>x</pre></div>"#,
            r#"<pre lang="rust">x</pre>"#,
            r#"<pre data-lang="rust">x</pre>"#,
            r#"<pre><code data-lang="rust">x</code></pre>"#,
        ] {
            assert_eq!(md(html), "```rust\nx\n```", "{html}");
        }
        assert_eq!(
            md(r#"<div class="highlight-source-c"></div><pre>x</pre>"#),
            "```\nx\n```"
        );
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn lazy_images_fall_back_and_huge_data_uris_are_dropped() {
        assert_eq!(
            md(r#"<img data-src="/a b.png" alt="A">"#),
            "![A](/a%20b.png)"
        );
        assert_eq!(
            md(r#"<img src="data:image/gif;base64,R0" data-original="/r.png">"#),
            "![](/r.png)"
        );
        let huge = format!(r#"a<img src="data:image/png;base64,{}">b"#, "A".repeat(400));
        assert_eq!(md(&huge), "ab");
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn capture_truncation_is_reported_with_valid_utf8() {
        let big = "あ".repeat(100_000);
        for html in [
            format!("<pre>{big}</pre>"),
            format!("<code>{big}</code>"),
            format!(r#"<a href="/u">{big}</a>"#),
        ] {
            let doc = parse(&html);
            assert!(doc.truncated);
            assert!(!doc.markdown.contains('\u{FFFD}'));
        }
        assert!(!parse("<pre>x</pre>").truncated);

        let long = "é".repeat(20_000);
        let doc = parse(&format!(
            r#"<meta name="author" content="{long}"><meta property="og:image" content="{long}">"#
        ));
        assert!(doc.truncated);
        assert!(!doc.author.contains('\u{FFFD}') && !doc.image.contains('\u{FFFD}'));
    }

    #[cfg(not(rc_has_native_kernels))]
    #[test]
    fn scalar_fallback_truncates_utf8_and_caps_cleanly() {
        let ja = "<p>日本語テスト文字列が長く続きます。</p>";
        for cap in 1..24 {
            let doc = parse_html_to_doc(ja, true, cap).unwrap();
            assert!(doc.markdown.len() <= cap);
            assert!(std::str::from_utf8(doc.markdown.as_bytes()).is_ok());
        }
        for sample in ["abcde\nx", "abcde x", "abcde<p>\nx"] {
            let (text, trunc) = strip_html_fast(sample, 5);
            assert_eq!(text, "abcde");
            assert!(trunc);
        }
    }

    #[test]
    fn scalar_simhash_matches_dispatched_kernel() {
        let long = "x".repeat(100);
        let mixed = "Rust C11 — 日本語のテキスト, https://example.com/a?b=c 高速".repeat(9);
        for text in [
            "",
            "a",
            " .,",
            "Hello, World!",
            "日本",
            "日本語",
            "é",
            &long,
            &mixed,
        ] {
            for end in (0..=text.len()).rev().take(80) {
                let buf = &text.as_bytes()[..end];
                assert_eq!(scalar_simhash64(buf), simhash64(buf), "{text:?} [..{end}]");
            }
        }
    }

    #[test]
    fn scalar_simhash_keeps_near_duplicates_close() {
        let base = "single pass crawler that extracts markdown from static pages ".repeat(20);
        let edited = format!("{base} updated");
        let dist = hamming64(
            scalar_simhash64(base.as_bytes()),
            scalar_simhash64(edited.as_bytes()),
        );
        assert!(dist <= 4, "distance {dist}");
    }

    #[test]
    fn xxh64_matches_vector_and_simhash_handles_ja() {
        assert_eq!(xxh64(b"", 0), 0xEF46_DB37_51D8_E999);
        for seed in [0u64, 1, 42, 0x51A7_A540, 0xDEAD_BEEF_CAFE_BABE] {
            for len in 0usize..=4096 {
                let data: Vec<u8> = (0..len)
                    .map(|i| (i.wrapping_mul(17) ^ 0x33 ^ (seed as usize)) as u8)
                    .collect();
                assert_eq!(
                    xxh64(&data, seed),
                    scalar_xxh64(&data, seed),
                    "len={len} seed={seed:#x}"
                );
            }
        }
        let a = simhash64("RustとC言語とアセンブリで高速クローラを作る。".as_bytes());
        let b = simhash64("RustとC言語とアセンブリで高速クローラを構築。".as_bytes());
        let c = simhash64("今日の大阪の天気は雨で風が強くなります。".as_bytes());
        assert!(hamming64(a, b) < hamming64(a, c));
    }

    #[test]
    fn simhash64_matches_scalar_across_ascii_cjk_and_mixed() {
        let ascii = "Single pass zero DOM parser with AVX2 ASM and C11 kernels ".repeat(64);
        let cjk = "日本語の文章に対するシムハッシュ計算の高速化と完全一致の検証。".repeat(48);
        let mixed =
            "RustCrawl 2026: C11+AVX2 高速クローラ https://example.com/a?x=1&y=2! ".repeat(48);
        for doc in ["", "a", "ab", &ascii, &cjk, &mixed] {
            let b = doc.as_bytes();
            assert_eq!(simhash64(b), scalar_simhash64(b), "len={}", b.len());
        }
    }

    #[test]
    fn simhash64_matches_scalar_on_generated_text() {
        const PARTS: &[&str] = &[
            " ",
            "\n",
            ",",
            "a",
            "Z",
            "ab",
            "Rust",
            "tokenizer",
            "ABCDEFGHIJKLMNO",
            "abcdefghijklmnop",
            "0123456789abcdef0123456789abcdef",
            "é",
            "日",
            "本語",
            "日本語の文章",
            "\u{1F980}",
            "@",
            "`",
            "~",
            "[",
            "{",
            "x_y-z",
            "\0",
            "\u{7f}",
        ];
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        for round in 0..1_500 {
            let mut text = String::new();
            let target = next(if round % 10 == 0 { 9_000 } else { 200 });
            while text.len() < target {
                text.push_str(PARTS[next(PARTS.len())]);
            }
            assert_eq!(
                simhash64(text.as_bytes()),
                scalar_simhash64(text.as_bytes()),
                "{text:?}"
            );
        }
        // Items longer than the tokenizer window, at and around its edges.
        for unit in ["a", "日", "ab ", "日本 "] {
            for bytes in [2_030, 2_047, 2_048, 2_049, 2_064, 4_096, 5_000, 70_000] {
                for lead in ["", ".", "xy "] {
                    let text = format!("{lead}{}", unit.repeat(bytes / unit.len() + 1));
                    let cut = &text.as_bytes()[..bytes];
                    assert_eq!(
                        simhash64(cut),
                        scalar_simhash64(cut),
                        "{unit:?} {bytes} {lead:?}"
                    );
                }
            }
        }
        // Enough features to cross the 16,384-feature flush.
        let long = "alpha beta GAMMA 日本語 ".repeat(20_000);
        assert_eq!(
            simhash64(long.as_bytes()),
            scalar_simhash64(long.as_bytes())
        );
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn whitespace_folding_and_escapes_hold_across_block_edges() {
        const PARTS: &[&str] = &[
            " ",
            "  ",
            "\n",
            "\t \r\n",
            "\u{b}",
            "\u{c}",
            "word",
            "a",
            "|",
            "[x]",
            "\\",
            "&amp;",
            "&nbsp;",
            "日本語",
            "a long run without any break at all",
        ];
        fn folded(text: &str, escaped: &[char]) -> String {
            let words: Vec<&str> = text
                .split([' ', '\t', '\n', '\r', '\u{c}'])
                .filter(|w| !w.is_empty())
                .collect();
            let mut out = String::new();
            for c in words.join(" ").chars() {
                if escaped.contains(&c) {
                    out.push('\\');
                }
                out.push(c);
            }
            out
        }
        let mut state = 0x51A7_A540_u64;
        let mut next = |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % n as u64) as usize
        };
        for _ in 0..4_000 {
            let body: String = (0..1 + next(40))
                .map(|_| PARTS[next(PARTS.len())])
                .collect();
            let text = body.replace("&amp;", "&").replace("&nbsp;", " ");
            let plain = folded(&text, &[]);
            if plain.is_empty() {
                continue;
            }
            assert_eq!(md(&body), plain, "{body:?}");
            assert_eq!(md(&format!("<p>{body}</p>")), plain, "{body:?}");
            assert_eq!(
                md(&format!("<table><tr><td>{body}</td></tr></table>")),
                format!("| {} |\n| --- |", folded(&text, &['|'])),
                "{body:?}"
            );
            assert_eq!(
                md(&format!("<p><a href=/x>{body}</a></p>")),
                format!("[{}](/x)", folded(&text, &['[', ']', '\\'])),
                "{body:?}"
            );
            assert_eq!(
                md(&format!(
                    "<table><tr><td><a href=/x>{body}</a></td></tr></table>"
                )),
                format!(
                    "| [{}](/x) |\n| --- |",
                    folded(&text, &['|', '[', ']', '\\'])
                ),
                "{body:?}"
            );
        }
    }

    #[test]
    fn asm_kernels_match_scalar() {
        let buf = b"hello world <tag> &amp; more text 012345678901234567890123456789";
        assert_eq!(find_byte(buf, b'<'), scalar::find_byte(buf, b'<'));
        assert_eq!(find_text_break(buf), scalar::find_text_break(buf));
        let mut lower = "ABC_XYZ_日本語_1234567890_ABCDEFGHIJKLMNOP"
            .as_bytes()
            .to_vec();
        let want = lower.to_ascii_lowercase();
        ascii_lower_in_place(&mut lower);
        assert_eq!(lower, want);
        let x: Vec<f32> = (0..97).map(|i| (i as f32 * 0.1).sin()).collect();
        let y: Vec<f32> = (0..97).map(|i| (i as f32 * 0.2).cos()).collect();
        assert!((dot_f32(&x, &y) - scalar::dot_f32(&x, &y)).abs() < 1e-4);
        assert!((norm2_f32(&x) - scalar::dot_f32(&x, &x)).abs() < 1e-4);
    }

    #[test]
    fn find_prose_special_and_unrolled_kernels_match_scalar() {
        let targets = *b" \n\t\r\x0c|";
        for len in 0usize..=128 {
            let clean = vec![b'a'; len];
            assert_eq!(find_byte(&clean, b'<'), len, "find_byte clean len={len}");
            assert_eq!(find_prose_special(&clean), len, "clean len={len}");
            assert_eq!(find_html_delim(&clean), len, "delim clean len={len}");
            assert_eq!(find_text_break(&clean), len, "break clean len={len}");
            for pos in [0, 1, 15, 16, 31, 32, 33, 63, 64, 65, len.saturating_sub(1)] {
                if pos >= len {
                    continue;
                }
                let mut fb = vec![b'a'; len];
                fb[pos] = b'<';
                assert_eq!(find_byte(&fb, b'<'), pos, "find_byte len={len} pos={pos}");
            }

            let mut upper = vec![b'A'; len];
            for (idx, b) in upper.iter_mut().enumerate() {
                *b = if idx % 3 == 0 {
                    b'A' + (idx % 26) as u8
                } else {
                    b'0' + (idx % 10) as u8
                };
            }
            let mut dst = vec![0u8; len];
            ascii_lower_into(&upper, &mut dst);
            assert_eq!(
                dst,
                upper.to_ascii_lowercase(),
                "ascii_lower_into len={len}"
            );

            for &t in &targets {
                for pos in [0, 1, 15, 16, 31, 32, 33, 63, 64, 65, len.saturating_sub(1)] {
                    if pos >= len {
                        continue;
                    }
                    let mut buf = vec![b'x'; len];
                    buf[pos] = t;
                    assert_eq!(
                        find_prose_special(&buf),
                        scalar::find_prose_special(&buf),
                        "len={len} pos={pos} target={t:#x}"
                    );
                }
            }
        }
    }

    #[test]
    fn find_json_escape_matches_scalar_all_bytes_and_offsets() {
        for len in 0usize..=288 {
            let clean = vec![b'a'; len];
            assert_eq!(find_json_escape(&clean), len, "clean len={len}");
            assert_eq!(scalar::find_json_escape(&clean), len);
        }

        // Verify all 256 byte values at every boundary/unrolled offset and length up to 288.
        let mut buf = vec![b'x'; 288];
        for len in 1usize..=288 {
            for pos in 0..len {
                for byte in 0u8..=255 {
                    buf[pos] = byte;
                    let got = find_json_escape(&buf[..len]);
                    let want = scalar::find_json_escape(&buf[..len]);
                    assert_eq!(got, want, "len={len} pos={pos} byte={byte:#04x}");
                    buf[pos] = b'x';
                }
            }
        }
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn news_article_keeps_main_content_and_drops_boilerplate() {
        let doc = parse(
            r#"<html lang="en"><head>
<meta property="og:title" content="Meta Title">
<title>Quake hits coast</title>
<meta property="og:site_name" content="The Daily &amp; Co">
<meta property="og:type" content="article">
<meta property="og:url" content="https://example.com/news/quake">
<meta property="article:section" content="World">
<meta name="dc.creator" content="A. Writer">
<meta name="twitter:image" content="https://example.com/q.jpg">
<meta name="twitter:description" content="Summary">
</head><body>
<div class="cookie-banner">We use cookies</div>
<div id="cookie_consent"><p>Accept all</p></div>
<header>Site header</header>
<div class="sidebar"><ul><li><a href="/trending">Trending</a></li></ul></div>
<main>
  <header><h1>Quake hits coast</h1></header>
  <ul class="breadcrumbs"><li>Home</li></ul>
  <p>Residents reported shaking.</p>
  <div role="complementary">Most read</div>
  <section class="newsletter"><p>Subscribe</p></section>
  <form class="share_buttons">Share</form>
  <div class="ad-slot"><div>Buy now</div></div>
  <a role="search" href="/search">Search</a>
  <p>Aftershocks are expected.</p>
</main>
<div role="contentinfo">Legal</div>
</body></html>"#,
        );
        assert_eq!(
            doc.markdown,
            "# Quake hits coast\n\nResidents reported shaking.\n\nAftershocks are expected."
        );
        assert_eq!(doc.title, "Quake hits coast");
        assert_eq!(doc.site_name, "The Daily & Co");
        assert_eq!(doc.og_type, "article");
        assert_eq!(doc.og_url, "https://example.com/news/quake");
        assert_eq!(doc.section, "World");
        assert_eq!(doc.author, "A. Writer");
        assert_eq!(doc.image, "https://example.com/q.jpg");
        assert_eq!(doc.description, "Summary");
        assert!(doc.links.iter().any(|(_, u)| u == "/trending"));
        assert!(doc.links.iter().any(|(_, u)| u == "/search"));
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn boilerplate_matching_keeps_content_containers() {
        for attrs in [
            r#"class="main-content sidebar-layout""#,
            r#"class="entry-content comments""#,
            r#"class="page has-sidebar""#,
            r#"class="layout no_sidebar""#,
            r#"class="sidebars cookiecutter""#,
            r#"class="x" id="prose-newsletter""#,
        ] {
            assert_eq!(md(&format!("<div {attrs}>keep</div>")), "keep", "{attrs}");
        }
        for attrs in [
            r#"class="Sidebar""#,
            r#"id="comments""#,
            r#"class="a promo_banner""#,
            r#"class="x-modal-backdrop-y""#,
            r#"role="alertdialog""#,
        ] {
            assert_eq!(md(&format!("<div {attrs}>drop</div>ok")), "ok", "{attrs}");
            let all = parse_html_to_doc(&format!("<div {attrs}>kept</div>"), false, 4096).unwrap();
            assert_eq!(all.markdown, "kept", "{attrs}");
        }
        assert_eq!(md(r#"<body class="sidebar">b</body>"#), "b");
        assert_eq!(md(r#"<span class="sidebar">s</span>"#), "s");
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn comments_semantic_blocks_colspan_and_srcset() {
        assert_eq!(
            md("a<!-->b<!--->c<!-- x --!>d<!---->e<!-- -- > -->f"),
            "abcdef"
        );
        assert_eq!(
            md("x<figure><img src=/i.png alt=i><figcaption>cap</figcaption></figure>y"),
            "x\n\n![i](/i.png)\n\ncap\n\ny"
        );
        assert_eq!(
            md("<details><summary>More</summary>body</details><address>addr</address>z"),
            "More\n\nbody\n\naddr\n\nz"
        );
        assert_eq!(
            md(concat!(
                r#"<table><caption>T</caption><tr><th colspan="2">ab</th><th>c</th></tr>"#,
                "<tr><td>1<td>2<td>3</table>"
            )),
            "T\n\n| ab |  | c |\n| --- | --- | --- |\n| 1 | 2 | 3 |"
        );
        let wide = md(r#"<table><tr><td colspan="999">w</td></tr></table>"#);
        assert_eq!(wide.matches("---").count(), 16);
        assert_eq!(
            md(r#"<img srcset="data:image/gif;base64,R0 1w, /a.jpg 2x, /b.jpg 3x" alt=s>"#),
            "![s](/a.jpg)"
        );
        assert_eq!(
            md(r#"<img src="data:image/gif;base64,R0" srcset="/c.jpg, /d.jpg 2x">"#),
            "![](/c.jpg)"
        );
        assert_eq!(
            md(r#"<img src="/real.png" srcset="/e.jpg 2x">"#),
            "![](/real.png)"
        );
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn japanese_article_with_entities_dl_and_card_links() {
        let doc = parse(concat!(
            r#"<html lang="ja"><body><main><header><h1>大阪の天気&nbsp;速報</h1></header>"#,
            "<dl><dt>気温</dt><dd>12&#8451;</dd></dl>",
            r#"<a href="/weather"><h2>週間予報</h2><p>雨&amp;風</p></a></main></body></html>"#
        ));
        assert_eq!(
            doc.markdown,
            "# 大阪の天気 速報\n\n**気温**: 12℃\n\n[週間予報 雨&風](/weather)"
        );
        assert_eq!(doc.language, "ja");
    }

    #[cfg(rc_has_native_kernels)]
    #[test]
    fn native_and_scalar_strip_html_are_identical() {
        let rich = concat!(
            "<!DOCTYPE html><html><head><title>T &amp; U</title><style>p{}</style>",
            "<script>if (a<b) x()</script></head><body><!--> a <!---> b <!-- c --!> d",
            "<h1>見出し&mdash;題</h1><p>&amp;lead a &lt; b &#x93;q&#148; &#0;&#xD800;&#x110000;",
            "&#99999999999; &#x; &#; &bogus; &amp &nbsp;x&#10;y</p>",
            "<svg/><SVG><text>no</text></SVG ><noscript>no</noscript>",
            "<textarea/><TEXTAREA><a href=x>no</a></textareas></TextArea >",
            "<div>1 < 2 and 3 > 2<br/>line\r\n\n\n\tnext<hr><h7>h</h7></div>",
            "<ul><li>一<li>二</ul>\0 end <",
        );
        let edges = [
            "",
            "<",
            "&",
            "</>x",
            "<p",
            "<!--open",
            "<script>open",
            "<textarea>open",
            "a\n<p>&amp;b",
        ];
        for input in edges.into_iter().chain([rich]) {
            for cap in (0..64).chain([input.len(), 4096]) {
                assert_strip_parity(input, cap);
            }
        }
        // Deterministic fragment soup exercises token boundaries.
        let parts = [
            "<p>",
            "</div>",
            "<br>",
            "&amp;",
            "&#128;",
            "&",
            ";",
            "<",
            ">",
            "/",
            " ",
            "\n",
            "a",
            "日本",
            "<!--",
            "-->",
            "--!>",
            "<svg>",
            "</svg>",
            "<script ",
            "'",
            "#x",
            "é",
            "<template>",
            "</template>",
            "<template a='",
            "\"",
            "=",
            "<style>",
            "</script>",
            "<textarea>",
            "</textarea>",
        ];
        let mut seed = 0x51A7_A540u64;
        for _ in 0..3000 {
            let mut html = String::new();
            for _ in 0..24 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                html.push_str(parts[(seed % parts.len() as u64) as usize]);
            }
            assert_strip_parity(&html, 4096);
            assert_strip_parity(&html, (seed % 48) as usize);
        }
        assert_eq!(strip_html_fast("a\n<p>&amp;b", 64).0, "a\n&b");
    }

    #[cfg(rc_has_native_kernels)]
    fn assert_strip_parity(html: &str, cap: usize) {
        let native = strip_html_fast(html, cap);
        let portable = scalar::strip_html(html, cap);
        assert_eq!(native, portable, "{html:?} cap={cap}");
        let (a, b) = (native.0.as_bytes(), portable.0.as_bytes());
        assert_eq!(xxh64(a, 7), scalar::xxh64(b, 7));
        assert_eq!(simhash64(a), scalar::simhash64(b), "{html:?}");
    }

    #[test]
    fn simhash64_matches_scalar_for_every_token_length() {
        for len in 1..=130usize {
            let word: String = (0..len)
                .map(|i| char::from(b'A' + (i % 26) as u8))
                .collect();
            for text in [word.clone(), format!("{word} {word}x tail {word}")] {
                let b = text.as_bytes();
                assert_eq!(simhash64(b), scalar_simhash64(b), "len={len}");
            }
        }
    }

    /// Runs the public parser and the portable twin, which must satisfy the same checks.
    fn both(html: &str, only_main: bool, plain: bool) -> [ParsedHtml; 2] {
        let public = if plain {
            parse_html_to_text(html, only_main, 1 << 20)
        } else {
            parse_html_to_doc(html, only_main, 1 << 20)
        };
        [
            public.unwrap(),
            scalar_parse_html(html, only_main, 1 << 20, plain).unwrap(),
        ]
    }

    #[test]
    fn robots_directives_match_whole_tokens_and_bot_scope() {
        for (content, want) in [
            ("index, follow, max-image-preview:none", (false, false)),
            ("max-snippet:-1, max-video-preview:none", (false, false)),
            ("unavailable_after: 2030-01-01, noindex", (true, false)),
            ("NONE", (true, true)),
            ("noindex nofollow", (true, true)),
            ("nonexistent, noindexing", (false, false)),
            ("googlebot: noindex, nofollow", (false, false)),
            ("rustcrawl: nofollow", (false, true)),
            ("otherbot: none, *: noindex", (true, false)),
        ] {
            let html = format!(r#"<meta name="robots" content="{content}">"#);
            for doc in both(&html, true, false) {
                assert_eq!((doc.noindex, doc.nofollow), want, "{content}");
                assert_eq!(doc.robots, content);
            }
        }
    }

    #[test]
    fn nested_template_and_svg_never_leak() {
        for html in [
            "a<template><template>in</template>Hidden</template>b",
            "a<svg><svg>in</svg>Hidden</svg>b",
            "a<template><!-- </template> --><i title='</template>'></i>Hidden</template>b",
            "a<svg><svg/><g data-x=\"</svg>\"></g>Hidden</svg>b",
            "a<template><script>'<template>'</script>Hidden</template>b",
            "a<TEMPLATE><template></TEMPLATE>Hidden</Template>b",
        ] {
            for plain in [false, true] {
                for doc in both(html, true, plain) {
                    assert_eq!(doc.markdown, "ab", "{html}");
                }
            }
            assert_eq!(strip_html_fast(html, 4096).0, "ab", "{html}");
            assert_eq!(scalar::strip_html(html, 4096).0, "ab", "{html}");
        }
        for html in ["a<template><template></template>b", "a<svg><svg>b</svg>c"] {
            assert_eq!(strip_html_fast(html, 4096).0, "a", "{html}");
            assert_eq!(scalar::strip_html(html, 4096).0, "a", "{html}");
        }
    }

    #[test]
    fn alternate_links_fill_feeds_and_hreflang_independently() {
        let html = concat!(
            r#"<link rel="alternate" hreflang="en" type="application/rss+xml" href="/rss.xml">"#,
            r#"<link rel="alternate" type="application/atom+xml" href="/atom">"#,
            r#"<link rel="alternate" hreflang="ja" href="/ja">"#,
        );
        for doc in both(html, true, false) {
            assert_eq!(doc.feeds, ["/rss.xml", "/atom"]);
            assert_eq!(
                doc.alternates,
                [
                    ("en".into(), "/rss.xml".into()),
                    ("ja".into(), "/ja".into())
                ]
            );
        }
    }

    #[test]
    fn textarea_content_is_never_markup() {
        let html = r#"<p>a</p><textarea><a href="/sample">Sample</a></textarea><p>b</p>"#;
        for plain in [false, true] {
            for doc in both(html, true, plain) {
                assert_eq!(doc.markdown, "a\n\nb");
                assert!(doc.links.is_empty());
                assert_eq!(doc.anchor_count, 0);
            }
        }
        assert_eq!(strip_html_fast(html, 64).0, "a\nb");
        assert_eq!(scalar_strip_html(html, 64).0, "a\nb");
    }

    #[test]
    fn portable_link_capture_never_opens_past_max_depth() {
        let html = format!("{}<a href=/u>x</a><p>y</p>", "<span>".repeat(512));
        let doc = scalar_parse_html(&html, true, 64, false).unwrap();
        assert_eq!(doc.markdown, "x\n\ny");
    }

    #[test]
    fn portable_pre_cap_unquoted_slash_and_pre_inside_anchor() {
        let pre = scalar_parse_html("<pre>\n日本</pre>", true, 5, true).unwrap();
        assert!(pre.markdown.len() <= 5);
        assert!(!pre.markdown.contains('\u{FFFD}'));
        assert!(pre.truncated);

        let unquoted = scalar_parse_html("<a href=/docs/>docs</a>", true, 64, false).unwrap();
        assert_eq!(unquoted.markdown, "[docs](/docs/)");

        let pre_in_a =
            scalar_parse_html(r#"<a href="/u">lead<pre>code</pre></a>"#, true, 64, false).unwrap();
        assert_eq!(pre_in_a.markdown, "[lead code](/u)");
    }

    const PAGE: &str = concat!(
        r#"<html lang="en"><head><title>T &amp; U</title><base href="/b/">"#,
        r#"<meta property="og:title" content="Meta"><meta name="description" content="D">"#,
        r#"<meta name="author" content="A"><meta name="date" content="2030-01-02">"#,
        r#"<meta http-equiv="refresh" content="5; url='/next'">"#,
        r#"<meta property="og:image" content="/i.png"><meta property="og:type" content="article">"#,
        r#"<link rel="canonical" href="/c">"#,
        r#"<script type="application/ld+json">{"a":1}</script></head><body>"#,
        r#"<nav><a href="/nav">Menu</a></nav><header>Top</header>"#,
        r#"<div id="root"></div><main><header><h1>Head</h1></header>"#,
        r#"<p>Go <a href="/d" rel="ugc">docs</a> now<br>then</p>"#,
        r#"<ul><li>one</li><li><p>two</p></li></ul><blockquote>q</blockquote>"#,
        "<pre>  x\n  y</pre>",
        r#"<div aria-hidden="true">secret <a href="/hidden">h</a></div>"#,
        r#"</main><aside>Side</aside><footer>Bye</footer></body></html>"#,
    );

    #[test]
    fn portable_parser_matches_native_on_common_pages() {
        for plain in [false, true] {
            let [public, portable] = both(PAGE, true, plain);
            assert_eq!(public.markdown, portable.markdown, "plain={plain}");
            for doc in [public, portable] {
                assert_eq!(doc.title, "T & U");
                assert_eq!(doc.description, "D");
                assert_eq!(doc.canonical, "/c");
                assert_eq!(doc.base_href, "/b/");
                assert_eq!(doc.language, "en");
                assert_eq!(doc.author, "A");
                assert_eq!(doc.published, "2030-01-02");
                assert_eq!(doc.meta_refresh, "/next");
                assert_eq!(doc.image, "/i.png");
                assert_eq!(doc.og_type, "article");
                assert_eq!(doc.json_ld, [r#"{"a":1}"#]);
                assert!(doc.has_json_ld && doc.has_main_tag && doc.has_spa_root);
                let links: Vec<_> = doc.links.iter().map(|(n, u)| (*n, u.as_str())).collect();
                assert_eq!(links, [(false, "/nav"), (true, "/d"), (false, "/hidden")]);
            }
        }
    }

    #[test]
    fn plain_text_has_no_markdown_syntax() {
        let html = concat!(
            "<h2>H</h2><p><b>bold</b> <em>em</em> <del>del</del> <code>`c` [x]</code></p>",
            r#"<p><a href="/u">li[nk]</a> <a href="/e"></a><img src="/i.png" alt="alt"></p>"#,
            "<hr><blockquote>q</blockquote><ol><li>one</li><li>two</li></ol>",
            "<table><tr><th>a</th><th>b</th></tr><tr><td>1|2</td><td>3<br>4</td></tr></table>",
            "<pre>p  q\nr</pre><dl><dt>k</dt><dd>v</dd></dl>",
        );
        let doc = parse_html_to_text(html, true, 4096).unwrap();
        if native_active() {
            assert_eq!(
                doc.markdown,
                "H\n\nbold em del `c` [x]\n\nli[nk]\n\nq\n\none\ntwo\n\na b\n1|2 3 4\n\np  q\nr\n\nk\nv"
            );
        }
        for doc in both(html, true, true) {
            for syntax in ["#", "**", "~~", "](", "![", "---", "> ", "- ", "| "] {
                assert!(
                    !doc.markdown.contains(syntax),
                    "{syntax}: {:?}",
                    doc.markdown
                );
            }
            assert!(doc.markdown.contains("li[nk]"), "{:?}", doc.markdown);
            assert!(doc.links.iter().any(|(_, u)| u == "/e"));
        }
    }

    #[test]
    fn portable_parser_enforces_limits() {
        let attrs: String = (0..300).map(|i| format!(" a{i}=1")).collect();
        let hostile = format!("<div{attrs}>x</div>");
        for plain in [false, true] {
            assert!(scalar_parse_html(&hostile, true, 64, plain).is_err());
            assert!(parse_html_to_text(&hostile, true, 64).is_err());
        }
        let ja = "<h1>日本語</h1><p><a href=/u>テキスト</a></p><pre>コード</pre>";
        for cap in 1..48 {
            for plain in [false, true] {
                let docs = [
                    scalar_parse_html(ja, true, cap, plain).unwrap(),
                    parse_html_to_text(ja, true, cap).unwrap(),
                ];
                for doc in docs {
                    assert!(doc.markdown.len() <= cap, "cap={cap}");
                    assert!(!doc.markdown.contains('\u{FFFD}'), "cap={cap}");
                }
            }
        }
        let text = scalar_parse_html(ja, true, 4, true).unwrap();
        assert_eq!((text.markdown.as_str(), text.truncated), ("日", true));
        let deep = format!("{}<nav><nav>n</nav>n</nav>ok", "<span>".repeat(600));
        assert_eq!(
            scalar_parse_html(&deep, true, 64, false).unwrap().markdown,
            "ok"
        );
        let skipped = scalar_parse_html(
            r##"<a href="#x">a</a><a href="mailto:a@b">b</a><a href="DATA:x">c</a>"##,
            true,
            64,
            false,
        )
        .unwrap();
        assert!(skipped.links.is_empty());
        assert_eq!(skipped.markdown, "abc");
    }
}

/// Returns flags for non-ASCII, NUL, CR, `$R`, and ESC in bits 0 through 4.
pub fn scan_marks(buf: &[u8]) -> u32 {
    #[cfg(rc_has_native_kernels)]
    if native_active() {
        // SAFETY: The kernel reads only the supplied slice.
        return unsafe { ffi::rc_asm_scan_marks(buf.as_ptr(), buf.len()) };
    }
    fallback::scan_marks(buf)
}

#[inline]
pub(crate) fn weigh_utf8_with(buf: &[u8], native: bool) -> (usize, usize) {
    #[cfg(rc_has_native_kernels)]
    if native {
        let mut chars = 0;
        // SAFETY: The slice and writable count remain alive throughout the call.
        let weight = unsafe { ffi::rc_asm_weigh_utf8(buf.as_ptr(), buf.len(), &mut chars) };
        return (weight as usize, chars);
    }
    let _ = native;
    fallback::weigh_utf8(buf)
}

/// Returns byte-based visual weight and visible UTF-8 character count.
pub fn weigh_utf8(buf: &[u8]) -> (usize, usize) {
    weigh_utf8_with(buf, native_active())
}

#[inline]
pub(crate) fn word_count_with(buf: &[u8], native: bool) -> usize {
    #[cfg(rc_has_native_kernels)]
    if native {
        // SAFETY: The kernel reads only the supplied slice.
        return unsafe { ffi::rc_asm_word_count(buf.as_ptr(), buf.len()) };
    }
    let _ = native;
    fallback::word_count(buf)
}

/// Counts alphanumeric runs and one word per pair of wide lead bytes.
pub fn word_count(buf: &[u8]) -> usize {
    word_count_with(buf, native_active())
}

#[cfg(test)]
mod scan_tests {
    use super::*;

    #[test]
    fn native_and_portable_dom_distill_parity_across_tags_and_vocab() {
        let mut pages: Vec<(&str, String)> = Vec::new();
        // Exercise 1..10 byte tags, mixed case, custom tags, void/raw tags, and vocab edge cases.
        pages.push((
            "news/vocab-edges",
            concat!(
                "<html><head><title>T &amp; V</title><style>.x{}</style>",
                "<script>if(a<b && c>d) { var s='</style>'; }</script></head>",
                "<body><nav class='navbar sr-only'><a href='/nav'>Nav</a></nav>",
                "<main><ARTICLE class='article 123 body post-content'><h1>Main Title</h1>",
                "<div class='has-sidebar no-banner with-comments js-modal hide-footer'>",
                "<p class='articleBody storyText'>Primary prose paragraph with enough words ",
                "to exceed thresholds and test vocabulary camelCase and numeric tokens like ",
                "post123 item2card foo42bar.</p></div>",
                "<div class='MyCustomAddToCartBtn'>Buy</div>",
                "<div class='visually-hidden-text'>Hidden note</div>",
                "<BLOCKQUOTE class='quote'><p>Quoted wisdom inside blockquote.</p></BLOCKQUOTE>",
                "<FIGURE><IMG src='/x.png' alt='pic'><FIGCAPTION>Caption</FIGCAPTION></FIGURE>",
                "<annotation>Math note</annotation>",
                "<svg><svg><path d='M0 0'/></svg><g></g></svg>",
                "<textarea><a href='/bad'>ignored</a></textarea>",
                "<iframe src='/f'>fallback</iframe>",
                "<my-widget class='promo_banner'>Widget</my-widget>",
                "<div id='author-bio' class='authorbox'>Bio links <a href='/a'>A</a> <a href='/b'>B</a></div>",
                "</ARTICLE></main></body></html>"
            )
            .to_string(),
        ));

        // Repeat >32B and <=32B class lists across pages to exercise both caches and generation++.
        let long_classes = "flex items-center justify-between px-4 py-2 bg-white text-gray-900 shadow-sm rounded-lg";
        let short_classes = [
            "btn",
            "card",
            "nav",
            "footer",
            "sidebar",
            "comments",
            "promo",
            "buynow",
            "article body",
            "post content",
            "article --- body",
            "ARTICLE 123 BODY",
            "add-to-cart",
            "AddToCart",
            "sronly",
            "print-only",
            "authorbox",
            "main-content",
            "entry-content",
            "has-sidebar",
            "no-comments",
            "without-footer",
        ];
        for idx in 0..24 {
            let cls = short_classes[idx % short_classes.len()];
            pages.push((
                "articles/cache-test",
                format!(
                    "<html><body><main><h1>Page {idx}</h1>\
                     <div class='{long_classes}'>\
                     <p class='{cls}' id='{cls}'>Paragraph {idx} with substantive content for distillation testing across pages.</p>\
                     </div></main></body></html>"
                ),
            ));
        }
        // Exercise every known HTML tag name in lowercase and uppercase.
        let mut all_tags = String::from("<html><body><main>");
        for t in [
            "a",
            "address",
            "annotation",
            "area",
            "article",
            "aside",
            "audio",
            "b",
            "base",
            "blockquote",
            "body",
            "br",
            "button",
            "canvas",
            "cite",
            "code",
            "col",
            "datalist",
            "dd",
            "del",
            "details",
            "dialog",
            "div",
            "dl",
            "dt",
            "em",
            "embed",
            "fieldset",
            "figcaption",
            "figure",
            "footer",
            "form",
            "h1",
            "h2",
            "h3",
            "h4",
            "h5",
            "h6",
            "head",
            "header",
            "hr",
            "html",
            "i",
            "iframe",
            "img",
            "input",
            "keygen",
            "label",
            "li",
            "link",
            "main",
            "math",
            "menu",
            "meta",
            "nav",
            "noscript",
            "object",
            "ol",
            "option",
            "p",
            "param",
            "pre",
            "rp",
            "s",
            "script",
            "search",
            "section",
            "select",
            "small",
            "source",
            "span",
            "strong",
            "style",
            "sup",
            "svg",
            "table",
            "td",
            "template",
            "textarea",
            "th",
            "time",
            "title",
            "tr",
            "track",
            "ul",
            "video",
            "wbr",
        ] {
            let up = t.to_ascii_uppercase();
            all_tags.push_str(&format!("<{t} class='c-{t}'></{t}><{up}>x</{up}>"));
        }
        all_tags.push_str("</main></body></html>");
        pages.push(("articles/all-tags", all_tags));

        for (path, html) in &pages {
            #[allow(unused_variables, unused_mut)]
            let url = format!("https://example.org/{path}");
            #[allow(unused_variables, unused_mut)]
            let (mut p_nodes, p_attrs) = fallback::dom::parse(html);
            #[cfg(rc_has_native_kernels)]
            if native_active() {
                #[repr(C)]
                struct Arena {
                    nodes: *mut dom::Node,
                    attrs: *mut dom::Attr,
                    len: usize,
                    cap: usize,
                    nattrs: usize,
                    acap: usize,
                }
                unsafe extern "C" {
                    fn rc_dom_parse(src: *const u8, len: usize, out: *mut Arena) -> i32;
                    fn rc_dom_free(arena: *mut Arena);
                    fn rc_dom_distill(
                        src: *const u8,
                        decoded: *const u8,
                        split: usize,
                        attrs: *const dom::Attr,
                        nodes: *mut dom::Node,
                        len: usize,
                        facts: *const dom::Fact,
                        signals: *const dom::Signals,
                        keep_all: i32,
                        root: *mut u32,
                        whole: *mut u8,
                    ) -> i32;
                }
                let mut arena = std::mem::MaybeUninit::<Arena>::uninit();
                let rc = unsafe { rc_dom_parse(html.as_ptr(), html.len(), arena.as_mut_ptr()) };
                assert_eq!(rc, 0);
                let mut arena = unsafe { arena.assume_init() };
                let n_nodes = unsafe { std::slice::from_raw_parts_mut(arena.nodes, arena.len) };
                let n_attrs = if arena.nattrs == 0 {
                    &[][..]
                } else {
                    unsafe { std::slice::from_raw_parts(arena.attrs, arena.nattrs) }
                };
                assert_eq!(n_nodes.len(), p_nodes.len(), "node len mismatch on {path}");
                assert_eq!(n_attrs.len(), p_attrs.len(), "attr len mismatch on {path}");
                assert_eq!(
                    n_nodes[0].traits & 1,
                    1,
                    "missing pre-scanned marker on {path}"
                );
                for (idx, (nn, pn)) in n_nodes.iter().zip(p_nodes.iter()).enumerate() {
                    assert_eq!(nn.tag_id, pn.tag_id, "tag_id mismatch at {idx} on {path}");
                    assert_eq!(nn.bits, pn.bits, "bits mismatch at {idx} on {path}");
                    assert_eq!(nn.kind, pn.kind, "kind mismatch at {idx} on {path}");
                    assert_eq!(nn.parent, pn.parent, "parent mismatch at {idx} on {path}");
                    assert_eq!(nn.end, pn.end, "end mismatch at {idx} on {path}");
                    assert_eq!(nn.first, pn.first, "first mismatch at {idx} on {path}");
                    assert_eq!(nn.count, pn.count, "count mismatch at {idx} on {path}");
                    assert_eq!(nn.rank, pn.rank, "rank mismatch at {idx} on {path}");
                }
                // Verify rc_dom_distill parity against fallback::dom::distill on identical facts.
                let facts: Vec<dom::Fact> = n_nodes
                    .iter()
                    .enumerate()
                    .map(|(idx, node)| {
                        let mut flags = 0u32;
                        if node.tag_id == dom::table::TAG_NAV {
                            flags |= dom::table::F_NAV;
                        }
                        if node.tag_id == dom::table::TAG_MAIN {
                            flags |= dom::table::F_MAIN | dom::table::F_IN_CONTENT;
                        }
                        if node.tag_id == dom::table::TAG_ARTICLE {
                            flags |= dom::table::F_ARTICLE | dom::table::F_IN_CONTENT;
                        }
                        if node.tag_id == dom::table::TAG_H1 {
                            flags |= dom::table::F_H1 | dom::table::F_HEADING;
                        }
                        if node.tag_id == dom::table::TAG_P || node.tag_id == dom::table::TAG_DIV {
                            flags |= dom::table::F_BLOCK;
                        }
                        if node.tag_id == dom::table::TAG_A {
                            flags |= dom::table::F_LINK;
                        }
                        let weight = if node.kind != 0 {
                            node.data.len.saturating_add((idx as u32) & 31)
                        } else {
                            0
                        };
                        dom::Fact { flags, weight }
                    })
                    .collect();
                let sig = dom::Signals {
                    path: if path.starts_with("news/") { 0 } else { -1 },
                    ..Default::default()
                };
                let mut n_root = 0u32;
                let mut n_whole = 0u8;
                let n_kind = unsafe {
                    rc_dom_distill(
                        html.as_ptr(),
                        std::ptr::null(),
                        html.len(),
                        n_attrs.as_ptr(),
                        n_nodes.as_mut_ptr(),
                        n_nodes.len(),
                        facts.as_ptr(),
                        &sig,
                        0,
                        &mut n_root,
                        &mut n_whole,
                    )
                };
                let (p_kind, p_root, p_whole) = fallback::dom::distill(
                    dom::Source::from(html.as_str()),
                    &p_attrs,
                    &mut p_nodes,
                    &facts,
                    &sig,
                    false,
                );
                assert_eq!(n_kind, p_kind, "distill kind mismatch on {path}");
                assert_eq!(n_root as usize, p_root, "distill root mismatch on {path}");
                assert_eq!(n_whole != 0, p_whole, "distill whole mismatch on {path}");
                for (idx, (nn, pn)) in n_nodes.iter().zip(p_nodes.iter()).enumerate() {
                    assert_eq!(nn.drop, pn.drop, "drop mismatch at {idx} on {path}");
                }
                unsafe { rc_dom_free(&mut arena) };
            }
            let d = distill_html(
                html,
                &DistillOpts {
                    url,
                    keep_title: true,
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(d.parsed.tag_count > 0);
        }
    }

    #[test]
    fn vec_into_utf8_validates_ascii_multibyte_and_invalid_bytes() {
        let ascii = b"hello world ".repeat(8);
        assert_eq!(
            vec_into_utf8(ascii.clone()).unwrap(),
            String::from_utf8(ascii).unwrap()
        );

        let multibyte = "大阪の天気 速報 🚀 café ".repeat(6).into_bytes();
        assert_eq!(
            vec_into_utf8(multibyte.clone()).unwrap(),
            String::from_utf8(multibyte).unwrap()
        );

        let mut invalid = b"prefix valid ascii ".repeat(5);
        invalid.extend_from_slice(&[0xff, 0xfe, 0x80]);
        invalid.extend_from_slice(b" suffix");
        let err = vec_into_utf8(invalid.clone()).unwrap_err();
        assert_eq!(err, invalid);

        let truncated = vec![0xe3, 0x81];
        assert_eq!(vec_into_utf8(truncated.clone()).unwrap_err(), truncated);
    }

    #[test]
    fn scan_boundaries() {
        assert_eq!(scan_marks(b"\x80\0\r$R\x1b"), 31);
        assert_eq!(weigh_utf8("A 日　".as_bytes()), (9, 3));
        assert_eq!(word_count("one-two 緑茶の話です".as_bytes()), 5);
        let mut bytes = [0u8; 288];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = i.wrapping_mul(53) as u8;
        }
        for start in 0..32 {
            for len in 0..=256 {
                let input = &bytes[start..start + len];
                assert_eq!(scan_marks(input), fallback::scan_marks(input));
                assert_eq!(weigh_utf8(input), fallback::weigh_utf8(input));
                assert_eq!(word_count(input), fallback::word_count(input));
            }
        }
        for i in 0..96 {
            let mut bytes = [b'a'; 99];
            bytes[i..i + 3].copy_from_slice("　".as_bytes());
            assert_eq!(weigh_utf8(&bytes), (99, 97));
            bytes[i..i + 2].copy_from_slice(b"$R");
            assert_eq!(scan_marks(&bytes), 9);
        }
    }
}

mod dom;
pub use dom::{distill_html, select_html};
pub mod js_sandbox;
pub use js_sandbox::{
    JsFetchOutcome, JsRunOpts, JsRunResult, JsSandboxError, JsSubResponse, js_sandbox_available,
    run_js_sandbox,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum PageType {
    #[default]
    Article,
    Documentation,
    Service,
    Forum,
    Collection,
    Listing,
    Product,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum DistillDefect {
    #[default]
    None,
    Empty,
    Thin,
    Blocked,
}

#[derive(Debug, Clone, Default)]
pub struct DistillOpts {
    /// Omits collected links while preserving rendered destinations.
    pub skip_links: bool,
    pub url: String,
    pub plain_text: bool,
    pub keep_title: bool,
    pub keep_all: bool,
    /// Limits output bytes. Zero uses the 4 MiB default.
    pub max_bytes: usize,
}

#[derive(Debug, Clone, Default)]
pub struct DistilledHtml {
    pub parsed: ParsedHtml,
    pub page_type: PageType,
    pub defect: DistillDefect,
    pub visible_chars: usize,
    pub visible_weight: usize,
    pub heading_count: usize,
    pub repeated_words: usize,
    pub is_remnant: bool,
    pub is_whole: bool,
}

#[cfg(test)]
mod distill_tests;
