// Copyright (c) 2025 Hamadi
// Licensed under the MIT License

//! JRE download and extraction.

use std::io::Cursor;
use std::path::{Path, PathBuf};

use crate::errors::{JreError, JreResult};
use path_absolutize::Absolutize;
use tokio::fs;
use tokio::time::{sleep, Duration};

use lighty_core::download::ResumableDownload;
use lighty_core::extract::{tar_gz_extract, zip_extract};
use lighty_core::system::{Architecture, OperatingSystem, ARCHITECTURE, OS};
use lighty_core::DownloadError;

use super::JavaDistribution;

#[cfg(feature = "events")]
use lighty_event::{Event, EventBus, JavaEvent};

fn is_transient_installation_io_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::PermissionDenied
            | std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::Interrupted
    ) || matches!(err.raw_os_error(), Some(5) | Some(32))
}

/// Locates an existing Java binary in the runtime directory
pub async fn find_java_binary(
    runtimes_folder: &Path,
    distribution: &JavaDistribution,
    version: &u8,
    arch: Architecture,
) -> JreResult<PathBuf> {
    let effective_distribution = distribution
        .get_fallback(*version)
        .unwrap_or_else(|| distribution.clone());

    let runtime_dir = build_runtime_path(runtimes_folder, &effective_distribution, version, arch);
    let binary_path = locate_binary_in_directory(&runtime_dir).await?;

    #[cfg(unix)]
    ensure_executable_permissions(&binary_path).await?;

    Ok(binary_path.absolutize()?.to_path_buf())
}

/// Downloads and installs a JRE to the specified directory (with events feature)
#[cfg(feature = "events")]
pub async fn jre_download<F>(
    runtimes_folder: &Path,
    distribution: &JavaDistribution,
    version: &u8,
    arch: Architecture,
    on_progress: F,
    event_bus: Option<&EventBus>,
) -> JreResult<PathBuf>
where
    F: Fn(u64, u64),
{
    let effective_distribution = distribution
        .get_fallback(*version)
        .unwrap_or_else(|| distribution.clone());

    let runtime_dir = build_runtime_path(runtimes_folder, &effective_distribution, version, arch);
    prepare_installation_directory_with_retry(&runtime_dir).await?;

    let download_urls = build_download_candidates(&effective_distribution, version, arch).await?;
    let primary_url = &download_urls[0];

    let mut expected_total_bytes = 0;
    if let Some(bus) = event_bus {
        // Only tells the interface the size: when it fails, the download below has its own retries.
        let response = lighty_core::hosts::HTTP_CLIENT
            .get(primary_url)
            .header("accept-encoding", "identity")
            .send()
            .await
            .and_then(|response| response.error_for_status());
        let total_bytes = match &response {
            Ok(response) => {
                let is_identity = response
                    .headers()
                    .get("content-encoding")
                    .and_then(|value| value.to_str().ok())
                    .is_none_or(|encoding| encoding.eq_ignore_ascii_case("identity"));
                if is_identity { response.content_length().unwrap_or(0) } else { 0 }
            }
            Err(_) => 0,
        };
        drop(response);

        expected_total_bytes = total_bytes;

        bus.emit(Event::Java(JavaEvent::JavaDownloadStarted {
            distribution: effective_distribution.get_name().to_string(),
            version: *version,
            total_bytes,
        }));
    }

    let archive_bytes = {
        let event_bus_ref = event_bus;
        let progress_cb = |current: u64, total: u64| {
            on_progress(current, total);

            if let Some(bus) = event_bus_ref {
                if current > 0 {
                    let effective_total = if total > 0 { total } else { expected_total_bytes };
                    let percent = if effective_total > 0 {
                        let raw = (current as f64 / effective_total as f64) * 100.0;
                        raw.min(100.0)
                    } else {
                        0.0
                    };

                    bus.emit(Event::Java(JavaEvent::JavaDownloadProgress {
                        percent: percent as f32,
                    }));
                }
            }
        };

        download_with_retries(&download_urls, &ROUND_DELAYS, RESUME_DELAY, &progress_cb).await?
    };

    if let Some(bus) = event_bus {
        bus.emit(Event::Java(JavaEvent::JavaDownloadCompleted {
            distribution: effective_distribution.get_name().to_string(),
            version: *version,
        }));
        bus.emit(Event::Java(JavaEvent::JavaExtractionStarted {
            distribution: effective_distribution.get_name().to_string(),
            version: *version,
        }));
    }

    extract_archive(&archive_bytes, &runtime_dir, event_bus).await?;
    let binary_path = find_java_binary(runtimes_folder, &effective_distribution, version, arch).await?;

    if let Some(bus) = event_bus {
        bus.emit(Event::Java(JavaEvent::JavaExtractionCompleted {
            distribution: effective_distribution.get_name().to_string(),
            version: *version,
            binary_path: binary_path.to_string_lossy().to_string(),
        }));
    }

    Ok(binary_path)
}

