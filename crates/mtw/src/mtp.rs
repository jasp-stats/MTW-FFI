//! Minitab Portable Worksheet (MTP) text-format parser.
//!
//! MTP is a plain cp1252 text object model (P1.1 layout, as written by
//! Minitab Rel 14.2–15). This parser covers the full layout as written in
//! practice, including pieces not covered by public documentation:
//!
//! * Every line is EXACTLY 80 chars. Record headers and text data lines end
//!   with `.` in column 80; numeric data lines are exactly 5x16 = 80 chars
//!   with no dot. A partial final data line is padded with spaces to 79 chars
//!   + `.`.
//! * Record header: `%` + `%7d(type)` + `%7d(cnum)` + `%7d(len)` + `%7d(dtype)`
//!   + `' '` + name, space-padded to 79 + `.`.
//! * Numeric data: 5 fields per line, each 16 chars (`%16.9E`-style Fortran
//!   E-notation with a leading space / minus sign).
//! * Text columns: `dtype` is NEGATIVE and its absolute value is the column's
//!   text width `w`; values are written as fields of `w+1` chars,
//!   `npl = 80 / (w+1)` per line.
//! * Types: 3 = column (dtype 0 = numeric, dtype < 0 = text), 2 = constant,
//!   4 = matrix (len entries, dtype = number of columns), 100/101/102 =
//!   trailing metadata records (all-zero fields, no data lines observed).
//! * Text encoding = cp1252 (Windows ANSI; verified: é è É à ê ô « » all
//!   decode correctly, cp850/cp437 do not).
//!
//! IMPORTANT LAYOUT INVARIANT: the format is BYTE-oriented (cp1252 = 1 byte
//! per char). All line/field arithmetic (the 80-char rule, field widths,
//! padding) is done in BYTES here; values are decoded to Unicode strings only
//! at the cell level. The round-trip serializer re-encodes cp1252 and must
//! reproduce the input byte-exactly.
//!
//! The R `foreign::read.mtp` parser (GPL, prior art per the notes) only
//! handles numeric records; this parser adds text columns, constants and
//! matrices. Anything unparseable is captured as a deviation, never guessed.

use crate::csvw::python_repr;
use crate::error::{MtwError, Result};
use crate::meta::Meta;
use crate::records::{Cell, Column, ColumnKind, Worksheet};

/// Decode cp1252 (Windows ANSI) bytes to a String.
pub fn cp1252_to_string(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| cp1252_char(b)).collect()
}

fn cp1252_char(b: u8) -> char {
    match b {
        0x80 => '\u{20AC}', // €
        0x82 => '\u{201A}', // ‚
        0x83 => '\u{0192}', // ƒ
        0x84 => '\u{201E}', // „
        0x85 => '\u{2026}', // …
        0x86 => '\u{2020}', // †
        0x87 => '\u{2021}', // ‡
        0x88 => '\u{02C6}', // ˆ
        0x89 => '\u{2030}', // ‰
        0x8A => '\u{0160}', // Š
        0x8B => '\u{2039}', // ‹
        0x8C => '\u{0152}', // Œ
        0x8E => '\u{017D}', // Ž
        0x91 => '\u{2018}', // '
        0x92 => '\u{2019}', // '
        0x93 => '\u{201C}', // "
        0x94 => '\u{201D}', // "
        0x95 => '\u{2022}', // •
        0x96 => '\u{2013}', // –
        0x97 => '\u{2014}', // —
        0x98 => '\u{02DC}', // ˜
        0x99 => '\u{2122}', // ™
        0x9A => '\u{0161}', // š
        0x9B => '\u{203A}', // ›
        0x9C => '\u{0153}', // œ
        0x9E => '\u{017E}', // ž
        0x9F => '\u{0178}', // Ÿ
        b => b as char,
    }
}

