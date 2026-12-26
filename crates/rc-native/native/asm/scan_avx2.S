/* x86_64 AVX2+FMA+BMI1+POPCNT byte-scanning and vector kernels (System V AMD64 ABI).
 * Every routine touches only caller-saved registers and issues vzeroupper on exit. */

    .text

    .p2align 5
/* size_t rc_asm_find_byte(const uint8_t *buf, size_t len, uint8_t needle) */
    .globl rc_asm_find_byte
    .type rc_asm_find_byte, @function
rc_asm_find_byte:
    xorq    %r8, %r8
    testq   %rsi, %rsi
    jz      .Lfb_done
    cmpq    $32, %rsi
    jb      .Lfb_tail

    movzbl  %dl, %edx
    vmovd   %edx, %xmm0
    vpbroadcastb %xmm0, %ymm0

    cmpq    $64, %rsi
    jb      .Lfb_vec32

.Lfb_loop64:
    vpcmpeqb (%rdi, %r8), %ymm0, %ymm1
    vpmovmskb %ymm1, %eax
    testl   %eax, %eax
    jnz     .Lfb_hit

    vpcmpeqb 32(%rdi, %r8), %ymm0, %ymm2
    vpmovmskb %ymm2, %eax
    testl   %eax, %eax
    jnz     .Lfb_hit32

    addq    $64, %r8
    movq    %rsi, %r9
    subq    %r8, %r9
    cmpq    $64, %r9
    jae     .Lfb_loop64

.Lfb_vec32:
    movq    %rsi, %r9
    subq    %r8, %r9
    cmpq    $32, %r9
    jb      .Lfb_overlap32

    vpcmpeqb (%rdi, %r8), %ymm0, %ymm1
    vpmovmskb %ymm1, %eax
    testl   %eax, %eax
    jnz     .Lfb_hit
    addq    $32, %r8

.Lfb_overlap32:
    cmpq    %rsi, %r8
    jae     .Lfb_done_vzero

    vpcmpeqb -32(%rdi, %rsi), %ymm0, %ymm1
    vpmovmskb %ymm1, %eax
    testl   %eax, %eax
    jnz     .Lfb_hit_overlap

.Lfb_done_vzero:
    movq    %rsi, %rax
    vzeroupper
    ret

.Lfb_hit_overlap:
    tzcntl  %eax, %eax
    leaq    -32(%rsi, %rax), %rax
    vzeroupper
    ret

.Lfb_hit32:
    addq    $32, %r8
.Lfb_hit:
    tzcntl  %eax, %eax
    addq    %r8, %rax
    vzeroupper
    ret

.Lfb_tail:
    cmpb    %dl, (%rdi, %r8)
    je      .Lfb_done
    incq    %r8
    cmpq    %rsi, %r8
    jb      .Lfb_tail

.Lfb_done:
    movq    %r8, %rax
    ret
    .size rc_asm_find_byte, .-rc_asm_find_byte

    .p2align 5
/* size_t rc_asm_find_html_delim(const uint8_t *buf, size_t len)
 * Finds first byte in {'<', '>', '&', '\0'}. */
    .globl rc_asm_find_html_delim
    .type rc_asm_find_html_delim, @function
rc_asm_find_html_delim:
    xorq    %r8, %r8
    testq   %rsi, %rsi
    jz      .Lhd_done
    cmpq    $32, %rsi
    jb      .Lhd_tail

    movl    $0x3c, %eax
    vmovd   %eax, %xmm0
    vpbroadcastb %xmm0, %ymm0
    movl    $0x3e, %eax
    vmovd   %eax, %xmm1
    vpbroadcastb %xmm1, %ymm1
    movl    $0x26, %eax
    vmovd   %eax, %xmm2
    vpbroadcastb %xmm2, %ymm2
    vpxor   %ymm3, %ymm3, %ymm3

    cmpq    $64, %rsi
    jb      .Lhd_vec32

.Lhd_loop64:
    vmovdqu (%rdi, %r8), %ymm4
    vpcmpeqb %ymm0, %ymm4, %ymm5
    vpcmpeqb %ymm1, %ymm4, %ymm6
    vpor    %ymm6, %ymm5, %ymm5
    vpcmpeqb %ymm2, %ymm4, %ymm6
    vpor    %ymm6, %ymm5, %ymm5
    vpcmpeqb %ymm3, %ymm4, %ymm6
    vpor    %ymm6, %ymm5, %ymm5
    vpmovmskb %ymm5, %eax
    testl   %eax, %eax
    jnz     .Lhd_hit

    vmovdqu 32(%rdi, %r8), %ymm4
    vpcmpeqb %ymm0, %ymm4, %ymm5
    vpcmpeqb %ymm1, %ymm4, %ymm6
    vpor    %ymm6, %ymm5, %ymm5
    vpcmpeqb %ymm2, %ymm4, %ymm6
    vpor    %ymm6, %ymm5, %ymm5
    vpcmpeqb %ymm3, %ymm4, %ymm6
    vpor    %ymm6, %ymm5, %ymm5
    vpmovmskb %ymm5, %eax
    testl   %eax, %eax
    jnz     .Lhd_hit32

    addq    $64, %r8
    movq    %rsi, %r9
    subq    %r8, %r9
    cmpq    $64, %r9
    jae     .Lhd_loop64

