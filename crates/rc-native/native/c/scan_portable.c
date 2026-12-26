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