/// Encode a String back to cp1252 (inverse of [`cp1252_to_string`]); chars
/// outside cp1252 become `?`.
pub fn string_to_cp1252(s: &str) -> Vec<u8> {
    s.chars()
        .map(|c| match c {
            '\u{20AC}' => 0x80,
            '\u{201A}' => 0x82,
            '\u{0192}' => 0x83,
            '\u{201E}' => 0x84,
            '\u{2026}' => 0x85,
            '\u{2020}' => 0x86,
            '\u{2021}' => 0x87,
            '\u{02C6}' => 0x88,
            '\u{2030}' => 0x89,
            '\u{0160}' => 0x8A,
            '\u{2039}' => 0x8B,
            '\u{0152}' => 0x8C,
            '\u{017D}' => 0x8E,
            '\u{2018}' => 0x91,
            '\u{2019}' => 0x92,
            '\u{201C}' => 0x93,
            '\u{201D}' => 0x94,
            '\u{2022}' => 0x95,
            '\u{2013}' => 0x96,
            '\u{2014}' => 0x97,
            '\u{02DC}' => 0x98,
            '\u{2122}' => 0x99,
            '\u{0161}' => 0x9A,
            '\u{203A}' => 0x9B,
            '\u{0153}' => 0x9C,
            '\u{017E}' => 0x9E,
            '\u{0178}' => 0x9F,
            c if (c as u32) < 0x100 => c as u8,
            _ => b'?',
        })
        .collect()
}

/// Parsed MTP header line.
#[derive(Debug, Clone)]
pub struct MtpHeader {
    /// Portable format version, e.g. "P1.1".
    pub format_version: String,
    /// Year written (4 digits) when parsable.
    pub year: Option<u32>,
    /// Unknown numeric field after the year (522/727 observed).
    pub unknown_number: Option<u32>,
    /// Release string, e.g. "Release 9.1" / "Rel 15.0".
    pub release: String,
    /// Raw 79-byte line payload (without the trailing dot).
    pub raw: Vec<u8>,
}

/// One MTP column (type 3).
#[derive(Debug, Clone)]
pub struct MtpColumn {
    pub cnum: u32,
    pub name: String,
    /// 0 = numeric; negative dtype = text with width -dtype.
    pub dtype: i32,
    pub values: Vec<Cell>,
}

/// One MTP constant (type 2).
#[derive(Debug, Clone)]
pub struct MtpConstant {
    pub cnum: u32,
    pub name: String,
    pub values: Vec<Cell>,
}

/// One MTP matrix (type 4): `len` entries, `dtype` = number of columns.
#[derive(Debug, Clone)]
pub struct MtpMatrix {
    pub cnum: u32,
    pub name: String,
    pub ncols: i32,
    pub values: Vec<Cell>,
}

/// A raw record we do not interpret (e.g. types 100/101/102).
#[derive(Debug, Clone)]
pub struct MtpRawRecord {
    pub rtype: i32,
    pub cnum: i32,
    pub len: i32,
    pub dtype: i32,
    pub name: String,
    /// Raw data lines (80 bytes each, cp1252-undecoded).
    pub data_lines: Vec<Vec<u8>>,
}

/// Parsed MTP file.
#[derive(Debug, Clone)]
pub struct MtpFile {
    pub header: MtpHeader,
    /// Columns in file order (cnum order for well-formed files).
    pub columns: Vec<MtpColumn>,
    pub constants: Vec<MtpConstant>,
    pub matrices: Vec<MtpMatrix>,
    pub raw_records: Vec<MtpRawRecord>,
    pub deviations: Vec<String>,
    /// Original line-ending style (the Rel-15.0 writer emits CRLF); kept so
    /// the round-trip serializer reproduces the input byte-exactly.
    pub crlf: bool,
}

/// The fixed header prefix of an MTP file (also used for detection).
pub const MTP_HEADER_PREFIX: &[u8] = b"Minitab Portable Worksheet ";

