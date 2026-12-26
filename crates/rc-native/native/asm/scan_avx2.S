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
    jb      .Lfb_tail_prep

    vpcmpeqb (%rdi, %r8), %ymm0, %ymm1
    vpmovmskb %ymm1, %eax
    testl   %eax, %eax
    jnz     .Lfb_hit
    addq    $32, %r8

.Lfb_tail_prep:
    vzeroupper
    cmpq    %rsi, %r8
    jae     .Lfb_done

.Lfb_tail:
    cmpb    %dl, (%rdi, %r8)
    je      .Lfb_done
    incq    %r8
    cmpq    %rsi, %r8
    jb      .Lfb_tail

.Lfb_done:
    movq    %r8, %rax
    ret

.Lfb_hit32:
    addq    $32, %r8
.Lfb_hit:
    tzcntl  %eax, %eax
    addq    %r8, %rax
    vzeroupper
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

.Ltb_loop64:
    vmovdqu (%rdi, %r8), %ymm3
    vpcmpeqb %ymm0, %ymm3, %ymm4
    vpcmpeqb %ymm1, %ymm3, %ymm5
    vpor    %ymm5, %ymm4, %ymm4
    vpcmpeqb %ymm2, %ymm3, %ymm5
    vpor    %ymm5, %ymm4, %ymm4
    vpmovmskb %ymm4, %eax
    testl   %eax, %eax
    jnz     .Ltb_hit

    vmovdqu 32(%rdi, %r8), %ymm3
    vpcmpeqb %ymm0, %ymm3, %ymm4
    vpcmpeqb %ymm1, %ymm3, %ymm5
    vpor    %ymm5, %ymm4, %ymm4
    vpcmpeqb %ymm2, %ymm3, %ymm5
    vpor    %ymm5, %ymm4, %ymm4
    vpmovmskb %ymm4, %eax
    testl   %eax, %eax
    jnz     .Ltb_hit32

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

    .section .note.GNU-stack,"",@progbits
