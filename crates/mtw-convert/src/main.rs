//! `mtw-convert` — demo CLI: convert Minitab MTW/MPJ/MTP files to CSV.
//!
//! One CSV per worksheet; optional metadata JSON per input. Exercises the
//! `mtw` library end-to-end.

use mtw::csvw::{csv_row, python_repr};
use mtw::data::Document;
use mtw::meta::Meta;
use mtw::records::Cell;
use mtw::{Input, MtwError};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

const USAGE: &str = "\
mtw-convert — convert Minitab MTW/MPJ/MTP worksheets to CSV

USAGE:
  mtw-convert <INPUT...> [OPTIONS]

ARGS:
  <INPUT...>          One or more .mtw/.mpj/.mtp files (or directories;
                      directories are searched recursively for those suffixes)

OPTIONS:
  --out <DIR>         Output directory (default: alongside each input)
  --metadata          Also write <name>.meta.json per input
  --dump-inner        Debug: write the decoded inner CFB container (the LZH
                      output) as <name>.inner.bin per input
  --stdout            Write a single worksheet's CSV to stdout (first sheet,
                      or the sheet given by --sheet) instead of files
  --sheet <N>         0-based worksheet index for --stdout (default 0)
  --format <FMT>      Output format, only 'csv' (default: csv)
  -v, --verbose       Print a line per input to stderr
  -h, --help          Show this help
  --version           Show version
";

struct Args {
    inputs: Vec<PathBuf>,
    out: Option<PathBuf>,
    metadata: bool,
    stdout: bool,
    sheet: usize,
    format: String,
    verbose: bool,
    /// Debug: write the decoded inner CFB container (LZH output) per input.
    dump_inner: bool,
}

fn parse_args(mut argv: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut args = Args {
        inputs: vec![],
        out: None,
        metadata: false,
        stdout: false,
        sheet: 0,
        format: "csv".to_string(),
        verbose: false,
        dump_inner: false,
    };
    let mut want_out = false;
    let mut want_fmt = false;
    let mut want_sheet = false;
    while let Some(a) = argv.next() {
        match a.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "--version" => {
                println!("mtw-convert {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--out" => want_out = true,
            "--metadata" => args.metadata = true,
            "--stdout" => args.stdout = true,
            "--sheet" => want_sheet = true,
            "--format" => want_fmt = true,
            "--dump-inner" => args.dump_inner = true,
            "-v" | "--verbose" => args.verbose = true,
            _ if want_out => {
                args.out = Some(PathBuf::from(&a));
                want_out = false;
            }
            _ if want_fmt => {
                args.format = a;
                want_fmt = false;
            }
            _ if want_sheet => {
                args.sheet = a.parse().map_err(|_| format!("--sheet: not a number: {a}"))?;
                want_sheet = false;
            }
            _ if a.starts_with('-') => return Err(format!("unknown option: {a}")),
            _ => args.inputs.push(PathBuf::from(&a)),
        }
    }
    if args.inputs.is_empty() {
        return Err("no input files".into());
    }
    if args.format != "csv" {
        return Err(format!("unsupported --format {} (only csv)", args.format));
    }
    Ok(args)
}

/// Collect input files: files pass through (any extension — the reader
/// detects the kind); directories are walked recursively for mtw/mpj/mtp.
fn collect_inputs(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            let mut stack = vec![p.clone()];
            while let Some(d) = stack.pop() {
                let Ok(entries) = std::fs::read_dir(&d) else { continue };
                let mut subs = Vec::new();
                for e in entries.flatten() {
                    let ep = e.path();
                    if ep.is_dir() {
                        subs.push(ep);
                    } else if matches!(
                        ep.extension().and_then(|s| s.to_str()).map(|s| s.to_ascii_lowercase()),
                        Some(ext) if ext == "mtw" || ext == "mpj" || ext == "mtp"
                    ) {
                        out.push(ep);
                    }
                }
                subs.sort();
                for s in subs {
                    stack.push(s);
                }
            }
        } else {
            out.push(p.clone());
        }
    }
    out
}

fn cell_to_field(c: &Cell) -> String {
    match c {
        Cell::Missing => String::new(),
        Cell::Num(v) => python_repr(*v),
        Cell::Text(s) => s.clone(),
    }
}

fn worksheet_csv_rows(ws: &mtw::Worksheet) -> Vec<String> {
    let header: Vec<String> = ws.columns.iter().map(|c| c.name.clone()).collect();
    let mut lines = vec![csv_row(&header)];
    for row in ws.rows() {
        let fields: Vec<String> = row.iter().map(cell_to_field).collect();
        lines.push(csv_row(&fields));
    }
    lines
}

