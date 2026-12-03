//! Legacy (MTB12/MTB13-era) Minitab `.MTW` `Worksheet` stream decoder.
//!
//! Always compiled in: both file eras are part of the uniform reader surface.
//!
//! The stream is uncompressed inside the OLE2 container; everything is
//! little-endian and NOT aligned (f64s can start at odd offsets).

use crate::error::{MtwError, Result};
use crate::meta::Meta;
use crate::records::{Cell, Worksheet};

/// Minitab's legacy missing-value sentinel (exact f64).
pub const MISSING: f64 = 1.23456e30;

/// Parsed fixed header (0x00-0x50) + name + settings marker info.
#[derive(Debug, Clone, Default)]
pub struct LegacyHeader {
    pub format_version: u32,
    pub fixed_header_size: u32,
    pub field_0x08: u32,
    pub field_0x0c: u32,
    pub release_tag: String,
    pub platform_tag: String,
    pub timestamp_unix: u32,
    pub field_0x24: u32,
    pub field_0x28: u32,
    pub field_0x2c: u32,
    pub n_columns: u32,
    pub n_rows: u32,
    pub n_cells: u32,
    pub field_0x3c: u32,
    pub field_0x40: u32,
    pub field_0x44: u32,
    /// == 28 + len(file_name) on all 7 samples (verified relation).
    pub field_0x48: u32,
    pub field_0x4c: u32,
    pub file_name: String,
    /// Release-derived (12 or 13).
    pub mtb_release: u32,
    pub settings_subver: Option<u32>,
    /// Byte offset of the `[7][subver][12][1]` settings marker.
    pub settings_marker_at: usize,
}

/// One legacy column record.
#[derive(Debug, Clone)]
pub struct LegacyColumn {
    pub record_tag: u32,
    pub record_size: u32,
    pub header_size: u32,
    pub column_number: u32,
    /// 1 = numeric, 2 = text, 0 = empty.
    pub kind: u32,
    pub value_bytes: u32,
    pub n_rows: u32,
    pub pre7: u32,
    pub n_rows_2: u32,
    pub n_missing: u32,
    pub pre10: u32,
    pub pre11: u32,
    pub pre12: u32,
    pub pre13: u32,
    pub pre14: u32,
    pub name: String,
    /// Storage class from the metadata block (1 = double, 3 = string, 0 = empty).
    pub storage_class: u32,
    /// Display width, whole chars.
    pub width_chars: u16,
    /// numeric: format code; text: storage string width.
    pub code_or_strw: u16,
    pub width_chars_2: u16,
    pub flag_18: u16,
    pub fmt_decimals: Option<u16>,
    pub fmt_int_digits: Option<u16>,
    pub width_exact: Option<f64>,
    pub values: Vec<Cell>,
    /// Structural anomalies captured during the parse.
    pub anomalies: Vec<String>,
}

/// Decoded legacy worksheet.
#[derive(Debug, Clone)]
pub struct LegacyWorksheet {
    pub header: LegacyHeader,
    /// Used columns only (kind 1/2).
    pub columns: Vec<LegacyColumn>,
    pub empty_column_records: usize,
    pub n_column_records: usize,
    pub data_rows: usize,
    /// Set when the header n_rows disagrees with the column records (stale
    /// high-water mark, e.g. greenhill/poverty: exactly 2x).
    pub rows_note: Option<String>,
    pub fully_consumed: bool,
    pub stream_size: usize,
}

struct Cur<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cur<'a> {
    fn u32(&mut self) -> Result<u32> {
        if self.pos + 4 > self.data.len() {
            return Err(MtwError::Legacy("truncated stream (u32)".into()));
        }
        let v = u32::from_le_bytes(self.data[self.pos..self.pos + 4].try_into().unwrap());
        self.pos += 4;
        Ok(v)
    }
    fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.pos + n > self.data.len() {
            return Err(MtwError::Legacy("truncated stream (bytes)".into()));
        }
        let s = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
}

/// Latin-1 decode.
fn latin1(b: &[u8]) -> String {
    b.iter().map(|&c| c as char).collect()
}

