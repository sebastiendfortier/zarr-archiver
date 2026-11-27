use std::env;
use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let include_dir = manifest_dir.join("include");
    println!("cargo:include={}", include_dir.display());
    cc::Build::new()
        .file("src/snappy_stub.c")
        .include(&include_dir)
        .compile("snappy");
}
