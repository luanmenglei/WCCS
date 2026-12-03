//! Per-owner upload admission and bounded chunk reads.
use crate::{ApiError, ApiResult};
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

pub(crate) struct UploadOwners {
    per_owner: usize,
    owners: Mutex<HashMap<String, Weak<Semaphore>>>,
}

impl UploadOwners {
    pub(crate) fn new(per_owner: usize) -> Self {
        Self {
            per_owner,
            owners: Mutex::default(),
        }
    }

    pub(crate) async fn try_acquire(
        &self,
        owner: String,
        message: &'static str,
    ) -> ApiResult<OwnedSemaphorePermit> {
        let mut owners = self.owners.lock().await;
        // Permits own the semaphore. Forget idle owners on the next admission.
        owners.retain(|_, slots| slots.strong_count() != 0);
        let slots = owners
            .get(&owner)
            .and_then(Weak::upgrade)
            .unwrap_or_else(|| {
                let slots = Arc::new(tokio::sync::Semaphore::new(self.per_owner));
                owners.insert(owner, Arc::downgrade(&slots));
                slots
            });
        slots
            .try_acquire_owned()
            .map_err(|_| ApiError::new(429, message))
    }
}

pub(crate) async fn read_chunk(
    headers: &axum::http::HeaderMap,
    body: axum::body::Body,
    expected: usize,
    timeout: std::time::Duration,
) -> ApiResult<Vec<u8>> {
    use futures_util::TryStreamExt;
    if let Some(header) = headers.get(axum::http::header::CONTENT_LENGTH) {
        let declared = header
            .to_str()
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| ApiError::bad("上传分块长度无效"))?;
        if declared > wccs_protocol::distribution::CHUNK_SIZE as u64 {
            return Err(ApiError::new(413, "上传分块超过大小限制"));
        }
        if declared != expected as u64 {
            return Err(ApiError::bad("上传分块长度不匹配"));
        }
    }
    let receive = async {
        let mut frames = body.into_data_stream();
        let mut bytes = Vec::with_capacity(expected);
        while let Some(frame) = frames
            .try_next()
            .await
            .map_err(|_| ApiError::bad("上传分块接收失败"))?
        {
            if frame.len() > expected - bytes.len() {
                return Err(ApiError::new(413, "上传分块超过清单长度"));
            }
            bytes.extend_from_slice(&frame);
        }
        if bytes.len() != expected {
            return Err(ApiError::bad("上传分块长度不匹配"));
        }
        Ok(bytes)
    };
    tokio::time::timeout(timeout, receive)
        .await
        .map_err(|_| ApiError::new(408, "上传分块接收超时，请重试"))?
}
