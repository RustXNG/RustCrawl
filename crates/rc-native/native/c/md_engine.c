/* Zero-DOM single-pass C11 + AVX2 HTML-to-Markdown, metadata, links, and JSON-LD engine.
 * Runs in strict O(N) time with an explicit bounded stack (zero recursion). */

#include "md_engine.h"

#include <stdbool.h>
#include <stdlib.h>
#include <string.h>

#define RC_MAX_DEPTH 512
#define RC_MAX_ATTRS 256
#define RC_MAX_META_BYTES (16 * 1024)
#define RC_MAX_LINKS_BYTES (512 * 1024)
#define RC_MAX_JSONLD_BYTES (512 * 1024)
#define RC_MAX_PRE_BYTES (256 * 1024)
#define RC_MAX_INLINE_BYTES (16 * 1024)

static inline uint64_t read_le64(const uint8_t *p) {
    uint64_t v;
    memcpy(&v, p, sizeof(v));
    return v;
}

static inline uint32_t read_le32(const uint8_t *p) {
    uint32_t v;
    memcpy(&v, p, sizeof(v));
    return v;
}

static inline uint64_t rotl64(uint64_t x, int r) {
    return (x << r) | (x >> (64 - r));
}

static inline uint8_t to_lower(uint8_t c) {
    return (c >= 'A' && c <= 'Z') ? (uint8_t)(c | 0x20) : c;
}

static inline bool is_ws(uint8_t c) {
    return c == ' ' || c == '\t' || c == '\n' || c == '\r' || c == '\f';
}

static inline bool is_name_char(uint8_t c) {
    return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
           (c >= '0' && c <= '9') || c == '-' || c == ':' || c == '_';
}

static inline bool eq_ci(const uint8_t *a, size_t alen, const char *lit, size_t llen) {
    if (alen != llen) {
        return false;
    }
    for (size_t i = 0; i < alen; ++i) {
        if (to_lower(a[i]) != (uint8_t)lit[i]) {
            return false;
        }
    }
    return true;
}

static inline bool contains_ci(const uint8_t *buf, size_t len, const char *needle, size_t nlen) {
    if (nlen == 0 || len < nlen) {
        return false;
    }
    uint8_t first = (uint8_t)needle[0];
    for (size_t i = 0; i + nlen <= len; ++i) {
        if (to_lower(buf[i]) == first) {
            bool ok = true;
            for (size_t j = 1; j < nlen; ++j) {
                if (to_lower(buf[i + j]) != (uint8_t)needle[j]) {
                    ok = false;
                    break;
                }
            }
            if (ok) {
                return true;
            }
        }
    }
    return false;
}

static void buf_init(RcBuf *b, size_t initial_cap, size_t limit) {
    b->len = 0;
    b->cap = 0;
    b->limit = limit;
    b->truncated = 0;
    b->data = NULL;
    if (initial_cap > 0 && limit > 0) {
        size_t alloc = initial_cap < limit ? initial_cap : limit;
        b->data = (uint8_t *)malloc(alloc);
        if (b->data != NULL) {
            b->cap = alloc;
        }
    }
}

static void buf_free(RcBuf *b) {
    free(b->data);
    b->data = NULL;
    b->len = 0;
    b->cap = 0;
}

static bool buf_reserve(RcBuf *b, size_t extra) {
    if (b->len >= b->limit) {
        b->truncated = 1;
        return false;
    }
    size_t need = b->len + extra;
    if (need < b->len || need > b->limit) {
        need = b->limit;
    }
    if (need <= b->cap) {
        return true;
    }
    size_t new_cap = b->cap ? b->cap * 2 : 128;
    if (new_cap < need) {
        new_cap = need;
    }
    if (new_cap > b->limit) {
        new_cap = b->limit;
    }
    uint8_t *grown = (uint8_t *)realloc(b->data, new_cap);
    if (grown == NULL) {
        b->truncated = 1;
        return false;
    }
    b->data = grown;
    b->cap = new_cap;
    return true;
}

static void buf_push_bytes(RcBuf *b, const uint8_t *src, size_t n) {
    if (n == 0 || b->truncated) {
        return;
    }
    size_t room = b->limit > b->len ? (b->limit - b->len) : 0;
    if (room == 0) {
        b->truncated = 1;
        return;
    }
    size_t copy = n <= room ? n : room;
    if (!buf_reserve(b, copy)) {
        return;
    }
    room = b->cap > b->len ? (b->cap - b->len) : 0;
    if (copy > room) {
        copy = room;
    }
    memcpy(b->data + b->len, src, copy);
    b->len += copy;
    if (copy < n) {
        b->truncated = 1;
    }
}

static void buf_push_byte(RcBuf *b, uint8_t c) {
    buf_push_bytes(b, &c, 1);
}

static void buf_push_str(RcBuf *b, const char *s) {
    buf_push_bytes(b, (const uint8_t *)s, strlen(s));
}

static void buf_trim_utf8_tail(RcBuf *b) {
    if (!b->truncated || b->len == 0 || b->data == NULL) {
        return;
    }
    size_t end = b->len;
    while (end > 0 && (b->data[end - 1] & 0xC0) == 0x80) {
        --end;
    }
    if (end > 0 && b->data[end - 1] >= 0xC0) {
        uint8_t lead = b->data[end - 1];
        size_t need = (lead >= 0xF0) ? 4 : (lead >= 0xE0) ? 3 : 2;
        if (b->len - (end - 1) < need) {
            b->len = end - 1;
        }
    }
}

static void buf_trim_ascii_ws_end(RcBuf *b) {
    while (b->len > 0 && is_ws(b->data[b->len - 1])) {
        b->len--;
    }
}

static void md_ensure_nl(RcBuf *md, int count) {
    if (md->len == 0) {
        return;
    }
    while (md->len > 0 && md->data[md->len - 1] == ' ') {
        md->len--;
    }
    int trailing = 0;
    size_t i = md->len;
    while (i > 0 && trailing < count && md->data[i - 1] == '\n') {
        trailing++;
        i--;
    }
    while (trailing < count) {
        buf_push_byte(md, '\n');
        trailing++;
    }
}

static void push_decoded_attr(RcBuf *dst, const uint8_t *val, size_t len);

static void buf_set_once_decoded(RcBuf *dst, const uint8_t *src, size_t len) {
    if (dst->len == 0 && len > 0) {
        push_decoded_attr(dst, src, len);
    }
}

/* --- XXH64 + SimHash64 --- */

static const uint64_t XXH_P1 = 0x9E3779B185EBCA87ULL;
static const uint64_t XXH_P2 = 0xC2B2AE3D27D4EB4FULL;
static const uint64_t XXH_P3 = 0x165667B19E3779F9ULL;
static const uint64_t XXH_P4 = 0x85EBCA77C2B2AE63ULL;
static const uint64_t XXH_P5 = 0x27D4EB2F165667C5ULL;

static inline uint64_t xxh_round(uint64_t acc, uint64_t input) {
    acc += input * XXH_P2;
    acc = rotl64(acc, 31);
    acc *= XXH_P1;
    return acc;
}

static inline uint64_t xxh_merge(uint64_t acc, uint64_t val) {
    acc ^= xxh_round(0, val);
    return acc * XXH_P1 + XXH_P4;
}

uint64_t rc_c_xxh64(const uint8_t *buf, size_t len, uint64_t seed) {
    size_t i = 0;
    uint64_t h;
    if (len >= 32) {
        uint64_t v1 = seed + XXH_P1 + XXH_P2;
        uint64_t v2 = seed + XXH_P2;
        uint64_t v3 = seed;
        uint64_t v4 = seed - XXH_P1;
        while (i + 32 <= len) {
            v1 = xxh_round(v1, read_le64(buf + i));
            v2 = xxh_round(v2, read_le64(buf + i + 8));
            v3 = xxh_round(v3, read_le64(buf + i + 16));
            v4 = xxh_round(v4, read_le64(buf + i + 24));
            i += 32;
        }
        h = rotl64(v1, 1) + rotl64(v2, 7) + rotl64(v3, 12) + rotl64(v4, 18);
        h = xxh_merge(h, v1);
        h = xxh_merge(h, v2);
        h = xxh_merge(h, v3);
        h = xxh_merge(h, v4);
    } else {
        h = seed + XXH_P5;
    }
    h += (uint64_t)len;
    while (i + 8 <= len) {
        h ^= xxh_round(0, read_le64(buf + i));
        h = rotl64(h, 27) * XXH_P1 + XXH_P4;
        i += 8;
    }
    if (i + 4 <= len) {
        h ^= (uint64_t)read_le32(buf + i) * XXH_P1;
        h = rotl64(h, 23) * XXH_P2 + XXH_P3;
        i += 4;
    }
    while (i < len) {
        h ^= (uint64_t)buf[i] * XXH_P5;
        h = rotl64(h, 11) * XXH_P1;
        i++;
    }
    h ^= h >> 33;
    h *= XXH_P2;
    h ^= h >> 29;
    h *= XXH_P3;
    h ^= h >> 32;
    return h;
}

