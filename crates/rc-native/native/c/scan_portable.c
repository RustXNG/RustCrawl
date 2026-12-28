/* Portable counterparts of scan_avx2.S for targets without the x86_64 kernels. */
#include "md_engine.h"

#include <string.h>

#ifdef __aarch64__
#include <arm_neon.h>

static inline size_t neon_first_nonzero_byte(uint8x16_t mask) {
    uint64_t lo = vgetq_lane_u64(vreinterpretq_u64_u8(mask), 0);
    if (lo != 0) {
        return (size_t)(__builtin_ctzll(lo) >> 3);
    }
    uint64_t hi = vgetq_lane_u64(vreinterpretq_u64_u8(mask), 1);
    return 8 + (size_t)(__builtin_ctzll(hi) >> 3);
}
#endif

size_t rc_asm_find_byte(const uint8_t *buf, size_t len, uint8_t needle) {
    const uint8_t *hit = len ? memchr(buf, needle, len) : NULL;
    return hit ? (size_t)(hit - buf) : len;
}

size_t rc_asm_find_html_delim(const uint8_t *buf, size_t len) {
    size_t i = 0;
#ifdef __aarch64__
    if (len >= 16) {
        uint8x16_t c_lt = vdupq_n_u8('<');
        uint8x16_t c_gt = vdupq_n_u8('>');
        uint8x16_t c_amp = vdupq_n_u8('&');
        uint8x16_t c_nul = vdupq_n_u8(0);
        for (; i + 16 <= len; i += 16) {
            uint8x16_t v = vld1q_u8(buf + i);
            uint8x16_t m = vorrq_u8(
                vorrq_u8(vceqq_u8(v, c_lt), vceqq_u8(v, c_gt)),
                vorrq_u8(vceqq_u8(v, c_amp), vceqq_u8(v, c_nul)));
            if (vmaxvq_u8(m) != 0) {
                return i + neon_first_nonzero_byte(m);
            }
        }
    }
#endif
    while (i < len && buf[i] != '<' && buf[i] != '>' && buf[i] != '&' && buf[i] != 0) {
        ++i;
    }
    return i;
}

size_t rc_asm_find_text_break(const uint8_t *buf, size_t len) {
    size_t i = 0;
#ifdef __aarch64__
    if (len >= 16) {
        uint8x16_t c_lt = vdupq_n_u8('<');
        uint8x16_t c_amp = vdupq_n_u8('&');
        uint8x16_t c_nul = vdupq_n_u8(0);
        for (; i + 16 <= len; i += 16) {
            uint8x16_t v = vld1q_u8(buf + i);
            uint8x16_t m = vorrq_u8(
                vorrq_u8(vceqq_u8(v, c_lt), vceqq_u8(v, c_amp)),
                vceqq_u8(v, c_nul));
            if (vmaxvq_u8(m) != 0) {
                return i + neon_first_nonzero_byte(m);
            }
        }
    }
#endif
    while (i < len && buf[i] != '<' && buf[i] != '&' && buf[i] != 0) {
        ++i;
    }
    return i;
}

size_t rc_asm_find_json_escape(const uint8_t *buf, size_t len) {
    size_t i = 0;
#ifdef __aarch64__
    if (len >= 16) {
        uint8x16_t c_ctl = vdupq_n_u8(0x1f);
        uint8x16_t c_qt = vdupq_n_u8('"');
        uint8x16_t c_bs = vdupq_n_u8('\\');
        for (; i + 16 <= len; i += 16) {
            uint8x16_t v = vld1q_u8(buf + i);
            uint8x16_t m = vorrq_u8(
                vcleq_u8(v, c_ctl),
                vorrq_u8(vceqq_u8(v, c_qt), vceqq_u8(v, c_bs)));
            if (vmaxvq_u8(m) != 0) {
                return i + neon_first_nonzero_byte(m);
            }
        }
    }
#endif
    while (i < len && buf[i] >= 0x20 && buf[i] != '"' && buf[i] != '\\') {
        ++i;
    }
    return i;
}