.Lhd_vec32:
    movq    %rsi, %r9
    subq    %r8, %r9
    cmpq    $32, %r9
    jb      .Lhd_overlap32

    vmovdqu (%rdi, %r8), %ymm4
    vpcmpeqb %ymm0, %ymm4, %ymm5
    vpcmpeqb %ymm1, %ymm4, %ymm6
    vpor    %ymm6, %ymm5, %ymm5
    vpcmpeqb %ymm2, %ymm4, %ymm6
    vpor    %ymm6, %ymm5, %ymm5
    vpcmpeqb %ymm3, %ymm4, %ymm6
    vpor    %ymm6, %ymm5, %ymm5
    vpmovmskb %ymm5, %eax
    testl   %eax, %eax
    jnz     .Lhd_hit
    addq    $32, %r8

.Lhd_overlap32:
    cmpq    %rsi, %r8
    jae     .Lhd_done_vzero

    vmovdqu -32(%rdi, %rsi), %ymm4
    vpcmpeqb %ymm0, %ymm4, %ymm5
    vpcmpeqb %ymm1, %ymm4, %ymm6
    vpor    %ymm6, %ymm5, %ymm5
    vpcmpeqb %ymm2, %ymm4, %ymm6
    vpor    %ymm6, %ymm5, %ymm5
    vpcmpeqb %ymm3, %ymm4, %ymm6
    vpor    %ymm6, %ymm5, %ymm5
    vpmovmskb %ymm5, %eax
    testl   %eax, %eax
    jnz     .Lhd_hit_overlap

.Lhd_done_vzero:
    movq    %rsi, %rax
    vzeroupper
    ret

.Lhd_hit_overlap:
    tzcntl  %eax, %eax
    leaq    -32(%rsi, %rax), %rax
    vzeroupper
    ret

.Lhd_hit32:
    addq    $32, %r8
.Lhd_hit:
    tzcntl  %eax, %eax
    addq    %r8, %rax
    vzeroupper
    ret

.Lhd_tail:
    movzbl  (%rdi, %r8), %eax
    cmpl    $0x3c, %eax
    je      .Lhd_done
    cmpl    $0x3e, %eax
    je      .Lhd_done
    cmpl    $0x26, %eax
    je      .Lhd_done
    testl   %eax, %eax
    jz      .Lhd_done
    incq    %r8
    cmpq    %rsi, %r8
    jb      .Lhd_tail

.Lhd_done:
    movq    %r8, %rax
    ret
    .size rc_asm_find_html_delim, .-rc_asm_find_html_delim

    .p2align 5
/* size_t rc_asm_find_text_break(const uint8_t *buf, size_t len)
 * Finds first byte in {'<', '&', '\0'} for the zero-DOM HTML->Markdown text fast path. */
    .globl rc_asm_find_text_break
    .type rc_asm_find_text_break, @function
rc_asm_find_text_break:
    xorq    %r8, %r8
    testq   %rsi, %rsi
    jz      .Ltb_done
    cmpq    $32, %rsi
    jb      .Ltb_tail

    movl    $0x3c, %eax
    vmovd   %eax, %xmm0
    vpbroadcastb %xmm0, %ymm0
    movl    $0x26, %eax
    vmovd   %eax, %xmm1
    vpbroadcastb %xmm1, %ymm1
    vpxor   %ymm2, %ymm2, %ymm2

    cmpq    $64, %rsi
    jb      .Ltb_vec32

    # Aligned so its speed does not depend on where the linker places the function.
    .p2align 6
.Ltb_loop64:
    vmovdqu (%rdi, %r8), %ymm3
    vmovdqu 32(%rdi, %r8), %ymm6
    vpcmpeqb %ymm0, %ymm3, %ymm4
    vpcmpeqb %ymm1, %ymm3, %ymm5
    vpcmpeqb %ymm2, %ymm3, %ymm3
    vpor    %ymm5, %ymm4, %ymm4
    vpor    %ymm3, %ymm4, %ymm4
    vpcmpeqb %ymm0, %ymm6, %ymm7
    vpcmpeqb %ymm1, %ymm6, %ymm5
    vpcmpeqb %ymm2, %ymm6, %ymm6
    vpor    %ymm5, %ymm7, %ymm7
    vpor    %ymm6, %ymm7, %ymm7
    vpor    %ymm7, %ymm4, %ymm5
    vpmovmskb %ymm5, %eax
    testl   %eax, %eax
    jnz     .Ltb_hit64

    addq    $64, %r8
    movq    %rsi, %r9
    subq    %r8, %r9
    cmpq    $64, %r9
    jae     .Ltb_loop64