static inline bool is_word_sep(uint8_t c) {
    return c <= 0x20 || c == ',' || c == '.' || c == ';' || c == ':' ||
           c == '!' || c == '?' || c == '(' || c == ')' || c == '[' ||
           c == ']' || c == '{' || c == '}' || c == '"' || c == '\'' ||
           c == '/' || c == '\\' || c == '|' || c == '<' || c == '>' ||
           c == '=' || c == '+' || c == '*';
}

uint64_t rc_c_simhash64(const uint8_t *buf, size_t len) {
    int64_t acc[64];
    memset(acc, 0, sizeof(acc));
    uint64_t features = 0;
    size_t i = 0;
    while (i < len) {
        if (buf[i] >= 0x80) {
            size_t start = i;
            while (i < len && buf[i] >= 0x80) {
                ++i;
            }
            size_t run = i - start;
            if (run >= 3) {
                size_t step = run > 6 ? 3 : 1;
                for (size_t j = start; j + 3 <= i; j += step) {
                    uint64_t h = rc_c_xxh64(buf + j, 3, 0x51A7A540ULL);
                    for (int b = 0; b < 64; ++b) {
                        acc[b] += ((h >> b) & 1ULL) ? 1 : -1;
                    }
                    ++features;
                }
            }
            continue;
        }
        if (is_word_sep(buf[i])) {
            ++i;
            continue;
        }
        uint8_t tok[64];
        size_t tlen = 0;
        while (i < len && buf[i] < 0x80 && !is_word_sep(buf[i])) {
            if (tlen < sizeof(tok)) {
                tok[tlen++] = to_lower(buf[i]);
            }
            ++i;
        }
        if (tlen >= 2) {
            uint64_t h = rc_c_xxh64(tok, tlen, 0x51A7A540ULL);
            for (int b = 0; b < 64; ++b) {
                acc[b] += ((h >> b) & 1ULL) ? 1 : -1;
            }
            ++features;
        }
    }
    if (features == 0) {
        return rc_c_xxh64(buf, len, 0);
    }
    uint64_t out = 0;
    for (int b = 0; b < 64; ++b) {
        if (acc[b] > 0) {
            out |= (1ULL << b);
        }
    }
    return out;
}

/* --- Entity Decoder --- */

static size_t encode_utf8(uint32_t cp, uint8_t out[4]) {
    if (cp <= 0x7F) {
        out[0] = (uint8_t)cp;
        return 1;
    }
    if (cp <= 0x7FF) {
        out[0] = (uint8_t)(0xC0 | (cp >> 6));
        out[1] = (uint8_t)(0x80 | (cp & 0x3F));
        return 2;
    }
    if (cp <= 0xFFFF) {
        if (cp >= 0xD800 && cp <= 0xDFFF) {
            cp = 0xFFFD;
        }
        out[0] = (uint8_t)(0xE0 | (cp >> 12));
        out[1] = (uint8_t)(0x80 | ((cp >> 6) & 0x3F));
        out[2] = (uint8_t)(0x80 | (cp & 0x3F));
        return 3;
    }
    if (cp <= 0x10FFFF) {
        out[0] = (uint8_t)(0xF0 | (cp >> 18));
        out[1] = (uint8_t)(0x80 | ((cp >> 12) & 0x3F));
        out[2] = (uint8_t)(0x80 | ((cp >> 6) & 0x3F));
        out[3] = (uint8_t)(0x80 | (cp & 0x3F));
        return 4;
    }
    out[0] = 0xEF;
    out[1] = 0xBF;
    out[2] = 0xBD;
    return 3;
}

static size_t decode_entity(const uint8_t *src, size_t len, uint8_t out[4], size_t *out_len) {
    size_t max_scan = len < 16 ? len : 16;
    size_t semi = 0;
    for (size_t i = 1; i < max_scan; ++i) {
        if (src[i] == ';') {
            semi = i;
            break;
        }
        if (src[i] == '&' || src[i] == '<' || is_ws(src[i])) {
            break;
        }
    }
    if (semi == 0) {
        out[0] = '&';
        *out_len = 1;
        return 1;
    }
    const uint8_t *e = src + 1;
    size_t elen = semi - 1;
    if (elen >= 2 && e[0] == '#') {
        uint32_t cp = 0;
        bool ok = false;
        if (e[1] == 'x' || e[1] == 'X') {
            for (size_t j = 2; j < elen; ++j) {
                uint8_t c = e[j];
                uint32_t d;
                if (c >= '0' && c <= '9') d = (uint32_t)(c - '0');
                else if (c >= 'a' && c <= 'f') d = (uint32_t)(c - 'a' + 10);
                else if (c >= 'A' && c <= 'F') d = (uint32_t)(c - 'A' + 10);
                else { ok = false; break; }
                cp = (cp << 4) | d;
                if (cp > 0x10FFFF) cp = 0xFFFD;
                ok = true;
            }
        } else {
            for (size_t j = 1; j < elen; ++j) {
                uint8_t c = e[j];
                if (c < '0' || c > '9') { ok = false; break; }
                cp = cp * 10 + (uint32_t)(c - '0');
                if (cp > 0x10FFFF) cp = 0xFFFD;
                ok = true;
            }
        }
        if (ok) {
            if (cp == 0) cp = 0xFFFD;
            *out_len = encode_utf8(cp, out);
            return semi + 1;
        }
    }
    if (elen == 3 && memcmp(e, "amp", 3) == 0) { out[0] = '&'; *out_len = 1; return semi + 1; }
    if (elen == 2 && memcmp(e, "lt", 2) == 0) { out[0] = '<'; *out_len = 1; return semi + 1; }
    if (elen == 2 && memcmp(e, "gt", 2) == 0) { out[0] = '>'; *out_len = 1; return semi + 1; }
    if (elen == 4 && memcmp(e, "quot", 4) == 0) { out[0] = '"'; *out_len = 1; return semi + 1; }
    if (elen == 4 && memcmp(e, "apos", 4) == 0) { out[0] = '\''; *out_len = 1; return semi + 1; }
    if (elen == 4 && memcmp(e, "nbsp", 4) == 0) { out[0] = ' '; *out_len = 1; return semi + 1; }
    if (elen == 5 && memcmp(e, "mdash", 5) == 0) { *out_len = encode_utf8(0x2014, out); return semi + 1; }
    if (elen == 5 && memcmp(e, "ndash", 5) == 0) { *out_len = encode_utf8(0x2013, out); return semi + 1; }
    if (elen == 6 && memcmp(e, "hellip", 6) == 0) { *out_len = encode_utf8(0x2026, out); return semi + 1; }
    if (elen == 4 && memcmp(e, "copy", 4) == 0) { *out_len = encode_utf8(0x00A9, out); return semi + 1; }
    if (elen == 3 && memcmp(e, "reg", 3) == 0) { *out_len = encode_utf8(0x00AE, out); return semi + 1; }
    if (elen == 5 && memcmp(e, "trade", 5) == 0) { *out_len = encode_utf8(0x2122, out); return semi + 1; }
    if (elen == 5 && memcmp(e, "laquo", 5) == 0) { *out_len = encode_utf8(0x00AB, out); return semi + 1; }
    if (elen == 5 && memcmp(e, "raquo", 5) == 0) { *out_len = encode_utf8(0x00BB, out); return semi + 1; }
    if (elen == 5 && memcmp(e, "lsquo", 5) == 0) { *out_len = encode_utf8(0x2018, out); return semi + 1; }
    if (elen == 5 && memcmp(e, "rsquo", 5) == 0) { *out_len = encode_utf8(0x2019, out); return semi + 1; }
    if (elen == 5 && memcmp(e, "ldquo", 5) == 0) { *out_len = encode_utf8(0x201C, out); return semi + 1; }
    if (elen == 5 && memcmp(e, "rdquo", 5) == 0) { *out_len = encode_utf8(0x201D, out); return semi + 1; }
    out[0] = '&';
    *out_len = 1;
    return 1;
}

