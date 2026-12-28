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
 * Finds first byte in {'<', '>', '&', '\0'} via 4x32B vpshufb nibble-LUT. */
    .globl rc_asm_find_html_delim
    .type rc_asm_find_html_delim, @function
rc_asm_find_html_delim:
    xorq    %r8, %r8
    testq   %rsi, %rsi
    jz      .Lhd_done
    cmpq    $32, %rsi
    jb      .Lhd_tail

    vmovdqa .Lhtml_delim_lut(%rip), %ymm0
    cmpq    $128, %rsi
    jb      .Lhd_rem64

    .p2align 6
.Lhd_loop128:
    vmovdqu (%rdi, %r8), %ymm1
    vmovdqu 32(%rdi, %r8), %ymm2
    vmovdqu 64(%rdi, %r8), %ymm3
    vmovdqu 96(%rdi, %r8), %ymm4
    vpshufb %ymm1, %ymm0, %ymm5
    vpshufb %ymm2, %ymm0, %ymm6
    vpshufb %ymm3, %ymm0, %ymm7
    vpshufb %ymm4, %ymm0, %ymm8
    vpcmpeqb %ymm1, %ymm5, %ymm5
    vpcmpeqb %ymm2, %ymm6, %ymm6
    vpcmpeqb %ymm3, %ymm7, %ymm7
    vpcmpeqb %ymm4, %ymm8, %ymm8
    vpor    %ymm6, %ymm5, %ymm9
    vpor    %ymm8, %ymm7, %ymm10
    vpor    %ymm10, %ymm9, %ymm9
    vpmovmskb %ymm9, %eax
    testl   %eax, %eax
    jnz     .Lhd_hit128

    addq    $128, %r8
    movq    %rsi, %r9
    subq    %r8, %r9
    cmpq    $128, %r9
    jae     .Lhd_loop128

.Lhd_rem64:
    movq    %rsi, %r9
    subq    %r8, %r9
    cmpq    $64, %r9
    jb      .Lhd_vec32

    vmovdqu (%rdi, %r8), %ymm1
    vmovdqu 32(%rdi, %r8), %ymm2
    vpshufb %ymm1, %ymm0, %ymm5
    vpshufb %ymm2, %ymm0, %ymm6
    vpcmpeqb %ymm1, %ymm5, %ymm5
    vpcmpeqb %ymm2, %ymm6, %ymm6
    vpor    %ymm6, %ymm5, %ymm9
    vpmovmskb %ymm9, %eax
    testl   %eax, %eax
    jnz     .Lhd_hit64
    addq    $64, %r8

.Lhd_vec32:
    movq    %rsi, %r9
    subq    %r8, %r9
    cmpq    $32, %r9
    jb      .Lhd_overlap32

    vmovdqu (%rdi, %r8), %ymm1
    vpshufb %ymm1, %ymm0, %ymm5
    vpcmpeqb %ymm1, %ymm5, %ymm5
    vpmovmskb %ymm5, %eax
    testl   %eax, %eax
    jnz     .Lhd_hit
    addq    $32, %r8

.Lhd_overlap32:
    cmpq    %rsi, %r8
    jae     .Lhd_done_vzero

    vmovdqu -32(%rdi, %rsi), %ymm1
    vpshufb %ymm1, %ymm0, %ymm5
    vpcmpeqb %ymm1, %ymm5, %ymm5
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

.Lhd_hit128:
    vpmovmskb %ymm5, %eax
    testl   %eax, %eax
    jnz     .Lhd_hit
    vpmovmskb %ymm6, %eax
    testl   %eax, %eax
    jnz     .Lhd_hit32
    vpmovmskb %ymm7, %eax
    testl   %eax, %eax
    jnz     .Lhd_hit64_lane
    vpmovmskb %ymm8, %eax
    tzcntl  %eax, %eax
    leaq    96(%r8, %rax), %rax
    vzeroupper
    ret

.Lhd_hit64:
    vpmovmskb %ymm5, %eax
    testl   %eax, %eax
    jnz     .Lhd_hit
    vpmovmskb %ymm6, %eax
.Lhd_hit32:
    addq    $32, %r8
    jmp     .Lhd_hit
