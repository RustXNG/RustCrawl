#ifndef RC_NAME_SCAN_H
#define RC_NAME_SCAN_H
#ifdef __AVX2__
#include <immintrin.h>
#endif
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

static inline __attribute__((always_inline)) size_t inline_find_quote_or_amp(
    const uint8_t *buf, size_t len, uint8_t quote, uint32_t *has_special) {
    size_t i = 0;
    if (len >= 32) {
        const __m256i v_q = _mm256_set1_epi8((char)quote);
        const __m256i v_amp = _mm256_set1_epi8('&');
        const __m256i v_zero = _mm256_setzero_si256();
        for (; i + 32 <= len; i += 32) {
            __m256i v = _mm256_loadu_si256((const __m256i *)(const void *)(buf + i));
            __m256i mq = _mm256_cmpeq_epi8(v, v_q);
            __m256i ma = _mm256_cmpeq_epi8(v, v_amp);
            __m256i mz = _mm256_cmpeq_epi8(v, v_zero);
            uint32_t m = (uint32_t)_mm256_movemask_epi8(
                _mm256_or_si256(mq, _mm256_or_si256(ma, mz)));
            if (m) {
                size_t pos = i + (size_t)__builtin_ctz(m);
                if (buf[pos] != quote) {
                    *has_special |= 2;
                    return pos + 1 + inline_find_byte(buf + pos + 1, len - pos - 1, quote);
                }
                return pos;
            }
        }
    }
    if (len - i >= 16) {
        const __m128i v_q = _mm_set1_epi8((char)quote);
        const __m128i v_amp = _mm_set1_epi8('&');
        const __m128i v_zero = _mm_setzero_si128();
        __m128i v = _mm_loadu_si128((const __m128i *)(const void *)(buf + i));
        __m128i mq = _mm_cmpeq_epi8(v, v_q);
        __m128i ma = _mm_cmpeq_epi8(v, v_amp);
        __m128i mz = _mm_cmpeq_epi8(v, v_zero);
        uint32_t m = (uint32_t)_mm_movemask_epi8(
            _mm_or_si128(mq, _mm_or_si128(ma, mz)));
        if (m) {
            size_t pos = i + (size_t)__builtin_ctz(m);
            if (buf[pos] != quote) {
                *has_special |= 2;
                return pos + 1 + inline_find_byte(buf + pos + 1, len - pos - 1, quote);
            }
            return pos;
        }
        i += 16;
    }
    for (; i < len; ++i) {
        uint8_t c = buf[i];
        if (c == quote) return i;
        if (c == '&' || c == 0) {
            *has_special |= 2;
            return i + 1 + inline_find_byte(buf + i + 1, len - i - 1, quote);
        }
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

static inline __attribute__((always_inline)) size_t inline_find_quote_or_amp(
    const uint8_t *buf, size_t len, uint8_t quote, uint32_t *has_special) {
    size_t pos = rc_asm_find_byte(buf, len, quote);
    for (size_t i = 0; i < pos; ++i) {
        if (buf[i] == '&' || buf[i] == 0) {
            *has_special |= 2;
            break;
        }
    }
    return pos;
}
#endif

/* Index of the first byte at or after `i` that is not a tag-name character. */
static inline __attribute__((always_inline)) size_t skip_name(const uint8_t *src, size_t len,
                                                              size_t i) {
    /* Fast path 1-5 byte HTML tag names (a, p, div, span, table, input) before SIMD. */
    size_t limit = i + 6;
    if (limit > len) limit = len;
    while (i < limit) {
        if (!is_name_char(src[i])) return i;
        i++;
    }
    if (i == len) return i;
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
static inline __attribute__((always_inline)) size_t scan_attr_name(bool vertical_tab, const uint8_t *src, size_t len,
                                                                   size_t i) {
#ifdef __AVX2__
    while (len - i >= 16) {
        /* Rows: 1 = tab, LF, FF, CR; 2 = space, '/'; 4 = '=', '>'. */
        const __m128i lo = _mm_setr_epi8(2, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, vertical_tab, 1, 5, 4, 2);
        const __m128i hi = _mm_setr_epi8(1, 0, 2, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0);
        uint32_t stop = class_mask16(src + i, lo, hi);
        if (stop) return i + (size_t)__builtin_ctz(stop);
        i += 16;
    }
#endif
    while (i < len && !ATTR_NAME_STOP_LUT[src[i]] && !(vertical_tab && src[i] == '\v')) i++;
    return i;
}

#endif