/// Downloads and installs a JRE to the specified directory (without events feature)
#[cfg(not(feature = "events"))]
pub async fn jre_download<F>(
    runtimes_folder: &Path,
    distribution: &JavaDistribution,
    version: &u8,
    arch: Architecture,
    on_progress: F,
) -> JreResult<PathBuf>
where
    F: Fn(u64, u64),
{
    let effective_distribution = distribution
        .get_fallback(*version)
        .unwrap_or_else(|| distribution.clone());

    let runtime_dir = build_runtime_path(runtimes_folder, &effective_distribution, version, arch);
    prepare_installation_directory_with_retry(&runtime_dir).await?;

    let download_urls = build_download_candidates(&effective_distribution, version, arch).await?;

    let archive_bytes = {
        let progress_cb = |current: u64, total: u64| {
            on_progress(current, total);
        };

        download_with_retries(&download_urls, &ROUND_DELAYS, RESUME_DELAY, &progress_cb).await?
    };

    extract_archive(&archive_bytes, &runtime_dir).await?;
    find_java_binary(runtimes_folder, &effective_distribution, version, arch).await
}

// ============================================================================
// Private Helper Functions
// ============================================================================

async fn build_download_candidates(
    distribution: &JavaDistribution,
    version: &u8,
    arch: Architecture,
) -> JreResult<Vec<String>> {
    let mut urls = Vec::new();

    urls.push(distribution.get_download_url(version, arch).await?);

    if matches!(distribution, JavaDistribution::Temurin) {
        for candidate in [JavaDistribution::Zulu, JavaDistribution::Liberica] {
            if candidate.supports_version(*version) {
                if let Ok(url) = candidate.get_download_url(version, arch).await {
                    urls.push(url);
                }
            }
        }
    }

    Ok(urls)
}

/// `<distribution>_<version>`, with the architecture when it is not the computer's own (`temurin_17_x64`).
pub fn build_runtime_path(
    runtimes_folder: &Path,
    distribution: &JavaDistribution,
    version: &u8,
    arch: Architecture,
) -> PathBuf {
    let mut path = runtimes_folder.to_path_buf();
    let mut folder = format!("{}_{}", distribution.get_name(), version);
    if arch != ARCHITECTURE {
        folder.push_str(&format!("_{arch}"));
    }
    path.push(folder);
    path
}

async fn prepare_installation_directory(runtime_dir: &Path) -> JreResult<()> {
    if runtime_dir.exists() {
        fs::remove_dir_all(runtime_dir).await?;
    }
    fs::create_dir_all(runtime_dir).await?;
    Ok(())
}

async fn prepare_installation_directory_with_retry(runtime_dir: &Path) -> JreResult<()> {
    const MAX_IO_RETRIES: usize = 3;
    const RETRY_DELAY_MS: u64 = 400;

    let mut last_error: Option<JreError> = None;

    for attempt in 1..=MAX_IO_RETRIES {
        match prepare_installation_directory(runtime_dir).await {
            Ok(()) => return Ok(()),
            Err(JreError::Io(err)) if is_transient_installation_io_error(&err) && attempt < MAX_IO_RETRIES => {
                last_error = Some(JreError::Io(err));
                lighty_core::trace_warn!(
                    "[Java] Permission denied preparing {:?}, retrying ({}/{})",
                    runtime_dir,
                    attempt,
                    MAX_IO_RETRIES
                );
                sleep(Duration::from_millis(RETRY_DELAY_MS)).await;
            }
            Err(err) => return Err(err),
        }
    }

    Err(last_error.unwrap_or_else(|| {
        JreError::Io(std::io::Error::other("Failed to prepare runtime directory"))
    }))
}