.Lhd_hit64_lane:
    addq    $64, %r8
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
 * Finds first byte in {'<', '&', '\0'} via 4x32B vpshufb nibble-LUT. */
    .globl rc_asm_find_text_break
    .type rc_asm_find_text_break, @function
rc_asm_find_text_break:
    xorq    %r8, %r8
    testq   %rsi, %rsi
    jz      .Ltb_done
    cmpq    $32, %rsi
    jb      .Ltb_tail

    vmovdqa .Ltext_break_lut(%rip), %ymm0
    cmpq    $128, %rsi
    jb      .Ltb_rem64

    # Aligned so its speed does not depend on where the linker places the function.
    .p2align 6
.Ltb_loop128:
    vmovdqu (%rdi, %r8), %ymm1
    vmovdqu 32(%rdi, %r8), %ymm2
    vmovdqu 64(%rdi, %r8), %ymm3
    vmovdqu 96(%rdi, %r8), %ymm4
    vpshufb %ymm1, %ymm0, %ymm5
    vpshufb %ymm2, %ymm0, %ymm6
    vpshufb %ymm3, %ymm0, %ymm7
    vpshufb %ymm4, %ymm0, %ymm8
    vpcmpeqb %ymm1, %ymm5, %ymm5
    vpcmpeqb %ymm2, %ymm6, %ymm6
    vpcmpeqb %ymm3, %ymm7, %ymm7
    vpcmpeqb %ymm4, %ymm8, %ymm8
    vpor    %ymm6, %ymm5, %ymm9
    vpor    %ymm8, %ymm7, %ymm10
    vpor    %ymm10, %ymm9, %ymm9
    vpmovmskb %ymm9, %eax
    testl   %eax, %eax
    jnz     .Ltb_hit128

    addq    $128, %r8
    movq    %rsi, %r9
    subq    %r8, %r9
    cmpq    $128, %r9
    jae     .Ltb_loop128

.Ltb_rem64:
    movq    %rsi, %r9
    subq    %r8, %r9
    cmpq    $64, %r9
    jb      .Ltb_vec32

    vmovdqu (%rdi, %r8), %ymm1
    vmovdqu 32(%rdi, %r8), %ymm2
    vpshufb %ymm1, %ymm0, %ymm5
    vpshufb %ymm2, %ymm0, %ymm6
    vpcmpeqb %ymm1, %ymm5, %ymm5
    vpcmpeqb %ymm2, %ymm6, %ymm6
    vpor    %ymm6, %ymm5, %ymm9
    vpmovmskb %ymm9, %eax
    testl   %eax, %eax
    jnz     .Ltb_hit64
    addq    $64, %r8

.Ltb_vec32:
    movq    %rsi, %r9
    subq    %r8, %r9
    cmpq    $32, %r9
    jb      .Ltb_overlap32

    vmovdqu (%rdi, %r8), %ymm1
    vpshufb %ymm1, %ymm0, %ymm5
    vpcmpeqb %ymm1, %ymm5, %ymm5
    vpmovmskb %ymm5, %eax
    testl   %eax, %eax
    jnz     .Ltb_hit
    addq    $32, %r8

.Ltb_overlap32:
    cmpq    %rsi, %r8
    jae     .Ltb_done_vzero

    vmovdqu -32(%rdi, %rsi), %ymm1
    vpshufb %ymm1, %ymm0, %ymm5
    vpcmpeqb %ymm1, %ymm5, %ymm5
    vpmovmskb %ymm5, %eax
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

.Ltb_hit128:
    vpmovmskb %ymm5, %eax
    testl   %eax, %eax
    jnz     .Ltb_hit
    vpmovmskb %ymm6, %eax
    testl   %eax, %eax
    jnz     .Ltb_hit32
    vpmovmskb %ymm7, %eax
    testl   %eax, %eax
    jnz     .Ltb_hit64_lane
    vpmovmskb %ymm8, %eax
    tzcntl  %eax, %eax
    leaq    96(%r8, %rax), %rax
    vzeroupper
    ret

.Ltb_hit64:
    vpmovmskb %ymm5, %eax
    testl   %eax, %eax
    jnz     .Ltb_hit
    vpmovmskb %ymm6, %eax
.Ltb_hit32:
    addq    $32, %r8
    jmp     .Ltb_hit
