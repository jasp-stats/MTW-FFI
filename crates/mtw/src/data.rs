//! Top-level MTW/MPJ reader.
//!
//! Chain: file -> CFBF -> `Compressed/Data` (MTW; fallback `Data`) or MPJ
//! `Compressed/Data` stream -> 8-byte framing check -> LZH decode -> inner CFB
//! -> record layer -> worksheets with columns (numeric/text/missing), row
//! counts, versions and metadata.
//!
//! Coverage: OLE-era MTW/MPJ writers M14.2 (`WorksheetData`, MPJ), M16
//! (`WorksheetData16`), M17 (`WorksheetData17`), M18 (`WorksheetDataPresent`);
//! numeric columns (v2 dense + legacy sparse v1 blocks), text columns; missing
//! numeric sentinel 1.23456e30 -> Missing. Unknown column types / non-parsed
//! objects are surfaced via deviations and metadata, never silently dropped.

use crate::container::cfb_streams;
use crate::error::{MtwError, Result};
use crate::lzh;
use crate::meta::{hex, Meta};
use crate::records::{
    apply_worksheet_info, all_references, parse_column_body, parse_column_var,
    parse_worksheet_descriptor, InnerContainer, Worksheet, CFB_MAGIC,
};
use std::collections::BTreeMap;

/// Default file size guard.
pub const DEFAULT_MAX_BYTES: usize = 256 * 1024 * 1024;

/// A non-column shared object surfaced as raw metadata (constants/matrices
/// candidates like the TireLife/SprayDry "Brand" objects, MPJ colvar-variant
/// prologs, ...).
#[derive(Debug, Clone)]
pub struct RawObject {
    /// Inner stream name (e.g. `Shared/Object5`).
    pub stream: String,
    pub size: usize,
    /// First ADDR reference inside the blob, when any (class hint).
    pub class_hint: Option<(u32, String)>,
    /// Full raw blob as hex.
    pub hex: String,
}

/// Result of reading a whole file: worksheets + project-level extras.
///
/// (Besides the worksheets, the Document surfaces the project-level shared
/// objects.)
#[derive(Debug, Clone)]
pub struct Document {
    pub worksheets: Vec<Worksheet>,
    pub shared_objects: Vec<RawObject>,
    /// Outer container stream inventory (name -> size), diagnostic only.
    pub outer_streams: BTreeMap<String, usize>,
    /// The decoded inner CFB container (LZH output), retained for the
    /// provenance/raw-record-forest surface (FFI metadata JSON). Empty for
    /// MTP/legacy inputs (those never have an inner container).
    pub inner_container: Vec<u8>,
    /// LZH decode statistics for the compressed stream, when one was decoded.
    pub lzh_stats: Option<crate::lzh::LzhStats>,
}

fn is_descriptor(name: &str) -> bool {
    name.rsplit('/').next().unwrap_or("").starts_with("WorksheetData")
}

/// Read an MTW or MPJ -> one entry per worksheet descriptor.
pub fn read_file_bytes(blob: &[u8]) -> Result<Document> {
    read_file_bytes_with_limit(blob, DEFAULT_MAX_BYTES)
}

pub fn read_file_bytes_with_limit(blob: &[u8], max_bytes: usize) -> Result<Document> {
    if blob.len() > max_bytes {
        return Err(MtwError::LimitExceeded("file exceeds the size limit".into()));
    }
    if blob.len() < 8 || blob[..8] != CFB_MAGIC {
        return Err(MtwError::NotRecognized(
            "not an OLE container (legacy flat MTW / MWX need other readers)".into(),
        ));
    }
    let streams = cfb_streams(blob)?;

    // compressed stream: MTW = Compressed/Data (fall back Data), MPJ = root Data
    let data = streams
        .get("Compressed/Data")
        .or_else(|| streams.get("Data"))
        .ok_or(MtwError::NoDataStream)?;
    let payload = lzh::parse_framing(data).map_err(|e| {
        MtwError::Lzh(format!("cannot decode Compressed/Data: {e}"))
    })?;
    let (decoded, stats) = lzh::decompress_with_stats(payload, max_bytes)
        .map_err(|e| MtwError::Lzh(format!("cannot decode Compressed/Data: {e}")))?;
    read_decoded_inner(decoded, &streams, max_bytes, Some(stats))
}