.Ltb_vec32:
    movq    %rsi, %r9
    subq    %r8, %r9
    cmpq    $32, %r9
    jb      .Ltb_overlap32

    vmovdqu (%rdi, %r8), %ymm3
    vpcmpeqb %ymm0, %ymm3, %ymm4
    vpcmpeqb %ymm1, %ymm3, %ymm5
    vpor    %ymm5, %ymm4, %ymm4
    vpcmpeqb %ymm2, %ymm3, %ymm5
    vpor    %ymm5, %ymm4, %ymm4
    vpmovmskb %ymm4, %eax
    testl   %eax, %eax
    jnz     .Ltb_hit
    addq    $32, %r8

.Ltb_overlap32:
    cmpq    %rsi, %r8
    jae     .Ltb_done_vzero

    vmovdqu -32(%rdi, %rsi), %ymm3
    vpcmpeqb %ymm0, %ymm3, %ymm4
    vpcmpeqb %ymm1, %ymm3, %ymm5
    vpor    %ymm5, %ymm4, %ymm4
    vpcmpeqb %ymm2, %ymm3, %ymm5
    vpor    %ymm5, %ymm4, %ymm4
    vpmovmskb %ymm4, %eax
    testl   %eax, %eax
    jnz     .Ltb_hit_overlap

.Ltb_done_vzero:
    movq    %rsi, %rax
    vzeroupper
    ret

.Ltb_hit_overlap:
    tzcntl  %eax, %eax
    leaq    -32(%rsi, %rax), %rax
    vzeroupper
    ret

.Ltb_hit64:
    vpmovmskb %ymm4, %eax
    testl   %eax, %eax
    jnz     .Ltb_hit
    vpmovmskb %ymm7, %eax
.Ltb_hit32:
    addq    $32, %r8
.Ltb_hit:
    tzcntl  %eax, %eax
    addq    %r8, %rax
    vzeroupper
    ret

.Ltb_tail:
    movzbl  (%rdi, %r8), %eax
    cmpl    $0x3c, %eax
    je      .Ltb_done
    cmpl    $0x26, %eax
    je      .Ltb_done
    testl   %eax, %eax
    jz      .Ltb_done
    incq    %r8
    cmpq    %rsi, %r8
    jb      .Ltb_tail

.Ltb_done:
    movq    %r8, %rax
    ret
    .size rc_asm_find_text_break, .-rc_asm_find_text_break

    .p2align 5
/* size_t rc_asm_find_prose_special(const uint8_t *buf, size_t len)
 * Finds first byte in {' ', '\n', '\t', '\r', '\f', '|'}. */
    .globl rc_asm_find_prose_special
    .type rc_asm_find_prose_special, @function
rc_asm_find_prose_special:
    xorq    %r8, %r8
    testq   %rsi, %rsi
    jz      .Lps_done
    cmpq    $32, %rsi
    jb      .Lps_tail

    movl    $0x20, %eax
    vmovd   %eax, %xmm0
    vpbroadcastb %xmm0, %ymm0
    movl    $0x0a, %eax
    vmovd   %eax, %xmm1
    vpbroadcastb %xmm1, %ymm1
    movl    $0x09, %eax
    vmovd   %eax, %xmm2
    vpbroadcastb %xmm2, %ymm2
    movl    $0x0d, %eax
    vmovd   %eax, %xmm3
    vpbroadcastb %xmm3, %ymm3
    movl    $0x0c, %eax
    vmovd   %eax, %xmm4
    vpbroadcastb %xmm4, %ymm4
    movl    $0x7c, %eax
    vmovd   %eax, %xmm5
    vpbroadcastb %xmm5, %ymm5

    cmpq    $64, %rsi
    jb      .Lps_vec32

.Lps_loop64:
    vmovdqu (%rdi, %r8), %ymm6
    vpcmpeqb %ymm0, %ymm6, %ymm8
    vpcmpeqb %ymm1, %ymm6, %ymm9
    vpor    %ymm9, %ymm8, %ymm8
    vpcmpeqb %ymm2, %ymm6, %ymm9
    vpor    %ymm9, %ymm8, %ymm8
    vpcmpeqb %ymm3, %ymm6, %ymm9
    vpor    %ymm9, %ymm8, %ymm8
    vpcmpeqb %ymm4, %ymm6, %ymm9
    vpor    %ymm9, %ymm8, %ymm8
    vpcmpeqb %ymm5, %ymm6, %ymm9
    vpor    %ymm9, %ymm8, %ymm8
    vpmovmskb %ymm8, %eax
    testl   %eax, %eax
    jnz     .Lps_hit

    vmovdqu 32(%rdi, %r8), %ymm7
    vpcmpeqb %ymm0, %ymm7, %ymm8
    vpcmpeqb %ymm1, %ymm7, %ymm9
    vpor    %ymm9, %ymm8, %ymm8
    vpcmpeqb %ymm2, %ymm7, %ymm9
    vpor    %ymm9, %ymm8, %ymm8
    vpcmpeqb %ymm3, %ymm7, %ymm9
    vpor    %ymm9, %ymm8, %ymm8
    vpcmpeqb %ymm4, %ymm7, %ymm9
    vpor    %ymm9, %ymm8, %ymm8
    vpcmpeqb %ymm5, %ymm7, %ymm9
    vpor    %ymm9, %ymm8, %ymm8
    vpmovmskb %ymm8, %eax
    testl   %eax, %eax
    jnz     .Lps_hit32

    addq    $64, %r8
    movq    %rsi, %r9
    subq    %r8, %r9
    cmpq    $64, %r9
    jae     .Lps_loop64

