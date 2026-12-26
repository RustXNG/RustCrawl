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

static inline __attribute__((always_inline)) size_t inline_find_text_break(const uint8_t *buf,
                                                                           size_t len) {
    size_t i = 0;
    if (len >= 32) {
        const __m256i v_lt = _mm256_set1_epi8('<');
        const __m256i v_amp = _mm256_set1_epi8('&');
        const __m256i v_nul = _mm256_setzero_si256();
        for (; i + 64 <= len; i += 64) {
            __m256i v0 = _mm256_loadu_si256((const __m256i *)(const void *)(buf + i));
            __m256i eq0 = _mm256_or_si256(
                _mm256_or_si256(_mm256_cmpeq_epi8(v0, v_lt), _mm256_cmpeq_epi8(v0, v_amp)),
                _mm256_cmpeq_epi8(v0, v_nul));
            uint32_t m0 = (uint32_t)_mm256_movemask_epi8(eq0);
            if (m0) return i + (size_t)__builtin_ctz(m0);
            __m256i v1 = _mm256_loadu_si256((const __m256i *)(const void *)(buf + i + 32));
            __m256i eq1 = _mm256_or_si256(
                _mm256_or_si256(_mm256_cmpeq_epi8(v1, v_lt), _mm256_cmpeq_epi8(v1, v_amp)),
                _mm256_cmpeq_epi8(v1, v_nul));
            uint32_t m1 = (uint32_t)_mm256_movemask_epi8(eq1);
            if (m1) return i + 32 + (size_t)__builtin_ctz(m1);
        }
        if (i + 32 <= len) {
            __m256i v = _mm256_loadu_si256((const __m256i *)(const void *)(buf + i));
            __m256i eq = _mm256_or_si256(
                _mm256_or_si256(_mm256_cmpeq_epi8(v, v_lt), _mm256_cmpeq_epi8(v, v_amp)),
                _mm256_cmpeq_epi8(v, v_nul));
            uint32_t m = (uint32_t)_mm256_movemask_epi8(eq);
            if (m) return i + (size_t)__builtin_ctz(m);
            i += 32;
        }
        if (i < len) {
            __m256i v = _mm256_loadu_si256((const __m256i *)(const void *)(buf + len - 32));
            __m256i eq = _mm256_or_si256(
                _mm256_or_si256(_mm256_cmpeq_epi8(v, v_lt), _mm256_cmpeq_epi8(v, v_amp)),
                _mm256_cmpeq_epi8(v, v_nul));
            uint32_t m = (uint32_t)_mm256_movemask_epi8(eq);
            if (m) return (len - 32) + (size_t)__builtin_ctz(m);
            return len;
        }
        return len;
    }
    if (len >= 16) {
        const __m128i v_lt = _mm_set1_epi8('<');
        const __m128i v_amp = _mm_set1_epi8('&');
        const __m128i v_nul = _mm_setzero_si128();
        __m128i v0 = _mm_loadu_si128((const __m128i *)(const void *)buf);
        __m128i eq0 = _mm_or_si128(
            _mm_or_si128(_mm_cmpeq_epi8(v0, v_lt), _mm_cmpeq_epi8(v0, v_amp)),
            _mm_cmpeq_epi8(v0, v_nul));
        uint32_t m0 = (uint32_t)_mm_movemask_epi8(eq0);
        if (m0) return (size_t)__builtin_ctz(m0);
        if (len > 16) {
            __m128i v1 = _mm_loadu_si128((const __m128i *)(const void *)(buf + len - 16));
            __m128i eq1 = _mm_or_si128(
                _mm_or_si128(_mm_cmpeq_epi8(v1, v_lt), _mm_cmpeq_epi8(v1, v_amp)),
                _mm_cmpeq_epi8(v1, v_nul));
            uint32_t m1 = (uint32_t)_mm_movemask_epi8(eq1);
            if (m1) return (len - 16) + (size_t)__builtin_ctz(m1);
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

/* Word-sized runs dominate prose, so copy them without a libc call. */
static inline __attribute__((always_inline)) uint8_t *copy_run(uint8_t *out, const uint8_t *src,
                                                               size_t n) {
    if (n > 16) {
        memcpy(out, src, n);
    } else if (n >= 8) {
        memcpy(out, src, 8);
        memcpy(out + n - 8, src + n - 8, 8);
    } else if (n >= 4) {
        memcpy(out, src, 4);
        memcpy(out + n - 4, src + n - 4, 4);
    } else {
        for (size_t k = 0; k < n; ++k) out[k] = src[k];
    }
    return out + n;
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
static inline __attribute__((always_inline)) uint64_t xxh64_tail_u64(uint64_t h, uint64_t w,
                                                                     size_t rem) {
    if (rem >= 4) {
        h = rotl64(h ^ ((uint64_t)(uint32_t)w * XXH_P1), 23) * XXH_P2 + XXH_P3;
        w >>= 32;
        rem -= 4;
    }
    for (; rem > 0; --rem) {
        h = rotl64(h ^ ((w & 0xFF) * XXH_P5), 11) * XXH_P1;
        w >>= 8;
    }
    return xxh64_avalanche(h);
}
/* 4x int16_t accumulators (64 lanes) flushed every 16,384 features to prevent overflow. */
typedef struct SimAcc {
    int32_t totals[64];
} SimAcc;

static inline __attribute__((always_inline)) void sim_flush_vec(__m256i v, int32_t *dst) {
    __m256i wlo = _mm256_cvtepi16_epi32(_mm256_castsi256_si128(v));
    __m256i whi = _mm256_cvtepi16_epi32(_mm256_extracti128_si256(v, 1));
    __m256i cur_lo = _mm256_loadu_si256((const __m256i *)(const void *)dst);
    __m256i cur_hi = _mm256_loadu_si256((const __m256i *)(const void *)(dst + 8));
    _mm256_storeu_si256((__m256i *)(void *)dst, _mm256_add_epi32(cur_lo, wlo));
    _mm256_storeu_si256((__m256i *)(void *)(dst + 8), _mm256_add_epi32(cur_hi, whi));
}

static inline __attribute__((always_inline)) void sim_flush(__m256i *v0, __m256i *v1,
                                                            __m256i *v2, __m256i *v3,
                                                            int32_t totals[64]) {
    sim_flush_vec(*v0, &totals[0]);
    sim_flush_vec(*v1, &totals[16]);
    sim_flush_vec(*v2, &totals[32]);
    sim_flush_vec(*v3, &totals[48]);
#if defined(__GNUC__) || defined(__clang__)
    /* Keep totals in stack memory so v0..v3 stay in YMM registers across the loop. */
    __asm__ volatile("" : "+m"(*(int32_t (*)[64])totals));
#endif
    *v0 = *v1 = *v2 = *v3 = _mm256_setzero_si256();
}

static inline __attribute__((always_inline)) __m256i sim_lane16(__m256i acc, __m256i bytes,
                                                                __m256i shuf, __m256i m16) {
    __m256i b = _mm256_shuffle_epi8(bytes, shuf);
    return _mm256_sub_epi16(acc, _mm256_cmpeq_epi16(_mm256_and_si256(b, m16), m16));
}

static inline __attribute__((always_inline)) uint64_t sim_finish(const int32_t totals[64],
                                                                 uint64_t features) {
    const __m256i half = _mm256_set1_epi32((int)(features >> 1));
    uint64_t out = 0;
    for (int k = 0; k < 4; ++k) {
        __m256i lo = _mm256_loadu_si256((const __m256i *)(const void *)&totals[k * 16]);
        __m256i hi = _mm256_loadu_si256((const __m256i *)(const void *)&totals[k * 16 + 8]);
        uint64_t blo = (uint64_t)(unsigned)_mm256_movemask_ps(
            _mm256_castsi256_ps(_mm256_cmpgt_epi32(lo, half)));
        uint64_t bhi = (uint64_t)(unsigned)_mm256_movemask_ps(
            _mm256_castsi256_ps(_mm256_cmpgt_epi32(hi, half)));
        out |= (blo | (bhi << 8)) << (k * 16);
    }
    return out;
}

uint64_t rc_c_simhash64(const uint8_t *buf, size_t len) {
    const __m256i m16 = _mm256_setr_epi16(1, 2, 4, 8, 16, 32, 64, 128,
                                          1, 2, 4, 8, 16, 32, 64, 128);
    const __m256i shuf0 = _mm256_setr_epi8(0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                                           1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1);
    const __m256i shuf1 = _mm256_setr_epi8(2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2,
                                           3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3);
    const __m256i shuf2 = _mm256_setr_epi8(4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4,
                                           5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5);
    const __m256i shuf3 = _mm256_setr_epi8(6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6, 6,
                                           7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7);
    __m256i v0 = _mm256_setzero_si256();
    __m256i v1 = _mm256_setzero_si256();
    __m256i v2 = _mm256_setzero_si256();
    __m256i v3 = _mm256_setzero_si256();
    int32_t totals[64] = {0};
    uint32_t chunk = 0;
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
                    uint64_t h = x ^ (x >> 31);
                    const __m256i bytes = _mm256_set1_epi64x((long long)h);
                    v0 = sim_lane16(v0, bytes, shuf0, m16);
                    v1 = sim_lane16(v1, bytes, shuf1, m16);
                    v2 = sim_lane16(v2, bytes, shuf2, m16);
                    v3 = sim_lane16(v3, bytes, shuf3, m16);
                    ++features;
                    if (__builtin_expect(++chunk == 16384, 0)) {
                        sim_flush(&v0, &v1, &v2, &v3, totals);
                        chunk = 0;
                    }
                }
            }
            continue;
        }
        if (TOKEN_LUT[buf[i]] == 0) {
            ++i;
            continue;
        }
        uint8_t tok[64];
        uint64_t w0 = 0, w1 = 0;
        size_t tlen = 0;
        for (uint8_t c; i < len && (c = TOKEN_LUT[buf[i]]) != 0; ++i) {
            if (tlen < 8) {
                w0 |= (uint64_t)c << (tlen * 8);
                tlen++;
            } else if (tlen < 16) {
                w1 |= (uint64_t)c << ((tlen - 8) * 8);
                tlen++;
            } else if (tlen < sizeof(tok)) {
                tok[tlen++] = c;
            }
        }
        if (tlen >= 2) {
            uint64_t h;
            if (__builtin_expect(tlen < 8, 1)) {
                h = xxh64_tail_u64((0x51A7A540ULL + XXH_P5) + tlen, w0, tlen);
            } else if (__builtin_expect(tlen < 16, 1)) {
                uint64_t acc_h = (0x51A7A540ULL + XXH_P5) + tlen;
                acc_h = rotl64(acc_h ^ xxh_round(0, w0), 27) * XXH_P1 + XXH_P4;
                h = xxh64_tail_u64(acc_h, w1, tlen - 8);
            } else {
                memcpy(tok, &w0, 8);
                memcpy(tok + 8, &w1, 8);
                h = xxh64_token(tok, tlen, 0x51A7A540ULL);
            }
            const __m256i bytes = _mm256_set1_epi64x((long long)h);
            v0 = sim_lane16(v0, bytes, shuf0, m16);
            v1 = sim_lane16(v1, bytes, shuf1, m16);
            v2 = sim_lane16(v2, bytes, shuf2, m16);
            v3 = sim_lane16(v3, bytes, shuf3, m16);
            ++features;
            if (__builtin_expect(++chunk == 16384, 0)) {
                sim_flush(&v0, &v1, &v2, &v3, totals);
                chunk = 0;
            }
        }
    }
    if (features == 0) {
        return rc_asm_xxh64(buf, len, 0);
    }
    if (chunk > 0) {
        sim_flush(&v0, &v1, &v2, &v3, totals);
    }
    return sim_finish(totals, features);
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
        while (i < len && !ATTR_NAME_STOP_LUT[src[i]]) {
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
        if (dst->len + 2 * rem <= dst->limit && buf_reserve(dst, 2 * rem)) {
            uint8_t *out = dst->data + dst->len;
            const uint8_t *p = src + i;
            const uint8_t *end = src + len;
            while (p < end) {
                uint8_t c = *p++;
                if (!WS_LUT[c]) {
                    if ((esc_pipe && c == '|') || (esc && (c == '[' || c == ']' || c == '\\'))) {
                        *out++ = '\\';
                    }
                    *out++ = c;
                } else {
                    while (p < end && WS_LUT[*p]) {
                        ++p;
                    }
                    if (p < end) {
                        *out++ = ' ';
                    } else {
                        st->pending_space = true;
                    }
                }
            }
            dst->len = (size_t)(out - dst->data);
            return;
        }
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
    /* Worst case up front, so the loop below never needs a limit check. */
    size_t worst = (escape_pipe ? 2 * rem : rem) + 2;
    if (dst->len + worst <= dst->limit && buf_reserve(dst, worst)) {
        uint8_t *out = dst->data + dst->len;
        const uint8_t *p = src + i;
        const uint8_t *end = src + len;
        while (p < end) {
            uint8_t c = *p++;
            if (!WS_LUT[c]) {
                if (escape_pipe) {
                    if (c == '|') *out++ = '\\';
                    *out++ = c;
                } else {
                    const uint8_t *run = p - 1;
                    while (p < end && !WS_LUT[*p]) {
                        ++p;
                    }
                    out = copy_run(out, run, (size_t)(p - run));
                }
            } else {
                while (p < end && WS_LUT[*p]) {
                    ++p;
                }
                if (p < end) {
                    *out++ = ' ';
                } else {
                    st->pending_space = true;
                }
            }
        }
        dst->len = (size_t)(out - dst->data);
        return;
    }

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
        size_t ne = ns;
        while (ne < len && is_name_char(html[ne])) ne++;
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
            size_t ne = ns;
            while (ne < src_len && is_name_char(src[ne])) ne++;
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
