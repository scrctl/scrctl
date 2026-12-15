fn main() {
    #[cfg(feature = "spice")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rerun-if-changed=src/spice_viewer.c");
        let gtk = pkg_config::Config::new()
            .cargo_metadata(false)
            .atleast_version("0.42")
            .probe("spice-client-gtk-3.0")
            .expect("install libspice-client-gtk-3.0-dev for --features spice");
        cc::Build::new()
            .includes(gtk.include_paths)
            .file("src/spice_viewer.c")
            .compile("scrctl_spice_viewer");
        // Emit shared libraries after the archive that references them.
        pkg_config::probe_library("spice-client-gtk-3.0").unwrap();
    }
    let cmake = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../CMakeLists.txt");
    println!("cargo:rerun-if-changed={}", cmake.display());
    let source = std::fs::read_to_string(cmake).expect("read scrctl project metadata");
    let version = source
        .split_once("project(scrctl")
        .and_then(|(_, project)| project.split_once("VERSION"))
        .and_then(|(_, version)| version.split_whitespace().next())
        .expect("scrctl project version");
    println!("cargo:rustc-env=SCRCTL_PUBLIC_VERSION={version}");
}