.Ltb_hit64_lane:
    addq    $64, %r8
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
/* size_t rc_asm_find_json_escape(const uint8_t *buf, size_t len)
 * Finds first byte requiring JSON escaping: b < 0x20 || b == '"' || b == '\\'. */
    .globl rc_asm_find_json_escape
    .type rc_asm_find_json_escape, @function
rc_asm_find_json_escape:
    xorq    %r8, %r8
    testq   %rsi, %rsi
    jz      .Lje_done
    cmpq    $32, %rsi
    jb      .Lje_tail

    movl    $0x1f, %eax
    vmovd   %eax, %xmm0
    vpbroadcastb %xmm0, %ymm0
    movl    $0x22, %eax
    vmovd   %eax, %xmm1
    vpbroadcastb %xmm1, %ymm1
    movl    $0x5c, %eax
    vmovd   %eax, %xmm2
    vpbroadcastb %xmm2, %ymm2

    cmpq    $128, %rsi
    jb      .Lje_rem64

    .p2align 6
.Lje_loop128:
    vmovdqu (%rdi, %r8), %ymm3
    vmovdqu 32(%rdi, %r8), %ymm4
    vmovdqu 64(%rdi, %r8), %ymm5
    vmovdqu 96(%rdi, %r8), %ymm6

    vpmaxub  %ymm0, %ymm3, %ymm7
    vpmaxub  %ymm0, %ymm4, %ymm8
    vpmaxub  %ymm0, %ymm5, %ymm9
    vpmaxub  %ymm0, %ymm6, %ymm10
    vpcmpeqb %ymm0, %ymm7, %ymm7
    vpcmpeqb %ymm0, %ymm8, %ymm8
    vpcmpeqb %ymm0, %ymm9, %ymm9
    vpcmpeqb %ymm0, %ymm10, %ymm10

    vpcmpeqb %ymm1, %ymm3, %ymm11
    vpcmpeqb %ymm1, %ymm4, %ymm12
    vpcmpeqb %ymm1, %ymm5, %ymm13
    vpcmpeqb %ymm1, %ymm6, %ymm14
    vpor     %ymm11, %ymm7, %ymm7
    vpor     %ymm12, %ymm8, %ymm8
    vpor     %ymm13, %ymm9, %ymm9
    vpor     %ymm14, %ymm10, %ymm10

    vpcmpeqb %ymm2, %ymm3, %ymm11
    vpcmpeqb %ymm2, %ymm4, %ymm12
    vpcmpeqb %ymm2, %ymm5, %ymm13
    vpcmpeqb %ymm2, %ymm6, %ymm14
    vpor     %ymm11, %ymm7, %ymm7
    vpor     %ymm12, %ymm8, %ymm8
    vpor     %ymm13, %ymm9, %ymm9
    vpor     %ymm14, %ymm10, %ymm10

    vpor     %ymm8, %ymm7, %ymm11
    vpor     %ymm10, %ymm9, %ymm12
    vpor     %ymm12, %ymm11, %ymm11
    vpmovmskb %ymm11, %eax
    testl    %eax, %eax
    jnz      .Lje_hit128

    addq    $128, %r8
    movq    %rsi, %r9
    subq    %r8, %r9
    cmpq    $128, %r9
    jae     .Lje_loop128

.Lje_rem64:
    movq    %rsi, %r9
    subq    %r8, %r9
    cmpq    $64, %r9
    jb      .Lje_vec32

    vmovdqu (%rdi, %r8), %ymm3
    vmovdqu 32(%rdi, %r8), %ymm4
    vpmaxub  %ymm0, %ymm3, %ymm7
    vpmaxub  %ymm0, %ymm4, %ymm8
    vpcmpeqb %ymm0, %ymm7, %ymm7
    vpcmpeqb %ymm0, %ymm8, %ymm8
    vpcmpeqb %ymm1, %ymm3, %ymm11
    vpcmpeqb %ymm1, %ymm4, %ymm12
    vpor     %ymm11, %ymm7, %ymm7
    vpor     %ymm12, %ymm8, %ymm8
    vpcmpeqb %ymm2, %ymm3, %ymm11
    vpcmpeqb %ymm2, %ymm4, %ymm12
    vpor     %ymm11, %ymm7, %ymm7
    vpor     %ymm12, %ymm8, %ymm8
    vpor     %ymm8, %ymm7, %ymm11
    vpmovmskb %ymm11, %eax
    testl    %eax, %eax
    jnz      .Lje_hit64
    addq    $64, %r8