/// Shared tail of `read_file_bytes` once the decoded inner container exists.
fn read_decoded_inner(
    decoded: Vec<u8>,
    streams: &BTreeMap<String, Vec<u8>>,
    _max_bytes: usize,
    lzh_stats: Option<crate::lzh::LzhStats>,
) -> Result<Document> {
    if decoded.len() < 8 || decoded[..8] != CFB_MAGIC {
        return Err(MtwError::InnerContainer(
            "decoded payload is not an inner CFB container".into(),
        ));
    }
    let mut inner = InnerContainer::new(&decoded)?;

    let mut descriptors: Vec<&String> = streams.keys().filter(|k| is_descriptor(k)).collect();
    descriptors.sort();
    if descriptors.is_empty() {
        return Err(MtwError::InnerContainer(
            "no WorksheetData* descriptor stream found".into(),
        ));
    }

    let mut doc = Document {
        worksheets: Vec::new(),
        shared_objects: Vec::new(),
        outer_streams: streams.iter().map(|(k, v)| (k.clone(), v.len())).collect(),
        inner_container: decoded,
        lzh_stats,
    };
    let mut consumed: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();

    for dkey in descriptors {
        let parent = match dkey.rsplit_once('/') {
            Some((p, _)) => p.to_string(),
            None => String::new(),
        };
        let d = parse_worksheet_descriptor(&streams[dkey]);
        let name = d
            .get("name")
            .and_then(|m| match m {
                Meta::Str(s) => Some(s.clone()),
                _ => None,
            })
            .unwrap_or_default();
        let mut ws = Worksheet::new(&name);
        {
            let mut dm = d.clone();
            if let Some(m) = dm.as_obj_mut() {
                m.remove("column_refs");
            }
            dm.set("descriptor_stream", Meta::str(dkey.clone()));
            dm.set(
                "ncols_resolved",
                Meta::Null, // set after resolution
            );
            ws.metadata.set("descriptor", dm);
        }
        let ikey = streams.keys().find(|k| {
            k.rsplit('/').next() == Some("WorksheetInfo")
                // a root-level `WorksheetInfo` never matches: with no slash,
                // `rsplit("/", 1)[0]` is the whole key and parent is "".
                && match k.rsplit_once('/') {
                    Some((p, _)) => p == parent,
                    None => false,
                }
        });
        if let Some(ikey) = ikey {
            let info = crate::records::parse_worksheet_info(&streams[ikey]);
            apply_worksheet_info(&mut ws, &info);
        }
        let column_refs: Vec<u32> = d
            .get("column_refs")
            .and_then(|m| match m {
                Meta::Array(a) => Some(
                    a.iter()
                        .filter_map(crate::records::meta_as_u64)
                        .map(|v| v as u32)
                        .collect(),
                ),
                _ => None,
            })
            .unwrap_or_default();
        for address in column_refs {
            match resolve_column(&mut inner, address) {
                Ok((mut col, body_addr, cmeta)) => {
                    consumed.insert(address);
                    if let Some(body_addr) = body_addr {
                        consumed.insert(body_addr);
                    }
                    col.metadata.set("column_var", cmeta);
                    ws.columns.push(col);
                }
                Err(e) => {
                    // unparsed column: number=0, name="<unparsed {msg}>",
                    // kind unknown; msg is the bare message (no prefix).
                    let mut col = crate::records::Column::new();
                    col.name = format!("<unparsed {}>", e.message());
                    col.deviations.push(e.message().to_string());
                    ws.columns.push(col);
                }
            }
        }
        // ncols_resolved is computed after resolving the column refs, on a
        // local copy (immutable lookup + reinsert).
        let mut dm = ws.metadata.get("descriptor").cloned().unwrap_or_else(Meta::obj);
        dm.set("ncols_resolved", Meta::Int(ws.columns.len() as i64));
        ws.metadata.set("descriptor", dm);
        doc.worksheets.push(ws);
    }
    for ws in &mut doc.worksheets {
        if ws.nrows == 0 {
            ws.nrows = ws.columns.iter().map(|c| c.values.len()).max().unwrap_or(0);
        }
    }

    // Non-column shared objects: every inner object stream not consumed as a
    // column object (CmColumnVar) or its body. Surfaced raw (known open item:
    // constants/matrices candidates carry "Brand"-style name strings).
    for (name, blob) in inner.all_object_blobs() {
        // all_object_blobs keys are full paths; identify ObjectN streams.
        let base = name.rsplit('/').next().unwrap_or(name);
        let Some(num) = base.strip_prefix("Object") else { continue };
        if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        // Was this object consumed? Object number N is referenced via the
        // Shared/Key table: find which key maps to N.
        let keys_for_n: Vec<u32> = inner
            .pairs
            .iter()
            .filter(|(_, on)| *on == num.parse::<u32>().unwrap_or(u32::MAX))
            .map(|(k, _)| *k)
            .collect();
        if keys_for_n.iter().any(|k| consumed.contains(k)) {
            continue;
        }
        let hint = all_references(blob, None).first().map(|(_, cid, nm)| (*cid, nm.clone()));
        doc.shared_objects.push(RawObject {
            stream: name.to_string(),
            size: blob.len(),
            class_hint: hint,
            hex: hex(blob),
        });
    }
    Ok(doc)
}

