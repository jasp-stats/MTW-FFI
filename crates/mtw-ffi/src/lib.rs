//! `mtw-ffi` — the C ABI of the `mtw` Minitab worksheet reader.
//!
//! Design (frozen in the session-33 brief, amendments applied):
//!
//! * Opaque handles only (`MtwDoc`); no `mtw` types appear in `mtw.h`.
//! * Every exported function is wrapped in `catch_unwind` — the **no-unwind
//!   guarantee**: panics become `MTW_INTERNAL`, never cross the FFI boundary.
//! * Thread-local last error (`mtw_last_error_code` / `mtw_last_error_message`),
//!   reset to `MTW_OK` at the entry of every call, stable until the next FFI
//!   call on the same thread.
//! * Error convention for value-returning handlers: a **negative return is
//!   `-error_code`** (e.g. `-MTW_OUT_OF_RANGE`); several handlers also use
//!   `-1` / `0` as documented *absence* sentinels — those returns leave
//!   `mtw_last_error_code() == MTW_OK`, so callers distinguish absence from
//!   failure by the error code, not the sign alone.
//! * Strings are UTF-8. Library-allocated strings are freed with
//!   [`mtw_free`]; borrowed accessors remain valid until `mtw_close` on that
//!   handle (nothing mutates a document after open).
//! * Thread-safety: one handle per thread; handles are independent. The
//!   last-error slot is thread-local.
//!
//! Missing-value mapping (verbatim from the decoded format — there are NO
//! per-file/per-sheet missing-value codes; Minitab's `*` is universal):
//!
//! | source fact                       | FFI view                      |
//! |-----------------------------------|-------------------------------|
//! | numeric sentinel `1.23456e30`     | NaN (in-band f64)             |
//! | legacy sparse v1 rows ≥ N_stored  | NaN                           |
//! | empty column (type 0, no block)   | all NaN / all ""              |
//! | text blank (stored `""`)          | `""` (consumer owns the rule) |
//! | b8/b9/"content stamp"/b14         | NOT exposed — LZH stream      |
//! |                                   | frame artifacts, not metadata |
//!
//! Both file eras are exposed uniformly: modern OLE/LZH
//! MTW/MPJ (format versions 14/16/17/18) and legacy pre-OLE MTB12/13
//! (format versions 12/13). Handlers whose fact does not exist in the legacy
//! format return the documented n/a code (see the per-function docs).

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};

use mtw::data::Document;
use mtw::meta::Meta;
use mtw::records::{Cell, Column, ColumnKind, Worksheet};
use mtw::{Input, MtwError};

// ---------------------------------------------------------------- error codes

/// Status / error codes. Value-returning handlers report failures as the
/// negated code (e.g. `-MTW_OUT_OF_RANGE`); `mtw_last_error_code()` always
/// carries the exact positive code of the last failure on this thread.
#[allow(non_camel_case_types)]
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MtwErrorCode {
    /// Success (also the "no error recorded" state of the last-error slot).
    MTW_OK = 0,
    /// A required pointer argument was NULL (or not valid UTF-8 where a
    /// string was required).
    MTW_NULL_ARG = 1,
    /// A handle argument was not a live `MtwDoc*` from this library.
    MTW_BAD_HANDLE = 2,
    /// The path could not be opened (missing, permission, directory).
    MTW_FILE_NOT_FOUND = 3,
    /// The bytes are not a recognizable Minitab artifact.
    MTW_NOT_MINITAB = 4,
    /// A version gate failed (e.g. LZH framing version != 4).
    MTW_UNSUPPORTED_VERSION = 5,
    /// Container / LZH / inner-container decode failure.
    MTW_DECODE_ERROR = 6,
    /// Record-layer / MTP / legacy grammar failure.
    MTW_PARSE_ERROR = 7,
    /// A sheet/column/row index is out of range (or a length contract was
    /// violated from above).
    MTW_OUT_OF_RANGE = 8,
    /// The requested fact does not exist for this column's kind (e.g. the
    /// kind of an `<unparsed>` column).
    MTW_BAD_KIND = 9,
    /// A caller buffer is smaller than the required length.
    MTW_BUFFER_TOO_SMALL = 10,
    /// Unexpected internal failure (also the panic-catch code).
    MTW_INTERNAL = 11,
}

const OK: i32 = MtwErrorCode::MTW_OK as i32;

fn neg(code: MtwErrorCode) -> i32 {
    -(code as i32)
}

/// FFI error with its message (the thread-local last error).
struct FfiError {
    code: MtwErrorCode,
    msg: String,
}

impl FfiError {
    fn new(code: MtwErrorCode, msg: impl Into<String>) -> Self {
        FfiError { code, msg: msg.into() }
    }
}

impl From<MtwErrorCode> for FfiError {
    fn from(code: MtwErrorCode) -> Self {
        FfiError::new(code, default_msg(code))
    }
}

fn default_msg(code: MtwErrorCode) -> &'static str {
    match code {
        MtwErrorCode::MTW_OK => "ok",
        MtwErrorCode::MTW_NULL_ARG => "required argument is NULL or not valid UTF-8",
        MtwErrorCode::MTW_BAD_HANDLE => "bad document handle",
        MtwErrorCode::MTW_FILE_NOT_FOUND => "file not found",
        MtwErrorCode::MTW_NOT_MINITAB => "not a recognizable Minitab file",
        MtwErrorCode::MTW_UNSUPPORTED_VERSION => "unsupported format version",
        MtwErrorCode::MTW_DECODE_ERROR => "decode failure",
        MtwErrorCode::MTW_PARSE_ERROR => "parse failure",
        MtwErrorCode::MTW_OUT_OF_RANGE => "index or length out of range",
        MtwErrorCode::MTW_BAD_KIND => "fact does not exist for this column kind",
        MtwErrorCode::MTW_BUFFER_TOO_SMALL => "buffer smaller than the required length",
        MtwErrorCode::MTW_INTERNAL => "internal error",
    }
}

// ------------------------------------------------------- thread-local error

thread_local! {
    static LAST_ERROR: std::cell::Cell<(i32, Option<CString>)> =
        const { std::cell::Cell::new((OK, None)) };
}

static EMPTY_MSG: &[u8] = b"\0";

fn set_error(code: MtwErrorCode, msg: &str) {
    let cmsg = CString::new(msg).unwrap_or_else(|_| CString::new("<error message>").unwrap());
    LAST_ERROR.with(|e| e.set((code as i32, Some(cmsg))));
}

fn clear_error() {
    LAST_ERROR.with(|e| e.set((OK, None)));
}

fn last_error_parts() -> (i32, *const c_char) {
    LAST_ERROR.with(|slot| {
        let (code, msg) = slot.take();
        let ptr = msg
            .as_ref()
            .map(|m| m.as_ptr())
            .unwrap_or(EMPTY_MSG.as_ptr() as *const c_char);
        slot.set((code, msg)); // same allocation back -> ptr stays valid
        (code, ptr)
    })
}

// ------------------------------------------------------------ panic guards

/// Every exported fn runs behind one of these: reset the error slot, run,
/// convert an `Err` into a negative return + last-error, and convert a panic
/// into `MTW_INTERNAL` (the no-unwind guarantee).
fn guard_i32(f: impl FnOnce() -> Result<i32, FfiError>) -> i32 {
    clear_error();
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            set_error(e.code, &e.msg);
            neg(e.code)
        }
        Err(_) => {
            set_error(MtwErrorCode::MTW_INTERNAL, "panic caught at the FFI boundary");
            neg(MtwErrorCode::MTW_INTERNAL)
        }
    }
}

fn guard_i64(f: impl FnOnce() -> Result<i64, FfiError>) -> i64 {
    clear_error();
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            set_error(e.code, &e.msg);
            neg(e.code) as i64
        }
        Err(_) => {
            set_error(MtwErrorCode::MTW_INTERNAL, "panic caught at the FFI boundary");
            neg(MtwErrorCode::MTW_INTERNAL) as i64
        }
    }
}

