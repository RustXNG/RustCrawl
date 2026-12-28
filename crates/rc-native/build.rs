use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn run(command: &mut Command) {
    let program = command.get_program().to_string_lossy().into_owned();
    match command.status() {
        Ok(status) if status.success() => {}
        other => panic!("`{program}` failed: {other:?}"),
    }
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=native/c/name_scan.h");
    println!("cargo:rerun-if-changed=native/c/md_engine.h");
    println!("cargo:rerun-if-changed=native/c/md_engine.c");
    println!("cargo:rerun-if-changed=native/c/scan_portable.c");
    println!("cargo:rerun-if-changed=native/asm/scan_avx2.S");
    println!("cargo:rerun-if-changed=native/c/dom_distill.h");
    println!("cargo:rerun-if-changed=native/c/dom_distill.c");
    println!("cargo:rerun-if-changed=native/c/js_sandbox.h");
    println!("cargo:rerun-if-changed=native/c/js_sandbox.c");
    for f in [
        "quickjs.c",
        "quickjs.h",
        "dtoa.c",
        "dtoa.h",
        "libregexp.c",
        "libregexp.h",
        "libunicode.c",
        "libunicode.h",
        "cutils.h",
        "list.h",
        "quickjs-atom.h",
        "quickjs-opcode.h",
    ] {
        println!("cargo:rerun-if-changed=native/third_party/quickjs/{f}");
    }
    println!("cargo:rerun-if-env-changed=CC");
    println!("cargo:rerun-if-env-changed=AR");
    println!("cargo:rustc-check-cfg=cfg(rc_has_native_kernels)");
    println!("cargo:rustc-check-cfg=cfg(rc_has_js_sandbox)");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR unset"));
    generate_tables(&out_dir);

    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let cc = env::var("CC").unwrap_or_else(|_| "clang".to_owned());
    let ar = env::var("AR").unwrap_or_else(|_| "ar".to_owned());

    build_native_kernels(&out_dir, &arch, &os, &cc, &ar);
    build_js_sandbox(&out_dir, &arch, &os, &cc, &ar);
}

fn build_native_kernels(out_dir: &PathBuf, arch: &str, os: &str, cc: &str, ar: &str) {
    if env::var_os("CARGO_FEATURE_NATIVE_KERNELS").is_none() {
        return;
    }

    // aarch64 runs the same C11 engine with portable scan kernels.
    let (scan_src, engine_flags): (&str, &[&str]) = match (arch, os) {
        ("x86_64", "linux") => (
            "native/asm/scan_avx2.S",
            &["-mavx2", "-mfma", "-mbmi", "-mbmi2", "-mpopcnt"],
        ),
        ("aarch64", "linux" | "macos") => ("native/c/scan_portable.c", &[]),
        _ => return,
    };

    let engine_obj = out_dir.join("rc_md_engine.o");
    let dom_obj = out_dir.join("rc_dom.o");
    let scan_obj = out_dir.join("rc_scan.o");
    for (src, obj) in [
        ("native/c/dom_distill.c", &dom_obj),
        ("native/c/md_engine.c", &engine_obj),
        (scan_src, &scan_obj),
    ] {
        let mut command = Command::new(cc);
        // Aligned entry points keep hot-loop speed from shifting with unrelated code edits.
        command.args(["-O3", "-fPIC", "-falign-functions=64", "-c"]);
        if src.ends_with(".c") {
            command
                .args(["-std=c11", "-Wall", "-Wextra", "-Werror"])
                .args(engine_flags)
                .arg("-I")
                .arg(out_dir);
        }
        run(command.arg(src).arg("-o").arg(obj));
    }

    let lib = out_dir.join("librc_native.a");
    let _ = std::fs::remove_file(&lib);
    run(Command::new(ar)
        .arg("rcs")
        .arg(&lib)
        .arg(&engine_obj)
        .arg(&dom_obj)
        .arg(&scan_obj));

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=rc_native");
    println!("cargo:rustc-cfg=rc_has_native_kernels");
}