fn parse_header(data: &[u8]) -> Result<LegacyHeader> {
    let mut c = Cur { data, pos: 0 };
    let mut hdr = LegacyHeader::default();
    hdr.format_version = c.u32()?;
    hdr.fixed_header_size = c.u32()?;
    hdr.field_0x08 = c.u32()?;
    hdr.field_0x0c = c.u32()?;
    let tag = c.bytes(16)?;
    let strip = |b: &[u8]| -> String {
        let s: String = b.iter().map(|&x| x as char).collect();
        s.trim_end().to_string()
    };
    hdr.release_tag = strip(&tag[..8]);
    hdr.platform_tag = strip(&tag[8..16]);
    hdr.timestamp_unix = c.u32()?;
    hdr.field_0x24 = c.u32()?;
    hdr.field_0x28 = c.u32()?;
    hdr.field_0x2c = c.u32()?;
    hdr.n_columns = c.u32()?;
    hdr.n_rows = c.u32()?;
    hdr.n_cells = c.u32()?;
    hdr.field_0x3c = c.u32()?;
    hdr.field_0x40 = c.u32()?;
    hdr.field_0x44 = c.u32()?;
    hdr.field_0x48 = c.u32()?;
    hdr.field_0x4c = c.u32()?;
    let nlen = c.u32()? as usize;
    let name = c.bytes(nlen)?;
    hdr.file_name = latin1(name);
    let mut marker_at = c.pos + 12;
    let marker_ok = marker_at + 16 <= data.len()
        && data[c.pos..marker_at] == [0u8; 12]
        && {
            let a = u32::from_le_bytes(data[marker_at..marker_at + 4].try_into().unwrap());
            let b = u32::from_le_bytes(data[marker_at + 4..marker_at + 8].try_into().unwrap());
            let d = u32::from_le_bytes(data[marker_at + 8..marker_at + 12].try_into().unwrap());
            let e = u32::from_le_bytes(data[marker_at + 12..marker_at + 16].try_into().unwrap());
            a == 7 && (b == 103 || b == 115) && d == 12 && e == 1
        };
    if !marker_ok {
        // fallback: scan for the [7][subver][12][1] marker
        marker_at = c.pos;
        loop {
            if marker_at + 16 > data.len() {
                break;
            }
            let a = u32::from_le_bytes(data[marker_at..marker_at + 4].try_into().unwrap());
            let b = u32::from_le_bytes(data[marker_at + 4..marker_at + 8].try_into().unwrap());
            let d = u32::from_le_bytes(data[marker_at + 8..marker_at + 12].try_into().unwrap());
            let e = u32::from_le_bytes(data[marker_at + 12..marker_at + 16].try_into().unwrap());
            if a == 7 && (b == 103 || b == 115) && d == 12 && e == 1 {
                break;
            }
            marker_at += 1;
        }
    }
    if marker_at + 16 <= data.len() {
        hdr.settings_subver =
            Some(u32::from_le_bytes(data[marker_at + 4..marker_at + 8].try_into().unwrap()));
    }
    hdr.settings_marker_at = marker_at;
    hdr.mtb_release = if hdr.release_tag.starts_with("MTB13") { 13 } else { 12 };
    Ok(hdr)
}

fn find_first_column(data: &[u8], start: usize, n_rows: u32) -> Result<usize> {
    if data.len() < 64 {
        return Err(MtwError::Legacy("stream too short for a column record".into()));
    }
    for off in start..data.len() - 64 {
        if u32::from_le_bytes(data[off..off + 4].try_into().unwrap()) != 3 {
            continue;
        }
        let recsize = u32::from_le_bytes(data[off + 4..off + 8].try_into().unwrap());
        let hdrsize = u32::from_le_bytes(data[off + 8..off + 12].try_into().unwrap());
        let colno = u32::from_le_bytes(data[off + 12..off + 16].try_into().unwrap());
        let nrows = u32::from_le_bytes(data[off + 24..off + 28].try_into().unwrap());
        if !(hdrsize <= recsize && off + recsize as usize <= data.len()) {
            continue;
        }
        if !(1..=4096).contains(&colno) {
            continue;
        }
        if nrows > n_rows {
            // hint only: some files over-report rows in the header (stale
            // high-water mark, e.g. greenhill/poverty)
            continue;
        }
        let nlen = u32::from_le_bytes(data[off + 60..off + 64].try_into().unwrap()) as usize;
        if nlen > 64 || off + 64 + nlen > data.len() {
            continue;
        }
        let chunk = &data[off + 64..off + 64 + nlen];
        if !chunk.is_empty() && !chunk.iter().all(|&b| (32..127).contains(&b)) {
            continue;
        }
        return Ok(off);
    }
    Err(MtwError::Legacy(format!(
        "no column record found after offset {start:#x}"
    )))
}

