use std::fmt;

/// Errors returned by the DjVu decoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Input does not begin with a valid DjVu `AT&TFORM` header.
    InvalidHeader,
    /// Unexpected end of input while parsing a chunk or bitstream.
    UnexpectedEof,
    /// Malformed IFF85 container structure or chunk length.
    InvalidContainer(String),
    /// Indirect (multi-file) DjVu documents are not supported.
    UnsupportedIndirectDocument,
    /// Unsupported DjVu chunk or codec variant (e.g. `Smmr`, `BGjp`, `FGjp`).
    UnsupportedFormat(String),
    /// Requested page index is out of range.
    PageOutOfBounds { index: usize, count: usize },
    /// Malformed `INFO` chunk.
    InvalidInfo(String),
    /// Malformed `DIRM` directory chunk.
    InvalidDirectory(String),
    /// Malformed `BZZ` compressed stream.
    InvalidBzz(String),
    /// Malformed `JB2` (`Sjbz`/`Djbz`) stream.
    InvalidJb2(String),
    /// Malformed `IW44` (`BG44`/`FG44`/`TH44`/`PM44`/`BM44`) stream.
    InvalidIw44(String),
    /// Malformed `FGbz` palette chunk.
    InvalidPalette(String),
    /// Malformed `TXTa`/`TXTz` text chunk.
    InvalidText(String),
    /// Malformed `NAVM` outline chunk.
    InvalidOutline(String),
    /// Missing or cyclic `INCL` shared component reference.
    InvalidInclude(String),
    /// Invalid render parameters (such as reduction outside `1..=12` or wrong buffer size).
    InvalidRenderRequest(String),
    /// Input exceeded a configured safety limit.
    LimitExceeded(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidHeader => write!(f, "invalid DjVu header (expected AT&TFORM)"),
            Error::UnexpectedEof => write!(f, "unexpected end of DjVu input"),
            Error::InvalidContainer(msg) => write!(f, "invalid IFF85 container: {msg}"),
            Error::UnsupportedIndirectDocument => {
                write!(f, "indirect multi-file DjVu documents are not supported")
            }
            Error::UnsupportedFormat(msg) => write!(f, "unsupported DjVu format: {msg}"),
            Error::PageOutOfBounds { index, count } => {
                write!(f, "page index {index} out of bounds (page count: {count})")
            }
            Error::InvalidInfo(msg) => write!(f, "invalid INFO chunk: {msg}"),
            Error::InvalidDirectory(msg) => write!(f, "invalid DIRM chunk: {msg}"),
            Error::InvalidBzz(msg) => write!(f, "invalid BZZ stream: {msg}"),
            Error::InvalidJb2(msg) => write!(f, "invalid JB2 stream: {msg}"),
            Error::InvalidIw44(msg) => write!(f, "invalid IW44 stream: {msg}"),
            Error::InvalidPalette(msg) => write!(f, "invalid FGbz palette: {msg}"),
            Error::InvalidText(msg) => write!(f, "invalid hidden text chunk: {msg}"),
            Error::InvalidOutline(msg) => write!(f, "invalid NAVM outline: {msg}"),
            Error::InvalidInclude(msg) => write!(f, "invalid INCL reference: {msg}"),
            Error::InvalidRenderRequest(msg) => write!(f, "invalid render request: {msg}"),
            Error::LimitExceeded(what) => write!(f, "decoder limit exceeded: {what}"),
        }
    }
}

impl std::error::Error for Error {}

/// Convenience result alias for DjVu operations.
pub type Result<T> = std::result::Result<T, Error>;
