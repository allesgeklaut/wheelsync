fn main() {
    println!("cargo:rerun-if-changed=csrc/shim.c");
    println!("cargo:rerun-if-changed=csrc/shim.h");
    let lib = pkg_config::Config::new()
        .atleast_version("0.8.3")
        .cargo_metadata(false)
        .probe("libgpod-1.0")
        .expect("libgpod not found: install libgpod-dev (Debian/Ubuntu/Pop!_OS)");
    cc::Build::new()
        .file("csrc/shim.c")
        .includes(&lib.include_paths)
        .warnings(true)
        .compile("wheelsync_shim");
    for path in &lib.link_paths {
        println!("cargo:rustc-link-search=native={}", path.display());
    }
    for name in ["gpod", "gobject-2.0", "glib-2.0"] {
        println!("cargo:rustc-link-lib={name}");
    }
}
