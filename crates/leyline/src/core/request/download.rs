use std::path::Path;
use std::sync::Arc;

use futures_util::FutureExt;
use http::{Method, StatusCode, header};
use sha2::{Digest, Sha256};

use super::RequestBuilder;
use crate::core::atomic;
use crate::core::response::Response;
use crate::core::retry::RetryPlan;
use crate::error::{Error, Kind, Result};
use crate::profile::Encoding;

mod file;
#[cfg(test)]
#[path = "download_tests.rs"]
mod tests;
use file::{Metadata, Partial};

type Progress = Arc<dyn Fn(u64, Option<u64>) + Send + Sync>;

#[derive(Clone)]
pub(super) struct Download {
    checksum: Option<[u8; 32]>,
    progress: Option<Progress>,
    resume: bool,
}

impl Default for Download {
    fn default() -> Self {
        Self {
            checksum: None,
            progress: None,
            resume: true,
        }
    }
}

impl RequestBuilder {
    /// Verifies the SHA-256 of a download before replacing the destination file.
    pub fn sha256(mut self, checksum: [u8; 32]) -> Self {
        self.draft
            .build_extras_mut()
            .download
            .get_or_insert_default()
            .checksum = Some(checksum);
        self
    }
    /// Calls `progress` during a download with the bytes written to the file so far and the complete length in bytes, which is `None` when the server does not declare it.
    pub fn progress(mut self, progress: impl Fn(u64, Option<u64>) + Send + Sync + 'static) -> Self {
        self.draft
            .build_extras_mut()
            .download
            .get_or_insert_default()
            .progress = Some(Arc::new(progress));
        self
    }
    /// Enables resuming a prior download, on by default for RequestBuilder::download_to.
    pub fn resume(mut self, resume: bool) -> Self {
        self.draft
            .build_extras_mut()
            .download
            .get_or_insert_default()
            .resume = resume;
        self
    }
    /// Downloads atomically, retries a dropped transfer under the retry policy, and resumes a saved prefix only when a strong ETag still matches.
    pub async fn download_to(mut self, path: impl AsRef<Path>) -> Result<u64> {
        let options = self
            .draft
            .build
            .as_deref_mut()
            .and_then(|b| b.download.take())
            .unwrap_or_default();
        let (key, legacy_key) = self.prepare_download()?;
        let target = path.as_ref().to_path_buf();
        let retry = self.draft.carry.take_retry_policy(&self.session);
        self.draft.carry.overrides_mut().retry_policy = Some(crate::core::retry::Retry::unset());
        let deadline = self.session.deadline(self.draft.carry.timeouts());
        let mut attempt = 0;
        loop {
            deadline.check()?;
            let result = self
                .next_transfer()
                .transfer_to(target.clone(), key, legacy_key, options.clone())
                .await;
            let failed = match result {
                Ok(written) => return Ok(written),
                Err(TransferFailure::Status(response)) => Ok(response),
                Err(TransferFailure::Error(error)) => Err(error),
            };
            match retry.plan(&failed, attempt) {
                RetryPlan::Backoff(wait) if wait < deadline.remaining() => {
                    super::send::sleep_backoff(&self.session, &deadline, wait).await?;
                }
                _ => {
                    return match failed {
                        Ok(response) => {
                            response.error_for_status()?;
                            Err(bad_range())
                        }
                        Err(error) => Err(error),
                    };
                }
            }
            attempt += 1;
        }
    }

    fn next_transfer(&self) -> Self {
        Self {
            session: self.session.clone(),
            draft: self
                .draft
                .again(crate::wire::Body::default(), self.draft.headers.clone()),
        }
    }

