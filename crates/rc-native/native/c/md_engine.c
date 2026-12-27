/* Zero-DOM single-pass C11 + AVX2 HTML-to-Markdown, metadata, links, and JSON-LD engine.
 * Runs in strict O(N) time with an explicit bounded stack (zero recursion). */

#include "md_engine.h"

#include <stdbool.h>
#include <stdlib.h>
#include <string.h>
#ifdef __AVX2__
#include <immintrin.h>
#endif

#define RC_MAX_DEPTH 512
#define RC_MAX_ATTRS 256
#define RC_MAX_META_BYTES (16 * 1024)
#define RC_MAX_LINKS_BYTES (512 * 1024)
#define RC_MAX_JSONLD_BYTES (512 * 1024)
#define RC_MAX_PRE_BYTES (256 * 1024)
#define RC_MAX_INLINE_BYTES (16 * 1024)

#ifdef __AVX2__
static inline __attribute__((always_inline)) size_t inline_find_byte(const uint8_t *buf, size_t len,
                                                                     uint8_t needle) {
    size_t i = 0;
    if (len >= 32) {
        const __m256i v_needle = _mm256_set1_epi8((char)needle);
        for (; i + 64 <= len; i += 64) {
            __m256i v0 = _mm256_loadu_si256((const __m256i *)(const void *)(buf + i));
            uint32_t m0 = (uint32_t)_mm256_movemask_epi8(_mm256_cmpeq_epi8(v0, v_needle));
            if (m0) return i + (size_t)__builtin_ctz(m0);
            __m256i v1 = _mm256_loadu_si256((const __m256i *)(const void *)(buf + i + 32));
            uint32_t m1 = (uint32_t)_mm256_movemask_epi8(_mm256_cmpeq_epi8(v1, v_needle));
            if (m1) return i + 32 + (size_t)__builtin_ctz(m1);
        }
        if (i + 32 <= len) {
            __m256i v = _mm256_loadu_si256((const __m256i *)(const void *)(buf + i));
            uint32_t m = (uint32_t)_mm256_movemask_epi8(_mm256_cmpeq_epi8(v, v_needle));
            if (m) return i + (size_t)__builtin_ctz(m);
            i += 32;
        }
        if (i < len) {
            __m256i v = _mm256_loadu_si256((const __m256i *)(const void *)(buf + len - 32));
            uint32_t m = (uint32_t)_mm256_movemask_epi8(_mm256_cmpeq_epi8(v, v_needle));
            if (m) return (len - 32) + (size_t)__builtin_ctz(m);
            return len;
        }
        return len;
    }
    if (len >= 16) {
        const __m128i v_needle = _mm_set1_epi8((char)needle);
        __m128i v0 = _mm_loadu_si128((const __m128i *)(const void *)buf);
        uint32_t m0 = (uint32_t)_mm_movemask_epi8(_mm_cmpeq_epi8(v0, v_needle));
        if (m0) return (size_t)__builtin_ctz(m0);
        if (len > 16) {
            __m128i v1 = _mm_loadu_si128((const __m128i *)(const void *)(buf + len - 16));
            uint32_t m1 = (uint32_t)_mm_movemask_epi8(_mm_cmpeq_epi8(v1, v_needle));
            if (m1) return (len - 16) + (size_t)__builtin_ctz(m1);
        }
        return len;
    }
    for (; i < len; ++i) {
        if (buf[i] == needle) return i;
    }
    return len;
}

/* '<', '&' and NUL each sit alone at their low nibble, so one shuffle finds all three. */
#define TEXT_BREAK_ROW 0, -128, -128, -128, -128, -128, '&', -128, -128, -128, -128, -128, '<', -128, \
                       -128, -128

static inline __attribute__((always_inline)) uint32_t text_break_mask(const uint8_t *p) {
    const __m256i tbl = _mm256_setr_epi8(TEXT_BREAK_ROW, TEXT_BREAK_ROW);
    __m256i v = _mm256_loadu_si256((const __m256i *)(const void *)p);
    return (uint32_t)_mm256_movemask_epi8(_mm256_cmpeq_epi8(_mm256_shuffle_epi8(tbl, v), v));
}

static inline __attribute__((always_inline)) size_t inline_find_text_break(const uint8_t *buf,
                                                                           size_t len) {
    size_t i = 0;
    if (len >= 32) {
        for (; i + 32 <= len; i += 32) {
            uint32_t m = text_break_mask(buf + i);
            if (m) return i + (size_t)__builtin_ctz(m);
        }
        if (i < len) {
            uint32_t m = text_break_mask(buf + len - 32);
            if (m) return (len - 32) + (size_t)__builtin_ctz(m);
        }
        return len;
    }
    for (; i < len; ++i) {
        uint8_t c = buf[i];
        if (c == '<' || c == '&' || c == 0) return i;
    }
    return len;
}
#else
static inline __attribute__((always_inline)) size_t inline_find_byte(const uint8_t *buf, size_t len,
                                                                     uint8_t needle) {
    return rc_asm_find_byte(buf, len, needle);
}

static inline __attribute__((always_inline)) size_t inline_find_text_break(const uint8_t *buf,
                                                                           size_t len) {
    return rc_asm_find_text_break(buf, len);
}
#endif

static inline uint8_t to_lower(uint8_t c) {
    return (c >= 'A' && c <= 'Z') ? (uint8_t)(c | 0x20) : c;
}

/* 256-entry LUT for HTML ASCII whitespace: {' ', '\t', '\n', '\r', '\f'}. */
static const uint8_t WS_LUT[256] = {
    /* 0x00..0x0F */ 0,0,0,0,0,0,0,0, 0,1,1,0,1,1,0,0,
    /* 0x10..0x1F */ 0,0,0,0,0,0,0,0, 0,0,0,0,0,0,0,0,
    /* 0x20..0x2F */ 1,0,0,0,0,0,0,0, 0,0,0,0,0,0,0,0,
};

static inline bool is_ws(uint8_t c) {
    return WS_LUT[c] != 0;
}

/* 256-entry LUT for tag/attribute name characters: [A-Za-z0-9_:-]. */
static const uint8_t NAME_CHAR_LUT[256] = {
    /* 0x00..0x1F */ 0,0,0,0,0,0,0,0, 0,0,0,0,0,0,0,0, 0,0,0,0,0,0,0,0, 0,0,0,0,0,0,0,0,
    /* 0x20..0x2F */ 0,0,0,0,0,0,0,0, 0,0,0,0,0,1,0,0,
    /* 0x30..0x3F */ 1,1,1,1,1,1,1,1, 1,1,1,0,0,0,0,0,
    /* 0x40..0x4F */ 0,1,1,1,1,1,1,1, 1,1,1,1,1,1,1,1,
    /* 0x50..0x5F */ 1,1,1,1,1,1,1,1, 1,1,1,0,0,0,0,1,
    /* 0x60..0x6F */ 0,1,1,1,1,1,1,1, 1,1,1,1,1,1,1,1,
    /* 0x70..0x7F */ 1,1,1,1,1,1,1,1, 1,1,1,0,0,0,0,0,
};

static inline bool is_name_char(uint8_t c) {
    return NAME_CHAR_LUT[c] != 0;
}

/* Bytes that end an attribute name: HTML whitespace, '=', '>' and '/'. */
static const uint8_t ATTR_NAME_STOP_LUT[256] = {
    ['\t'] = 1, ['\n'] = 1, ['\f'] = 1, ['\r'] = 1, [' '] = 1,
    ['='] = 1, ['>'] = 1, ['/'] = 1,
};

#ifdef __AVX2__
/* Bit set for each of 16 bytes whose nibble rows share a bit in `lo_tbl` and `hi_tbl`. */
static inline __attribute__((always_inline)) uint32_t class_mask16(const uint8_t *p, __m128i lo_tbl,
                                                                   __m128i hi_tbl) {
    const __m128i nib = _mm_set1_epi8(0x0F);
    __m128i v = _mm_loadu_si128((const __m128i *)(const void *)p);
    __m128i lo = _mm_shuffle_epi8(lo_tbl, _mm_and_si128(v, nib));
    __m128i hi = _mm_shuffle_epi8(hi_tbl, _mm_and_si128(_mm_srli_epi16(v, 4), nib));
    __m128i none = _mm_cmpeq_epi8(_mm_and_si128(lo, hi), _mm_setzero_si128());
    return ~(uint32_t)_mm_movemask_epi8(none) & 0xFFFF;
}
#endif

/* Index of the first byte at or after `i` that is not a tag-name character. */
static inline __attribute__((always_inline)) size_t skip_name(const uint8_t *src, size_t len,
                                                              size_t i) {
#ifdef __AVX2__
    if (len - i >= 16) {
        /* Rows: 1 = '-', 2 = '0'-':', 4 = letters 0x_1-0x_F, 8 = letters 0x_0-0x_A, 16 = '_'. */
        const __m128i lo = _mm_setr_epi8(10, 14, 14, 14, 14, 14, 14, 14, 14, 14, 14, 4, 4, 5, 4, 20);
        const __m128i hi = _mm_setr_epi8(0, 0, 1, 2, 4, 24, 4, 8, 0, 0, 0, 0, 0, 0, 0, 0);
        uint32_t stop = ~class_mask16(src + i, lo, hi) & 0xFFFF;
        if (stop) return i + (size_t)__builtin_ctz(stop);
        i += 16;
    }
#endif
    while (i < len && is_name_char(src[i])) i++;
    return i;
}

