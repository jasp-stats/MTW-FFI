//! MTW inner-CFB record layer.
//!
//! Turns the DECODED inner OLE container of an MTW/MPJ `Compressed/Data` (or
//! MPJ `Data`) stream into worksheet columns: names, types, values
//! (numeric/text), missing mask, and metadata.
//!
//! Grammar (census: 128 files / 759 columns / 809 blocks — 0 structural
//! deviations):
//!
//! ```text
//! record      = [u64 size][u32 version][payload]           (size includes header)
//! string      = record v1 [u32 count][count x UTF-16LE]
//! reference   = "ADDR" [u32 key][u32 class_id][u32 name_len][name + NUL?]
//! ```
//!
//! Reference variants: modern writers put the NUL terminator inside
//! `name_len` (`name_len = len(name)+1`); the Olym/drugsurv-era writer writes
//! `name_len = len(name)` with NO NUL byte. Both accepted; identified by
//! `class_id`, not by the name bytes.
//!
//! Anything that deviates is captured (deviations) instead of raising, so the
//! layer keeps working as the corpus grows — never silent guesses.

use crate::error::{MtwError, Result};
use crate::lzh::MISSING_SENTINEL;
use crate::meta::{hex, Meta};
use std::collections::BTreeMap;

/// CFB magic `D0 CF 11 E0 A1 B1 1A E1`.
pub const CFB_MAGIC: [u8; 8] = [0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1];

/// Shared-object class ids seen in the wild.
pub const CLASS_CM_COLUMN_VAR: u32 = 434;
pub const CLASS_CM_WORKSHEET_VAR_BODY: u32 = 437;

// ---------------------------------------------------------------- primitives

/// `[u64 size][u32 ver]` -> `(version, payload, next_index)`, or `None` if the
/// bytes at `i` are not a record header.
pub fn read_record(data: &[u8], i: usize) -> Option<(u32, &[u8], usize)> {
    if i + 12 > data.len() {
        return None;
    }
    let size = u64::from_le_bytes(data[i..i + 8].try_into().unwrap()) as usize;
    let ver = u32::from_le_bytes(data[i + 8..i + 12].try_into().unwrap());
    if size < 12 || i.checked_add(size)? > data.len() {
        return None;
    }
    Some((ver, &data[i + 12..i + size], i + size))
}

/// v1 string record -> `(text, next_index)`, or `None`.
pub fn read_string(data: &[u8], i: usize) -> Option<(String, usize)> {
    let (ver, payload, nxt) = read_record(data, i)?;
    if ver != 1 || payload.len() < 4 {
        return None;
    }
    let count = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
    if payload.len() != 4 + 2 * count || count > 1_000_000 {
        return None;
    }
    let u16s: Vec<u16> = payload[4..]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    // Strict UTF-16: fails on lone surrogates -> the caller treats the string
    // as absent (lenient).
    String::from_utf16(&u16s).ok().map(|s| (s, nxt))
}

/// ADDR reference -> `(key, class_id, class_name, next_index)`, or `None`.
///
/// Two writer variants: modern `nlen` INCLUDES the NUL terminator; the
/// Olym/legacy-era writer writes `nlen = name length` with NO NUL byte.
pub fn read_reference(data: &[u8], i: usize) -> Option<(u32, u32, String, usize)> {
    if data.get(i..i + 4)? != b"ADDR" || i + 16 > data.len() {
        return None;
    }
    let key = u32::from_le_bytes(data[i + 4..i + 8].try_into().unwrap());
    let cid = u32::from_le_bytes(data[i + 8..i + 12].try_into().unwrap());
    let nlen = u32::from_le_bytes(data[i + 12..i + 16].try_into().unwrap()) as usize;
    if nlen < 1 || i + 16 + nlen > data.len() {
        return None;
    }
    let mut name = &data[i + 16..i + 16 + nlen];
    if name.ends_with(b"\0") {
        name = &name[..name.len() - 1];
    }
    // ASCII decoded strictly (bytes >= 0x80 rejected).
    if name.iter().any(|&b| b >= 0x80) {
        return None;
    }
    let nm = String::from_utf8_lossy(name).to_string();
    Some((key, cid, nm, i + 16 + nlen))
}

/// All ADDR references in stream order (lenient scan).
pub fn all_references(data: &[u8], class_id: Option<u32>) -> Vec<(u32, u32, String)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    loop {
        let Some(pos) = find_subslice(data, b"ADDR", i) else { break };
        i = pos;
        if let Some((k, c, nm, nxt)) = read_reference(data, i) {
            if class_id.is_none() || class_id == Some(c) {
                out.push((k, c, nm));
            }
            i = nxt;
        } else {
            i += 4;
        }
    }
    out
}

fn find_subslice(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from >= haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

// ---------------------------------------------------------------- data model

/// Cell value kinds.
#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    /// Missing value (numeric sentinel 1.23456e30, or beyond stored rows).
    Missing,
    /// Numeric value.
    Num(f64),
    /// Text value.
    Text(String),
}

/// Column kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnKind {
    Numeric,
    Text,
    Empty,
    Unknown,
}

impl ColumnKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ColumnKind::Numeric => "numeric",
            ColumnKind::Text => "text",
            ColumnKind::Empty => "empty",
            ColumnKind::Unknown => "unknown",
        }
    }
}

/// Parsed display/format record (raw rest always kept).
#[derive(Debug, Clone, Default)]
pub struct FormatRecord {
    pub version: Option<u32>,
    pub flag: Option<u8>,
    pub format_string_1: Option<String>,
    pub format_string_2: Option<String>,
    /// Raw bytes after the two strings (display settings + cached extrema).
    pub rest: Vec<u8>,
    /// Parsed numeric-rest profile when `rest` is exactly 53 bytes (numeric v3).
    pub numeric_rest: Option<NumericFormatRest>,
}

