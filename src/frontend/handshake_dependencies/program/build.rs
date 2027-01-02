//! Gives the program for the installer its manifest: the newer Windows dialogs and sharp text need one.

fn main() {
    println!("cargo:rerun-if-changed=program.manifest");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let folder = std::env::var("CARGO_MANIFEST_DIR").expect("Cargo sets it");
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{folder}/program.manifest");
    }
}