/* Index of the first byte at or after `i` that ends an attribute name. */
static inline __attribute__((always_inline)) size_t skip_attr_name(const uint8_t *src, size_t len,
                                                                   size_t i) {
#ifdef __AVX2__
    if (len - i >= 16) {
        /* Rows: 1 = tab, LF, FF, CR; 2 = space, '/'; 4 = '=', '>'. */
        const __m128i lo = _mm_setr_epi8(2, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 0, 1, 5, 4, 2);
        const __m128i hi = _mm_setr_epi8(1, 0, 2, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
        uint32_t stop = class_mask16(src + i, lo, hi);
        if (stop) return i + (size_t)__builtin_ctz(stop);
        i += 16;
    }
#endif
    while (i < len && !ATTR_NAME_STOP_LUT[src[i]]) i++;
    return i;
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

static void buf_push_slow(RcBuf *b, const uint8_t *src, size_t n) {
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

/* `cap` never exceeds `limit`, so spare capacity alone proves the write is allowed. */
static inline void buf_push_bytes(RcBuf *b, const uint8_t *src, size_t n) {
    if (n > 0 && n <= b->cap - b->len && !b->truncated) {
        memcpy(b->data + b->len, src, n);
        b->len += n;
        return;
    }
    buf_push_slow(b, src, n);
}

static inline void buf_push_byte(RcBuf *b, uint8_t c) {
    if (b->len < b->cap && !b->truncated) {
        b->data[b->len++] = c;
        return;
    }
    buf_push_slow(b, &c, 1);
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

static void push_decoded_attr(RcBuf *dst, const uint8_t *val, size_t len);

static void buf_set_once_decoded(RcBuf *dst, const uint8_t *src, size_t len) {
    if (dst->len == 0 && len > 0) {
        push_decoded_attr(dst, src, len);
    }
}

/* --- XXH64 + SimHash64 --- */

uint64_t rc_c_xxh64(const uint8_t *buf, size_t len, uint64_t seed) {
    return rc_asm_xxh64(buf, len, seed);
}

/* ASCII byte to its lowercased SimHash token byte; 0 ends a token. */
static const uint8_t TOKEN_LUT[256] = {
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x23, 0x24, 0x25, 0x26, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2D, 0x00, 0x00,
    0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x40, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x6B, 0x6C, 0x6D, 0x6E, 0x6F,
    0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x00, 0x00, 0x00, 0x5E, 0x5F,
    0x60, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x6B, 0x6C, 0x6D, 0x6E, 0x6F,
    0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x00, 0x00, 0x00, 0x7E, 0x7F,
};

#define XXH_P1 0x9E3779B185EBCA87ULL
#define XXH_P2 0xC2B2AE3D27D4EB4FULL
#define XXH_P3 0x165667B19E3779F9ULL
#define XXH_P4 0x85EBCA77C2B2AE63ULL
#define XXH_P5 0x27D4EB2F165667C5ULL

static inline uint64_t rotl64(uint64_t x, int r) {
    return (x << r) | (x >> (64 - r));
}

static inline uint64_t read_le64(const uint8_t *p) {
    uint64_t v;
    memcpy(&v, p, sizeof(v));
    return v;
}

static inline uint64_t xxh_round(uint64_t acc, uint64_t inp) {
    return rotl64(acc + inp * XXH_P2, 31) * XXH_P1;
}

static inline __attribute__((always_inline)) uint64_t xxh64_avalanche(uint64_t h) {
    h = (h ^ (h >> 33)) * XXH_P2;
    h = (h ^ (h >> 29)) * XXH_P3;
    return h ^ (h >> 32);
}

/* Inline XXH64 so no call clobbers the live SimHash vector registers. */
static inline __attribute__((always_inline)) uint64_t xxh64_token(const uint8_t *p, size_t len,
                                                                  uint64_t seed) {
    const uint8_t *end = p + len;
    uint64_t h;
    if (__builtin_expect(len >= 32, 0)) {
        uint64_t v[4] = { seed + XXH_P1 + XXH_P2, seed + XXH_P2, seed, seed - XXH_P1 };
        do {
            for (int k = 0; k < 4; ++k) v[k] = xxh_round(v[k], read_le64(p + 8 * k));
            p += 32;
        } while (end - p >= 32);
        h = rotl64(v[0], 1) + rotl64(v[1], 7) + rotl64(v[2], 12) + rotl64(v[3], 18);
        for (int k = 0; k < 4; ++k) h = (h ^ xxh_round(0, v[k])) * XXH_P1 + XXH_P4;
    } else {
        h = seed + XXH_P5;
    }
    h += len;
    for (; end - p >= 8; p += 8) {
        h = rotl64(h ^ xxh_round(0, read_le64(p)), 27) * XXH_P1 + XXH_P4;
    }
    if (end - p >= 4) {
        uint32_t w;
        memcpy(&w, p, sizeof(w));
        h = rotl64(h ^ ((uint64_t)w * XXH_P1), 23) * XXH_P2 + XXH_P3;
        p += 4;
    }
    for (; p < end; ++p) {
        h = rotl64(h ^ ((uint64_t)*p * XXH_P5), 11) * XXH_P1;
    }
    return xxh64_avalanche(h);
}

#ifdef __AVX2__
/* Bit-sliced counters: plane k holds bit k of 256 independent counts (4 lanes x 64 bits). */
#define SIM_SEED 0x51A7A540ULL
#define SIM_BLOCK 64
#define SIM_PLANES 13
#define SIM_FLUSH_BLOCKS 256

typedef struct SimAcc {
    __m256i planes[SIM_PLANES];
    uint64_t pending[SIM_BLOCK + 4];
    int32_t totals[64];
    size_t npending;
    size_t blocks;
    uint64_t features;
} SimAcc;

static inline __attribute__((always_inline)) void sim_csa(__m256i *hi, __m256i *lo, __m256i a,
                                                          __m256i b, __m256i c) {
    __m256i u = _mm256_xor_si256(a, b);
    *hi = _mm256_or_si256(_mm256_and_si256(a, b), _mm256_and_si256(u, c));
    *lo = _mm256_xor_si256(u, c);
}

static inline __attribute__((always_inline)) __m256i sim_load(const SimAcc *a, size_t k) {
    return _mm256_loadu_si256((const __m256i *)(const void *)&a->pending[4 * k]);
}

/* Harley-Seal carry-save step over 16 vectors (64 hashes). */
static __attribute__((noinline)) void sim_block(SimAcc *a) {
    __m256i ones = a->planes[0], twos = a->planes[1], fours = a->planes[2], eights = a->planes[3];
    __m256i t0, t1, f0, f1, e0, e1, carry;
    sim_csa(&t0, &ones, ones, sim_load(a, 0), sim_load(a, 1));
    sim_csa(&t1, &ones, ones, sim_load(a, 2), sim_load(a, 3));
    sim_csa(&f0, &twos, twos, t0, t1);
    sim_csa(&t0, &ones, ones, sim_load(a, 4), sim_load(a, 5));
    sim_csa(&t1, &ones, ones, sim_load(a, 6), sim_load(a, 7));
    sim_csa(&f1, &twos, twos, t0, t1);
    sim_csa(&e0, &fours, fours, f0, f1);
    sim_csa(&t0, &ones, ones, sim_load(a, 8), sim_load(a, 9));
    sim_csa(&t1, &ones, ones, sim_load(a, 10), sim_load(a, 11));
    sim_csa(&f0, &twos, twos, t0, t1);
    sim_csa(&t0, &ones, ones, sim_load(a, 12), sim_load(a, 13));
    sim_csa(&t1, &ones, ones, sim_load(a, 14), sim_load(a, 15));
    sim_csa(&f1, &twos, twos, t0, t1);
    sim_csa(&e1, &fours, fours, f0, f1);
    sim_csa(&carry, &eights, eights, e0, e1);
    a->planes[0] = ones;
    a->planes[1] = twos;
    a->planes[2] = fours;
    a->planes[3] = eights;
    for (size_t k = 4; k < SIM_PLANES && !_mm256_testz_si256(carry, carry); ++k) {
        __m256i next = _mm256_and_si256(a->planes[k], carry);
        a->planes[k] = _mm256_xor_si256(a->planes[k], carry);
        carry = next;
    }
}

/* Folds the planes into totals; 256 blocks bound each position at 16,384, within int16_t. */
static void sim_flush(SimAcc *a) {
    const __m256i bit = _mm256_setr_epi16(1, 2, 4, 8, 16, 32, 64, 128,
                                          1, 2, 4, 8, 16, 32, 64, 128);
    __m256i acc[4];
    for (int q = 0; q < 4; ++q) acc[q] = _mm256_setzero_si256();
    for (int k = 0; k < SIM_PLANES; ++k) {
        if (_mm256_testz_si256(a->planes[k], a->planes[k])) continue;
        const __m256i weight = _mm256_set1_epi16((short)(1 << k));
        uint64_t lanes[4];
        _mm256_storeu_si256((__m256i *)(void *)lanes, a->planes[k]);
        a->planes[k] = _mm256_setzero_si256();
        for (int l = 0; l < 4; ++l) {
            for (int q = 0; q < 4; ++q) {
                uint32_t pair = (uint32_t)(lanes[l] >> (16 * q)) & 0xFFFF;
                __m256i v = _mm256_setr_m128i(_mm_set1_epi16((short)(pair & 0xFF)),
                                              _mm_set1_epi16((short)(pair >> 8)));
                __m256i on = _mm256_cmpeq_epi16(_mm256_and_si256(v, bit), bit);
                acc[q] = _mm256_add_epi16(acc[q], _mm256_and_si256(on, weight));
            }
        }
    }
    for (int q = 0; q < 4; ++q) {
        int32_t *dst = &a->totals[16 * q];
        __m256i lo = _mm256_cvtepi16_epi32(_mm256_castsi256_si128(acc[q]));
        __m256i hi = _mm256_cvtepi16_epi32(_mm256_extracti128_si256(acc[q], 1));
        __m256i *d0 = (__m256i *)(void *)dst, *d1 = (__m256i *)(void *)(dst + 8);
        _mm256_storeu_si256(d0, _mm256_add_epi32(_mm256_loadu_si256(d0), lo));
        _mm256_storeu_si256(d1, _mm256_add_epi32(_mm256_loadu_si256(d1), hi));
    }
    a->blocks = 0;
}

static void sim_drain(SimAcc *a) {
    sim_block(a);
    a->features += SIM_BLOCK;
    a->npending -= SIM_BLOCK;
    memcpy(a->pending, a->pending + SIM_BLOCK, 4 * sizeof(a->pending[0]));
    if (++a->blocks == SIM_FLUSH_BLOCKS) sim_flush(a);
}

static inline __attribute__((always_inline)) void sim_add(SimAcc *a, uint64_t h) {
    a->pending[a->npending++] = h;
    if (__builtin_expect(a->npending >= SIM_BLOCK, 0)) sim_drain(a);
}

/* Adds the first `n` (1..4) hashes of `h`. */
static inline __attribute__((always_inline)) void sim_add4(SimAcc *a, __m256i h, size_t n) {
    _mm256_storeu_si256((__m256i *)(void *)&a->pending[a->npending], h);
    a->npending += n;
    if (__builtin_expect(a->npending >= SIM_BLOCK, 0)) sim_drain(a);
}

static uint64_t sim_finish(SimAcc *a) {
    if (a->npending > 0) {
        /* Zero hashes add nothing, so padding keeps the counts exact. */
        memset(&a->pending[a->npending], 0, (SIM_BLOCK - a->npending) * sizeof(a->pending[0]));
        sim_block(a);
        a->features += a->npending;
    }
    sim_flush(a);
    int32_t half = (int32_t)(a->features >> 1);
    uint64_t out = 0;
    for (int b = 0; b < 64; ++b) out |= (uint64_t)(a->totals[b] > half) << b;
    return out;
}

/* Bit set for every byte that cannot be part of an ASCII token. */
static inline __attribute__((always_inline)) uint32_t token_stops(__m256i v) {
    /* Row bits: 1 = 0x00-0x1F, 2 = 0x20-0x2F, 4 = 0x30-0x3F, 8 = 0x50-0x5F and 0x70-0x7F. */
    const __m256i lo_tbl = _mm256_setr_epi8(3, 3, 3, 1, 1, 1, 1, 3, 3, 3, 7, 15, 15, 13, 7, 7,
                                            3, 3, 3, 1, 1, 1, 1, 3, 3, 3, 7, 15, 15, 13, 7, 7);
    const __m256i hi_tbl = _mm256_setr_epi8(1, 1, 2, 4, 0, 8, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0,
                                            1, 1, 2, 4, 0, 8, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0);
    const __m256i nib = _mm256_set1_epi8(0x0F);
    __m256i lo = _mm256_shuffle_epi8(lo_tbl, _mm256_and_si256(v, nib));
    __m256i hi = _mm256_shuffle_epi8(hi_tbl, _mm256_and_si256(_mm256_srli_epi16(v, 4), nib));
    __m256i word = _mm256_cmpeq_epi8(_mm256_and_si256(lo, hi), _mm256_setzero_si256());
    return ~(uint32_t)_mm256_movemask_epi8(word) | (uint32_t)_mm256_movemask_epi8(v);
}

/* Input window tokenized per pass; positions fit in uint16_t. */
#define SIM_WINDOW 2048
#define SIM_MAX_SHORT 15

/* Appends the set bit positions of `bits`; writes up to 8 entries past the end. */
static inline __attribute__((always_inline)) size_t put_positions(uint16_t *dst, size_t n,
                                                                  uint64_t bits, size_t base) {
    size_t count = (size_t)__builtin_popcountll(bits);
    uint16_t *p = dst + n;
    for (size_t done = 0; done < count; done += 8) {
        for (int k = 0; k < 8; ++k) {
            *p++ = (uint16_t)(base + (size_t)_tzcnt_u64(bits));
            bits = _blsr_u64(bits);
        }
    }
    return n + count;
}

/* 64-bit lane multiply by a constant; `narrow` promises that `a` fits in 32 bits. */
static inline __attribute__((always_inline)) __m256i v_mul(__m256i a, uint64_t c, bool narrow) {
    const __m256i lo = _mm256_set1_epi64x((long long)c);
    const __m256i hi = _mm256_set1_epi64x((long long)(c >> 32));
    __m256i cross = _mm256_mul_epu32(a, hi);
    if (!narrow) cross = _mm256_add_epi64(cross, _mm256_mul_epu32(_mm256_srli_epi64(a, 32), lo));
    return _mm256_add_epi64(_mm256_mul_epu32(a, lo), _mm256_slli_epi64(cross, 32));
}

static inline __attribute__((always_inline)) __m256i v_rotl(__m256i x, int r) {
    return _mm256_or_si256(_mm256_slli_epi64(x, r), _mm256_srli_epi64(x, 64 - r));
}

static inline __attribute__((always_inline)) __m256i v_load4(const uint8_t *win,
                                                             const uint16_t *at, size_t off) {
    uint64_t w[4];
    for (int k = 0; k < 4; ++k) memcpy(&w[k], win + at[k] + off, 8);
    __m256i v = _mm256_set_epi64x((long long)w[3], (long long)w[2], (long long)w[1], (long long)w[0]);
    __m256i upper = _mm256_and_si256(_mm256_cmpgt_epi8(v, _mm256_set1_epi8('A' - 1)),
                                     _mm256_cmpgt_epi8(_mm256_set1_epi8('Z' + 1), v));
    return _mm256_or_si256(v, _mm256_and_si256(upper, _mm256_set1_epi8(0x20)));
}

/* XXH64 of four lowercased tokens that all have length `len` (2..15). */
static inline __attribute__((always_inline)) __m256i v_token_hash(const uint8_t *win,
                                                                  const uint16_t *at, size_t len) {
    __m256i h = _mm256_set1_epi64x((long long)(SIM_SEED + XXH_P5 + len));
    __m256i w = v_load4(win, at, 0);
    if (len >= 8) {
        __m256i k = v_mul(v_rotl(v_mul(w, XXH_P2, false), 31), XXH_P1, false);
        h = v_mul(v_rotl(_mm256_xor_si256(h, k), 27), XXH_P1, false);
        h = _mm256_add_epi64(h, _mm256_set1_epi64x((long long)XXH_P4));
        w = len > 8 ? v_load4(win, at, 8) : w;
    }
    size_t rem = len & 7;
    if (rem >= 4) {
        __m256i lo = _mm256_and_si256(w, _mm256_set1_epi64x(0xFFFFFFFFLL));
        h = _mm256_xor_si256(h, v_mul(lo, XXH_P1, true));
        h = v_mul(v_rotl(h, 23), XXH_P2, false);
        h = _mm256_add_epi64(h, _mm256_set1_epi64x((long long)XXH_P3));
        w = _mm256_srli_epi64(w, 32);
        rem -= 4;
    }
    for (; rem > 0; --rem) {
        __m256i b = _mm256_and_si256(w, _mm256_set1_epi64x(0xFF));
        h = _mm256_xor_si256(h, v_mul(b, XXH_P5, true));
        h = v_mul(v_rotl(h, 11), XXH_P1, false);
        w = _mm256_srli_epi64(w, 8);
    }
    h = v_mul(_mm256_xor_si256(h, _mm256_srli_epi64(h, 33)), XXH_P2, false);
    h = v_mul(_mm256_xor_si256(h, _mm256_srli_epi64(h, 29)), XXH_P3, false);
    return _mm256_xor_si256(h, _mm256_srli_epi64(h, 32));
}

/* Hashes `n` same-length tokens; `at` must have room for 3 padding entries. */
static inline __attribute__((always_inline)) void sim_add_tokens(SimAcc *acc, const uint8_t *win,
                                                                 uint16_t *at, size_t n,
                                                                 size_t len) {
    if (n == 0) return;
    for (size_t k = 0; k < 3; ++k) at[n + k] = at[0];
    for (size_t k = 0; k < n; k += 4) {
        size_t left = n - k;
        sim_add4(acc, v_token_hash(win, at + k, len), left < 4 ? left : 4);
    }
}

static void sim_long_token(SimAcc *acc, const uint8_t *p, size_t len) {
    uint8_t tok[64];
    size_t n = len < sizeof(tok) ? len : sizeof(tok);
    for (size_t k = 0; k < n; ++k) tok[k] = TOKEN_LUT[p[k]];
    sim_add(acc, xxh64_token(tok, n, SIM_SEED));
}

/* Hashes the byte trigrams of a non-ASCII run; longer runs advance one CJK character. */
static void sim_wide_run(SimAcc *acc, const uint8_t *p, size_t run) {
    size_t step = run > 6 ? 3 : 1;
    size_t j = 0;
    if (step == 3) {
        const __m128i lo = _mm_setr_epi8(0, 1, 2, -1, -1, -1, -1, -1, 3, 4, 5, -1, -1, -1, -1, -1);
        const __m128i hi = _mm_setr_epi8(6, 7, 8, -1, -1, -1, -1, -1, 9, 10, 11, -1, -1, -1, -1, -1);
        for (; j + 16 <= run; j += 12) {
            __m128i b = _mm_loadu_si128((const __m128i *)(const void *)(p + j));
            __m256i x = _mm256_setr_m128i(_mm_shuffle_epi8(b, lo), _mm_shuffle_epi8(b, hi));
            x = _mm256_xor_si256(x, _mm256_set1_epi64x((long long)SIM_SEED));
            x = _mm256_add_epi64(x, _mm256_set1_epi64x((long long)0x9E3779B97F4A7C15ULL));
            x = v_mul(_mm256_xor_si256(x, _mm256_srli_epi64(x, 30)), 0xBF58476D1CE4E5B9ULL, false);
            x = v_mul(_mm256_xor_si256(x, _mm256_srli_epi64(x, 27)), 0x94D049BB133111EBULL, false);
            sim_add4(acc, _mm256_xor_si256(x, _mm256_srli_epi64(x, 31)), 4);
        }
    }
    for (; j + 3 <= run; j += step) {
        uint64_t x = ((uint64_t)p[j] | ((uint64_t)p[j + 1] << 8) | ((uint64_t)p[j + 2] << 16)) ^
                     SIM_SEED;
        x += 0x9E3779B97F4A7C15ULL;
        x = (x ^ (x >> 30)) * 0xBF58476D1CE4E5B9ULL;
        x = (x ^ (x >> 27)) * 0x94D049BB133111EBULL;
        sim_add(acc, x ^ (x >> 31));
    }
}

/* Groups a window's tokens by length so each group hashes without length branches. */
static void sim_hash_tokens(SimAcc *acc, const uint8_t *win, const uint16_t *starts,
                            const uint16_t *ends, size_t n) {
    /* A window holds at most SIM_WINDOW / (len + 1) + 1 tokens of one length. */
    enum { ROW_PAD = 5 };
    uint16_t slots[SIM_WINDOW * 2 + SIM_WINDOW / 2 + 17 * ROW_PAD];
    uint16_t *row[17];
    size_t count[17] = {0};
    size_t used = 0;
    for (size_t len = 1; len <= 16; ++len) {
        row[len] = slots + used;
        used += SIM_WINDOW / (len + 1) + ROW_PAD;
    }
    for (size_t k = 0; k < n; ++k) {
        size_t len = (size_t)(ends[k] - starts[k]);
        if (__builtin_expect(len > SIM_MAX_SHORT, 0)) {
            sim_long_token(acc, win + starts[k], len);
            continue;
        }
        row[len][count[len]++] = starts[k];
    }
#define SIM_ROW(len) sim_add_tokens(acc, win, row[len], count[len], len)
    SIM_ROW(2);
    SIM_ROW(3);
    SIM_ROW(4);
    SIM_ROW(5);
    SIM_ROW(6);
    SIM_ROW(7);
    SIM_ROW(8);
    SIM_ROW(9);
    SIM_ROW(10);
    SIM_ROW(11);
    SIM_ROW(12);
    SIM_ROW(13);
    SIM_ROW(14);
    SIM_ROW(15);
#undef SIM_ROW
}

uint64_t rc_c_simhash64(const uint8_t *buf, size_t len) {
    SimAcc acc;
    memset(&acc, 0, sizeof(acc));
    /* Item k spans [starts[k], ends[k]). */
    uint16_t starts[SIM_WINDOW / 2 + 8], ends[SIM_WINDOW / 2 + 8];
    uint16_t wide_starts[SIM_WINDOW / 2 + 8], wide_ends[SIM_WINDOW / 2 + 8];
    uint8_t tail[SIM_WINDOW + 64];
    size_t pos = 0;
    while (pos < len) {
        const uint8_t *win = buf + pos;
        size_t left = len - pos;
        size_t wlen = left < SIM_WINDOW ? left : SIM_WINDOW;
        if (left < SIM_WINDOW + 16) {
            /* Zero padding acts as separators and keeps the 16-byte token loads in bounds. */
            memcpy(tail, win, left);
            memset(tail + left, 0, sizeof(tail) - left);
            win = tail;
        }
        size_t ns = 0, ne = 0, ws = 0, we = 0;
        uint64_t in_tok = 0, in_wide = 0;
        for (size_t b = 0; b < wlen; b += 64) {
            __m256i v0 = _mm256_loadu_si256((const __m256i *)(const void *)(win + b));
            __m256i v1 = _mm256_loadu_si256((const __m256i *)(const void *)(win + b + 32));
            uint64_t tok = ~((uint64_t)token_stops(v0) | ((uint64_t)token_stops(v1) << 32));
            uint64_t wide = (uint64_t)(uint32_t)_mm256_movemask_epi8(v0) |
                            ((uint64_t)(uint32_t)_mm256_movemask_epi8(v1) << 32);
            uint64_t prev = (tok << 1) | in_tok;
            ns = put_positions(starts, ns, tok & ~prev, b);
            ne = put_positions(ends, ne, ~tok & prev, b);
            in_tok = tok >> 63;
            if (wide | in_wide) {
                prev = (wide << 1) | in_wide;
                ws = put_positions(wide_starts, ws, wide & ~prev, b);
                we = put_positions(wide_ends, we, ~wide & prev, b);
                in_wide = wide >> 63;
            }
        }
        size_t next = pos + wlen;
        if (ns > ne || ws > we) {
            /* One item is still open: close it at the end of input, else rescan it whole. */
            size_t open = ns > ne ? starts[ns - 1] : wide_starts[ws - 1];
            if (wlen == left) {
                if (ns > ne) ends[ne++] = (uint16_t)wlen;
                else wide_ends[we++] = (uint16_t)wlen;
            } else if (open > 0) {
                next = pos + open;
            } else {
                /* The item fills the window, so it is the only one here. */
                size_t end = wlen;
                if (ns > ne) {
                    while (end < left && TOKEN_LUT[win[end]] != 0) ++end;
                    sim_long_token(&acc, win, end);
                } else {
                    while (end < left && win[end] >= 0x80) ++end;
                    sim_wide_run(&acc, win, end);
                }
                pos += end;
                continue;
            }
        }
        sim_hash_tokens(&acc, win, starts, ends, ne);
        for (size_t k = 0; k < we; ++k) {
            sim_wide_run(&acc, win + wide_starts[k], (size_t)(wide_ends[k] - wide_starts[k]));
        }
        pos = next;
    }
    if (acc.features == 0 && acc.npending == 0) {
        return rc_asm_xxh64(buf, len, 0);
    }
    return sim_finish(&acc);
}
#else
typedef struct SimAcc {
    int32_t lanes[64];
} SimAcc;

static inline void sim_init(SimAcc *a) {
    memset(a, 0, sizeof(*a));
}

static inline void sim_add(SimAcc *a, uint64_t h) {
    rc_asm_simhash_acc64(a->lanes, h);
}

static inline uint64_t sim_finish(const SimAcc *a, uint64_t features) {
    (void)features;
    uint64_t out = 0;
    for (int b = 0; b < 64; ++b) {
        if (a->lanes[b] > 0) out |= (1ULL << b);
    }
    return out;
}

uint64_t rc_c_simhash64(const uint8_t *buf, size_t len) {
    SimAcc acc;
    sim_init(&acc);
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
                    uint64_t x = ((uint64_t)buf[j] | ((uint64_t)buf[j + 1] << 8) |
                                  ((uint64_t)buf[j + 2] << 16)) ^ 0x51A7A540ULL;
                    x += 0x9E3779B97F4A7C15ULL;
                    x = (x ^ (x >> 30)) * 0xBF58476D1CE4E5B9ULL;
                    x = (x ^ (x >> 27)) * 0x94D049BB133111EBULL;
                    sim_add(&acc, x ^ (x >> 31));
                    ++features;
                }
            }
            continue;
        }
        if (TOKEN_LUT[buf[i]] == 0) {
            ++i;
            continue;
        }
        uint8_t tok[64];
        size_t tlen = 0;
        for (uint8_t c; i < len && (c = TOKEN_LUT[buf[i]]) != 0; ++i) {
            if (tlen < sizeof(tok)) tok[tlen++] = c;
        }
        if (tlen >= 2) {
            sim_add(&acc, xxh64_token(tok, tlen, 0x51A7A540ULL));
            ++features;
        }
    }
    if (features == 0) {
        return rc_asm_xxh64(buf, len, 0);
    }
    return sim_finish(&acc, features);
}
#endif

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