fn build_js_sandbox(out_dir: &Path, arch: &str, os: &str, cc: &str, ar: &str) {
    if env::var_os("CARGO_FEATURE_JS_SANDBOX").is_none() {
        return;
    }
    if !matches!((arch, os), ("x86_64" | "aarch64", "linux" | "macos")) {
        return;
    }

    let mut objs = Vec::with_capacity(5);
    for name in ["quickjs", "dtoa", "libregexp", "libunicode"] {
        let src = format!("native/third_party/quickjs/{name}.c");
        let obj = out_dir.join(format!("rc_qjs_{name}.o"));
        run(Command::new(cc)
            .args([
                "-Os",
                "-fno-asynchronous-unwind-tables",
                "-std=c11",
                "-fPIC",
                "-D_GNU_SOURCE",
                "-Wno-unused-parameter",
                "-Wno-sign-compare",
                "-Wno-implicit-fallthrough",
                "-c",
            ])
            .arg(&src)
            .arg("-o")
            .arg(&obj));
        objs.push(obj);
    }

    let sandbox_obj = out_dir.join("rc_js_sandbox.o");
    run(Command::new(cc)
        .args([
            "-O3",
            "-std=c11",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-fPIC",
            "-D_GNU_SOURCE",
            "-I",
            "native/third_party/quickjs",
            "-I",
            "native/c",
            "-c",
            "native/c/js_sandbox.c",
            "-o",
        ])
        .arg(&sandbox_obj));
    objs.push(sandbox_obj);

    let lib = out_dir.join("librc_quickjs.a");
    let _ = std::fs::remove_file(&lib);
    let mut ar_cmd = Command::new(ar);
    ar_cmd.arg("rcs").arg(&lib);
    for obj in &objs {
        ar_cmd.arg(obj);
    }
    run(&mut ar_cmd);

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=rc_quickjs");
    println!("cargo:rustc-link-lib=m");
    if os == "linux" {
        println!("cargo:rustc-link-lib=pthread");
    }
    println!("cargo:rustc-cfg=rc_has_js_sandbox");
}