.Lps_vec32:
    movq    %rsi, %r9
    subq    %r8, %r9
    cmpq    $32, %r9
    jb      .Lps_overlap32

    vmovdqu (%rdi, %r8), %ymm6
    vpcmpeqb %ymm0, %ymm6, %ymm8
    vpcmpeqb %ymm1, %ymm6, %ymm9
    vpor    %ymm9, %ymm8, %ymm8
    vpcmpeqb %ymm2, %ymm6, %ymm9
    vpor    %ymm9, %ymm8, %ymm8
    vpcmpeqb %ymm3, %ymm6, %ymm9
    vpor    %ymm9, %ymm8, %ymm8
    vpcmpeqb %ymm4, %ymm6, %ymm9
    vpor    %ymm9, %ymm8, %ymm8
    vpcmpeqb %ymm5, %ymm6, %ymm9
    vpor    %ymm9, %ymm8, %ymm8
    vpmovmskb %ymm8, %eax
    testl   %eax, %eax
    jnz     .Lps_hit
    addq    $32, %r8

.Lps_overlap32:
    cmpq    %rsi, %r8
    jae     .Lps_done_vzero

    vmovdqu -32(%rdi, %rsi), %ymm6
    vpcmpeqb %ymm0, %ymm6, %ymm8
    vpcmpeqb %ymm1, %ymm6, %ymm9
    vpor    %ymm9, %ymm8, %ymm8
    vpcmpeqb %ymm2, %ymm6, %ymm9
    vpor    %ymm9, %ymm8, %ymm8
    vpcmpeqb %ymm3, %ymm6, %ymm9
    vpor    %ymm9, %ymm8, %ymm8
    vpcmpeqb %ymm4, %ymm6, %ymm9
    vpor    %ymm9, %ymm8, %ymm8
    vpcmpeqb %ymm5, %ymm6, %ymm9
    vpor    %ymm9, %ymm8, %ymm8
    vpmovmskb %ymm8, %eax
    testl   %eax, %eax
    jnz     .Lps_hit_overlap

.Lps_done_vzero:
    movq    %rsi, %rax
    vzeroupper
    ret

.Lps_hit_overlap:
    tzcntl  %eax, %eax
    leaq    -32(%rsi, %rax), %rax
    vzeroupper
    ret

.Lps_hit32:
    addq    $32, %r8
.Lps_hit:
    tzcntl  %eax, %eax
    addq    %r8, %rax
    vzeroupper
    ret

.Lps_tail:
    movzbl  (%rdi, %r8), %eax
    cmpl    $0x20, %eax
    je      .Lps_done
    cmpl    $0x0a, %eax
    je      .Lps_done
    cmpl    $0x09, %eax
    je      .Lps_done
    cmpl    $0x0d, %eax
    je      .Lps_done
    cmpl    $0x0c, %eax
    je      .Lps_done
    cmpl    $0x7c, %eax
    je      .Lps_done
    incq    %r8
    cmpq    %rsi, %r8
    jb      .Lps_tail

.Lps_done:
    movq    %r8, %rax
    ret
    .size rc_asm_find_prose_special, .-rc_asm_find_prose_special

    .p2align 5
/* void rc_asm_ascii_lower(const uint8_t *src, size_t len, uint8_t *dst) */
    .globl rc_asm_ascii_lower
    .type rc_asm_ascii_lower, @function
rc_asm_ascii_lower:
    testq   %rsi, %rsi
    jz      .Lal_done
    cmpq    $32, %rsi
    jb      .Lal_tail

    movl    $0x40, %eax
    vmovd   %eax, %xmm0
    vpbroadcastb %xmm0, %ymm0
    movl    $0x5b, %eax
    vmovd   %eax, %xmm1
    vpbroadcastb %xmm1, %ymm1
    movl    $0x20, %eax
    vmovd   %eax, %xmm2
    vpbroadcastb %xmm2, %ymm2
    xorq    %r8, %r8

    cmpq    $64, %rsi
    jb      .Lal_vec32