/// Resolve one column: CmColumnVar -> (Column, Option<body address>, colvar meta).
fn resolve_column(
    inner: &mut InnerContainer,
    address: u32,
) -> Result<(crate::records::Column, Option<u32>, Meta)> {
    let colvar = inner.object_data(address)?;
    let colvar = colvar.to_vec();
    let (number, body_address, cmeta) = parse_column_var(&colvar)?;
    let body_address_val = body_address
        .ok_or_else(|| MtwError::Record("column var without body reference".into()))?;
    let body_blob = inner.object_data(body_address_val)?;
    let body_blob = body_blob.to_vec();
    let mut col = parse_column_body(&body_blob)?;
    col.number = number.unwrap_or(0);
    Ok((col, body_address, cmeta))
}

/// Read worksheets from a RAW `Compressed/Data` stream (framing included).
///
/// For stream dumps like `extracted/<name>/Data.bin` (no outer container).
/// Uses the Shared/Key order (no descriptor available).
pub fn read_data_stream(data: &[u8]) -> Result<Document> {
    read_data_stream_with_limit(data, DEFAULT_MAX_BYTES)
}

pub fn read_data_stream_with_limit(data: &[u8], max_bytes: usize) -> Result<Document> {
    let payload = lzh::parse_framing(data)?;
    let (decoded, stats) = lzh::decompress_with_stats(payload, max_bytes)?;
    if decoded.len() < 8 || decoded[..8] != CFB_MAGIC {
        return Err(MtwError::InnerContainer(
            "decoded payload is not an inner CFB container".into(),
        ));
    }
    let (ws, consumed) = crate::records::parse_inner_ex(&decoded)?;
    let inner = InnerContainer::new(&decoded)?;
    let mut doc = Document {
        worksheets: vec![ws],
        shared_objects: Vec::new(),
        outer_streams: BTreeMap::new(),
        inner_container: decoded,
        lzh_stats: Some(stats),
    };
    // Objects never consumed by parse_inner (not column objects, or column
    // objects whose parse was skipped) surface as raw shared objects.
    for (name, blob) in inner.all_object_blobs() {
        let base = name.rsplit('/').next().unwrap_or(name);
        let Some(num) = base.strip_prefix("Object") else { continue };
        if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let n: u32 = match num.parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let keys_for_n: Vec<u32> = inner
            .pairs
            .iter()
            .filter(|(_, on)| *on == n)
            .map(|(k, _)| *k)
            .collect();
        if keys_for_n.iter().any(|k| consumed.contains(k)) {
            continue;
        }
        let hint = all_references(blob, None).first().map(|(_, cid, nm)| (*cid, nm.clone()));
        doc.shared_objects.push(RawObject {
            stream: name.to_string(),
            size: blob.len(),
            class_hint: hint,
            hex: hex(blob),
        });
    }
    Ok(doc)
}