size_t rc_asm_find_prose_special(const uint8_t *buf, size_t len) {
    size_t i = 0;
#ifdef __aarch64__
    if (len >= 16) {
        uint8x16_t c_sp = vdupq_n_u8(' ');
        uint8x16_t c_nl = vdupq_n_u8('\n');
        uint8x16_t c_tb = vdupq_n_u8('\t');
        uint8x16_t c_cr = vdupq_n_u8('\r');
        uint8x16_t c_ff = vdupq_n_u8('\f');
        uint8x16_t c_pipe = vdupq_n_u8('|');
        for (; i + 16 <= len; i += 16) {
            uint8x16_t v = vld1q_u8(buf + i);
            uint8x16_t m1 = vorrq_u8(vceqq_u8(v, c_sp), vceqq_u8(v, c_nl));
            uint8x16_t m2 = vorrq_u8(vceqq_u8(v, c_tb), vceqq_u8(v, c_cr));
            uint8x16_t m3 = vorrq_u8(vceqq_u8(v, c_ff), vceqq_u8(v, c_pipe));
            uint8x16_t m = vorrq_u8(vorrq_u8(m1, m2), m3);
            if (vmaxvq_u8(m) != 0) {
                return i + neon_first_nonzero_byte(m);
            }
        }
    }
#endif
    while (i < len) {
        uint8_t c = buf[i];
        if (c == ' ' || c == '\n' || c == '\t' || c == '\r' || c == '\f' || c == '|') {
            break;
        }
        ++i;
    }
    return i;
}

void rc_asm_ascii_lower(const uint8_t *src, size_t len, uint8_t *dst) {
    size_t i = 0;
#ifdef __aarch64__
    if (len >= 16) {
        uint8x16_t lo = vdupq_n_u8('A');
        uint8x16_t hi = vdupq_n_u8('Z');
        uint8x16_t bit = vdupq_n_u8(0x20);
        for (; i + 16 <= len; i += 16) {
            uint8x16_t v = vld1q_u8(src + i);
            uint8x16_t mask = vandq_u8(vcgeq_u8(v, lo), vcleq_u8(v, hi));
            vst1q_u8(dst + i, vorrq_u8(v, vandq_u8(mask, bit)));
        }
    }
#endif
    for (; i < len; ++i) {
        uint8_t c = src[i];
        dst[i] = (c >= 'A' && c <= 'Z') ? (uint8_t)(c | 0x20) : c;
    }
}

uint32_t rc_asm_popcnt_xor64(uint64_t a, uint64_t b) {
    return (uint32_t)__builtin_popcountll(a ^ b);
}

float rc_asm_dot_f32(const float *a, const float *b, size_t n) {
    size_t i = 0;
    float sum = 0.0f;
#ifdef __aarch64__
    float32x4_t acc0 = vdupq_n_f32(0.0f);
    float32x4_t acc1 = vdupq_n_f32(0.0f);
    float32x4_t acc2 = vdupq_n_f32(0.0f);
    float32x4_t acc3 = vdupq_n_f32(0.0f);
    for (; i + 16 <= n; i += 16) {
        acc0 = vfmaq_f32(acc0, vld1q_f32(a + i), vld1q_f32(b + i));
        acc1 = vfmaq_f32(acc1, vld1q_f32(a + i + 4), vld1q_f32(b + i + 4));
        acc2 = vfmaq_f32(acc2, vld1q_f32(a + i + 8), vld1q_f32(b + i + 8));
        acc3 = vfmaq_f32(acc3, vld1q_f32(a + i + 12), vld1q_f32(b + i + 12));
    }
    for (; i + 4 <= n; i += 4) {
        acc0 = vfmaq_f32(acc0, vld1q_f32(a + i), vld1q_f32(b + i));
    }
    acc0 = vaddq_f32(vaddq_f32(acc0, acc1), vaddq_f32(acc2, acc3));
    sum = vaddvq_f32(acc0);
#endif
    for (; i < n; ++i) {
        sum += a[i] * b[i];
    }
    return sum;
}

