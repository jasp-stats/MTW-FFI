//! Error types for the `mtw` crate.
//!
//! Everything user-facing is [`MtwError`]; the library never panics on
//! malformed input — every failure path returns `Result`.

use std::fmt;

/// Errors produced while reading MTW/MPJ/MTP data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MtwError {
    /// The input is not a recognizable MTW/MPJ/MTP artifact.
    NotRecognized(String),
    /// The OLE/CFBF container could not be parsed.
    Container(String),
    /// No usable compressed data stream in the container.
    NoDataStream,
    /// LZH decompression failure (framing or bitstream level).
    Lzh(String),
    /// The decoded payload is not an inner CFB container.
    InnerContainer(String),
    /// Record-layer failure (inner grammar violated beyond lenient recovery).
    Record(String),
    /// MTP text parse failure.
    Mtp(String),
    /// Legacy (MTB12/13) stream parse failure.
    Legacy(String),
    /// I/O wrapper.
    Io(String),
    /// A hard size limit was exceeded (decompression bomb guard).
    LimitExceeded(String),
}

impl fmt::Display for MtwError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MtwError::NotRecognized(m) => write!(f, "not a recognized Minitab file: {m}"),
            MtwError::Container(m) => write!(f, "CFBF container error: {m}"),
            MtwError::NoDataStream => {
                write!(f, "no Compressed/Data or Data stream (legacy MTW?)")
            }
            MtwError::Lzh(m) => write!(f, "LZH decompression error: {m}"),
            MtwError::InnerContainer(m) => write!(f, "inner container error: {m}"),
            MtwError::Record(m) => write!(f, "record layer error: {m}"),
            MtwError::Mtp(m) => write!(f, "MTP parse error: {m}"),
            MtwError::Legacy(m) => write!(f, "legacy worksheet error: {m}"),
            MtwError::Io(m) => write!(f, "io error: {m}"),
            MtwError::LimitExceeded(m) => write!(f, "limit exceeded: {m}"),
        }
    }
}

impl std::error::Error for MtwError {}

impl MtwError {
    /// The bare message without the category prefix (used e.g. for the
    /// `<unparsed ...>` column names).
    pub fn message(&self) -> &str {
        match self {
            MtwError::NotRecognized(m)
            | MtwError::Container(m)
            | MtwError::Lzh(m)
            | MtwError::InnerContainer(m)
            | MtwError::Record(m)
            | MtwError::Mtp(m)
            | MtwError::Legacy(m)
            | MtwError::Io(m)
            | MtwError::LimitExceeded(m) => m,
            MtwError::NoDataStream => "no Compressed/Data or Data stream (legacy MTW?)",
        }
    }
}

impl From<std::io::Error> for MtwError {
    fn from(e: std::io::Error) -> Self {
        MtwError::Io(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, MtwError>;
