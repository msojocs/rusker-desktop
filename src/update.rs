//! GitHub release metadata and verified downloads, independent of the UI.
//!
//! Call these async methods on the application's existing Tokio runtime. Keep
//! `DownloadedUpdate` alive for as long as its installer path is needed. This
//! module never executes the downloaded file; the UI does, after moving it out
//! of its private directory with [`DownloadedUpdate::take_for_launch`].

use std::{
    cmp::Ordering,
    io::{Read as _, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering},
        Arc,
    },
    time::Duration,
};

use directories::ProjectDirs;
use futures_util::StreamExt;
use reqwest::{header, redirect::Policy, Client, Response, StatusCode};
use semver::Version;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::{
    io::{AsyncSeekExt, AsyncWriteExt},
    sync::{watch, RwLock},
    task::JoinSet,
};
use url::Url;

pub const CURRENT_VERSION: &str = env!("RUSKER_APP_VERSION");

const GITHUB_WEB_ROOT: &str = "https://github.com/msojocs/rusker-desktop";
const DOWNLOAD_PREFIX: &str = "/msojocs/rusker-desktop/releases/download/";
const INSTALLER_PREFIX: &str = "rusker-desktop-";
const INSTALLER_SUFFIX: &str = "-windows-x64-setup.exe";
const CHECKSUM_NAME: &str = "SHA256SUMS.txt";
const CHECKSUM_LIMIT: usize = 1024 * 1024;
const METADATA_TIMEOUT: Duration = Duration::from_secs(20);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const MULTIPART_MIN_SIZE: u64 = 2 * 1024 * 1024;
const MULTIPART_CONCURRENCY: usize = 8;
const MIN_CHUNK_SIZE: u64 = 512 * 1024;
const MAX_CHUNK_SIZE: u64 = 4 * 1024 * 1024;
const MAX_CHUNK_RETRIES: usize = 2;
const CHUNK_RETRY_DELAY: Duration = Duration::from_millis(300);
const VERIFY_BUFFER_SIZE: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MirrorSpec {
    prefix: &'static str,
    host: &'static str,
}

