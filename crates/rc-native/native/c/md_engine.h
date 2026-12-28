#ifndef RC_MD_ENGINE_H
#define RC_MD_ENGINE_H

/* Requirement: the x86_64 build uses AVX2, FMA, BMI1, BMI2 and POPCNT (md_engine.c
 * is compiled with them too), so callers must detect these before any call. */

#include <stddef.h>
#include <stdint.h>

typedef struct RcBuf {
    uint8_t *data;
    size_t len;
    size_t cap;
    size_t limit;
    int truncated;
} RcBuf;

typedef struct RcDoc {
    RcBuf markdown;
    RcBuf title;
    RcBuf description;
    RcBuf canonical;
    RcBuf base_href;
    RcBuf language;
    RcBuf author;
    RcBuf published;
    RcBuf modified;
    RcBuf image;
    RcBuf robots;
    RcBuf meta_refresh;
    RcBuf links;       /* lines: "0\t<href>\n" or "1\t<href>\n" (1 = nofollow/ugc) */
    RcBuf json_ld;     /* 0x1E-separated raw JSON-LD payloads */
    RcBuf feeds;       /* newline-separated feed URLs */
    RcBuf alternates;  /* lines: "<hreflang>\t<href>\n" */
    RcBuf site_name;
    RcBuf og_type;
    RcBuf og_url;
    RcBuf section;
    uint64_t tag_count;
    uint64_t anchor_count;
    uint64_t script_count;
    uint64_t script_bytes;
    uint64_t text_bytes;
    uint64_t link_text_bytes;
    uint64_t max_tag_attrs;
    uint8_t has_spa_root;
    uint8_t has_json_ld;
    uint8_t has_main_tag;
    uint8_t noindex;
    uint8_t nofollow;
    uint8_t capture_truncated; /* a <pre>, inline code or link text capture was cut */
} RcDoc;

/* The Rust bindings mirror this layout; update both together. */
_Static_assert(sizeof(RcBuf) == 40, "RcBuf size differs from the Rust binding");
_Static_assert(_Alignof(RcBuf) == 8, "RcBuf alignment differs from the Rust binding");
_Static_assert(sizeof(RcDoc) == 864, "RcDoc size differs from the Rust binding");
_Static_assert(_Alignof(RcDoc) == 8, "RcDoc alignment differs from the Rust binding");

/* Scan kernels: scan_avx2.S on x86_64, scan_portable.c on aarch64 */
uint32_t rc_asm_scan_marks(const uint8_t *buf, size_t len);
uint64_t rc_asm_weigh_utf8(const uint8_t *buf, size_t len, size_t *out_chars);
size_t rc_asm_word_count(const uint8_t *buf, size_t len);
size_t rc_asm_find_byte(const uint8_t *buf, size_t len, uint8_t needle);
size_t rc_asm_find_html_delim(const uint8_t *buf, size_t len);
size_t rc_asm_find_text_break(const uint8_t *buf, size_t len);
size_t rc_asm_find_json_escape(const uint8_t *buf, size_t len);
extern size_t rc_asm_find_prose_special(const uint8_t *buf, size_t len);
void rc_asm_ascii_lower(const uint8_t *src, size_t len, uint8_t *dst);
uint32_t rc_asm_popcnt_xor64(uint64_t a, uint64_t b);
float rc_asm_dot_f32(const float *a, const float *b, size_t n);
float rc_asm_norm2_f32(const float *a, size_t n);
uint64_t rc_asm_xxh64(const uint8_t *buf, size_t len, uint64_t seed);
void rc_asm_simhash_acc64(int32_t acc[64], uint64_t h);

/* C11 routines from md_engine.c */
uint64_t rc_c_xxh64(const uint8_t *buf, size_t len, uint64_t seed);
uint64_t rc_c_simhash64(const uint8_t *buf, size_t len);
int rc_c_strip_html_fast(const uint8_t *src, size_t src_len,
                         uint8_t *dst, size_t dst_cap, size_t *out_len);
/* Returns 0 on success, -1 if a tag exceeds RC_MAX_ATTRS.
 * On any return value, calling rc_doc_free(out) is safe and idempotent. */
int rc_doc_parse_html(const uint8_t *html, size_t len,
                      int only_main, size_t max_md_bytes, RcDoc *out);
/* Same contract, but `markdown` holds plain text without Markdown syntax. */
int rc_doc_parse_html_text(const uint8_t *html, size_t len,
                           int only_main, size_t max_md_bytes, RcDoc *out);
void rc_doc_free(RcDoc *doc);

#endif
