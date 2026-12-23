//! Generate bindings for LibRaw (used to render the actual raw data).

fn main() {
    let lib = pkg_config::Config::new()
        .atleast_version("0.21")
        .probe("libraw_r")
        .expect("libraw_r not found via pkg-config (run inside `nix develop`)");
    let mut b = bindgen::Builder::default()
        .header_contents("wrapper.h", "#include <libraw/libraw.h>\n")
        .allowlist_function("libraw_.*")
        .allowlist_type("libraw_.*")
        .layout_tests(false)
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()));
    for p in &lib.include_paths {
        b = b.clang_arg(format!("-I{}", p.display()));
    }
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    b.generate().expect("bindgen libraw").write_to_file(out.join("libraw.rs")).unwrap();
}