.Lal_loop64:
    vmovdqu (%rdi, %r8), %ymm3
    vpcmpgtb %ymm0, %ymm3, %ymm4
    vpcmpgtb %ymm3, %ymm1, %ymm5
    vpand   %ymm5, %ymm4, %ymm4
    vpand   %ymm2, %ymm4, %ymm4
    vpor    %ymm4, %ymm3, %ymm3
    vmovdqu %ymm3, (%rdx, %r8)

    vmovdqu 32(%rdi, %r8), %ymm6
    vpcmpgtb %ymm0, %ymm6, %ymm4
    vpcmpgtb %ymm6, %ymm1, %ymm5
    vpand   %ymm5, %ymm4, %ymm4
    vpand   %ymm2, %ymm4, %ymm4
    vpor    %ymm4, %ymm6, %ymm6
    vmovdqu %ymm6, 32(%rdx, %r8)

    addq    $64, %r8
    movq    %rsi, %r9
    subq    %r8, %r9
    cmpq    $64, %r9
    jae     .Lal_loop64

.Lal_vec32:
    movq    %rsi, %r9
    subq    %r8, %r9
    cmpq    $32, %r9
    jb      .Lal_overlap32

    vmovdqu (%rdi, %r8), %ymm3
    vpcmpgtb %ymm0, %ymm3, %ymm4
    vpcmpgtb %ymm3, %ymm1, %ymm5
    vpand   %ymm5, %ymm4, %ymm4
    vpand   %ymm2, %ymm4, %ymm4
    vpor    %ymm4, %ymm3, %ymm3
    vmovdqu %ymm3, (%rdx, %r8)
    addq    $32, %r8

.Lal_overlap32:
    cmpq    %rsi, %r8
    jae     .Lal_done_vzero

    vmovdqu -32(%rdi, %rsi), %ymm3
    vpcmpgtb %ymm0, %ymm3, %ymm4
    vpcmpgtb %ymm3, %ymm1, %ymm5
    vpand   %ymm5, %ymm4, %ymm4
    vpand   %ymm2, %ymm4, %ymm4
    vpor    %ymm4, %ymm3, %ymm3
    vmovdqu %ymm3, -32(%rdx, %rsi)

.Lal_done_vzero:
    vzeroupper
    ret

.Lal_tail:
    movzbl  (%rdi), %eax
    leal    -65(%rax), %ecx
    cmpl    $26, %ecx
    jae     .Lal_store
    orl     $0x20, %eax
.Lal_store:
    movb    %al, (%rdx)
    incq    %rdi
    incq    %rdx
    decq    %rsi
    jnz     .Lal_tail

.Lal_done:
    ret
    .size rc_asm_ascii_lower, .-rc_asm_ascii_lower

    .p2align 4
/* uint32_t rc_asm_popcnt_xor64(uint64_t a, uint64_t b) */
    .globl rc_asm_popcnt_xor64
    .type rc_asm_popcnt_xor64, @function
rc_asm_popcnt_xor64:
    xorq    %rsi, %rdi
    popcntq %rdi, %rax
    ret
    .size rc_asm_popcnt_xor64, .-rc_asm_popcnt_xor64

    .p2align 5
/* float rc_asm_dot_f32(const float *a, const float *b, size_t n) */
    .globl rc_asm_dot_f32
    .type rc_asm_dot_f32, @function
rc_asm_dot_f32:
    vxorps  %ymm0, %ymm0, %ymm0
    vxorps  %ymm1, %ymm1, %ymm1
    vxorps  %ymm2, %ymm2, %ymm2
    vxorps  %ymm3, %ymm3, %ymm3

    cmpq    $32, %rdx
    jb      .Ldot_vec8

.Ldot_loop32:
    vmovups     (%rdi), %ymm4
    vfmadd231ps (%rsi), %ymm4, %ymm0
    vmovups     32(%rdi), %ymm5
    vfmadd231ps 32(%rsi), %ymm5, %ymm1
    vmovups     64(%rdi), %ymm6
    vfmadd231ps 64(%rsi), %ymm6, %ymm2
    vmovups     96(%rdi), %ymm7
    vfmadd231ps 96(%rsi), %ymm7, %ymm3

    addq    $128, %rdi
    addq    $128, %rsi
    subq    $32, %rdx
    cmpq    $32, %rdx
    jae     .Ldot_loop32

.Ldot_vec8:
    cmpq    $8, %rdx
    jb      .Ldot_combine

.Ldot_loop8:
    vmovups     (%rdi), %ymm4
    vfmadd231ps (%rsi), %ymm4, %ymm0
    addq    $32, %rdi
    addq    $32, %rsi
    subq    $8, %rdx
    cmpq    $8, %rdx
    jae     .Ldot_loop8

.Ldot_combine:
    vaddps  %ymm1, %ymm0, %ymm0
    vaddps  %ymm3, %ymm2, %ymm2
    vaddps  %ymm2, %ymm0, %ymm0

    vextractf128 $1, %ymm0, %xmm1
    vaddps  %xmm1, %xmm0, %xmm0
    vmovhlps %xmm0, %xmm0, %xmm1
    vaddps  %xmm1, %xmm0, %xmm0
    vshufps $1, %xmm0, %xmm0, %xmm1
    vaddss  %xmm1, %xmm0, %xmm0
    vzeroupper

    testq   %rdx, %rdx
    jz      .Ldot_done