/// Waits between rounds over every mirror: together with the connection timeouts they outlast a short loss of
/// connection (a Wi-Fi drop, a router that restarts its session).
const ROUND_DELAYS: [Duration; 4] = [
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
];

/// Wait before resuming from the same mirror after a cut.
const RESUME_DELAY: Duration = Duration::from_secs(1);

/// Resumes in a row from one mirror before moving to the next one.
const MAX_RESUMES: usize = 10;

/// Whether asking the same URL again is pointless (the file is not there, or access is refused).
fn is_permanent_download_error(err: &DownloadError) -> bool {
    match err {
        DownloadError::Http(err) => err.status().is_some_and(|status| {
            status.is_client_error() && !matches!(status.as_u16(), 408 | 416 | 425 | 429)
        }),
        DownloadError::Io(_) => false,
    }
}

/// Downloads the archive from the first mirror that delivers it whole. Each mirror keeps what it already sent, so a
/// cut only costs the part that was missing.
async fn download_with_retries<F>(
    download_urls: &[String],
    round_delays: &[Duration],
    resume_delay: Duration,
    on_progress: &F,
) -> JreResult<Vec<u8>>
where
    F: Fn(u64, u64),
{
    let mut mirrors: Vec<ResumableDownload> = download_urls.iter().map(ResumableDownload::new).collect();
    let mut last_error: Option<DownloadError> = None;

    for round in 0..=round_delays.len() {
        let mut index = 0;
        'mirrors: while index < mirrors.len() {
            for resume in 0..=MAX_RESUMES {
                let mirror = &mut mirrors[index];
                let before = mirror.received();
                let err = match mirror.advance(on_progress).await {
                    Ok(()) => return Ok(mirrors.swap_remove(index).into_bytes()),
                    Err(err) => err,
                };
                let received = mirror.received();
                lighty_core::trace_warn!(
                    "[Java] Download from {} failed with {} bytes received (round {}): {:?}",
                    mirror.url(),
                    received,
                    round + 1,
                    err
                );

                let permanent = is_permanent_download_error(&err);
                last_error = Some(err);
                if permanent {
                    mirrors.remove(index);
                    continue 'mirrors;
                }
                if received <= before || resume == MAX_RESUMES {
                    break;
                }
                sleep(resume_delay).await;
            }
            index += 1;
        }

        if mirrors.is_empty() {
            break;
        }
        if let Some(delay) = round_delays.get(round) {
            sleep(*delay).await;
        }
    }

    Err(JreError::Transfer(last_error.unwrap_or_else(|| {
        DownloadError::Io(std::io::Error::other(
            "No candidates available for download",
        ))
    })))
}

/// Extracts the JRE archive based on the operating system (with events feature)
#[cfg(feature = "events")]
async fn extract_archive(
    archive_bytes: &[u8],
    destination: &Path,
    event_bus: Option<&EventBus>,
) -> JreResult<()> {
    let cursor = Cursor::new(archive_bytes);

    match OS {
        OperatingSystem::WINDOWS => {
            zip_extract(cursor, destination, event_bus)
                .await?;
        }
        OperatingSystem::LINUX | OperatingSystem::OSX => {
            tar_gz_extract(cursor, destination, event_bus)
                .await?;
        }
        OperatingSystem::UNKNOWN => {
            return Err(JreError::UnsupportedOS);
        }
    }

    Ok(())
}

