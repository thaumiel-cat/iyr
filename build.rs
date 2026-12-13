use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=wrapper.h");

    let lib = pkg_config::Config::new()
        .atleast_version("0.20")
        .probe("libraw_r")
        .or_else(|_| {
            pkg_config::Config::new()
                .atleast_version("0.20")
                .probe("libraw")
        })
        .unwrap_or_else(|e| {
            panic!(
                "\n\nCould not find LibRaw development files via pkg-config ({e}).\n\
                 Install them first, e.g.:\n  Fedora:  sudo dnf install LibRaw-devel\n  \
                 Debian/Ubuntu: sudo apt install libraw-dev\n  Arch: sudo pacman -S libraw\n  \
                 macOS: brew install libraw\n\n"
            )
        });

    let mut builder = bindgen::Builder::default()
        .header("wrapper.h")
        .allowlist_function("libraw_.*")
        .allowlist_type("libraw_.*")
        .allowlist_type("LibRaw_.*")
        .allowlist_var("LIBRAW_.*")
        .derive_default(true)
        .layout_tests(false)
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()));
    // Without the `clang` binary installed, libclang may not find its own builtin
    // headers (limits.h, stddef.h). Point it at them explicitly.
    if let Some(dir) = clang_builtin_includes() {
        builder = builder.clang_arg(format!("-isystem{}", dir.display()));
    }
    for p in &lib.include_paths {
        builder = builder.clang_arg(format!("-I{}", p.display()));
    }
    let bindings = builder
        .generate()
        .expect("failed to generate LibRaw bindings");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("libraw.rs");
    bindings
        .write_to_file(out)
        .expect("failed to write bindings");
}

fn clang_builtin_includes() -> Option<PathBuf> {
    let ok = std::process::Command::new("clang")
        .arg("-print-resource-dir")
        .output()
        .ok()
        .filter(|o| o.status.success());
    if let Some(o) = ok {
        let dir = PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()).join("include");
        if dir.join("stddef.h").exists() {
            return Some(dir);
        }
    }
    let mut candidates: Vec<PathBuf> =
        ["/usr/lib/clang", "/usr/lib64/clang", "/usr/local/lib/clang"]
            .iter()
            .filter_map(|root| std::fs::read_dir(root).ok())
            .flatten()
            .filter_map(|e| e.ok())
            .map(|e| e.path().join("include"))
            .filter(|p| p.join("stddef.h").exists())
            .collect();
    candidates.sort();
    candidates.pop()
}
