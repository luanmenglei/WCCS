use reqwest::{StatusCode, blocking::Response};
use std::fmt;

#[derive(Debug)]
pub(crate) struct HttpStatusError(pub StatusCode);

impl fmt::Display for HttpStatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WCCS HTTP {}", self.0)
    }
}

impl std::error::Error for HttpStatusError {}

pub(crate) trait SuccessResponse: Sized {
    fn require_success(self) -> Result<Self, HttpStatusError>;
}

impl SuccessResponse for Response {
    fn require_success(self) -> Result<Self, HttpStatusError> {
        if self.status().is_success() {
            Ok(self)
        } else {
            Err(HttpStatusError(self.status()))
        }
    }
}

/// Small confirmations never contain a manifest. Bound the bytes even without Content-Length.
pub(crate) fn read_ack<T: serde::de::DeserializeOwned>(
    response: Response,
) -> crate::host::Result<T> {
    use std::io::Read;
    const MAX_BYTES: u64 = 16 * 1024;
    let mut bytes = Vec::new();
    response
        .require_success()?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("http_ack_too_large".into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}