    async fn transfer_to(
        mut self,
        target: std::path::PathBuf,
        key: [u8; 32],
        legacy_key: Option<[u8; 32]>,
        options: Box<Download>,
    ) -> std::result::Result<u64, TransferFailure> {
        let resume = options.resume;
        let partial = Arc::new(
            atomic::blocking(move |_| Partial::open(target, key, legacy_key, resume))
                .await
                .map_err(TransferFailure::Error)?,
        );
        let old = partial.metadata();
        let offset = old.as_ref().map_or(0, |metadata| metadata.offset);
        if offset > self.draft.carry.body_rules.max_body_size as u64 {
            return Err(TransferFailure::Error(limit()));
        }
        self.resume_headers(old.as_ref())
            .map_err(TransferFailure::Error)?;
        let checksum = options.checksum.is_some() && offset > 0;
        let (response, digest) = if checksum {
            let part = Arc::clone(&partial);
            let active = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let flag = Arc::clone(&active);
            let mut hash_task =
                tokio::task::spawn_blocking(move || part.prefix(&atomic::Waiting::from_flag(flag)));
            let send = self.send();
            tokio::pin!(send);
            let (resp, hash_res) = tokio::select! {
                resp = &mut send => {
                    match resp {
                        Ok(response) => {
                            let hash_res = hash_task
                                .await
                                .map_err(|e| crate::error::Error::from(std::io::Error::other(e)))
                                .and_then(|r| r);
                            (Ok(response), hash_res)
                        }
                        Err(err) => {
                            active.store(false, std::sync::atomic::Ordering::Release);
                            drop(hash_task.await);
                            return Err(TransferFailure::Error(err));
                        }
                    }
                }
                hash_res = &mut hash_task => {
                    let hash_res = hash_res
                        .map_err(|e| crate::error::Error::from(std::io::Error::other(e)))
                        .and_then(|r| r);
                    match hash_res {
                        Ok(digest) => (send.await, Ok(digest)),
                        Err(err) => return Err(TransferFailure::Error(err)),
                    }
                }
            };
            (
                resp.map_err(TransferFailure::Error)?,
                hash_res.map_err(TransferFailure::Error)?,
            )
        } else {
            (
                self.send().await.map_err(TransferFailure::Error)?,
                Sha256::new(),
            )
        };
        let (metadata, append) = match metadata(&response, key, old.as_ref()) {
            Ok(meta) => meta,
            Err(MetadataFailure::Status) => return Err(TransferFailure::Status(response)),
            Err(MetadataFailure::Error(error)) => return Err(TransferFailure::Error(error)),
        };
        if metadata
            .total
            .is_some_and(|total| total > response.parts.compression.max_body_size as u64)
        {
            return Err(TransferFailure::Error(limit()));
        }
        let copy = metadata.clone();
        let part = Arc::clone(&partial);
        atomic::blocking(move |_| part.begin(copy, append))
            .await
            .map_err(TransferFailure::Error)?;
        let digest = if append { digest } else { Sha256::new() };
        transfer(response, partial, (metadata, digest), options)
            .await
            .map_err(TransferFailure::Error)
    }

    fn prepare_download(&mut self) -> Result<([u8; 32], Option<[u8; 32]>)> {
        if self.draft.method != Method::GET
            || self.draft.body.len_hint() != Some(0)
            || self.draft.headers.get(header::RANGE.as_str()).is_some()
            || self.draft.headers.get(header::IF_RANGE.as_str()).is_some()
        {
            return Err(Error::config(
                "download_to requires GET without a body or caller range headers",
            ));
        }
        self.draft
            .headers
            .set(header::ACCEPT_ENCODING, Encoding::IDENTITY)?;
        self.draft.carry.body_rules.decode = false;
        self.draft.carry.stream_response = true;
        self.prepare_in_place()?;
        let url = self
            .draft
            .url()
            .expect("invariant: download prepares its URL");
        self.session.download_keys(&url, &self.draft.headers)
    }

    fn resume_headers(&mut self, metadata: Option<&Metadata>) -> Result<()> {
        let Some(metadata) = metadata.filter(|metadata| metadata.offset > 0) else {
            return Ok(());
        };
        let etag = metadata
            .etag
            .as_deref()
            .expect("invariant: saved prefix has a strong ETag");
        if metadata.total == Some(metadata.offset) {
            return self.draft.headers.set(header::IF_NONE_MATCH, etag);
        }
        self.draft
            .headers
            .set(header::RANGE, format!("bytes={}-", metadata.offset))?;
        self.draft.headers.set(header::IF_RANGE, etag)
    }
}