static void push_decoded_attr(RcBuf *dst, const uint8_t *val, size_t len) {
    size_t i = 0;
    while (i < len && !dst->truncated) {
        size_t rel = rc_asm_find_byte(val + i, len - i, '&');
        if (rel > 0) {
            buf_push_bytes(dst, val + i, rel);
            i += rel;
            if (i >= len) break;
        }
        uint8_t dec[4];
        size_t dlen = 0;
        size_t used = decode_entity(val + i, len - i, dec, &dlen);
        buf_push_bytes(dst, dec, dlen);
        i += used;
    }
}

static size_t find_raw_close(const uint8_t *src, size_t len, size_t from,
                             const char *name, size_t nlen, size_t *content_end) {
    size_t i = from;
    while (i < len) {
        size_t lt = rc_asm_find_byte(src + i, len - i, '<');
        i += lt;
        if (i + 2 + nlen >= len) {
            *content_end = len;
            return len;
        }
        if (src[i + 1] == '/' && eq_ci(src + i + 2, nlen, name, nlen)) {
            size_t after = i + 2 + nlen;
            if (after < len && (src[after] == '>' || is_ws(src[after]) || src[after] == '/')) {
                *content_end = i;
                size_t gt = rc_asm_find_byte(src + after, len - after, '>');
                return (after + gt < len) ? (after + gt + 1) : len;
            }
        }
        ++i;
    }
    *content_end = len;
    return len;
}

/* --- Attribute Scanner --- */

typedef struct AttrView {
    const uint8_t *name;
    size_t nlen;
    const uint8_t *val;
    size_t vlen;
} AttrView;

typedef struct TagAttrs {
    AttrView items[RC_MAX_ATTRS];
    size_t count;
    bool overflow;
} TagAttrs;

static size_t scan_tag_attrs(const uint8_t *src, size_t len, size_t pos, TagAttrs *out) {
    out->count = 0;
    out->overflow = false;
    size_t i = pos;
    while (i < len) {
        while (i < len && is_ws(src[i])) i++;
        if (i >= len || src[i] == '>') {
            return i < len ? i : len;
        }
        if (src[i] == '/' && (i + 1 >= len || src[i + 1] == '>')) {
            return i + 1 < len ? i + 1 : len;
        }
        size_t ns = i;
        while (i < len && !is_ws(src[i]) && src[i] != '=' && src[i] != '>' && src[i] != '/') {
            i++;
        }
        size_t nlen = i - ns;
        if (nlen == 0) {
            i++;
            continue;
        }
        while (i < len && is_ws(src[i])) i++;
        const uint8_t *vs = NULL;
        size_t vlen = 0;
        if (i < len && src[i] == '=') {
            i++;
            while (i < len && is_ws(src[i])) i++;
            if (i < len && (src[i] == '"' || src[i] == '\'')) {
                uint8_t q = src[i++];
                vs = src + i;
                size_t rel = rc_asm_find_byte(src + i, len - i, q);
                vlen = rel;
                i += rel;
                if (i < len && src[i] == q) i++;
            } else {
                vs = src + i;
                while (i < len && !is_ws(src[i]) && src[i] != '>') {
                    i++;
                }
                vlen = (size_t)((src + i) - vs);
            }
        }
        if (out->count < RC_MAX_ATTRS) {
            out->items[out->count].name = src + ns;
            out->items[out->count].nlen = nlen;
            out->items[out->count].val = vs;
            out->items[out->count].vlen = vlen;
            out->count++;
        } else {
            out->overflow = true;
        }
    }
    return len;
}

static const AttrView *find_attr(const TagAttrs *attrs, const char *name, size_t nlen) {
    for (size_t i = 0; i < attrs->count; ++i) {
        if (eq_ci(attrs->items[i].name, attrs->items[i].nlen, name, nlen)) {
            return &attrs->items[i];
        }
    }
    return NULL;
}

