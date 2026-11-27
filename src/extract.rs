//! Request validation with the error bodies SPEC.md requires.

use serde_json::Value;

use crate::error::AppError;

/// Mirrors JavaScript's `Number(s)` followed by "positive integer" checks, as the Node reference does.
pub fn parse_positive_int(s: &str) -> Option<i64> {
    let n: f64 = s.trim().parse().ok()?;
    (n.is_finite() && n > 0.0 && n.fract() == 0.0).then_some(n as i64)
}

/// A JSON request body, parsed like Express's `express.json()`: without an
/// `application/json` content type (or with an empty body) there is no body (`None`);
/// otherwise it must be a JSON object or array.
pub fn json_body(is_json: bool, bytes: &[u8]) -> Result<Option<Value>, AppError> {
    if !is_json {
        return Ok(None);
    }
    match bytes.iter().find(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r')) {
        None => Ok(None),
        Some(b'{' | b'[') => serde_json::from_slice(bytes).map(Some).map_err(|_| AppError::MalformedJson),
        Some(_) => Err(AppError::MalformedJson),
    }
}
