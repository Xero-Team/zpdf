//! Compress the checked-in Adobe CMap pages and multi-character strings
//! separately so each can be inflated on first use. Keep the generator's
//! raw outputs reproducible for `generate_adobe_cmaps.py --check`.

use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

use flate2::write::ZlibEncoder;
use flate2::Compression;

fn main() -> std::io::Result<()> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    for name in ["maps.bin", "text.bin"] {
        let src = manifest_dir.join("data/adobe-cmaps").join(name);
        println!("cargo:rerun-if-changed={}", src.display());
        let raw = fs::read(src)?;
        let mut encoder = ZlibEncoder::new(Vec::with_capacity(raw.len() / 2), Compression::best());
        encoder.write_all(&raw)?;
        fs::write(out_dir.join(format!("{name}.zlib")), encoder.finish()?)?;
    }
    Ok(())
}