.Lje_vec32:
    movq    %rsi, %r9
    subq    %r8, %r9
    cmpq    $32, %r9
    jb      .Lje_overlap32

    vmovdqu (%rdi, %r8), %ymm3
    vpmaxub  %ymm0, %ymm3, %ymm7
    vpcmpeqb %ymm0, %ymm7, %ymm7
    vpcmpeqb %ymm1, %ymm3, %ymm11
    vpor     %ymm11, %ymm7, %ymm7
    vpcmpeqb %ymm2, %ymm3, %ymm11
    vpor     %ymm11, %ymm7, %ymm7
    vpmovmskb %ymm7, %eax
    testl    %eax, %eax
    jnz      .Lje_hit
    addq    $32, %r8

.Lje_overlap32:
    cmpq    %rsi, %r8
    jae     .Lje_done_vzero

    vmovdqu -32(%rdi, %rsi), %ymm3
    vpmaxub  %ymm0, %ymm3, %ymm7
    vpcmpeqb %ymm0, %ymm7, %ymm7
    vpcmpeqb %ymm1, %ymm3, %ymm11
    vpor     %ymm11, %ymm7, %ymm7
    vpcmpeqb %ymm2, %ymm3, %ymm11
    vpor     %ymm11, %ymm7, %ymm7
    vpmovmskb %ymm7, %eax
    testl    %eax, %eax
    jnz      .Lje_hit_overlap

.Lje_done_vzero:
    movq    %rsi, %rax
    vzeroupper
    ret

.Lje_hit_overlap:
    tzcntl  %eax, %eax
    leaq    -32(%rsi, %rax), %rax
    vzeroupper
    ret

.Lje_hit128:
    vpmovmskb %ymm7, %eax
    testl   %eax, %eax
    jnz     .Lje_hit
    vpmovmskb %ymm8, %eax
    testl   %eax, %eax
    jnz     .Lje_hit32
    vpmovmskb %ymm9, %eax
    testl   %eax, %eax
    jnz     .Lje_hit64_lane
    vpmovmskb %ymm10, %eax
    tzcntl  %eax, %eax
    leaq    96(%r8, %rax), %rax
    vzeroupper
    ret

.Lje_hit64:
    vpmovmskb %ymm7, %eax
    testl   %eax, %eax
    jnz     .Lje_hit
    vpmovmskb %ymm8, %eax
.Lje_hit32:
    addq    $32, %r8
    jmp     .Lje_hit
.Lje_hit64_lane:
    addq    $64, %r8
.Lje_hit:
    tzcntl  %eax, %eax
    addq    %r8, %rax
    vzeroupper
    ret

.Lje_tail:
    movzbl  (%rdi, %r8), %eax
    cmpl    $0x20, %eax
    jb      .Lje_done
    cmpl    $0x22, %eax
    je      .Lje_done
    cmpl    $0x5c, %eax
    je      .Lje_done
    incq    %r8
    cmpq    %rsi, %r8
    jb      .Lje_tail

.Lje_done:
    movq    %r8, %rax
    ret
    .size rc_asm_find_json_escape, .-rc_asm_find_json_escape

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
.Lhtml_delim_lut:
    .byte 0x00, 0x80, 0x80, 0x80, 0x80, 0x80, 0x26, 0x80
    .byte 0x80, 0x80, 0x80, 0x80, 0x3c, 0x80, 0x3e, 0x80
    .byte 0x00, 0x80, 0x80, 0x80, 0x80, 0x80, 0x26, 0x80
    .byte 0x80, 0x80, 0x80, 0x80, 0x3c, 0x80, 0x3e, 0x80
