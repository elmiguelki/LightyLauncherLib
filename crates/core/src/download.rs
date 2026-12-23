// Copyright (c) 2025 Hamadi
// Licensed under the MIT License

//! HTTP download helpers built on top of the shared `HTTP_CLIENT`.

use std::path::Path;

use tokio::fs;
use tokio::io::AsyncWriteExt;
use reqwest::header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_RANGE, ETAG, LAST_MODIFIED, RANGE};
use reqwest::StatusCode;

use crate::errors::{DownloadError, DownloadResult};
use crate::hosts::{HTTP_CLIENT, RAW_HTTP_CLIENT, build_fallback_urls};
use crate::trace_debug;

/// Streams `url` to `path` chunk by chunk. No progress callback —
/// reserved for small artefacts (modpack archives, single mod files).
pub async fn download_file_untracked(url: &str, path: impl AsRef<Path>) -> DownloadResult<()> {
    let path = path.as_ref().to_owned();
    let mut last_error = None;

    for candidate in build_fallback_urls(url) {
        match download_untracked_once(&HTTP_CLIENT, &candidate, &path).await {
            Ok(_) => return Ok(()),
            Err(e) => {
                let should_retry_raw = is_decode_error(&e);
                last_error = Some(e);

                if should_retry_raw {
                    trace_debug!(
                        url = %candidate,
                        "Response decode failed; retrying download without automatic decompression"
                    );

                    match download_untracked_once(&RAW_HTTP_CLIENT, &candidate, &path).await {
                        Ok(_) => return Ok(()),
                        Err(raw_err) => {
                            last_error = Some(raw_err);
                        }
                    }
                }
            }
        }
    }

    Err(last_error.unwrap_or_else(|| {
        DownloadError::Io(std::io::Error::new(
            std::io::ErrorKind::Other,
            "No candidates available for download",
        ))
    }))
}

fn is_decode_error(err: &DownloadError) -> bool {
    match err {
        DownloadError::Http(http_err) => http_err.is_decode(),
        _ => false,
    }
}

async fn download_untracked_once(
    client: &reqwest::Client,
    url: &str,
    path: &Path,
) -> DownloadResult<()> {
    let mut response = client
        .get(url)
        .header(ACCEPT_ENCODING, "identity")
        .send()
        .await?
        .error_for_status()?;

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await?;
    }

    let mut file = fs::File::create(path).await?;
    while let Some(chunk) = response.chunk().await? {
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    Ok(())
}

/// Downloads `url` into an in-memory buffer and reports progress after
/// every chunk via `on_progress(downloaded_bytes, total_bytes)`. The
/// total is `0` when the server doesn't expose `Content-Length`.
pub async fn download_file<F>(url: &str, on_progress: F) -> DownloadResult<Vec<u8>>
where
    F: Fn(u64, u64),
{
    let trimmed = url.trim();
    trace_debug!("Downloading {trimmed}");

    let mut last_error = None;

    for candidate in build_fallback_urls(url) {
        let mut response = match download_streaming_once(&HTTP_CLIENT, candidate.trim()).await {
            Ok(response) => response,
            Err(e) => {
                if is_decode_error(&e) {
                    trace_debug!(
                        url = %candidate,
                        "Response decode failed; retrying streaming download without automatic decompression"
                    );
                    match download_streaming_once(&RAW_HTTP_CLIENT, candidate.trim()).await {
                        Ok(response) => response,
                        Err(raw_err) => {
                            last_error = Some(raw_err);
                            continue;
                        }
                    }
                } else {
                    last_error = Some(e);
                    continue;
                }
            }
        };

        trace_debug!("Response received from url");

        let encoding = response
            .headers()
            .get(CONTENT_ENCODING)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("identity");
        let is_identity = encoding.eq_ignore_ascii_case("identity");
        let max_len = if is_identity {
            response.content_length().unwrap_or(0)
        } else {
            0
        };
        let mut output = Vec::with_capacity(max_len as usize);
        let mut curr_len = 0;

        on_progress(0, max_len);

        trace_debug!("Reading data from response chunk...");
        while let Some(data) = response.chunk().await? {
            output.extend_from_slice(&data);
            curr_len += data.len();
            if max_len > 0 {
                let capped = (curr_len as u64).min(max_len);
                on_progress(capped, max_len);
            } else {
                on_progress(curr_len as u64, max_len);
            }
        }

        trace_debug!("Downloaded file");
        return Ok(output);
    }

    Err(last_error.unwrap_or_else(|| {
        DownloadError::Io(std::io::Error::new(
            std::io::ErrorKind::Other,
            "No candidates available for download",
        ))
    }))
}

