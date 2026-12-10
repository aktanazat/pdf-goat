//! Exact page geometry belongs to the bytes the user selected, not a fresh text search.

use sha2::{Digest, Sha256};

use crate::GoatError;

pub fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn require_sha256(bytes: &[u8], expected: &str) -> Result<String, GoatError> {
    if expected.len() != 64 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(GoatError::message(
            "--if-sha256 must be the complete source SHA-256",
        ));
    }
    let actual = sha256(bytes);
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(GoatError::message(
            "source bytes changed; select the original document again",
        ));
    }
    Ok(actual)
}

/// One-based page, followed by exactly N finite coordinates. Never truncate extra coordinates,
/// normalize a reversed rectangle, or infer a page from the currently visible reader.
pub fn coordinates<const N: usize>(value: &str) -> Result<(usize, [f64; N]), GoatError> {
    let invalid = || {
        GoatError::message(
            "selection must contain a positive page number, a colon, and the exact finite coordinates",
        )
    };
    let (page, values) = value.split_once(':').ok_or_else(invalid)?;
    let page: usize = page.parse().map_err(|_| invalid())?;
    if page == 0 {
        return Err(invalid());
    }
    let mut coordinates = [0.0_f64; N];
    let mut values = values.split(',');
    for coordinate in &mut coordinates {
        *coordinate = values
            .next()
            .ok_or_else(invalid)?
            .trim()
            .parse()
            .map_err(|_| invalid())?;
        if !coordinate.is_finite() {
            return Err(invalid());
        }
    }
    if values.next().is_some() {
        return Err(invalid());
    }
    Ok((page - 1, coordinates))
}