.Ltext_break_lut:
    .byte 0x00, 0x80, 0x80, 0x80, 0x80, 0x80, 0x26, 0x80
    .byte 0x80, 0x80, 0x80, 0x80, 0x3c, 0x80, 0x80, 0x80
    .byte 0x00, 0x80, 0x80, 0x80, 0x80, 0x80, 0x26, 0x80
    .byte 0x80, 0x80, 0x80, 0x80, 0x3c, 0x80, 0x80, 0x80

    .section .note.GNU-stack,"",@progbits

    .text
    .macro rc_splat value, reg
    movl $\value, %eax
    vmovd %eax, %xmm\reg
    vpbroadcastb %xmm\reg, %ymm\reg
    .endm

    .p2align 6
    .globl rc_asm_scan_marks
    .type rc_asm_scan_marks, @function
rc_asm_scan_marks:
    xorl %r8d, %r8d
    cmpq $33, %rsi
    jb .Lmarks_tail
    vpxor %ymm0, %ymm0, %ymm0
    rc_splat 13, 1
    rc_splat 27, 2
    rc_splat 36, 3
    rc_splat 82, 4
    vpxor %ymm8, %ymm8, %ymm8
    vpxor %ymm9, %ymm9, %ymm9
    vpxor %ymm10, %ymm10, %ymm10
    vpxor %ymm11, %ymm11, %ymm11
    vpxor %ymm12, %ymm12, %ymm12
.Lmarks_loop:
    vmovdqu (%rdi), %ymm5
    vpor %ymm5, %ymm8, %ymm8
    vpcmpeqb %ymm0, %ymm5, %ymm6
    vpor %ymm6, %ymm9, %ymm9
    vpcmpeqb %ymm1, %ymm5, %ymm6
    vpor %ymm6, %ymm10, %ymm10
    vpcmpeqb %ymm2, %ymm5, %ymm6
    vpor %ymm6, %ymm12, %ymm12
    vpcmpeqb %ymm3, %ymm5, %ymm6
    vpcmpeqb 1(%rdi), %ymm4, %ymm7
    vpand %ymm7, %ymm6, %ymm6
    vpor %ymm6, %ymm11, %ymm11
    addq $32, %rdi
    subq $32, %rsi
    cmpq $33, %rsi
    jae .Lmarks_loop
    .irp reg,12,11,10,9,8
    vpmovmskb %ymm\reg, %eax
    negl %eax
    adcl %r8d, %r8d
    .endr
.Lmarks_tail:
    testq %rsi, %rsi
    jz .Lmarks_done
.Lmarks_byte:
    movzbl (%rdi), %eax
    testb %al, %al
    jns 1f
    orl $1, %r8d
1:  testb %al, %al
    jnz 2f
    orl $2, %r8d
2:  cmpb $13, %al
    jne 3f
    orl $4, %r8d
3:  cmpb $27, %al
    jne 4f
    orl $16, %r8d
4:  cmpb $36, %al
    jne 5f
    cmpq $2, %rsi
    jb 5f
    cmpb $82, 1(%rdi)
    jne 5f
    orl $8, %r8d
5:  incq %rdi
    decq %rsi
    jnz .Lmarks_byte
.Lmarks_done:
    movl %r8d, %eax
    vzeroupper
    ret
    .size rc_asm_scan_marks, .-rc_asm_scan_marks

    .p2align 6
    .globl rc_asm_weigh_utf8
    .type rc_asm_weigh_utf8, @function
rc_asm_weigh_utf8:
    xorq %r8, %r8
    xorq %r9, %r9
    cmpq $34, %rsi
    jb .Lweigh_tail
    rc_splat 32, 1
    rc_splat 192, 2
    rc_splat 227, 3
    rc_splat 128, 4
.Lweigh_loop:
    vmovdqu (%rdi), %ymm0
    vpcmpgtb %ymm1, %ymm0, %ymm5
    vpmovmskb %ymm5, %eax
    popcntl %eax, %eax
    addq %rax, %r8
    addq %rax, %r9
    vpmovmskb %ymm0, %ecx
    testl %ecx, %ecx
    jz .Lweigh_next
    popcntl %ecx, %ecx
    addq %rcx, %r8
    vpminub %ymm2, %ymm0, %ymm5
    vpcmpeqb %ymm2, %ymm5, %ymm5
    vpmovmskb %ymm5, %eax
    popcntl %eax, %eax
    addq %rax, %r8
    addq %rax, %r9
    vpminub %ymm3, %ymm0, %ymm5
    vpcmpeqb %ymm3, %ymm5, %ymm5
    vpmovmskb %ymm5, %eax
    popcntl %eax, %eax
    addq %rax, %r8
    vpcmpeqb %ymm3, %ymm0, %ymm5
    vpcmpeqb 1(%rdi), %ymm4, %ymm6
    vpcmpeqb 2(%rdi), %ymm4, %ymm7
    vpand %ymm6, %ymm5, %ymm5
    vpand %ymm7, %ymm5, %ymm5
    vpmovmskb %ymm5, %eax
    popcntl %eax, %eax
    addl %eax, %eax
    subq %rax, %r8