static void extract_code_lang(const TagAttrs *attrs, char out[32]) {
    const AttrView *cls = find_attr(attrs, "class", 5);
    if (!cls || cls->vlen == 0) return;
    size_t i = 0;
    while (i < cls->vlen) {
        while (i < cls->vlen && is_ws(cls->val[i])) i++;
        size_t s = i;
        while (i < cls->vlen && !is_ws(cls->val[i])) i++;
        size_t tlen = i - s;
        const uint8_t *tok = cls->val + s;
        const uint8_t *lang = NULL;
        size_t llen = 0;
        if (tlen > 9 && eq_ci(tok, 9, "language-", 9)) {
            lang = tok + 9;
            llen = tlen - 9;
        } else if (tlen > 5 && eq_ci(tok, 5, "lang-", 5)) {
            lang = tok + 5;
            llen = tlen - 5;
        }
        if (lang && llen > 0 && llen < 31) {
            bool ok = true;
            for (size_t k = 0; k < llen; ++k) {
                uint8_t c = lang[k];
                if (!((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
                      (c >= '0' && c <= '9') || c == '-' || c == '_' || c == '+')) {
                    ok = false;
                    break;
                }
            }
            if (ok) {
                for (size_t k = 0; k < llen; ++k) out[k] = (char)to_lower(lang[k]);
                out[llen] = '\0';
                return;
            }
        }
    }
}

/* --- Element Stack & Parser State --- */

typedef enum FrameKind {
    FR_OTHER = 0,
    FR_SKIP_CHROME,
    FR_ARTICLE,
    FR_TITLE,
    FR_HEADING,
    FR_BLOCK,
    FR_PRE,
    FR_CODE,
    FR_STRONG,
    FR_EM,
    FR_DEL,
    FR_UL,
    FR_OL,
    FR_LI,
    FR_QUOTE,
    FR_ANCHOR,
    FR_TABLE,
    FR_TR,
    FR_CELL,
    FR_DT,
    FR_DD
} FrameKind;

typedef struct Frame {
    uint8_t kind;
    uint8_t extra; /* heading level, or nofollow flag for anchor, or ordered counter low */
    uint32_t counter;
} Frame;

typedef struct ParserState {
    RcDoc *doc;
    int only_main;
    Frame stack[RC_MAX_DEPTH];
    size_t sp;
    uint32_t skip_chrome_depth;
    uint32_t article_depth;
    uint32_t title_depth;
    uint32_t pre_depth;
    uint32_t code_depth;
    uint32_t anchor_depth;
    uint32_t quote_depth;
    uint32_t list_depth;
    uint32_t table_depth;
    uint32_t cell_depth;
    uint32_t table_rows;
    uint32_t row_cols;
    uint32_t header_cols;
    bool pending_space;
    bool in_strong;
    bool in_em;
    bool in_del;
    char pre_lang[32];
    RcBuf pre_buf;
    RcBuf code_buf;
    RcBuf anchor_href;
    RcBuf anchor_text;
    uint8_t anchor_nofollow;
} ParserState;

static inline RcBuf *active_text_buf(ParserState *st) {
    if (st->title_depth > 0) return &st->doc->title;
    if (st->pre_depth > 0) return &st->pre_buf;
    if (st->code_depth > 0) return &st->code_buf;
    if (st->anchor_depth > 0) return &st->anchor_text;
    return &st->doc->markdown;
}

static void emit_prose_slice(ParserState *st, RcBuf *dst, const uint8_t *src, size_t len) {
    if (st->pre_depth > 0 || st->code_depth > 0) {
        buf_push_bytes(dst, src, len);
        return;
    }
    for (size_t i = 0; i < len && !dst->truncated; ++i) {
        uint8_t c = src[i];
        if (is_ws(c)) {
            st->pending_space = true;
            continue;
        }
        if (st->pending_space) {
            if (dst->len > 0 && dst->data[dst->len - 1] != '\n' && dst->data[dst->len - 1] != ' ') {
                buf_push_byte(dst, ' ');
            }
            st->pending_space = false;
        }
        if (st->cell_depth > 0 && c == '|') {
            buf_push_str(dst, "\\|");
        } else {
            buf_push_byte(dst, c);
        }
    }
}

static void emit_text(ParserState *st, const uint8_t *src, size_t len) {
    if (st->skip_chrome_depth > 0 && st->title_depth == 0) {
        return;
    }
    RcBuf *dst = active_text_buf(st);
    emit_prose_slice(st, dst, src, len);
}

static void emit_backtick_run(RcBuf *dst, size_t count) {
    for (size_t i = 0; i < count; ++i) {
        buf_push_byte(dst, '`');
    }
}

static size_t max_backtick_run(const uint8_t *buf, size_t len) {
    size_t best = 0, cur = 0;
    for (size_t i = 0; i < len; ++i) {
        if (buf[i] == '`') {
            cur++;
            if (cur > best) best = cur;
        } else {
            cur = 0;
        }
    }
    return best;
}

static void flush_pending_space(ParserState *st, RcBuf *dst) {
    if (st->pending_space && dst->len > 0 && dst->data[dst->len - 1] != '\n' && dst->data[dst->len - 1] != ' ') {
        buf_push_byte(dst, ' ');
    }
    st->pending_space = false;
}

static void flush_pre(ParserState *st) {
    buf_trim_utf8_tail(&st->pre_buf);
    size_t s = 0, e = st->pre_buf.len;
    while (s < e && st->pre_buf.data[s] == '\n') s++;
    while (e > s && (st->pre_buf.data[e - 1] == '\n' || st->pre_buf.data[e - 1] == '\r')) e--;
    if (e > s) {
        size_t run = max_backtick_run(st->pre_buf.data + s, e - s);
        size_t fence = run >= 3 ? run + 1 : 3;
        RcBuf *md = &st->doc->markdown;
        md_ensure_nl(md, 2);
        emit_backtick_run(md, fence);
        if (st->pre_lang[0] != '\0') {
            buf_push_str(md, st->pre_lang);
        }
        buf_push_byte(md, '\n');
        buf_push_bytes(md, st->pre_buf.data + s, e - s);
        buf_push_byte(md, '\n');
        emit_backtick_run(md, fence);
        md_ensure_nl(md, 2);
        st->pending_space = false;
    }
    st->pre_buf.len = 0;
    st->pre_buf.truncated = 0;
    st->pre_lang[0] = '\0';
}

static void flush_inline_code(ParserState *st) {
    buf_trim_utf8_tail(&st->code_buf);
    size_t s = 0, e = st->code_buf.len;
    while (s < e && is_ws(st->code_buf.data[s])) s++;
    while (e > s && is_ws(st->code_buf.data[e - 1])) e--;
    if (e > s) {
        RcBuf *dst = st->anchor_depth > 0 ? &st->anchor_text : &st->doc->markdown;
        if (st->pending_space && dst->len > 0 && dst->data[dst->len - 1] != '\n' && dst->data[dst->len - 1] != ' ') {
            buf_push_byte(dst, ' ');
        }
        st->pending_space = false;
        size_t len = e - s;
        size_t fence = max_backtick_run(st->code_buf.data + s, len) + 1;
        bool pad = (st->code_buf.data[s] == '`' || st->code_buf.data[e - 1] == '`');
        emit_backtick_run(dst, fence);
        if (pad) buf_push_byte(dst, ' ');
        buf_push_bytes(dst, st->code_buf.data + s, len);
        if (pad) buf_push_byte(dst, ' ');
        emit_backtick_run(dst, fence);
    }
    st->code_buf.len = 0;
    st->code_buf.truncated = 0;
}

static void flush_anchor(ParserState *st) {
    buf_trim_utf8_tail(&st->anchor_text);
    buf_trim_ascii_ws_end(&st->anchor_text);
    size_t s = 0;
    while (s < st->anchor_text.len && is_ws(st->anchor_text.data[s])) s++;
    size_t tlen = st->anchor_text.len - s;
    RcBuf *md = &st->doc->markdown;
    if (st->skip_chrome_depth == 0 && st->pre_depth == 0) {
        if (st->pending_space && md->len > 0 && md->data[md->len - 1] != '\n' && md->data[md->len - 1] != ' ') {
            buf_push_byte(md, ' ');
        }
        st->pending_space = false;
        if (tlen > 0 && st->anchor_href.len > 0) {
            buf_push_byte(md, '[');
            buf_push_bytes(md, st->anchor_text.data + s, tlen);
            buf_push_str(md, "](");
            buf_push_bytes(md, st->anchor_href.data, st->anchor_href.len);
            buf_push_byte(md, ')');
        } else if (tlen > 0) {
            buf_push_bytes(md, st->anchor_text.data + s, tlen);
        } else if (st->anchor_href.len > 0) {
            buf_push_bytes(md, st->anchor_href.data, st->anchor_href.len);
        }
    }
    st->anchor_text.len = 0;
    st->anchor_text.truncated = 0;
    st->anchor_href.len = 0;
    st->anchor_href.truncated = 0;
    st->anchor_nofollow = 0;
}

static void parse_robots_flags(RcDoc *doc, const uint8_t *val, size_t len) {
    if (contains_ci(val, len, "noindex", 7) || contains_ci(val, len, "none", 4)) {
        doc->noindex = 1;
    }
    if (contains_ci(val, len, "nofollow", 8) || contains_ci(val, len, "none", 4)) {
        doc->nofollow = 1;
    }
    buf_set_once_decoded(&doc->robots, val, len);
}

static void handle_meta_tag(RcDoc *doc, const TagAttrs *attrs) {
    const AttrView *http_eq = find_attr(attrs, "http-equiv", 10);
    const AttrView *content = find_attr(attrs, "content", 7);
    if (http_eq && content && eq_ci(http_eq->val, http_eq->vlen, "refresh", 7)) {
        for (size_t i = 0; i + 4 <= content->vlen; ++i) {
            if (eq_ci(content->val + i, 4, "url=", 4)) {
                size_t s = i + 4;
                while (s < content->vlen && (is_ws(content->val[s]) || content->val[s] == '"' || content->val[s] == '\'')) s++;
                size_t e = content->vlen;
                while (e > s && (is_ws(content->val[e - 1]) || content->val[e - 1] == '"' || content->val[e - 1] == '\'')) e--;
                buf_set_once_decoded(&doc->meta_refresh, content->val + s, e - s);
                break;
            }
        }
        return;
    }
    if (!content || content->vlen == 0) return;
    const AttrView *name = find_attr(attrs, "name", 4);
    const AttrView *prop = find_attr(attrs, "property", 8);
    const AttrView *key = name ? name : prop;
    if (!key || key->vlen == 0) return;

    if (eq_ci(key->val, key->vlen, "description", 11) ||
        eq_ci(key->val, key->vlen, "og:description", 14) ||
        eq_ci(key->val, key->vlen, "twitter:description", 19)) {
        buf_set_once_decoded(&doc->description, content->val, content->vlen);
    } else if (eq_ci(key->val, key->vlen, "og:title", 8) ||
               eq_ci(key->val, key->vlen, "twitter:title", 13)) {
        if (doc->title.len == 0) {
            push_decoded_attr(&doc->title, content->val, content->vlen);
        }
    } else if (eq_ci(key->val, key->vlen, "author", 6) ||
               eq_ci(key->val, key->vlen, "article:author", 14)) {
        buf_set_once_decoded(&doc->author, content->val, content->vlen);
    } else if (eq_ci(key->val, key->vlen, "article:published_time", 22) ||
               eq_ci(key->val, key->vlen, "publish-date", 12) ||
               eq_ci(key->val, key->vlen, "date", 4)) {
        buf_set_once_decoded(&doc->published, content->val, content->vlen);
    } else if (eq_ci(key->val, key->vlen, "article:modified_time", 21) ||
               eq_ci(key->val, key->vlen, "last-modified", 13)) {
        buf_set_once_decoded(&doc->modified, content->val, content->vlen);
    } else if (eq_ci(key->val, key->vlen, "og:image", 8) ||
               eq_ci(key->val, key->vlen, "twitter:image", 13)) {
        buf_set_once_decoded(&doc->image, content->val, content->vlen);
    } else if (eq_ci(key->val, key->vlen, "robots", 6) ||
               eq_ci(key->val, key->vlen, "rustcrawl", 9)) {
        parse_robots_flags(doc, content->val, content->vlen);
    }
}

static void handle_link_tag(RcDoc *doc, const TagAttrs *attrs) {
    const AttrView *rel = find_attr(attrs, "rel", 3);
    const AttrView *href = find_attr(attrs, "href", 4);
    if (!rel || !href || href->vlen == 0) return;

    if (contains_ci(rel->val, rel->vlen, "canonical", 9)) {
        buf_set_once_decoded(&doc->canonical, href->val, href->vlen);
    } else if (contains_ci(rel->val, rel->vlen, "alternate", 9)) {
        const AttrView *hl = find_attr(attrs, "hreflang", 8);
        if (hl && hl->vlen > 0) {
            push_decoded_attr(&doc->alternates, hl->val, hl->vlen);
            buf_push_byte(&doc->alternates, '\t');
            push_decoded_attr(&doc->alternates, href->val, href->vlen);
            buf_push_byte(&doc->alternates, '\n');
        } else {
            const AttrView *ty = find_attr(attrs, "type", 4);
            if (ty && (contains_ci(ty->val, ty->vlen, "rss", 3) ||
                       contains_ci(ty->val, ty->vlen, "atom", 4) ||
                       contains_ci(ty->val, ty->vlen, "feed+json", 9))) {
                push_decoded_attr(&doc->feeds, href->val, href->vlen);
                buf_push_byte(&doc->feeds, '\n');
            }
        }
    }
}

static bool is_void_name(const uint8_t *name, size_t nlen) {
    switch (nlen) {
    case 2:
        return eq_ci(name, 2, "br", 2) || eq_ci(name, 2, "hr", 2);
    case 3:
        return eq_ci(name, 3, "img", 3) || eq_ci(name, 3, "col", 3) || eq_ci(name, 3, "wbr", 3);
    case 4:
        return eq_ci(name, 4, "meta", 4) || eq_ci(name, 4, "link", 4) ||
               eq_ci(name, 4, "base", 4) || eq_ci(name, 4, "area", 4);
    case 5:
        return eq_ci(name, 5, "input", 5) || eq_ci(name, 5, "embed", 5) ||
               eq_ci(name, 5, "param", 5) || eq_ci(name, 5, "track", 5);
    case 6:
        return eq_ci(name, 6, "source", 6);
    default:
        return false;
    }
}

static bool push_frame(ParserState *st, uint8_t kind, uint8_t extra, uint32_t counter) {
    if (st->sp < RC_MAX_DEPTH) {
        st->stack[st->sp].kind = kind;
        st->stack[st->sp].extra = extra;
        st->stack[st->sp].counter = counter;
        st->sp++;
        return true;
    }
    return false;
}

static void close_frame(ParserState *st, Frame f) {
    RcBuf *md = &st->doc->markdown;
    switch (f.kind) {
    case FR_SKIP_CHROME:
        if (st->skip_chrome_depth > 0) st->skip_chrome_depth--;
        break;
    case FR_ARTICLE:
        if (st->article_depth > 0) st->article_depth--;
        if (st->skip_chrome_depth == 0) md_ensure_nl(md, 2);
        break;
    case FR_TITLE:
        if (st->title_depth > 0) st->title_depth--;
        break;
    case FR_HEADING:
        if (st->skip_chrome_depth == 0) md_ensure_nl(md, 2);
        st->pending_space = false;
        break;
    case FR_BLOCK:
        if (st->skip_chrome_depth == 0) md_ensure_nl(md, 2);
        st->pending_space = false;
        break;
    case FR_PRE:
        if (st->pre_depth > 0) {
            st->pre_depth--;
            if (st->pre_depth == 0 && st->skip_chrome_depth == 0) {
                flush_pre(st);
            } else if (st->pre_depth == 0) {
                st->pre_buf.len = 0;
                st->pre_lang[0] = '\0';
            }
        }
        break;
    case FR_CODE:
        if (st->code_depth > 0) {
            st->code_depth--;
            if (st->pre_depth == 0 && st->code_depth == 0 && st->skip_chrome_depth == 0) {
                flush_inline_code(st);
            }
        }
        break;
    case FR_STRONG:
        if (st->skip_chrome_depth == 0 && st->pre_depth == 0 && st->code_depth == 0) {
            buf_push_str(active_text_buf(st), "**");
        }
        break;
    case FR_EM:
        if (st->skip_chrome_depth == 0 && st->pre_depth == 0 && st->code_depth == 0) {
            buf_push_byte(active_text_buf(st), '*');
        }
        break;
    case FR_DEL:
        if (st->skip_chrome_depth == 0 && st->pre_depth == 0 && st->code_depth == 0) {
            buf_push_str(active_text_buf(st), "~~");
        }
        break;
    case FR_UL:
    case FR_OL:
        if (st->list_depth > 0) st->list_depth--;
        if (st->skip_chrome_depth == 0) md_ensure_nl(md, st->list_depth == 0 ? 2 : 1);
        st->pending_space = false;
        break;
    case FR_LI:
        if (st->skip_chrome_depth == 0) md_ensure_nl(md, 1);
        st->pending_space = false;
        break;
    case FR_QUOTE:
        if (st->quote_depth > 0) st->quote_depth--;
        if (st->skip_chrome_depth == 0) md_ensure_nl(md, 2);
        st->pending_space = false;
        break;
    case FR_ANCHOR:
        if (st->anchor_depth > 0) {
            st->anchor_depth--;
            if (st->anchor_depth == 0) flush_anchor(st);
        }
        break;
    case FR_TABLE:
        if (st->table_depth > 0) st->table_depth--;
        if (st->table_depth == 0) {
            st->table_rows = 0;
            st->row_cols = 0;
            st->header_cols = 0;
            if (st->skip_chrome_depth == 0) md_ensure_nl(md, 2);
        }
        st->pending_space = false;
        break;
    case FR_TR:
        if (st->table_depth == 1 && st->skip_chrome_depth == 0 && st->row_cols > 0) {
            buf_push_str(md, " |");
            md_ensure_nl(md, 1);
            if (st->table_rows == 0) {
                st->header_cols = st->row_cols;
                buf_push_byte(md, '|');
                for (uint32_t c = 0; c < st->header_cols; ++c) {
                    buf_push_str(md, " --- |");
                }
                md_ensure_nl(md, 1);
            }
            st->table_rows++;
            st->row_cols = 0;
        }
        break;
    case FR_CELL:
        if (st->cell_depth > 0) st->cell_depth--;
        break;
    case FR_DT:
        if (st->skip_chrome_depth == 0) buf_push_str(md, "**: ");
        break;
    case FR_DD:
        if (st->skip_chrome_depth == 0) md_ensure_nl(md, 1);
        break;
    default:
        break;
    }
}

static uint32_t next_ol_number(ParserState *st) {
    for (size_t i = st->sp; i > 0; --i) {
        if (st->stack[i - 1].kind == FR_OL) {
            return st->stack[i - 1].counter++;
        }
        if (st->stack[i - 1].kind == FR_UL) {
            return 0;
        }
    }
    return 0;
}

static void record_link(ParserState *st, const TagAttrs *attrs) {
    const AttrView *href = find_attr(attrs, "href", 4);
    if (!href || href->vlen == 0) {
        return;
    }
    const AttrView *rel = find_attr(attrs, "rel", 3);
    uint8_t nf = (rel && (contains_ci(rel->val, rel->vlen, "nofollow", 8) ||
                          contains_ci(rel->val, rel->vlen, "ugc", 3))) ? 1 : 0;
    buf_push_byte(&st->doc->links, nf ? '1' : '0');
    buf_push_byte(&st->doc->links, '\t');
    push_decoded_attr(&st->doc->links, href->val, href->vlen);
    buf_push_byte(&st->doc->links, '\n');

    if (st->anchor_depth == 0) {
        st->anchor_href.len = 0;
        st->anchor_href.truncated = 0;
        push_decoded_attr(&st->anchor_href, href->val, href->vlen);
        st->anchor_nofollow = nf;
    }
}

static void emit_list_prefix(ParserState *st) {
    RcBuf *md = &st->doc->markdown;
    md_ensure_nl(md, 1);
    int indent = st->list_depth > 1 ? (st->list_depth - 1) * 2 : 0;
    for (int k = 0; k < indent; ++k) buf_push_byte(md, ' ');
    uint32_t num = next_ol_number(st);
    if (num > 0) {
        char tmp[16];
        int n = 0;
        uint32_t v = num;
        char rev[16];
        while (v > 0 && n < 15) {
            rev[n++] = (char)('0' + (v % 10));
            v /= 10;
        }
        for (int k = 0; k < n; ++k) tmp[k] = rev[n - 1 - k];
        tmp[n++] = '.';
        tmp[n++] = ' ';
        buf_push_bytes(md, (const uint8_t *)tmp, (size_t)n);
    } else {
        buf_push_str(md, "- ");
    }
    st->pending_space = false;
}

static void emit_image(ParserState *st, const TagAttrs *attrs) {
    if (st->skip_chrome_depth > 0) return;
    const AttrView *src = find_attr(attrs, "src", 3);
    if (!src || src->vlen == 0) return;
    RcBuf *dst = active_text_buf(st);
    if (st->pending_space && dst->len > 0 && dst->data[dst->len - 1] != '\n' && dst->data[dst->len - 1] != ' ') {
        buf_push_byte(dst, ' ');
    }
    st->pending_space = false;
    buf_push_str(dst, "![");
    const AttrView *alt = find_attr(attrs, "alt", 3);
    if (alt && alt->vlen > 0) {
        for (size_t i = 0; i < alt->vlen; ++i) {
            uint8_t c = alt->val[i];
            if (c == '\n' || c == '\r') c = ' ';
            if (c == '[' || c == ']') buf_push_byte(dst, '\\');
            buf_push_byte(dst, c);
        }
    }
    buf_push_str(dst, "](");
    push_decoded_attr(dst, src->val, src->vlen);
    buf_push_byte(dst, ')');
}

static uint8_t classify_close(const uint8_t *name, size_t nlen) {
    if (nlen == 1) {
        uint8_t c = to_lower(name[0]);
        if (c == 'p') return FR_BLOCK;
        if (c == 'a') return FR_ANCHOR;
        if (c == 'b') return FR_STRONG;
        if (c == 'i') return FR_EM;
        if (c == 's') return FR_DEL;
    } else if (nlen == 2) {
        if (to_lower(name[0]) == 'h' && name[1] >= '1' && name[1] <= '6') return FR_HEADING;
        if (eq_ci(name, 2, "ul", 2)) return FR_UL;
        if (eq_ci(name, 2, "ol", 2)) return FR_OL;
        if (eq_ci(name, 2, "li", 2)) return FR_LI;
        if (eq_ci(name, 2, "em", 2)) return FR_EM;
        if (eq_ci(name, 2, "tr", 2)) return FR_TR;
        if (eq_ci(name, 2, "td", 2) || eq_ci(name, 2, "th", 2)) return FR_CELL;
        if (eq_ci(name, 2, "dt", 2)) return FR_DT;
        if (eq_ci(name, 2, "dd", 2)) return FR_DD;
    } else if (nlen == 3) {
        if (eq_ci(name, 3, "div", 3)) return FR_BLOCK;
        if (eq_ci(name, 3, "pre", 3)) return FR_PRE;
        if (eq_ci(name, 3, "del", 3)) return FR_DEL;
        if (eq_ci(name, 3, "nav", 3)) return FR_SKIP_CHROME;
    } else if (nlen == 4) {
        if (eq_ci(name, 4, "code", 4)) return FR_CODE;
        if (eq_ci(name, 4, "main", 4)) return FR_BLOCK;
    } else if (nlen == 5) {
        if (eq_ci(name, 5, "title", 5)) return FR_TITLE;
        if (eq_ci(name, 5, "aside", 5)) return FR_SKIP_CHROME;
        if (eq_ci(name, 5, "table", 5)) return FR_TABLE;
    } else if (nlen == 6) {
        if (eq_ci(name, 6, "strong", 6)) return FR_STRONG;
        if (eq_ci(name, 6, "footer", 6) || eq_ci(name, 6, "header", 6)) return FR_SKIP_CHROME;
    } else if (nlen == 7) {
        if (eq_ci(name, 7, "article", 7)) return FR_ARTICLE;
        if (eq_ci(name, 7, "section", 7)) return FR_BLOCK;
    } else if (nlen == 10 && eq_ci(name, 10, "blockquote", 10)) {
        return FR_QUOTE;
    }
    return FR_OTHER;
}

int rc_doc_parse_html(const uint8_t *html, size_t len,
                      int only_main, size_t max_md_bytes, RcDoc *out) {
    memset(out, 0, sizeof(*out));
    size_t md_limit = max_md_bytes > 0 ? max_md_bytes : (4 * 1024 * 1024);
    buf_init(&out->markdown, len < 4096 ? len + 64 : 4096, md_limit);
    buf_init(&out->title, 128, RC_MAX_META_BYTES);
    buf_init(&out->description, 256, RC_MAX_META_BYTES);
    buf_init(&out->canonical, 128, RC_MAX_META_BYTES);
    buf_init(&out->base_href, 128, RC_MAX_META_BYTES);
    buf_init(&out->language, 16, 128);
    buf_init(&out->author, 64, RC_MAX_META_BYTES);
    buf_init(&out->published, 64, 256);
    buf_init(&out->modified, 64, 256);
    buf_init(&out->image, 128, RC_MAX_META_BYTES);
    buf_init(&out->robots, 64, 256);
    buf_init(&out->meta_refresh, 128, RC_MAX_META_BYTES);
    buf_init(&out->links, 1024, RC_MAX_LINKS_BYTES);
    buf_init(&out->json_ld, 512, RC_MAX_JSONLD_BYTES);
    buf_init(&out->feeds, 0, RC_MAX_META_BYTES);
    buf_init(&out->alternates, 0, RC_MAX_META_BYTES);

    ParserState st;
    memset(&st, 0, sizeof(st));
    st.doc = out;
    st.only_main = only_main;
    buf_init(&st.pre_buf, 0, RC_MAX_PRE_BYTES);
    buf_init(&st.code_buf, 0, RC_MAX_INLINE_BYTES);
    buf_init(&st.anchor_href, 0, 4096);
    buf_init(&st.anchor_text, 0, RC_MAX_INLINE_BYTES);

    TagAttrs attrs;
    size_t i = 0;

    while (i < len) {
        size_t rel = rc_asm_find_text_break(html + i, len - i);
        if (rel > 0) {
            out->text_bytes += rel;
            if (st.anchor_depth > 0) {
                out->link_text_bytes += rel;
            }
            emit_text(&st, html + i, rel);
            i += rel;
            if (i >= len) break;
        }
        uint8_t c = html[i];
        if (c == '&') {
            uint8_t dec[4];
            size_t dlen = 0;
            size_t used = decode_entity(html + i, len - i, dec, &dlen);
            emit_text(&st, dec, dlen);
            i += used;
            continue;
        }
        if (c == 0) {
            i++;
            continue;
        }
        /* c == '<' */
        if (i + 4 <= len && memcmp(html + i, "<!--", 4) == 0) {
            size_t j = i + 4;
            bool closed = false;
            while (j + 2 < len) {
                size_t d = rc_asm_find_byte(html + j, len - j, '-');
                j += d;
                if (j + 2 < len && html[j + 1] == '-' && html[j + 2] == '>') {
                    i = j + 3;
                    closed = true;
                    break;
                }
                j++;
            }
            if (!closed) break;
            continue;
        }
        size_t ns = i + 1;
        bool is_close = false;
        if (ns < len && html[ns] == '/') {
            is_close = true;
            ns++;
        }
        if (ns < len && (html[ns] == '!' || html[ns] == '?')) {
            size_t gt = rc_asm_find_byte(html + i, len - i, '>');
            i = (i + gt < len) ? (i + gt + 1) : len;
            continue;
        }
        size_t ne = ns;
        while (ne < len && is_name_char(html[ne])) ne++;
        size_t nlen = ne - ns;
        if (nlen == 0) {
            emit_text(&st, &c, 1);
            i++;
            continue;
        }
        out->tag_count++;
        size_t gt = scan_tag_attrs(html, len, ne, &attrs);
        if (attrs.count > out->max_tag_attrs) {
            out->max_tag_attrs = attrs.count;
        }
        if (attrs.overflow) {
            out->max_tag_attrs = RC_MAX_ATTRS + 1;
            buf_free(&st.pre_buf);
            buf_free(&st.code_buf);
            buf_free(&st.anchor_href);
            buf_free(&st.anchor_text);
            rc_doc_free(out);
            return -1;
        }
        size_t after = (gt < len && html[gt] == '>') ? (gt + 1) : len;
        const uint8_t *name = html + ns;

        if (is_close) {
            uint8_t want = classify_close(name, nlen);
            if (want == FR_SKIP_CHROME && st.sp > 0) {
                /* Only pop matching skip frame, or header inside article. */
                for (size_t k = st.sp; k > 0; --k) {
                    if (st.stack[k - 1].kind == FR_SKIP_CHROME) {
                        while (st.sp >= k) {
                            close_frame(&st, st.stack[--st.sp]);
                        }
                        break;
                    }
                }
            } else if (want != FR_OTHER) {
                for (size_t k = st.sp; k > 0; --k) {
                    if (st.stack[k - 1].kind == want) {
                        while (st.sp >= k) {
                            close_frame(&st, st.stack[--st.sp]);
                        }
                        break;
                    }
                    /* Don't unwind past pre/table boundaries on stray inline closes. */
                    if (st.stack[k - 1].kind == FR_TABLE && want != FR_TABLE) break;
                }
            }
            i = after;
            continue;
        }

        /* Opening tag */
        if (nlen == 6 && eq_ci(name, 6, "script", 6)) {
            out->script_count++;
            bool self_close = (gt > ne && html[gt - 1] == '/');
            if (!self_close) {
                size_t cend = after;
                size_t next_i = find_raw_close(html, len, after, "script", 6, &cend);
                out->script_bytes += (cend - after);
                const AttrView *ty = find_attr(&attrs, "type", 4);
                if (ty && contains_ci(ty->val, ty->vlen, "ld+json", 7)) {
                    out->has_json_ld = 1;
                    if (out->json_ld.len > 0) {
                        buf_push_byte(&out->json_ld, 0x1E);
                    }
                    buf_push_bytes(&out->json_ld, html + after, cend - after);
                }
                i = next_i;
                continue;
            }
            i = after;
            continue;
        }
        if ((nlen == 5 && eq_ci(name, 5, "style", 5)) ||
            (nlen == 8 && eq_ci(name, 8, "noscript", 8)) ||
            (nlen == 8 && eq_ci(name, 8, "template", 8)) ||
            (nlen == 3 && eq_ci(name, 3, "svg", 3)) ||
            (nlen == 6 && eq_ci(name, 6, "iframe", 6)) ||
            (nlen == 6 && eq_ci(name, 6, "canvas", 6))) {
            bool self_close = (gt > ne && html[gt - 1] == '/');
            if (!self_close) {
                char low[16];
                size_t cl = nlen < 15 ? nlen : 15;
                for (size_t k = 0; k < cl; ++k) low[k] = (char)to_lower(name[k]);
                size_t cend = after;
                i = find_raw_close(html, len, after, low, cl, &cend);
            } else {
                i = after;
            }
            continue;
        }

        if (nlen == 4 && eq_ci(name, 4, "html", 4)) {
            const AttrView *lang = find_attr(&attrs, "lang", 4);
            if (lang) buf_set_once_decoded(&out->language, lang->val, lang->vlen);
            i = after;
            continue;
        }
        if (nlen == 4 && eq_ci(name, 4, "base", 4)) {
            const AttrView *href = find_attr(&attrs, "href", 4);
            if (href) buf_set_once_decoded(&out->base_href, href->val, href->vlen);
            i = after;
            continue;
        }
        if (nlen == 4 && eq_ci(name, 4, "meta", 4)) {
            handle_meta_tag(out, &attrs);
            i = after;
            continue;
        }
        if (nlen == 4 && eq_ci(name, 4, "link", 4)) {
            handle_link_tag(out, &attrs);
            i = after;
            continue;
        }
        if (nlen == 2 && eq_ci(name, 2, "br", 2)) {
            if (st.skip_chrome_depth == 0) {
                buf_push_byte(active_text_buf(&st), '\n');
                st.pending_space = false;
            }
            i = after;
            continue;
        }
        if (nlen == 2 && eq_ci(name, 2, "hr", 2)) {
            if (st.skip_chrome_depth == 0) {
                md_ensure_nl(&out->markdown, 2);
                buf_push_str(&out->markdown, "---");
                md_ensure_nl(&out->markdown, 2);
                st.pending_space = false;
            }
            i = after;
            continue;
        }
        if (nlen == 3 && eq_ci(name, 3, "img", 3)) {
            emit_image(&st, &attrs);
            i = after;
            continue;
        }
        if (is_void_name(name, nlen)) {
            i = after;
            continue;
        }

        if (nlen == 3 && eq_ci(name, 3, "div", 3)) {
            const AttrView *id = find_attr(&attrs, "id", 2);
            if (id && (eq_ci(id->val, id->vlen, "__next", 6) ||
                       eq_ci(id->val, id->vlen, "__nuxt", 6) ||
                       eq_ci(id->val, id->vlen, "root", 4) ||
                       eq_ci(id->val, id->vlen, "app", 3))) {
                out->has_spa_root = 1;
            }
        }

        bool aria_hidden = false;
        const AttrView *ah = find_attr(&attrs, "aria-hidden", 11);
        if (ah && eq_ci(ah->val, ah->vlen, "true", 4)) aria_hidden = true;

        if (st.only_main && (aria_hidden ||
                             eq_ci(name, nlen, "nav", 3) ||
                             eq_ci(name, nlen, "footer", 6) ||
                             eq_ci(name, nlen, "aside", 5) ||
                             (eq_ci(name, nlen, "header", 6) && st.article_depth == 0))) {
            if (push_frame(&st, FR_SKIP_CHROME, 0, 0)) st.skip_chrome_depth++;
            i = after;
            continue;
        }

        if (nlen == 5 && eq_ci(name, 5, "title", 5)) {
            if (push_frame(&st, FR_TITLE, 0, 0)) st.title_depth++;
        } else if (nlen == 4 && eq_ci(name, 4, "main", 4)) {
            out->has_main_tag = 1;
            push_frame(&st, FR_BLOCK, 0, 0);
        } else if (nlen == 7 && eq_ci(name, 7, "article", 7)) {
            out->has_main_tag = 1;
            if (push_frame(&st, FR_ARTICLE, 0, 0)) st.article_depth++;
        } else if (nlen == 2 && to_lower(name[0]) == 'h' && name[1] >= '1' && name[1] <= '6') {
            uint8_t lvl = (uint8_t)(name[1] - '0');
            if (st.skip_chrome_depth == 0) {
                md_ensure_nl(&out->markdown, 2);
                for (uint8_t h = 0; h < lvl; ++h) buf_push_byte(&out->markdown, '#');
                buf_push_byte(&out->markdown, ' ');
                st.pending_space = false;
            }
            push_frame(&st, FR_HEADING, lvl, 0);
        } else if ((nlen == 1 && to_lower(name[0]) == 'p') ||
                   eq_ci(name, nlen, "div", 3) ||
                   eq_ci(name, nlen, "section", 7)) {
            if (st.skip_chrome_depth == 0 && nlen == 1) {
                md_ensure_nl(&out->markdown, 2);
                st.pending_space = false;
            }
            push_frame(&st, FR_BLOCK, 0, 0);
        } else if (eq_ci(name, nlen, "pre", 3)) {
            if (push_frame(&st, FR_PRE, 0, 0)) {
                if (st.pre_depth == 0) {
                    st.pre_buf.len = 0;
                    st.pre_buf.truncated = 0;
                    st.pre_lang[0] = '\0';
                    extract_code_lang(&attrs, st.pre_lang);
                }
                st.pre_depth++;
            }
        } else if (eq_ci(name, nlen, "code", 4)) {
            if (push_frame(&st, FR_CODE, 0, 0)) {
                if (st.pre_depth > 0 && st.pre_lang[0] == '\0') {
                    extract_code_lang(&attrs, st.pre_lang);
                } else if (st.pre_depth == 0 && st.code_depth == 0) {
                    st.code_buf.len = 0;
                    st.code_buf.truncated = 0;
                }
                st.code_depth++;
            }
        } else if (eq_ci(name, nlen, "strong", 6) || (nlen == 1 && to_lower(name[0]) == 'b')) {
            if (st.skip_chrome_depth == 0 && st.pre_depth == 0 && st.code_depth == 0) {
                RcBuf *d = active_text_buf(&st);
                flush_pending_space(&st, d);
                buf_push_str(d, "**");
            }
            push_frame(&st, FR_STRONG, 0, 0);
        } else if (eq_ci(name, nlen, "em", 2) || (nlen == 1 && to_lower(name[0]) == 'i')) {
            if (st.skip_chrome_depth == 0 && st.pre_depth == 0 && st.code_depth == 0) {
                RcBuf *d = active_text_buf(&st);
                flush_pending_space(&st, d);
                buf_push_byte(d, '*');
            }
            push_frame(&st, FR_EM, 0, 0);
        } else if (eq_ci(name, nlen, "del", 3) || (nlen == 1 && to_lower(name[0]) == 's')) {
            if (st.skip_chrome_depth == 0 && st.pre_depth == 0 && st.code_depth == 0) {
                RcBuf *d = active_text_buf(&st);
                flush_pending_space(&st, d);
                buf_push_str(d, "~~");
            }
            push_frame(&st, FR_DEL, 0, 0);
        } else if (eq_ci(name, nlen, "ul", 2)) {
            if (st.skip_chrome_depth == 0) {
                md_ensure_nl(&out->markdown, st.list_depth == 0 ? 2 : 1);
            }
            if (push_frame(&st, FR_UL, 0, 0)) st.list_depth++;
        } else if (eq_ci(name, nlen, "ol", 2)) {
            uint32_t start_num = 1;
            const AttrView *sv = find_attr(&attrs, "start", 5);
            if (sv && sv->vlen > 0) {
                uint32_t parsed = 0;
                for (size_t k = 0; k < sv->vlen && sv->val[k] >= '0' && sv->val[k] <= '9'; ++k) {
                    parsed = parsed * 10 + (uint32_t)(sv->val[k] - '0');
                }
                if (parsed > 0 && parsed < 100000) start_num = parsed;
            }
            if (st.skip_chrome_depth == 0) {
                md_ensure_nl(&out->markdown, st.list_depth == 0 ? 2 : 1);
            }
            if (push_frame(&st, FR_OL, 0, start_num)) st.list_depth++;
        } else if (eq_ci(name, nlen, "li", 2)) {
            if (st.skip_chrome_depth == 0) emit_list_prefix(&st);
            push_frame(&st, FR_LI, 0, 0);
        } else if (eq_ci(name, nlen, "blockquote", 10)) {
            if (push_frame(&st, FR_QUOTE, 0, 0)) st.quote_depth++;
            if (st.skip_chrome_depth == 0) {
                md_ensure_nl(&out->markdown, 2);
                buf_push_str(&out->markdown, "> ");
                st.pending_space = false;
            }
        } else if (nlen == 1 && to_lower(name[0]) == 'a') {
            out->anchor_count++;
            if (st.skip_chrome_depth == 0 && st.pre_depth == 0 && st.code_depth == 0 && st.anchor_depth == 0) {
                flush_pending_space(&st, &out->markdown);
            }
            if (push_frame(&st, FR_ANCHOR, 0, 0)) {
                record_link(&st, &attrs);
                st.anchor_depth++;
            }
        } else if (eq_ci(name, nlen, "table", 5)) {
            if (push_frame(&st, FR_TABLE, 0, 0)) {
                st.table_depth++;
                if (st.table_depth == 1) {
                    st.table_rows = 0;
                    st.row_cols = 0;
                    st.header_cols = 0;
                    if (st.skip_chrome_depth == 0) md_ensure_nl(&out->markdown, 2);
                }
            }
        } else if (eq_ci(name, nlen, "tr", 2)) {
            if (st.table_depth == 1) {
                st.row_cols = 0;
            }
            push_frame(&st, FR_TR, 0, 0);
        } else if (eq_ci(name, nlen, "td", 2) || eq_ci(name, nlen, "th", 2)) {
            if (st.table_depth == 1 && st.skip_chrome_depth == 0) {
                buf_push_str(&out->markdown, st.row_cols == 0 ? "| " : " | ");
                st.row_cols++;
                st.pending_space = false;
            }
            if (push_frame(&st, FR_CELL, 0, 0)) st.cell_depth++;
        } else if (eq_ci(name, nlen, "dt", 2)) {
            if (st.skip_chrome_depth == 0) {
                md_ensure_nl(&out->markdown, 1);
                buf_push_str(&out->markdown, "**");
                st.pending_space = false;
            }
            push_frame(&st, FR_DT, 0, 0);
        } else if (eq_ci(name, nlen, "dd", 2)) {
            push_frame(&st, FR_DD, 0, 0);
        } else {
            push_frame(&st, FR_OTHER, 0, 0);
        }

        i = after;
    }

    while (st.sp > 0) {
        close_frame(&st, st.stack[--st.sp]);
    }
    buf_trim_utf8_tail(&out->markdown);
    buf_trim_ascii_ws_end(&out->markdown);
    buf_trim_utf8_tail(&out->title);
    buf_trim_ascii_ws_end(&out->title);

    buf_free(&st.pre_buf);
    buf_free(&st.code_buf);
    buf_free(&st.anchor_href);
    buf_free(&st.anchor_text);
    return 0;
}

void rc_doc_free(RcDoc *doc) {
    buf_free(&doc->markdown);
    buf_free(&doc->title);
    buf_free(&doc->description);
    buf_free(&doc->canonical);
    buf_free(&doc->base_href);
    buf_free(&doc->language);
    buf_free(&doc->author);
    buf_free(&doc->published);
    buf_free(&doc->modified);
    buf_free(&doc->image);
    buf_free(&doc->robots);
    buf_free(&doc->meta_refresh);
    buf_free(&doc->links);
    buf_free(&doc->json_ld);
    buf_free(&doc->feeds);
    buf_free(&doc->alternates);
}

int rc_c_strip_html_fast(const uint8_t *src, size_t src_len,
                         uint8_t *dst, size_t dst_cap, size_t *out_len) {
    RcBuf out = { dst, 0, dst_cap, dst_cap, 0 };
    bool pending_space = false;
    int pending_nl = 0;
    size_t i = 0;
    while (i < src_len && !out.truncated) {
        size_t rel = rc_asm_find_text_break(src + i, src_len - i);
        if (rel > 0) {
            for (size_t k = 0; k < rel && !out.truncated; ++k) {
                uint8_t c = src[i + k];
                if (is_ws(c)) {
                    if (c == '\n') {
                        if (pending_nl < 2) pending_nl++;
                    } else {
                        pending_space = true;
                    }
                    continue;
                }
                if (out.len > 0) {
                    if (out.len >= out.cap) {
                        out.truncated = 1;
                        break;
                    }
                    if (pending_nl > 0) {
                        out.data[out.len++] = '\n';
                        if (pending_nl > 1 && out.len < out.cap) {
                            out.data[out.len++] = '\n';
                        }
                        if (out.len >= out.cap) { out.truncated = 1; break; }
                    } else if (pending_space) {
                        out.data[out.len++] = ' ';
                        if (out.len >= out.cap) { out.truncated = 1; break; }
                    }
                }
                pending_nl = 0;
                pending_space = false;
                if (out.len >= out.cap) { out.truncated = 1; break; }
                out.data[out.len++] = c;
            }
            i += rel;
            if (i >= src_len || out.truncated) break;
        }
        uint8_t c = src[i];
        if (c == '&') {
            uint8_t dec[4];
            size_t dlen = 0;
            size_t used = decode_entity(src + i, src_len - i, dec, &dlen);
            for (size_t k = 0; k < dlen && out.len < out.cap; ++k) {
                if (is_ws(dec[k])) { pending_space = true; }
                else {
                    if (pending_space && out.len > 0) { out.data[out.len++] = ' '; pending_space = false; }
                    if (out.len < out.cap) out.data[out.len++] = dec[k];
                    else out.truncated = 1;
                }
            }
            i += used;
        } else if (c == '<') {
            if (i + 4 <= src_len && memcmp(src + i, "<!--", 4) == 0) {
                size_t j = i + 4;
                bool closed = false;
                while (j + 2 < src_len) {
                    j += rc_asm_find_byte(src + j, src_len - j, '-');
                    if (j + 2 < src_len && src[j + 1] == '-' && src[j + 2] == '>') {
                        i = j + 3;
                        closed = true;
                        break;
                    }
                    j++;
                }
                if (!closed) break;
                continue;
            }
            size_t ns = i + 1;
            bool is_close = false;
            if (ns < src_len && src[ns] == '/') { is_close = true; ns++; }
            size_t ne = ns;
            while (ne < src_len && is_name_char(src[ne])) ne++;
            size_t nlen = ne - ns;
            size_t gt = ne;
            while (gt < src_len && src[gt] != '>') gt++;
            size_t after = gt < src_len ? gt + 1 : src_len;
            if (!is_close && nlen > 0 &&
                (eq_ci(src + ns, nlen, "script", 6) ||
                 eq_ci(src + ns, nlen, "style", 5) ||
                 eq_ci(src + ns, nlen, "noscript", 8) ||
                 eq_ci(src + ns, nlen, "svg", 3))) {
                char low[16];
                size_t cl = nlen < 15 ? nlen : 15;
                for (size_t k = 0; k < cl; ++k) low[k] = (char)to_lower(src[ns + k]);
                size_t cend = after;
                i = find_raw_close(src, src_len, after, low, cl, &cend);
                continue;
            }
            if (nlen > 0 && (eq_ci(src + ns, nlen, "p", 1) || eq_ci(src + ns, nlen, "div", 3) ||
                             eq_ci(src + ns, nlen, "br", 2) || eq_ci(src + ns, nlen, "li", 2) ||
                             (nlen == 2 && to_lower(src[ns]) == 'h'))) {
                if (pending_nl < 1) pending_nl = 1;
            }
            i = after;
        } else {
            i++;
        }
    }
    buf_trim_utf8_tail(&out);
    *out_len = out.len;
    return out.truncated;
}
