use std::fmt;

/// Errors from parsing font programs, CMaps and system font files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FontError {
    /// The data ended before a structure was complete.
    Truncated(&'static str),
    /// A structure holds values that cannot be valid.
    Malformed(&'static str),
    /// Valid data that uses a feature this crate does not implement.
    Unsupported(&'static str),
    /// A bound on recursion depth, operand count, work or allocation size was hit.
    LimitExceeded(&'static str),
    /// Glyph `glyph`'s charstring ran `operations` operations since it last drew or hinted:
    /// more than `limit`, ten times the bytes of the charstring and every subroutine it reached.
    /// Type 1 and Type 2 nest subroutines ten deep, so code that draws can run every byte at
    /// every depth the formats allow and still have drawn; past that it only repeats itself.
    Unproductive {
        glyph: u32,
        operations: u64,
        limit: u64,
    },
    /// A required table, entry or glyph is absent.
    Missing(&'static str),
    /// Reading a font file from disk failed.
    Io(String),
}

impl fmt::Display for FontError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FontError::Truncated(what) => write!(f, "truncated font data: {what}"),
            FontError::Malformed(what) => write!(f, "malformed font data: {what}"),
            FontError::Unsupported(what) => write!(f, "unsupported font feature: {what}"),
            FontError::LimitExceeded(what) => write!(f, "font limit exceeded: {what}"),
            FontError::Unproductive {
                glyph,
                operations,
                limit,
            } => write!(
                f,
                "glyph {glyph} ran {operations} charstring operations without drawing or hinting; \
                 its code, run at each of the ten subroutine levels the format allows, runs at \
                 most {limit}"
            ),
            FontError::Missing(what) => write!(f, "missing font data: {what}"),
            FontError::Io(msg) => write!(f, "font file error: {msg}"),
        }
    }
}

impl std::error::Error for FontError {}

pub type Result<T, E = FontError> = std::result::Result<T, E>;