/// Parse MTP text (bytes; cp1252-decoded at the value level).
pub fn parse(bytes: &[u8]) -> Result<MtpFile> {
    let crlf = bytes.windows(2).any(|w| w == b"\r\n");
    // split into lines (byte level), strip trailing \r
    let mut lines: Vec<&[u8]> = bytes.split(|&b| b == b'\n').collect();
    if lines.last() == Some(&&[][..]) {
        lines.pop();
    }
    for l in lines.iter_mut() {
        if l.last() == Some(&b'\r') {
            *l = &l[..l.len() - 1];
        }
    }
    if lines.is_empty() {
        return Err(MtwError::Mtp("empty file".into()));
    }

    // ---- header line
    let hdr = lines[0];
    if !hdr.starts_with(MTP_HEADER_PREFIX) {
        return Err(MtwError::Mtp(format!(
            "not an MTP file (missing {:?} header)",
            String::from_utf8_lossy(MTP_HEADER_PREFIX)
        )));
    }
    let mut header = MtpHeader {
        format_version: String::new(),
        year: None,
        unknown_number: None,
        release: String::new(),
        raw: hdr.get(..hdr.len().min(79)).unwrap_or(hdr).to_vec(),
    };
    let rest_text = cp1252_to_string(&hdr[MTP_HEADER_PREFIX.len()..]);
    let tokens: Vec<&str> = rest_text.split_whitespace().collect();
    // tokens: [P1.1, year, number, release words...]
    if let Some(t0) = tokens.first() {
        header.format_version = t0.to_string();
    }
    for t in &tokens[1..] {
        if header.year.is_none() && t.len() == 4 && t.bytes().all(|b| b.is_ascii_digit()) {
            header.year = t.parse().ok();
        } else if header.year.is_some()
            && header.unknown_number.is_none()
            && t.bytes().all(|b| b.is_ascii_digit())
        {
            header.unknown_number = t.parse().ok();
        } else if header.year.is_some() {
            if !header.release.is_empty() {
                header.release.push(' ');
            }
            header.release.push_str(t);
        }
    }

    let mut out = MtpFile {
        header,
        columns: Vec::new(),
        constants: Vec::new(),
        matrices: Vec::new(),
        raw_records: Vec::new(),
        deviations: Vec::new(),
        crlf,
    };

    let mut i = 1usize;
    while i < lines.len() {
        let line = lines[i];
        if !line.starts_with(b"%") {
            out.deviations.push(format!(
                "line {i}: expected a record header, got {:?}",
                String::from_utf8_lossy(line)
            ));
            i += 1;
            continue;
        }
        let (t, cnum, len, dtype, name) = parse_record_header(line, i, &mut out.deviations);
        // collect data lines until the next '%'
        let mut j = i + 1;
        let mut data: Vec<&[u8]> = Vec::new();
        while j < lines.len() && !lines[j].starts_with(b"%") {
            data.push(lines[j]);
            j += 1;
        }
        match t {
            3 => {
                let mut col = MtpColumn {
                    cnum: cnum.max(0) as u32,
                    name,
                    dtype,
                    values: Vec::new(),
                };
                if dtype < 0 {
                    parse_text_data(&mut col.values, &data, -dtype, len, &mut out.deviations);
                } else {
                    if dtype != 0 {
                        out.deviations.push(format!(
                            "column C{cnum}: unexpected dtype {dtype} (treated as numeric)"
                        ));
                    }
                    parse_numeric_data(
                        &mut col.values,
                        &data,
                        len,
                        &mut out.deviations,
                        &format!("column C{cnum}"),
                    );
                }
                out.columns.push(col);
            }
            2 => {
                let mut values = Vec::new();
                parse_numeric_data(
                    &mut values,
                    &data,
                    len,
                    &mut out.deviations,
                    &format!("constant {name:?}"),
                );
                out.constants.push(MtpConstant {
                    cnum: cnum.max(0) as u32,
                    name,
                    values,
                });
            }
            4 => {
                let mut values = Vec::new();
                parse_numeric_data(
                    &mut values,
                    &data,
                    len,
                    &mut out.deviations,
                    &format!("matrix {name:?}"),
                );
                if dtype <= 0 {
                    out.deviations.push(format!(
                        "matrix {name:?}: dtype {dtype} is not a positive column count"
                    ));
                }
                out.matrices.push(MtpMatrix {
                    cnum: cnum.max(0) as u32,
                    name,
                    ncols: dtype,
                    values,
                });
            }
            _ => {
                out.raw_records.push(MtpRawRecord {
                    rtype: t,
                    cnum,
                    len,
                    dtype,
                    name,
                    data_lines: data.iter().map(|s| s.to_vec()).collect(),
                });
            }
        }
        i = j;
    }
    Ok(out)
}

