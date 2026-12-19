//! Compress the checked-in Adobe CMap table (`data/adobe-cmaps/maps.bin`) at
//! build time using pure-Rust `flate2` so binaries (especially `zpdf-wasm`)
//! ship the ~1 MB deflated payload instead of the ~2.5 MB raw table, while
//! keeping `maps.bin` unchanged and reproducible for `generate_adobe_cmaps.py --check`.

use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

use flate2::write::ZlibEncoder;
use flate2::Compression;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let src = manifest_dir.join("data/adobe-cmaps/maps.bin");
    println!("cargo:rerun-if-changed={}", src.display());

    let raw = fs::read(&src).expect("failed to read data/adobe-cmaps/maps.bin");
    let mut encoder = ZlibEncoder::new(Vec::with_capacity(raw.len() / 2), Compression::best());
    encoder
        .write_all(&raw)
        .expect("failed to compress maps.bin");
    let compressed = encoder.finish().expect("failed to finish maps.bin zlib");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let dst = out_dir.join("maps.bin.zlib");
    fs::write(&dst, &compressed).expect("failed to write OUT_DIR/maps.bin.zlib");
}
