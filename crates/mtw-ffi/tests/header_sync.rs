//! Header-sync test: the committed `mtw.h` must match what cbindgen
//! generates from this crate. Run with `MTW_WRITE_HEADER=1` to (re)write the
//! committed header after an intentional API change:
//!
//! ```sh
//! MTW_WRITE_HEADER=1 cargo test -p mtw-ffi --test header_sync
//! ```

use std::path::PathBuf;

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn generate() -> Result<String, String> {
    let dir = manifest();
    let config = cbindgen::Config::from_file(dir.join("cbindgen.toml"))
        .map_err(|e| format!("cbindgen config: {e}"))?;
    let bindings = cbindgen::Builder::new()
        .with_crate(&dir)
        .with_config(config)
        .generate()
        .map_err(|e| format!("cbindgen generate: {e}"))?;
    let mut bytes = Vec::new();
    bindings.write(&mut bytes);
    String::from_utf8(bytes).map_err(|e| format!("header not UTF-8: {e}"))
}

#[test]
fn committed_header_is_current() {
    let generated = generate().expect("cbindgen generation failed");
    let header_path = manifest().join("mtw.h");
    if std::env::var("MTW_WRITE_HEADER").as_deref() == Ok("1") {
        std::fs::write(&header_path, &generated).expect("write mtw.h");
        println!("wrote {}", header_path.display());
        return;
    }
    let committed = std::fs::read_to_string(&header_path)
        .unwrap_or_else(|e| panic!("mtw.h missing (run MTW_WRITE_HEADER=1 cargo test -p mtw-ffi --test header_sync): {e}"));
    //Line endings are not part of the header contract: a Windows checkout (core.autocrlf)
    //materializes the committed copy with CRLF while cbindgen writes LF. Compare normalized,
    //so a Windows working copy does not read as header drift.
    let normalize = |s: &str| s.replace("\r\n", "\n");
    assert_eq!(
        normalize(&committed),
        normalize(&generated),
        "committed mtw.h is stale — regenerate with MTW_WRITE_HEADER=1 cargo test -p mtw-ffi --test header_sync"
    );
}