/// Parse one record header line -> `(type, cnum, len, dtype, name)`.
///
/// Fixed-width fields: `%` at byte 0, four `%7d` fields at bytes 1..29,
/// `' '` at byte 29, name bytes 30..79 (space-padded). Falls back to
/// whitespace splitting for deviating writers.
fn parse_record_header(
    line: &[u8],
    lineno: usize,
    dev: &mut Vec<String>,
) -> (i32, i32, i32, i32, String) {
    if line.len() >= 80 {
        let f = |k: usize| -> Option<i32> {
            let s = std::str::from_utf8(&line[1 + k * 7..1 + k * 7 + 7]).ok()?;
            s.trim().parse::<i32>().ok()
        };
        if let (Some(t), Some(c), Some(l), Some(d)) = (f(0), f(1), f(2), f(3)) {
            if line[29] == b' ' {
                let name = cp1252_to_string(&line[30..79]);
                return (t, c, l, d, name.trim_end().to_string());
            }
        }
    }
    // fallback: whitespace split (tolerates deviating writers)
    dev.push(format!("line {lineno}: record header deviates from %7d layout"));
    let text = cp1252_to_string(&line[1..line.len().min(79)]);
    let toks: Vec<&str> = text.split_whitespace().collect();
    let g = |k: usize| toks.get(k).and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
    let name = toks.get(4).copied().unwrap_or("").to_string();
    (g(0), g(1), g(2), g(3), name)
}

/// Numeric data: 5 fields of 16 bytes per line.
fn parse_numeric_data(
    out: &mut Vec<Cell>,
    data: &[&[u8]],
    len: i32,
    dev: &mut Vec<String>,
    what: &str,
) {
    let mut remaining = len;
    for (li, line) in data.iter().enumerate() {
        if remaining <= 0 {
            dev.push(format!("{what}: {len} values but extra data line {li}"));
            break;
        }
        for slot in 0..5 {
            if remaining <= 0 {
                break;
            }
            let start = slot * 16;
            if start + 16 > line.len() {
                dev.push(format!("{what}: data line {li} too short for field {slot}"));
                out.push(Cell::Missing);
                remaining -= 1;
                continue;
            }
            let field = String::from_utf8_lossy(&line[start..start + 16]);
            let field = field.trim();
            match field.parse::<f64>() {
                Ok(v) => out.push(Cell::Num(v)),
                Err(_) => {
                    if !field.is_empty() {
                        dev.push(format!(
                            "{what}: unparsable numeric field {field:?} (line {li}, slot {slot})"
                        ));
                    }
                    out.push(Cell::Missing);
                }
            }
            remaining -= 1;
        }
    }
    if remaining > 0 {
        dev.push(format!("{what}: {remaining} values missing from data lines"));
        for _ in 0..remaining {
            out.push(Cell::Missing);
        }
    }
}