fn generate_tables(out: &std::path::Path) {
    use std::fmt::Write;
    let mut rust = String::new();
    let mut c = String::new();
    println!("cargo:rerun-if-changed=native/c/flags.txt");
    for (i, flag) in include_str!("native/c/flags.txt")
        .split_whitespace()
        .enumerate()
    {
        writeln!(rust, "pub const F_{flag}: u32 = 1 << {i};").unwrap();
        writeln!(c, "#define F_{flag} (UINT32_C(1) << {i})").unwrap();
    }
    for (i, flag) in [
        "T_TWIN",
        "T_RELATED",
        "T_BYLINE",
        "T_SOURCE_HEADING",
        "T_LIST_ITEM",
    ]
    .iter()
    .enumerate()
    {
        writeln!(rust, "pub const {flag}: u32 = 1 << {i};").unwrap();
        writeln!(c, "#define {flag} (UINT32_C(1) << {i})").unwrap();
    }
    generate_tags(&mut rust, &mut c);
    let mut words = std::collections::BTreeMap::<_, Vec<String>>::new();
    let mut vocab_bits = std::collections::BTreeMap::<String, usize>::new();
    let mut cart_starts = std::collections::BTreeSet::<u8>::new();
    println!("cargo:rerun-if-changed=native/c/vocabulary.txt");
    for (i, line) in include_str!("native/c/vocabulary.txt").lines().enumerate() {
        let mut fields = line.split_whitespace();
        let name = fields.next().unwrap().to_ascii_uppercase();
        assert!(i < u64::BITS as usize, "vocabulary exceeds the bit mask");
        vocab_bits.insert(name.clone(), i);
        writeln!(rust, "pub const V_{name}: u64 = 1 << {i};").unwrap();
        writeln!(c, "#define V_{name} (UINT64_C(1) << {i})").unwrap();
        if name == "CART" || name == "UNSEEN" {
            let values = fields.collect::<Vec<_>>();
            writeln!(rust, "pub const {name}_MARKS: &[&str] = &{values:?};").unwrap();
            if name == "CART" {
                let shortest = values.iter().map(|word| word.len()).min().unwrap();
                for word in &values {
                    cart_starts.insert(word.as_bytes()[0]);
                }
                writeln!(c, "#define CART_MIN {shortest}").unwrap();
                let mut by_first = std::collections::BTreeMap::<u8, Vec<&str>>::new();
                for word in &values {
                    by_first.entry(word.as_bytes()[0]).or_default().push(word);
                }
                c.push_str("static inline bool cart(Str v) {\n  switch (v.p[0]) {\n");
                for (first, group) in by_first {
                    let test = group
                        .iter()
                        .map(|word| {
                            format!("(v.n >= {0} && !memcmp(v.p, {word:?}, {0}))", word.len())
                        })
                        .collect::<Vec<_>>()
                        .join(" || ");
                    writeln!(c, "    case {first}: return {test};").unwrap();
                }
                c.push_str("    default: return false;\n  }\n}\n");
            } else {
                let mut unseen_len_mask = 0u32;
                let mut by_len = std::collections::BTreeMap::<usize, Vec<&str>>::new();
                for word in &values {
                    assert!(word.len() < 32, "unseen mark exceeds 31 bytes");
                    unseen_len_mask |= 1u32 << word.len();
                    by_len.entry(word.len()).or_default().push(word);
                }
                writeln!(c, "#define UNSEEN_LEN_MASK UINT32_C({unseen_len_mask:#x})").unwrap();
                c.push_str("static inline bool unseen(Str v) {\n  switch (v.n) {\n");
                for (wlen, group) in by_len {
                    let test = group
                        .iter()
                        .map(|word| format!("!memcmp(v.p, {word:?}, {wlen})"))
                        .collect::<Vec<_>>()
                        .join(" || ");
                    writeln!(c, "    case {wlen}: return {test};").unwrap();
                }
                c.push_str("    default: return false;\n  }\n}\n");
            }
        } else {
            for word in fields {
                words.entry(word).or_default().push(format!("V_{name}"));
            }
        }
    }

    // Emit unified 256-byte character class LUT for vocabulary scanning and whitespace.
    c.push_str(
        "#define CC_SPACE 1u\n\
         #define CC_LOWER 2u\n\
         #define CC_UPPER 4u\n\
         #define CC_DIGIT 8u\n\
         #define CC_CART 16u\n\
         #define CC_ALPHA (CC_LOWER | CC_UPPER)\n\
         #define CC_ALNUM (CC_ALPHA | CC_DIGIT)\n\
         static const uint8_t CHAR_CLASS[256] = {\n",
    );
    for b in 0..=255u8 {
        let mut cls = 0u8;
        if matches!(b, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r') {
            cls |= 1;
        }
        if b.is_ascii_lowercase() {
            cls |= 2;
        }
        if b.is_ascii_uppercase() {
            cls |= 4;
        }
        if b.is_ascii_digit() {
            cls |= 8;
        }
        if cart_starts.contains(&b) {
            cls |= 16;
        }
        write!(c, "{cls},").unwrap();
        if (b & 15) == 15 {
            c.push('\n');
        }
    }
    c.push_str("};\n");

    // Emit branchless 512-entry noise LUT indexed by (v >> 15) & 511.
    let noise_order = [
        ("UNSEEN", 9u8),
        ("CONTROL", 8u8),
        ("BANNER", 7u8),
        ("COMMENTS", 6u8),
        ("FOOTER", 5u8),
        ("LINKS", 4u8),
        ("TEASERS", 3u8),
        ("SHARE", 2u8),
        ("COMPANION", 1u8),
    ];
    let noise_min_bit = noise_order
        .iter()
        .map(|(n, _)| vocab_bits[*n])
        .min()
        .unwrap();
    let noise_max_bit = noise_order
        .iter()
        .map(|(n, _)| vocab_bits[*n])
        .max()
        .unwrap();
    assert_eq!(
        noise_max_bit - noise_min_bit,
        8,
        "noise vocabulary bits must span 9 contiguous bits"
    );
    writeln!(c, "#define NOISE_SHIFT {noise_min_bit}u").unwrap();
    c.push_str("static const uint8_t NOISE_LUT[512] = {\n");
    for idx in 0..512usize {
        let mut val = 0u8;
        for (name, code) in &noise_order {
            let bit = vocab_bits[*name] - noise_min_bit;
            if ((idx >> bit) & 1) != 0 {
                val = *code;
                break;
            }
        }
        write!(c, "{val},").unwrap();
        if (idx & 31) == 31 {
            c.push('\n');
        }
    }
    c.push_str("};\n");

    rust.push_str("pub const WORDS: &[(&str,u64)] = &[\n");
    // Pack lowercase words <= 15 bytes inline (w0: bytes 0..7, w1: bytes 8..14 | (len << 56)).
    let mut table_entries: Vec<Option<(u64, u64, String)>> = vec![None; 1024];
    assert!(words.len() < 1024, "vocabulary table is full");
    let min = words.keys().map(|w| w.len()).min().unwrap();
    let max = words.keys().map(|w| w.len()).max().unwrap();
    assert!(max <= 15, "word exceeds 15-byte SWAR pack");
    let mut word_len_mask = 0u64;
    let mut word_first_mask = 0u32;
    for (word, mut flags) in words {
        assert!(word.bytes().all(|b| b.is_ascii_lowercase()));
        flags.dedup();
        let mask = flags.join(" | ");
        let wb = word.as_bytes();
        word_len_mask |= 1u64 << wb.len();
        word_first_mask |= 1u32 << (wb[0] - b'a');
        let mut buf = [0u8; 16];
        buf[..wb.len()].copy_from_slice(wb);
        let w0 = u64::from_le_bytes(buf[..8].try_into().unwrap());
        let w1 = u64::from_le_bytes(buf[8..16].try_into().unwrap()) | ((wb.len() as u64) << 56);
        let mut slot = ((w0 ^ w1.wrapping_mul(0x9e37_79b9_7f4a_7c15))
            .wrapping_mul(0xbf58_476d_1ce4_e5b9)
            >> 54) as usize;
        while table_entries[slot].is_some() {
            slot = (slot + 1) & 1023;
        }
        table_entries[slot] = Some((w0, w1, mask.clone()));
        writeln!(rust, "({word:?},{mask}),").unwrap();
    }
    writeln!(c, "#define WORD_MIN {min}").unwrap();
    writeln!(c, "#define WORD_MAX {max}").unwrap();
    writeln!(c, "#define WORD_LEN_MASK UINT64_C({word_len_mask:#x})").unwrap();
    writeln!(c, "#define WORD_FIRST_MASK UINT32_C({word_first_mask:#x})").unwrap();
    c.push_str("static const struct { uint64_t bits, w0, w1; } words[1024] = {\n");
    for (slot, entry) in table_entries.iter().enumerate() {
        if let Some((w0, w1, mask)) = entry {
            writeln!(
                c,
                "[{slot}] = {{{mask}, UINT64_C({w0:#x}), UINT64_C({w1:#x})}},"
            )
            .unwrap();
        }
    }
    c.push_str("};\n");
    rust.push_str("];\npub const ENTITIES: &[(&str,&str)] = &[\n");
    println!("cargo:rerun-if-changed=native/c/entities.txt");
    for line in include_str!("native/c/entities.txt").lines() {
        let mut fields = line.split_whitespace();
        let key = fields.next().unwrap();
        let value = fields
            .map(|s| char::from_u32(u32::from_str_radix(s, 16).unwrap()).unwrap())
            .collect::<String>();
        writeln!(rust, "({key:?},{value:?}),").unwrap();
    }
    rust.push_str("];\n");
    std::fs::write(out.join("tables.rs"), rust).unwrap();
    std::fs::write(out.join("vocabulary.h"), c).unwrap();
}