.Ldot_tail:
    vmovss  (%rdi), %xmm1
    vmulss  (%rsi), %xmm1, %xmm1
    vaddss  %xmm1, %xmm0, %xmm0
    addq    $4, %rdi
    addq    $4, %rsi
    decq    %rdx
    jnz     .Ldot_tail

.Ldot_done:
    ret
    .size rc_asm_dot_f32, .-rc_asm_dot_f32

    .p2align 5
/* float rc_asm_norm2_f32(const float *a, size_t n) */
    .globl rc_asm_norm2_f32
    .type rc_asm_norm2_f32, @function
rc_asm_norm2_f32:
    vxorps  %ymm0, %ymm0, %ymm0
    vxorps  %ymm1, %ymm1, %ymm1
    vxorps  %ymm2, %ymm2, %ymm2
    vxorps  %ymm3, %ymm3, %ymm3

    cmpq    $32, %rsi
    jb      .Lnorm_vec8

.Lnorm_loop32:
    vmovups     (%rdi), %ymm4
    vfmadd231ps %ymm4, %ymm4, %ymm0
    vmovups     32(%rdi), %ymm5
    vfmadd231ps %ymm5, %ymm5, %ymm1
    vmovups     64(%rdi), %ymm6
    vfmadd231ps %ymm6, %ymm6, %ymm2
    vmovups     96(%rdi), %ymm7
    vfmadd231ps %ymm7, %ymm7, %ymm3

    addq    $128, %rdi
    subq    $32, %rsi
    cmpq    $32, %rsi
    jae     .Lnorm_loop32

.Lnorm_vec8:
    cmpq    $8, %rsi
    jb      .Lnorm_combine

.Lnorm_loop8:
    vmovups     (%rdi), %ymm4
    vfmadd231ps %ymm4, %ymm4, %ymm0
    addq    $32, %rdi
    subq    $8, %rsi
    cmpq    $8, %rsi
    jae     .Lnorm_loop8

.Lnorm_combine:
    vaddps  %ymm1, %ymm0, %ymm0
    vaddps  %ymm3, %ymm2, %ymm2
    vaddps  %ymm2, %ymm0, %ymm0

    vextractf128 $1, %ymm0, %xmm1
    vaddps  %xmm1, %xmm0, %xmm0
    vmovhlps %xmm0, %xmm0, %xmm1
    vaddps  %xmm1, %xmm0, %xmm0
    vshufps $1, %xmm0, %xmm0, %xmm1
    vaddss  %xmm1, %xmm0, %xmm0
    vzeroupper

    testq   %rsi, %rsi
    jz      .Lnorm_done

.Lnorm_tail:
    vmovss  (%rdi), %xmm1
    vmulss  %xmm1, %xmm1, %xmm1
    vaddss  %xmm1, %xmm0, %xmm0
    addq    $4, %rdi
    decq    %rsi
    jnz     .Lnorm_tail

.Lnorm_done:
    ret
    .size rc_asm_norm2_f32, .-rc_asm_norm2_f32

    .p2align 5
/* uint64_t rc_asm_xxh64(const uint8_t *buf, size_t len, uint64_t seed) */
    .globl rc_asm_xxh64
    .type rc_asm_xxh64, @function
rc_asm_xxh64:
    cmpq    $32, %rsi
    jb      .Lxxh_short

    pushq   %rbx
    pushq   %r12
    pushq   %r13
    pushq   %r14

    movq    %rsi, %r14
    movabsq $0x9E3779B185EBCA87, %r12   /* P1 */
    movabsq $0xC2B2AE3D27D4EB4F, %r13   /* P2 */

    leaq    (%rdx, %r12), %r8
    addq    %r13, %r8                   /* v1 = seed + P1 + P2 */
    leaq    (%rdx, %r13), %r9           /* v2 = seed + P2 */
    movq    %rdx, %r10                  /* v3 = seed */
    movq    %rdx, %r11
    subq    %r12, %r11                  /* v4 = seed - P1 */

    cmpq    $64, %rsi
    jb      .Lxxh_stripe32

    .p2align 5
