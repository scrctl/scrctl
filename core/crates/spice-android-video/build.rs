fn main() {
    println!("cargo:rerun-if-changed=src/codec.c");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        cc::Build::new()
            .file("src/codec.c")
            .compile("spice_android_video");
        for lib in ["mediandk", "android", "log", "dl"] {
            println!("cargo:rustc-link-lib={lib}");
        }
    }
}