fn document_meta(doc: &Document, path: &Path) -> Meta {
    let mut m = Meta::obj();
    m.set("file", Meta::str(path.to_string_lossy()));
    m.set("kind", Meta::str("mtw/mpj"));
    let mut sheets = Vec::new();
    for ws in &doc.worksheets {
        let mut sm = Meta::obj();
        sm.set("name", Meta::str(ws.name.clone()));
        sm.set("nrows", Meta::Int(ws.nrows as i64));
        sm.set("ncols", Meta::Int(ws.ncols as i64));
        sm.set(
            "saved_version",
            ws.saved_version.map(Meta::Float).unwrap_or(Meta::Null),
        );
        sm.set(
            "format_version",
            ws.format_version.map(Meta::Float).unwrap_or(Meta::Null),
        );
        sm.set("metadata", ws.metadata.clone());
        let mut cols = Vec::new();
        for c in &ws.columns {
            let mut cm = Meta::obj();
            cm.set("number", Meta::Int(c.number as i64));
            cm.set("name", Meta::str(c.name.clone()));
            cm.set("kind", Meta::str(c.kind.as_str()));
            cm.set("rows", Meta::Int(c.values.len() as i64));
            cm.set("description", Meta::str(c.description.clone()));
            cm.set("column_type", c.column_type.map(|v| Meta::Int(v as i64)).unwrap_or(Meta::Null));
            cm.set("metadata", c.metadata.clone());
            cm.set(
                "deviations",
                Meta::Array(c.deviations.iter().map(|s| Meta::str(s.clone())).collect()),
            );
            cols.push(cm);
        }
        sm.set("columns", Meta::Array(cols));
        sm.set(
            "deviations",
            Meta::Array(ws.deviations.iter().map(|s| Meta::str(s.clone())).collect()),
        );
        sheets.push(sm);
    }
    m.set("worksheets", Meta::Array(sheets));
    let mut shared = Vec::new();
    for so in &doc.shared_objects {
        let mut om = Meta::obj();
        om.set("stream", Meta::str(so.stream.clone()));
        om.set("size", Meta::Int(so.size as i64));
        match &so.class_hint {
            Some((cid, nm)) => {
                let mut h = Meta::obj();
                h.set("class_id", Meta::Int(*cid as i64));
                h.set("class_name", Meta::str(nm.clone()));
                om.set("class_hint", h);
            }
            None => {
                om.set("class_hint", Meta::Null);
            }
        }
        om.set("hex", Meta::str(so.hex.clone()));
        shared.push(om);
    }
    m.set("shared_objects", Meta::Array(shared));
    let mut outer = Meta::obj();
    for (k, v) in &doc.outer_streams {
        outer.set(k, Meta::Int(*v as i64));
    }
    m.set("outer_streams", outer);
    m
}