.Lweigh_next:
    addq $32, %rdi
    subq $32, %rsi
    cmpq $34, %rsi
    jae .Lweigh_loop
.Lweigh_tail:
    testq %rsi, %rsi
    jz .Lweigh_done
.Lweigh_byte:
    movzbl (%rdi), %eax
    cmpl $32, %eax
    jbe 2f
    incq %r8
    cmpl $128, %eax
    jb 1f
    cmpl $192, %eax
    jb 2f
    incq %r8
    cmpl $227, %eax
    jb 1f
    leaq 1(%r8), %r8
    jne 1f
    cmpq $3, %rsi
    jb 1f
    cmpw $0x8080, 1(%rdi)
    jne 1f
    subq $2, %r8
1:  incq %r9
2:  incq %rdi
    decq %rsi
    jnz .Lweigh_byte
.Lweigh_done:
    movq %r9, (%rdx)
    movq %r8, %rax
    vzeroupper
    ret
    .size rc_asm_weigh_utf8, .-rc_asm_weigh_utf8

    .p2align 6
    .globl rc_asm_word_count
    .type rc_asm_word_count, @function
rc_asm_word_count:
    xorq %r8, %r8
    xorq %r9, %r9
    xorl %edx, %edx
    cmpq $32, %rsi
    jb .Lwords_tail
    rc_splat 32, 1
    rc_splat 97, 2
    rc_splat 25, 3
    rc_splat 48, 4
    rc_splat 9, 5
    rc_splat 227, 6
.Lwords_loop:
    vmovdqu (%rdi), %ymm0
    vpor %ymm1, %ymm0, %ymm7
    vpsubb %ymm2, %ymm7, %ymm7
    vpmaxub %ymm3, %ymm7, %ymm7
    vpcmpeqb %ymm3, %ymm7, %ymm7
    vpsubb %ymm4, %ymm0, %ymm8
    vpmaxub %ymm5, %ymm8, %ymm8
    vpcmpeqb %ymm5, %ymm8, %ymm8
    vpor %ymm7, %ymm8, %ymm7
    vpor %ymm0, %ymm7, %ymm7
    vpmovmskb %ymm7, %eax
    vpminub %ymm6, %ymm0, %ymm8
    vpcmpeqb %ymm6, %ymm8, %ymm8
    vpmovmskb %ymm8, %ecx
    popcntl %ecx, %r10d
    addq %r10, %r9
    leal (%rdx,%rax,2), %edx
    orl %ecx, %edx
    andnl %eax, %edx, %ecx
    popcntl %ecx, %ecx
    addq %rcx, %r8
    movl $31, %ecx
    shrxl %ecx, %eax, %edx
    addq $32, %rdi
    subq $32, %rsi
    cmpq $32, %rsi
    jae .Lwords_loop
.Lwords_tail:
    testq %rsi, %rsi
    jz .Lwords_done
.Lwords_byte:
    movzbl (%rdi), %eax
    cmpl $227, %eax
    jb 1f
    incq %r9
    jmp 3f
1:  cmpl $128, %eax
    jae 2f
    leal -48(%rax), %ecx
    cmpl $9, %ecx
    jbe 2f
    orl $32, %eax
    subl $97, %eax
    cmpl $25, %eax
    jbe 2f
    xorl %edx, %edx
    jmp 4f
2:  xorl $1, %edx
    addq %rdx, %r8
3:  movl $1, %edx
4:  incq %rdi
    decq %rsi
    jnz .Lwords_byte
.Lwords_done:
    shrq $1, %r9
    leaq (%r8,%r9), %rax
    vzeroupper
    ret
    .size rc_asm_word_count, .-rc_asm_word_count