/* HTML5 maps numeric C1 references through Windows-1252. */
static const uint16_t CP1252_C1[32] = {
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021,
    0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x008D, 0x017D, 0x008F,
    0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178
};

static inline __attribute__((always_inline)) uint16_t lookup_named_entity(const uint8_t *e, size_t elen) {
    if (elen < 2 || elen > 6) return 0;
    switch (((uint32_t)elen << 8) | (uint32_t)e[0]) {
    case (2U << 8) | 'l':
        return e[1] == 't' ? '<' : 0;
    case (2U << 8) | 'g':
        return e[1] == 't' ? '>' : 0;
    case (3U << 8) | 'a':
        return (e[1] == 'm' && e[2] == 'p') ? '&' : 0;
    case (3U << 8) | 'r':
        return (e[1] == 'e' && e[2] == 'g') ? 0x00AE : 0;
    case (3U << 8) | 'y':
        return (e[1] == 'e' && e[2] == 'n') ? 0x00A5 : 0;
    case (3U << 8) | 'd':
        return (e[1] == 'e' && e[2] == 'g') ? 0x00B0 : 0;
    case (4U << 8) | 'q':
        return memcmp(e + 1, "uot", 3) == 0 ? '"' : 0;
    case (4U << 8) | 'a':
        return memcmp(e + 1, "pos", 3) == 0 ? '\'' : 0;
    case (4U << 8) | 'n':
        return memcmp(e + 1, "bsp", 3) == 0 ? ' ' : 0;
    case (4U << 8) | 'c':
        if (memcmp(e + 1, "opy", 3) == 0) return 0x00A9;
        if (memcmp(e + 1, "ent", 3) == 0) return 0x00A2;
        return 0;
    case (4U << 8) | 'e':
        return memcmp(e + 1, "uro", 3) == 0 ? 0x20AC : 0;
    case (4U << 8) | 'b':
        return memcmp(e + 1, "ull", 3) == 0 ? 0x2022 : 0;
    case (4U << 8) | 'l':
        return memcmp(e + 1, "arr", 3) == 0 ? 0x2190 : 0;
    case (4U << 8) | 'u':
        return memcmp(e + 1, "arr", 3) == 0 ? 0x2191 : 0;
    case (4U << 8) | 'r':
        return memcmp(e + 1, "arr", 3) == 0 ? 0x2192 : 0;
    case (4U << 8) | 'd':
        return memcmp(e + 1, "arr", 3) == 0 ? 0x2193 : 0;
    case (4U << 8) | 's':
        return memcmp(e + 1, "ect", 3) == 0 ? 0x00A7 : 0;
    case (4U << 8) | 'p':
        return memcmp(e + 1, "ara", 3) == 0 ? 0x00B6 : 0;
    case (5U << 8) | 'm':
        return memcmp(e + 1, "dash", 4) == 0 ? 0x2014 : 0;
    case (5U << 8) | 'n':
        return memcmp(e + 1, "dash", 4) == 0 ? 0x2013 : 0;
    case (5U << 8) | 't':
        if (memcmp(e + 1, "rade", 4) == 0) return 0x2122;
        if (memcmp(e + 1, "imes", 4) == 0) return 0x00D7;
        return 0;
    case (5U << 8) | 'l':
        if (memcmp(e + 1, "aquo", 4) == 0) return 0x00AB;
        if (memcmp(e + 1, "squo", 4) == 0) return 0x2018;
        if (memcmp(e + 1, "dquo", 4) == 0) return 0x201C;
        return 0;
    case (5U << 8) | 'r':
        if (memcmp(e + 1, "aquo", 4) == 0) return 0x00BB;
        if (memcmp(e + 1, "squo", 4) == 0) return 0x2019;
        if (memcmp(e + 1, "dquo", 4) == 0) return 0x201D;
        return 0;
    case (5U << 8) | 'p':
        return memcmp(e + 1, "ound", 4) == 0 ? 0x00A3 : 0;
    case (6U << 8) | 'h':
        return memcmp(e + 1, "ellip", 5) == 0 ? 0x2026 : 0;
    case (6U << 8) | 'd':
        return memcmp(e + 1, "ivide", 5) == 0 ? 0x00F7 : 0;
    case (6U << 8) | 'p':
        return memcmp(e + 1, "lusmn", 5) == 0 ? 0x00B1 : 0;
    case (6U << 8) | 'm':
        return memcmp(e + 1, "iddot", 5) == 0 ? 0x00B7 : 0;
    default:
        return 0;
    }
}

static inline __attribute__((always_inline)) size_t decode_entity(const uint8_t *src, size_t len,
                                                                  uint8_t out[4], size_t *out_len) {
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
        bool hex = e[1] == 'x' || e[1] == 'X';
        uint32_t base = hex ? 16 : 10;
        uint32_t cp = 0;
        bool ok = false;
        for (size_t j = hex ? 2 : 1; j < elen; ++j) {
            uint8_t c = to_lower(e[j]);
            uint32_t d;
            if (c >= '0' && c <= '9') d = (uint32_t)(c - '0');
            else if (hex && c >= 'a' && c <= 'f') d = (uint32_t)(c - 'a' + 10);
            else { ok = false; break; }
            /* Saturate above the Unicode range so later digits cannot wrap back into it. */
            if (cp <= 0x10FFFF) cp = cp * base + d;
            ok = true;
        }
        if (ok) {
            if (cp == 0) cp = 0xFFFD;
            if (cp >= 0x80 && cp <= 0x9F) cp = CP1252_C1[cp - 0x80];
            *out_len = encode_utf8(cp, out);
            return semi + 1;
        }
    }
    uint16_t named_cp = lookup_named_entity(e, elen);
    if (named_cp != 0) {
        *out_len = encode_utf8(named_cp, out);
        return semi + 1;
    }
    out[0] = '&';
    *out_len = 1;
    return 1;
}