/// Extracts the JRE archive based on the operating system (without events feature)
#[cfg(not(feature = "events"))]
async fn extract_archive(archive_bytes: &[u8], destination: &Path) -> JreResult<()> {
    let cursor = Cursor::new(archive_bytes);

    match OS {
        OperatingSystem::WINDOWS => {
            zip_extract(cursor, destination)
                .await?;
        }
        OperatingSystem::LINUX | OperatingSystem::OSX => {
            tar_gz_extract(cursor, destination)
                .await?;
        }
        OperatingSystem::UNKNOWN => {
            return Err(JreError::UnsupportedOS);
        }
    }

    Ok(())
}

/// Locates the java binary within the extracted JRE directory
///
/// The structure varies by OS and distribution:
/// - Windows: jre_root/bin/java.exe
/// - macOS (bundle): jre_root/Contents/Home/bin/java (Temurin)
/// - macOS (nested bundle): jre_root/*.jre/Contents/Home/bin/java (Zulu Java 8)
/// - macOS (flat): jre_root/bin/java (Liberica tar.gz)
/// - Linux: jre_root/bin/java
async fn locate_binary_in_directory(runtime_dir: &Path) -> JreResult<PathBuf> {
    // Iterate entries to find the best candidate JRE root directory.
    // Prefer directories that contain expected java binaries (bin/java, bin/java.exe,
    // or Contents/Home/bin/java). As a fallback, use the first directory found.
    let mut entries = fs::read_dir(runtime_dir).await?;
    let mut first_dir: Option<PathBuf> = None;
    let mut candidate: Option<PathBuf> = None;

    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if path.is_dir() {
            // Save first directory as fallback
            if first_dir.is_none() {
                first_dir = Some(path.clone());
            }

            // Heuristics: check common binary locations inside the directory
            let looks_like_jre = path.join("bin").join("java").exists()
                || path.join("bin").join("java.exe").exists()
                || path.join("Contents").join("Home").join("bin").join("java").exists();

            if looks_like_jre {
                candidate = Some(path);
                break;
            }
        }
    }

    let jre_root = if let Some(c) = candidate {
        c
    } else if let Some(f) = first_dir {
        f
    } else {
        return Err(JreError::NotFound {
            path: runtime_dir.to_path_buf(),
        });
    };

    // Build path to java binary based on OS
    let java_binary = match OS {
        OperatingSystem::WINDOWS => jre_root.join("bin").join("java.exe"),
        OperatingSystem::OSX => {
            // macOS: Try multiple structures in order of likelihood

            // 1. Direct bundle: jre_root/Contents/Home/bin/java (Temurin, most Zulu versions)
            let bundle_path = jre_root.join("Contents").join("Home").join("bin").join("java");
            if bundle_path.exists() {
                bundle_path
            }
            // 2. Nested .jre bundle: jre_root/*.jre/Contents/Home/bin/java (Zulu Java 8)
            else if let Some(nested) = find_nested_jre_bundle(&jre_root).await {
                nested
            }
            // 3. Flat structure: jre_root/bin/java (Liberica tar.gz)
            else {
                jre_root.join("bin").join("java")
            }
        }
        _ => jre_root.join("bin").join("java"),
    };

    // Verify the binary exists
    if !java_binary.exists() {
        return Err(JreError::NotFound {
            path: java_binary.clone(),
        });
    }

    Ok(java_binary)
}

/// Finds a nested .jre bundle inside the JRE root (Zulu Java 8 on macOS)
#[cfg(target_os = "macos")]
async fn find_nested_jre_bundle(jre_root: &Path) -> Option<PathBuf> {
    let mut entries = fs::read_dir(jre_root).await.ok()?;

    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.is_dir() {
            let name = path.file_name()?.to_str()?;
            if name.ends_with(".jre") {
                let java_path = path.join("Contents").join("Home").join("bin").join("java");
                if java_path.exists() {
                    return Some(java_path);
                }
            }
        }
    }
    None
}

#[cfg(not(target_os = "macos"))]
async fn find_nested_jre_bundle(_jre_root: &Path) -> Option<PathBuf> {
    None
}