const WRITE_BATCH: usize = 64;

async fn transfer(
    response: Response,
    partial: Arc<Partial>,
    (metadata, mut digest): (Metadata, Sha256),
    options: Box<Download>,
) -> Result<u64> {
    let cap = response.parts.compression.max_body_size as u64;
    let checksum = options.checksum.is_some();
    let mut written = partial.metadata().map_or(0, |metadata| metadata.offset);
    let mut body = response.bytes_stream()?;
    notify(&options, written, metadata.total);
    let complete = metadata.total == Some(written);
    while !complete && let Some(first) = body.next().await {
        let mut batch = vec![first];
        while batch.len() < WRITE_BATCH
            && let Some(Some(next)) = body.next().now_or_never()
        {
            batch.push(next);
        }
        let remaining = cap.saturating_sub(written).min(
            metadata
                .total
                .map_or(u64::MAX, |total| total.saturating_sub(written)),
        );
        for chunk in append(Arc::clone(&partial), batch, remaining).await? {
            if checksum {
                digest.update(&chunk);
            }
            written += chunk.len() as u64;
            notify(&options, written, metadata.total);
        }
    }
    verify_length(written, metadata.total)?;
    verify_checksum(Arc::clone(&partial), digest, options.checksum).await?;
    atomic::blocking(move |waiting| partial.commit(waiting)).await?;
    Ok(written)
}

async fn append(
    partial: Arc<Partial>,
    batch: Vec<Result<bytes::Bytes>>,
    remaining: u64,
) -> Result<Vec<bytes::Bytes>> {
    let mut chunks = Vec::with_capacity(batch.len());
    let mut failure = None;
    for chunk in batch {
        match chunk {
            Ok(chunk) => chunks.push(chunk),
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    if chunks.iter().map(|chunk| chunk.len() as u64).sum::<u64>() > remaining {
        return Err(limit());
    }
    let failed = failure.is_some();
    let chunks = atomic::blocking(move |_| {
        for chunk in &chunks {
            partial.write(chunk)?;
        }
        if failed {
            partial.checkpoint()?;
        }
        Ok(chunks)
    })
    .await?;
    failure.map_or(Ok(chunks), Err)
}

fn verify_length(written: u64, total: Option<u64>) -> Result<()> {
    if total.is_some_and(|total| total != written) {
        return Err(Error::new(Kind::Body)
            .with_message("download length does not match the representation"));
    }
    Ok(())
}

async fn verify_checksum(
    partial: Arc<Partial>,
    digest: Sha256,
    expected: Option<[u8; 32]>,
) -> Result<()> {
    if let Some(expected) = expected
        && <[u8; 32]>::from(digest.finalize()) != expected
    {
        atomic::blocking(move |_| partial.discard()).await?;
        return Err(Error::new(Kind::Body).with_message("download SHA-256 mismatch"));
    }
    Ok(())
}

enum TransferFailure {
    Status(Response),
    Error(Error),
}

enum MetadataFailure {
    Status,
    Error(Error),
}

fn metadata(
    response: &Response,
    key: [u8; 32],
    old: Option<&Metadata>,
) -> std::result::Result<(Metadata, bool), MetadataFailure> {
    if crate::wire::is_error_status(response.status().as_u16())
        && !(response.status() == StatusCode::RANGE_NOT_SATISFIABLE
            && complete_prefix(old, response).is_some())
    {
        return Err(MetadataFailure::Status);
    }
    if !response.content_coding().is_identity() {
        return Err(MetadataFailure::Error(Error::new(Kind::Body).with_message(
            "resumable download requires identity content encoding",
        )));
    }
    let mut etag = response
        .header(header::ETAG.as_str())
        .filter(|etag| strong_etag(etag))
        .map(str::to_owned);
    let (total, append) = match response.status() {
        StatusCode::OK if !response.headers().contains_key(header::CONTENT_RANGE) => {
            (response.content_length(), false)
        }
        StatusCode::NOT_MODIFIED => {
            let old = saved(old, response, &etag, |old| old.total == Some(old.offset))
                .map_err(MetadataFailure::Error)?;
            (old.total, true)
        }
        StatusCode::PARTIAL_CONTENT => {
            let old = saved(old, response, &etag, |_| true).map_err(MetadataFailure::Error)?;
            (
                Some(remainder(response, old).map_err(MetadataFailure::Error)?),
                true,
            )
        }
        StatusCode::RANGE_NOT_SATISFIABLE if let Some(old) = complete_prefix(old, response) => {
            etag.clone_from(&old.etag);
            (Some(old.offset), true)
        }
        _ => return Err(MetadataFailure::Error(bad_range())),
    };
    Ok((
        Metadata {
            version: file::MetadataVersion::default(),
            request: key,
            url: response.url().to_string(),
            etag,
            total,
            offset: 0,
        },
        append,
    ))
}

fn saved<'a>(
    old: Option<&'a Metadata>,
    response: &Response,
    etag: &Option<String>,
    accept: impl Fn(&Metadata) -> bool,
) -> Result<&'a Metadata> {
    old.filter(|old| {
        old.offset > 0 && accept(old) && old.url == response.url().as_str() && *etag == old.etag
    })
    .ok_or_else(bad_range)
}