fn main() {
    let argv = std::env::args().skip(1);
    let args = match parse_args(argv) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("mtw-convert: {e}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    let files = collect_inputs(&args.inputs);
    if files.is_empty() {
        eprintln!("mtw-convert: no input files matched");
        std::process::exit(2);
    }
    // Deterministic ordering for directory walks.
    let mut files = files;
    files.sort();
    let mut used_names: BTreeMap<String, usize> = BTreeMap::new();
    let mut failures = 0usize;
    for path in &files {
        match run_one(&args, path, &mut used_names) {
            Ok(n) => {
                if args.verbose {
                    eprintln!("{}: {} worksheet(s)", path.display(), n);
                }
            }
            Err(e) => {
                failures += 1;
                eprintln!("mtw-convert: {}: {e}", path.display());
            }
        }
    }
    if failures > 0 {
        std::process::exit(1);
    }
}

fn unique_name(used: &mut BTreeMap<String, usize>, base: String, ext: &str) -> PathBuf {    let count = used.entry(format!("{base}{ext}")).or_insert(0);
    if *count == 0 {
        *count += 1;
        PathBuf::from(format!("{base}{ext}"))
    } else {
        let n = *count;
        *count += 1;
        PathBuf::from(format!("{base}_{n}{ext}"))
    }
}

fn run_one(
    args: &Args,
    path: &Path,
    used: &mut BTreeMap<String, usize>,
) -> Result<usize, MtwError> {
    let bytes = std::fs::read(path).map_err(|e| MtwError::Io(e.to_string()))?;

    // --dump-inner: decode the compressed stream and write the raw inner CFB.
    if args.dump_inner {
        if let Some(inner) = decode_inner(&bytes)? {
            let outdir = args.out.clone().unwrap_or_else(|| {
                path.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."))
            });
            std::fs::create_dir_all(&outdir).map_err(|e| MtwError::Io(e.to_string()))?;
            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "worksheet".to_string());
            let dest =
                unique_name(used, outdir.join(stem).to_string_lossy().to_string(), ".inner.bin");
            std::fs::write(&dest, inner).map_err(|e| MtwError::Io(e.to_string()))?;
        }
    }

    let input = mtw::read_any(&bytes)?;
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "worksheet".to_string());

    // Normalize every input kind to owned worksheets + one metadata tree.
    let (sheets, kind, meta_tree): (Vec<mtw::Worksheet>, &'static str, Option<Meta>) = match &input
    {
        Input::Mtw(doc) => {
            let meta = document_meta(doc, path);
            (doc.worksheets.clone(), "mtw/mpj", Some(meta))
        }
        Input::Mtp(m) => {
            let ws = m.to_worksheet();
            let mut m0 = Meta::obj();
            m0.set("file", Meta::str(path.to_string_lossy()));
            m0.set("kind", Meta::str("mtp"));
            m0.set("metadata", ws.metadata.clone());
            let mut cols = Vec::new();
            for c in &ws.columns {
                let mut cm = Meta::obj();
                cm.set("number", Meta::Int(c.number as i64));
                cm.set("name", Meta::str(c.name.clone()));
                cm.set("kind", Meta::str(c.kind.as_str()));
                cm.set("rows", Meta::Int(c.values.len() as i64));
                cm.set(
                    "deviations",
                    Meta::Array(c.deviations.iter().map(|s| Meta::str(s.clone())).collect()),
                );
                cols.push(cm);
            }
            m0.set("columns", Meta::Array(cols));
            (vec![ws], "mtp", Some(m0))
        }
        Input::Legacy(l) => {
            let ws = l.to_worksheet();
            let mut m0 = Meta::obj();
            m0.set("file", Meta::str(path.to_string_lossy()));
            m0.set("kind", Meta::str("legacy"));
            m0.set("metadata", ws.metadata.clone());
            (vec![ws], "legacy", Some(m0))
        }
    };

    if args.stdout {
        let idx = args.sheet.min(sheets.len().saturating_sub(1));
        if let Some(ws) = sheets.get(idx) {
            let out = std::io::stdout();
            let mut lock = out.lock();
            for line in worksheet_csv_rows(ws) {
                let _ = lock.write_all(line.as_bytes());
            }
        }
        return Ok(sheets.len());
    }

    let outdir = args.out.clone().unwrap_or_else(|| {
        path.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."))
    });
    std::fs::create_dir_all(&outdir).map_err(|e| MtwError::Io(e.to_string()))?;

    let multi = sheets.len() > 1;
    let n = sheets.len();
    for (i, ws) in sheets.iter().enumerate() {
        let base = if multi {
            format!("{stem}_sheet{}", i + 1)
        } else {
            stem.clone()
        };
        let dest = unique_name(used, outdir.join(base).to_string_lossy().to_string(), ".csv");
        let text = worksheet_csv_rows(ws).concat();
        std::fs::write(&dest, text).map_err(|e| MtwError::Io(e.to_string()))?;
    }
    if args.metadata {
        let meta = meta_tree.unwrap_or_else(Meta::obj);
        let dest = unique_name(used, outdir.join(stem).to_string_lossy().to_string(), ".meta.json");
        std::fs::write(&dest, meta.to_json()).map_err(|e| MtwError::Io(e.to_string()))?;
    }
    let _ = kind;
    Ok(n)
}

/// Decode the LZH payload of a modern MTW/MPJ/raw-stream input; `None` when
/// the input carries no compressed stream (MTP/legacy).
fn decode_inner(bytes: &[u8]) -> Result<Option<Vec<u8>>, MtwError> {
    use mtw::lzh;
    let framed: Vec<u8> = if mtw::container::is_cfb(bytes) {
        let streams = mtw::container::cfb_streams(bytes)?;
        streams
            .get("Compressed/Data")
            .or_else(|| streams.get("Data"))
            .ok_or(MtwError::NoDataStream)?
            .clone()
    } else {
        bytes.to_vec()
    };
    let payload = lzh::parse_framing(&framed)?;
    Ok(Some(lzh::decompress(payload)?))
}