/// Ensures the java binary has execution permissions on Unix systems
#[cfg(unix)]
async fn ensure_executable_permissions(binary_path: &Path) -> JreResult<()> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = fs::metadata(binary_path).await?;
    let current_permissions = metadata.permissions();

    // Check if any execute bit is set (owner, group, or other)
    if current_permissions.mode() & 0o111 == 0 {
        // No execute permissions, set them (rwxr-xr-x)
        let mut new_permissions = current_permissions;
        new_permissions.set_mode(0o755);
        fs::set_permissions(binary_path, new_permissions).await?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const NO_WAIT: [Duration; 4] = [Duration::ZERO; 4];

    /// Answers each connection with the next response and closes it; returns the base URL and the received requests.
    async fn serve(responses: Vec<Vec<u8>>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/java.zip", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        tokio::spawn(async move {
            for response in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    match socket.read(&mut buffer).await.unwrap() {
                        0 => break,
                        read => request.extend_from_slice(&buffer[..read]),
                    }
                }
                seen.lock().unwrap().push(String::from_utf8_lossy(&request).to_lowercase());
                socket.write_all(&response).await.unwrap();
                socket.shutdown().await.ok();
            }
        });
        (url, requests)
    }

    fn response(status: &str, headers: &str, length: usize, body: &str) -> Vec<u8> {
        format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n{headers}\r\n{body}").into_bytes()
    }

    async fn download(urls: &[String]) -> JreResult<Vec<u8>> {
        download_with_retries(urls, &NO_WAIT, Duration::ZERO, &|_, _| {}).await
    }

    #[tokio::test]
    async fn a_cut_download_continues_where_it_stopped() {
        let (url, requests) = serve(vec![
            response("200 OK", "ETag: \"a\"\r\n", 10, "01234567"),
            response("206 Partial Content", "ETag: \"a\"\r\nContent-Range: bytes 8-9/10\r\n", 2, "89"),
        ])
        .await;
        assert_eq!(download(&[url]).await.unwrap(), b"0123456789");
        let requests = requests.lock().unwrap();
        assert!(!requests[0].contains("range:"));
        assert!(requests[1].contains("range: bytes=8-"));
    }

    #[tokio::test]
    async fn a_file_that_changed_is_downloaded_again() {
        let (url, _) = serve(vec![
            response("200 OK", "ETag: \"a\"\r\n", 10, "01234567"),
            response("206 Partial Content", "ETag: \"b\"\r\nContent-Range: bytes 8-9/10\r\n", 2, "xx"),
            response("200 OK", "ETag: \"b\"\r\n", 10, "abcdefghxx"),
        ])
        .await;
        assert_eq!(download(&[url]).await.unwrap(), b"abcdefghxx");
    }

    #[tokio::test]
    async fn a_server_without_ranges_starts_over() {
        let (url, _) = serve(vec![
            response("200 OK", "", 10, "01234567"),
            response("200 OK", "", 10, "0123456789"),
        ])
        .await;
        assert_eq!(download(&[url]).await.unwrap(), b"0123456789");
    }

    #[tokio::test]
    async fn every_mirror_down_is_tried_again_later() {
        let down = || response("503 Service Unavailable", "", 0, "");
        let (first, _) = serve(vec![down(), down(), response("200 OK", "", 4, "java")]).await;
        let (second, requests) = serve(vec![down(), down()]).await;
        assert_eq!(download(&[first, second]).await.unwrap(), b"java");
        assert_eq!(requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_missing_file_is_not_asked_again() {
        let missing = || response("404 Not Found", "", 0, "");
        let (url, requests) = serve(vec![missing(), missing()]).await;
        assert!(download(&[url]).await.is_err());
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_java_for_another_architecture_has_its_own_folder() {
        let folder = |arch| build_runtime_path(Path::new("java"), &JavaDistribution::Temurin, &17, arch);
        assert_eq!(folder(ARCHITECTURE), Path::new("java").join("temurin_17"));
        let other = if ARCHITECTURE == Architecture::X64 { Architecture::AARCH64 } else { Architecture::X64 };
        assert_eq!(folder(other), Path::new("java").join(format!("temurin_17_{other}")));
    }
}