/// numeric v3 rest: `8 x u32` (u32[5] = decimals), f64 cached value
/// (missing sentinel 1.23456e30 or 1.0), `3 x u32`, final u8.
#[derive(Debug, Clone, Copy)]
pub struct NumericFormatRest {
    pub u32s: [u32; 8],
    pub cached_value: f64,
    pub u32s2: [u32; 3],
    pub final_byte: u8,
}

/// One worksheet column.
#[derive(Debug, Clone)]
pub struct Column {
    /// 1-based column number (0 when unresolved).
    pub number: u32,
    pub name: String,
    pub kind: ColumnKind,
    /// Values (numeric cells carry the missing sentinel as [`Cell::Missing`]).
    pub values: Vec<Cell>,
    /// Number of stored values (== values.len(); WorksheetInfo rows live on the
    /// worksheet).
    pub nrows: usize,
    pub description: String,
    /// Raw `column_type` field (1 = numeric, 3 = text, 0 = empty/placeholder).
    pub column_type: Option<u32>,
    pub format: FormatRecord,
    /// Number of values blocks found in the values record (1 = the normal
    /// single-block case; the parser reads only the first; 0 = none parsed or
    /// not an MTW record-layer column). Multi-block columns are surfaced via
    /// deviations + `extra_blocks` metadata.
    pub blocks: usize,
    /// Raw/structural metadata (hex dumps, tags, legacy headers, ...).
    pub metadata: Meta,
    /// Lenient deviation capture — anything that deviates from the pinned
    /// grammar, as human-readable notes. Never silent guesses.
    pub deviations: Vec<String>,
}

impl Column {
    pub fn new() -> Self {
        Column {
            number: 0,
            name: String::new(),
            kind: ColumnKind::Unknown,
            values: Vec::new(),
            nrows: 0,
            description: String::new(),
            column_type: None,
            format: FormatRecord::default(),
            blocks: 0,
            metadata: Meta::obj(),
            deviations: Vec::new(),
        }
    }
}

/// One worksheet.
#[derive(Debug, Clone)]
pub struct Worksheet {
    pub name: String,
    pub columns: Vec<Column>,
    /// Rows reported by WorksheetInfo (0 when absent).
    pub nrows: usize,
    /// Columns reported by WorksheetInfo (0 when absent).
    pub ncols: usize,
    pub saved_version: Option<f64>,
    pub format_version: Option<f64>,
    pub metadata: Meta,
    pub deviations: Vec<String>,
}

impl Worksheet {
    pub fn new(name: &str) -> Self {
        Worksheet {
            name: name.to_string(),
            columns: Vec::new(),
            nrows: 0,
            ncols: 0,
            saved_version: None,
            format_version: None,
            metadata: Meta::obj(),
            deviations: Vec::new(),
        }
    }

    /// Row-major iteration over stored values (max column length; cells beyond
    /// a column's stored values are Missing).
    pub fn rows(&self) -> impl Iterator<Item = Vec<Cell>> + '_ {
        let n = self.columns.iter().map(|c| c.values.len()).max().unwrap_or(0);
        (0..n).map(move |r| {
            self.columns
                .iter()
                .map(move |c| c.values.get(r).cloned().unwrap_or(Cell::Missing))
                .collect()
        })
    }
}

// ---------------------------------------------------------------- CFB access

/// Parsed inner CFB: `Shared/Key` object graph + raw object streams.
pub struct InnerContainer {
    /// `(key, object_number)` pairs in Shared/Key order.
    pub pairs: Vec<(u32, u32)>,
    /// key -> object stream name.
    objects: BTreeMap<u32, u32>,
    /// All streams as `path -> bytes` (storage path with `/` separators).
    pub streams: BTreeMap<String, Vec<u8>>,
    cache: BTreeMap<u32, Vec<u8>>,
}

impl InnerContainer {
    pub fn new(decoded: &[u8]) -> Result<Self> {
        if decoded.len() < 8 || decoded[..8] != CFB_MAGIC {
            return Err(MtwError::Record("inner payload is not a CFB container".into()));
        }
        let streams = crate::container::cfb_streams(decoded)
            .map_err(|e| MtwError::Record(format!("inner CFB: {e}")))?;
        let key_stream = streams
            .keys()
            .find(|n| n.rsplit('/').next() == Some("Key"))
            .cloned();
        let keys = key_stream
            .as_ref()
            .and_then(|k| streams.get(k))
            .cloned()
            .unwrap_or_default();
        if keys.len() % 8 != 0 {
            return Err(MtwError::Record(
                "Shared/Key table length not a multiple of 8".into(),
            ));
        }
        let mut pairs = Vec::with_capacity(keys.len() / 8);
        for c in keys.chunks_exact(8) {
            pairs.push((
                u32::from_le_bytes(c[0..4].try_into().unwrap()),
                u32::from_le_bytes(c[4..8].try_into().unwrap()),
            ));
        }
        let objects: BTreeMap<u32, u32> = pairs.iter().copied().collect();
        Ok(InnerContainer {
            pairs,
            objects,
            streams,
            cache: BTreeMap::new(),
        })
    }

