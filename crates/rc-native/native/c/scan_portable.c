/* Portable counterparts of scan_avx2.S for targets without the x86_64 kernels. */
#include "md_engine.h"

#include <string.h>

size_t rc_asm_find_byte(const uint8_t *buf, size_t len, uint8_t needle) {
    const uint8_t *hit = len ? memchr(buf, needle, len) : NULL;
    return hit ? (size_t)(hit - buf) : len;
}

size_t rc_asm_find_html_delim(const uint8_t *buf, size_t len) {
    size_t i = 0;
    while (i < len && buf[i] != '<' && buf[i] != '>' && buf[i] != '&' && buf[i] != 0) {
        ++i;
    }
    return i;
}

size_t rc_asm_find_text_break(const uint8_t *buf, size_t len) {
    size_t i = 0;
    while (i < len && buf[i] != '<' && buf[i] != '&' && buf[i] != 0) {
        ++i;
    }
    return i;
}

void rc_asm_ascii_lower(const uint8_t *src, size_t len, uint8_t *dst) {
    for (size_t i = 0; i < len; ++i) {
        uint8_t c = src[i];
        dst[i] = (c >= 'A' && c <= 'Z') ? (uint8_t)(c | 0x20) : c;
    }
}

uint32_t rc_asm_popcnt_xor64(uint64_t a, uint64_t b) {
    return (uint32_t)__builtin_popcountll(a ^ b);
}

float rc_asm_dot_f32(const float *a, const float *b, size_t n) {
    float sum = 0.0f;
    for (size_t i = 0; i < n; ++i) {
        sum += a[i] * b[i];
    }
    return sum;
}

float rc_asm_norm2_f32(const float *a, size_t n) {
    return rc_asm_dot_f32(a, a, n);
}