const FALLBACK_MIRRORS: &[MirrorSpec] = &[
    MirrorSpec {
        prefix: "https://gh-proxy.org/",
        host: "gh-proxy.org",
    },
    MirrorSpec {
        prefix: "https://ghfast.top/",
        host: "ghfast.top",
    },
    MirrorSpec {
        prefix: "https://ghproxy.net/",
        host: "ghproxy.net",
    },
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum UpdateSource {
    GitHub,
    Mirror(MirrorSpec),
}

impl UpdateSource {
    fn all() -> impl Iterator<Item = Self> {
        std::iter::once(Self::GitHub).chain(FALLBACK_MIRRORS.iter().copied().map(Self::Mirror))
    }

    fn is_direct(self) -> bool {
        matches!(self, Self::GitHub)
    }

    fn rewrite_url(self, github_url: &str) -> String {
        match self {
            Self::GitHub => github_url.to_owned(),
            Self::Mirror(mirror) => format!("{}{github_url}", mirror.prefix),
        }
    }

    fn allows_redirect(self, url: &Url) -> bool {
        match self {
            Self::GitHub => allowed_redirect(url),
            Self::Mirror(mirror) => allowed_mirror_redirect(url, mirror.host),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum RedirectScope {
    Source(UpdateSource),
    #[cfg(test)]
    AllowAll,
}

impl RedirectScope {
    fn allows(self, url: &Url) -> bool {
        match self {
            Self::Source(source) => source.allows_redirect(url),
            #[cfg(test)]
            Self::AllowAll => true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpdateChannel {
    Stable,
    Preview,
}

impl UpdateChannel {
    fn checksum_url(self) -> String {
        match self {
            Self::Stable => format!("{GITHUB_WEB_ROOT}/releases/latest/download/{CHECKSUM_NAME}"),
            Self::Preview => {
                format!("{GITHUB_WEB_ROOT}/releases/download/preview/{CHECKSUM_NAME}")
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct ReleaseUpdate {
    pub channel: UpdateChannel,
    pub version: String,
    pub release_url: String,
    pub release_notes: String,
    pub asset_name: String,
    pub size: u64,
    // Keep the checked asset and digest private so callers cannot supply arbitrary URLs.
    asset: ReleaseAsset,
    expected_hash: [u8; 32],
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    /// A fallback mirror is in use; byte progress restarted from zero.
    pub mirror: bool,
    /// Every byte has arrived and the file is being verified and synced.
    pub verifying: bool,
}

#[derive(Debug)]
pub struct DownloadedUpdate {
    pub path: PathBuf,
    _directory: TempDir,
}

impl DownloadedUpdate {
    /// Moves the verified installer next to its private directory, so the
    /// file survives this process exiting (which drops the directory) while
    /// the installer is still running. Returns the new path; the file is
    /// removed by [`clean_update_cache`] on a later start.
    pub fn take_for_launch(&self) -> std::io::Result<PathBuf> {
        let parent = self
            ._directory
            .path()
            .parent()
            .ok_or_else(|| std::io::Error::other("update cache has no parent directory"))?;
        let name = self
            .path
            .file_name()
            .ok_or_else(|| std::io::Error::other("installer path has no file name"))?;
        let destination = parent.join(name);
        if destination.exists() {
            std::fs::remove_file(&destination)?;
        }
        std::fs::rename(&self.path, &destination)?;
        Ok(destination)
    }
}

fn update_cache_dir() -> Option<PathBuf> {
    ProjectDirs::from("dev", "Rusker", "Rusker Desktop")
        .map(|directories| directories.cache_dir().join("updates"))
}

/// Removes installers and abandoned download directories that earlier runs
/// left in the update cache. Call once at startup, before any download.
/// Entries still in use, such as a running installer, are skipped.
pub fn clean_update_cache() {
    let Some(cache) = update_cache_dir() else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&cache) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let _ = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("Automatic updates support only Windows x86_64")]
    UnsupportedPlatform,
    #[error("Invalid application or release version: {0}")]
    InvalidVersion(String),
    #[error("Invalid GitHub release: {0}")]
    InvalidRelease(String),
    #[error("GitHub rate limit exceeded; try again later")]
    RateLimited { retry_after_seconds: Option<u64> },
    #[error("Release asset was not found (HTTP 404)")]
    NotFound,
    #[error("GitHub request failed (HTTP {0})")]
    HttpStatus(u16),
    #[error("Update request failed: {0}")]
    Network(#[source] reqwest::Error),
    #[error("Release response exceeds the allowed size")]
    ResponseTooLarge,
    #[error("Unsafe release download URL")]
    UnsafeDownloadUrl,
    #[error("No Windows x64 installer was found for this release")]
    MissingInstaller,
    #[error("Release contains ambiguous Windows x64 installers")]
    AmbiguousInstaller,
    #[error("Invalid SHA256SUMS.txt: {0}")]
    InvalidChecksum(String),
    #[error("Downloaded installer size does not match release metadata (expected {expected}, received {actual})")]
    SizeMismatch { expected: u64, actual: u64 },
    #[error("Downloaded installer SHA-256 checksum does not match")]
    ChecksumMismatch,
    #[error("Application cache directory is unavailable")]
    CacheUnavailable,
    #[error("Cannot save update: {0}")]
    Io(#[from] std::io::Error),
}

fn network(error: reqwest::Error) -> UpdateError {
    // Redirect URLs may contain signed CDN query parameters.
    UpdateError::Network(error.without_url())
}

#[derive(Clone, Debug)]
struct SourceEndpoint {
    source: UpdateSource,
    client: Client,
}

#[derive(Clone, Debug)]
pub struct UpdateService {
    sources: Vec<SourceEndpoint>,
}

fn build_source_client(source: UpdateSource) -> Result<Client, UpdateError> {
    Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(60))
        .timeout(DOWNLOAD_TIMEOUT)
        .user_agent(concat!("rusker-desktop/", env!("CARGO_PKG_VERSION")))
        .redirect(Policy::custom(move |attempt| {
            if attempt.previous().len() >= 10 {
                attempt.error("too many redirects")
            } else if source.allows_redirect(attempt.url()) {
                attempt.follow()
            } else {
                attempt.error("unsafe redirect")
            }
        }))
        .build()
        .map_err(network)
}

impl UpdateService {
    pub fn new() -> Result<Self, UpdateError> {
        let mut sources = Vec::new();
        for source in UpdateSource::all() {
            sources.push(SourceEndpoint {
                source,
                client: build_source_client(source)?,
            });
        }
        Ok(Self { sources })
    }

    /// `None` means the channel has no published release or no newer version.
    /// Unsupported platforms fail explicitly before making a network request.
    ///
    /// Reads `SHA256SUMS.txt` directly from GitHub Releases web downloads
    /// (avoiding the unauthenticated `api.github.com` rate limit), trying
    /// direct GitHub first and falling back to built-in mirrors on failure.
    pub async fn check(
        &self,
        channel: UpdateChannel,
    ) -> Result<Option<ReleaseUpdate>, UpdateError> {
        ensure_supported_platform()?;
        let current = parse_version(CURRENT_VERSION)?;
        let checksum_url = channel.checksum_url();
        let candidates: Vec<_> = self
            .sources
            .iter()
            .map(|endpoint| {
                let source = endpoint.source;
                (
                    &endpoint.client,
                    source.rewrite_url(&checksum_url),
                    source.is_direct(),
                    move |github_url: &str| source.rewrite_url(github_url),
                )
            })
            .collect();
        check_with_fallback(&candidates, channel, &current).await
    }

    /// Streams a verified installer into a private application-cache directory.
    /// Failure or cancellation drops the TempDir and removes partial files.
    /// Dropping the progress receiver does not cancel the download.
    ///
    /// Tries direct GitHub first and falls back to built-in mirrors on
    /// network, HTTP, or integrity failures.
    pub async fn download(
        &self,
        update: ReleaseUpdate,
        progress: watch::Sender<DownloadProgress>,
    ) -> Result<DownloadedUpdate, UpdateError> {
        ensure_supported_platform()?;
        validate_asset_url(&update.asset)?;
        let version = parse_version(&update.version)?;
        if update.asset_name != update.asset.name
            || update.size != update.asset.size
            || update.asset.name != installer_name(&version)
            || update.size == 0
        {
            return Err(UpdateError::InvalidRelease(
                "installer metadata changed".into(),
            ));
        }

        let cache = update_cache_dir().ok_or(UpdateError::CacheUnavailable)?;
        tokio::fs::create_dir_all(&cache).await?;
        let directory = tempfile::Builder::new()
            .prefix("download-")
            .tempdir_in(cache)?;
        let partial_path = directory.path().join("installer.partial");
        let path = directory.path().join(&update.asset.name);
        let progress = Arc::new(progress);
        let candidates: Vec<_> = self
            .sources
            .iter()
            .map(|endpoint| {
                (
                    &endpoint.client,
                    endpoint
                        .source
                        .rewrite_url(&update.asset.browser_download_url),
                    RedirectScope::Source(endpoint.source),
                )
            })
            .collect();
        download_with_fallback(
            &candidates,
            update.size,
            update.expected_hash,
            &partial_path,
            &progress,
            MultipartConfig::PRODUCTION,
        )
        .await?;
        tokio::fs::rename(partial_path, &path).await?;
        Ok(DownloadedUpdate {
            path,
            _directory: directory,
        })
    }
}

async fn check_with_fallback<F>(
    candidates: &[(&Client, String, bool, F)],
    channel: UpdateChannel,
    current: &Version,
) -> Result<Option<ReleaseUpdate>, UpdateError>
where
    F: Fn(&str) -> String,
{
    let mut last_error = None;
    for (client, checksum_url, is_direct, rewrite_installer_url) in candidates {
        match check_from_source(
            client,
            checksum_url,
            channel,
            current,
            *is_direct,
            rewrite_installer_url,
        )
        .await
        {
            Ok(update) => return Ok(update),
            Err(error) if should_fallback_on_check_error(&error, *is_direct) => {
                last_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.expect("at least one update source is configured"))
}

async fn download_with_fallback(
    candidates: &[(&Client, String, RedirectScope)],
    expected_size: u64,
    expected_hash: [u8; 32],
    partial_path: &Path,
    progress: &Arc<watch::Sender<DownloadProgress>>,
    config: MultipartConfig,
) -> Result<(), UpdateError> {
    let mut last_error = None;
    for (index, (client, url, redirect_scope)) in candidates.iter().enumerate() {
        progress.send_replace(DownloadProgress {
            downloaded_bytes: 0,
            total_bytes: expected_size,
            mirror: index > 0,
            verifying: false,
        });
        match download_asset_to_file(
            client,
            url,
            expected_size,
            expected_hash,
            partial_path,
            progress,
            config,
            *redirect_scope,
        )
        .await
        {
            Ok(()) => return Ok(()),
            Err(error) if should_fallback_on_download_error(&error) => {
                let _ = tokio::fs::remove_file(partial_path).await;
                last_error = Some(error);
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.expect("at least one update source is configured"))
}

fn should_fallback_on_check_error(error: &UpdateError, is_direct: bool) -> bool {
    if is_direct {
        matches!(
            error,
            UpdateError::Network(_)
                | UpdateError::RateLimited { .. }
                | UpdateError::HttpStatus(_)
                | UpdateError::ResponseTooLarge
        )
    } else {
        !matches!(
            error,
            UpdateError::UnsupportedPlatform | UpdateError::InvalidVersion(_)
        )
    }
}

fn should_fallback_on_download_error(error: &UpdateError) -> bool {
    !matches!(
        error,
        UpdateError::UnsupportedPlatform
            | UpdateError::InvalidVersion(_)
            | UpdateError::UnsafeDownloadUrl
            | UpdateError::CacheUnavailable
            | UpdateError::Io(_)
    )
}

async fn check_from_source(
    client: &Client,
    checksum_url: &str,
    channel: UpdateChannel,
    current: &Version,
    is_direct: bool,
    rewrite_installer_url: impl Fn(&str) -> String,
) -> Result<Option<ReleaseUpdate>, UpdateError> {
    let response = client
        .get(checksum_url)
        .timeout(METADATA_TIMEOUT)
        .send()
        .await
        .map_err(network)?;
    if response.status() == StatusCode::NOT_FOUND {
        return if is_direct {
            Ok(None)
        } else {
            Err(UpdateError::NotFound)
        };
    }
    let bytes = read_limited(check_status(response)?, CHECKSUM_LIMIT).await?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| UpdateError::InvalidChecksum("manifest is not UTF-8".into()))?;
    let Some(parsed) = parse_checksum_manifest(text, channel, current)? else {
        return Ok(None);
    };
    let probe_url = rewrite_installer_url(&parsed.installer_url);
    let size = probe_asset_size(client, &probe_url).await?;
    Ok(Some(ReleaseUpdate {
        channel,
        version: parsed.version.to_string(),
        release_url: parsed.release_url,
        release_notes: String::new(),
        asset_name: parsed.asset_name.clone(),
        size,
        asset: ReleaseAsset {
            name: parsed.asset_name,
            size,
            browser_download_url: parsed.installer_url,
        },
        expected_hash: parsed.expected_hash,
    }))
}

async fn probe_asset_size(client: &Client, url: &str) -> Result<u64, UpdateError> {
    let head = client
        .head(url)
        .timeout(METADATA_TIMEOUT)
        .send()
        .await
        .map_err(network)?;
    match head.status() {
        StatusCode::OK => {
            if let Some(size) = parse_content_length(&head) {
                if size > 0 {
                    return Ok(size);
                }
                return Err(UpdateError::InvalidRelease("installer is empty".into()));
            }
        }
        StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED => {}
        _ => {
            check_status(head)?;
            unreachable!("check_status only returns Ok for HTTP 200")
        }
    }

    let range_resp = client
        .get(url)
        .header(header::RANGE, "bytes=0-0")
        .timeout(METADATA_TIMEOUT)
        .send()
        .await
        .map_err(network)?;
    match range_resp.status() {
        StatusCode::PARTIAL_CONTENT => {
            let (_, _, total) = range_resp
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_content_range)
                .ok_or_else(|| {
                    UpdateError::InvalidRelease("missing or invalid Content-Range header".into())
                })?;
            if total == 0 {
                return Err(UpdateError::InvalidRelease("installer is empty".into()));
            }
            Ok(total)
        }
        StatusCode::OK => {
            let size = parse_content_length(&range_resp).ok_or_else(|| {
                UpdateError::InvalidRelease("missing installer Content-Length header".into())
            })?;
            if size == 0 {
                return Err(UpdateError::InvalidRelease("installer is empty".into()));
            }
            Ok(size)
        }
        _ => {
            check_status(range_resp)?;
            unreachable!("check_status only returns Ok for HTTP 200")
        }
    }
}

fn parse_content_length(response: &Response) -> Option<u64> {
    response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ByteRange {
    start: u64,
    end: u64,
}

impl ByteRange {
    fn len(self) -> u64 {
        self.end - self.start + 1
    }

    fn header_value(self) -> String {
        format!("bytes={}-{}", self.start, self.end)
    }
}

#[derive(Clone, Copy, Debug)]
struct MultipartConfig {
    min_size: u64,
    concurrency: usize,
    min_chunk_size: u64,
    max_chunk_size: u64,
    max_retries: usize,
    retry_delay: Duration,
}

impl MultipartConfig {
    const PRODUCTION: Self = Self {
        min_size: MULTIPART_MIN_SIZE,
        concurrency: MULTIPART_CONCURRENCY,
        min_chunk_size: MIN_CHUNK_SIZE,
        max_chunk_size: MAX_CHUNK_SIZE,
        max_retries: MAX_CHUNK_RETRIES,
        retry_delay: CHUNK_RETRY_DELAY,
    };
}

fn plan_chunks(total_size: u64, config: MultipartConfig) -> Vec<ByteRange> {
    if total_size == 0 {
        return Vec::new();
    }
    if total_size < config.min_size || config.concurrency <= 1 {
        return vec![ByteRange {
            start: 0,
            end: total_size - 1,
        }];
    }
    let min_chunk = config.min_chunk_size.max(1);
    let max_chunk = config.max_chunk_size.max(min_chunk);
    let target_chunks = (config.concurrency as u64).saturating_mul(2).max(1);
    let chunk_size = total_size
        .div_ceil(target_chunks)
        .clamp(min_chunk, max_chunk);
    let mut chunks = Vec::with_capacity(total_size.div_ceil(chunk_size) as usize);
    let mut start = 0u64;
    while start < total_size {
        let end = start.saturating_add(chunk_size - 1).min(total_size - 1);
        chunks.push(ByteRange { start, end });
        match end.checked_add(1) {
            Some(next) => start = next,
            None => break,
        }
    }
    chunks
}

fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let rest = value.trim().strip_prefix("bytes ")?;
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_part, end_part) = range_part.split_once('-')?;
    let start: u64 = start_part.parse().ok()?;
    let end: u64 = end_part.parse().ok()?;
    let total: u64 = total_part.parse().ok()?;
    if start > end || end >= total {
        return None;
    }
    Some((start, end, total))
}

fn validate_partial_response(
    response: Response,
    range: ByteRange,
    expected_total: u64,
    expected_etag: Option<&str>,
) -> Result<Response, UpdateError> {
    let content_range = response
        .headers()
        .get(header::CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_content_range)
        .ok_or_else(|| {
            UpdateError::InvalidRelease("missing or invalid Content-Range header".into())
        })?;
    let (start, end, total) = content_range;
    if total != expected_total {
        return Err(UpdateError::SizeMismatch {
            expected: expected_total,
            actual: total,
        });
    }
    if start != range.start || end != range.end {
        return Err(UpdateError::InvalidRelease(
            "server returned unexpected byte range".into(),
        ));
    }
    if let Some(actual_len) = response.content_length() {
        if actual_len != range.len() {
            return Err(UpdateError::SizeMismatch {
                expected: range.len(),
                actual: actual_len,
            });
        }
    }
    if let (Some(expected), Some(actual)) = (
        expected_etag,
        response
            .headers()
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok()),
    ) {
        if actual != expected {
            return Err(UpdateError::InvalidRelease(
                "release asset changed during download".into(),
            ));
        }
    }
    Ok(response)
}

#[allow(clippy::too_many_arguments)]
async fn download_asset_to_file(
    client: &Client,
    url: &str,
    expected_size: u64,
    expected_hash: [u8; 32],
    partial_path: &Path,
    progress: &Arc<watch::Sender<DownloadProgress>>,
    config: MultipartConfig,
    redirect_scope: RedirectScope,
) -> Result<(), UpdateError> {
    let chunks = plan_chunks(expected_size, config);
    if chunks.len() <= 1 {
        let response = client
            .get(url)
            .timeout(DOWNLOAD_TIMEOUT)
            .send()
            .await
            .map_err(network)?;
        let response = check_status(response)?;
        return stream_full_response(
            response,
            expected_size,
            expected_hash,
            partial_path,
            progress,
        )
        .await;
    }

    let first = chunks[0];
    let response = client
        .get(url)
        .header(header::RANGE, first.header_value())
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await
        .map_err(network)?;

    match response.status() {
        StatusCode::OK => {
            stream_full_response(
                response,
                expected_size,
                expected_hash,
                partial_path,
                progress,
            )
            .await
        }
        StatusCode::PARTIAL_CONTENT => {
            let response = validate_partial_response(response, first, expected_size, None)?;
            download_multipart(
                client,
                url,
                response,
                chunks,
                expected_size,
                expected_hash,
                partial_path,
                progress,
                config,
                redirect_scope,
            )
            .await
        }
        _ => {
            check_status(response)?;
            unreachable!("check_status only returns Ok for HTTP 200")
        }
    }
}

async fn stream_full_response(
    response: Response,
    expected_size: u64,
    expected_hash: [u8; 32],
    partial_path: &Path,
    progress: &watch::Sender<DownloadProgress>,
) -> Result<(), UpdateError> {
    if let Some(actual) = response.content_length() {
        if actual != expected_size {
            return Err(UpdateError::SizeMismatch {
                expected: expected_size,
                actual,
            });
        }
    }
    let mut file = tokio::fs::File::create(partial_path).await?;
    let mut stream = response.bytes_stream();
    let mut hash = Sha256::new();
    let mut downloaded = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(network)?;
        downloaded = downloaded
            .checked_add(chunk.len() as u64)
            .ok_or(UpdateError::ResponseTooLarge)?;
        if downloaded > expected_size {
            return Err(UpdateError::SizeMismatch {
                expected: expected_size,
                actual: downloaded,
            });
        }
        file.write_all(&chunk).await?;
        hash.update(&chunk);
        progress.send_modify(|progress| {
            progress.downloaded_bytes = downloaded;
            progress.total_bytes = expected_size;
        });
    }
    if downloaded != expected_size {
        return Err(UpdateError::SizeMismatch {
            expected: expected_size,
            actual: downloaded,
        });
    }
    progress.send_modify(|progress| progress.verifying = true);
    let actual_hash: [u8; 32] = hash.finalize().into();
    if actual_hash != expected_hash {
        return Err(UpdateError::ChecksumMismatch);
    }
    file.flush().await?;
    file.sync_all().await?;
    Ok(())
}

struct MultipartShared {
    client: Client,
    origin_url: String,
    active_url: RwLock<String>,
    expected_size: u64,
    expected_etag: Option<String>,
    chunks: Vec<ByteRange>,
    next_index: AtomicUsize,
    downloaded: AtomicU64,
    partial_path: PathBuf,
    progress: Arc<watch::Sender<DownloadProgress>>,
    config: MultipartConfig,
    redirect_scope: RedirectScope,
}

enum ChunkAttemptError {
    Retryable(UpdateError),
    RefreshUrl(UpdateError),
    Fatal(UpdateError),
}

#[allow(clippy::too_many_arguments)]
async fn download_multipart(
    client: &Client,
    origin_url: &str,
    first_response: Response,
    chunks: Vec<ByteRange>,
    expected_size: u64,
    expected_hash: [u8; 32],
    partial_path: &Path,
    progress: &Arc<watch::Sender<DownloadProgress>>,
    config: MultipartConfig,
    redirect_scope: RedirectScope,
) -> Result<(), UpdateError> {
    let expected_etag = first_response
        .headers()
        .get(header::ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let resolved_url = if redirect_scope.allows(first_response.url()) {
        first_response.url().as_str().to_owned()
    } else {
        origin_url.to_owned()
    };

    // Pre-allocate once before workers open independent write handles.
    let prealloc = tokio::fs::File::create(partial_path).await?;
    prealloc.set_len(expected_size).await?;
    drop(prealloc);

    let worker_count = chunks.len().min(config.concurrency).max(1);
    let shared = Arc::new(MultipartShared {
        client: client.clone(),
        origin_url: origin_url.to_owned(),
        active_url: RwLock::new(resolved_url),
        expected_size,
        expected_etag,
        chunks,
        next_index: AtomicUsize::new(1),
        downloaded: AtomicU64::new(0),
        partial_path: partial_path.to_path_buf(),
        progress: progress.clone(),
        config,
        redirect_scope,
    });

    let mut workers: JoinSet<Result<(), UpdateError>> = JoinSet::new();
    let mut initial_response = Some(first_response);
    for worker_id in 0..worker_count {
        let shared = shared.clone();
        let first_resp = if worker_id == 0 {
            initial_response.take()
        } else {
            None
        };
        workers.spawn(async move { run_multipart_worker(shared, first_resp).await });
    }

    while let Some(result) = workers.join_next().await {
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                workers.abort_all();
                while workers.join_next().await.is_some() {}
                return Err(error);
            }
            Err(join_error) => {
                workers.abort_all();
                while workers.join_next().await.is_some() {}
                return Err(UpdateError::Io(std::io::Error::other(
                    join_error.to_string(),
                )));
            }
        }
    }

    let total_downloaded = shared.downloaded.load(AtomicOrdering::Relaxed);
    if total_downloaded != expected_size {
        return Err(UpdateError::SizeMismatch {
            expected: expected_size,
            actual: total_downloaded,
        });
    }

    progress.send_modify(|progress| progress.verifying = true);
    verify_and_sync_file(partial_path.to_path_buf(), expected_size, expected_hash).await
}

async fn run_multipart_worker(
    shared: Arc<MultipartShared>,
    mut first_response: Option<Response>,
) -> Result<(), UpdateError> {
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(&shared.partial_path)
        .await?;

    if let Some(response) = first_response.take() {
        download_chunk_with_retries(&shared, &mut file, shared.chunks[0], Some(response)).await?;
    }

    loop {
        let index = shared.next_index.fetch_add(1, AtomicOrdering::Relaxed);
        let Some(&range) = shared.chunks.get(index) else {
            break;
        };
        download_chunk_with_retries(&shared, &mut file, range, None).await?;
    }

    file.flush().await?;
    Ok(())
}

async fn download_chunk_with_retries(
    shared: &MultipartShared,
    file: &mut tokio::fs::File,
    range: ByteRange,
    mut initial_response: Option<Response>,
) -> Result<(), UpdateError> {
    let mut force_origin = false;
    for attempt in 0..=shared.config.max_retries {
        let outcome = if let Some(response) = initial_response.take() {
            stream_chunk_into_file(shared, file, range, response).await
        } else {
            fetch_and_stream_chunk(shared, file, range, force_origin).await
        };
        match outcome {
            Ok(()) => return Ok(()),
            Err(ChunkAttemptError::Fatal(error)) => return Err(error),
            Err(ChunkAttemptError::RefreshUrl(error)) => {
                if attempt == shared.config.max_retries {
                    return Err(error);
                }
                force_origin = true;
            }
            Err(ChunkAttemptError::Retryable(error)) => {
                if attempt == shared.config.max_retries {
                    return Err(error);
                }
                let delay = shared
                    .config
                    .retry_delay
                    .saturating_mul((attempt + 1) as u32);
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }
    unreachable!("retry loop always returns on final attempt")
}

async fn fetch_and_stream_chunk(
    shared: &MultipartShared,
    file: &mut tokio::fs::File,
    range: ByteRange,
    force_origin: bool,
) -> Result<(), ChunkAttemptError> {
    let target_url = if force_origin {
        shared.origin_url.clone()
    } else {
        shared.active_url.read().await.clone()
    };
    let using_cached_url = target_url != shared.origin_url;
    let response = shared
        .client
        .get(&target_url)
        .header(header::RANGE, range.header_value())
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await
        .map_err(|error| ChunkAttemptError::Retryable(network(error)))?;

    let status = response.status();
    if status != StatusCode::PARTIAL_CONTENT {
        if using_cached_url
            && matches!(
                status,
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::GONE
            )
        {
            return Err(ChunkAttemptError::RefreshUrl(UpdateError::HttpStatus(
                status.as_u16(),
            )));
        }
        if status == StatusCode::OK {
            return Err(ChunkAttemptError::Fatal(UpdateError::InvalidRelease(
                "server did not honor byte range request".into(),
            )));
        }
        let error = match check_status(response) {
            Err(error) => error,
            Ok(_) => unreachable!("HTTP 200 handled above"),
        };
        if matches!(
            status,
            StatusCode::REQUEST_TIMEOUT
                | StatusCode::INTERNAL_SERVER_ERROR
                | StatusCode::BAD_GATEWAY
                | StatusCode::SERVICE_UNAVAILABLE
                | StatusCode::GATEWAY_TIMEOUT
        ) {
            return Err(ChunkAttemptError::Retryable(error));
        }
        return Err(ChunkAttemptError::Fatal(error));
    }

    if force_origin && shared.redirect_scope.allows(response.url()) {
        let mut active = shared.active_url.write().await;
        *active = response.url().as_str().to_owned();
    }

    let response = validate_partial_response(
        response,
        range,
        shared.expected_size,
        shared.expected_etag.as_deref(),
    )
    .map_err(ChunkAttemptError::Fatal)?;

    stream_chunk_into_file(shared, file, range, response).await
}

async fn stream_chunk_into_file(
    shared: &MultipartShared,
    file: &mut tokio::fs::File,
    range: ByteRange,
    response: Response,
) -> Result<(), ChunkAttemptError> {
    let expected_len = range.len();
    file.seek(SeekFrom::Start(range.start))
        .await
        .map_err(|error| ChunkAttemptError::Fatal(UpdateError::Io(error)))?;

    let mut stream = response.bytes_stream();
    let mut written = 0u64;
    while let Some(item) = stream.next().await {
        let bytes = match item {
            Ok(bytes) => bytes,
            Err(error) => {
                rollback_progress(shared, written);
                return Err(ChunkAttemptError::Retryable(network(error)));
            }
        };
        let next_written = match written.checked_add(bytes.len() as u64) {
            Some(value) if value <= expected_len => value,
            Some(value) => {
                rollback_progress(shared, written);
                return Err(ChunkAttemptError::Fatal(UpdateError::SizeMismatch {
                    expected: expected_len,
                    actual: value,
                }));
            }
            None => {
                rollback_progress(shared, written);
                return Err(ChunkAttemptError::Fatal(UpdateError::ResponseTooLarge));
            }
        };
        if let Err(error) = file.write_all(&bytes).await {
            rollback_progress(shared, written);
            return Err(ChunkAttemptError::Fatal(UpdateError::Io(error)));
        }
        written = next_written;
        let total_done = shared
            .downloaded
            .fetch_add(bytes.len() as u64, AtomicOrdering::Relaxed)
            .saturating_add(bytes.len() as u64);
        let done = total_done.min(shared.expected_size);
        let total = shared.expected_size;
        shared.progress.send_modify(|progress| {
            progress.downloaded_bytes = done;
            progress.total_bytes = total;
        });
    }

    if written != expected_len {
        rollback_progress(shared, written);
        return Err(ChunkAttemptError::Retryable(UpdateError::SizeMismatch {
            expected: expected_len,
            actual: written,
        }));
    }
    Ok(())
}

fn rollback_progress(shared: &MultipartShared, written: u64) {
    if written == 0 {
        return;
    }
    let previous = shared
        .downloaded
        .fetch_sub(written, AtomicOrdering::Relaxed);
    let current = previous.saturating_sub(written);
    let current = current.min(shared.expected_size);
    let total = shared.expected_size;
    shared.progress.send_modify(|progress| {
        progress.downloaded_bytes = current;
        progress.total_bytes = total;
    });
}

async fn verify_and_sync_file(
    partial_path: PathBuf,
    expected_size: u64,
    expected_hash: [u8; 32],
) -> Result<(), UpdateError> {
    tokio::task::spawn_blocking(move || -> Result<(), UpdateError> {
        // Windows `FlushFileBuffers` (`sync_all`) requires write access on the handle.
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&partial_path)?;
        let mut hash = Sha256::new();
        let mut buffer = vec![0u8; VERIFY_BUFFER_SIZE];
        let mut total_read = 0u64;
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            total_read = total_read
                .checked_add(read as u64)
                .ok_or(UpdateError::ResponseTooLarge)?;
            hash.update(&buffer[..read]);
        }
        if total_read != expected_size {
            return Err(UpdateError::SizeMismatch {
                expected: expected_size,
                actual: total_read,
            });
        }
        let actual_hash: [u8; 32] = hash.finalize().into();
        if actual_hash != expected_hash {
            return Err(UpdateError::ChecksumMismatch);
        }
        file.sync_all()?;
        Ok(())
    })
    .await
    .map_err(|error| UpdateError::Io(std::io::Error::other(error.to_string())))?
}

fn ensure_supported_platform() -> Result<(), UpdateError> {
    if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Ok(())
    } else {
        Err(UpdateError::UnsupportedPlatform)
    }
}

#[derive(Clone, Debug)]
struct ReleaseAsset {
    name: String,
    size: u64,
    browser_download_url: String,
}

#[derive(Debug)]
struct ParsedRelease {
    version: Version,
    asset_name: String,
    installer_url: String,
    release_url: String,
    expected_hash: [u8; 32],
}

fn parse_version(value: &str) -> Result<Version, UpdateError> {
    Version::parse(value).map_err(|_| UpdateError::InvalidVersion(value.to_owned()))
}

fn installer_name(version: &Version) -> String {
    format!("{INSTALLER_PREFIX}{version}{INSTALLER_SUFFIX}")
}

fn installer_version(name: &str) -> Option<Version> {
    let value = name
        .strip_prefix(INSTALLER_PREFIX)?
        .strip_suffix(INSTALLER_SUFFIX)?;
    let version = Version::parse(value).ok()?;
    // Only the exact canonical versioned installer filename is accepted.
    (installer_name(&version) == name).then_some(version)
}

fn parse_checksum_line(line: &str) -> Result<([u8; 32], &str), UpdateError> {
    let bytes = line.as_bytes();
    if bytes.len() < 67
        || !bytes[..64].iter().all(u8::is_ascii_hexdigit)
        || bytes[64] != b' '
        || !matches!(bytes[65], b' ' | b'*')
    {
        return Err(UpdateError::InvalidChecksum(
            "invalid sha256sum record".into(),
        ));
    }
    let mut hash = [0; 32];
    for (index, byte) in hash.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&line[index * 2..index * 2 + 2], 16)
            .map_err(|_| UpdateError::InvalidChecksum("invalid SHA-256 digest".into()))?;
    }
    // The preceding ASCII check also establishes this UTF-8 boundary.
    Ok((hash, &line[66..]))
}

fn parse_checksum_manifest(
    text: &str,
    channel: UpdateChannel,
    current: &Version,
) -> Result<Option<ParsedRelease>, UpdateError> {
    let mut saw_any = false;
    let mut candidate: Option<(Version, String, [u8; 32])> = None;
    for line in text.lines().filter(|line| !line.is_empty()) {
        saw_any = true;
        let (hash, name) = parse_checksum_line(line)?;
        if let Some(version) = installer_version(name) {
            if candidate.is_some() {
                return Err(UpdateError::AmbiguousInstaller);
            }
            candidate = Some((version, name.to_owned(), hash));
        }
    }
    if !saw_any {
        return Err(UpdateError::InvalidChecksum("manifest is empty".into()));
    }
    let (version, asset_name, expected_hash) = candidate.ok_or(UpdateError::MissingInstaller)?;
    let tag = match channel {
        UpdateChannel::Stable => {
            if !version.pre.is_empty() {
                return Err(UpdateError::InvalidRelease(
                    "stable channel returned a prerelease version".into(),
                ));
            }
            format!("v{version}")
        }
        UpdateChannel::Preview => "preview".to_owned(),
    };
    if version.cmp_precedence(current) != Ordering::Greater {
        return Ok(None);
    }

    let mut installer_url = Url::parse("https://github.com").expect("static GitHub URL");
    installer_url
        .path_segments_mut()
        .expect("GitHub URL has path segments")
        .extend([
            "msojocs",
            "rusker-desktop",
            "releases",
            "download",
            &tag,
            &asset_name,
        ]);
    let installer_url: String = installer_url.into();
    validate_asset_url(&ReleaseAsset {
        name: asset_name.clone(),
        size: 1,
        browser_download_url: installer_url.clone(),
    })?;

    let mut release_url = Url::parse("https://github.com/msojocs/rusker-desktop/releases/tag/")
        .expect("static release URL");
    release_url
        .path_segments_mut()
        .expect("GitHub URL has path segments")
        .pop_if_empty()
        .push(&tag);

    Ok(Some(ParsedRelease {
        version,
        asset_name,
        installer_url,
        release_url: release_url.into(),
        expected_hash,
    }))
}

fn validate_asset_url(asset: &ReleaseAsset) -> Result<(), UpdateError> {
    let url =
        Url::parse(&asset.browser_download_url).map_err(|_| UpdateError::UnsafeDownloadUrl)?;
    let segments: Vec<_> = url
        .path_segments()
        .ok_or(UpdateError::UnsafeDownloadUrl)?
        .collect();
    if url.scheme() != "https"
        || url.host_str() != Some("github.com")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port_or_known_default() != Some(443)
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.path().starts_with(DOWNLOAD_PREFIX)
        || segments.len() != 6
        || segments[4].is_empty()
        || segments[5] != asset.name
    {
        return Err(UpdateError::UnsafeDownloadUrl);
    }
    Ok(())
}

fn is_safe_https_origin(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port_or_known_default() == Some(443)
}

fn host_matches_domain(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

fn allowed_redirect(url: &Url) -> bool {
    is_safe_https_origin(url)
        && url
            .host_str()
            .is_some_and(|host| host == "github.com" || host.ends_with(".githubusercontent.com"))
}

fn allowed_mirror_redirect(url: &Url, mirror_host: &str) -> bool {
    is_safe_https_origin(url)
        && url.host_str().is_some_and(|host| {
            host == "github.com"
                || host.ends_with(".githubusercontent.com")
                || host_matches_domain(host, mirror_host)
        })
}

fn check_status(response: Response) -> Result<Response, UpdateError> {
    let status = response.status();
    if status == StatusCode::TOO_MANY_REQUESTS
        || (status == StatusCode::FORBIDDEN
            && response
                .headers()
                .get("x-ratelimit-remaining")
                .is_some_and(|v| v == "0"))
    {
        let retry_after_seconds = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok());
        return Err(UpdateError::RateLimited {
            retry_after_seconds,
        });
    }
    if status == StatusCode::NOT_FOUND {
        return Err(UpdateError::NotFound);
    }
    if status != StatusCode::OK {
        return Err(UpdateError::HttpStatus(status.as_u16()));
    }
    Ok(response)
}

async fn read_limited(response: Response, limit: usize) -> Result<Vec<u8>, UpdateError> {
    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        return Err(UpdateError::ResponseTooLarge);
    }
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(network)?;
        if chunk.len() > limit.saturating_sub(bytes.len()) {
            return Err(UpdateError::ResponseTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset(tag: &str, name: &str) -> ReleaseAsset {
        ReleaseAsset {
            name: name.into(),
            size: 123,
            browser_download_url: format!("https://github.com{DOWNLOAD_PREFIX}{tag}/{name}"),
        }
    }

    fn manifest_for(version: &str) -> String {
        let name = installer_name(&parse_version(version).unwrap());
        format!("{}  {name}\n", "ab".repeat(32))
    }

    fn parse_manifest(
        text: &str,
        channel: UpdateChannel,
        current: &str,
    ) -> Result<Option<ParsedRelease>, UpdateError> {
        parse_checksum_manifest(text, channel, &parse_version(current).unwrap())
    }

    #[test]
    fn channel_checksum_urls_avoid_github_api() {
        assert_eq!(
            UpdateChannel::Stable.checksum_url(),
            "https://github.com/msojocs/rusker-desktop/releases/latest/download/SHA256SUMS.txt"
        );
        assert_eq!(
            UpdateChannel::Preview.checksum_url(),
            "https://github.com/msojocs/rusker-desktop/releases/download/preview/SHA256SUMS.txt"
        );
    }

    #[test]
    fn mirror_sources_rewrite_github_urls_and_restrict_redirects() {
        let target =
            "https://github.com/msojocs/rusker-desktop/releases/latest/download/SHA256SUMS.txt";
        assert_eq!(UpdateSource::GitHub.rewrite_url(target), target);

        let sources: Vec<_> = UpdateSource::all().collect();
        assert_eq!(sources[0], UpdateSource::GitHub);
        assert_eq!(sources.len(), 1 + FALLBACK_MIRRORS.len());

        let mirror = UpdateSource::Mirror(FALLBACK_MIRRORS[0]);
        assert_eq!(
            mirror.rewrite_url(target),
            format!("https://gh-proxy.org/{target}")
        );
        for url in [
            "https://gh-proxy.org/https://github.com/file",
            "https://edge.gh-proxy.org/file",
            "https://github.com/file",
            "https://release-assets.githubusercontent.com/file?sig=1",
        ] {
            assert!(mirror.allows_redirect(&Url::parse(url).unwrap()), "{url}");
        }
        for url in [
            "http://gh-proxy.org/file",
            "https://gh-proxy.org.evil.test/file",
            "https://fakegh-proxy.org/file",
            "https://gh-proxy.org:444/file",
            "https://user@gh-proxy.org/file",
            "https://evil.test/file",
        ] {
            assert!(!mirror.allows_redirect(&Url::parse(url).unwrap()), "{url}");
        }
    }

    #[test]
    fn stable_compares_semver_and_ignores_build_metadata() {
        let update = parse_manifest(&manifest_for("1.10.0"), UpdateChannel::Stable, "1.9.0")
            .unwrap()
            .unwrap();
        assert_eq!(update.version.to_string(), "1.10.0");
        assert_eq!(
            update.installer_url,
            "https://github.com/msojocs/rusker-desktop/releases/download/v1.10.0/rusker-desktop-1.10.0-windows-x64-setup.exe"
        );
        assert_eq!(
            update.release_url,
            "https://github.com/msojocs/rusker-desktop/releases/tag/v1.10.0"
        );
        for current in ["1.10.0", "2.0.0", "1.10.0+local"] {
            assert!(
                parse_manifest(&manifest_for("1.10.0"), UpdateChannel::Stable, current)
                    .unwrap()
                    .is_none()
            );
        }
        assert!(parse_manifest(
            &manifest_for("1.0.0"),
            UpdateChannel::Stable,
            "1.0.0-preview.9"
        )
        .unwrap()
        .is_some());
    }

    #[test]
    fn preview_version_comes_from_installer_manifest_and_pins_preview_tag() {
        let update = parse_manifest(
            &manifest_for("1.2.0-preview.10"),
            UpdateChannel::Preview,
            "1.2.0-preview.9",
        )
        .unwrap()
        .unwrap();
        assert_eq!(update.version.to_string(), "1.2.0-preview.10");
        assert_eq!(
            update.installer_url,
            "https://github.com/msojocs/rusker-desktop/releases/download/preview/rusker-desktop-1.2.0-preview.10-windows-x64-setup.exe"
        );
        assert_eq!(
            update.release_url,
            "https://github.com/msojocs/rusker-desktop/releases/tag/preview"
        );
        assert!(parse_manifest(
            &manifest_for("1.2.0-preview.10"),
            UpdateChannel::Preview,
            "1.2.0"
        )
        .unwrap()
        .is_none());
        assert!(parse_manifest(
            &manifest_for("1.2.0-preview.10"),
            UpdateChannel::Preview,
            "1.2.0-preview.10+local"
        )
        .unwrap()
        .is_none());
    }

    #[test]
    fn stable_channel_rejects_prerelease_versions_in_manifest() {
        assert!(matches!(
            parse_manifest(&manifest_for("2.0.0-rc.1"), UpdateChannel::Stable, "1.0.0"),
            Err(UpdateError::InvalidRelease(_))
        ));
        assert!(matches!(
            parse_manifest(
                &manifest_for("2.0.0-preview.1"),
                UpdateChannel::Stable,
                "1.0.0"
            ),
            Err(UpdateError::InvalidRelease(_))
        ));
        assert!(parse_version("preview").is_err());
    }

    #[test]
    fn installer_matching_is_exact_and_architecture_specific() {
        assert_eq!(
            installer_version("rusker-desktop-1.2.3-preview.4-windows-x64-setup.exe")
                .unwrap()
                .to_string(),
            "1.2.3-preview.4"
        );
        for name in [
            "rusker-desktop-v1.2.3-windows-x64-setup.exe",
            "rusker-desktop-1.2-windows-x64-setup.exe",
            "rusker-desktop-01.2.3-windows-x64-setup.exe",
            "rusker-desktop-1.2.3-windows-arm64-setup.exe",
            "rusker-desktop-1.2.3-linux-x64-setup.exe",
            "rusker-desktop-1.2.3-windows-x64-setup.exe.sig",
            "../rusker-desktop-1.2.3-windows-x64-setup.exe",
            "rusker-desktop-1.2.3-windows-x64.exe",
        ] {
            assert!(installer_version(name).is_none(), "{name}");
        }
        let digest = "ab".repeat(32);
        assert!(matches!(
            parse_manifest(
                &format!("{digest}  rusker-desktop-2.0.0-linux-x64-setup.exe\n"),
                UpdateChannel::Stable,
                "1.0.0"
            ),
            Err(UpdateError::MissingInstaller)
        ));
        let ambiguous = format!(
            "{digest}  rusker-desktop-2.0.0-preview.1-windows-x64-setup.exe\n{digest}  rusker-desktop-2.0.0-preview.2-windows-x64-setup.exe\n"
        );
        assert!(matches!(
            parse_manifest(&ambiguous, UpdateChannel::Preview, "1.0.0"),
            Err(UpdateError::AmbiguousInstaller)
        ));
    }

    #[test]
    fn only_original_repository_https_download_urls_are_accepted() {
        let valid = asset("preview", CHECKSUM_NAME);
        assert!(validate_asset_url(&valid).is_ok());
        for url in [
            "http://github.com/msojocs/rusker-desktop/releases/download/preview/SHA256SUMS.txt",
            "https://github.com.evil.test/msojocs/rusker-desktop/releases/download/preview/SHA256SUMS.txt",
            "https://github.com/other/rusker-desktop/releases/download/preview/SHA256SUMS.txt",
            "https://github.com/msojocs/rusker-desktop/releases/download/preview/not-checksums.txt",
            "https://user@github.com/msojocs/rusker-desktop/releases/download/preview/SHA256SUMS.txt",
            "https://github.com:444/msojocs/rusker-desktop/releases/download/preview/SHA256SUMS.txt",
            "https://github.com/msojocs/rusker-desktop/releases/download/preview/SHA256SUMS.txt?redirect=evil",
            "https://github.com/msojocs/rusker-desktop/releases/download/preview/SHA256SUMS.txt#fragment",
            "https://github.com/msojocs/rusker-desktop/releases/download/preview/../SHA256SUMS.txt",
        ] {
            assert!(
                validate_asset_url(&ReleaseAsset {
                    browser_download_url: url.into(),
                    ..valid.clone()
                })
                .is_err(),
                "{url}"
            );
        }
    }

    #[test]
    fn redirects_allow_github_https_cdn_only() {
        for url in [
            "https://github.com/file",
            "https://release-assets.githubusercontent.com/file?signature=token",
            "https://objects.githubusercontent.com/file",
        ] {
            assert!(allowed_redirect(&Url::parse(url).unwrap()));
        }
        for url in [
            "http://objects.githubusercontent.com/file",
            "https://evil.test/file",
            "https://githubusercontent.com.evil.test/file",
            "https://fakegithubusercontent.com/file",
            "https://github.com:444/file",
            "https://user@github.com/file",
        ] {
            assert!(!allowed_redirect(&Url::parse(url).unwrap()), "{url}");
        }
    }

    #[test]
    fn checksum_accepts_gnu_text_binary_and_crlf_records() {
        let name = "rusker-desktop-1.2.3-windows-x64-setup.exe";
        let digest = "ab".repeat(32);
        for separator in ["  ", " *"] {
            let text = format!(
                "{}  other.exe\r\n{digest}{separator}{name}\r\n",
                "00".repeat(32)
            );
            let parsed = parse_manifest(&text, UpdateChannel::Stable, "1.0.0")
                .unwrap()
                .unwrap();
            assert_eq!(parsed.expected_hash, [0xab; 32]);
        }
        let parsed = parse_manifest(
            &format!("{}  {name}", "AB".repeat(32)),
            UpdateChannel::Stable,
            "1.0.0",
        )
        .unwrap()
        .unwrap();
        assert_eq!(parsed.expected_hash, [0xab; 32]);
    }

    #[test]
    fn checksum_rejects_bad_hashes_html_duplicates_and_inexact_names() {
        let name = "rusker-desktop-1.2.3-windows-x64-setup.exe";
        let digest = "ab".repeat(32);
        for text in [
            String::new(),
            "<html><body>502 Bad Gateway</body></html>".to_owned(),
            format!("{digest}  other.exe"),
            format!("{digest}  ./{name}"),
            format!("{digest}  {name}.sig"),
            format!("{digest}  {name}\n{digest} *{name}"),
            format!("{}  {name}", "x".repeat(64)),
            format!("{}  {name}", "é".repeat(32)),
            format!("abc  {name}"),
            format!("{digest} {name}"),
        ] {
            assert!(
                parse_manifest(&text, UpdateChannel::Stable, "1.0.0").is_err(),
                "{text}"
            );
        }
    }

    #[test]
    fn unsupported_platform_is_explicit() {
        assert_eq!(
            ensure_supported_platform().is_ok(),
            cfg!(all(target_os = "windows", target_arch = "x86_64"))
        );
    }

    #[test]
    fn downloaded_update_owns_and_cleans_its_directory() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_owned();
        let path = root.join("installer.exe");
        std::fs::write(&path, b"verified installer").unwrap();
        let downloaded = DownloadedUpdate {
            path,
            _directory: directory,
        };
        assert!(downloaded.path.exists());
        drop(downloaded);
        assert!(!root.exists());
    }

    #[test]
    fn take_for_launch_moves_installer_out_of_the_private_directory() {
        let cache = tempfile::tempdir().unwrap();
        let directory = tempfile::tempdir_in(cache.path()).unwrap();
        let root = directory.path().to_owned();
        let path = root.join("installer.exe");
        std::fs::write(&path, b"verified installer").unwrap();
        // A stale installer from an earlier run is replaced.
        std::fs::write(cache.path().join("installer.exe"), b"old").unwrap();
        let downloaded = DownloadedUpdate {
            path,
            _directory: directory,
        };
        let launched = downloaded.take_for_launch().unwrap();
        assert_eq!(launched, cache.path().join("installer.exe"));
        assert_eq!(std::fs::read(&launched).unwrap(), b"verified installer");
        drop(downloaded);
        assert!(!root.exists());
        assert!(launched.exists());
    }

    #[test]
    fn plan_chunks_splits_large_files_without_gaps_or_overlaps() {
        assert!(plan_chunks(0, MultipartConfig::PRODUCTION).is_empty());

        let small = plan_chunks(MULTIPART_MIN_SIZE - 1, MultipartConfig::PRODUCTION);
        assert_eq!(small.len(), 1);
        assert_eq!(
            small[0],
            ByteRange {
                start: 0,
                end: MULTIPART_MIN_SIZE - 2
            }
        );

        for size in [
            MULTIPART_MIN_SIZE,
            MULTIPART_MIN_SIZE + 123,
            10 * 1024 * 1024 + 7,
            100 * 1024 * 1024 + 99,
        ] {
            let chunks = plan_chunks(size, MultipartConfig::PRODUCTION);
            assert!(chunks.len() >= 4, "size={size}");
            let mut expected_start = 0u64;
            for chunk in &chunks {
                assert_eq!(chunk.start, expected_start);
                assert!(chunk.start <= chunk.end);
                assert!(chunk.len() <= MAX_CHUNK_SIZE);
                expected_start = chunk.end + 1;
            }
            assert_eq!(expected_start, size);
        }
    }

    #[test]
    fn parse_content_range_validates_bounds() {
        assert_eq!(
            parse_content_range("bytes 0-1023/4096"),
            Some((0, 1023, 4096))
        );
        assert_eq!(
            parse_content_range(" bytes 1024-4095/4096 "),
            Some((1024, 4095, 4096))
        );
        for invalid in [
            "",
            "items 0-10/20",
            "bytes */4096",
            "bytes 0-10/*",
            "bytes 10-5/20",
            "bytes 0-20/20",
            "bytes 0-25/20",
            "bytes a-b/20",
        ] {
            assert_eq!(parse_content_range(invalid), None, "{invalid}");
        }
    }

    fn sha256_of(data: &[u8]) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(data);
        hasher.finalize().into()
    }

    fn test_payload(size: usize) -> Vec<u8> {
        (0..size)
            .map(|i| ((i.wrapping_mul(31).wrapping_add(17)) & 0xFF) as u8)
            .collect()
    }

    fn test_multipart_config() -> MultipartConfig {
        MultipartConfig {
            min_size: 4096,
            concurrency: 4,
            min_chunk_size: 2048,
            max_chunk_size: 4096,
            max_retries: 2,
            retry_delay: Duration::from_millis(10),
        }
    }

    fn test_http_client() -> Client {
        Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap()
    }

    fn parse_request_range(headers: &str) -> Option<(usize, usize)> {
        for line in headers.lines() {
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("range") {
                    let rest = value.trim().strip_prefix("bytes=")?;
                    let (start, end) = rest.split_once('-')?;
                    return Some((start.parse().ok()?, end.parse().ok()?));
                }
            }
        }
        None
    }

    #[derive(Clone, Copy)]
    enum MockBehavior {
        Normal,
        IgnoreRange,
        TruncateSecondChunkOnce,
        ExpireRedirectAfterFirst,
        ChangeEtagAfterFirst,
        CorruptLastByte,
    }

    async fn spawn_mock_server(
        payload: Vec<u8>,
        behavior: MockBehavior,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = Arc::new(payload);
        let range_requests = Arc::new(AtomicUsize::new(0));
        let truncated_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let origin_hits = Arc::new(AtomicUsize::new(0));
        let cdn_old_hits = Arc::new(AtomicUsize::new(0));

        let range_requests_srv = range_requests.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let payload = payload.clone();
                let range_requests = range_requests_srv.clone();
                let truncated_once = truncated_once.clone();
                let origin_hits = origin_hits.clone();
                let cdn_old_hits = cdn_old_hits.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = socket.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let requested_range = parse_request_range(&req);

                    if matches!(behavior, MockBehavior::ExpireRedirectAfterFirst) {
                        if path == "/asset" {
                            let hit = origin_hits.fetch_add(1, AtomicOrdering::SeqCst);
                            let location = if hit == 0 {
                                format!("http://{addr}/cdn-old")
                            } else {
                                format!("http://{addr}/cdn-new")
                            };
                            let resp = format!(
                                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                            let _ = socket.write_all(resp.as_bytes()).await;
                            return;
                        }
                        if path == "/cdn-old" {
                            let hit = cdn_old_hits.fetch_add(1, AtomicOrdering::SeqCst);
                            if hit > 0 {
                                let resp = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                let _ = socket.write_all(resp.as_bytes()).await;
                                return;
                            }
                        }
                    }

                    match (behavior, requested_range) {
                        (MockBehavior::IgnoreRange, _) | (_, None) => {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                payload.len()
                            );
                            let _ = socket.write_all(header.as_bytes()).await;
                            let _ = socket.write_all(&payload).await;
                        }
                        (_, Some((start, end))) => {
                            let count = range_requests.fetch_add(1, AtomicOrdering::SeqCst);
                            let mut slice = payload[start..=end].to_vec();
                            if matches!(behavior, MockBehavior::CorruptLastByte)
                                && end + 1 == payload.len()
                            {
                                *slice.last_mut().unwrap() ^= 0xFF;
                            }
                            let etag = if matches!(behavior, MockBehavior::ChangeEtagAfterFirst)
                                && start > 0
                            {
                                "\"etag-v2\""
                            } else {
                                "\"etag-v1\""
                            };
                            let header = format!(
                                "HTTP/1.1 206 Partial Content\r\nETag: {etag}\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                payload.len(),
                                slice.len()
                            );
                            let _ = socket.write_all(header.as_bytes()).await;
                            if matches!(behavior, MockBehavior::TruncateSecondChunkOnce)
                                && count >= 1
                                && !truncated_once.swap(true, AtomicOrdering::SeqCst)
                            {
                                let _ = socket.write_all(&slice[..slice.len() / 2]).await;
                                return;
                            }
                            let _ = socket.write_all(&slice).await;
                        }
                    }
                });
            }
        });
        (format!("http://{addr}/asset"), range_requests, handle)
    }

    #[tokio::test]
    async fn multipart_download_reassembles_concurrent_ranges_and_verifies_hash() {
        let payload = test_payload(64 * 1024 + 333);
        let expected_hash = sha256_of(&payload);
        let (url, range_requests, server) =
            spawn_mock_server(payload.clone(), MockBehavior::Normal).await;

        let dir = tempfile::tempdir().unwrap();
        let partial = dir.path().join("installer.partial");
        let (tx, rx) = watch::channel(DownloadProgress::default());
        let progress = Arc::new(tx);

        download_asset_to_file(
            &test_http_client(),
            &url,
            payload.len() as u64,
            expected_hash,
            &partial,
            &progress,
            test_multipart_config(),
            RedirectScope::AllowAll,
        )
        .await
        .unwrap();

        assert!(range_requests.load(AtomicOrdering::SeqCst) >= 8);
        assert_eq!(std::fs::read(&partial).unwrap(), payload);
        assert_eq!(
            *rx.borrow(),
            DownloadProgress {
                downloaded_bytes: payload.len() as u64,
                total_bytes: payload.len() as u64,
                mirror: false,
                verifying: true,
            }
        );
        server.abort();
    }

    #[tokio::test]
    async fn multipart_download_falls_back_when_server_returns_full_200() {
        let payload = test_payload(24 * 1024 + 19);
        let expected_hash = sha256_of(&payload);
        let (url, range_requests, server) =
            spawn_mock_server(payload.clone(), MockBehavior::IgnoreRange).await;

        let dir = tempfile::tempdir().unwrap();
        let partial = dir.path().join("installer.partial");
        let (tx, rx) = watch::channel(DownloadProgress::default());
        let progress = Arc::new(tx);

        download_asset_to_file(
            &test_http_client(),
            &url,
            payload.len() as u64,
            expected_hash,
            &partial,
            &progress,
            test_multipart_config(),
            RedirectScope::AllowAll,
        )
        .await
        .unwrap();

        assert_eq!(range_requests.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(std::fs::read(&partial).unwrap(), payload);
        assert_eq!(rx.borrow().downloaded_bytes, payload.len() as u64);
        server.abort();
    }

    #[tokio::test]
    async fn multipart_download_retries_truncated_chunk_and_recovers() {
        let payload = test_payload(32 * 1024 + 77);
        let expected_hash = sha256_of(&payload);
        let (url, _, server) =
            spawn_mock_server(payload.clone(), MockBehavior::TruncateSecondChunkOnce).await;

        let dir = tempfile::tempdir().unwrap();
        let partial = dir.path().join("installer.partial");
        let (tx, rx) = watch::channel(DownloadProgress::default());
        let progress = Arc::new(tx);

        download_asset_to_file(
            &test_http_client(),
            &url,
            payload.len() as u64,
            expected_hash,
            &partial,
            &progress,
            test_multipart_config(),
            RedirectScope::AllowAll,
        )
        .await
        .unwrap();

        assert_eq!(std::fs::read(&partial).unwrap(), payload);
        assert_eq!(rx.borrow().downloaded_bytes, payload.len() as u64);
        server.abort();
    }

    #[tokio::test]
    async fn multipart_download_refreshes_expired_redirect_url_on_403() {
        let payload = test_payload(32 * 1024 + 55);
        let expected_hash = sha256_of(&payload);
        let (url, _, server) =
            spawn_mock_server(payload.clone(), MockBehavior::ExpireRedirectAfterFirst).await;

        let dir = tempfile::tempdir().unwrap();
        let partial = dir.path().join("installer.partial");
        let (tx, rx) = watch::channel(DownloadProgress::default());
        let progress = Arc::new(tx);

        download_asset_to_file(
            &test_http_client(),
            &url,
            payload.len() as u64,
            expected_hash,
            &partial,
            &progress,
            test_multipart_config(),
            RedirectScope::AllowAll,
        )
        .await
        .unwrap();

        assert_eq!(std::fs::read(&partial).unwrap(), payload);
        assert_eq!(rx.borrow().downloaded_bytes, payload.len() as u64);
        server.abort();
    }

    #[tokio::test]
    async fn multipart_download_rejects_corrupted_bytes_and_etag_change() {
        let payload = test_payload(24 * 1024 + 11);
        let expected_hash = sha256_of(&payload);

        let (url, _, server) =
            spawn_mock_server(payload.clone(), MockBehavior::CorruptLastByte).await;
        let dir = tempfile::tempdir().unwrap();
        let partial = dir.path().join("corrupt.partial");
        let (tx, _) = watch::channel(DownloadProgress::default());
        let err = download_asset_to_file(
            &test_http_client(),
            &url,
            payload.len() as u64,
            expected_hash,
            &partial,
            &Arc::new(tx),
            test_multipart_config(),
            RedirectScope::AllowAll,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, UpdateError::ChecksumMismatch), "{err:?}");
        server.abort();

        let (url, _, server) =
            spawn_mock_server(payload.clone(), MockBehavior::ChangeEtagAfterFirst).await;
        let partial = dir.path().join("etag.partial");
        let (tx, _) = watch::channel(DownloadProgress::default());
        let err = download_asset_to_file(
            &test_http_client(),
            &url,
            payload.len() as u64,
            expected_hash,
            &partial,
            &Arc::new(tx),
            test_multipart_config(),
            RedirectScope::AllowAll,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, UpdateError::InvalidRelease(_)), "{err:?}");
        server.abort();
    }

    #[derive(Clone)]
    enum MockCheckBehavior {
        Status(u16),
        HtmlErrorPage,
        ServeManifest {
            manifest: String,
            installer_size: u64,
            head_method_not_allowed: bool,
        },
    }

    async fn spawn_mock_check_server(
        behavior: MockCheckBehavior,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let behavior = behavior.clone();
                let hits = hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = socket.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    hits.fetch_add(1, AtomicOrdering::SeqCst);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let mut first_line = req.lines().next().unwrap_or("").split_whitespace();
                    let method = first_line.next().unwrap_or("GET");
                    let path = first_line.next().unwrap_or("/");

                    match behavior {
                        MockCheckBehavior::Status(code) => {
                            let resp = format!(
                                "HTTP/1.1 {code} Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                            let _ = socket.write_all(resp.as_bytes()).await;
                        }
                        MockCheckBehavior::HtmlErrorPage => {
                            let body = "<html><body>Mirror temporarily unavailable</body></html>";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = socket.write_all(resp.as_bytes()).await;
                        }
                        MockCheckBehavior::ServeManifest {
                            manifest,
                            installer_size,
                            head_method_not_allowed,
                        } => {
                            if path.ends_with(CHECKSUM_NAME) {
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{manifest}",
                                    manifest.len()
                                );
                                let _ = socket.write_all(resp.as_bytes()).await;
                            } else if method == "HEAD" {
                                if head_method_not_allowed {
                                    let resp = "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                    let _ = socket.write_all(resp.as_bytes()).await;
                                } else {
                                    let resp = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Length: {installer_size}\r\nConnection: close\r\n\r\n"
                                    );
                                    let _ = socket.write_all(resp.as_bytes()).await;
                                }
                            } else if parse_request_range(&req) == Some((0, 0)) {
                                let resp = format!(
                                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/{installer_size}\r\nContent-Length: 1\r\nConnection: close\r\n\r\nX"
                                );
                                let _ = socket.write_all(resp.as_bytes()).await;
                            } else {
                                let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                let _ = socket.write_all(resp.as_bytes()).await;
                            }
                        }
                    }
                });
            }
        });
        (format!("http://{addr}"), hits, handle)
    }

    #[tokio::test]
    async fn check_falls_back_to_healthy_mirror_and_probes_size_via_range_on_405() {
        let client = test_http_client();
        let (direct_base, direct_hits, direct_srv) =
            spawn_mock_check_server(MockCheckBehavior::Status(503)).await;
        let (broken_mirror_base, broken_hits, broken_srv) =
            spawn_mock_check_server(MockCheckBehavior::HtmlErrorPage).await;
        let (good_mirror_base, good_hits, good_srv) =
            spawn_mock_check_server(MockCheckBehavior::ServeManifest {
                manifest: manifest_for("2.1.0"),
                installer_size: 42_000,
                head_method_not_allowed: true,
            })
            .await;

        let make_rewrite = |base: String| {
            move |github_url: &str| {
                let parsed = Url::parse(github_url).unwrap();
                format!("{base}{}", parsed.path())
            }
        };

        type TestCheckCandidate<'a> = (&'a Client, String, bool, Box<dyn Fn(&str) -> String>);
        let candidates: Vec<TestCheckCandidate<'_>> = vec![
            (
                &client,
                format!("{direct_base}/{CHECKSUM_NAME}"),
                true,
                Box::new(make_rewrite(direct_base)),
            ),
            (
                &client,
                format!("{broken_mirror_base}/{CHECKSUM_NAME}"),
                false,
                Box::new(make_rewrite(broken_mirror_base)),
            ),
            (
                &client,
                format!("{good_mirror_base}/{CHECKSUM_NAME}"),
                false,
                Box::new(make_rewrite(good_mirror_base)),
            ),
        ];

        let update = check_with_fallback(
            &candidates,
            UpdateChannel::Stable,
            &parse_version("1.0.0").unwrap(),
        )
        .await
        .unwrap()
        .unwrap();

        assert_eq!(update.version, "2.1.0");
        assert_eq!(update.size, 42_000);
        assert_eq!(direct_hits.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(broken_hits.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(good_hits.load(AtomicOrdering::SeqCst), 3); // GET manifest + HEAD 405 + GET Range 0-0

        direct_srv.abort();
        broken_srv.abort();
        good_srv.abort();
    }

    #[tokio::test]
    async fn direct_404_returns_none_without_calling_mirrors() {
        let client = test_http_client();
        let (direct_base, direct_hits, direct_srv) =
            spawn_mock_check_server(MockCheckBehavior::Status(404)).await;
        let (mirror_base, mirror_hits, mirror_srv) =
            spawn_mock_check_server(MockCheckBehavior::ServeManifest {
                manifest: manifest_for("2.1.0"),
                installer_size: 42_000,
                head_method_not_allowed: false,
            })
            .await;

        type TestCheckCandidate<'a> = (&'a Client, String, bool, Box<dyn Fn(&str) -> String>);
        let candidates: Vec<TestCheckCandidate<'_>> = vec![
            (
                &client,
                format!("{direct_base}/{CHECKSUM_NAME}"),
                true,
                Box::new(move |_| format!("{direct_base}/installer")),
            ),
            (
                &client,
                format!("{mirror_base}/{CHECKSUM_NAME}"),
                false,
                Box::new(move |_| format!("{mirror_base}/installer")),
            ),
        ];

        let result = check_with_fallback(
            &candidates,
            UpdateChannel::Preview,
            &parse_version("1.0.0").unwrap(),
        )
        .await
        .unwrap();

        assert!(result.is_none());
        assert_eq!(direct_hits.load(AtomicOrdering::SeqCst), 1);
        assert_eq!(mirror_hits.load(AtomicOrdering::SeqCst), 0);

        direct_srv.abort();
        mirror_srv.abort();
    }

    #[tokio::test]
    async fn download_falls_back_to_mirror_when_direct_corrupts_or_fails() {
        let payload = test_payload(24 * 1024 + 13);
        let expected_hash = sha256_of(&payload);
        let (bad_url, _, bad_server) =
            spawn_mock_server(payload.clone(), MockBehavior::CorruptLastByte).await;
        let (good_url, _, good_server) =
            spawn_mock_server(payload.clone(), MockBehavior::Normal).await;

        let client = test_http_client();
        let dir = tempfile::tempdir().unwrap();
        let partial = dir.path().join("fallback.partial");
        let (tx, rx) = watch::channel(DownloadProgress::default());
        let progress = Arc::new(tx);

        let candidates = vec![
            (&client, bad_url, RedirectScope::AllowAll),
            (&client, good_url, RedirectScope::AllowAll),
        ];
        download_with_fallback(
            &candidates,
            payload.len() as u64,
            expected_hash,
            &partial,
            &progress,
            test_multipart_config(),
        )
        .await
        .unwrap();

        assert_eq!(std::fs::read(&partial).unwrap(), payload);
        assert_eq!(rx.borrow().downloaded_bytes, payload.len() as u64);

        bad_server.abort();
        good_server.abort();
    }
}
