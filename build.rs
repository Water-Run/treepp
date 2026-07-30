//! Build-time linker configuration for Windows release artifacts.

use std::env;

fn main() {
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_ENV");
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // MSVC otherwise writes wall-clock time into the PE/COFF header.
        // /Brepro replaces it with a deterministic content-derived value.
        println!("cargo:rustc-link-arg-bins=/Brepro");
    }
}
