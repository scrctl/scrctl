fn main() {
    println!("cargo:rerun-if-changed=vendor/nanors");
    let mut build = cc::Build::new();
    build
        .std("c11")
        .include("vendor/nanors/deps/obl")
        .file("vendor/nanors/deps/obl/oblas_common.c")
        .file("vendor/nanors/deps/obl/oblas_lite.c")
        .file("vendor/nanors/rs.c")
        .define("RS8_USE_GAMESTREAM", "1");

    // A static/mobile consumer may also link a different build of nanors.
    for symbol in [
        "reed_solomon_init",
        "reed_solomon_new",
        "reed_solomon_new_static",
        "reed_solomon_release",
        "reed_solomon_encode",
        "reed_solomon_decode",
        "reed_solomon_aligned_alloc",
        "reed_solomon_free",
        "reed_solomon_padded_size",
        "oblas_get_impl",
        "obl_alloc",
        "obl_free",
        "obl_swap",
    ] {
        build.define(symbol, format!("scrctl_gs_{symbol}").as_str());
    }
    build.compile("scrctl_gs_nanors");

    if matches!(
        std::env::var("CARGO_CFG_TARGET_OS").as_deref(),
        Ok("android" | "macos" | "ios")
    ) && matches!(
        std::env::var("CARGO_CFG_TARGET_ARCH").as_deref(),
        Ok("x86" | "x86_64")
    ) {
        link_cpu_detection(&build);
    }
}

// Rust omits Clang's default runtime on Android and Apple. The x86 runtime
// dispatch in nanors needs the target compiler-rt's CPU feature tables.
// Ask the target compiler for the right NDK or SDK archive.
fn link_cpu_detection(build: &cc::Build) {
    let query = build
        .get_compiler()
        .to_command()
        .arg("--print-libgcc-file-name")
        .output()
        .expect("failed to query Clang for its runtime archive");
    assert!(
        query.status.success(),
        "Clang runtime query failed: {}",
        String::from_utf8_lossy(&query.stderr)
    );
    let path = String::from_utf8(query.stdout).expect("invalid Clang runtime path");
    let archive = std::path::Path::new(path.trim());
    assert!(archive.is_file(), "missing Clang runtime at {archive:?}");
    let directory = archive.parent().expect("missing Clang runtime directory");
    // Apple's linker interprets a verbatim -llib...a as another library
    // name. Let rustc supply the platform's lib prefix and .a suffix.
    let name = archive
        .file_name()
        .and_then(|file| file.to_str())
        .and_then(|file| file.strip_prefix("lib"))
        .and_then(|file| file.strip_suffix(".a"))
        .expect("unexpected Clang runtime name");
    println!("cargo:rustc-link-search=native={}", directory.display());
    println!("cargo:rustc-link-lib=static:-bundle={name}");
}