fn generate_tags(rust: &mut String, c: &mut String) {
    use std::fmt::Write;
    let tags = "a address annotation area article aside audio b base blockquote body br button
        canvas cite code col datalist dd del details dialog div dl dt em embed fieldset
        figcaption figure footer form h1 h2 h3 h4 h5 h6 head header hr html i iframe img
        input keygen label li link main math menu meta nav noscript object ol option p
        param pre rp s script search section select small source span strong style sup
        svg table td template textarea th time title tr track ul video wbr";
    let mut short_tags: Vec<(u64, String)> = Vec::new();
    let mut long_tags: std::collections::BTreeMap<usize, Vec<(&'static str, String)>> =
        std::collections::BTreeMap::new();
    let mut rust_match_arms = String::new();

    for (i, name) in tags.split_whitespace().enumerate() {
        let id = u8::try_from(i + 1).unwrap();
        let key = name.to_ascii_uppercase();
        writeln!(rust, "pub const TAG_{key}: u8 = {id};").unwrap();
        writeln!(c, "#define TAG_{key} {id}").unwrap();
        writeln!(rust_match_arms, "{name:?} => TAG_{key},").unwrap();
        if name.len() <= 8 {
            let mut buf = [0u8; 8];
            buf[..name.len()].copy_from_slice(name.as_bytes());
            short_tags.push((u64::from_le_bytes(buf), key));
        } else {
            long_tags.entry(name.len()).or_default().push((name, key));
        }
    }
    rust.push_str("pub fn tag_id(name: &str) -> u8 { match name {\n");
    rust.push_str(&rust_match_arms);
    rust.push_str("_ => 0, } }\n");

    // Deterministic SplitMix64 search for a collision-free 512-slot multiply-shift hash.
    let mut rng = 0x2a4d_6f91_8b13_c577u64;
    let mut magic = 0u64;
    let mut slots: Vec<Option<(u64, String)>> = vec![None; 512];
    'search: for _ in 0..100_000 {
        rng = rng.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        let cand = (z ^ (z >> 31)) | 1;
        slots.fill(None);
        for (k, name_key) in &short_tags {
            let slot = (k.wrapping_mul(cand) >> 55) as usize;
            if slots[slot].is_some() {
                continue 'search;
            }
            slots[slot] = Some((*k, name_key.clone()));
        }
        magic = cand;
        break;
    }
    assert!(magic != 0, "failed to find collision-free tag hash");

    writeln!(c, "#define TAG_HASH_MAGIC UINT64_C({magic:#x})").unwrap();
    c.push_str("static const uint64_t TAG_KEYS[512] = {\n");
    for (slot, entry) in slots.iter().enumerate() {
        if let Some((k, _)) = entry {
            writeln!(c, "[{slot}] = UINT64_C({k:#x}),").unwrap();
        }
    }
    c.push_str("};\nstatic const uint8_t TAG_IDS[512] = {\n");
    for (slot, entry) in slots.iter().enumerate() {
        if let Some((_, key)) = entry {
            writeln!(c, "[{slot}] = TAG_{key},").unwrap();
        }
    }
    c.push_str(
        "};\n\
         #define RC_HAS_UPPER_SWAR(x) \\\n\
           ((((x) + UINT64_C(0x3f3f3f3f3f3f3f3f)) & \\\n\
             ~((x) + UINT64_C(0x2525252525252525)) & \\\n\
             UINT64_C(0x8080808080808080)) != 0)\n\
         static inline uint8_t tag_id_with_traits(Str tag, uint32_t *out_traits) {\n\
           if (__builtin_expect(tag.n - 1 < 8, 1)) {\n\
             uint64_t raw;\n\
         #if !defined(__BYTE_ORDER__) || __BYTE_ORDER__ == __ORDER_LITTLE_ENDIAN__\n\
             if (tag.n >= 4) {\n\
               uint32_t lo, hi;\n\
               memcpy(&lo, tag.p, 4);\n\
               memcpy(&hi, tag.p + tag.n - 4, 4);\n\
               raw = (uint64_t)lo | ((uint64_t)hi << ((tag.n - 4) * 8));\n\
             } else if (tag.n >= 2) {\n\
               uint16_t lo;\n\
               memcpy(&lo, tag.p, 2);\n\
               raw = (uint64_t)lo | (tag.n == 3 ? ((uint64_t)tag.p[2] << 16) : 0);\n\
             } else {\n\
               raw = (uint64_t)tag.p[0];\n\
             }\n\
         #else\n\
             raw = 0;\n\
             for (size_t k = 0; k < tag.n; k++)\n\
               raw |= (uint64_t)tag.p[k] << (k * 8);\n\
         #endif\n\
             *out_traits = RC_HAS_UPPER_SWAR(raw) ? 4u : 0u;\n\
             uint64_t key = raw | (UINT64_C(0x2020202020202020) >> ((8 - tag.n) * 8));\n\
             uint32_t slot = (uint32_t)((key * TAG_HASH_MAGIC) >> 55);\n\
             return TAG_KEYS[slot] == key ? TAG_IDS[slot] : 0;\n\
           }\n\
           uint32_t traits = 0;\n\
           for (size_t k = 0; k < tag.n; k++) {\n\
             if ((uint8_t)(tag.p[k] - 'A') < 26) {\n\
               traits = 4u;\n\
               break;\n\
             }\n\
           }\n\
           *out_traits = traits;\n\
           switch (tag.n) {\n",
    );
    for (n, entries) in long_tags {
        writeln!(c, "  case {n}: {{").unwrap();
        if n <= 16 {
            writeln!(
                c,
                "    uint64_t k0 = 0, k1 = 0;\n\
                 #if !defined(__BYTE_ORDER__) || __BYTE_ORDER__ == __ORDER_LITTLE_ENDIAN__\n\
                     memcpy(&k0, tag.p, 8);\n\
                     uint64_t tail = 0;\n\
                     memcpy(&tail, tag.p + {n} - 8, 8);\n\
                     k1 = tail >> ((16 - {n}) * 8);\n\
                 #else\n\
                     for (size_t k = 0; k < 8; k++) k0 |= (uint64_t)tag.p[k] << (k * 8);\n\
                     for (size_t k = 8; k < {n}; k++) k1 |= (uint64_t)tag.p[k] << ((k - 8) * 8);\n\
                 #endif\n\
                     k0 |= UINT64_C(0x2020202020202020);\n\
                     k1 |= UINT64_C(0x2020202020202020) >> ((16 - {n}) * 8);"
            )
            .unwrap();
            for (name, key) in entries {
                let mut b = [0u8; 16];
                b[..name.len()].copy_from_slice(name.as_bytes());
                let w0 = u64::from_le_bytes(b[..8].try_into().unwrap());
                let w1 = u64::from_le_bytes(b[8..16].try_into().unwrap());
                writeln!(
                    c,
                    "    if (k0 == UINT64_C({w0:#x}) && k1 == UINT64_C({w1:#x})) return TAG_{key};"
                )
                .unwrap();
            }
        } else {
            for (name, key) in entries {
                let mut conds = Vec::new();
                for (idx, b) in name.bytes().enumerate() {
                    conds.push(format!("(tag.p[{idx}] | 32) == {b}"));
                }
                writeln!(c, "    if ({}) return TAG_{key};", conds.join(" && ")).unwrap();
            }
        }
        c.push_str("    return 0;\n  }\n");
    }
    c.push_str(
        "  default: return 0;\n\
           }\n\
         }\n\
         static inline uint8_t tag_id(Str tag) {\n\
           uint32_t unused;\n\
           return tag_id_with_traits(tag, &unused);\n\
         }\n",
    );
}
