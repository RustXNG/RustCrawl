use std::env;
use std::path::PathBuf;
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
    println!("cargo:rerun-if-changed=native/c/md_engine.h");
    println!("cargo:rerun-if-changed=native/c/md_engine.c");
    println!("cargo:rerun-if-changed=native/asm/scan_avx2.S");
    println!("cargo:rerun-if-env-changed=CC");
    println!("cargo:rerun-if-env-changed=AR");
    println!("cargo:rustc-check-cfg=cfg(rc_has_native_kernels)");

    if env::var_os("CARGO_FEATURE_NATIVE_KERNELS").is_none() {
        return;
    }

    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if arch != "x86_64" || os != "linux" {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR unset"));
    let cc = env::var("CC").unwrap_or_else(|_| "clang".to_owned());
    let ar = env::var("AR").unwrap_or_else(|_| "ar".to_owned());

    let c_obj = out_dir.join("rc_md_engine.o");
    run(Command::new(&cc)
        .args([
            "-O3", "-mavx2", "-mfma", "-mbmi", "-mbmi2", "-mpopcnt", "-std=c11", "-Wall",
            "-Wextra", "-Werror", "-fPIC", "-c",
        ])
        .arg("native/c/md_engine.c")
        .arg("-o")
        .arg(&c_obj));

    let asm_obj = out_dir.join("rc_scan_avx2.o");
    run(Command::new(&cc)
        .args(["-O3", "-fPIC", "-c"])
        .arg("native/asm/scan_avx2.S")
        .arg("-o")
        .arg(&asm_obj));

    let lib = out_dir.join("librc_native.a");
    let _ = std::fs::remove_file(&lib);
    run(Command::new(&ar)
        .arg("rcs")
        .arg(&lib)
        .arg(&c_obj)
        .arg(&asm_obj));

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=rc_native");
    println!("cargo:rustc-cfg=rc_has_native_kernels");
}