.Lxxh_loop64:
    movq    (%rdi), %rax
    imulq   %r13, %rax
    addq    %r8, %rax
    rorxq   $33, %rax, %r8
    imulq   %r12, %r8

    movq    8(%rdi), %rcx
    imulq   %r13, %rcx
    addq    %r9, %rcx
    rorxq   $33, %rcx, %r9
    imulq   %r12, %r9

    movq    16(%rdi), %rdx
    imulq   %r13, %rdx
    addq    %r10, %rdx
    rorxq   $33, %rdx, %r10
    imulq   %r12, %r10

    movq    24(%rdi), %rbx
    imulq   %r13, %rbx
    addq    %r11, %rbx
    rorxq   $33, %rbx, %r11
    imulq   %r12, %r11

    movq    32(%rdi), %rax
    imulq   %r13, %rax
    addq    %r8, %rax
    rorxq   $33, %rax, %r8
    imulq   %r12, %r8

    movq    40(%rdi), %rcx
    imulq   %r13, %rcx
    addq    %r9, %rcx
    rorxq   $33, %rcx, %r9
    imulq   %r12, %r9

    movq    48(%rdi), %rdx
    imulq   %r13, %rdx
    addq    %r10, %rdx
    rorxq   $33, %rdx, %r10
    imulq   %r12, %r10

    movq    56(%rdi), %rbx
    imulq   %r13, %rbx
    addq    %r11, %rbx
    rorxq   $33, %rbx, %r11
    imulq   %r12, %r11

    addq    $64, %rdi
    subq    $64, %rsi
    cmpq    $64, %rsi
    jae     .Lxxh_loop64

.Lxxh_stripe32:
    cmpq    $32, %rsi
    jb      .Lxxh_combine

    movq    (%rdi), %rax
    movq    8(%rdi), %rcx
    movq    16(%rdi), %rdx
    movq    24(%rdi), %rbx
    imulq   %r13, %rax
    imulq   %r13, %rcx
    imulq   %r13, %rdx
    imulq   %r13, %rbx
    addq    %rax, %r8
    addq    %rcx, %r9
    addq    %rdx, %r10
    addq    %rbx, %r11
    rolq    $31, %r8
    rolq    $31, %r9
    rolq    $31, %r10
    rolq    $31, %r11
    imulq   %r12, %r8
    imulq   %r12, %r9
    imulq   %r12, %r10
    imulq   %r12, %r11

    addq    $32, %rdi
    subq    $32, %rsi

.Lxxh_combine:
    movq    %r8, %rax
    rolq    $1, %rax
    movq    %r9, %rcx
    rolq    $7, %rcx
    addq    %rcx, %rax
    movq    %r10, %rcx
    rolq    $12, %rcx
    addq    %rcx, %rax
    movq    %r11, %rcx
    rolq    $18, %rcx
    addq    %rcx, %rax

    movabsq $0x85EBCA77C2B2AE63, %rdx   /* P4 */

    imulq   %r13, %r8
    rolq    $31, %r8
    imulq   %r12, %r8
    xorq    %r8, %rax
    imulq   %r12, %rax
    addq    %rdx, %rax

    imulq   %r13, %r9
    rolq    $31, %r9
    imulq   %r12, %r9
    xorq    %r9, %rax
    imulq   %r12, %rax
    addq    %rdx, %rax

    imulq   %r13, %r10
    rolq    $31, %r10
    imulq   %r12, %r10
    xorq    %r10, %rax
    imulq   %r12, %rax
    addq    %rdx, %rax

    imulq   %r13, %r11
    rolq    $31, %r11
    imulq   %r12, %r11
    xorq    %r11, %rax
    imulq   %r12, %rax
    addq    %rdx, %rax

    addq    %r14, %rax

    popq    %r14
    popq    %r13
    popq    %r12
    popq    %rbx
    jmp     .Lxxh_tail8

    .p2align 4
.Lxxh_short:
    movabsq $0x27D4EB2F165667C5, %r8    /* P5 */
    leaq    (%rdx, %r8), %rax
    addq    %rsi, %rax

.Lxxh_tail8:
    movabsq $0x9E3779B185EBCA87, %r8    /* P1 */
    movabsq $0xC2B2AE3D27D4EB4F, %r9    /* P2 */
    cmpq    $8, %rsi
    jb      .Lxxh_tail4
    movabsq $0x85EBCA77C2B2AE63, %r10   /* P4 */

.Lxxh_loop8:
    movq    (%rdi), %rcx
    imulq   %r9, %rcx
    rolq    $31, %rcx
    imulq   %r8, %rcx
    xorq    %rcx, %rax
    rolq    $27, %rax
    imulq   %r8, %rax
    addq    %r10, %rax
    addq    $8, %rdi
    subq    $8, %rsi
    cmpq    $8, %rsi
    jae     .Lxxh_loop8

.Lxxh_tail4:
    cmpq    $4, %rsi
    jb      .Lxxh_tail1
    movl    (%rdi), %ecx
    imulq   %r8, %rcx
    xorq    %rcx, %rax
    rolq    $23, %rax
    imulq   %r9, %rax
    movabsq $0x165667B19E3779F9, %r10   /* P3 */
    addq    %r10, %rax
    addq    $4, %rdi
    subq    $4, %rsi

.Lxxh_tail1:
    testq   %rsi, %rsi
    jz      .Lxxh_avalanche
    movabsq $0x27D4EB2F165667C5, %r10   /* P5 */