static void push_decoded_attr(RcBuf *dst, const uint8_t *val, size_t len) {
    size_t i = 0;
    while (i < len && !dst->truncated) {
        size_t rel = inline_find_byte(val + i, len - i, '&');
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

static inline __attribute__((always_inline)) size_t find_raw_close(const uint8_t *src, size_t len,
                                                                   size_t from, const char *name,
                                                                   size_t nlen,
                                                                   size_t *content_end) {
    size_t i = from;
    while (i < len) {
        size_t lt = inline_find_byte(src + i, len - i, '<');
        i += lt;
        if (i + 2 + nlen >= len) {
            *content_end = len;
            return len;
        }
        if (src[i + 1] == '/' && eq_ci(src + i + 2, nlen, name, nlen)) {
            size_t after = i + 2 + nlen;
            if (after < len && (src[after] == '>' || is_ws(src[after]) || src[after] == '/')) {
                *content_end = i;
                size_t gt = inline_find_byte(src + after, len - after, '>');
                return (after + gt < len) ? (after + gt + 1) : len;
            }
        }
        ++i;
    }
    *content_end = len;
    return len;
}

/* Returns the index past the comment opened at `i`, or `len` if it never closes. */
static inline __attribute__((always_inline)) size_t skip_comment(const uint8_t *src, size_t len,
                                                                 size_t i) {
    size_t j = i + 4;
    if (j < len && src[j] == '>') return j + 1;
    if (j + 1 < len && src[j] == '-' && src[j + 1] == '>') return j + 2;
    while (j + 2 < len) {
        j += inline_find_byte(src + j, len - j, '-');
        if (j + 2 < len && src[j + 1] == '-') {
            if (src[j + 2] == '>') return j + 3;
            if (src[j + 2] == '!' && j + 3 < len && src[j + 3] == '>') return j + 4;
        }
        j++;
    }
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
        i = skip_attr_name(src, len, i);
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
                size_t rel = inline_find_byte(src + i, len - i, q);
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

/* Returns the index past the close matching one already-open <name>, honoring nesting. */
static size_t find_nested_close(const uint8_t *src, size_t len, size_t from,
                                const char *name, size_t nlen) {
    static const char *const RAW[] = { "script", "style", "textarea" };
    TagAttrs scratch;
    size_t depth = 1;
    size_t i = from;
    while (i < len) {
        i += inline_find_byte(src + i, len - i, '<');
        if (i >= len) break;
        if (i + 4 <= len && memcmp(src + i, "<!--", 4) == 0) {
            i = skip_comment(src, len, i);
            continue;
        }
        size_t ns = i + 1;
        bool is_close = ns < len && src[ns] == '/';
        if (is_close) ns++;
        if (ns >= len || to_lower(src[ns]) < 'a' || to_lower(src[ns]) > 'z') {
            i++;
            continue;
        }
        size_t ne = ns;
        while (ne < len && is_name_char(src[ne])) ne++;
        bool same = eq_ci(src + ns, ne - ns, name, nlen) && ne < len &&
                    (src[ne] == '>' || src[ne] == '/' || is_ws(src[ne]));
        size_t gt = scan_tag_attrs(src, len, ne, &scratch);
        size_t after = gt < len ? gt + 1 : len;
        bool self_close = gt > ne && gt < len && src[gt - 1] == '/';
        if (same) {
            if (is_close) {
                if (--depth == 0) return after;
            } else if (!self_close) {
                depth++;
            }
        } else if (!is_close && !self_close) {
            /* Markup-like strings in raw text must not change the depth. */
            for (size_t k = 0; k < sizeof(RAW) / sizeof(RAW[0]); ++k) {
                if (eq_ci(src + ns, ne - ns, RAW[k], strlen(RAW[k]))) {
                    size_t cend = after;
                    after = find_raw_close(src, len, after, RAW[k], ne - ns, &cend);
                    break;
                }
            }
        }
        i = after;
    }
    return len;
}

static inline const AttrView *find_attr(const TagAttrs *attrs, const char *name, size_t nlen) {
    for (size_t i = 0; i < attrs->count; ++i) {
        if (eq_ci(attrs->items[i].name, attrs->items[i].nlen, name, nlen)) {
            return &attrs->items[i];
        }
    }
    return NULL;
}

static bool set_code_lang(const uint8_t *lang, size_t llen, char out[32]) {
    if (llen == 0 || llen >= 31) return false;
    for (size_t k = 0; k < llen; ++k) {
        uint8_t c = to_lower(lang[k]);
        if (!((c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') ||
              c == '-' || c == '_' || c == '+')) {
            return false;
        }
    }
    for (size_t k = 0; k < llen; ++k) out[k] = (char)to_lower(lang[k]);
    out[llen] = '\0';
    return true;
}

static bool lang_from_class(const TagAttrs *attrs, const char *prefix, char out[32]) {
    const AttrView *cls = find_attr(attrs, "class", 5);
    if (!cls) return false;
    size_t plen = strlen(prefix);
    size_t i = 0;
    while (i < cls->vlen) {
        while (i < cls->vlen && is_ws(cls->val[i])) i++;
        size_t s = i;
        while (i < cls->vlen && !is_ws(cls->val[i])) i++;
        size_t tlen = i - s;
        if (tlen > plen && eq_ci(cls->val + s, plen, prefix, plen) &&
            set_code_lang(cls->val + s + plen, tlen - plen, out)) {
            return true;
        }
    }
    return false;
}

/* `lang` names a code language only on <pre>; elsewhere it is a natural language. */
static void extract_code_lang(const TagAttrs *attrs, bool is_pre, char out[32]) {
    if (lang_from_class(attrs, "language-", out) || lang_from_class(attrs, "lang-", out) ||
        lang_from_class(attrs, "highlight-source-", out)) {
        return;
    }
    const AttrView *data = find_attr(attrs, "data-lang", 9);
    if (data && set_code_lang(data->val, data->vlen, out)) return;
    const AttrView *lang = is_pre ? find_attr(attrs, "lang", 4) : NULL;
    if (lang) set_code_lang(lang->val, lang->vlen, out);
}

/* --- Element Stack & Parser State --- */

#define RC_MAX_PREFIX 128
#define RC_MAX_HREF_BYTES 4096
#define RC_MAX_URL_BYTES (64 * 1024)
#define RC_MAX_DATA_URI_BYTES 256

typedef enum FrameKind {
    FR_OTHER = 0,
    FR_SKIP_CHROME,
    FR_ARTICLE,
    FR_TITLE,
    FR_HEADING,
    FR_BLOCK,
    FR_P,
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
    FR_DL,
    FR_DT,
    FR_DD,
    FR_MAIN,
    FR_SEMANTIC, /* block element that only closes by its own name */
    FR_KIND_COUNT
} FrameKind;

#define FR_BIT(kind) (1u << (kind))

typedef struct Frame {
    uint8_t kind;
    uint8_t extra;      /* non-zero: this block supplied the code language hint */
    uint8_t opened;     /* emphasis marker has been written */
    uint32_t counter;   /* next ordered-list number */
    size_t prefix_len;  /* line prefix length to restore on close */
    RcBuf *target;      /* buffer owning the emphasis marker, NULL if none */
    const uint8_t *name;
    size_t nlen;
} Frame;

typedef struct ParserState {
    const uint8_t *html;
    const uint8_t *html_end;
    RcDoc *doc;
    size_t sp;
    uint16_t open_kinds[FR_KIND_COUNT]; /* frames on the stack, per kind */
    uint32_t open_mask;             /* FR_BIT of every kind with a non-zero count */
    const uint8_t *tag_name;
    size_t tag_nlen;
    /* A chrome element that did not fit on the stack, tracked by name. */
    const uint8_t *overflow_name;
    size_t overflow_nlen;
    size_t overflow_depth;
    size_t pending_mark_count;
    uint32_t skip_chrome_depth;
    uint32_t article_depth;
    uint32_t main_depth;
    uint32_t title_depth;
    uint32_t pre_depth;
    uint32_t code_depth;
    uint32_t anchor_depth;
    uint32_t list_depth;
    uint32_t table_depth;
    uint32_t cell_depth;
    uint32_t strong_depth;
    uint32_t em_depth;
    uint32_t del_depth;
    uint32_t table_rows;
    uint32_t row_cols;
    uint32_t header_cols;
    size_t title_meta_len; /* meta-supplied title bytes that <title> text replaces */
    bool seen_title;
    bool plain; /* emit text without Markdown syntax */
    bool pending_space;
    bool anchor_lead_space;
    bool anchor_has_block;
    bool li_fresh; /* a list marker was written and no content follows it yet */
    int pending_nl;
    size_t blank_prefix_len;
    char prefix[RC_MAX_PREFIX];
    size_t prefix_len;
    char pre_lang[32];
    char hint_lang[32];
    RcBuf pre_buf;
    RcBuf code_buf;
    RcBuf anchor_href;
    RcBuf anchor_text;
    RcBuf raw;
    RcBuf url;
    /* Placed last so initialization memset skips the ~21 KiB stack arrays. */
    Frame stack[RC_MAX_DEPTH];
    uint16_t pending_marks[RC_MAX_DEPTH];
} ParserState;

static inline bool skipping(const ParserState *st) {
    return st->skip_chrome_depth > 0 || st->overflow_depth > 0;
}

/* Table cells and link text must stay on one line. */
static inline bool inline_only(const ParserState *st) {
    return st->cell_depth > 0 || st->anchor_depth > 0;
}

static inline bool at_line_start(const RcBuf *b) {
    return b->len == 0 || b->data[b->len - 1] == '\n';
}

static inline RcBuf *active_text_buf(ParserState *st) {
    if (st->title_depth > 0) return &st->doc->title;
    if (st->pre_depth > 0) return &st->pre_buf;
    if (st->code_depth > 0) return &st->code_buf;
    if (st->anchor_depth > 0) return &st->anchor_text;
    return &st->doc->markdown;
}

/* --- Markdown Writer: newlines stay pending until content follows --- */

static inline void md_ensure_nl(ParserState *st, int count) {
    if (skipping(st)) return;
    if (inline_only(st)) {
        st->pending_space = true;
        if (st->anchor_depth > 0) st->anchor_has_block = true;
        return;
    }
    st->pending_space = false;
    if (st->doc->markdown.len == 0 || st->li_fresh) return;
    if (st->pending_nl == 0 || st->prefix_len < st->blank_prefix_len) {
        st->blank_prefix_len = st->prefix_len;
    }
    if (count > st->pending_nl) st->pending_nl = count;
}

static void md_push_prefix(ParserState *st, size_t len, bool trim) {
    while (trim && len > 0 && st->prefix[len - 1] == ' ') len--;
    buf_push_bytes(&st->doc->markdown, (const uint8_t *)st->prefix, len);
}

static void md_flush_nl(ParserState *st) {
    RcBuf *md = &st->doc->markdown;
    if (st->pending_nl == 0) return;
    while (md->len > 0 && md->data[md->len - 1] == ' ') md->len--;
    int have = 0;
    while (have < st->pending_nl && (size_t)have < md->len && md->data[md->len - 1 - have] == '\n') {
        have++;
    }
    size_t blank = st->blank_prefix_len < st->prefix_len ? st->blank_prefix_len : st->prefix_len;
    for (; have < st->pending_nl; ++have) {
        if (have > 0) md_push_prefix(st, blank, true);
        buf_push_byte(md, '\n');
    }
    st->pending_nl = 0;
}

/* Writes bytes to the Markdown output, prefixing every new line. */
static void md_write(ParserState *st, const uint8_t *src, size_t len) {
    RcBuf *md = &st->doc->markdown;
    md_flush_nl(st);
    if (st->prefix_len == 0) {
        buf_push_bytes(md, src, len);
        return;
    }
    size_t i = 0;
    while (i < len && !md->truncated) {
        size_t end = i;
        while (end < len && src[end] != '\n') end++;
        if (at_line_start(md)) md_push_prefix(st, st->prefix_len, end == i);
        if (end < len) end++;
        buf_push_bytes(md, src + i, end - i);
        i = end;
    }
}

static void md_str(ParserState *st, const char *s) {
    md_write(st, (const uint8_t *)s, strlen(s));
}

static const char *mark_for(uint8_t kind) {
    return kind == FR_EM ? "*" : kind == FR_DEL ? "~~" : "**";
}

/* Emits separators and deferred emphasis openers ahead of visible content. */
static void begin_content(ParserState *st, RcBuf *dst) {
    bool is_md = dst == &st->doc->markdown;
    if (is_md) {
        md_flush_nl(st);
        if (at_line_start(dst)) md_push_prefix(st, st->prefix_len, false);
        st->li_fresh = false;
    }
    if (st->pending_space) {
        if (dst->len > 0 && dst->data[dst->len - 1] != '\n' && dst->data[dst->len - 1] != ' ') {
            buf_push_byte(dst, ' ');
        } else if (dst == &st->anchor_text && dst->len == 0) {
            st->anchor_lead_space = true;
        }
        st->pending_space = false;
    }
    size_t first = st->pending_mark_count;
    while (first > 0 && st->stack[st->pending_marks[first - 1]].target == dst) first--;
    for (size_t k = first; k < st->pending_mark_count; ++k) {
        Frame *f = &st->stack[st->pending_marks[k]];
        buf_push_str(dst, mark_for(f->kind));
        f->opened = 1;
    }
    st->pending_mark_count = first;
}

/* Bytes that need a backslash in folded text. */
enum { ESC_PIPE = 1, ESC_LINK = 2 };

static inline __attribute__((always_inline)) bool needs_escape(uint8_t c, unsigned esc) {
    return ((esc & ESC_PIPE) && c == '|') ||
           ((esc & ESC_LINK) && (c == '[' || c == ']' || c == '\\'));
}

#define FOLD_SLACK 32

/*
 * Copies [p, end) with each whitespace run folded to one space and `esc` bytes escaped.
 * The slice starts and ends with non-whitespace. `out` needs 2 * (end - p) + FOLD_SLACK bytes
 * when escaping, else (end - p) + FOLD_SLACK. Loads never pass `src_end`.
 */
static inline __attribute__((always_inline)) uint8_t *fold_ws(uint8_t *out, const uint8_t *p,
                                                              const uint8_t *end,
                                                              const uint8_t *src_end,
                                                              unsigned esc) {
#ifdef __AVX2__
    const __m256i space = _mm256_set1_epi8(' ');
    while (p < end && src_end - p >= 32) {
        __m256i v = _mm256_loadu_si256((const __m256i *)(const void *)p);
        /* HTML whitespace is 0x20 plus 0x09-0x0D without 0x0B. */
        __m256i ctl = _mm256_cmpeq_epi8(
            _mm256_min_epu8(_mm256_sub_epi8(v, _mm256_set1_epi8(9)), _mm256_set1_epi8(4)),
            _mm256_sub_epi8(v, _mm256_set1_epi8(9)));
        ctl = _mm256_andnot_si256(_mm256_cmpeq_epi8(v, _mm256_set1_epi8(0x0B)), ctl);
        __m256i ws = _mm256_or_si256(ctl, _mm256_cmpeq_epi8(v, space));
        uint32_t wm = (uint32_t)_mm256_movemask_epi8(ws);
        /* Stop at the second byte of a whitespace run or at a byte to escape. */
        uint32_t stop = wm & (wm << 1);
        if (esc & ESC_PIPE) {
            stop |= (uint32_t)_mm256_movemask_epi8(_mm256_cmpeq_epi8(v, _mm256_set1_epi8('|')));
        }
        if (esc & ESC_LINK) {
            /* '[', '\\' and ']' are 0x5B-0x5D. */
            __m256i d = _mm256_sub_epi8(v, _mm256_set1_epi8('['));
            stop |= (uint32_t)_mm256_movemask_epi8(
                _mm256_cmpeq_epi8(_mm256_min_epu8(d, _mm256_set1_epi8(2)), d));
        }
        _mm256_storeu_si256((__m256i *)(void *)out, _mm256_blendv_epi8(v, space, ctl));
        size_t left = (size_t)(end - p);
        size_t n = stop ? (size_t)__builtin_ctz(stop) : 32;
        if (n >= left) return out + left;
        if (!stop) {
            /* Leave a trailing space to the next round, which may continue its run. */
            n -= wm >> 31;
            p += n;
            out += n;
            continue;
        }
        p += n;
        out += n;
        if (needs_escape(*p, esc)) {
            *out++ = '\\';
            *out++ = *p++;
        } else {
            while (WS_LUT[*p]) ++p;
        }
    }
#else
    (void)src_end;
#endif
    while (p < end) {
        uint8_t c = *p++;
        if (WS_LUT[c]) {
            while (WS_LUT[*p]) ++p;
            c = ' ';
        } else if (needs_escape(c, esc)) {
            *out++ = '\\';
        }
        *out++ = c;
    }
    return out;
}

/* Appends a slice that starts with non-whitespace; false means the output cap is too close. */
static bool emit_folded(ParserState *st, RcBuf *dst, const uint8_t *src, size_t len,
                        unsigned esc) {
    size_t worst = (esc ? 2 * len : len) + FOLD_SLACK;
    if (dst->len + worst > dst->limit || !buf_reserve(dst, worst)) return false;
    const uint8_t *end = src + len;
    /* Decoded entities live outside the document, so they get no over-read allowance. */
    const uint8_t *src_end = src >= st->html && end <= st->html_end ? st->html_end : end;
    if (WS_LUT[end[-1]]) {
        st->pending_space = true;
        do {
            --end;
        } while (WS_LUT[end[-1]]);
    }
    uint8_t *out = dst->data + dst->len;
    out = esc == 0 ? fold_ws(out, src, end, src_end, 0)
        : esc == ESC_PIPE ? fold_ws(out, src, end, src_end, ESC_PIPE)
        : fold_ws(out, src, end, src_end, esc);
    dst->len = (size_t)(out - dst->data);
    return true;
}

static void emit_prose_slice(ParserState *st, RcBuf *dst, const uint8_t *src, size_t len) {
    if (st->pre_depth > 0 || st->code_depth > 0) {
        buf_push_bytes(dst, src, len);
        return;
    }
    if (dst == &st->anchor_text) {
        size_t i = 0;
        while (i < len && WS_LUT[src[i]]) {
            st->pending_space = true;
            ++i;
        }
        if (i >= len || dst->truncated) {
            return;
        }
        begin_content(st, dst);
        if (dst->truncated) {
            return;
        }
        size_t rem = len - i;
        bool esc = !st->plain;
        bool esc_pipe = esc && st->cell_depth > 0;
        unsigned mode = (esc ? ESC_LINK : 0) | (esc_pipe ? ESC_PIPE : 0);
        if (emit_folded(st, dst, src + i, rem, mode)) return;
        for (; i < len && !dst->truncated; ++i) {
            uint8_t c = src[i];
            if (WS_LUT[c]) {
                st->pending_space = true;
            } else {
                if (st->pending_space) {
                    begin_content(st, dst);
                    if (dst->truncated) break;
                }
                if ((esc_pipe && c == '|') || (esc && (c == '[' || c == ']' || c == '\\'))) {
                    buf_push_byte(dst, '\\');
                }
                buf_push_byte(dst, c);
            }
        }
        return;
    }

    size_t i = 0;
    while (i < len && WS_LUT[src[i]]) {
        st->pending_space = true;
        ++i;
    }
    if (i >= len || dst->truncated) {
        return;
    }

    begin_content(st, dst);
    if (dst->truncated) {
        return;
    }

    size_t rem = len - i;
    bool escape_pipe = (st->cell_depth > 0 && dst != &st->doc->title && !st->plain);
    if (emit_folded(st, dst, src + i, rem, escape_pipe ? ESC_PIPE : 0)) return;

    for (; i < len && !dst->truncated; ++i) {
        uint8_t c = src[i];
        if (WS_LUT[c]) {
            st->pending_space = true;
        } else {
            if (st->pending_space) {
                begin_content(st, dst);
                if (dst->truncated) break;
            }
            if (escape_pipe && c == '|') {
                buf_push_byte(dst, '\\');
            }
            buf_push_byte(dst, c);
        }
    }
}

static inline void emit_text(ParserState *st, const uint8_t *src, size_t len) {
    if (skipping(st) && st->title_depth == 0) {
        return;
    }
    emit_prose_slice(st, active_text_buf(st), src, len);
}

static void emit_break(ParserState *st) {
    if (skipping(st)) return;
    RcBuf *dst = active_text_buf(st);
    if (st->pre_depth > 0 || st->code_depth > 0 || st->title_depth > 0) {
        buf_push_byte(dst, '\n');
    } else if (st->cell_depth > 0 && st->plain) {
        st->pending_space = true;
        return;
    } else if (st->cell_depth > 0) {
        st->pending_space = false;
        begin_content(st, dst);
        buf_push_str(dst, "<br>");
    } else if (st->anchor_depth > 0) {
        st->pending_space = true;
        return;
    } else {
        md_flush_nl(st);
        if (at_line_start(dst)) md_push_prefix(st, st->prefix_len, true);
        buf_push_byte(dst, '\n');
    }
    st->pending_space = false;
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

static void emit_code_span(ParserState *st, const uint8_t *src, size_t len) {
    size_t s = 0, e = len;
    while (s < e && is_ws(src[s])) s++;
    while (e > s && is_ws(src[e - 1])) e--;
    if (e <= s) return;
    RcBuf *dst = st->anchor_depth > 0 ? &st->anchor_text : &st->doc->markdown;
    begin_content(st, dst);
    if (st->plain) {
        for (size_t i = s; i < e; ++i) {
            bool eol = src[i] == '\n' || src[i] == '\r';
            buf_push_byte(dst, eol ? ' ' : src[i]);
        }
        return;
    }
    size_t fence = max_backtick_run(src + s, e - s) + 1;
    bool pad = (src[s] == '`' || src[e - 1] == '`');
    emit_backtick_run(dst, fence);
    if (pad) buf_push_byte(dst, ' ');
    for (size_t i = s; i < e; ++i) {
        uint8_t c = src[i];
        if (c == '\n' || c == '\r') c = ' ';
        if (c == '|' && st->cell_depth > 0) buf_push_byte(dst, '\\');
        buf_push_byte(dst, c);
    }
    if (pad) buf_push_byte(dst, ' ');
    emit_backtick_run(dst, fence);
}

/* Trims a capture buffer and records whether its content was cut. */
static void seal_capture(ParserState *st, RcBuf *b) {
    if (b->truncated) st->doc->capture_truncated = 1;
    buf_trim_utf8_tail(b);
}

static void reset_buf(RcBuf *b) {
    b->len = 0;
    b->truncated = 0;
}

static void flush_pre(ParserState *st) {
    seal_capture(st, &st->pre_buf);
    size_t s = 0, e = st->pre_buf.len;
    while (s < e && st->pre_buf.data[s] == '\n') s++;
    while (e > s && (st->pre_buf.data[e - 1] == '\n' || st->pre_buf.data[e - 1] == '\r')) e--;
    if (e > s) {
        if (inline_only(st)) {
            st->pending_space = true;
            emit_code_span(st, st->pre_buf.data + s, e - s);
            st->pending_space = true;
        } else if (st->plain) {
            md_ensure_nl(st, 2);
            begin_content(st, &st->doc->markdown);
            md_write(st, st->pre_buf.data + s, e - s);
            md_ensure_nl(st, 2);
        } else {
            size_t run = max_backtick_run(st->pre_buf.data + s, e - s);
            size_t fence = run >= 3 ? run + 1 : 3;
            RcBuf *md = &st->doc->markdown;
            md_ensure_nl(st, 2);
            begin_content(st, md);
            emit_backtick_run(md, fence);
            buf_push_str(md, st->pre_lang);
            md_str(st, "\n");
            md_write(st, st->pre_buf.data + s, e - s);
            md_str(st, "\n");
            begin_content(st, md);
            emit_backtick_run(md, fence);
            md_ensure_nl(st, 2);
        }
    }
    reset_buf(&st->pre_buf);
    st->pre_lang[0] = '\0';
}

static void flush_inline_code(ParserState *st) {
    seal_capture(st, &st->code_buf);
    emit_code_span(st, st->code_buf.data, st->code_buf.len);
    reset_buf(&st->code_buf);
}

static void flush_anchor(ParserState *st) {
    seal_capture(st, &st->anchor_text);
    buf_trim_ascii_ws_end(&st->anchor_text);
    size_t s = 0;
    while (s < st->anchor_text.len && is_ws(st->anchor_text.data[s])) s++;
    size_t tlen = st->anchor_text.len - s;
    if (!skipping(st) && st->pre_depth == 0 && st->code_depth == 0) {
        bool trail = st->pending_space;
        bool block = st->anchor_has_block;
        st->pending_space = st->anchor_lead_space;
        if (tlen > 0 || (st->anchor_href.len > 0 && !st->plain)) {
            if (block) {
                md_ensure_nl(st, 2);
                st->pending_space = st->anchor_lead_space;
            }
            begin_content(st, &st->doc->markdown);
            if (tlen > 0 && st->anchor_href.len > 0 && !st->plain) {
                md_str(st, "[");
                md_write(st, st->anchor_text.data + s, tlen);
                md_str(st, "](");
                md_write(st, st->anchor_href.data, st->anchor_href.len);
                md_str(st, ")");
            } else if (tlen > 0) {
                md_write(st, st->anchor_text.data + s, tlen);
            } else {
                md_write(st, st->anchor_href.data, st->anchor_href.len);
            }
            if (block) md_ensure_nl(st, 2);
        }
        st->pending_space = st->pending_space || trail;
    }
    reset_buf(&st->anchor_text);
    reset_buf(&st->anchor_href);
    st->anchor_lead_space = false;
    st->anchor_has_block = false;
}

/* --- URL Attributes --- */

/* Decodes into `st->url`, dropping control bytes that would corrupt line-delimited output. */
static bool clean_url(ParserState *st, const uint8_t *val, size_t len) {
    reset_buf(&st->raw);
    reset_buf(&st->url);
    push_decoded_attr(&st->raw, val, len);
    size_t s = 0, e = st->raw.len;
    while (s < e && st->raw.data[s] <= 0x20) s++;
    while (e > s && st->raw.data[e - 1] <= 0x20) e--;
    if (e > s) buf_reserve(&st->url, e - s);
    for (size_t i = s; i < e;) {
        size_t run = i;
        while (i < e && st->raw.data[i] > 0x20 && st->raw.data[i] != 0x7F) i++;
        if (i > run) buf_push_bytes(&st->url, st->raw.data + run, i - run);
        if (i < e && st->raw.data[i++] == ' ') buf_push_str(&st->url, "%20");
    }
    return st->url.len > 0 && !st->raw.truncated && !st->url.truncated;
}

static bool has_scheme(const uint8_t *buf, size_t len, const char *scheme) {
    size_t n = strlen(scheme);
    return len >= n && eq_ci(buf, n, scheme, n);
}

static bool clean_link(ParserState *st, const uint8_t *val, size_t len) {
    return clean_url(st, val, len) && !has_scheme(st->url.data, st->url.len, "javascript:");
}

/* Appends `<head><st->url>\n` whole or not at all, so no line is ever partial. */
static void push_url_line(ParserState *st, RcBuf *dst, const uint8_t *head, size_t head_len) {
    if (dst->truncated) return;
    size_t need = head_len + st->url.len + 1;
    if (dst->len > dst->limit || need > dst->limit - dst->len) {
        dst->truncated = 1;
        return;
    }
    buf_push_bytes(dst, head, head_len);
    buf_push_bytes(dst, st->url.data, st->url.len);
    buf_push_byte(dst, '\n');
}

static void set_url_once(ParserState *st, RcBuf *dst, const AttrView *href) {
    if (dst->len == 0 && clean_link(st, href->val, href->vlen)) {
        buf_push_bytes(dst, st->url.data, st->url.len);
    }
}

static void trim_ws(const uint8_t *v, size_t *s, size_t *e) {
    while (*s < *e && is_ws(v[*s])) ++*s;
    while (*e > *s && is_ws(v[*e - 1])) --*e;
}

/* Mirrors `robots_directives` in rc-engine: `agent:` scopes the rest of its line. */
static void parse_robots_flags(RcDoc *doc, const uint8_t *val, size_t len) {
    static const char *const VALUED[] = {
        "unavailable_after", "max-snippet", "max-image-preview", "max-video-preview",
    };
    bool applies = true;
    size_t i = 0;
    while (i < len) {
        size_t s = i;
        while (i < len && val[i] != ',' && val[i] != '\n') i++;
        size_t e = i;
        bool line_end = i < len && val[i] == '\n';
        if (i < len) i++;
        trim_ws(val, &s, &e);
        const uint8_t *colon = e > s ? memchr(val + s, ':', e - s) : NULL;
        if (colon) {
            size_t as = s, ae = (size_t)(colon - val);
            trim_ws(val, &as, &ae);
            bool valued = false;
            for (size_t k = 0; k < sizeof(VALUED) / sizeof(VALUED[0]); ++k) {
                valued |= eq_ci(val + as, ae - as, VALUED[k], strlen(VALUED[k]));
            }
            if (!valued) {
                applies = eq_ci(val + as, ae - as, "*", 1) ||
                          eq_ci(val + as, ae - as, "rustcrawl", 9);
                s = (size_t)(colon - val) + 1;
            }
        }
        while (applies && s < e) {
            while (s < e && is_ws(val[s])) s++;
            size_t t = s;
            while (s < e && !is_ws(val[s])) s++;
            bool none = eq_ci(val + t, s - t, "none", 4);
            if (none || eq_ci(val + t, s - t, "noindex", 7)) doc->noindex = 1;
            if (none || eq_ci(val + t, s - t, "nofollow", 8)) doc->nofollow = 1;
        }
        if (line_end) applies = true;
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
               eq_ci(key->val, key->vlen, "article:author", 14) ||
               eq_ci(key->val, key->vlen, "dc.creator", 10)) {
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
    } else if (eq_ci(key->val, key->vlen, "og:site_name", 12)) {
        buf_set_once_decoded(&doc->site_name, content->val, content->vlen);
    } else if (eq_ci(key->val, key->vlen, "og:type", 7)) {
        buf_set_once_decoded(&doc->og_type, content->val, content->vlen);
    } else if (eq_ci(key->val, key->vlen, "og:url", 6)) {
        buf_set_once_decoded(&doc->og_url, content->val, content->vlen);
    } else if (eq_ci(key->val, key->vlen, "article:section", 15)) {
        buf_set_once_decoded(&doc->section, content->val, content->vlen);
    } else if (eq_ci(key->val, key->vlen, "robots", 6) ||
               eq_ci(key->val, key->vlen, "rustcrawl", 9)) {
        parse_robots_flags(doc, content->val, content->vlen);
    }
}

static void handle_link_tag(ParserState *st, const TagAttrs *attrs) {
    RcDoc *doc = st->doc;
    const AttrView *rel = find_attr(attrs, "rel", 3);
    const AttrView *href = find_attr(attrs, "href", 4);
    if (!rel || !href || href->vlen == 0) return;

    if (contains_ci(rel->val, rel->vlen, "canonical", 9)) {
        set_url_once(st, &doc->canonical, href);
    } else if (contains_ci(rel->val, rel->vlen, "alternate", 9)) {
        const AttrView *hl = find_attr(attrs, "hreflang", 8);
        const AttrView *ty = find_attr(attrs, "type", 4);
        bool lang = hl && hl->vlen > 0;
        bool feed = ty && (contains_ci(ty->val, ty->vlen, "rss", 3) ||
                           contains_ci(ty->val, ty->vlen, "atom", 4) ||
                           contains_ci(ty->val, ty->vlen, "feed+json", 9));
        if ((!lang && !feed) || !clean_link(st, href->val, href->vlen)) return;
        if (lang) {
            char head[64];
            size_t n = 0;
            for (size_t i = 0; i < hl->vlen && n + 1 < sizeof(head); ++i) {
                if (hl->val[i] > 0x20 && hl->val[i] != 0x7F) head[n++] = (char)hl->val[i];
            }
            head[n++] = '\t';
            push_url_line(st, &doc->alternates, (const uint8_t *)head, n);
        }
        if (feed) push_url_line(st, &doc->feeds, NULL, 0);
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

static inline Frame *push_frame(ParserState *st, uint8_t kind) {
    if (st->sp >= RC_MAX_DEPTH) return NULL;
    Frame *f = &st->stack[st->sp++];
    memset(f, 0, sizeof(*f));
    f->kind = kind;
    st->open_kinds[kind]++;
    st->open_mask |= FR_BIT(kind);
    f->prefix_len = st->prefix_len;
    f->name = st->tag_name;
    f->nlen = st->tag_nlen;
    return f;
}

static void push_line_prefix(ParserState *st, const char *s, size_t n) {
    if (n <= RC_MAX_PREFIX - st->prefix_len) {
        memcpy(st->prefix + st->prefix_len, s, n);
        st->prefix_len += n;
    }
}

static uint32_t *mark_depth(ParserState *st, uint8_t kind) {
    return kind == FR_EM ? &st->em_depth : kind == FR_DEL ? &st->del_depth : &st->strong_depth;
}

/* Defers the opener until content arrives, so empty elements leave no markers. */
static void open_mark(ParserState *st, uint8_t kind) {
    Frame *f = push_frame(st, kind);
    if (!f || st->plain || skipping(st)) return;
    if (st->pre_depth > 0 || st->code_depth > 0 || st->title_depth > 0) return;
    uint32_t *depth = mark_depth(st, kind);
    if (*depth > 0) return;
    ++*depth;
    f->target = active_text_buf(st);
    st->pending_marks[st->pending_mark_count++] = (uint16_t)(st->sp - 1);
}

/* `f` was just popped, so `st->sp` is its former index. */
static bool close_mark(ParserState *st, const Frame *f) {
    if (!f->target) return false;
    uint32_t *depth = mark_depth(st, f->kind);
    if (*depth > 0) --*depth;
    if (!f->opened) {
        if (st->pending_mark_count > 0 &&
            st->pending_marks[st->pending_mark_count - 1] == st->sp) {
            st->pending_mark_count--;
        }
        return false;
    }
    buf_push_str(f->target, mark_for(f->kind));
    return true;
}

static void close_row(ParserState *st) {
    if (st->table_depth != 1 || skipping(st) || st->row_cols == 0) return;
    if (!st->plain) md_str(st, " |");
    md_ensure_nl(st, 1);
    if (st->table_rows == 0 && !st->plain) {
        st->header_cols = st->row_cols;
        md_str(st, "|");
        for (uint32_t c = 0; c < st->header_cols; ++c) {
            md_str(st, " --- |");
        }
        md_ensure_nl(st, 1);
    }
    st->table_rows++;
    st->row_cols = 0;
}

static void finish_title(ParserState *st) {
    RcBuf *t = &st->doc->title;
    size_t s = st->title_meta_len;
    st->title_meta_len = 0;
    if (s == 0 || t->len <= s) return;
    while (s < t->len && is_ws(t->data[s])) s++;
    if (s == t->len) return;
    memmove(t->data, t->data + s, t->len - s);
    t->len -= s;
}

static void close_frame(ParserState *st, Frame f) {
    switch (f.kind) {
    case FR_SKIP_CHROME:
        if (st->skip_chrome_depth > 0) st->skip_chrome_depth--;
        break;
    case FR_ARTICLE:
        if (st->article_depth > 0) st->article_depth--;
        md_ensure_nl(st, 2);
        break;
    case FR_MAIN:
        if (st->main_depth > 0) st->main_depth--;
        md_ensure_nl(st, 2);
        break;
    case FR_SEMANTIC:
        md_ensure_nl(st, 2);
        break;
    case FR_TITLE:
        if (st->title_depth > 0 && --st->title_depth == 0) finish_title(st);
        break;
    case FR_HEADING:
    case FR_P:
        md_ensure_nl(st, 2);
        break;
    case FR_BLOCK:
        md_ensure_nl(st, 2);
        if (f.extra) st->hint_lang[0] = '\0';
        break;
    case FR_PRE:
        if (st->pre_depth > 0 && --st->pre_depth == 0) {
            if (!skipping(st)) {
                flush_pre(st);
            } else {
                reset_buf(&st->pre_buf);
                st->pre_lang[0] = '\0';
            }
        }
        break;
    case FR_CODE:
        if (st->code_depth > 0 && --st->code_depth == 0 && st->pre_depth == 0 && !skipping(st)) {
            flush_inline_code(st);
        }
        break;
    case FR_STRONG:
    case FR_EM:
    case FR_DEL:
        close_mark(st, &f);
        break;
    case FR_UL:
    case FR_OL:
        if (st->list_depth > 0) st->list_depth--;
        st->li_fresh = false;
        md_ensure_nl(st, st->list_depth == 0 ? 2 : 1);
        break;
    case FR_LI:
        st->prefix_len = f.prefix_len;
        st->li_fresh = false;
        md_ensure_nl(st, 1);
        /* Keep sibling items tight even when this one ended with a paragraph. */
        if (!skipping(st) && !inline_only(st) && st->pending_nl > 1) st->pending_nl = 1;
        break;
    case FR_QUOTE:
        st->prefix_len = f.prefix_len;
        md_ensure_nl(st, 2);
        break;
    case FR_ANCHOR:
        if (st->anchor_depth > 0 && --st->anchor_depth == 0) flush_anchor(st);
        break;
    case FR_TABLE:
        close_row(st);
        if (st->table_depth > 0) st->table_depth--;
        if (st->table_depth == 0) {
            st->table_rows = 0;
            st->row_cols = 0;
            st->header_cols = 0;
            md_ensure_nl(st, 2);
        }
        break;
    case FR_TR:
        close_row(st);
        break;
    case FR_CELL:
        if (st->cell_depth > 0) st->cell_depth--;
        /* `counter` holds the colspan of a cell that wrote its separator. */
        if (f.counter > 1 && st->table_depth == 1 && !st->plain && !skipping(st) &&
            !inline_only(st)) {
            for (uint32_t c = 1; c < f.counter; ++c) {
                md_str(st, " | ");
                st->row_cols++;
            }
            st->pending_space = false;
        }
        break;
    case FR_DT:
        if (st->plain) md_ensure_nl(st, 1);
        if (close_mark(st, &f)) {
            buf_push_byte(f.target, ':');
            st->pending_space = true;
        }
        break;
    case FR_DD:
        md_ensure_nl(st, 1);
        break;
    default:
        break;
    }
}

static bool is_semantic_block(const uint8_t *name, size_t nlen) {
    switch (nlen) {
    case 6:
        return eq_ci(name, 6, "figure", 6);
    case 7:
        return eq_ci(name, 7, "details", 7) || eq_ci(name, 7, "summary", 7) ||
               eq_ci(name, 7, "caption", 7) || eq_ci(name, 7, "address", 7);
    case 10:
        return eq_ci(name, 10, "figcaption", 10);
    default:
        return false;
    }
}

/* Returns FR_OTHER for elements that close by tag name. */
static uint8_t classify_close(const uint8_t *name, size_t nlen) {
    if (nlen == 1) {
        uint8_t c = to_lower(name[0]);
        if (c == 'p') return FR_P;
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
        if (eq_ci(name, 2, "dl", 2)) return FR_DL;
        if (eq_ci(name, 2, "dt", 2)) return FR_DT;
        if (eq_ci(name, 2, "dd", 2)) return FR_DD;
    } else if (nlen == 3) {
        if (eq_ci(name, 3, "div", 3)) return FR_BLOCK;
        if (eq_ci(name, 3, "pre", 3)) return FR_PRE;
        if (eq_ci(name, 3, "del", 3)) return FR_DEL;
    } else if (nlen == 4) {
        if (eq_ci(name, 4, "code", 4)) return FR_CODE;
        if (eq_ci(name, 4, "main", 4)) return FR_MAIN;
    } else if (nlen == 5) {
        if (eq_ci(name, 5, "title", 5)) return FR_TITLE;
        if (eq_ci(name, 5, "table", 5)) return FR_TABLE;
    } else if (nlen == 6) {
        if (eq_ci(name, 6, "strong", 6)) return FR_STRONG;
    } else if (nlen == 7) {
        if (eq_ci(name, 7, "article", 7)) return FR_ARTICLE;
        if (eq_ci(name, 7, "section", 7)) return FR_BLOCK;
    } else if (nlen == 10 && eq_ci(name, 10, "blockquote", 10)) {
        return FR_QUOTE;
    }
    return is_semantic_block(name, nlen) ? FR_SEMANTIC : FR_OTHER;
}

static bool same_name(const uint8_t *a, size_t alen, const uint8_t *b, size_t blen) {
    if (alen != blen) return false;
    for (size_t i = 0; i < alen; ++i) {
        if (to_lower(a[i]) != to_lower(b[i])) return false;
    }
    return true;
}

/* Pops frames down to and including 1-based position `k`. */
static void pop_to(ParserState *st, size_t k) {
    while (st->sp >= k) {
        --st->sp;
        uint8_t kind = st->stack[st->sp].kind;
        if (--st->open_kinds[kind] == 0) st->open_mask &= ~FR_BIT(kind);
        close_frame(st, st->stack[st->sp]);
    }
}

/* Closes the nearest `want` element unless a `barrier` element is reached first. */
static void implicit_close(ParserState *st, uint32_t want, uint32_t barrier) {
    if (!(st->open_mask & (want | FR_BIT(FR_SKIP_CHROME)))) return;
    for (size_t k = st->sp; k > 0; --k) {
        const Frame *f = &st->stack[k - 1];
        uint32_t bit = FR_BIT(f->kind);
        /* A hidden element still ends where its visible form would. */
        if ((bit & want) || (f->kind == FR_SKIP_CHROME &&
                             (FR_BIT(classify_close(f->name, f->nlen)) & want))) {
            pop_to(st, k);
            return;
        }
        if (bit & barrier) return;
    }
}

static void implicit_end_tags(ParserState *st, const uint8_t *name, uint32_t tag_key) {
    const uint32_t closable = FR_BIT(FR_P) | FR_BIT(FR_LI) | FR_BIT(FR_CELL) |
                              FR_BIT(FR_TR) | FR_BIT(FR_DT) | FR_BIT(FR_DD) |
                              FR_BIT(FR_SKIP_CHROME);
    if ((st->open_mask & closable) == 0) return;

    const uint32_t table = FR_BIT(FR_TABLE) | FR_BIT(FR_SKIP_CHROME);
    const uint32_t p_barriers = table | FR_BIT(FR_CELL) | FR_BIT(FR_TR) |
                                FR_BIT(FR_ANCHOR) | FR_BIT(FR_QUOTE) | FR_BIT(FR_LI);
    bool close_p = false;
    switch (tag_key) {
    case (2U << 8) | 'h':
        close_p = name[1] >= '1' && name[1] <= '6';
        break;
    case (1U << 8) | 'p':
        close_p = true;
        break;
    case (3U << 8) | 'd':
        close_p = eq_ci(name, 3, "div", 3);
        break;
    case (7U << 8) | 's':
        close_p = eq_ci(name, 7, "section", 7) || eq_ci(name, 7, "summary", 7);
        break;
    case (2U << 8) | 'u':
        close_p = eq_ci(name, 2, "ul", 2);
        break;
    case (2U << 8) | 'o':
        close_p = eq_ci(name, 2, "ol", 2);
        break;
    case (2U << 8) | 'l':
        if (eq_ci(name, 2, "li", 2)) {
            implicit_close(st, FR_BIT(FR_P), p_barriers);
            implicit_close(st, FR_BIT(FR_LI),
                           table | FR_BIT(FR_CELL) | FR_BIT(FR_UL) | FR_BIT(FR_OL));
        }
        return;
    case (2U << 8) | 'd':
        if (eq_ci(name, 2, "dl", 2)) {
            close_p = true;
        } else if (eq_ci(name, 2, "dt", 2) || eq_ci(name, 2, "dd", 2)) {
            implicit_close(st, FR_BIT(FR_DT) | FR_BIT(FR_DD),
                           table | FR_BIT(FR_CELL) | FR_BIT(FR_DL));
        }
        break;
    case (3U << 8) | 'p':
        close_p = eq_ci(name, 3, "pre", 3);
        break;
    case (5U << 8) | 't':
        close_p = eq_ci(name, 5, "table", 5);
        break;
    case (10U << 8) | 'b':
        close_p = eq_ci(name, 10, "blockquote", 10);
        break;
    case (4U << 8) | 'm':
        close_p = eq_ci(name, 4, "main", 4);
        break;
    case (6U << 8) | 'f':
        close_p = eq_ci(name, 6, "figure", 6);
        break;
    case (7U << 8) | 'd':
        close_p = eq_ci(name, 7, "details", 7);
        break;
    case (7U << 8) | 'c':
        close_p = eq_ci(name, 7, "caption", 7);
        break;
    case (7U << 8) | 'a':
        close_p = eq_ci(name, 7, "address", 7);
        break;
    case (10U << 8) | 'f':
        close_p = eq_ci(name, 10, "figcaption", 10);
        break;
    case (2U << 8) | 't':
        if (eq_ci(name, 2, "td", 2) || eq_ci(name, 2, "th", 2)) {
            implicit_close(st, FR_BIT(FR_CELL), table | FR_BIT(FR_TR));
        } else if (eq_ci(name, 2, "tr", 2)) {
            implicit_close(st, FR_BIT(FR_TR), table);
        }
        return;
    default:
        return;
    }
    if (close_p) {
        implicit_close(st, FR_BIT(FR_P), p_barriers);
    }
}

/* --- Boilerplate Detection (only_main) --- */

static const char *const BOILERPLATE_TOKENS[] = {
    "cookie",        "consent",       "sidebar",         "breadcrumb",    "breadcrumbs",
    "share-buttons", "social-share",  "related-posts",   "newsletter",    "advertisement",
    "ad-slot",       "promo-banner",  "comments",        "comment-section", "modal-backdrop",
};

static const char *const CONTENT_TOKENS[] = {
    "article", "main", "content", "post-body", "entry-content", "markdown", "prose",
};

#define TOKEN_COUNT(list) (sizeof(list) / sizeof((list)[0]))

static inline bool is_token_delim(uint8_t c) {
    return c == '-' || c == '_' || is_ws(c);
}

/* Layout modifiers such as `has-sidebar` describe the wrapper, not boilerplate. */
static bool follows_modifier(const uint8_t *v, size_t pos) {
    static const char *const MODIFIERS[] = { "has", "with", "no", "without" };
    if (pos == 0 || is_ws(v[pos - 1])) return false;
    size_t end = pos - 1;
    size_t start = end;
    while (start > 0 && !is_token_delim(v[start - 1])) start--;
    for (size_t k = 0; k < TOKEN_COUNT(MODIFIERS); ++k) {
        if (eq_ci(v + start, end - start, MODIFIERS[k], strlen(MODIFIERS[k]))) return true;
    }
    return false;
}

/* Matches whole delimited tokens; `-` in a pattern also matches `_`. */
static bool has_token(const AttrView *a, const char *const *list, size_t count, bool modifiers) {
    if (!a) return false;
    const uint8_t *v = a->val;
    size_t n = a->vlen;
    for (size_t i = 0; i < n; ++i) {
        if (is_token_delim(v[i]) || (i > 0 && !is_token_delim(v[i - 1]))) continue;
        uint8_t first = to_lower(v[i]);
        for (size_t k = 0; k < count; ++k) {
            const char *pat = list[k];
            if ((uint8_t)pat[0] != first) continue;
            size_t j = 1;
            while (pat[j] != '\0' && i + j < n &&
                   (to_lower(v[i + j]) == (uint8_t)pat[j] ||
                    (pat[j] == '-' && v[i + j] == '_'))) {
                j++;
            }
            if (pat[j] == '\0' && (i + j == n || is_token_delim(v[i + j])) &&
                !(modifiers && follows_modifier(v, i))) {
                return true;
            }
        }
    }
    return false;
}

static bool is_boilerplate_role(const AttrView *role) {
    static const char *const ROLES[] = {
        "navigation", "banner", "complementary", "contentinfo", "search", "dialog", "alertdialog",
    };
    if (!role) return false;
    size_t s = 0;
    while (s < role->vlen && is_ws(role->val[s])) s++;
    size_t e = s;
    while (e < role->vlen && !is_ws(role->val[e])) e++;
    for (size_t k = 0; k < TOKEN_COUNT(ROLES); ++k) {
        if (eq_ci(role->val + s, e - s, ROLES[k], strlen(ROLES[k]))) return true;
    }
    return false;
}

static bool has_boilerplate_attrs(const uint8_t *name, uint32_t tag_key,
                                  const TagAttrs *attrs) {
    bool is_container = false;
    bool skip_role = false;
    switch (tag_key) {
    case (3U << 8) | 'd': is_container = eq_ci(name, 3, "div", 3); break;
    case (7U << 8) | 's': is_container = eq_ci(name, 7, "section", 7); break;
    case (2U << 8) | 'u': is_container = eq_ci(name, 2, "ul", 2); break;
    case (4U << 8) | 'f': is_container = eq_ci(name, 4, "form", 4); break;
    case (4U << 8) | 'm': skip_role = eq_ci(name, 4, "main", 4); break;
    case (7U << 8) | 'a': skip_role = eq_ci(name, 7, "article", 7); break;
    case (4U << 8) | 'b': skip_role = eq_ci(name, 4, "body", 4); break;
    case (4U << 8) | 'h': skip_role = eq_ci(name, 4, "html", 4); break;
    default: break;
    }
    const AttrView *hidden = NULL, *role = NULL, *cls = NULL, *id = NULL;
    for (size_t i = 0; i < attrs->count; ++i) {
        const AttrView *a = &attrs->items[i];
        if (a->nlen == 11) {
            if (!hidden && eq_ci(a->name, 11, "aria-hidden", 11)) hidden = a;
        } else if (a->nlen == 4 && !skip_role) {
            if (!role && eq_ci(a->name, 4, "role", 4)) role = a;
        } else if (is_container && a->nlen == 5) {
            if (!cls && eq_ci(a->name, 5, "class", 5)) cls = a;
        } else if (is_container && a->nlen == 2) {
            if (!id && eq_ci(a->name, 2, "id", 2)) id = a;
        }
    }
    if (hidden && eq_ci(hidden->val, hidden->vlen, "true", 4)) return true;
    if (skip_role) return false;
    if (is_boilerplate_role(role)) return true;
    if (!cls && !id) return false;
    size_t np = TOKEN_COUNT(BOILERPLATE_TOKENS);
    if (!has_token(cls, BOILERPLATE_TOKENS, np, true) &&
        !has_token(id, BOILERPLATE_TOKENS, np, true)) {
        return false;
    }
    size_t nc = TOKEN_COUNT(CONTENT_TOKENS);
    return !has_token(cls, CONTENT_TOKENS, nc, false) && !has_token(id, CONTENT_TOKENS, nc, false);
}

/* Appends `st->url`, encoding '|' inside tables so it cannot split a cell. */
static void push_url_escaped(ParserState *st, RcBuf *dst) {
    const uint8_t *url = st->url.data;
    size_t len = st->url.len;
    if (st->cell_depth == 0) {
        buf_push_bytes(dst, url, len);
        return;
    }
    for (size_t i = 0; i < len;) {
        size_t rel = inline_find_byte(url + i, len - i, '|');
        buf_push_bytes(dst, url + i, rel);
        i += rel;
        if (i < len) {
            buf_push_str(dst, "%7C");
            i++;
        }
    }
}

static void record_link(ParserState *st, const TagAttrs *attrs, bool set_anchor) {
    const AttrView *href = find_attr(attrs, "href", 4);
    if (!href || href->vlen == 0 || !clean_link(st, href->val, href->vlen)) {
        return;
    }
    const AttrView *rel = find_attr(attrs, "rel", 3);
    bool nf = rel && (contains_ci(rel->val, rel->vlen, "nofollow", 8) ||
                      contains_ci(rel->val, rel->vlen, "ugc", 3));
    push_url_line(st, &st->doc->links, (const uint8_t *)(nf ? "1\t" : "0\t"), 2);

    if (set_anchor && st->url.len <= RC_MAX_HREF_BYTES) {
        reset_buf(&st->anchor_href);
        buf_reserve(&st->anchor_href, st->url.len);
        push_url_escaped(st, &st->anchor_href);
    }
}

static void open_list_item(ParserState *st) {
    if (skipping(st) || inline_only(st)) {
        st->pending_space = true;
        push_frame(st, FR_LI);
        return;
    }
    Frame *list = NULL;
    for (size_t i = st->sp; i > 0; --i) {
        if (st->stack[i - 1].kind == FR_OL || st->stack[i - 1].kind == FR_UL) {
            list = &st->stack[i - 1];
            break;
        }
    }
    char marker[16] = "- ";
    size_t n = 2;
    if (list && list->kind == FR_OL) {
        uint32_t v = list->counter++;
        char rev[12];
        size_t digits = 0;
        do {
            rev[digits++] = (char)('0' + (v % 10));
            v /= 10;
        } while (v > 0 && digits < sizeof(rev));
        n = 0;
        while (digits > 0) marker[n++] = rev[--digits];
        marker[n++] = '.';
        marker[n++] = ' ';
    }
    st->li_fresh = false;
    md_ensure_nl(st, 1);
    if (!st->plain) {
        begin_content(st, &st->doc->markdown);
        buf_push_bytes(&st->doc->markdown, (const uint8_t *)marker, n);
    }
    st->li_fresh = true;
    if (push_frame(st, FR_LI) && !st->plain) push_line_prefix(st, "                ", n);
}

static uint32_t parse_colspan(const TagAttrs *attrs) {
    const AttrView *a = find_attr(attrs, "colspan", 7);
    if (!a) return 1;
    uint32_t v = 0;
    for (size_t i = 0; i < a->vlen && a->val[i] >= '0' && a->val[i] <= '9' && v <= 16; ++i) {
        v = v * 10 + (uint32_t)(a->val[i] - '0');
    }
    return v == 0 ? 1 : v > 16 ? 16 : v;
}

static bool usable_image_src(const AttrView *a) {
    return a && a->vlen > 0 && !has_scheme(a->val, a->vlen, "data:");
}

/* Leaves the first usable `srcset` candidate URL in `st->url`. */
static bool srcset_url(ParserState *st, const AttrView *set) {
    const uint8_t *v = set->val;
    size_t n = set->vlen;
    size_t i = 0;
    while (i < n) {
        while (i < n && (is_ws(v[i]) || v[i] == ',')) i++;
        size_t s = i;
        while (i < n && !is_ws(v[i])) i++;
        size_t e = i;
        if (e > s && v[e - 1] == ',') {
            while (e > s && v[e - 1] == ',') e--;
        } else {
            while (i < n && v[i] != ',') i++;
        }
        AttrView c = { NULL, 0, v + s, e - s };
        if (usable_image_src(&c) && clean_link(st, c.val, c.vlen)) return true;
    }
    return false;
}

static void emit_image(ParserState *st, const TagAttrs *attrs) {
    if (st->plain || skipping(st) || st->title_depth > 0 || st->code_depth > 0) return;
    const AttrView *src = find_attr(attrs, "src", 3);
    if (!usable_image_src(src)) {
        const AttrView *lazy = find_attr(attrs, "data-src", 8);
        if (!usable_image_src(lazy)) lazy = find_attr(attrs, "data-original", 13);
        if (usable_image_src(lazy)) src = lazy;
    }
    bool from_set = false;
    if (!usable_image_src(src)) {
        const AttrView *set = find_attr(attrs, "srcset", 6);
        from_set = set && srcset_url(st, set);
    }
    if (!from_set && (!src || !clean_link(st, src->val, src->vlen))) return;
    if (has_scheme(st->url.data, st->url.len, "data:") && st->url.len > RC_MAX_DATA_URI_BYTES) return;

    RcBuf *dst = active_text_buf(st);
    begin_content(st, dst);
    buf_push_str(dst, "![");
    const AttrView *alt = find_attr(attrs, "alt", 3);
    if (alt && alt->vlen > 0) {
        reset_buf(&st->raw);
        push_decoded_attr(&st->raw, alt->val, alt->vlen);
        buf_reserve(dst, st->raw.len);
        for (size_t i = 0; i < st->raw.len;) {
            size_t run = i;
            uint8_t c = 0;
            for (; i < st->raw.len; ++i) {
                c = st->raw.data[i];
                /* A plain space is the only whitespace copied unchanged. */
                if ((is_ws(c) && c != ' ') || c == '[' || c == ']' || c == '\\' ||
                    (c == '|' && st->cell_depth > 0)) {
                    break;
                }
            }
            if (i > run) buf_push_bytes(dst, st->raw.data + run, i - run);
            if (i >= st->raw.len) break;
            if (is_ws(c)) {
                buf_push_byte(dst, ' ');
            } else {
                buf_push_byte(dst, '\\');
                buf_push_byte(dst, c);
            }
            i++;
        }
    }
    buf_push_str(dst, "](");
    buf_reserve(dst, st->url.len + 1);
    push_url_escaped(st, dst);
    buf_push_byte(dst, ')');
}

static void handle_close_tag(ParserState *st, const uint8_t *name, size_t nlen) {
    if (st->sp > 0) {
        const Frame *top = &st->stack[st->sp - 1];
        if (same_name(top->name, top->nlen, name, nlen)) {
            pop_to(st, st->sp);
            return;
        }
    }
    uint8_t want = classify_close(name, nlen);
    bool blocked = false; /* a structural boundary was crossed */
    for (size_t k = st->sp; k > 0; --k) {
        const Frame *f = &st->stack[k - 1];
        bool named = (f->kind == FR_SKIP_CHROME ||
                      (!blocked && want == FR_OTHER && f->kind == FR_OTHER)) &&
                     same_name(f->name, f->nlen, name, nlen);
        bool kind_match = !blocked && want != FR_OTHER && f->kind == want &&
                          (want != FR_SEMANTIC || same_name(f->name, f->nlen, name, nlen));
        if (named || kind_match) {
            pop_to(st, k);
            return;
        }
        /* Stray closes must not unwind past these, but hidden regions may still end. */
        if ((f->kind == FR_TABLE && want != FR_TABLE) ||
            (want == FR_LI && (f->kind == FR_UL || f->kind == FR_OL)) ||
            (want == FR_OTHER && (f->kind == FR_CELL || f->kind == FR_LI ||
                                  f->kind == FR_BLOCK || f->kind == FR_MAIN ||
                                  f->kind == FR_SEMANTIC || f->kind == FR_P))) {
            blocked = true;
        }
    }
}

static void free_scratch(ParserState *st) {
    buf_free(&st->pre_buf);
    buf_free(&st->code_buf);
    buf_free(&st->anchor_href);
    buf_free(&st->anchor_text);
    buf_free(&st->raw);
    buf_free(&st->url);
}

static int rc_doc_parse_html_impl(const uint8_t *html, size_t len, int only_main,
                                  size_t max_md_bytes, RcDoc *out, bool plain_text) {
    memset(out, 0, sizeof(*out));
    size_t md_limit = max_md_bytes > 0 ? max_md_bytes : (4 * 1024 * 1024);
    size_t md_init = len / 2 + 256;
    if (md_init > md_limit) md_init = md_limit;
    buf_init(&out->markdown, md_init, md_limit);
    buf_init(&out->title, 0, RC_MAX_META_BYTES);
    buf_init(&out->description, 0, RC_MAX_META_BYTES);
    buf_init(&out->canonical, 0, RC_MAX_META_BYTES);
    buf_init(&out->base_href, 0, RC_MAX_META_BYTES);
    buf_init(&out->language, 0, 128);
    buf_init(&out->author, 0, RC_MAX_META_BYTES);
    buf_init(&out->published, 0, 256);
    buf_init(&out->modified, 0, 256);
    buf_init(&out->image, 0, RC_MAX_META_BYTES);
    buf_init(&out->robots, 0, 256);
    buf_init(&out->meta_refresh, 0, RC_MAX_META_BYTES);
    buf_init(&out->links, 0, RC_MAX_LINKS_BYTES);
    buf_init(&out->json_ld, 0, RC_MAX_JSONLD_BYTES);
    buf_init(&out->feeds, 0, RC_MAX_META_BYTES);
    buf_init(&out->alternates, 0, RC_MAX_META_BYTES);
    buf_init(&out->site_name, 0, RC_MAX_META_BYTES);
    buf_init(&out->og_type, 0, 256);
    buf_init(&out->og_url, 0, RC_MAX_META_BYTES);
    buf_init(&out->section, 0, RC_MAX_META_BYTES);

    ParserState st;
    memset(&st, 0, offsetof(ParserState, stack));
    st.doc = out;
    st.html = html;
    st.html_end = html + len;
    st.plain = plain_text;
    buf_init(&st.pre_buf, 0, RC_MAX_PRE_BYTES);
    buf_init(&st.code_buf, 0, RC_MAX_INLINE_BYTES);
    buf_init(&st.anchor_href, 0, 3 * RC_MAX_HREF_BYTES);
    buf_init(&st.anchor_text, 0, RC_MAX_INLINE_BYTES);
    buf_init(&st.raw, 0, RC_MAX_URL_BYTES);
    buf_init(&st.url, 0, RC_MAX_URL_BYTES);

    TagAttrs attrs;
    size_t i = 0;

    while (i < len) {
        size_t rel = inline_find_text_break(html + i, len - i);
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
            i = skip_comment(html, len, i);
            continue;
        }
        size_t ns = i + 1;
        bool is_close = false;
        if (ns < len && html[ns] == '/') {
            is_close = true;
            ns++;
        }
        if (ns < len && (html[ns] == '!' || html[ns] == '?')) {
            size_t gt = inline_find_byte(html + i, len - i, '>');
            i = (i + gt < len) ? (i + gt + 1) : len;
            continue;
        }
        size_t ne = skip_name(html, len, ns);
        size_t nlen = ne - ns;
        if (nlen == 0) {
            emit_text(&st, &c, 1);
            i++;
            continue;
        }
        out->tag_count++;
        const uint8_t *name = html + ns;
        if (is_close && ne < len && html[ne] == '>') {
            if (st.overflow_depth > 0) {
                if (same_name(name, nlen, st.overflow_name, st.overflow_nlen)) {
                    st.overflow_depth--;
                }
            } else {
                handle_close_tag(&st, name, nlen);
            }
            i = ne + 1;
            continue;
        }
        size_t after;
        bool self_close;
        if (!is_close && ne < len && html[ne] == '>') {
            attrs.count = 0;
            attrs.overflow = false;
            after = ne + 1;
            self_close = false;
        } else {
            size_t gt = scan_tag_attrs(html, len, ne, &attrs);
            if (attrs.count > out->max_tag_attrs) {
                out->max_tag_attrs = attrs.count;
            }
            if (attrs.overflow) {
                out->max_tag_attrs = RC_MAX_ATTRS + 1;
                free_scratch(&st);
                rc_doc_free(out);
                return -1;
            }
            after = (gt < len && html[gt] == '>') ? (gt + 1) : len;
            self_close = gt > ne && gt < len && html[gt - 1] == '/';
        }

        uint32_t tag_key = ((uint32_t)nlen << 8) | (uint32_t)to_lower(name[0]);
        if (!is_close) {
            if (tag_key == ((6U << 8) | 's') && eq_ci(name, 6, "script", 6)) {
                out->script_count++;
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
            bool is_raw = false;
            switch (tag_key) {
            case (5U << 8) | 's': is_raw = eq_ci(name, 5, "style", 5); break;
            case (8U << 8) | 'n': is_raw = eq_ci(name, 8, "noscript", 8); break;
            case (8U << 8) | 't':
                is_raw = eq_ci(name, 8, "template", 8) || eq_ci(name, 8, "textarea", 8);
                break;
            case (3U << 8) | 's': is_raw = eq_ci(name, 3, "svg", 3); break;
            case (6U << 8) | 'i': is_raw = eq_ci(name, 6, "iframe", 6); break;
            case (6U << 8) | 'c': is_raw = eq_ci(name, 6, "canvas", 6); break;
            default: break;
            }
            if (is_raw) {
                if (!self_close) {
                    char low[16];
                    size_t cl = nlen < 15 ? nlen : 15;
                    for (size_t k = 0; k < cl; ++k) low[k] = (char)to_lower(name[k]);
                    size_t cend = after;
                    i = eq_ci(name, nlen, "template", 8) || eq_ci(name, nlen, "svg", 3)
                        ? find_nested_close(html, len, after, low, cl)
                        : find_raw_close(html, len, after, low, cl, &cend);
                } else {
                    i = after;
                }
                continue;
            }
        }

        if (st.overflow_depth > 0) {
            if (same_name(name, nlen, st.overflow_name, st.overflow_nlen)) {
                if (is_close) st.overflow_depth--;
                else st.overflow_depth++;
            } else if (!is_close && eq_ci(name, nlen, "a", 1)) {
                out->anchor_count++;
                record_link(&st, &attrs, false);
            }
            i = after;
            continue;
        }

        if (is_close) {
            handle_close_tag(&st, name, nlen);
            i = after;
            continue;
        }

        /* Opening tag */
        bool early_done = true;
        switch (tag_key) {
        case (4U << 8) | 'h':
            if (eq_ci(name, 4, "html", 4)) {
                const AttrView *lang = find_attr(&attrs, "lang", 4);
                if (lang) buf_set_once_decoded(&out->language, lang->val, lang->vlen);
            } else {
                early_done = false;
            }
            break;
        case (4U << 8) | 'b':
            if (eq_ci(name, 4, "base", 4)) {
                const AttrView *href = find_attr(&attrs, "href", 4);
                if (href) set_url_once(&st, &out->base_href, href);
            } else {
                early_done = false;
            }
            break;
        case (4U << 8) | 'm':
            if (eq_ci(name, 4, "meta", 4)) {
                handle_meta_tag(out, &attrs);
            } else {
                early_done = false;
            }
            break;
        case (4U << 8) | 'l':
            if (eq_ci(name, 4, "link", 4)) {
                handle_link_tag(&st, &attrs);
            } else {
                early_done = false;
            }
            break;
        case (2U << 8) | 'b':
            if (eq_ci(name, 2, "br", 2)) {
                emit_break(&st);
            } else {
                early_done = false;
            }
            break;
        case (2U << 8) | 'h':
            if (eq_ci(name, 2, "hr", 2)) {
                implicit_close(&st, FR_BIT(FR_P), FR_BIT(FR_TABLE) | FR_BIT(FR_CELL) | FR_BIT(FR_ANCHOR));
                if (!skipping(&st)) {
                    md_ensure_nl(&st, 2);
                    if (!inline_only(&st) && !st.plain) {
                        begin_content(&st, &out->markdown);
                        buf_push_str(&out->markdown, "---");
                        md_ensure_nl(&st, 2);
                    }
                }
            } else {
                early_done = false;
            }
            break;
        case (3U << 8) | 'i':
            if (eq_ci(name, 3, "img", 3)) {
                emit_image(&st, &attrs);
            } else {
                early_done = false;
            }
            break;
        default:
            early_done = is_void_name(name, nlen);
            break;
        }
        if (early_done) {
            i = after;
            continue;
        }

        if (tag_key == ((3U << 8) | 'd') && eq_ci(name, 3, "div", 3)) {
            const AttrView *id = find_attr(&attrs, "id", 2);
            if (id && (eq_ci(id->val, id->vlen, "__next", 6) ||
                       eq_ci(id->val, id->vlen, "__nuxt", 6) ||
                       eq_ci(id->val, id->vlen, "root", 4) ||
                       eq_ci(id->val, id->vlen, "app", 3))) {
                out->has_spa_root = 1;
            }
        }

        st.tag_name = name;
        st.tag_nlen = nlen;
        implicit_end_tags(&st, name, tag_key);

        if (only_main) {
            bool skip_chrome = false;
            switch (tag_key) {
            case (3U << 8) | 'n': skip_chrome = eq_ci(name, 3, "nav", 3); break;
            case (6U << 8) | 'f': skip_chrome = eq_ci(name, 6, "footer", 6); break;
            case (5U << 8) | 'a': skip_chrome = eq_ci(name, 5, "aside", 5); break;
            case (6U << 8) | 'h':
                skip_chrome = st.article_depth == 0 && st.main_depth == 0 &&
                              eq_ci(name, 6, "header", 6);
                break;
            default: break;
            }
            if (!skip_chrome && attrs.count > 0) {
                skip_chrome = has_boilerplate_attrs(name, tag_key, &attrs);
            }
            if (skip_chrome) {
                /* Hidden links still belong to the crawl frontier. */
                if (tag_key == ((1U << 8) | 'a')) {
                    out->anchor_count++;
                    record_link(&st, &attrs, false);
                }
                if (push_frame(&st, FR_SKIP_CHROME)) {
                    st.skip_chrome_depth++;
                } else {
                    st.overflow_name = name;
                    st.overflow_nlen = nlen;
                    st.overflow_depth = 1;
                }
                i = after;
                continue;
            }
        }

        bool handled = true;
        switch (tag_key) {
        case (5U << 8) | 't':
            if (eq_ci(name, 5, "title", 5)) {
                if (push_frame(&st, FR_TITLE)) {
                    if (st.title_depth == 0) {
                        st.title_meta_len = st.seen_title ? 0 : out->title.len;
                        st.seen_title = true;
                    }
                    st.title_depth++;
                }
            } else if (eq_ci(name, 5, "table", 5)) {
                md_ensure_nl(&st, 2);
                if (push_frame(&st, FR_TABLE)) {
                    st.table_depth++;
                    if (st.table_depth == 1) {
                        st.table_rows = 0;
                        st.row_cols = 0;
                        st.header_cols = 0;
                    }
                }
            } else {
                handled = false;
            }
            break;
        case (4U << 8) | 'm':
            if (eq_ci(name, 4, "main", 4)) {
                out->has_main_tag = 1;
                if (push_frame(&st, FR_MAIN)) st.main_depth++;
            } else {
                handled = false;
            }
            break;
        case (7U << 8) | 'a':
            if (eq_ci(name, 7, "article", 7)) {
                out->has_main_tag = 1;
                if (push_frame(&st, FR_ARTICLE)) st.article_depth++;
            } else {
                handled = false;
            }
            break;
        case (2U << 8) | 'h':
            if (name[1] >= '1' && name[1] <= '6') {
                if (!skipping(&st)) {
                    md_ensure_nl(&st, 2);
                    if (!inline_only(&st) && !st.plain) {
                        static const char HASHES[] = "######";
                        begin_content(&st, &out->markdown);
                        buf_push_bytes(&out->markdown, (const uint8_t *)HASHES, (size_t)(name[1] - '0'));
                        buf_push_byte(&out->markdown, ' ');
                    }
                }
                push_frame(&st, FR_HEADING);
            } else {
                handled = false;
            }
            break;
        case (1U << 8) | 'p':
            md_ensure_nl(&st, 2);
            push_frame(&st, FR_P);
            break;
        case (3U << 8) | 'd':
            if (eq_ci(name, 3, "div", 3)) {
                Frame *f = push_frame(&st, FR_BLOCK);
                if (f && lang_from_class(&attrs, "highlight-source-", st.hint_lang)) f->extra = 1;
            } else if (eq_ci(name, 3, "del", 3)) {
                open_mark(&st, FR_DEL);
            } else {
                handled = false;
            }
            break;
        case (7U << 8) | 's':
            if (eq_ci(name, 7, "section", 7)) {
                Frame *f = push_frame(&st, FR_BLOCK);
                if (f && lang_from_class(&attrs, "highlight-source-", st.hint_lang)) f->extra = 1;
            } else {
                handled = false;
            }
            break;
        case (3U << 8) | 'p':
            if (eq_ci(name, 3, "pre", 3)) {
                if (push_frame(&st, FR_PRE)) {
                    if (st.pre_depth == 0) {
                        reset_buf(&st.pre_buf);
                        memcpy(st.pre_lang, st.hint_lang, sizeof(st.pre_lang));
                        extract_code_lang(&attrs, true, st.pre_lang);
                    }
                    st.pre_depth++;
                }
            } else {
                handled = false;
            }
            break;
        case (4U << 8) | 'c':
            if (eq_ci(name, 4, "code", 4)) {
                if (push_frame(&st, FR_CODE)) {
                    if (st.pre_depth > 0 && st.pre_lang[0] == '\0') {
                        extract_code_lang(&attrs, false, st.pre_lang);
                    } else if (st.pre_depth == 0 && st.code_depth == 0) {
                        reset_buf(&st.code_buf);
                    }
                    st.code_depth++;
                }
            } else {
                handled = false;
            }
            break;
        case (6U << 8) | 's':
            if (eq_ci(name, 6, "strong", 6)) {
                open_mark(&st, FR_STRONG);
            } else {
                handled = false;
            }
            break;
        case (1U << 8) | 'b':
            open_mark(&st, FR_STRONG);
            break;
        case (2U << 8) | 'e':
            if (eq_ci(name, 2, "em", 2)) {
                open_mark(&st, FR_EM);
            } else {
                handled = false;
            }
            break;
        case (1U << 8) | 'i':
            open_mark(&st, FR_EM);
            break;
        case (1U << 8) | 's':
            open_mark(&st, FR_DEL);
            break;
        case (2U << 8) | 'u':
            if (eq_ci(name, 2, "ul", 2)) {
                md_ensure_nl(&st, st.list_depth == 0 ? 2 : 1);
                if (push_frame(&st, FR_UL)) st.list_depth++;
            } else {
                handled = false;
            }
            break;
        case (2U << 8) | 'o':
            if (eq_ci(name, 2, "ol", 2)) {
                uint32_t start_num = 1;
                const AttrView *sv = find_attr(&attrs, "start", 5);
                if (sv) {
                    uint32_t parsed = 0;
                    size_t k = 0;
                    while (k < sv->vlen && sv->val[k] >= '0' && sv->val[k] <= '9' && parsed < 100000) {
                        parsed = parsed * 10 + (uint32_t)(sv->val[k++] - '0');
                    }
                    if (k > 0 && parsed < 100000) start_num = parsed;
                }
                md_ensure_nl(&st, st.list_depth == 0 ? 2 : 1);
                Frame *f = push_frame(&st, FR_OL);
                if (f) {
                    f->counter = start_num;
                    st.list_depth++;
                }
            } else {
                handled = false;
            }
            break;
        case (2U << 8) | 'l':
            if (eq_ci(name, 2, "li", 2)) {
                open_list_item(&st);
            } else {
                handled = false;
            }
            break;
        case (10U << 8) | 'b':
            if (eq_ci(name, 10, "blockquote", 10)) {
                md_ensure_nl(&st, 2);
                if (push_frame(&st, FR_QUOTE) && !st.plain) push_line_prefix(&st, "> ", 2);
            } else {
                handled = false;
            }
            break;
        case (1U << 8) | 'a':
            out->anchor_count++;
            {
                bool outermost = st.anchor_depth == 0;
                if (outermost && st.pre_depth == 0 && st.code_depth == 0) {
                    reset_buf(&st.anchor_text);
                    reset_buf(&st.anchor_href);
                    st.anchor_lead_space = st.pending_space;
                    st.anchor_has_block = false;
                    st.pending_space = false;
                }
                record_link(&st, &attrs, outermost);
                if (push_frame(&st, FR_ANCHOR)) st.anchor_depth++;
            }
            break;
        case (2U << 8) | 't':
            if (eq_ci(name, 2, "tr", 2)) {
                if (st.table_depth == 1) {
                    st.row_cols = 0;
                }
                push_frame(&st, FR_TR);
            } else if (eq_ci(name, 2, "td", 2) || eq_ci(name, 2, "th", 2)) {
                uint32_t span = 0;
                if (st.table_depth == 1 && !skipping(&st) && !inline_only(&st)) {
                    if (st.row_cols == 0) md_ensure_nl(&st, 1);
                    if (!st.plain) md_str(&st, st.row_cols == 0 ? "| " : " | ");
                    st.pending_space = st.plain && st.row_cols > 0;
                    st.row_cols++;
                    span = parse_colspan(&attrs);
                }
                Frame *f = push_frame(&st, FR_CELL);
                if (f) {
                    f->counter = span;
                    if (st.table_depth > 0) st.cell_depth++;
                }
            } else {
                handled = false;
            }
            break;
        case (2U << 8) | 'd':
            if (eq_ci(name, 2, "dl", 2)) {
                push_frame(&st, FR_DL);
            } else if (eq_ci(name, 2, "dt", 2)) {
                md_ensure_nl(&st, 1);
                Frame *f = push_frame(&st, FR_DT);
                if (f && !st.plain && !skipping(&st) && st.strong_depth == 0 && st.pre_depth == 0 &&
                    st.code_depth == 0 && st.title_depth == 0) {
                    st.strong_depth++;
                    f->target = active_text_buf(&st);
                    st.pending_marks[st.pending_mark_count++] = (uint16_t)(st.sp - 1);
                }
            } else if (eq_ci(name, 2, "dd", 2)) {
                push_frame(&st, FR_DD);
            } else {
                handled = false;
            }
            break;
        default:
            handled = false;
            break;
        }
        if (!handled) {
            if (is_semantic_block(name, nlen)) {
                md_ensure_nl(&st, 2);
                if (!self_close) push_frame(&st, FR_SEMANTIC);
            } else if (!self_close) {
                push_frame(&st, FR_OTHER);
            }
        }

        i = after;
    }

    pop_to(&st, 1);
    RcBuf *outputs[] = {
        &out->markdown, &out->title,     &out->description,  &out->canonical,
        &out->base_href, &out->language, &out->author,       &out->published,
        &out->modified,  &out->image,    &out->robots,       &out->meta_refresh,
        &out->links,     &out->json_ld,  &out->feeds,        &out->alternates,
        &out->site_name, &out->og_type,  &out->og_url,       &out->section,
    };
    for (size_t k = 0; k < sizeof(outputs) / sizeof(outputs[0]); ++k) {
        buf_trim_utf8_tail(outputs[k]);
    }
    buf_trim_ascii_ws_end(&out->markdown);
    buf_trim_ascii_ws_end(&out->title);

    free_scratch(&st);
    return 0;
}

int rc_doc_parse_html(const uint8_t *html, size_t len,
                      int only_main, size_t max_md_bytes, RcDoc *out) {
    return rc_doc_parse_html_impl(html, len, only_main, max_md_bytes, out, false);
}

int rc_doc_parse_html_text(const uint8_t *html, size_t len,
                           int only_main, size_t max_md_bytes, RcDoc *out) {
    return rc_doc_parse_html_impl(html, len, only_main, max_md_bytes, out, true);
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
    buf_free(&doc->site_name);
    buf_free(&doc->og_type);
    buf_free(&doc->og_url);
    buf_free(&doc->section);
}

/* Appends one byte of stripped text, writing any pending separator first. */
static inline __attribute__((always_inline)) void strip_put(RcBuf *out, uint8_t c, bool keep_nl,
                                                            bool *pending_space,
                                                            int *pending_nl) {
    if (is_ws(c)) {
        if (c == '\n' && keep_nl) {
            if (*pending_nl < 2) ++*pending_nl;
        } else {
            *pending_space = true;
        }
        return;
    }
    uint8_t seq[3];
    size_t n = 0;
    if (out->len > 0) {
        if (*pending_nl > 0) {
            seq[n++] = '\n';
            if (*pending_nl > 1) seq[n++] = '\n';
        } else if (*pending_space) {
            seq[n++] = ' ';
        }
    }
    seq[n++] = c;
    *pending_nl = 0;
    *pending_space = false;
    for (size_t k = 0; k < n; ++k) {
        if (out->len >= out->cap) {
            out->truncated = 1;
            return;
        }
        out->data[out->len++] = seq[k];
    }
}

int rc_c_strip_html_fast(const uint8_t *src, size_t src_len,
                         uint8_t *dst, size_t dst_cap, size_t *out_len) {
    RcBuf out = { dst, 0, dst_cap, dst_cap, 0 };
    bool pending_space = false;
    int pending_nl = 0;
    size_t i = 0;
    while (i < src_len && !out.truncated) {
        size_t rel = inline_find_text_break(src + i, src_len - i);
        if (rel > 0) {
            if (out.cap - out.len >= rel + 2) {
                const uint8_t *p = src + i;
                const uint8_t *end = p + rel;
                uint8_t *dst_p = out.data + out.len;
                uint8_t *dst_start = out.data;
                while (p < end) {
                    uint8_t c = *p;
                    if (WS_LUT[c]) {
                        ++p;
                        if (c == '\n') {
                            if (pending_nl < 2) pending_nl++;
                        } else {
                            pending_space = true;
                        }
                        continue;
                    }
                    if (dst_p > dst_start) {
                        if (pending_nl > 0) {
                            *dst_p++ = '\n';
                            if (pending_nl > 1) *dst_p++ = '\n';
                        } else if (pending_space) {
                            *dst_p++ = ' ';
                        }
                    }
                    pending_nl = 0;
                    pending_space = false;
#ifdef __AVX2__
                    if (src + src_len - p >= 32 && out.data + out.cap - dst_p >= 32) {
                        /* Copy words with single spaces between them in one go. */
                        __m256i v = _mm256_loadu_si256((const __m256i *)(const void *)p);
                        __m256i d = _mm256_sub_epi8(v, _mm256_set1_epi8(9));
                        __m256i ctl = _mm256_cmpeq_epi8(_mm256_min_epu8(d, _mm256_set1_epi8(4)), d);
                        uint32_t sp = (uint32_t)_mm256_movemask_epi8(
                            _mm256_cmpeq_epi8(v, _mm256_set1_epi8(' ')));
                        uint32_t stop = (uint32_t)_mm256_movemask_epi8(ctl) | (sp & (sp << 1));
                        size_t n = stop ? (size_t)__builtin_ctz(stop) : 32;
                        if (n > (size_t)(end - p)) n = (size_t)(end - p);
                        if (n > 0) {
                            _mm256_storeu_si256((__m256i *)(void *)dst_p, v);
                            p += n;
                            dst_p += n;
                            if (p[-1] == ' ') {
                                --dst_p;
                                pending_space = true;
                            }
                            continue;
                        }
                    }
#endif
                    do {
                        *dst_p++ = *p++;
                    } while (p < end && !WS_LUT[*p]);
                }
                out.len = (size_t)(dst_p - dst_start);
            } else {
                for (size_t k = 0; k < rel && !out.truncated; ++k) {
                    strip_put(&out, src[i + k], true, &pending_space, &pending_nl);
                }
            }
            i += rel;
            if (i >= src_len || out.truncated) break;
        }
        uint8_t c = src[i];
        if (c == '&') {
            uint8_t dec[4];
            size_t dlen = 0;
            size_t used = decode_entity(src + i, src_len - i, dec, &dlen);
            /* Decoded whitespace such as `&#10;` is a space, never a line break. */
            for (size_t k = 0; k < dlen && !out.truncated; ++k) {
                strip_put(&out, dec[k], false, &pending_space, &pending_nl);
            }
            i += used;
        } else if (c == '<') {
            if (i + 4 <= src_len && memcmp(src + i, "<!--", 4) == 0) {
                i = skip_comment(src, src_len, i);
                continue;
            }
            size_t ns = i + 1;
            bool is_close = false;
            if (ns < src_len && src[ns] == '/') { is_close = true; ns++; }
            size_t ne = skip_name(src, src_len, ns);
            size_t nlen = ne - ns;
            if (nlen == 0 && !is_close &&
                !(ns < src_len && (src[ns] == '!' || src[ns] == '?'))) {
                strip_put(&out, c, false, &pending_space, &pending_nl);
                i++;
                continue;
            }
            size_t gt = (ne < src_len && src[ne] == '>')
                ? ne
                : ne + inline_find_byte(src + ne, src_len - ne, '>');
            size_t after = gt < src_len ? gt + 1 : src_len;
            bool self_close = gt > ne && gt < src_len && src[gt - 1] == '/';
            if (!is_close && !self_close && nlen > 0 &&
                (eq_ci(src + ns, nlen, "script", 6) ||
                 eq_ci(src + ns, nlen, "style", 5) ||
                 eq_ci(src + ns, nlen, "noscript", 8) ||
                 eq_ci(src + ns, nlen, "svg", 3) ||
                 eq_ci(src + ns, nlen, "template", 8) ||
                 eq_ci(src + ns, nlen, "textarea", 8))) {
                char low[16];
                size_t cl = nlen < 15 ? nlen : 15;
                for (size_t k = 0; k < cl; ++k) low[k] = (char)to_lower(src[ns + k]);
                size_t cend = after;
                i = eq_ci(src + ns, nlen, "template", 8) || eq_ci(src + ns, nlen, "svg", 3)
                    ? find_nested_close(src, src_len, after, low, cl)
                    : find_raw_close(src, src_len, after, low, cl, &cend);
                continue;
            }
            if (nlen > 0 && (eq_ci(src + ns, nlen, "p", 1) || eq_ci(src + ns, nlen, "div", 3) ||
                             eq_ci(src + ns, nlen, "br", 2) || eq_ci(src + ns, nlen, "li", 2) ||
                             eq_ci(src + ns, nlen, "hr", 2) ||
                             (nlen == 2 && to_lower(src[ns]) == 'h' &&
                              src[ns + 1] >= '1' && src[ns + 1] <= '6'))) {
                if (pending_nl < 1) pending_nl = 1;
            }
            i = after;
        } else {
            i++;
        }
    }
    buf_trim_utf8_tail(&out);
    if (out.truncated) buf_trim_ascii_ws_end(&out);
    *out_len = out.len;
    return out.truncated;
}