float rc_asm_norm2_f32(const float *a, size_t n) {
    size_t i = 0;
    float sum = 0.0f;
#ifdef __aarch64__
    float32x4_t acc0 = vdupq_n_f32(0.0f);
    float32x4_t acc1 = vdupq_n_f32(0.0f);
    float32x4_t acc2 = vdupq_n_f32(0.0f);
    float32x4_t acc3 = vdupq_n_f32(0.0f);
    for (; i + 16 <= n; i += 16) {
        float32x4_t v0 = vld1q_f32(a + i);
        float32x4_t v1 = vld1q_f32(a + i + 4);
        float32x4_t v2 = vld1q_f32(a + i + 8);
        float32x4_t v3 = vld1q_f32(a + i + 12);
        acc0 = vfmaq_f32(acc0, v0, v0);
        acc1 = vfmaq_f32(acc1, v1, v1);
        acc2 = vfmaq_f32(acc2, v2, v2);
        acc3 = vfmaq_f32(acc3, v3, v3);
    }
    for (; i + 4 <= n; i += 4) {
        float32x4_t v0 = vld1q_f32(a + i);
        acc0 = vfmaq_f32(acc0, v0, v0);
    }
    acc0 = vaddq_f32(vaddq_f32(acc0, acc1), vaddq_f32(acc2, acc3));
    sum = vaddvq_f32(acc0);
#endif
    for (; i < n; ++i) {
        sum += a[i] * a[i];
    }
    return sum;
}

static inline uint64_t xxh_read_le64(const uint8_t *p) {
    uint64_t v;
    memcpy(&v, p, sizeof(v));
    return v;
}

static inline uint32_t xxh_read_le32(const uint8_t *p) {
    uint32_t v;
    memcpy(&v, p, sizeof(v));
    return v;
}

static inline uint64_t xxh_rotl64(uint64_t x, int r) {
    return (x << r) | (x >> (64 - r));
}

static const uint64_t XXH_P1 = 0x9E3779B185EBCA87ULL;
static const uint64_t XXH_P2 = 0xC2B2AE3D27D4EB4FULL;
static const uint64_t XXH_P3 = 0x165667B19E3779F9ULL;
static const uint64_t XXH_P4 = 0x85EBCA77C2B2AE63ULL;
static const uint64_t XXH_P5 = 0x27D4EB2F165667C5ULL;

static inline uint64_t xxh_round(uint64_t acc, uint64_t input) {
    acc += input * XXH_P2;
    acc = xxh_rotl64(acc, 31);
    acc *= XXH_P1;
    return acc;
}

static inline uint64_t xxh_merge(uint64_t acc, uint64_t val) {
    acc ^= xxh_round(0, val);
    return acc * XXH_P1 + XXH_P4;
}