fn parse_metadata(c: &mut Cur<'_>, mtb13: bool) -> Result<(u32, u32, u16, u16, u16, u16, Option<u16>, Option<u16>, Option<f64>, u32)> {
    let field_0 = c.u32()?;
    let storage_class = c.u32()?;
    let rest = c.u32()? as usize;
    let payload = c.bytes(rest)?.to_vec();
    let u16at = |o: usize| -> u16 {
        u16::from_le_bytes([payload[o], payload[o + 1]])
    };
    let u32at = |o: usize| -> u32 {
        u32::from_le_bytes(payload[o..o + 4].try_into().unwrap())
    };
    let width_chars = u16at(0);
    let code_or_strw = u16at(2);
    let width_chars_2 = u16at(4);
    let flag_18 = u16at(6);
    let _flag_20 = u16at(8);
    let _u32_22 = u32at(10);
    let _u32_26 = u32at(14);
    let _u32_30 = u32at(18);
    let mut p = 22usize;
    let mut fmt_decimals = None;
    let mut fmt_int_digits = None;
    if storage_class == 1 && rest >= p + 8 {
        let _u32_34 = u32at(p);
        fmt_decimals = Some(u16at(p + 4));
        fmt_int_digits = Some(u16at(p + 6));
        p += 8;
    }
    let mut width_exact = None;
    if mtb13 && rest >= p + 9 {
        width_exact = Some(f64::from_le_bytes(payload[p..p + 8].try_into().unwrap()));
        let _trail_u8 = payload[p + 8];
        p += 9;
    }
    let _ = p;
    Ok((
        field_0, storage_class, width_chars, code_or_strw, width_chars_2, flag_18,
        fmt_decimals, fmt_int_digits, width_exact, rest as u32,
    ))
}

fn parse_column(data: &[u8], off: usize, mtb13: bool) -> Result<(LegacyColumn, usize)> {
    let mut c = Cur { data, pos: off };
    let mut col = LegacyColumn {
        record_tag: c.u32()?,
        record_size: c.u32()?,
        header_size: c.u32()?,
        column_number: c.u32()?,
        kind: c.u32()?,
        value_bytes: c.u32()?,
        n_rows: c.u32()?,
        pre7: c.u32()?,
        n_rows_2: c.u32()?,
        n_missing: c.u32()?,
        pre10: c.u32()?,
        pre11: c.u32()?,
        pre12: c.u32()?,
        pre13: c.u32()?,
        pre14: c.u32()?,
        name: String::new(),
        storage_class: 0,
        width_chars: 0,
        code_or_strw: 0,
        width_chars_2: 0,
        flag_18: 0,
        fmt_decimals: None,
        fmt_int_digits: None,
        width_exact: None,
        values: Vec::new(),
        anomalies: Vec::new(),
    };
    let nlen = c.u32()? as usize;
    col.name = if nlen > 0 { latin1(c.bytes(nlen)?) } else { String::new() };
    let is_text = col.kind == 2;
    let (field_0, storage_class, width_chars, code_or_strw, width_chars_2, flag_18, fmt_decimals, fmt_int_digits, width_exact, _rest) =
        parse_metadata(&mut c, mtb13)?;
    col.storage_class = storage_class;
    col.width_chars = width_chars;
    col.code_or_strw = code_or_strw;
    col.width_chars_2 = width_chars_2;
    col.flag_18 = flag_18;
    col.fmt_decimals = fmt_decimals;
    col.fmt_int_digits = fmt_int_digits;
    col.width_exact = width_exact;
    let _ = field_0;
    if col.storage_class != match col.kind {
        1 => 1u32,
        2 => 3u32,
        _ => 0u32,
    } {
        col.anomalies
            .push(format!("class mismatch (kind {}, storage {})", col.kind, col.storage_class));
    }
    // value array: header_size bytes after the record start
    let vstart = off + col.header_size as usize;
    let vbytes = col.record_size as usize - col.header_size as usize;
    if vstart + vbytes > data.len() {
        return Err(MtwError::Legacy(format!(
            "column {} value array overruns the stream",
            col.column_number
        )));
    }
    let raw = &data[vstart..vstart + vbytes];
    if is_text {
        let mut vals = Vec::new();
        let mut pos = 0usize;
        let mut truncated = false;
        for _ in 0..col.n_rows {
            if pos + 4 > raw.len() {
                truncated = true;
                break;
            }
            let slen = u32::from_le_bytes(raw[pos..pos + 4].try_into().unwrap()) as usize;
            pos += 4;
            if pos + slen > raw.len() {
                truncated = true;
                break;
            }
            let s = latin1(&raw[pos..pos + slen]);
            pos += slen;
            vals.push(Cell::Text(s.trim_end_matches('\0').to_string()));
        }
        if truncated {
            col.anomalies.push("text values truncated".to_string());
        }
        col.values = vals;
    } else if col.kind == 1 {
        if col.n_rows as usize * 8 != vbytes {
            col.anomalies.push(format!(
                "value size mismatch ({} expected, {} bytes)",
                col.n_rows as usize * 8,
                vbytes
            ));
        }
        let n = (vbytes / 8).min(col.n_rows as usize);
        for k in 0..n {
            let b = &raw[k * 8..k * 8 + 8];
            let v = f64::from_le_bytes(b.try_into().unwrap());
            col.values.push(if v == MISSING { Cell::Missing } else { Cell::Num(v) });
        }
    } else {
        col.values = Vec::new();
    }
    let end = vstart + vbytes;
    Ok((col, end))
}

