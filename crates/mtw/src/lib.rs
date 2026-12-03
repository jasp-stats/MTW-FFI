//! `mtw` — clean-room Rust reader for Minitab worksheet files.
//!
//! Reads `.MTW` worksheets, `.MPJ` projects and `.MTP` portable worksheets
//! (both format eras) into plain data structures; designed for embedding as a
//! data importer (the C ABI lives in the `mtw-ffi` crate):
//!
//! * [`lzh`] — the MTW `Compressed/Data` LZH decoder (LHA-new-style).
//! * [`container`] — CFBF (OLE2) stream extraction (via the `cfb` crate).
//! * [`records`] — inner-CFB record layer: record / string / reference
//!   primitives, `CmColumnVar` / `CmWorksheetVarBody` grammar, format + values
//!   records (modern v2 dense + legacy v1 sparse), worksheet descriptor +
//!   WorksheetInfo parsers, lenient deviation capture.
//! * [`data`] — top-level reader: MTW/MPJ → [`data::Document`] with
//!   worksheets, columns, values, versions, metadata and non-column shared
//!   objects surfaced raw.
//! * [`mtp`] — Minitab Portable Worksheet text format (MTP) parser.
//! * [`legacy`] — MTB12/13-era uncompressed `Worksheet` stream decoder.
//! * [`csvw`] — CSV writing with `repr(float)`-compatible number formatting.
//!
//! No panics on malformed input: every failure path is a `Result<MtwError>`.

pub mod container;
pub mod csvw;
pub mod data;
pub mod error;
pub mod legacy;
pub mod lzh;
pub mod meta;
pub mod mtp;
pub mod records;

pub use error::{MtwError, Result};
pub use records::{Cell, Column, ColumnKind, Worksheet};

/// What [`read_any`] made of an input file.
#[derive(Debug, Clone)]
pub enum Input {
    /// Modern OLE-era MTW/MPJ (compressed `Compressed/Data` + record layer).
    Mtw(data::Document),
    /// Minitab Portable Worksheet (text).
    Mtp(mtp::MtpFile),
    /// Legacy MTB12/13-era MTW (uncompressed `Worksheet` stream).
    Legacy(legacy::LegacyWorksheet),
}

/// Detect and read any supported Minitab artifact from bytes:
/// CFBF container → modern reader (falls back to the legacy `Worksheet`
/// stream when the container has no compressed data); MTP text.
pub fn read_any(bytes: &[u8]) -> Result<Input> {
    if container::is_cfb(bytes) {
        match data::read_file_bytes(bytes) {
            Ok(doc) => return Ok(Input::Mtw(doc)),
            Err(MtwError::NoDataStream) => {
                // Legacy MTB12/13 files carry an uncompressed `Worksheet`
                // stream instead of compressed data.
                let streams = container::cfb_streams(bytes)?;
                if let Some((_, ws)) = streams
                    .iter()
                    .find(|(k, _)| k.rsplit('/').next().map(|n| n.eq_ignore_ascii_case("Worksheet")).unwrap_or(false))
                {
                    return Ok(Input::Legacy(legacy::read_worksheet_stream(ws)?));
                }
                return Err(MtwError::NoDataStream);
            }
            Err(e) => return Err(e),
        }
    }
    // Raw framed compressed stream (extracted/<name>/Data.bin dumps).
    if bytes.len() >= 8
        && u32::from_le_bytes(bytes[0..4].try_into().unwrap()) == 4
        && u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize == bytes.len() - 8
    {
        return Ok(Input::Mtw(data::read_data_stream(bytes)?));
    }
    // MTP text.
    if bytes.starts_with(mtp::MTP_HEADER_PREFIX) {
        return Ok(Input::Mtp(mtp::parse(bytes)?));
    }
    Err(MtwError::NotRecognized(
        "not a CFBF container, framed compressed stream, or MTP text".into(),
    ))
}