fn guard_ptr<P: Copy>(err: P, f: impl FnOnce() -> Result<P, FfiError>) -> P {
    clear_error();
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            set_error(e.code, &e.msg);
            err
        }
        Err(_) => {
            set_error(MtwErrorCode::MTW_INTERNAL, "panic caught at the FFI boundary");
            err
        }
    }
}

fn guard_void(f: impl FnOnce() -> Result<(), FfiError>) {
    clear_error();
    let _ = catch_unwind(AssertUnwindSafe(f));
}

// ---------------------------------------------------------------- document

/// Internal document state behind the opaque `MtwDoc` handle.
pub struct MtwDoc {
    /// Normalized worksheets (moved out of the `Document` for MTW/MPJ inputs;
    /// built once via `to_worksheet()` for MTP/legacy inputs).
    sheets: Vec<Worksheet>,
    /// MTW/MPJ-only extras (shared objects, outer streams, inner container,
    /// LZH stats). `None` for MTP/legacy inputs.
    mtw: Option<Document>,
    /// MTP-only extras (constants/matrices/raw records for the object
    /// surface). `None` otherwise.
    mtp: Option<Box<mtw::mtp::MtpFile>>,
    /// Provenance facts fixed at open time.
    info: OpenInfo,
    /// NUL-terminated interns for borrowed string accessors, owned by the
    /// handle: object names (eager) and text cells (lazy, per column).
    /// Pointers handed out stay valid until `mtw_close`.
    object_interns: Vec<CString>,
    text_interns: std::cell::RefCell<std::collections::BTreeMap<(u32, u32), Vec<CString>>>,
}

struct OpenInfo {
    input_size: u64,
    /// 0 = MTW (incl. legacy-era), 1 = MPJ, 2 = MTP.
    kind_code: i32,
    /// "mtw" | "mpj" | "mtp" | "legacy".
    kind_name: &'static str,
    /// Outer-stream-name law: 14/16/17/18; legacy header: 12/13; 0 unknown.
    format_version: i32,
    /// WORK magic from the sheet-0 descriptor (modern files only).
    saving_app: Option<i32>,
    /// Compressed stream used ("Compressed/Data" or "Data"), modern files only.
    compressed_stream: Option<String>,
    /// LZH framing version (always 4 when a compressed stream was decoded).
    framing_version: Option<u32>,
}

const ABI_VERSION: i32 = 1;

/// ABI version of this library. v1 is the surface declared in `mtw.h`;
/// the version bumps only when the C surface changes incompatibly.
#[no_mangle]
pub extern "C" fn mtw_abi_version() -> i32 {
    ABI_VERSION
}

/// Open a Minitab file (MTW / MPJ / MTP; legacy MTB12/13 MTW included).
///
/// Returns a new opaque handle, or NULL on failure (check
/// `mtw_last_error_code()` / `mtw_last_error_message()`). `path` must be a
/// NUL-terminated UTF-8 file path; NULL or non-UTF-8 -> NULL (`MTW_NULL_ARG`).
///
/// The handle is independent of every other handle; use it from one thread.
#[no_mangle]
pub extern "C" fn mtw_open(path: *const c_char) -> *mut MtwDoc {
    guard_ptr(std::ptr::null_mut(), || {
        if path.is_null() {
            return Err(FfiError::new(MtwErrorCode::MTW_NULL_ARG, "path is NULL"));
        }
        let path = unsafe { CStr::from_ptr(path) };
        let path_str = path
            .to_str()
            .map_err(|_| FfiError::new(MtwErrorCode::MTW_NULL_ARG, "path is not valid UTF-8"))?;
        open_impl(path_str).map(|doc| Box::into_raw(Box::new(doc)))
    })
}

fn io_err(e: &std::io::Error) -> FfiError {
    match e.kind() {
        std::io::ErrorKind::NotFound => FfiError::new(MtwErrorCode::MTW_FILE_NOT_FOUND, e.to_string()),
        _ => FfiError::new(MtwErrorCode::MTW_INTERNAL, e.to_string()),
    }
}

/// NUL-terminated names for the shared/raw object surface (eager interns).
fn object_name_list(mtw: Option<&Document>, mtp: Option<&mtw::mtp::MtpFile>) -> Vec<CString> {
    let mut names = Vec::new();
    if let Some(d) = mtw {
        names.extend(
            d.shared_objects
                .iter()
                .map(|o| CString::new(o.stream.as_str()).unwrap_or_default()),
        );
    } else if let Some(m) = mtp {
        for name in m
            .constants
            .iter()
            .map(|c| c.name.as_str())
            .chain(m.matrices.iter().map(|c| c.name.as_str()))
            .chain(m.raw_records.iter().map(|r| r.name.as_str()))
        {
            names.push(CString::new(name).unwrap_or_default());
        }
    }
    names
}