/// Decode a legacy `Worksheet` stream (the uncompressed MTB12/MTB13 kind).
pub fn read_worksheet_stream(data: &[u8]) -> Result<LegacyWorksheet> {
    let hdr = parse_header(data)?;
    let mtb13 = hdr.release_tag.starts_with("MTB13");
    let start = find_first_column(data, hdr.settings_marker_at, hdr.n_rows)?;
    let mut cols = Vec::new();
    let mut off = start;
    loop {
        if off + 64 > data.len() {
            break;
        }
        let tag = u32::from_le_bytes(data[off..off + 4].try_into().unwrap());
        if tag != 3 {
            break;
        }
        let (col, end) = parse_column(data, off, mtb13)?;
        off = end;
        if col.record_size == 0 {
            break;
        }
        cols.push(col);
    }
    let used: Vec<&LegacyColumn> = cols.iter().filter(|c| c.kind == 1 || c.kind == 2).collect();
    let data_rows = used.iter().map(|c| c.n_rows as usize).max().unwrap_or(0);
    let rows_note = if data_rows != hdr.n_rows as usize {
        Some(format!(
            "header n_rows={} vs column records={}",
            hdr.n_rows, data_rows
        ))
    } else {
        None
    };
    let empty_records = cols.len() - used.len();
    Ok(LegacyWorksheet {
        header: hdr,
        columns: used.into_iter().cloned().collect(),
        empty_column_records: empty_records,
        n_column_records: cols.len(),
        data_rows,
        rows_note,
        fully_consumed: off == data.len(),
        stream_size: data.len(),
    })
}

impl LegacyWorksheet {
    /// Convert to the common [`Worksheet`] shape (for CSV emission).
    pub fn to_worksheet(&self) -> Worksheet {
        let mut ws = Worksheet::new("");
        for c in &self.columns {
            let mut col = crate::records::Column::new();
            col.number = c.column_number;
            col.name = c.name.clone();
            col.kind = match c.kind {
                1 => crate::records::ColumnKind::Numeric,
                2 => crate::records::ColumnKind::Text,
                _ => crate::records::ColumnKind::Empty,
            };
            col.values = c.values.clone();
            col.nrows = c.values.len();
            col.column_type = Some(c.kind);
            col.blocks = 1; // single logical value store (legacy has no block layer)
            let mut m = Meta::obj();
            m.set("legacy", Meta::Bool(true));
            m.set("width_chars", Meta::Int(c.width_chars as i64));
            m.set("code_or_strw", Meta::Int(c.code_or_strw as i64));
            m.set("width_chars_2", Meta::Int(c.width_chars_2 as i64));
            m.set("flag_18", Meta::Int(c.flag_18 as i64));
            if let Some(d) = c.fmt_decimals {
                m.set("fmt_decimals", Meta::Int(d as i64));
            }
            if let Some(d) = c.fmt_int_digits {
                m.set("fmt_int_digits", Meta::Int(d as i64));
            }
            if let Some(w) = c.width_exact {
                m.set("width_exact", Meta::Float(w));
            }
            for a in &c.anomalies {
                m.push("anomalies", Meta::str(a.clone()));
            }
            col.metadata = m;
            col.deviations = c.anomalies.clone();
            ws.columns.push(col);
        }
        ws.nrows = self.data_rows;
        ws.ncols = self.columns.len();
        let mut m = Meta::obj();
        m.set("format_version", Meta::Int(self.header.format_version as i64));
        m.set("release_tag", Meta::str(self.header.release_tag.clone()));
        m.set("platform_tag", Meta::str(self.header.platform_tag.clone()));
        m.set("timestamp_unix", Meta::Int(self.header.timestamp_unix as i64));
        m.set("n_columns", Meta::Int(self.header.n_columns as i64));
        m.set("n_rows", Meta::Int(self.header.n_rows as i64));
        m.set("n_cells", Meta::Int(self.header.n_cells as i64));
        m.set("file_name", Meta::str(self.header.file_name.clone()));
        m.set("mtb_release", Meta::Int(self.header.mtb_release as i64));
        m.set(
            "settings_subver",
            self.header
                .settings_subver
                .map(|v| Meta::Int(v as i64))
                .unwrap_or(Meta::Null),
        );
        m.set("empty_column_records", Meta::Int(self.empty_column_records as i64));
        m.set("n_column_records", Meta::Int(self.n_column_records as i64));
        m.set("fully_consumed", Meta::Bool(self.fully_consumed));
        if let Some(note) = &self.rows_note {
            m.set("rows_note", Meta::str(note.clone()));
        }
        ws.metadata.set("legacy_header", m);
        ws
    }
}