    pub fn object_data(&mut self, address: u32) -> Result<&[u8]> {
        if !self.objects.contains_key(&address) {
            return Err(MtwError::Record(format!(
                "unresolved object address {address:#x}"
            )));
        }
        if !self.cache.contains_key(&address) {
            let n = self.objects[&address];
            let want = format!("Object{n}");
            let name = self
                .streams
                .keys()
                .find(|s| s.rsplit('/').next() == Some(want.as_str()))
                .cloned()
                .ok_or_else(|| MtwError::Record(format!("missing stream Shared/Object{n}")))?;
            let blob = self.streams.get(&name).cloned().unwrap_or_default();
            self.cache.insert(address, blob);
        }
        Ok(self.cache.get(&address).unwrap())
    }

    /// All object streams except the Key table, sorted by stream name.
    pub fn all_object_blobs(&self) -> Vec<(&str, &[u8])> {
        self.streams
            .iter()
            .filter(|(name, _)| name.rsplit('/').next() != Some("Key"))
            .map(|(k, v)| (k.as_str(), v.as_slice()))
            .collect()
    }
}

// ---------------------------------------------------------------- column parse

/// Format/display record -> [`FormatRecord`]. Lenient: raw rest always kept.
pub fn parse_format_record(payload: &[u8]) -> FormatRecord {
    let mut out = FormatRecord {
        version: None,
        ..Default::default()
    };
    if payload.len() >= 5 && u32::from_le_bytes(payload[0..4].try_into().unwrap()) == 1 {
        out.flag = Some(payload[4]);
        let mut j = 5usize;
        if let Some((s, nj)) = read_string(payload, j) {
            out.format_string_1 = Some(s);
            j = nj;
        }
        if let Some((s, nj)) = read_string(payload, j) {
            out.format_string_2 = Some(s);
            j = nj;
        }
        out.rest = payload[j..].to_vec();
        if out.rest.len() == 53 {
            let r = &out.rest;
            let u32s: [u32; 8] = std::array::from_fn(|k| {
                u32::from_le_bytes(r[k * 4..k * 4 + 4].try_into().unwrap())
            });
            let cached = f64::from_le_bytes(r[32..40].try_into().unwrap());
            let u32s2: [u32; 3] = std::array::from_fn(|k| {
                u32::from_le_bytes(r[40 + k * 4..40 + k * 4 + 4].try_into().unwrap())
            });
            out.numeric_rest = Some(NumericFormatRest {
                u32s,
                cached_value: cached,
                u32s2,
                final_byte: r[52],
            });
        }
    }
    out
}

fn format_record_meta(fmt: &FormatRecord) -> Meta {
    let mut m = Meta::obj();
    m.set("version", fmt.version.map(|v| Meta::Int(v as i64)).unwrap_or(Meta::Null));
    m.set("size", Meta::Null); // filled by caller when known
    if let Some(f) = fmt.flag {
        m.set("flag", Meta::Int(f as i64));
    }
    if let Some(s) = &fmt.format_string_1 {
        m.set("format_string_1", Meta::str(s.clone()));
    }
    if let Some(s) = &fmt.format_string_2 {
        m.set("format_string_2", Meta::str(s.clone()));
    }
    m.set("rest_len", Meta::Int(fmt.rest.len() as i64));
    m.set("rest_hex", Meta::str(hex(&fmt.rest)));
    if let Some(nr) = &fmt.numeric_rest {
        let mut n = Meta::obj();
        n.set(
            "u32s",
            Meta::Array(nr.u32s.iter().map(|v| Meta::Int(*v as i64)).collect()),
        );
        n.set("cached_value", Meta::Float(nr.cached_value));
        n.set(
            "u32s2",
            Meta::Array(nr.u32s2.iter().map(|v| Meta::Int(*v as i64)).collect()),
        );
        n.set("final_byte", Meta::Int(nr.final_byte as i64));
        m.set("numeric_rest", n);
    } else if fmt.rest.len() % 8 == 0 && (fmt.rest.len() == 40 || fmt.rest.len() == 48) {
        // v1/v2 numeric profiles: trailing f64 candidates kept raw
        m.set(
            "numeric_rest_raw_words",
            Meta::Int((fmt.rest.len() / 8) as i64),
        );
    }
    m
}

/// `[N][1][0][01][N][N x f64][00]` -> `(values, deviations)`.
///
/// Deviations are returned in every path (even when the block fails to
/// parse, the deviations collected so far are returned).
fn parse_numeric_block_v2(bp: &[u8]) -> (Option<Vec<f64>>, Vec<String>) {
    let mut dev = Vec::new();
    if bp.len() < 18 {
        dev.push("numeric block too short".to_string());
        return (None, dev);
    }
    let n = u32::from_le_bytes(bp[0..4].try_into().unwrap()) as usize;
    let f1 = u32::from_le_bytes(bp[4..8].try_into().unwrap());
    let f2 = u32::from_le_bytes(bp[8..12].try_into().unwrap());
    let _ = f2;
    if f1 != 1 {
        dev.push(format!("block f1={f1}"));
    }
    if bp[12] != 1 {
        dev.push("not a v2 numeric block".to_string());
        return (None, dev);
    }
    let n2 = u32::from_le_bytes(bp[13..17].try_into().unwrap()) as usize;
    if n2 != n {
        dev.push(format!("block N mismatch {n} vs {n2}"));
    }
    if bp.len() < 18 + 8 * n || bp[17 + 8 * n] != 0 {
        dev.push("numeric block length/trailing byte mismatch".to_string());
        return (None, dev);
    }
    let vals: Vec<f64> = bp[17..17 + 8 * n]
        .chunks_exact(8)
        .map(|c| f64::from_le_bytes(c.try_into().unwrap()))
        .collect();
    (Some(vals), dev)
}