fn open_impl(path: &str) -> Result<MtwDoc, FfiError> {
    let meta = std::fs::metadata(path).map_err(|e| io_err(&e))?;
    if meta.is_dir() {
        return Err(FfiError::new(
            MtwErrorCode::MTW_FILE_NOT_FOUND,
            format!("{path}: is a directory"),
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| io_err(&e))?;
    let input = mtw::read_any(&bytes)
        .map_err(|e| FfiError::new(code_of(&e), e.to_string()))?;
    let input_size = bytes.len() as u64;
    Ok(match input {
        Input::Mtw(doc) => {
            let mut doc = doc;
            let sheets = std::mem::take(&mut doc.worksheets);
            // Kind law: MTW = Compressed/Data stream, MPJ = root Data stream.
            let (kind_code, kind_name, compressed) =
                if doc.outer_streams.contains_key("Compressed/Data") {
                    (0, "mtw", Some("Compressed/Data".to_string()))
                } else if doc.outer_streams.contains_key("Data") {
                    (1, "mpj", Some("Data".to_string()))
                } else {
                    // Framed raw-stream dumps (extracted Data.bin): worksheet
                    // data without an outer container; reported as MTW.
                    (0, "mtw", None)
                };
            let format_version = sheets
                .iter()
                .find_map(|ws| {
                    ws.metadata
                        .get("descriptor")
                        .and_then(|d| d.get("descriptor_stream"))
                        .and_then(meta_str)
                        .map(format_version_law)
                })
                .unwrap_or(0);
            let saving_app = sheets
                .first()
                .and_then(|ws| ws.metadata.get("descriptor"))
                .and_then(|d| d.get("magic"))
                .and_then(meta_i64)
                .map(|v| v as i32);
            let object_interns = object_name_list(Some(&doc), None);
            MtwDoc {
                sheets,
                mtw: Some(doc),
                mtp: None,
                info: OpenInfo {
                    input_size,
                    kind_code,
                    kind_name,
                    format_version,
                    saving_app,
                    compressed_stream: compressed,
                    framing_version: Some(4),
                },
                object_interns,
                text_interns: std::cell::RefCell::new(std::collections::BTreeMap::new()),
            }
        }
        Input::Mtp(m) => {
            let object_interns = object_name_list(None, Some(&m));
            let sheets = vec![m.to_worksheet()];
            MtwDoc {
                sheets,
                mtw: None,
                mtp: Some(Box::new(m)),
                info: OpenInfo {
                    input_size,
                    kind_code: 2,
                    kind_name: "mtp",
                    format_version: 0,
                    saving_app: None,
                    compressed_stream: None,
                    framing_version: None,
                },
                object_interns,
                text_interns: std::cell::RefCell::new(std::collections::BTreeMap::new()),
            }
        }
        Input::Legacy(l) => {
            // The legacy header's `format_version` field is the constant 1
            // (not the file-era version); the era comes from the release tag
            // ("MTB12..." / "MTB13..."). Map to 12/13 accordingly.
            let format_version = if l.header.release_tag.starts_with("MTB13") {
                13
            } else if l.header.release_tag.starts_with("MTB12") {
                12
            } else {
                0
            };
            let sheets = vec![l.to_worksheet()];
            MtwDoc {
                sheets,
                mtw: None,
                mtp: None,
                info: OpenInfo {
                    input_size,
                    kind_code: 0,
                    kind_name: "legacy",
                    format_version,
                    saving_app: None,
                    compressed_stream: None,
                    framing_version: None,
                },
                object_interns: Vec::new(),
                text_interns: std::cell::RefCell::new(std::collections::BTreeMap::new()),
            }
        }
    })
}

/// Map a library error onto the frozen C error code.
fn code_of(err: &MtwError) -> MtwErrorCode {
    match err {
        MtwError::NotRecognized(_) => MtwErrorCode::MTW_NOT_MINITAB,
        MtwError::Container(_) | MtwError::NoDataStream | MtwError::InnerContainer(_) => {
            MtwErrorCode::MTW_DECODE_ERROR
        }
        MtwError::Lzh(m) if m.contains("framing version") => MtwErrorCode::MTW_UNSUPPORTED_VERSION,
        MtwError::Lzh(_) | MtwError::LimitExceeded(_) => MtwErrorCode::MTW_DECODE_ERROR,
        MtwError::Record(_) | MtwError::Mtp(_) | MtwError::Legacy(_) => MtwErrorCode::MTW_PARSE_ERROR,
        MtwError::Io(_) => MtwErrorCode::MTW_INTERNAL,
    }
}

/// Outer stream name <-> worksheet format version law (observed 1:1):
/// `WorksheetData` = M14.2 -> 14, `WorksheetData16` -> 16,
/// `WorksheetData17` -> 17, `WorksheetDataPresent` -> 18. Exact matches only;
/// anything else is 0 (unknown).
fn format_version_law(stream_name: &str) -> i32 {
    let base = stream_name.rsplit('/').next().unwrap_or(stream_name);
    match base {
        "WorksheetData" => 14,
        "WorksheetData16" => 16,
        "WorksheetData17" => 17,
        "WorksheetDataPresent" => 18,
        _ => 0,
    }
}

/// Close a document handle. NULL-safe no-op. The handle and every borrowed
/// view into it are invalid after this call.
#[no_mangle]
pub extern "C" fn mtw_close(doc: *mut MtwDoc) {
    guard_void(|| {
        if !doc.is_null() {
            drop(unsafe { Box::from_raw(doc) });
        }
        Ok(())
    })
}

/// Free a library-allocated string (`mtw_worksheet_name`, `mtw_column_name`,
/// `mtw_metadata_json`). NULL-safe no-op.
#[no_mangle]
pub extern "C" fn mtw_free(ptr: *mut c_void) {
    guard_void(|| {
        if !ptr.is_null() {
            drop(unsafe { CString::from_raw(ptr as *mut c_char) });
        }
        Ok(())
    })
}

/// Code of the last error on this thread (one of `MtwErrorCode`); `MTW_OK`
/// right after a successful call or an "absence" return.
#[no_mangle]
pub extern "C" fn mtw_last_error_code() -> i32 {
    last_error_parts().0
}

/// Message of the last error on this thread ("" when none). Borrowed; valid
/// until the next FFI call on this thread.
#[no_mangle]
pub extern "C" fn mtw_last_error_message() -> *const c_char {
    last_error_parts().1
}

// ------------------------------------------------------------- accessors

impl MtwDoc {
    /// (sheet, column) -> &Column, or the error code for OUT_OF_RANGE /
    /// NULL_ARG.
    fn col(&self, sheet: i32, col: i32) -> Result<&Column, MtwErrorCode> {
        if sheet < 0 || col < 0 {
            return Err(MtwErrorCode::MTW_NULL_ARG);
        }
        let ws = self
            .sheets
            .get(sheet as usize)
            .ok_or(MtwErrorCode::MTW_OUT_OF_RANGE)?;
        ws.columns
            .get(col as usize)
            .ok_or(MtwErrorCode::MTW_OUT_OF_RANGE)
    }
}

fn doc_ref(doc: *const MtwDoc) -> Result<&'static MtwDoc, MtwErrorCode> {
    if doc.is_null() {
        return Err(MtwErrorCode::MTW_NULL_ARG);
    }
    // Safety: the handle came from mtw_open and is Box-allocated; nothing
    // mutates it. The 'static lifetime is a FFI lie bounded by mtw_close.
    Ok(unsafe { &*(doc as *const MtwDoc) })
}

fn meta_i64(m: &Meta) -> Option<i64> {
    match m {
        Meta::Int(v) => Some(*v),
        Meta::UInt(v) => i64::try_from(*v).ok(),
        _ => None,
    }
}

fn meta_str(m: &Meta) -> Option<&str> {
    match m {
        Meta::Str(s) => Some(s),
        _ => None,
    }
}

// ------------------------------------------------------ document handlers

/// Document kind: 0 = MTW (incl. legacy-era MTW), 1 = MPJ, 2 = MTP;
/// negative error code on failure.
#[no_mangle]
pub extern "C" fn mtw_doc_kind(doc: *const MtwDoc) -> i32 {
    guard_i32(|| {
        let doc = doc_ref(doc)?;
        Ok(doc.info.kind_code)
    })
}

/// Worksheet format version: 14/16/17/18 (outer stream name law), 12/13 for
/// legacy-era files, 0 = unknown (MTP, framed raw streams); negative error
/// code on failure.
#[no_mangle]
pub extern "C" fn mtw_doc_format_version(doc: *const MtwDoc) -> i32 {
    guard_i32(|| {
        let doc = doc_ref(doc)?;
        Ok(doc.info.format_version)
    })
}

/// Saving-application magic of the sheet-0 descriptor (WORK magic, 3..7
/// observed). -1 when the format has no such field (MTP, legacy, framed raw
/// streams) or on failure — distinguish via `mtw_last_error_code()`.
#[no_mangle]
pub extern "C" fn mtw_doc_saving_app(doc: *const MtwDoc) -> i32 {
    guard_i32(|| {
        let doc = doc_ref(doc)?;
        Ok(doc.info.saving_app.unwrap_or(-1))
    })
}

/// Number of worksheets (MTP/legacy: exactly 1); negative error code on
/// failure.
#[no_mangle]
pub extern "C" fn mtw_worksheet_count(doc: *const MtwDoc) -> i32 {
    guard_i32(|| {
        let doc = doc_ref(doc)?;
        i32::try_from(doc.sheets.len()).map_err(|_| MtwErrorCode::MTW_INTERNAL.into())
    })
}

/// Number of shared/raw objects:
/// MTW/MPJ — inner Shared/Key -> ObjectN objects not consumed as columns
/// (constants/matrices candidates, MPJ colvar-variant prologs, ...);
/// MTP — constants + matrices + raw records; legacy — 0.
/// Negative error code on failure.
#[no_mangle]
pub extern "C" fn mtw_object_count(doc: *const MtwDoc) -> i32 {
    guard_i32(|| {
        let doc = doc_ref(doc)?;
        let n = match (&doc.mtw, &doc.mtp) {
            (Some(d), _) => d.shared_objects.len(),
            (_, Some(m)) => m.constants.len() + m.matrices.len() + m.raw_records.len(),
            _ => 0,
        };
        i32::try_from(n).map_err(|_| MtwErrorCode::MTW_INTERNAL.into())
    })
}

/// Name of shared object `idx` (MTW/MPJ: inner stream path, e.g.
/// "Shared/Object5"; MTP: constant/matrix/raw-record name). Borrowed,
/// NUL-terminated; valid until `mtw_close`. NULL on failure.
#[no_mangle]
pub extern "C" fn mtw_object_name(doc: *const MtwDoc, index: i32) -> *const c_char {
    guard_ptr(std::ptr::null(), || {
        let doc = doc_ref(doc)?;
        if index < 0 {
            return Err(FfiError::new(MtwErrorCode::MTW_NULL_ARG, "negative object index"));
        }
        doc.object_interns
            .get(index as usize)
            .map(|s| s.as_ptr())
            .ok_or_else(|| FfiError::new(MtwErrorCode::MTW_OUT_OF_RANGE, "object index out of range"))
    })
}

// ----------------------------------------------------- worksheet handlers

/// Worksheet name (owned; free with `mtw_free`). MTP/legacy sheets have an
/// empty name. NULL on failure.
#[no_mangle]
pub extern "C" fn mtw_worksheet_name(doc: *const MtwDoc, sheet: i32) -> *mut c_char {
    guard_ptr(std::ptr::null_mut(), || {
        let doc = doc_ref(doc)?;
        if sheet < 0 {
            return Err(FfiError::new(MtwErrorCode::MTW_NULL_ARG, "negative sheet index"));
        }
        match doc.sheets.get(sheet as usize) {
            Some(ws) => CString::new(ws.name.as_str())
                .map(|s| s.into_raw())
                .map_err(|_| FfiError::new(MtwErrorCode::MTW_INTERNAL, "worksheet name has interior NUL")),
            None => Err(FfiError::new(MtwErrorCode::MTW_OUT_OF_RANGE, "sheet index out of range")),
        }
    })
}

/// Worksheet row count: WorksheetInfo rows for MPJ-style containers, the max
/// column length for plain MTW / framed streams / MTP / legacy. Negative
/// error code on failure.
#[no_mangle]
pub extern "C" fn mtw_row_count(doc: *const MtwDoc, sheet: i32) -> i32 {
    guard_i32(|| {
        let doc = doc_ref(doc)?;
        let ws = sheet_ref(doc, sheet)?;
        i32::try_from(ws.nrows).map_err(|_| MtwErrorCode::MTW_INTERNAL.into())
    })
}

/// Number of resolved columns (descriptor reference order for MTW/MPJ; MTP
/// column order; legacy column order). Note: WorksheetInfo's *declared* count
/// (`ncols_declared` in the JSON) can differ — the resolved count is what all
/// column handlers index. Negative error code on failure.
#[no_mangle]
pub extern "C" fn mtw_column_count(doc: *const MtwDoc, sheet: i32) -> i32 {
    guard_i32(|| {
        let doc = doc_ref(doc)?;
        let ws = sheet_ref(doc, sheet)?;
        i32::try_from(ws.columns.len()).map_err(|_| MtwErrorCode::MTW_INTERNAL.into())
    })
}

/// Worksheet creation timestamp (WorksheetInfo timestamp u32 #1, Unix epoch
/// seconds; 0 when absent — plain MTWs never match their root-level
/// WorksheetInfo). Legacy files: 0 (the legacy
/// header timestamp is in the JSON `legacy_header.timestamp_unix`).
#[no_mangle]
pub extern "C" fn mtw_worksheet_tcr(doc: *const MtwDoc, sheet: i32) -> i64 {
    guard_i64(|| {
        let doc = doc_ref(doc)?;
        let ws = sheet_ref(doc, sheet)?;
        Ok(info_timestamp(ws, 0))
    })
}

/// Worksheet modification timestamp (WorksheetInfo timestamp u32 #2). See
/// `mtw_worksheet_tcr`.
#[no_mangle]
pub extern "C" fn mtw_worksheet_tmod(doc: *const MtwDoc, sheet: i32) -> i64 {
    guard_i64(|| {
        let doc = doc_ref(doc)?;
        let ws = sheet_ref(doc, sheet)?;
        Ok(info_timestamp(ws, 1))
    })
}

fn info_timestamp(ws: &Worksheet, which: usize) -> i64 {
    ws.metadata
        .get("info")
        .and_then(|i| i.get("timestamps"))
        .and_then(|t| match t {
            Meta::Array(a) => a.get(which).and_then(meta_i64),
            _ => None,
        })
        .unwrap_or(0)
}

/// Size of the worksheet's outer descriptor stream (the 278/403/507/539-class
/// base + 2·path + 2·name + 28·ncols law). 0 when there is no descriptor
/// (framed raw streams, MTP, legacy).
#[no_mangle]
pub extern "C" fn mtw_descriptor_size(doc: *const MtwDoc, sheet: i32) -> i32 {
    guard_i32(|| {
        let doc = doc_ref(doc)?;
        let ws = sheet_ref(doc, sheet)?;
        let size = ws
            .metadata
            .get("descriptor")
            .and_then(|d| d.get("size"))
            .and_then(meta_i64)
            .unwrap_or(0);
        i32::try_from(size).map_err(|_| MtwErrorCode::MTW_INTERNAL.into())
    })
}

fn sheet_ref(doc: &MtwDoc, sheet: i32) -> Result<&Worksheet, MtwErrorCode> {
    if sheet < 0 {
        return Err(MtwErrorCode::MTW_NULL_ARG);
    }
    doc.sheets
        .get(sheet as usize)
        .ok_or(MtwErrorCode::MTW_OUT_OF_RANGE)
}

// ------------------------------------------------------- column handlers

/// Column name (owned; free with `mtw_free`). NULL on failure.
#[no_mangle]
pub extern "C" fn mtw_column_name(doc: *const MtwDoc, sheet: i32, col: i32) -> *mut c_char {
    guard_ptr(std::ptr::null_mut(), || {
        let doc = doc_ref(doc)?;
        let c = doc.col(sheet, col)?;
        CString::new(c.name.as_str())
            .map(|s| s.into_raw())
            .map_err(|_| FfiError::new(MtwErrorCode::MTW_INTERNAL, "column name has interior NUL"))
    })
}

/// Column kind: 0 = empty, 1 = numeric, 2 = text. `<unparsed>` columns have
/// no kind -> `MTW_BAD_KIND`. Negative error code on failure.
#[no_mangle]
pub extern "C" fn mtw_column_kind(doc: *const MtwDoc, sheet: i32, col: i32) -> i32 {
    guard_i32(|| {
        let doc = doc_ref(doc)?;
        let c = doc.col(sheet, col)?;
        match c.kind {
            ColumnKind::Empty => Ok(0),
            ColumnKind::Numeric => Ok(1),
            ColumnKind::Text => Ok(2),
            ColumnKind::Unknown => Err(MtwErrorCode::MTW_BAD_KIND.into()),
        }
    })
}

/// The column's declared data type, from the raw `column_type` metadata field
/// of the column record (modern-era MTW/MPJ only): 0 = empty/placeholder,
/// 1 = numeric, 2 = date, 3 = text. A date column stores f64 day serials on
/// the Excel-compatible epoch (serial 1 = 1900-01-01; serial 25569 =
/// 1970-01-01; verified against sample files: 37622 = 2003-01-01 monthly,
/// 38718 = 2006-01-01 weekly), with datetimes carrying the time as the
/// fractional day part. -1 when the column carries no such field (legacy-era
/// MTB12/13, MTP, `<unparsed>` columns) — an absence, not an error
/// (`mtw_last_error_code()` stays `MTW_OK`). Note this is the file's own type
/// opinion, distinct from `mtw_column_kind` (the storage kind: date columns
/// store numerically).
#[no_mangle]
pub extern "C" fn mtw_column_data_type(doc: *const MtwDoc, sheet: i32, col: i32) -> i32 {
    guard_i32(|| {
        let doc = doc_ref(doc)?;
        let c = doc.col(sheet, col)?;
        Ok(c.column_type.map(|t| t as i32).unwrap_or(-1))
    })
}

/// Logical row span of the column: `max(mtw_row_count(sheet),
/// stored_count)`. Equals `mtw_row_count(sheet)` for every well-formed file
/// (columns never outgrow the declared sheet height there); a column longer
/// than the declared height (malformed files) wins, because its data exists.
/// `mtw_read_numeric` / `mtw_missing_mask` require `len` to equal this.
#[no_mangle]
pub extern "C" fn mtw_column_row_count(doc: *const MtwDoc, sheet: i32, col: i32) -> i32 {
    guard_i32(|| {
        let doc = doc_ref(doc)?;
        let c = doc.col(sheet, col)?;
        let ws = sheet_ref(doc, sheet)?;
        i32::try_from(ws.nrows.max(c.values.len())).map_err(|_| MtwErrorCode::MTW_INTERNAL.into())
    })
}

/// Stored value count (legacy sparse v1: the first N_stored rows are stored,
/// the rest are missing; dense columns: equals `mtw_column_row_count`).
#[no_mangle]
pub extern "C" fn mtw_column_stored_count(doc: *const MtwDoc, sheet: i32, col: i32) -> i32 {
    guard_i32(|| {
        let doc = doc_ref(doc)?;
        let c = doc.col(sheet, col)?;
        i32::try_from(c.values.len()).map_err(|_| MtwErrorCode::MTW_INTERNAL.into())
    })
}

/// Decimals-ish field of the numeric format record: u32[5] of the 53-byte v3
/// rest, or the u32 at byte 20 of the 40-byte v1 / 48-byte v2 rest. The
/// field correlates loosely with display decimals (observed 0..3); its exact
/// semantics are not pinned — the raw field is exposed. -1 when the column
/// has no numeric format record (text/empty columns, legacy without
/// fmt_decimals, MTP) — an absence, not an error (`mtw_last_error_code()`
/// stays `MTW_OK`).
#[no_mangle]
pub extern "C" fn mtw_column_decimals(doc: *const MtwDoc, sheet: i32, col: i32) -> i32 {
    guard_i32(|| {
        let doc = doc_ref(doc)?;
        let c = doc.col(sheet, col)?;
        Ok(column_decimals(c))
    })
}

fn column_decimals(c: &Column) -> i32 {
    if let Some(nr) = &c.format.numeric_rest {
        return nr.u32s[5] as i32;
    }
    match c.format.rest.len() {
        40 | 48 => {
            return u32::from_le_bytes(c.format.rest[20..24].try_into().unwrap()) as i32;
        }
        _ => {}
    }
    // Legacy (MTB12/13) columns carry their own decimals field.
    c.metadata
        .get("fmt_decimals")
        .and_then(meta_i64)
        .map(|v| v as i32)
        .unwrap_or(-1)
}

/// Cached extrema of the numeric format record:
/// * v1 (40-byte rest): cached min at byte 24, max at byte 32;
/// * v2 (48-byte rest): same positions;
/// * v3 (53-byte rest): only the max is cached (byte 32; the old min slot is
///   zeroed) — `*out_min` is NaN, `*out_max` the cached max.
/// Writes `*out_min` / `*out_max` when they are non-NULL. Returns 0 when a
/// cached extremum was reported, -1 when the record caches none (absent,
/// missing-sentinel, inverted ±1.001e18 empty-markers, or the 0.0
/// sub-profile) — absence, not an error.
#[no_mangle]
pub extern "C" fn mtw_column_extrema(
    doc: *const MtwDoc,
    sheet: i32,
    col: i32,
    out_min: *mut f64,
    out_max: *mut f64,
) -> i32 {
    guard_i32(|| {
        let doc = doc_ref(doc)?;
        let c = doc.col(sheet, col)?;
        let sentinel = mtw::lzh::MISSING_SENTINEL;
        let (min, max) = match c.format.rest.len() {
            40 | 48 => {
                let min = f64::from_le_bytes(c.format.rest[24..32].try_into().unwrap());
                let max = f64::from_le_bytes(c.format.rest[32..40].try_into().unwrap());
                if min > max || min == sentinel || max == sentinel {
                    return Ok(-1);
                }
                (Some(min), Some(max))
            }
            53 => {
                let Some(nr) = &c.format.numeric_rest else { return Ok(-1) };
                let max = nr.cached_value;
                if max == sentinel || max == 0.0 {
                    return Ok(-1);
                }
                (None, Some(max)) // v3 caches no min -> NaN
            }
            _ => return Ok(-1),
        };
        unsafe {
            if let Some(v) = min {
                if !out_min.is_null() {
                    *out_min = v;
                }
            } else if !out_min.is_null() {
                *out_min = f64::NAN;
            }
            if let Some(v) = max {
                if !out_max.is_null() {
                    *out_max = v;
                }
            }
        }
        Ok(0)
    })
}

fn column_text_width(c: &Column) -> i32 {
    if let Some(v) = c.metadata.get("text_width").and_then(meta_i64) {
        return v as i32;
    }
    if c.format.rest.len() == 16 {
        return u32::from_le_bytes(c.format.rest[12..16].try_into().unwrap()) as i32;
    }
    // Legacy (MTB12/13) text columns: width_chars is the text storage width.
    // (Numeric legacy columns also carry width_chars, but that is a display
    // width, not a text width — only report it for text columns.)
    if c.kind == ColumnKind::Text {
        if let Some(v) = c.metadata.get("width_chars").and_then(meta_i64) {
            return v as i32;
        }
    }
    -1
}

/// Text width of a text column: the v2 text-block width (modern), the
/// u32[3] of the 16-byte text format record (legacy-era v1), the MTP dtype
/// width, or the legacy `width_chars`. -1 when the column has no width fact
/// (numeric/empty columns) — absence, not an error.
#[no_mangle]
pub extern "C" fn mtw_column_text_width(doc: *const MtwDoc, sheet: i32, col: i32) -> i32 {
    guard_i32(|| {
        let doc = doc_ref(doc)?;
        let c = doc.col(sheet, col)?;
        Ok(column_text_width(c))
    })
}

/// Number of values blocks in the values record: 1 = the normal single-block
/// case (also MTP/legacy columns), 0 = none parsed (empty columns, unparsed
/// columns), N = multi-block column (the parser reads only the first; the
/// rest surface as `extra_blocks` metadata).
#[no_mangle]
pub extern "C" fn mtw_column_block_count(doc: *const MtwDoc, sheet: i32, col: i32) -> i32 {
    guard_i32(|| {
        let doc = doc_ref(doc)?;
        let c = doc.col(sheet, col)?;
        i32::try_from(c.blocks).map_err(|_| MtwErrorCode::MTW_INTERNAL.into())
    })
}

// ----------------------------------------------------------- data access

/// Read a numeric column into `out` (exactly `mtw_column_row_count(sheet,
/// col)` doubles): missing cells are NaN (sentinel 1.23456e30 mapped, legacy
/// sparse tail mapped, empty columns all-NaN). `len` smaller than the row
/// count -> `MTW_BUFFER_TOO_SMALL`, larger -> `MTW_OUT_OF_RANGE`. Text
/// columns -> `MTW_BAD_KIND`. Returns 0 on success.
#[no_mangle]
pub extern "C" fn mtw_read_numeric(
    doc: *const MtwDoc,
    sheet: i32,
    col: i32,
    out: *mut f64,
    len: i32,
) -> i32 {
    guard_i32(|| {
        let doc = doc_ref(doc)?;
        if out.is_null() {
            return Err(FfiError::new(MtwErrorCode::MTW_NULL_ARG, "out is NULL"));
        }
        let c = doc.col(sheet, col)?;
        match c.kind {
            ColumnKind::Text | ColumnKind::Unknown => {
                return Err(MtwErrorCode::MTW_BAD_KIND.into());
            }
            ColumnKind::Numeric | ColumnKind::Empty => {}
        }
        let ws = sheet_ref(doc, sheet)?;
        let need = ws.nrows.max(c.values.len());
        let len = usize::try_from(len).map_err(|_| MtwErrorCode::MTW_OUT_OF_RANGE)?;
        if len < need {
            return Err(MtwErrorCode::MTW_BUFFER_TOO_SMALL.into());
        }
        if len > need {
            return Err(MtwErrorCode::MTW_OUT_OF_RANGE.into());
        }
        let slice = unsafe { std::slice::from_raw_parts_mut(out, len) };
        for (i, slot) in slice.iter_mut().enumerate() {
            *slot = match c.values.get(i) {
                Some(Cell::Num(v)) => *v,
                _ => f64::NAN,
            };
        }
        Ok(0)
    })
}

/// Read the missing mask of a column into `out` (exactly
/// `mtw_column_row_count(sheet, col)` bytes): 1 = missing, 0 = value.
/// Numeric columns: sentinel-missing and beyond-stored rows are 1. Text
/// columns: beyond-stored rows are 1, stored cells (including stored `""`)
/// are 0 — the consumer owns the text-missing rule. Empty columns: all 1.
/// Same `len` contract as `mtw_read_numeric`. Returns 0 on success.
#[no_mangle]
pub extern "C" fn mtw_missing_mask(
    doc: *const MtwDoc,
    sheet: i32,
    col: i32,
    out: *mut u8,
    len: i32,
) -> i32 {
    guard_i32(|| {
        let doc = doc_ref(doc)?;
        if out.is_null() {
            return Err(FfiError::new(MtwErrorCode::MTW_NULL_ARG, "out is NULL"));
        }
        let c = doc.col(sheet, col)?;
        let ws = sheet_ref(doc, sheet)?;
        let need = ws.nrows.max(c.values.len());
        let len = usize::try_from(len).map_err(|_| MtwErrorCode::MTW_OUT_OF_RANGE)?;
        if len < need {
            return Err(MtwErrorCode::MTW_BUFFER_TOO_SMALL.into());
        }
        if len > need {
            return Err(MtwErrorCode::MTW_OUT_OF_RANGE.into());
        }
        let slice = unsafe { std::slice::from_raw_parts_mut(out, len) };
        for (i, slot) in slice.iter_mut().enumerate() {
            *slot = match c.values.get(i) {
                Some(Cell::Missing) | None => 1,
                Some(_) => 0,
            };
        }
        Ok(0)
    })
}

/// One text cell (borrowed, NUL-terminated; valid until `mtw_close`).
/// Stored blanks are ""; rows beyond the stored values are "" (text has no
/// sentinel — the consumer applies its own text-missing rule); numeric/empty
/// columns read as "". Cells containing U+0000 are returned truncated at the
/// NUL (C-string view; the JSON never carries cell values either way).
/// NULL on failure (bad handle / out-of-range sheet or column).
#[no_mangle]
pub extern "C" fn mtw_read_text_cell(
    doc: *const MtwDoc,
    sheet: i32,
    col: i32,
    row: i32,
) -> *const c_char {
    guard_ptr(std::ptr::null(), || {
        let doc = doc_ref(doc)?;
        if sheet < 0 || col < 0 || row < 0 {
            return Err(FfiError::new(MtwErrorCode::MTW_OUT_OF_RANGE, "negative index"));
        }
        let key = (sheet as u32, col as u32);
        // Lazily intern the column's text cells as NUL-terminated CStrings
        // (empty Rust strings would otherwise dangle as pointers).
        {
            let cache = &mut doc.text_interns.borrow_mut();
            if !cache.contains_key(&key) {
                let c = doc.col(sheet, col)?;
                let interns: Vec<CString> = c
                    .values
                    .iter()
                    .map(|v| match v {
                        Cell::Text(s) if !s.is_empty() => CString::new(s.as_str()).unwrap_or_else(|_| {
                            // interior NUL: truncate at the first NUL
                            let cut = s.find('\0').unwrap_or(s.len());
                            CString::new(&s[..cut]).unwrap_or_default()
                        }),
                        _ => CString::default(),
                    })
                    .collect();
                cache.insert(key, interns);
            }
        }
        let cache = doc.text_interns.borrow();
        Ok(cache
            .get(&key)
            .and_then(|interns| interns.get(row as usize))
            .map(|s| s.as_ptr())
            .unwrap_or(EMPTY_MSG.as_ptr() as *const c_char))
    })
}

// ------------------------------------------------------------- metadata

/// Exhaustive metadata mirror as one JSON document (owned; free with
/// `mtw_free`). Structure:
///
/// ```text
/// { "document": { kind, kind_code, format_version, saving_app,
///                 worksheet_count, object_count, input_size,
///                 outer_streams: {name: size},                   (MTW/MPJ)
///                 provenance: { compressed_stream, compressed_size,
///                               framing_version, decoded_size,
///                               lzh_blocks, lzh_tokens,
///                               inner_streams: {name: size} } }, (MTW/MPJ)
///   "worksheets": [ { index, name, nrows, ncols_declared, column_count,
///                     saved_version, format_version, tcr, tmod,
///                     descriptor_size, metadata: {...}, deviations: [...],
///                     "columns": [ { number, name, kind, kind_code,
///                                    row_count, stored_count, block_count,
///                                    column_type, description, decimals,
///                                    extrema: {min, max}|null,
///                                    text_width, metadata: {...},
///                                    deviations: [...] } ] } ],
///   "objects": [ { stream, size, class_hint, hex } ],             (MTW/MPJ)
///   "raw_record_forest": [ { stream, size, records: [...] } ] }   (MTW/MPJ)
/// ```
///
/// Beyond the typed handlers this carries: per-column/worksheet deviations,
/// the raw record forest of the inner container (undecoded record types
/// included — new discoveries surface with zero ABI change), raw shared
/// objects, and provenance/debug facts (stream sizes, LZH block stats,
/// values_tags, legacy_values, text trailing bytes). NULL on failure.
#[no_mangle]
pub extern "C" fn mtw_metadata_json(doc: *const MtwDoc) -> *mut c_char {
    guard_ptr(std::ptr::null_mut(), || {
        let doc = doc_ref(doc)?;
        let json = metadata_json(doc).to_json();
        CString::new(json)
            .map(|s| s.into_raw())
            .map_err(|_| FfiError::new(MtwErrorCode::MTW_INTERNAL, "metadata JSON has interior NUL"))
    })
}

// --------------------------------------------------------- JSON builder

/// Full-hex policy for the raw record forest: keep complete payload hex while
/// the inner container is small; above the threshold, cap each payload at
/// 4 KiB with a truncation flag.
const FOREST_FULL_HEX_LIMIT: usize = 8 * 1024 * 1024;
const FOREST_HEX_CAP: usize = 4096;
/// Recursion guard for nested record chains (payloads of payloads...).
const FOREST_MAX_DEPTH: usize = 32;

fn metadata_json(doc: &MtwDoc) -> Meta {
    let mut root = Meta::obj();

    // ---------------------------------------------------------- document
    let mut d = Meta::obj();
    d.set("kind", Meta::str(doc.info.kind_name));
    d.set("kind_code", Meta::Int(doc.info.kind_code as i64));
    d.set("format_version", Meta::Int(doc.info.format_version as i64));
    d.set(
        "saving_app",
        doc.info.saving_app.map(|v| Meta::Int(v as i64)).unwrap_or(Meta::Null),
    );
    d.set("worksheet_count", Meta::Int(doc.sheets.len() as i64));
    let object_count = match (&doc.mtw, &doc.mtp) {
        (Some(x), _) => x.shared_objects.len(),
        (_, Some(m)) => m.constants.len() + m.matrices.len() + m.raw_records.len(),
        _ => 0,
    };
    d.set("object_count", Meta::Int(object_count as i64));
    d.set("input_size", Meta::Int(doc.info.input_size as i64));

    if let Some(mtw) = &doc.mtw {
        let mut outer = Meta::obj();
        for (k, v) in &mtw.outer_streams {
            outer.set(k, Meta::Int(*v as i64));
        }
        d.set("outer_streams", outer);

        let mut prov = Meta::obj();
        match &doc.info.compressed_stream {
            Some(name) => {
                prov.set("compressed_stream", Meta::str(name.clone()));
                prov.set(
                    "compressed_size",
                    mtw.outer_streams.get(name).map(|v| Meta::Int(*v as i64)).unwrap_or(Meta::Null),
                );
            }
            None => {
                prov.set("compressed_stream", Meta::Null);
                prov.set("compressed_size", Meta::Null);
            }
        }
        prov.set(
            "framing_version",
            doc.info.framing_version.map(|v| Meta::Int(v as i64)).unwrap_or(Meta::Null),
        );
        prov.set("decoded_size", Meta::Int(mtw.inner_container.len() as i64));
        match mtw.lzh_stats {
            Some(stats) => {
                prov.set("lzh_blocks", Meta::Int(stats.blocks as i64));
                prov.set("lzh_tokens", Meta::Int(stats.tokens as i64));
            }
            None => {
                prov.set("lzh_blocks", Meta::Null);
                prov.set("lzh_tokens", Meta::Null);
            }
        }
        let mut inv = Meta::obj();
        if let Ok(inner) = mtw::records::InnerContainer::new(&mtw.inner_container) {
            for (name, blob) in inner.all_object_blobs() {
                inv.set(name, Meta::Int(blob.len() as i64));
            }
        }
        prov.set("inner_streams", inv);
        d.set("provenance", prov);
    } else {
        d.set("outer_streams", Meta::obj());
        d.set("provenance", Meta::Null);
    }
    root.set("document", d);

    // -------------------------------------------------------- worksheets
    let mut sheets = Vec::with_capacity(doc.sheets.len());
    for (i, ws) in doc.sheets.iter().enumerate() {
        let mut sm = Meta::obj();
        sm.set("index", Meta::Int(i as i64));
        sm.set("name", Meta::str(ws.name.clone()));
        sm.set("nrows", Meta::Int(ws.nrows as i64));
        sm.set("ncols_declared", Meta::Int(ws.ncols as i64));
        sm.set("column_count", Meta::Int(ws.columns.len() as i64));
        sm.set(
            "saved_version",
            ws.saved_version.map(Meta::Float).unwrap_or(Meta::Null),
        );
        sm.set(
            "format_version",
            ws.format_version.map(Meta::Float).unwrap_or(Meta::Null),
        );
        sm.set("tcr", Meta::Int(info_timestamp(ws, 0)));
        sm.set("tmod", Meta::Int(info_timestamp(ws, 1)));
        let desc_size = ws
            .metadata
            .get("descriptor")
            .and_then(|x| x.get("size"))
            .and_then(meta_i64)
            .unwrap_or(0);
        sm.set("descriptor_size", Meta::Int(desc_size));
        // The meta module's tree, verbatim (descriptor / info / legacy_header
        // / mtp_header / objects / ...).
        sm.set("metadata", ws.metadata.clone());
        sm.set(
            "deviations",
            Meta::Array(ws.deviations.iter().map(|s| Meta::str(s.clone())).collect()),
        );

        let mut cols = Vec::with_capacity(ws.columns.len());
        for c in &ws.columns {
            let mut cm = Meta::obj();
            cm.set("number", Meta::Int(c.number as i64));
            cm.set("name", Meta::str(c.name.clone()));
            cm.set("kind", Meta::str(c.kind.as_str()));
            cm.set(
                "kind_code",
                match c.kind {
                    ColumnKind::Empty => Meta::Int(0),
                    ColumnKind::Numeric => Meta::Int(1),
                    ColumnKind::Text => Meta::Int(2),
                    ColumnKind::Unknown => Meta::Null,
                },
            );
            cm.set("row_count", Meta::Int(ws.nrows.max(c.values.len()) as i64));
            cm.set("stored_count", Meta::Int(c.values.len() as i64));
            cm.set("block_count", Meta::Int(c.blocks as i64));
            cm.set(
                "column_type",
                c.column_type.map(|v| Meta::Int(v as i64)).unwrap_or(Meta::Null),
            );
            cm.set("description", Meta::str(c.description.clone()));
            let decimals = column_decimals(c);
            cm.set(
                "decimals",
                if decimals >= 0 { Meta::Int(decimals as i64) } else { Meta::Null },
            );
            cm.set("extrema", extrema_meta(c));
            let width = column_text_width(c);
            cm.set(
                "text_width",
                if width >= 0 { Meta::Int(width as i64) } else { Meta::Null },
            );
            cm.set("metadata", c.metadata.clone());
            cm.set(
                "deviations",
                Meta::Array(c.deviations.iter().map(|s| Meta::str(s.clone())).collect()),
            );
            cols.push(cm);
        }
        sm.set("columns", Meta::Array(cols));
        sheets.push(sm);
    }
    root.set("worksheets", Meta::Array(sheets));

    // ----------------------------------------------------------- objects
    let mut objects = Vec::new();
    if let Some(mtw) = &doc.mtw {
        for so in &mtw.shared_objects {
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
            objects.push(om);
        }
    }
    root.set("objects", Meta::Array(objects));

    // ------------------------------------------------ raw record forest
    match &doc.mtw {
        Some(mtw) if !mtw.inner_container.is_empty() => {
            root.set("raw_record_forest", record_forest(&mtw.inner_container));
        }
        _ => {
            root.set("raw_record_forest", Meta::Null);
        }
    }
    root
}

fn extrema_meta(c: &Column) -> Meta {
    let sentinel = mtw::lzh::MISSING_SENTINEL;
    let (min, max) = match c.format.rest.len() {
        40 | 48 => {
            let min = f64::from_le_bytes(c.format.rest[24..32].try_into().unwrap());
            let max = f64::from_le_bytes(c.format.rest[32..40].try_into().unwrap());
            if min > max || min == sentinel || max == sentinel {
                return Meta::Null;
            }
            (Some(min), Some(max))
        }
        53 => {
            let Some(nr) = &c.format.numeric_rest else { return Meta::Null };
            let max = nr.cached_value;
            if max == sentinel || max == 0.0 {
                return Meta::Null;
            }
            (None, Some(max))
        }
        _ => return Meta::Null,
    };
    let mut m = Meta::obj();
    m.set("min", min.map(Meta::Float).unwrap_or(Meta::Null)); // null = not cached in v3
    m.set("max", max.map(Meta::Float).unwrap_or(Meta::Null));
    m
}

/// Walk every inner stream as a lenient record chain (records may nest);
/// undecoded payloads are kept as hex so future discoveries need no ABI
/// change. Non-record tails are kept as `trailing_hex`.
fn record_forest(inner: &[u8]) -> Meta {
    let Ok(container) = mtw::records::InnerContainer::new(inner) else {
        return Meta::Null;
    };
    let full = inner.len() <= FOREST_FULL_HEX_LIMIT;
    let mut streams = Vec::new();
    for (name, blob) in container.all_object_blobs() {
        let mut s = Meta::obj();
        s.set("stream", Meta::str(name));
        s.set("size", Meta::Int(blob.len() as i64));
        let mut recs = Vec::new();
        let mut i = 0usize;
        while let Some((ver, payload, nxt)) = mtw::records::read_record(blob, i) {
            recs.push(record_node(i, ver, payload, nxt, full, 0));
            i = nxt;
        }
        s.set("records", Meta::Array(recs));
        if i < blob.len() {
            s.set("trailing_offset", Meta::Int(i as i64));
            let tail = &blob[i..];
            if full || tail.len() <= FOREST_HEX_CAP {
                s.set("trailing_hex", Meta::str(mtw::meta::hex(tail)));
            } else {
                s.set("trailing_hex", Meta::str(mtw::meta::hex(&tail[..FOREST_HEX_CAP])));
                s.set("trailing_hex_truncated", Meta::Bool(true));
            }
        }
        streams.push(s);
    }
    Meta::Array(streams)
}

fn record_node(
    offset: usize,
    version: u32,
    payload: &[u8],
    next: usize,
    full: bool,
    depth: usize,
) -> Meta {
    let mut n = Meta::obj();
    n.set("offset", Meta::Int(offset as i64));
    n.set("version", Meta::Int(version as i64));
    n.set("size", Meta::Int((next - offset) as i64));
    n.set("payload_len", Meta::Int(payload.len() as i64));
    if full || payload.len() <= FOREST_HEX_CAP {
        n.set("payload_hex", Meta::str(mtw::meta::hex(payload)));
    } else {
        n.set("payload_hex", Meta::str(mtw::meta::hex(&payload[..FOREST_HEX_CAP])));
        n.set("payload_hex_truncated", Meta::Bool(true));
    }
    if depth < FOREST_MAX_DEPTH {
        let mut kids = Vec::new();
        let mut i = 0usize;
        while let Some((ver, sub, nxt)) = mtw::records::read_record(payload, i) {
            kids.push(record_node(i, ver, sub, nxt, full, depth + 1));
            i = nxt;
        }
        if !kids.is_empty() {
            n.set("records", Meta::Array(kids));
            if i < payload.len() {
                n.set("trailing_offset", Meta::Int(i as i64));
            }
        }
    } else {
        n.set("records_truncated_depth", Meta::Bool(true));
    }
    n
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    /// Tiny oracle worksheets shipped in the repository (`fixtures/`).
    fn oracle(name: &str) -> String {
        format!("{}/../../fixtures/{name}", env!("CARGO_MANIFEST_DIR"))
    }

    /// Optional corpus directory: drop real-world samples here (see README)
    /// to enable the corpus-optional tests below; they skip quietly otherwise.
    fn corpus_dir(name: &str) -> String {
        format!("{}/../../fixtures/corpus/{name}", env!("CARGO_MANIFEST_DIR"))
    }

    #[test]
    fn open_oracle_and_read() {
        let path = oracle("identity_4c_4r.mtw");
        let cpath = CString::new(path.clone()).unwrap();
        let doc = mtw_open(cpath.as_ptr());
        assert!(!doc.is_null(), "open failed: {:?}", {
            let p = mtw_last_error_message();
            unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
        });
        assert_eq!(mtw_abi_version(), 1);
        assert_eq!(mtw_doc_kind(doc), 0);
        assert_eq!(mtw_doc_format_version(doc), 18);
        assert_eq!(mtw_doc_saving_app(doc), 7);
        assert_eq!(mtw_worksheet_count(doc), 1);
        assert_eq!(mtw_row_count(doc, 0), 4);
        assert_eq!(mtw_column_count(doc, 0), 4);
        // columns A..D, numeric 0/1 values
        let name = mtw_column_name(doc, 0, 0);
        assert!(!name.is_null());
        let s = unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned();
        mtw_free(name as *mut c_void);
        assert_eq!(s, "A");
        assert_eq!(mtw_column_kind(doc, 0, 0), 1);
        // modern-era columns carry the declared data type: numeric = 1
        assert_eq!(mtw_column_data_type(doc, 0, 0), 1);
        let mut buf = [0f64; 4];
        assert_eq!(mtw_read_numeric(doc, 0, 0, buf.as_mut_ptr(), 4), 0);
        // identity: column A = [1, 0, 0, 0]
        assert_eq!(buf, [1.0, 0.0, 0.0, 0.0]);
        // len contract
        assert_eq!(
            mtw_read_numeric(doc, 0, 0, buf.as_mut_ptr(), 3),
            -(MtwErrorCode::MTW_BUFFER_TOO_SMALL as i32)
        );
        assert_eq!(mtw_last_error_code(), MtwErrorCode::MTW_BUFFER_TOO_SMALL as i32);
        assert_eq!(
            mtw_read_numeric(doc, 0, 0, buf.as_mut_ptr(), 5),
            -(MtwErrorCode::MTW_OUT_OF_RANGE as i32)
        );
        // missing mask: identity has no missing cells
        let mut mask = [0u8; 4];
        assert_eq!(mtw_missing_mask(doc, 0, 0, mask.as_mut_ptr(), 4), 0);
        assert_eq!(mask, [0, 0, 0, 0]);
        // metadata JSON parses as JSON-ish (starts with { and ends with })
        let json = mtw_metadata_json(doc);
        assert!(!json.is_null());
        let text = unsafe { CStr::from_ptr(json) }.to_string_lossy().into_owned();
        mtw_free(json as *mut c_void);
        assert!(text.starts_with('{') && text.ends_with('}'));
        assert!(text.contains("\"raw_record_forest\""));
        // out-of-range + NULL handling
        assert_eq!(mtw_column_kind(doc, 0, 99), -(MtwErrorCode::MTW_OUT_OF_RANGE as i32));
        assert_eq!(mtw_doc_kind(std::ptr::null()), -(MtwErrorCode::MTW_NULL_ARG as i32));
        mtw_close(doc);
        mtw_close(std::ptr::null_mut()); // NULL-safe
    }

    #[test]
    fn data_type_metadata() {
        // The declared data type rides along the storage kind: the empty
        // oracle's columns are all-missing numerics, so both kind and
        // column_type read numeric.
        let cpath = CString::new(oracle("empty_3c_4r.mtw")).unwrap();
        let doc = mtw_open(cpath.as_ptr());
        assert!(!doc.is_null());
        assert_eq!(mtw_column_kind(doc, 0, 0), 1);
        assert_eq!(mtw_column_data_type(doc, 0, 0), 1);
        // out of range stays an error, not an absence
        assert_eq!(
            mtw_column_data_type(doc, 0, 99),
            -(MtwErrorCode::MTW_OUT_OF_RANGE as i32)
        );
        mtw_close(doc);
    }

    #[test]
    fn open_mtp_and_read_text() {
        // The corpus MTPs live under fixtures/corpus/extracted_french (optional;
        // see README — the test skips when the corpus is absent).
        let dir = corpus_dir("extracted_french");
        let mut found = None;
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().map(|x| x.eq_ignore_ascii_case("MTP")).unwrap_or(false) {
                    found = Some(p);
                    break;
                }
            }
        }
        let Some(p) = found else { return }; // corpus absent -> skip quietly
        let cpath = CString::new(p.to_string_lossy().into_owned()).unwrap();
        let doc = mtw_open(cpath.as_ptr());
        assert!(!doc.is_null(), "mtp open failed");
        assert_eq!(mtw_doc_kind(doc), 2);
        assert_eq!(mtw_doc_format_version(doc), 0);
        assert_eq!(mtw_worksheet_count(doc), 1);
        assert!(mtw_column_count(doc, 0) > 0);
        // text cell on a numeric column reads ""
        let cell = mtw_read_text_cell(doc, 0, 0, 0);
        assert!(!cell.is_null());
        mtw_close(doc);
    }

    #[test]
    fn error_states_are_stable() {
        assert_eq!(mtw_last_error_code(), 0);
        // A failing call leaves the code; a successful call clears it.
        let bad = CString::new("/nonexistent/nope.mtw").unwrap();
        assert!(mtw_open(bad.as_ptr()).is_null());
        assert_eq!(mtw_last_error_code(), MtwErrorCode::MTW_FILE_NOT_FOUND as i32);
        let msg = mtw_last_error_message();
        assert!(!unsafe { CStr::from_ptr(msg) }.is_empty());
        let good = CString::new(oracle("corners_4c_4r.mtw")).unwrap();
        let doc = mtw_open(good.as_ptr());
        assert!(!doc.is_null());
        assert_eq!(mtw_last_error_code(), 0);
        mtw_close(doc);
    }

    #[test]
    fn legacy_opens_through_the_same_ffi() {
        // One legacy file through the uniform surface (optional corpus; see README).
        let dir = corpus_dir("hanke_mtw");
        let mut found = None;
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().map(|x| x.eq_ignore_ascii_case("MTW")).unwrap_or(false) {
                    found = Some(p);
                    break;
                }
            }
        }
        let Some(p) = found else { return }; // corpus absent -> skip quietly
        let cpath = CString::new(p.to_string_lossy().into_owned()).unwrap();
        let doc = mtw_open(cpath.as_ptr());
        assert!(!doc.is_null(), "legacy open failed: {:?}", {
            let msg = mtw_last_error_message();
            unsafe { CStr::from_ptr(msg) }.to_string_lossy().into_owned()
        });
        assert_eq!(mtw_doc_kind(doc), 0);
        assert!(matches!(mtw_doc_format_version(doc), 12 | 13));
        assert_eq!(mtw_worksheet_count(doc), 1);
        assert!(mtw_column_count(doc, 0) > 0);
        // n/a facts return their absence codes without errors
        assert_eq!(mtw_doc_saving_app(doc), -1);
        assert_eq!(mtw_last_error_code(), 0);
        assert_eq!(mtw_worksheet_tcr(doc, 0), 0);
        assert_eq!(mtw_descriptor_size(doc, 0), 0);
        mtw_close(doc);
    }
}