.Lxxh_loop1:
    movzbq  (%rdi), %rcx
    imulq   %r10, %rcx
    xorq    %rcx, %rax
    rolq    $11, %rax
    imulq   %r8, %rax
    incq    %rdi
    decq    %rsi
    jnz     .Lxxh_loop1

.Lxxh_avalanche:
    movq    %rax, %rcx
    shrq    $33, %rcx
    xorq    %rcx, %rax
    imulq   %r9, %rax
    movq    %rax, %rcx
    shrq    $29, %rcx
    xorq    %rcx, %rax
    movabsq $0x165667B19E3779F9, %r10   /* P3 */
    imulq   %r10, %rax
    movq    %rax, %rcx
    shrq    $32, %rcx
    xorq    %rcx, %rax
    ret
    .size rc_asm_xxh64, .-rc_asm_xxh64

    .p2align 5
/* void rc_asm_simhash_acc64(int32_t acc[64], uint64_t h) */
    .globl rc_asm_simhash_acc64
    .type rc_asm_simhash_acc64, @function
rc_asm_simhash_acc64:
    vmovdqa .Lsimhash_masks(%rip), %ymm10
    vpslld  $8, %ymm10, %ymm11
    vpslld  $16, %ymm10, %ymm12
    vpslld  $24, %ymm10, %ymm13
    vpxor   %ymm14, %ymm14, %ymm14
    vpcmpeqd %ymm15, %ymm15, %ymm15
    vpsrld  $31, %ymm15, %ymm15

    vmovd   %esi, %xmm8
    vpbroadcastd %xmm8, %ymm8
    shrq    $32, %rsi
    vmovd   %esi, %xmm9
    vpbroadcastd %xmm9, %ymm9

    vpand   %ymm10, %ymm8, %ymm0
    vpand   %ymm11, %ymm8, %ymm1
    vpand   %ymm12, %ymm8, %ymm2
    vpand   %ymm13, %ymm8, %ymm3
    vpand   %ymm10, %ymm9, %ymm4
    vpand   %ymm11, %ymm9, %ymm5
    vpand   %ymm12, %ymm9, %ymm6
    vpand   %ymm13, %ymm9, %ymm7

    vpcmpeqd %ymm14, %ymm0, %ymm0
    vpcmpeqd %ymm14, %ymm1, %ymm1
    vpcmpeqd %ymm14, %ymm2, %ymm2
    vpcmpeqd %ymm14, %ymm3, %ymm3
    vpcmpeqd %ymm14, %ymm4, %ymm4
    vpcmpeqd %ymm14, %ymm5, %ymm5
    vpcmpeqd %ymm14, %ymm6, %ymm6
    vpcmpeqd %ymm14, %ymm7, %ymm7

    vpaddd  %ymm0, %ymm0, %ymm0
    vpaddd  %ymm1, %ymm1, %ymm1
    vpaddd  %ymm2, %ymm2, %ymm2
    vpaddd  %ymm3, %ymm3, %ymm3
    vpaddd  %ymm4, %ymm4, %ymm4
    vpaddd  %ymm5, %ymm5, %ymm5
    vpaddd  %ymm6, %ymm6, %ymm6
    vpaddd  %ymm7, %ymm7, %ymm7

    vpaddd  %ymm15, %ymm0, %ymm0
    vpaddd  %ymm15, %ymm1, %ymm1
    vpaddd  %ymm15, %ymm2, %ymm2
    vpaddd  %ymm15, %ymm3, %ymm3
    vpaddd  %ymm15, %ymm4, %ymm4
    vpaddd  %ymm15, %ymm5, %ymm5
    vpaddd  %ymm15, %ymm6, %ymm6
    vpaddd  %ymm15, %ymm7, %ymm7

    vpaddd  (%rdi), %ymm0, %ymm0
    vpaddd  32(%rdi), %ymm1, %ymm1
    vpaddd  64(%rdi), %ymm2, %ymm2
    vpaddd  96(%rdi), %ymm3, %ymm3
    vpaddd  128(%rdi), %ymm4, %ymm4
    vpaddd  160(%rdi), %ymm5, %ymm5
    vpaddd  192(%rdi), %ymm6, %ymm6
    vpaddd  224(%rdi), %ymm7, %ymm7

    vmovdqu %ymm0, (%rdi)
    vmovdqu %ymm1, 32(%rdi)
    vmovdqu %ymm2, 64(%rdi)
    vmovdqu %ymm3, 96(%rdi)
    vmovdqu %ymm4, 128(%rdi)
    vmovdqu %ymm5, 160(%rdi)
    vmovdqu %ymm6, 192(%rdi)
    vmovdqu %ymm7, 224(%rdi)

    vzeroupper
    ret
    .size rc_asm_simhash_acc64, .-rc_asm_simhash_acc64

    .section .rodata
    .p2align 5
.Lsimhash_masks:
    .long 1, 2, 4, 8, 16, 32, 64, 128

    .section .note.GNU-stack,"",@progbits