fn complete_prefix<'a>(old: Option<&'a Metadata>, response: &Response) -> Option<&'a Metadata> {
    old.filter(|old| {
        old.offset > 0
            && old.total.is_none()
            && old.url == response.url().as_str()
            && response
                .header(header::ETAG.as_str())
                .is_none_or(|got| old.etag.as_deref() == Some(got))
            && unsatisfied_total(response) == Some(old.offset)
    })
}

fn remainder(response: &Response, old: &Metadata) -> Result<u64> {
    let total = range(
        response
            .header(header::CONTENT_RANGE.as_str())
            .ok_or_else(bad_range)?,
        old.offset,
    )
    .ok_or_else(bad_range)?;
    if old.total.is_some_and(|previous| previous != total) {
        return Err(bad_range());
    }
    Ok(total)
}

fn range_matches(start: u64, end: u64, total: u64, offset: u64) -> Option<u64> {
    (start == offset && start <= end && end.checked_add(1)? == total).then_some(total)
}

fn range(value: &str, offset: u64) -> Option<u64> {
    let (span, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (start, end) = span.split_once('-')?;
    let (start, end, total) = (
        crate::util::parse_ascii_u64(start)?,
        crate::util::parse_ascii_u64(end)?,
        crate::util::parse_ascii_u64(total)?,
    );
    range_matches(start, end, total, offset)
}

fn unsatisfied_total(response: &Response) -> Option<u64> {
    let total = response
        .header(header::CONTENT_RANGE.as_str())?
        .strip_prefix("bytes */")?;
    crate::util::parse_ascii_u64(total)
}

fn strong_etag(value: &str) -> bool {
    value.len() >= 2
        && value.starts_with('"')
        && value.ends_with('"')
        && value.as_bytes()[1..value.len() - 1]
            .iter()
            .all(|byte| *byte == 0x21 || (0x23..=0x7e).contains(byte) || *byte >= 0x80)
}

fn notify(options: &Download, written: u64, total: Option<u64>) {
    if let Some(progress) = &options.progress {
        progress(written, total);
    }
}
fn bad_range() -> Error {
    Error::new(Kind::Body)
        .with_message("download response does not match the saved byte range and validator")
}
fn limit() -> Error {
    Error::new(Kind::BodyLimit)
        .with_message("download exceeds the complete representation size limit")
}

#[cfg(kani)]
#[path = "download_proofs.rs"]
mod proofs;
