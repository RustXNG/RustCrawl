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
    println!("cargo:rerun-if-changed=native/c/scan_portable.c");
    println!("cargo:rerun-if-changed=native/asm/scan_avx2.S");
    println!("cargo:rerun-if-env-changed=CC");
    println!("cargo:rerun-if-env-changed=AR");
    println!("cargo:rustc-check-cfg=cfg(rc_has_native_kernels)");

    if env::var_os("CARGO_FEATURE_NATIVE_KERNELS").is_none() {
        return;
    }

    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    // aarch64 runs the same C11 engine with portable scan kernels.
    let (scan_src, engine_flags): (&str, &[&str]) = match (arch.as_str(), os.as_str()) {
        ("x86_64", "linux") => (
            "native/asm/scan_avx2.S",
            &["-mavx2", "-mfma", "-mbmi", "-mbmi2", "-mpopcnt"],
        ),
        ("aarch64", "linux" | "macos") => ("native/c/scan_portable.c", &[]),
        _ => return,
    };

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR unset"));
    let cc = env::var("CC").unwrap_or_else(|_| "clang".to_owned());
    let ar = env::var("AR").unwrap_or_else(|_| "ar".to_owned());

    let engine_obj = out_dir.join("rc_md_engine.o");
    let scan_obj = out_dir.join("rc_scan.o");
    for (src, obj) in [("native/c/md_engine.c", &engine_obj), (scan_src, &scan_obj)] {
        let mut command = Command::new(&cc);
        // Aligned entry points keep hot-loop speed from shifting with unrelated code edits.
        command.args(["-O3", "-fPIC", "-falign-functions=64", "-c"]);
        if src.ends_with(".c") {
            command
                .args(["-std=c11", "-Wall", "-Wextra", "-Werror"])
                .args(engine_flags);
        }
        run(command.arg(src).arg("-o").arg(obj));
    }

    let lib = out_dir.join("librc_native.a");
    let _ = std::fs::remove_file(&lib);
    run(Command::new(&ar)
        .arg("rcs")
        .arg(&lib)
        .arg(&engine_obj)
        .arg(&scan_obj));

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=rc_native");
    println!("cargo:rustc-cfg=rc_has_native_kernels");
}