/// Text data: fields of `w+1` BYTES, `npl = 80 / (w+1)` per line.
fn parse_text_data(out: &mut Vec<Cell>, data: &[&[u8]], w: i32, len: i32, dev: &mut Vec<String>) {
    let fw = (w + 1) as usize;
    if fw == 0 || fw > 80 {
        dev.push(format!("text column: width {w} out of range"));
        return;
    }
    let npl = 80 / fw;
    let mut remaining = len;
    for (li, line) in data.iter().enumerate() {
        if remaining <= 0 {
            dev.push(format!("text column: {len} values but extra data line {li}"));
            break;
        }
        for slot in 0..npl {
            if remaining <= 0 {
                break;
            }
            let start = slot * fw;
            let field: &[u8] = if start + fw <= line.len() {
                &line[start..start + fw]
            } else {
                // partial trailing field: value occupies the rest of the line
                &line[start.min(line.len())..]
            };
            // values are left-justified in the field; trailing pad spaces are
            // writer padding (a value with meaningful trailing spaces cannot
            // be distinguished — documented limitation).
            let text = cp1252_to_string(field);
            out.push(Cell::Text(text.trim_end_matches(' ').to_string()));
            remaining -= 1;
        }
    }
    if remaining > 0 {
        dev.push(format!("text column: {remaining} values missing from data lines"));
        for _ in 0..remaining {
            out.push(Cell::Missing);
        }
    }
}

impl MtpFile {
    /// Convert to a [`Worksheet`] (columns only; constants/matrices/raw
    /// records land in the metadata as raw objects).
    pub fn to_worksheet(&self) -> Worksheet {
        let mut ws = Worksheet::new("");
        let mut shared = Vec::new();
        for c in &self.columns {
            let mut col = Column::new();
            col.number = c.cnum;
            col.name = c.name.clone();
            col.kind = if c.dtype < 0 {
                ColumnKind::Text
            } else {
                ColumnKind::Numeric
            };
            col.values = c.values.clone();
            col.nrows = c.values.len();
            col.column_type = Some(if c.dtype < 0 { 3 } else { 1 });
            col.blocks = 1; // single logical value store (MTP has no block layer)
            col.metadata.set("mtp_dtype", Meta::Int(c.dtype as i64));
            if c.dtype < 0 {
                col.metadata.set("text_width", Meta::Int((-c.dtype) as i64));
            }
            ws.columns.push(col);
        }
        for k in &self.constants {
            let mut m = Meta::obj();
            m.set("kind", Meta::str("constant"));
            m.set("cnum", Meta::Int(k.cnum as i64));
            m.set("name", Meta::str(k.name.clone()));
            m.set(
                "values",
                Meta::Array(k.values.iter().map(cell_meta).collect()),
            );
            shared.push(m);
        }
        for mx in &self.matrices {
            let mut m = Meta::obj();
            m.set("kind", Meta::str("matrix"));
            m.set("cnum", Meta::Int(mx.cnum as i64));
            m.set("name", Meta::str(mx.name.clone()));
            m.set("ncols", Meta::Int(mx.ncols as i64));
            m.set(
                "values",
                Meta::Array(mx.values.iter().map(cell_meta).collect()),
            );
            shared.push(m);
        }
        for r in &self.raw_records {
            let mut m = Meta::obj();
            m.set("kind", Meta::str("raw_record"));
            m.set("type", Meta::Int(r.rtype as i64));
            m.set("cnum", Meta::Int(r.cnum as i64));
            m.set("len", Meta::Int(r.len as i64));
            m.set("dtype", Meta::Int(r.dtype as i64));
            m.set("name", Meta::str(r.name.clone()));
            m.set(
                "data_lines",
                Meta::Array(
                    r.data_lines
                        .iter()
                        .map(|s| Meta::str(String::from_utf8_lossy(s)))
                        .collect(),
                ),
            );
            shared.push(m);
        }
        if !shared.is_empty() {
            ws.metadata.set("objects", Meta::Array(shared));
        }
        let mut hm = Meta::obj();
        hm.set("format_version", Meta::str(self.header.format_version.clone()));
        hm.set(
            "year",
            self.header.year.map(|v| Meta::Int(v as i64)).unwrap_or(Meta::Null),
        );
        hm.set(
            "unknown_number",
            self.header
                .unknown_number
                .map(|v| Meta::Int(v as i64))
                .unwrap_or(Meta::Null),
        );
        hm.set("release", Meta::str(self.header.release.clone()));
        hm.set("raw", Meta::str(String::from_utf8_lossy(&self.header.raw)));
        ws.metadata.set("mtp_header", hm);
        ws.metadata.set(
            "deviations",
            Meta::Array(self.deviations.iter().map(|s| Meta::str(s.clone())).collect()),
        );
        ws.nrows = ws.columns.iter().map(|c| c.values.len()).max().unwrap_or(0);
        ws.ncols = ws.columns.len();
        ws
    }
}