/// `[N][1][width][0][01][N][N x string records]` -> `(values, width, deviations)`.
fn parse_text_block_v2(bp: &[u8]) -> (Option<(Vec<String>, u32)>, Vec<String>) {
    let mut dev = Vec::new();
    if bp.len() < 18 {
        dev.push("text block too short".to_string());
        return (None, dev);
    }
    let n = u32::from_le_bytes(bp[0..4].try_into().unwrap()) as usize;
    let f1 = u32::from_le_bytes(bp[4..8].try_into().unwrap());
    let width = u32::from_le_bytes(bp[8..12].try_into().unwrap());
    let _ = f1;
    if bp[12] != 0 || bp[13] != 1 {
        dev.push("not a v2 text block".to_string());
        return (None, dev);
    }
    let n2 = u32::from_le_bytes(bp[14..18].try_into().unwrap()) as usize;
    if n2 != n {
        dev.push(format!("text block N mismatch {n} vs {n2}"));
    }
    let mut vals = Vec::with_capacity(n);
    let mut k = 18usize;
    for _ in 0..n {
        match read_string(bp, k) {
            Some((s, nk)) => {
                vals.push(s);
                k = nk;
            }
            None => {
                dev.push("text block string parse failed".to_string());
                return (None, dev);
            }
        }
    }
    if k != bp.len() {
        dev.push(format!("text block trailing {} bytes", bp.len() - k));
    }
    (Some((vals, width)), dev)
}

