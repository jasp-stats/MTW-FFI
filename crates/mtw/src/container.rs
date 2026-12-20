//! CFBF (OLE2 compound file) stream extraction.
//!
//! Backed by the `cfb` crate. The public surface here is deliberately tiny:
//! `cfb_streams(bytes) -> BTreeMap<path, bytes>` with `/`-separated paths
//! (storage prefix + name).

use crate::error::{MtwError, Result};
use cfb::CompoundFile;
use std::collections::BTreeMap;
use std::io::{Cursor, Read, Seek};

/// All streams reachable from the directory tree, keyed by full path
/// (`"Compressed/Data"`, `"Worksheets/stream0/WorksheetInfo"`, ...).
pub fn cfb_streams(bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>> {
    let cursor = Cursor::new(bytes);
    let mut cfb = CompoundFile::open(cursor)
        .map_err(|e| MtwError::Container(format!("CFBF open: {e}")))?;
    let entries: Vec<cfb::Entry> = cfb.walk().collect();
    let mut out = BTreeMap::new();
    for entry in entries {
        if !entry.is_stream() {
            continue;
        }
        // crate paths start with '/'; strip it for uniform keys. The join
        // separator is the platform's (a Windows build yields
        // `\Compressed\Data`), so normalize to '/' as well — the lookups
        // below (and the FFI metadata) always use '/'.
        let path = entry.path().to_string_lossy().replace('\\', "/");
        let path = path.strip_prefix('/').unwrap_or(&path).to_string();
        let mut buf = Vec::with_capacity(entry.len().min(64 * 1024 * 1024) as usize);
        cfb.open_stream(entry.path())
            .and_then(|mut s| s.read_to_end(&mut buf))
            .map_err(|e| MtwError::Container(format!("stream {path}: {e}")))?;
        out.insert(path, buf);
    }
    Ok(out)
}

/// True when `bytes` starts with the CFBF magic.
pub fn is_cfb(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && bytes[..8] == crate::records::CFB_MAGIC
}

/// Borrow-based variant used internally (avoids re-reading).
pub fn cfb_streams_from_reader<R: Read + Seek>(reader: R) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut cfb = CompoundFile::open(reader)
        .map_err(|e| MtwError::Container(format!("CFBF open: {e}")))?;
    let entries: Vec<cfb::Entry> = cfb.walk().collect();
    let mut out = BTreeMap::new();
    for entry in entries {
        if !entry.is_stream() {
            continue;
        }
        let path = entry.path().to_string_lossy().replace('\\', "/");
        let path = path.strip_prefix('/').unwrap_or(&path).to_string();
        let mut buf = Vec::new();
        cfb.open_stream(entry.path())
            .and_then(|mut s| s.read_to_end(&mut buf))
            .map_err(|e| MtwError::Container(format!("stream {path}: {e}")))?;
        out.insert(path, buf);
    }
    Ok(out)
}