async fn download_streaming_once(
    client: &reqwest::Client,
    url: &str,
) -> DownloadResult<reqwest::Response> {
    Ok(client
        .get(url)
        .header(ACCEPT_ENCODING, "identity")
        .send()
        .await?
        .error_for_status()?)
}

/// An in-memory download that keeps what it already received when the connection drops, so that the next
/// [`Self::advance`] asks the server only for the rest.
pub struct ResumableDownload {
    url: String,
    bytes: Vec<u8>,
    total: u64,
    /// `ETag` and `Last-Modified` of the file the bytes belong to.
    validators: Validators,
}

type Validators = (Option<String>, Option<String>);

impl ResumableDownload {
    pub fn new(url: impl Into<String>) -> Self {
        Self { url: url.into(), bytes: Vec::new(), total: 0, validators: (None, None) }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// Bytes received so far.
    pub fn received(&self) -> u64 {
        self.bytes.len() as u64
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Downloads until the end of the file or the first error, which leaves the received bytes in place.
    /// Starts over when the server ignores the range or the file is no longer the same one.
    pub async fn advance<F>(&mut self, on_progress: F) -> DownloadResult<()>
    where
        F: Fn(u64, u64),
    {
        // The offsets are those of the bytes on the wire: the client must not decompress them.
        let mut request = RAW_HTTP_CLIENT.get(self.url.trim()).header(ACCEPT_ENCODING, "identity");
        if !self.bytes.is_empty() {
            request = request.header(RANGE, format!("bytes={}-", self.bytes.len()));
        }

        let response = request.send().await?;
        if response.status() == StatusCode::RANGE_NOT_SATISFIABLE {
            self.restart();
        }
        let mut response = response.error_for_status()?;

        if response.status() == StatusCode::PARTIAL_CONTENT {
            let range = response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_content_range);
            if range != Some((self.received(), self.total)) || validators(&response) != self.validators {
                self.restart();
                return Err(DownloadError::Io(std::io::Error::other(
                    "The file changed on the server while it was being downloaded",
                )));
            }
        } else {
            self.restart();
            self.total = response.content_length().unwrap_or(0);
            self.validators = validators(&response);
        }

        on_progress(self.received(), self.total);
        while let Some(chunk) = response.chunk().await? {
            self.bytes.extend_from_slice(&chunk);
            on_progress(self.received(), self.total);
        }
        Ok(())
    }

    fn restart(&mut self) {
        self.bytes.clear();
        self.total = 0;
        self.validators = (None, None);
    }
}

fn validators(response: &reqwest::Response) -> Validators {
    let header = |name| response.headers().get(name).and_then(|value| value.to_str().ok()).map(str::to_string);
    (header(ETAG.as_str()), header(LAST_MODIFIED.as_str()))
}

/// Start and total size of a `Content-Range: bytes <start>-<end>/<total>`.
fn parse_content_range(value: &str) -> Option<(u64, u64)> {
    let (range, total) = value.trim().strip_prefix("bytes ")?.split_once('/')?;
    let (start, _) = range.split_once('-')?;
    Some((start.trim().parse().ok()?, total.trim().parse().ok()?))
}