fn cell_meta(c: &Cell) -> Meta {
    match c {
        Cell::Missing => Meta::Null,
        Cell::Num(v) => Meta::Str(python_repr(*v)),
        Cell::Text(s) => Meta::Str(s.clone()),
    }
}

/// Re-serialize an MTP file back to canonical 80-column text (byte-exact
/// round-trip validated on the corpus; header + line endings preserved).
pub fn serialize(m: &MtpFile) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    out.extend_from_slice(&pad_dot(&m.header.raw));
    out.push(b'\n');

    let emit_numeric = |values: &[Cell], out: &mut Vec<u8>| {
        let nums: Vec<Vec<u8>> = values
            .iter()
            .map(|c| match c {
                Cell::Num(v) => format_e16(*v).into_bytes(),
                Cell::Missing => vec![b' '; 16],
                Cell::Text(s) => {
                    let mut b = string_to_cp1252(s);
                    b.resize(16, b' ');
                    b
                }
            })
            .collect();
        for chunk in nums.chunks(5) {
            let mut line: Vec<u8> = Vec::new();
            for f in chunk {
                line.extend_from_slice(f);
            }
            if chunk.len() == 5 {
                // full line: exactly 80 bytes, no dot
            } else {
                line = pad_dot(&line);
            }
            out.extend_from_slice(&line);
            out.push(b'\n');
        }
    };

    for c in &m.columns {
        let hdr = format!(
            "%{:7}{:7}{:7}{:7} ",
            3,
            c.cnum,
            c.values.len(),
            c.dtype
        );
        let mut line = hdr.into_bytes();
        line.extend_from_slice(&string_to_cp1252(&c.name));
        out.extend_from_slice(&pad_dot(&line));
        out.push(b'\n');
        if c.dtype < 0 {
            let fw = (-c.dtype + 1) as usize;
            let npl = 80 / fw;
            let vals: Vec<Vec<u8>> = c
                .values
                .iter()
                .map(|v| {
                    let mut b = match v {
                        Cell::Text(s) => string_to_cp1252(s),
                        _ => vec![],
                    };
                    b.resize(fw, b' ');
                    b
                })
                .collect();
            for chunk in vals.chunks(npl.max(1)) {
                let mut line: Vec<u8> = Vec::new();
                for f in chunk {
                    line.extend_from_slice(f);
                }
                if chunk.len() == npl && line.len() == 80 {
                    // full line, no dot
                } else {
                    line = pad_dot(&line);
                }
                out.extend_from_slice(&line);
                out.push(b'\n');
            }
        } else {
            emit_numeric(&c.values, &mut out);
        }
    }
    for k in &m.constants {
        let hdr = format!("%{:7}{:7}{:7}{:7} ", 2, k.cnum, k.values.len(), 0);
        let mut line = hdr.into_bytes();
        line.extend_from_slice(&string_to_cp1252(&k.name));
        out.extend_from_slice(&pad_dot(&line));
        out.push(b'\n');
        emit_numeric(&k.values, &mut out);
    }
    for mx in &m.matrices {
        let hdr = format!(
            "%{:7}{:7}{:7}{:7} ",
            4,
            mx.cnum,
            mx.values.len(),
            mx.ncols
        );
        let mut line = hdr.into_bytes();
        line.extend_from_slice(&string_to_cp1252(&mx.name));
        out.extend_from_slice(&pad_dot(&line));
        out.push(b'\n');
        emit_numeric(&mx.values, &mut out);
    }
    for r in &m.raw_records {
        let hdr = format!("%{:7}{:7}{:7}{:7} ", r.rtype, r.cnum, r.len, r.dtype);
        let mut line = hdr.into_bytes();
        line.extend_from_slice(&string_to_cp1252(&r.name));
        out.extend_from_slice(&pad_dot(&line));
        out.push(b'\n');
        for dl in &r.data_lines {
            out.extend_from_slice(&pad_dot(dl));
            out.push(b'\n');
        }
    }
    if m.crlf {
        out = {
            let mut o = Vec::with_capacity(out.len());
            for &b in &out {
                if b == b'\n' {
                    o.push(b'\r');
                }
                o.push(b);
            }
            o
        };
    }
    out
}