uint64_t rc_asm_xxh64(const uint8_t *buf, size_t len, uint64_t seed) {
    size_t i = 0;
    uint64_t h;
    if (len >= 32) {
        uint64_t v1 = seed + XXH_P1 + XXH_P2;
        uint64_t v2 = seed + XXH_P2;
        uint64_t v3 = seed;
        uint64_t v4 = seed - XXH_P1;
        while (i + 32 <= len) {
            v1 = xxh_round(v1, xxh_read_le64(buf + i));
            v2 = xxh_round(v2, xxh_read_le64(buf + i + 8));
            v3 = xxh_round(v3, xxh_read_le64(buf + i + 16));
            v4 = xxh_round(v4, xxh_read_le64(buf + i + 24));
            i += 32;
        }
        h = xxh_rotl64(v1, 1) + xxh_rotl64(v2, 7) + xxh_rotl64(v3, 12) + xxh_rotl64(v4, 18);
        h = xxh_merge(h, v1);
        h = xxh_merge(h, v2);
        h = xxh_merge(h, v3);
        h = xxh_merge(h, v4);
    } else {
        h = seed + XXH_P5;
    }
    h += (uint64_t)len;
    while (i + 8 <= len) {
        h ^= xxh_round(0, xxh_read_le64(buf + i));
        h = xxh_rotl64(h, 27) * XXH_P1 + XXH_P4;
        i += 8;
    }
    if (i + 4 <= len) {
        h ^= (uint64_t)xxh_read_le32(buf + i) * XXH_P1;
        h = xxh_rotl64(h, 23) * XXH_P2 + XXH_P3;
        i += 4;
    }
    while (i < len) {
        h ^= (uint64_t)buf[i] * XXH_P5;
        h = xxh_rotl64(h, 11) * XXH_P1;
        i++;
    }
    h ^= h >> 33;
    h *= XXH_P2;
    h ^= h >> 29;
    h *= XXH_P3;
    h ^= h >> 32;
    return h;
}

void rc_asm_simhash_acc64(int32_t acc[64], uint64_t h) {
#ifdef __aarch64__
    static const uint32_t k_masks[4] = {1u, 2u, 4u, 8u};
    uint32x4_t mask4 = vld1q_u32(k_masks);
    int32x4_t one = vdupq_n_s32(1);
    int32x4_t neg_one = vdupq_n_s32(-1);
    uint32_t lo = (uint32_t)h;
    uint32_t hi = (uint32_t)(h >> 32);
    for (int k = 0; k < 8; ++k, lo >>= 4, hi >>= 4) {
        int32x4_t d_lo = vbslq_s32(vtstq_u32(vdupq_n_u32(lo), mask4), one, neg_one);
        int32x4_t d_hi = vbslq_s32(vtstq_u32(vdupq_n_u32(hi), mask4), one, neg_one);
        int32x4_t a_lo = vld1q_s32(acc + k * 4);
        int32x4_t a_hi = vld1q_s32(acc + 32 + k * 4);
        vst1q_s32(acc + k * 4, vaddq_s32(a_lo, d_lo));
        vst1q_s32(acc + 32 + k * 4, vaddq_s32(a_hi, d_hi));
    }
#else
    for (int b = 0; b < 64; ++b) {
        acc[b] += ((h >> b) & 1ULL) ? 1 : -1;
    }
#endif
}

uint32_t rc_asm_scan_marks(const uint8_t *buf, size_t len) {
    uint32_t flags = 0;
    for (size_t i = 0; i < len; i++) {
        uint8_t b = buf[i];
        flags |= (b >= 128) | ((b == 0) << 1) | ((b == 13) << 2) |
                 ((b == '$' && i + 1 < len && buf[i + 1] == 'R') << 3) | ((b == 27) << 4);
    }
    return flags;
}

uint64_t rc_asm_weigh_utf8(const uint8_t *buf, size_t len, size_t *out_chars) {
    uint64_t weight = 0;
    size_t chars = 0;
    for (size_t i = 0; i < len; i++) {
        uint8_t b = buf[i];
        chars += (b > 32 && b < 128) || b >= 192;
        weight += (b > 32) + (b >= 192) + (b >= 227);
        if (b == 227 && len - i >= 3 && buf[i + 1] == 128 && buf[i + 2] == 128) weight -= 2;
    }
    *out_chars = chars;
    return weight;
}

size_t rc_asm_word_count(const uint8_t *buf, size_t len) {
    size_t words = 0, wide = 0;
    int prev = 0;
    for (size_t i = 0; i < len; i++) {
        uint8_t b = buf[i];
        int letter = b >= 128 || (b >= '0' && b <= '9') || ((b | 32) >= 'a' && (b | 32) <= 'z');
        words += letter && !prev && b < 227;
        wide += b >= 227;
        prev = letter;
    }
    return words + wide / 2;
}