/// v1 (legacy, Olym/drugsurv-era) values record payload, AFTER `[u32 3][u32 kind]`.
///
/// numeric: `[N_sheet][0][1][N_stored][1][0][01][N_stored][N_stored x f64][u8 0]`
/// text:    `[N_sheet][0][1][N_stored][1][width][0][01][N_stored][N_stored x strings]`
///
/// Values are the FIRST N_stored rows (sparse trailing = missing). The exact
/// header width is self-located: the `[u8 1][u32 N_stored]` pair must be
/// followed by exactly N_stored values filling the record to its end (numeric
/// keeps the v2-style trailing 0x00 byte).
fn parse_values_legacy(vp: &[u8], kind: u32) -> (Option<Vec<Cell>>, Meta, Vec<String>) {
    let mut dev = Vec::new();
    let mut meta = Meta::obj();
    if vp.len() < 16 {
        dev.push("legacy values too short".to_string());
        return (None, meta, dev);
    }
    let n_sheet = u32::from_le_bytes(vp[0..4].try_into().unwrap());
    let z = u32::from_le_bytes(vp[4..8].try_into().unwrap());
    meta.set("n_sheet", Meta::Int(n_sheet as i64));
    meta.set("field2", Meta::Int(z as i64));
    let t = vp.len();
    if kind == 1 {
        // numeric: trailing byte must be 0; find e = f64-run start with the
        // [u8 1][u32 k] marker right before it.
        if t < 1 || vp[t - 1] != 0 {
            dev.push("legacy numeric: no trailing 0x00 byte".to_string());
        }
        let mut e = 24usize;
        while e < t.min(48) {
            if t >= e + 1 {
                let rem = t - 1 - e;
                if rem > 0 && rem % 8 == 0 {
                    let k = rem / 8;
                    if e >= 5
                        && vp[e - 5] == 1
                        && u32::from_le_bytes(vp[e - 4..e].try_into().unwrap()) == k as u32
                    {
                        let vals: Vec<f64> = vp[e..e + 8 * k]
                            .chunks_exact(8)
                            .map(|c| f64::from_le_bytes(c.try_into().unwrap()))
                            .collect();
                        meta.set("n_stored", Meta::Int(k as i64));
                        meta.set("header_hex", Meta::str(hex(&vp[..e - 5])));
                        let cells = numeric_cells(vals);
                        return (Some(cells), meta, dev);
                    }
                }
            }
            e += 1;
        }
        dev.push("legacy numeric: header search failed".to_string());
        return (None, meta, dev);
    }
    // text: find [u8 1][u32 k] then k strings to end
    let mut p = 24usize;
    while p < t.saturating_sub(5).min(48) {
        if vp[p] != 1 {
            p += 1;
            continue;
        }
        let k = u32::from_le_bytes(vp[p + 1..p + 5].try_into().unwrap()) as usize;
        if k == 0 || p + 5 > t {
            p += 1;
            continue;
        }
        let mut vals = Vec::with_capacity(k);
        let mut j = p + 5;
        let mut ok = true;
        for _ in 0..k {
            match read_string(vp, j) {
                Some((s, nj)) => {
                    vals.push(s);
                    j = nj;
                }
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok && j == t {
            meta.set("n_stored", Meta::Int(k as i64));
            meta.set("header_hex", Meta::str(hex(&vp[..p])));
            let cells = vals.into_iter().map(Cell::Text).collect();
            return (Some(cells), meta, dev);
        }
        p += 1;
    }
    dev.push("legacy text: header search failed".to_string());
    (None, meta, dev)
}

fn numeric_cells(vals: Vec<f64>) -> Vec<Cell> {
    vals.into_iter()
        .map(|v| if v == MISSING_SENTINEL { Cell::Missing } else { Cell::Num(v) })
        .collect()
}

/// Parse a `CmWorksheetVarBody` object into a [`Column`] (lenient).
pub fn parse_column_body(blob: &[u8]) -> Result<Column> {
    let Some((ver, payload, _)) = read_record(blob, 0) else {
        return Err(MtwError::Record("body: root record unparsable".into()));
    };
    let mut col = Column::new();
    col.metadata.set("body_version", Meta::Int(ver as i64));
    let mut i = 0usize;
    if let Some((s, ni)) = read_string(payload, i) {
        col.name = s;
        i = ni;
    } else {
        col.deviations.push("name string missing".to_string());
    }
    if let Some((s, ni)) = read_string(payload, i) {
        col.description = s;
        i = ni;
    }
    if i + 4 <= payload.len() {
        col.column_type = Some(u32::from_le_bytes(payload[i..i + 4].try_into().unwrap()));
        i += 4;
    }
    if let Some((fr_ver, fr_payload, fr_next)) = read_record(payload, i) {
        col.format = parse_format_record(fr_payload);
        col.format.version = Some(fr_ver);
        let mut fm = format_record_meta(&col.format);
        fm.set("version", Meta::Int(fr_ver as i64));
        fm.set("size", Meta::Int((fr_payload.len() + 12) as i64));
        col.metadata.set("format", fm);
        i = fr_next;
    }
    let Some((vr_ver, vp, vr_next)) = read_record(payload, i) else {
        col.deviations.push("values record missing".to_string());
        return Ok(col);
    };
    col.metadata
        .set("values_record_version", Meta::Int(vr_ver as i64));
    if col.column_type == Some(0) {
        // empty/placeholder column: values record is [u32 0][u32 0], no block
        col.kind = ColumnKind::Empty;
        if vp.len() >= 8 {
            let a = u32::from_le_bytes(vp[0..4].try_into().unwrap());
            let b = u32::from_le_bytes(vp[4..8].try_into().unwrap());
            col.metadata.set("values_tags", Meta::Array(vec![Meta::Int(a as i64), Meta::Int(b as i64)]));
            if !(a == 0 && b == 0) {
                col.deviations.push(format!("empty column with tags [{a}, {b}]"));
            }
        } else {
            col.metadata.set("values_tags", Meta::Null);
        }
        let tail = &payload[vr_next..];
        col.metadata.set("tail_len", Meta::Int(tail.len() as i64));
        col.nrows = 0;
        return Ok(col);
    }
    if vp.len() >= 8 {
        let tag_a = u32::from_le_bytes(vp[0..4].try_into().unwrap());
        let kind = u32::from_le_bytes(vp[4..8].try_into().unwrap());
        col.metadata.set(
            "values_tags",
            Meta::Array(vec![Meta::Int(tag_a as i64), Meta::Int(kind as i64)]),
        );
        // collect block records
        let mut blocks: Vec<(u32, &[u8])> = Vec::new();
        let mut j = 8usize;
        while let Some((bv, bp, bn)) = read_record(vp, j) {
            blocks.push((bv, bp));
            j = bn;
        }
        col.blocks = blocks.len();
        if !blocks.is_empty() {
            let (bver, bp) = blocks[0];
            let bp_owned = bp.to_vec(); // detach from vp borrow
            if vr_ver == 2 && bver == 1 {
                match kind {
                    1 => {
                        let (vals, d2) = parse_numeric_block_v2(&bp_owned);
                        col.deviations.extend(d2);
                        if let Some(vals) = vals {
                            col.kind = ColumnKind::Numeric;
                            col.values = numeric_cells(vals);
                        }
                    }
                    2 => {
                        let (vals, d2) = parse_text_block_v2(&bp_owned);
                        col.deviations.extend(d2);
                        if let Some((vals, width)) = vals {
                            col.kind = ColumnKind::Text;
                            col.values = vals.into_iter().map(Cell::Text).collect();
                            col.metadata.set("text_width", Meta::Int(width as i64));
                        }
                    }
                    _ => col.deviations.push(format!("unknown values kind {kind}")),
                }
            } else {
                // legacy v1 values record
                let (vals, meta, d2) = parse_values_legacy(&vp[8..], kind);
                col.deviations.extend(d2);
                if let Some(vals) = vals {
                    col.kind = match kind {
                        1 => ColumnKind::Numeric,
                        2 => ColumnKind::Text,
                        _ => ColumnKind::Unknown,
                    };
                    col.values = vals;
                }
                col.metadata.set("legacy_values", meta);
            }
            if blocks.len() > 1 {
                col.deviations
                    .push(format!("multi-block column ({} blocks); first parsed", blocks.len()));
                col.metadata.set(
                    "extra_blocks",
                    Meta::Array(
                        blocks[1..]
                            .iter()
                            .map(|(_, b)| Meta::str(hex(&b[..b.len().min(32)])))
                            .collect(),
                    ),
                );
            }
        } else {
            col.deviations
                .push("no block record inside values record".to_string());
        }
        col.metadata.set(
            "values_tail_hex",
            Meta::str(if j < vp.len() { hex(&vp[j..]) } else { String::new() }),
        );
    }
    // body tail: rec1(3x u32) + u32 3 + rec2(3B+f64+u32+B) + u32 1
    let tail = payload[vr_next..].to_vec();
    col.metadata.set("tail_len", Meta::Int(tail.len() as i64));
    if let Some((_, tr1, tr1_next)) = read_record(&tail, 0) {
        if tr1.len() >= 12 {
            let fields: Vec<Meta> = (0..3)
                .map(|x| {
                    Meta::Int(u32::from_le_bytes(tr1[x * 4..x * 4 + 4].try_into().unwrap()) as i64)
                })
                .collect();
            col.metadata.set("tail_rec1_fields", Meta::Array(fields));
        } else {
            col.metadata.set("tail_rec1_fields", Meta::Null);
        }
        let mut k = tr1_next;
        if tail.get(k..k + 4) == Some(&[3, 0, 0, 0][..]) {
            k += 4;
            if let Some((_, tr2, tr2_next)) = read_record(&tail, k) {
                if tr2.len() >= 16 {
                    let flags: Vec<Meta> =
                        tr2[..3].iter().map(|b| Meta::Int(*b as i64)).collect();
                    let mut rec2 = Meta::obj();
                    rec2.set("flags", Meta::Array(flags));
                    rec2.set(
                        "f64",
                        Meta::Float(f64::from_le_bytes(tr2[3..11].try_into().unwrap())),
                    );
                    rec2.set(
                        "u32",
                        Meta::Int(u32::from_le_bytes(tr2[11..15].try_into().unwrap()) as i64),
                    );
                    rec2.set("byte", Meta::Int(tr2[15] as i64));
                    col.metadata.set("tail_rec2", rec2);
                    // k advances only when the rec2 condition holds.
                    k = tr2_next;
                }
            }
        }
        if tail.get(k..k + 4) == Some(&[1, 0, 0, 0][..]) {
            k += 4;
        }
        col.metadata
            .set("tail_consumed", Meta::Bool(k == tail.len()));
        if k < tail.len() {
            col.deviations
                .push(format!("body tail {} unconsumed bytes", tail.len() - k));
        }
    }
    col.nrows = col.values.len();
    Ok(col)
}

/// `CmColumnVar` object -> `(column_number, body_address, metadata)`.
pub fn parse_column_var(blob: &[u8]) -> Result<(Option<u32>, Option<u32>, Meta)> {
    let Some((ver, payload, _)) = read_record(blob, 0) else {
        return Err(MtwError::Record("colvar: root record unparsable".into()));
    };
    let mut meta = Meta::obj();
    meta.set("version", Meta::Int(ver as i64));
    let mut i = 0usize;
    if payload.len() >= 5
        && u32::from_le_bytes(payload[0..4].try_into().unwrap()) == 1
        && payload[4] == 0
    {
        i = 5;
    } else {
        meta.push("deviations", Meta::str("colvar prolog differs"));
    }
    let mut number: Option<u32> = None;
    if let Some((_, dpayload, dnext)) = read_record(payload, i) {
        if dpayload.len() >= 10
            && u32::from_le_bytes(dpayload[0..4].try_into().unwrap()) == 3
            && dpayload[4] == 0
            && dpayload[5] == 1
        {
            number = Some(u32::from_le_bytes(dpayload[6..10].try_into().unwrap()));
            i = dnext;
        } else {
            meta.push("deviations", Meta::str("colvar details record differs"));
        }
    } else {
        meta.push("deviations", Meta::str("colvar details record differs"));
    }
    let refs = all_references(&payload[i..], Some(CLASS_CM_WORKSHEET_VAR_BODY));
    let body_address = refs.first().map(|r| r.0);
    let refs_all = all_references(payload, None);
    meta.set(
        "class_refs",
        Meta::Array(
            refs_all
                .iter()
                .map(|(_, cid, nm)| {
                    Meta::Array(vec![Meta::Int(*cid as i64), Meta::str(nm.clone())])
                })
                .collect(),
        ),
    );
    if refs.is_empty() {
        meta.push(
            "deviations",
            Meta::str("no CmWorksheetVarBody reference"),
        );
    }
    Ok((number, body_address, meta))
}

// ---------------------------------------------------------------- worksheet level

/// Outer `WorksheetData*` stream -> descriptor dict (magic/flags/name/ncols/tail).
pub fn parse_worksheet_descriptor(wdp: &[u8]) -> Meta {
    let Some((ver, payload, _)) = read_record(wdp, 0) else {
        let mut m = Meta::obj();
        m.set("ok", Meta::Bool(false));
        return m;
    };
    let mut out = Meta::obj();
    out.set("ok", Meta::Bool(true));
    out.set("record_version", Meta::Int(ver as i64));
    out.set("size", Meta::Int(wdp.len() as i64));
    let mut i = 12usize;
    if payload.len() >= 12 {
        out.set(
            "magic",
            Meta::Int(u32::from_le_bytes(payload[0..4].try_into().unwrap()) as i64),
        );
        let tag: String = payload[4..8]
            .iter()
            .map(|&b| if b >= 0x80 { '\u{FFFD}' } else { b as char })
            .collect();
        out.set("work_tag", Meta::str(tag));
        out.set(
            "flags",
            Meta::Int(u32::from_le_bytes(payload[8..12].try_into().unwrap()) as i64),
        );
    }
    if let Some((s, ni)) = read_string(payload, i) {
        out.set("path", Meta::str(s));
        i = ni;
    }
    if let Some((s, ni)) = read_string(payload, i) {
        out.set("name", Meta::str(s));
        i = ni;
    }
    for key in ["geometry_record", "display_record"] {
        if let Some((_, rp, rn)) = read_record(payload, i) {
            out.set(&format!("{key}_hex"), Meta::str(hex(rp)));
            i = rn;
        }
    }
    if payload.get(i) == Some(&1) {
        i += 1;
    }
    if i + 4 <= payload.len() {
        out.set(
            "ncols_declared",
            Meta::Int(u32::from_le_bytes(payload[i..i + 4].try_into().unwrap()) as i64),
        );
        i += 4;
    }
    let refs = all_references(payload, Some(CLASS_CM_COLUMN_VAR));
    out.set(
        "column_refs",
        Meta::Array(refs.iter().map(|(k, _, _)| Meta::Int(*k as i64)).collect()),
    );
    out.set("ncols_refs", Meta::Int(refs.len() as i64));
    let tail_len = (payload.len() as i64) - (i as i64) - 28 * (refs.len() as i64);
    out.set("tail_len", Meta::Int(tail_len.max(0)));
    out
}

/// `WorksheetInfo` stream -> rows/cols/versions/timestamps/tail.
///
/// The field chain is parsed as one unit: the first failure records an
/// `error` entry and stops (fields set before the failure stay).
pub fn parse_worksheet_info(info: &[u8]) -> Meta {
    let Some((ver, _payload, nxt)) = read_record(info, 0) else {
        let mut m = Meta::obj();
        m.set("ok", Meta::Bool(false));
        return m;
    };
    let mut out = Meta::obj();
    out.set("ok", Meta::Bool(true));
    out.set("header_version", Meta::Int(ver as i64));
    out.set("header_total", Meta::Int(nxt as i64));
    let mut i = nxt;
    // rows/cols; i += 16; timestamps; i += 8; versions; i += 16 — the first
    // failure records out["error"] and stops.
    'body: {
        let err = |out: &mut Meta, msg: String| {
            out.set("error", Meta::str(msg));
        };
        if i + 8 > info.len() {
            err(&mut out, "more info needed".to_string());
            break 'body;
        }
        let rows = u32::from_le_bytes(info[i..i + 4].try_into().unwrap());
        let cols = u32::from_le_bytes(info[i + 4..i + 8].try_into().unwrap());
        out.set("rows", Meta::Int(rows as i64));
        out.set("cols", Meta::Int(cols as i64));
        i += 16; // rows+cols+8 reserved
        if i + 8 > info.len() {
            err(&mut out, "more info needed".to_string());
            break 'body;
        }
        let t1 = u32::from_le_bytes(info[i..i + 4].try_into().unwrap());
        let t2 = u32::from_le_bytes(info[i + 4..i + 8].try_into().unwrap());
        out.set(
            "timestamps",
            Meta::Array(vec![Meta::Int(t1 as i64), Meta::Int(t2 as i64)]),
        );
        i += 8;
        if i + 16 > info.len() {
            err(&mut out, "more info needed".to_string());
            break 'body;
        }
        let sv = f64::from_le_bytes(info[i..i + 8].try_into().unwrap());
        let fv = f64::from_le_bytes(info[i + 8..i + 16].try_into().unwrap());
        out.set("saved_version", Meta::Float(sv));
        out.set("format_version", Meta::Float(fv));
        i += 16;
    }
    let rest = &info[i.min(info.len())..];
    let mut recs: Vec<Meta> = Vec::new();
    let mut j = 0usize;
    loop {
        match read_record(rest, j) {
            Some((rver, rpayload, rn)) => {
                let field = if rpayload.len() >= 4 {
                    Meta::Int(u32::from_le_bytes(rpayload[0..4].try_into().unwrap()) as i64)
                } else {
                    Meta::Null
                };
                let mut r = Meta::obj();
                r.set("ver", Meta::Int(rver as i64));
                r.set("field", field);
                recs.push(r);
                j = rn;
            }
            None => break,
        }
    }
    out.set("tail_records", Meta::Array(recs));
    if rest.len() >= j + 8 && rest.len() - j == 8 {
        let a = u32::from_le_bytes(rest[j..j + 4].try_into().unwrap());
        let b = u32::from_le_bytes(rest[j + 4..j + 8].try_into().unwrap());
        out.set("tail_final", Meta::Array(vec![Meta::Int(a as i64), Meta::Int(b as i64)]));
        out.set("tail_consumed", Meta::Bool(true));
    } else {
        out.set("tail_final", Meta::Null);
        out.set("tail_consumed", Meta::Bool(j == rest.len()));
    }
    out
}

/// Info-meta keys that map to real Worksheet fields.
pub fn apply_worksheet_info(ws: &mut Worksheet, info: &Meta) {
    let rows = info.get("rows").and_then(meta_as_u64).unwrap_or(0);
    let cols = info.get("cols").and_then(meta_as_u64).unwrap_or(0);
    ws.nrows = rows as usize;
    ws.ncols = cols as usize;
    ws.saved_version = info.get("saved_version").and_then(meta_as_f64);
    ws.format_version = info.get("format_version").and_then(meta_as_f64);
    ws.metadata.set("info", info.clone());
}

pub(crate) fn meta_as_u64(m: &Meta) -> Option<u64> {
    match m {
        Meta::Int(v) if *v >= 0 => Some(*v as u64),
        Meta::UInt(v) => Some(*v),
        _ => None,
    }
}

pub(crate) fn meta_as_f64(m: &Meta) -> Option<f64> {
    match m {
        Meta::Float(v) => Some(*v),
        Meta::Int(v) => Some(*v as f64),
        _ => None,
    }
}

/// Decoded inner CFB -> Worksheet with columns in Shared/Key order, plus the
/// set of object keys consumed as column objects (for shared-object surfacing).
pub fn parse_inner_ex(decoded: &[u8]) -> Result<(Worksheet, std::collections::BTreeSet<u32>)> {
    let mut inner = InnerContainer::new(decoded)?;
    let mut ws = Worksheet::new("");
    let mut consumed = std::collections::BTreeSet::new();
    let order: Vec<u32> = inner.pairs.iter().map(|(k, _)| *k).collect();
    let mut seen = std::collections::BTreeSet::new();
    for key in order {
        if !seen.insert(key) {
            continue;
        }
        let Ok(blob) = inner.object_data(key) else {
            continue;
        };
        let blob = blob.to_vec();
        if all_references(&blob, Some(CLASS_CM_WORKSHEET_VAR_BODY)).is_empty() {
            continue; // not a column object
        }
        // RecordError from parse_column_var and parse_column_body propagates
        // (only object_data failures are swallowed).
        let (number, body_address, meta) = parse_column_var(&blob)?;
        let Some(body_address) = body_address else { continue };
        let Ok(body_blob) = inner.object_data(body_address) else {
            continue;
        };
        let body_blob = body_blob.to_vec();
        let mut col = parse_column_body(&body_blob)?;
        consumed.insert(key);
        consumed.insert(body_address);
        col.number = number.unwrap_or(0);
        col.metadata.set("column_var", meta);
        ws.columns.push(col);
    }
    ws.nrows = ws.columns.iter().map(|c| c.values.len()).max().unwrap_or(0);
    ws.ncols = ws.columns.len();
    Ok((ws, consumed))
}

/// Decoded inner CFB -> Worksheet with columns in Shared/Key order.
///
/// (The outer descriptor order, when available, is applied by the caller —
/// `data::read_file`.)
pub fn parse_inner(decoded: &[u8]) -> Result<Worksheet> {
    parse_inner_ex(decoded).map(|(ws, _)| ws)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_roundtrip() {
        // [u64 size][u32 ver][payload]
        let mut b = vec![21u8, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0];
        b.extend_from_slice(b"012345678");
        let r = read_record(&b, 0).unwrap();
        assert_eq!(r.0, 7);
        assert_eq!(r.1, b"012345678");
        assert_eq!(r.2, 21);
        // size < 12 rejected
        assert!(read_record(&[8, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0], 0).is_none());
        // size overrun rejected
        assert!(read_record(&[99, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0], 0).is_none());
    }

    #[test]
    fn string_roundtrip() {
        // v1 record: [u64 size][u32 1][u32 count][count x UTF-16LE]
        let mut b = 22u64.to_le_bytes().to_vec();
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&3u32.to_le_bytes());
        b.extend_from_slice(&[0x61, 0, 0x62, 0, 0x63, 0]);
        let s = read_string(&b, 0).unwrap();
        assert_eq!(s, ("abc".to_string(), 22));
        // count mismatch -> None
        let mut b2 = 22u64.to_le_bytes().to_vec();
        b2.extend_from_slice(&1u32.to_le_bytes());
        b2.extend_from_slice(&4u32.to_le_bytes());
        b2.extend_from_slice(&[0x61, 0, 0x62, 0, 0x63, 0]);
        assert!(read_string(&b2, 0).is_none());
        // lone surrogate -> None (strict UTF-16)
        let mut b3 = 18u64.to_le_bytes().to_vec();
        b3.extend_from_slice(&1u32.to_le_bytes());
        b3.extend_from_slice(&1u32.to_le_bytes());
        b3.extend_from_slice(&[0x00, 0xD8]); // high surrogate alone
        assert!(read_string(&b3, 0).is_none());
    }

    #[test]
    fn reference_variants() {
        // modern: nlen includes the NUL terminator
        let mut b = b"ADDR".to_vec();
        b.extend_from_slice(&0x1234u32.to_le_bytes());
        b.extend_from_slice(&437u32.to_le_bytes());
        b.extend_from_slice(&19u32.to_le_bytes()); // "CmWorksheetVarBody" (18) + NUL
        b.extend_from_slice(b"CmWorksheetVarBody\0");
        let r = read_reference(&b, 0).unwrap();
        assert_eq!(r.0, 0x1234);
        assert_eq!(r.1, 437);
        assert_eq!(r.2, "CmWorksheetVarBody");
        assert_eq!(r.3, b.len());
        // legacy (Olym-era): nlen = name length, NO NUL byte
        let mut b2 = b"ADDR".to_vec();
        b2.extend_from_slice(&0x5678u32.to_le_bytes());
        b2.extend_from_slice(&437u32.to_le_bytes());
        b2.extend_from_slice(&18u32.to_le_bytes()); // name length, NO NUL byte
        b2.extend_from_slice(b"CmWorksheetVarBody");
        let r2 = read_reference(&b2, 0).unwrap();
        assert_eq!(r2.0, 0x5678);
        assert_eq!(r2.1, 437);
        assert_eq!(r2.2, "CmWorksheetVarBody");
        assert_eq!(r2.3, b2.len());
        // non-ascii name rejected (strict ASCII)
        let mut b3 = b"ADDR".to_vec();
        b3.extend_from_slice(&1u32.to_le_bytes());
        b3.extend_from_slice(&437u32.to_le_bytes());
        b3.extend_from_slice(&3u32.to_le_bytes());
        b3.extend_from_slice(&[0xC3, 0xA9, 0]);
        assert!(read_reference(&b3, 0).is_none());
    }

    #[test]
    fn missing_sentinel_is_missing() {
        let vals = vec![1.0, MISSING_SENTINEL, 2.5];
        let cells = numeric_cells(vals);
        assert_eq!(cells[0], Cell::Num(1.0));
        assert_eq!(cells[1], Cell::Missing);
        assert_eq!(cells[2], Cell::Num(2.5));
    }

    #[test]
    fn all_references_scans_leniently() {
        let mut b = b"xxADDRxxxx".to_vec(); // unparsable ref -> skipped
        b.extend_from_slice(b"ADDR");
        b.extend_from_slice(&9u32.to_le_bytes());
        b.extend_from_slice(&434u32.to_le_bytes());
        b.extend_from_slice(&2u32.to_le_bytes());
        b.extend_from_slice(b"Cm\0");
        let refs = all_references(&b, None);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0], (9, 434, "Cm".to_string()));
        let refs434 = all_references(&b, Some(434));
        assert_eq!(refs434.len(), 1);
        let refs999 = all_references(&b, Some(999));
        assert!(refs999.is_empty());
    }
}