/// `%16.9E`-style Fortran field matching the writer's layout (exponent always
/// signed with >= 2 digits, e.g. ` 7.500000000E-01`); exactly 16 ASCII bytes.
fn format_e16(v: f64) -> String {
    let s = format!("{v:.9E}"); // "7.500000000E-1" style (1-digit exponent)
    let (mant, exp) = s.split_once('E').unwrap_or((s.as_str(), "0"));
    let (sign, mag) = match exp.strip_prefix('-') {
        Some(m) => ('-', m),
        None => ('+', exp),
    };
    let mag: u32 = mag.parse().unwrap_or(0);
    let mut field = format!("{mant}E{sign}{mag:02}");
    if field.len() < 16 {
        field = format!(" {field}");
    }
    if field.len() < 16 {
        field = format!("{field:>16}");
    }
    field
}

/// Pad a byte line with spaces to 79 and append the `.` terminator.
fn pad_dot(line: &[u8]) -> Vec<u8> {
    let mut s = line.to_vec();
    while s.len() < 79 {
        s.push(b' ');
    }
    s.truncate(79);
    s.push(b'.');
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cp1252_roundtrip() {
        let s = "café Éàêô«»; 100°";
        let b = string_to_cp1252(s);
        assert_eq!(cp1252_to_string(&b), s);
        assert_eq!(b.len(), s.chars().count());
    }

    #[test]
    fn format_e16_layout() {
        assert_eq!(format_e16(3.14), " 3.140000000E+00");
        assert_eq!(format_e16(-3.14), "-3.140000000E+00");
        assert_eq!(format_e16(0.75), " 7.500000000E-01");
        assert_eq!(format_e16(1e100), "1.000000000E+100");
    }

    /// Corpus-dependent test (run when the repository is present):
    /// MTP parse -> serialize round-trip must be byte-exact on all real MTPs.
    #[test]
    #[ignore = "corpus test; run explicitly (ve32 group F)"]
    fn mtp_roundtrip_corpus() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/corpus/extracted_french");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            eprintln!("corpus dir absent, skipping: {}", dir.display());
            return;
        };
        let mut files: Vec<_> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.extension()
                    .map(|e| e.eq_ignore_ascii_case("mtp"))
                    .unwrap_or(false)
            })
            .collect();
        files.sort();
        assert!(!files.is_empty(), "no MTP files found");
        let mut bad = 0;
        for f in &files {
            let bytes = std::fs::read(f).unwrap();
            match crate::mtp::parse(&bytes) {
                Ok(m) => {
                    let ser = crate::mtp::serialize(&m);
                    if ser != bytes {
                        bad += 1;
                        eprintln!("ROUNDTRIP MISMATCH: {}", f.display());
                        eprintln!("  len got {} want {}", ser.len(), bytes.len());
                        let n = ser.len().min(bytes.len());
                        for i in 0..n {
                            if ser[i] != bytes[i] {
                                let ca = String::from_utf8_lossy(
                                    &ser[i.saturating_sub(30)..(i + 30).min(ser.len())],
                                );
                                let cb = String::from_utf8_lossy(
                                    &bytes[i.saturating_sub(30)..(i + 30).min(bytes.len())],
                                );
                                eprintln!("  first diff at byte {i}: got {ca:?} want {cb:?}");
                                break;
                            }
                        }
                    }
                }
                Err(e) => {
                    bad += 1;
                    eprintln!("PARSE FAIL {}: {e}", f.display());
                }
            }
        }
        assert_eq!(bad, 0, "{bad} MTP round-trip failures");
    }
}
