//! Version-specific audited Forge installer acquisition and approved host runner.
//! Supports reviewed Forge 1.16.5 and 1.20.1 release adapters with independent
//! metadata pins. Processor output caching is limited to Forge 1.20.1-47.4.10.
use crate::forge_publish::ApprovedForgePublishInputs;
use reqwest::blocking::Client;
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use sha2::Sha256;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use tl_loader::{
    forge_graph::{BoundValue, ForgeBindings, InstallerEntryEvidence},
    forge_playable::{
        ForgeLibraryOrigin, PackForgeSelection, VerifiedForgeJava, VerifiedForgeLibrary,
    },
    forge_provenance::{audit_official_forge_metadata, SourceRequirement},
    runtime::{
        ForgeProcessorCacheKey, ProcessorCacheDisposition, ProcessorExecutionProvenance,
        VerifiedProcessorExecution, VerifiedProcessorJar,
        FORGE_1201_47410_CLIENT_PROCESSOR_GRAPH_SHA1,
    },
};
use zip::ZipArchive;

const MAX_LIB: u64 = 256 * 1024 * 1024;
static FORGE_PART_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct ProcessorCacheLock {
    path: PathBuf,
}
impl Drop for ProcessorCacheLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn acquire_processor_cache_lock(
    path: &Path,
    cancelled: &AtomicBool,
) -> Result<ProcessorCacheLock, String> {
    let started = Instant::now();
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return Err("processor cache lock wait cancelled".into());
        }
        match OpenOptions::new().write(true).create_new(true).open(path) {
            Ok(mut file) => {
                let lock = ProcessorCacheLock {
                    path: path.to_path_buf(),
                };
                let write_result =
                    writeln!(file, "pid={}", std::process::id()).and_then(|_| file.sync_all());
                drop(file);
                if let Err(error) = write_result {
                    drop(lock);
                    return Err(format!("Forge processor cache lock write: {error}"));
                }
                return Ok(lock);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if started.elapsed() > Duration::from_secs(60) {
                    return Err("timed out waiting for Forge processor cache lock".into());
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(format!("Forge processor cache lock: {error}")),
        }
    }
}

#[cfg(windows)]
fn is_cache_reparse_point(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    metadata.file_attributes() & 0x0400 != 0
}
#[cfg(not(windows))]
fn is_cache_reparse_point(_metadata: &std::fs::Metadata) -> bool {
    false
}

fn reject_cache_reparse_ancestors(path: &Path) -> Result<(), String> {
    for ancestor in path.ancestors() {
        if let Ok(metadata) = fs::symlink_metadata(ancestor) {
            if metadata.file_type().is_symlink() || is_cache_reparse_point(&metadata) {
                return Err(format!(
                    "Forge processor cache path contains a symlink/reparse point: {}",
                    ancestor.display()
                ));
            }
        }
    }
    Ok(())
}

/// Populate only from an already sealed execution request. The staging directory
/// is private and renamed atomically while holding a process-wide file lock.
fn populate_processor_cache(
    request: &tl_loader::runtime::ProcessorRunRequest,
    cache_root: &Path,
    operation_id: &str,
    cancelled: &AtomicBool,
) -> Result<(u64, u64), String> {
    let parent = cache_root
        .parent()
        .ok_or("invalid Forge processor cache parent")?;
    reject_cache_reparse_ancestors(parent)?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    reject_cache_reparse_ancestors(parent)?;
    let lock_path = cache_root.with_extension("lock");
    let _lock = acquire_processor_cache_lock(&lock_path, cancelled)?;
    if cancelled.load(Ordering::SeqCst) {
        return Err("processor cache population cancelled".into());
    }
    let stage = parent.join(format!(
        ".{}-stage-{}",
        cache_root
            .file_name()
            .and_then(|x| x.to_str())
            .ok_or("invalid cache key path")?,
        operation_id
    ));
    if fs::symlink_metadata(&stage).is_ok() {
        return Err("Forge processor cache staging path already exists".into());
    }
    fs::create_dir(&stage).map_err(|e| e.to_string())?;
    if let Err(error) = reject_cache_reparse_ancestors(&stage) {
        let _ = fs::remove_dir_all(&stage);
        return Err(error);
    }
    let result = (|| {
        let mut bytes = 0_u64;
        let mut files = 0_u64;
        let mut seen_outputs = BTreeSet::new();
        for processor in &request.processors {
            for output in &processor.outputs {
                if !seen_outputs.insert(output.relative_path.as_str()) {
                    return Err("duplicate Forge processor cache output path".into());
                }
                if cancelled.load(Ordering::SeqCst) {
                    return Err("processor cache population cancelled".into());
                }
                let relative =
                    crate::safe_path(&output.relative_path).map_err(|e| e.to_string())?;
                let source = request.stage_root.join(&relative);
                reject_cache_reparse_ancestors(&source)?;
                verify(&source, &output.sha1, None, MAX_LIB)?;
                let destination = stage.join(&relative);
                let destination_parent =
                    destination.parent().ok_or("invalid cache output parent")?;
                fs::create_dir_all(destination_parent).map_err(|e| e.to_string())?;
                reject_cache_reparse_ancestors(destination_parent)?;
                fs::copy(&source, &destination).map_err(|e| e.to_string())?;
                verify(&destination, &output.sha1, None, MAX_LIB)?;
                bytes = bytes
                    .saturating_add(fs::metadata(&destination).map_err(|e| e.to_string())?.len());
                files = files.saturating_add(1);
            }
        }
        if files == 0 {
            return Err("Forge processor execution declared no cacheable outputs".into());
        }
        if let Ok(metadata) = fs::symlink_metadata(cache_root) {
            if metadata.file_type().is_symlink() || is_cache_reparse_point(&metadata) {
                return Err(
                    "refusing to replace symlink/reparse Forge processor cache root".into(),
                );
            }
            if metadata.is_dir() {
                fs::remove_dir_all(cache_root).map_err(|e| e.to_string())?;
            } else if metadata.is_file() {
                fs::remove_file(cache_root).map_err(|e| e.to_string())?;
            } else {
                return Err("refusing to replace special Forge processor cache root".into());
            }
        }
        fs::rename(&stage, cache_root).map_err(|e| e.to_string())?;
        Ok((bytes, files))
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&stage);
    }
    result
}

/// Desktop-facing version gate. The Desktop crate intentionally consumes
/// tl-pack rather than depending directly on tl-loader.
pub fn ensure_supported_forge_release(minecraft: &str, forge: &str) -> Result<(), String> {
    tl_loader::forge_family::reviewed_forge_release(minecraft, forge)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

pub fn required_forge_java_major(minecraft: &str, forge: &str) -> Result<u32, String> {
    tl_loader::forge_family::reviewed_forge_release(minecraft, forge)
        .map(|release| release.java_major())
        .map_err(|e| e.to_string())
}

pub struct PreparedOfficialForge {
    selection: PackForgeSelection,
    profile_json: String,
    derived: Value,
    parent: Value,
    execution: VerifiedProcessorExecution,
    java: VerifiedForgeJava,
    maven: Vec<VerifiedProcessorJar>,
    generated: Vec<VerifiedForgeLibrary>,
}
impl PreparedOfficialForge {
    pub fn approved(&self) -> ApprovedForgePublishInputs<'_> {
        ApprovedForgePublishInputs {
            selection: &self.selection,
            profile_json: &self.profile_json,
            derived: &self.derived,
            mojang_parent: &self.parent,
            processor_execution: &self.execution,
            java: &self.java,
            maven: &self.maven,
            installer_or_generated: &self.generated,
        }
    }
}

fn no_symlink(path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err("official Forge file path must be absolute".into());
    }
    for ancestor in path.ancestors() {
        if fs::symlink_metadata(ancestor).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(format!(
                "official Forge input/cache path contains a symlink: {} (resolve the path or choose a real Java executable)",
                ancestor.display()
            ));
        }
    }
    Ok(())
}
/// The caller already checked the Java major by running the selected executable.
/// Windows installers can expose java.exe through a legitimate PATH alias
/// (Oracle `javapath` uses symlinks). Use its stable real executable for the
/// guarded Forge runner and local SHA1 binding; never drop path-safety checks
/// for cached Mojang/Forge libraries or staging destinations.
fn resolve_selected_java(java_path: &Path) -> Result<std::path::PathBuf, String> {
    if !java_path.is_absolute() {
        return Err("Selected Forge Java executable must have an absolute path".into());
    }
    let resolved = fs::canonicalize(java_path)
        .map_err(|e| format!("Could not resolve selected Java executable: {e}"))?;
    no_symlink(&resolved)?;
    let meta = fs::symlink_metadata(&resolved).map_err(|e| e.to_string())?;
    if !meta.file_type().is_file() {
        return Err("Selected Java resolves to a non-file".into());
    }
    Ok(resolved)
}

fn verify(path: &Path, expected: &str, size: Option<u64>, limit: u64) -> Result<(), String> {
    no_symlink(path)?;
    if expected.len() != 40 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("missing trusted upstream SHA-1".into());
    }
    let metadata = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !metadata.file_type().is_file()
        || metadata.len() == 0
        || metadata.len() > limit
        || size.is_some_and(|s| s != metadata.len())
    {
        return Err(format!(
            "official Forge file size/type mismatch: {}",
            path.display()
        ));
    }
    let mut input = File::open(path).map_err(|e| e.to_string())?;
    let mut digest = Sha1::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = input.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    if format!("{:x}", digest.finalize()) != expected.to_ascii_lowercase() {
        return Err(format!("official Forge SHA-1 mismatch: {}", path.display()));
    }
    Ok(())
}
fn observed_sha1(path: &Path) -> Result<String, String> {
    no_symlink(path)?;
    let mut input = File::open(path).map_err(|e| e.to_string())?;
    let mut digest = Sha1::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = input.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    Ok(format!("{:x}", digest.finalize()))
}
fn network_client() -> Result<Client, String> {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(6))
        .pool_max_idle_per_host(16)
        .build()
        .map_err(|e| e.to_string())
}

fn network_client_ipv4() -> Result<Client, String> {
    Client::builder()
        .local_address(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED))
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(6))
        .pool_max_idle_per_host(16)
        .build()
        .map_err(|error| format!("IPv4 Forge Maven client initialization: {error}"))
}

fn should_retry_maven_via_ipv4(
    host: Option<&str>,
    status: Option<reqwest::StatusCode>,
    timed_out: bool,
) -> bool {
    host == Some("maven.minecraftforge.net")
        && (timed_out || status == Some(reqwest::StatusCode::NOT_FOUND))
}

fn remember_ipv4_success(
    host: Option<&str>,
    status: reqwest::StatusCode,
    prefer_ipv4: &AtomicBool,
) {
    if host == Some("maven.minecraftforge.net") && status.is_success() {
        prefer_ipv4.store(true, Ordering::Relaxed);
    }
}

/// Retry a Forge Maven 404/timeout using an IPv4-bound client. This is deliberately
/// restricted to the Forge Maven origin; other allowlisted repositories keep normal DNS.
fn send_forge_maven_request(
    client: &Client,
    ipv4_client: &Client,
    prefer_ipv4: &AtomicBool,
    url: &str,
) -> Result<reqwest::blocking::Response, String> {
    let parsed = reqwest::Url::parse(url).map_err(|error| error.to_string())?;
    let host = parsed.host_str();
    if host == Some("maven.minecraftforge.net") && prefer_ipv4.load(Ordering::Relaxed) {
        return ipv4_client.get(url).send().map_err(|e| e.to_string());
    }
    match client.get(url).send() {
        Ok(response) if should_retry_maven_via_ipv4(host, Some(response.status()), false) => {
            let status = response.status();
            drop(response);
            eprintln!(
                "[forge-maven] host={} status={} action=retry_ipv4 reason=not_found",
                host.unwrap_or("unknown"),
                status.as_u16()
            );
            let fallback = ipv4_client.get(url).send().map_err(|error| {
                format!(
                    "Forge Maven IPv4 fallback failed after status={} host={} url={}: {error}",
                    status.as_u16(),
                    host.unwrap_or("unknown"),
                    url
                )
            })?;
            remember_ipv4_success(host, fallback.status(), prefer_ipv4);
            Ok(fallback)
        }
        Ok(response) => Ok(response),
        Err(error) if should_retry_maven_via_ipv4(host, None, error.is_timeout()) => {
            eprintln!(
                "[forge-maven] host={} action=retry_ipv4 reason=timeout error={}",
                host.unwrap_or("unknown"),
                error
            );
            let fallback = ipv4_client.get(url).send().map_err(|ipv4_error| {
                format!(
                    "Forge Maven IPv4 fallback failed after timeout host={} url={} original_error={error}; ipv4_error={ipv4_error}",
                    host.unwrap_or("unknown"),
                    url
                )
            })?;
            remember_ipv4_success(host, fallback.status(), prefer_ipv4);
            Ok(fallback)
        }
        Err(error) => Err(error.to_string()),
    }
}

fn create_unique_forge_part(parent: &Path, target: &Path) -> Result<(PathBuf, File), String> {
    let stem = target
        .file_name()
        .ok_or("verified download target has no filename")?
        .to_string_lossy();
    for _ in 0..256 {
        let seq = FORGE_PART_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{stem}.{}-{seq}.part", std::process::id()));
        match OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.to_string()),
        }
    }
    Err("could not allocate unique Forge .part file".into())
}

// Clearing the read-only attribute is intentional for replacing verified cache files.
#[allow(clippy::permissions_set_readonly_false)]
fn replace_forge_cache_file(part: &Path, target: &Path) -> Result<(), String> {
    if let Ok(metadata) = fs::symlink_metadata(target) {
        if metadata.permissions().readonly() {
            let mut permissions = metadata.permissions();
            permissions.set_readonly(false);
            fs::set_permissions(target, permissions).map_err(|e| e.to_string())?;
        }
    }
    for attempt in 0..5 {
        match fs::rename(part, target) {
            Ok(()) => return Ok(()),
            Err(error) => {
                let transient = error.kind() == std::io::ErrorKind::PermissionDenied
                    || matches!(error.raw_os_error(), Some(5 | 32));
                if !transient || attempt == 4 {
                    return Err(error.to_string());
                }
                thread::sleep(Duration::from_millis(25 * (1 << attempt)));
            }
        }
    }
    unreachable!()
}

/// Describe an official Maven response without dumping bodies or credentials.
fn forge_maven_response_diagnostic(
    url: &str,
    status: reqwest::StatusCode,
    content_length: Option<u64>,
    limit: u64,
) -> String {
    let host = reqwest::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into());
    let length = content_length
        .map(|value| value.to_string())
        .unwrap_or_else(|| "unknown".into());
    format!(
        "Forge Maven response rejected: status={} content_length={} limit={} host={} url={}",
        status.as_u16(),
        length,
        limit,
        host,
        url
    )
}

/// Downloads only an exact canonical URL whose digest came from pinned Forge/Mojang metadata.
/// Redirects remain disabled and existing invalid cache artifacts are never overwritten.
#[allow(clippy::too_many_arguments)]
fn fetch_verified<F>(
    client: &Client,
    ipv4_client: &Client,
    prefer_ipv4: &AtomicBool,
    target: &Path,
    url: &str,
    sha1: &str,
    size: Option<u64>,
    limit: u64,
    cancelled: &AtomicBool,
    record_cache: F,
) -> Result<(), String>
where
    F: FnOnce(bool),
{
    if cancelled.load(Ordering::SeqCst) {
        return Err("official Forge install cancelled".into());
    }
    no_symlink(target)?;
    if fs::symlink_metadata(target).is_ok() {
        record_cache(true);
        return verify(target, sha1, size, limit);
    }
    let parsed =
        reqwest::Url::parse(url).map_err(|error| format!("invalid Forge Maven URL: {error}"))?;
    if parsed.scheme() != "https"
        || parsed.port().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || !matches!(
            parsed.host_str(),
            Some("maven.minecraftforge.net" | "repo.maven.apache.org" | "libraries.minecraft.net")
        )
    {
        return Err("noncanonical Forge Maven URL rejected".into());
    }
    record_cache(false);

    // Each attempt covers connect, response body, checksum, and publish. A truncated body
    // is a retryable transport failure; once IPv4 succeeds, the session preference is sticky.
    let parent = target.parent().ok_or("invalid verified cache parent")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    no_symlink(parent)?;
    for attempt in 0..3 {
        if cancelled.load(Ordering::SeqCst) {
            return Err("official Forge install cancelled".into());
        }
        let attempt_result = (|| -> Result<(), String> {
            let mut reply = send_forge_maven_request(client, ipv4_client, prefer_ipv4, url)?;
            let status = reply.status();
            let content_length = reply.content_length();
            if status != reqwest::StatusCode::OK {
                let diagnostic =
                    forge_maven_response_diagnostic(url, status, content_length, limit);
                if status == reqwest::StatusCode::NOT_FOUND {
                    let note = if parsed.host_str() == Some("maven.minecraftforge.net") {
                        "; ipv4_fallback=attempted"
                    } else {
                        ""
                    };
                    return Err(format!(
                        "{diagnostic}{note}; hint=verify the pinned artifact coordinate and official CDN publication"
                    ));
                }
                if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                    return Err(format!("{diagnostic}; retryable=true"));
                }
                return Err(diagnostic);
            }
            if content_length.is_some_and(|length| length == 0 || length > limit) {
                return Err(format!(
                    "{}; invalid_content_length=true",
                    forge_maven_response_diagnostic(url, status, content_length, limit)
                ));
            }
            let (temp, mut output) = create_unique_forge_part(parent, target)?;
            let transfer = (|| -> Result<(), String> {
                let mut written = 0u64;
                let mut buf = [0u8; 64 * 1024];
                loop {
                    if cancelled.load(Ordering::SeqCst) {
                        return Err("official Forge download cancelled".into());
                    }
                    let count = reply
                        .read(&mut buf)
                        .map_err(|e| format!("Forge Maven body read failed: {e}"))?;
                    if count == 0 {
                        break;
                    }
                    written = written.checked_add(count as u64).ok_or("size overflow")?;
                    if written > limit {
                        return Err("Forge Maven transfer exceeded file limit".into());
                    }
                    output.write_all(&buf[..count]).map_err(|e| e.to_string())?;
                }
                output.flush().map_err(|e| e.to_string())?;
                drop(output);
                verify(&temp, sha1, size, limit)?;
                replace_forge_cache_file(&temp, target)?;
                Ok(())
            })();
            if transfer.is_err() {
                let _ = fs::remove_file(&temp);
            }
            transfer
        })();
        match attempt_result {
            Ok(()) => return Ok(()),
            Err(error) if cancelled.load(Ordering::SeqCst) => return Err(error),
            Err(error) if error.contains("404") || error.contains("NOT_FOUND") => {
                return Err(error)
            }
            Err(error) if error.contains("IPv4 fallback failed") => return Err(error),
            Err(error) if attempt < 2 => {
                let delay = Duration::from_millis(250 * (1 << attempt));
                eprintln!(
                    "[forge-maven] host={} url={} error={} action=retry attempt={} max_attempts=3 delay_ms={}",
                    parsed.host_str().unwrap_or("unknown"),
                    url,
                    error,
                    attempt + 1,
                    delay.as_millis()
                );
                thread::sleep(delay);
            }
            Err(error) => {
                return Err(format!(
                    "Forge Maven download failed after 3 attempts: {error}"
                ))
            }
        }
    }
    Err("Forge Maven download retries exhausted".into())
}

fn extract_verified_entry(
    installer: &Path,
    name: &str,
    target: &Path,
    sha1: Option<&str>,
    size: Option<u64>,
    limit: u64,
) -> Result<String, String> {
    no_symlink(target)?;
    if fs::symlink_metadata(target).is_ok() {
        return Err("Forge installer extraction destination occupied".into());
    }
    let zipfile = File::open(installer).map_err(|e| e.to_string())?;
    let mut archive = ZipArchive::new(zipfile).map_err(|e| e.to_string())?;
    let mut entry = archive
        .by_name(name)
        .map_err(|_| format!("official installer entry missing: {name}"))?;
    if entry.is_dir()
        || entry.size() == 0
        || entry.size() > limit
        || size.is_some_and(|n| n != entry.size())
    {
        return Err("Forge embedded entry has invalid size/type".into());
    }
    let parent = target.parent().ok_or("no embedded target parent")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    no_symlink(parent)?;
    let mut out = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(target)
        .map_err(|e| e.to_string())?;
    let copy = std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string());
    if !copy.as_ref().is_ok_and(|n| *n == entry.size()) {
        drop(out);
        let _ = fs::remove_file(target);
        return Err("Forge embedded entry copy incomplete".into());
    }
    out.sync_all().map_err(|e| e.to_string())?;
    drop(out);
    let digest = observed_sha1(target)?;
    if let Some(expected) = sha1 {
        if let Err(error) = verify(target, expected, size, limit) {
            let _ = fs::remove_file(target);
            return Err(error);
        }
    }
    Ok(digest)
}
fn installer_json(installer: &Path, name: &str) -> Result<String, String> {
    let archive = File::open(installer).map_err(|e| e.to_string())?;
    let mut zip = ZipArchive::new(archive).map_err(|e| e.to_string())?;
    let mut entry = zip.by_name(name).map_err(|e| e.to_string())?;
    if entry.size() > 2 * 1024 * 1024 {
        return Err("official Forge metadata exceeds bounded size".into());
    }
    let mut data = String::new();
    entry.read_to_string(&mut data).map_err(|e| e.to_string())?;
    Ok(data)
}

/// Download/reuse immutable Mojang/Forge caches; execute the exact four verified
/// processors under a native Windows Job Object; retain an opaque Rust proof.
/// All user-visible READY state is left to the independent publisher.
#[allow(clippy::too_many_arguments)]
pub fn prepare_official_windows_1165(
    archive_sha256: &str,
    selected_minecraft: &str,
    selected_forge: &str,
    operation_id: &str,
    data_dir: &Path,
    java_path: &Path,
    explicitly_approved_host_execution: bool,
    cancelled: &AtomicBool,
) -> Result<PreparedOfficialForge, String> {
    let mut metrics = crate::metrics::ImportMetrics::default();
    prepare_official_windows_1165_with_metrics(
        archive_sha256,
        selected_minecraft,
        selected_forge,
        operation_id,
        data_dir,
        java_path,
        explicitly_approved_host_execution,
        cancelled,
        &mut metrics,
    )
}

/// Instrumented official Forge path. Verified Maven/installer cache outcomes
/// are recorded as download cache hits/misses; processor output caching remains
/// a separate follow-up because it needs a verified loader restore API.
#[allow(clippy::too_many_arguments)]
pub fn prepare_official_windows_1165_with_metrics(
    archive_sha256: &str,
    selected_minecraft: &str,
    selected_forge: &str,
    operation_id: &str,
    data_dir: &Path,
    java_path: &Path,
    explicitly_approved_host_execution: bool,
    cancelled: &AtomicBool,
    metrics: &mut crate::metrics::ImportMetrics,
) -> Result<PreparedOfficialForge, String> {
    let release =
        tl_loader::forge_family::reviewed_forge_release(selected_minecraft, selected_forge)
            .map_err(|e| e.to_string())?;
    if !explicitly_approved_host_execution
        || operation_id.len() < 8
        || operation_id.len() > 64
        || !operation_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        || archive_sha256.len() != 64
        || !archive_sha256.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("no approved official Forge adapter or consent for this version".into());
    }
    no_symlink(data_dir)?;
    let java_executable = resolve_selected_java(java_path)?;
    let java_path = java_executable.as_path();
    let version = tl_game::vanilla::resolve_official_version(selected_minecraft)
        .map_err(|e| format!("official Minecraft metadata unavailable: {e}"))?;
    let mojang_cache = data_dir.join("cache").join("mojang");
    fs::create_dir_all(&mojang_cache).map_err(|e| e.to_string())?;
    // Official Mojang download metadata and object hashes are verified here,
    // not guessed from the modpack ZIP or frontend.
    tl_game::vanilla::install_vanilla(&version, &mojang_cache, cancelled)
        .map_err(|e| format!("Mojang client/cache preparation: {e}"))?;
    let minecraft_client = mojang_cache
        .join("versions")
        .join(release.minecraft)
        .join(format!("{}.jar", release.minecraft));
    let client_sha = version["downloads"]["client"]["sha1"]
        .as_str()
        .ok_or("missing official Mojang client SHA-1")?;
    let client_url = version["downloads"]["client"]["url"]
        .as_str()
        .ok_or("missing official Mojang client URL")?;
    verify(&minecraft_client, client_sha, None, MAX_LIB)?;
    let client = network_client()?;
    let ipv4_client = network_client_ipv4()?;
    let prefer_ipv4 = AtomicBool::new(false);
    let forge_cache = data_dir.join("cache").join("forge-official");
    fs::create_dir_all(&forge_cache).map_err(|e| e.to_string())?;
    let installer = forge_cache.join(release.installer_filename());
    fetch_verified(
        &client,
        &ipv4_client,
        &prefer_ipv4,
        &installer,
        &release.installer_url(),
        release.installer_sha1,
        None,
        32 * 1024 * 1024,
        cancelled,
        |hit| metrics.record_cache(crate::metrics::ImportPhase::Download, hit),
    )?;
    let profile_json = installer_json(&installer, "install_profile.json")?;
    let derived_text = installer_json(&installer, "version.json")?;
    let derived: Value = serde_json::from_str(&derived_text).map_err(|e| e.to_string())?;
    release
        .verify_metadata(&profile_json, &derived)
        .map_err(|e| format!("official Forge metadata audit failed: {e}"))?;
    let audit =
        audit_official_forge_metadata(&profile_json, &derived).map_err(|e| e.to_string())?;
    let mut artifact_targets = BTreeSet::new();
    let mut artifact_tasks = Vec::new();
    for req in audit
        .profile_libraries
        .iter()
        .chain(audit.derived_libraries.iter())
    {
        if let SourceRequirement::CanonicalMaven { url } = &req.source {
            if !artifact_targets.insert((req.coordinate.clone(), req.sha1.clone())) {
                continue;
            }
            let rel = crate::safe_path(&req.relative_path).map_err(|e| e.to_string())?;
            let destination = forge_cache.join("libraries").join(rel);
            artifact_tasks.push((
                req.coordinate.clone(),
                destination,
                url.to_owned(),
                req.sha1.clone(),
                req.size_bytes,
            ));
        }
    }
    let next_artifact = std::sync::atomic::AtomicUsize::new(0);
    let stop_artifacts = AtomicBool::new(false);
    let artifact_error = Mutex::new(None::<String>);
    let artifact_results = Mutex::new(Vec::<VerifiedProcessorJar>::new());
    let client = &client;
    let ipv4_client = &ipv4_client;
    let prefer_ipv4 = &prefer_ipv4;
    let artifact_tasks = &artifact_tasks;
    let workers = 8usize.min(artifact_tasks.len());
    {
        let metrics_lock = Mutex::new(&mut *metrics);
        std::thread::scope(|scope| {
            for _ in 0..workers {
                let next_artifact = &next_artifact;
                let stop_artifacts = &stop_artifacts;
                let artifact_error = &artifact_error;
                let artifact_results = &artifact_results;
                let metrics_lock = &metrics_lock;
                scope.spawn(move || loop {
                    if cancelled.load(Ordering::SeqCst) || stop_artifacts.load(Ordering::Relaxed) {
                        break;
                    }
                    let index = next_artifact.fetch_add(1, Ordering::Relaxed);
                    let Some((coordinate, destination, url, sha1, size)) =
                        artifact_tasks.get(index)
                    else {
                        break;
                    };
                    let download_result = fetch_verified(
                        client,
                        ipv4_client,
                        prefer_ipv4,
                        destination,
                        url,
                        sha1,
                        Some(*size),
                        MAX_LIB,
                        cancelled,
                        |hit| {
                            metrics_lock
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .record_cache(crate::metrics::ImportPhase::Download, hit);
                        },
                    );
                    if let Err(error) = download_result {
                        stop_artifacts.store(true, Ordering::SeqCst);
                        let mut slot = artifact_error
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if slot.is_none() {
                            *slot = Some(error);
                        }
                        break;
                    }
                    let mut results = artifact_results
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    results.push(VerifiedProcessorJar {
                        coordinate: coordinate.clone(),
                        path: destination.clone(),
                        sha1: sha1.clone(),
                        source: url.clone(),
                    });
                });
            }
        });
    }
    if let Some(error) = artifact_error
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        return Err(error);
    }
    if cancelled.load(Ordering::SeqCst) {
        return Err("official Forge install cancelled".into());
    }
    let mut artifact_map = BTreeMap::<String, VerifiedProcessorJar>::new();
    for artifact in artifact_results
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        artifact_map.insert(artifact.coordinate.clone(), artifact);
    }
    let java_sha = observed_sha1(java_path)?;
    let exec_parent = data_dir.join("cache").join("forge-execution");
    fs::create_dir_all(&exec_parent).map_err(|e| e.to_string())?;
    let exec_stage = exec_parent.join(operation_id);
    if fs::symlink_metadata(&exec_stage).is_ok() {
        return Err("Forge processor stage already exists; use a fresh operation".into());
    }
    let extract_dir = data_dir
        .join("cache")
        .join("forge-inputs")
        .join(operation_id);
    let extract_parent = extract_dir.parent().ok_or("invalid Forge input root")?;
    fs::create_dir_all(extract_parent).map_err(|e| e.to_string())?;
    no_symlink(extract_parent)?;
    fs::create_dir(&extract_dir).map_err(|e| e.to_string())?;
    let patch_file = extract_dir.join("client.lzma");
    let binpatch_sha = extract_verified_entry(
        &installer,
        "data/client.lzma",
        &patch_file,
        None,
        None,
        32 * 1024 * 1024,
    )?;
    let patch_report = extract_dir.join("binpatch.json");
    let report = json!({
        "status": "VERIFIED_INSTALLER_ENTRY_NOT_EXECUTED",
        "entry": "data/client.lzma",
        "installer": installer.to_string_lossy().to_string(),
        "extracted": patch_file.to_string_lossy().to_string(),
        "installer_sha1": release.installer_sha1,
        "extracted_sha1": binpatch_sha,
        "bytes": fs::metadata(&patch_file).map_err(|e| e.to_string())?.len(),
    });
    fs::write(&patch_report, report.to_string()).map_err(|e| e.to_string())?;
    let mut data = BTreeMap::new();
    data.insert(
        "BINPATCH".into(),
        BoundValue::VerifiedInstallerEntry(InstallerEntryEvidence {
            installer: installer.clone(),
            installer_sha1: release.installer_sha1.into(),
            entry: "data/client.lzma".into(),
            extracted: patch_file,
            extracted_sha1: binpatch_sha,
            report: patch_report,
        }),
    );
    data.insert(
        "MINECRAFT_JAR".into(),
        BoundValue::VerifiedExternal(VerifiedProcessorJar {
            coordinate: format!("net.minecraft:client:{}", release.minecraft),
            path: minecraft_client,
            sha1: client_sha.to_owned(),
            source: client_url.to_owned(),
        }),
    );
    for (key, rel) in [
        ("MAPPINGS", "generated/mappings.txt"),
        ("MC_SLIM", "generated/client-slim.jar"),
        ("MC_EXTRA", "generated/client-extra.jar"),
        ("MC_SRG", "generated/client-srg.jar"),
        ("PATCHED", "generated/forge-client.jar"),
    ] {
        data.insert(key.into(), BoundValue::Staged(rel.into()));
    }
    if release.minecraft == "1.20.1" {
        for (key, relative) in [
            ("MOJMAPS", "generated/mojmaps.txt"),
            ("MERGED_MAPPINGS", "generated/merged-mappings.txt"),
        ] {
            data.insert(key.into(), BoundValue::Staged(relative.into()));
        }
        data.insert("SIDE".into(), BoundValue::Literal("client".into()));
        let mappings_sha = version["downloads"]["client_mappings"]["sha1"]
            .as_str()
            .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or("missing verified Mojang client mappings SHA-1")?;
        data.insert(
            "MOJMAPS_SHA".into(),
            BoundValue::Literal(mappings_sha.into()),
        );
    }
    let bindings = ForgeBindings {
        minecraft: release.minecraft.into(),
        forge_version: release.forge.into(),
        java: java_path.to_owned(),
        stage_root: exec_stage.clone(),
        timeout_seconds: 180,
        artifacts: artifact_map.clone(),
        data,
    };
    let selection = PackForgeSelection {
        minecraft_version: selected_minecraft.into(),
        forge_version: selected_forge.into(),
        pack_archive_sha256: archive_sha256.to_owned(),
    };
    let processor_started = std::time::Instant::now();
    let (executed, cache_disposition) = if release.minecraft == "1.20.1"
        && cfg!(target_arch = "x86_64")
    {
        let cache_key = ForgeProcessorCacheKey {
            mc_version: release.minecraft.into(),
            forge_version: release.forge.into(),
            installer_sha1: release.installer_sha1.into(),
            processor_graph_digest: FORGE_1201_47410_CLIENT_PROCESSOR_GRAPH_SHA1.into(),
            java_major: release.java_major(),
            platform: "windows-x86_64".into(),
        };
        let key_bytes = serde_json::to_vec(&cache_key).map_err(|e| e.to_string())?;
        let key_digest = hex::encode(Sha256::digest(&key_bytes));
        let cache_root = data_dir
            .join("cache")
            .join("forge-processor")
            .join(key_digest);
        let (execution, disposition) = VerifiedProcessorExecution::run_official_windows_with_cache(
            &selection,
            &installer,
            &profile_json,
            &derived,
            &bindings,
            &java_sha,
            explicitly_approved_host_execution,
            cancelled,
            &cache_root,
            &cache_key,
        )
        .map_err(|e| format!("official Forge processor execution refused/failed: {e}"))?;
        if execution.provenance() == ProcessorExecutionProvenance::FreshProcessorExecution
            && release.forge == "47.4.10"
        {
            // Cache population is opportunistic; a cache write failure must not
            // invalidate the freshly verified execution or abort import.
            let _ =
                populate_processor_cache(execution.request(), &cache_root, operation_id, cancelled);
        }
        (execution, Some(disposition))
    } else {
        (
            VerifiedProcessorExecution::run_official_windows_1165(
                &selection,
                &installer,
                &profile_json,
                &derived,
                &bindings,
                &java_sha,
                explicitly_approved_host_execution,
                cancelled,
            )
            .map_err(|e| format!("official Forge processor execution refused/failed: {e}"))?,
            None,
        )
    };
    if let Some(disposition) = cache_disposition {
        metrics.record_processor_cache(
            disposition == ProcessorCacheDisposition::Hit,
            disposition == ProcessorCacheDisposition::Invalidated,
            if executed.provenance() == ProcessorExecutionProvenance::VerifiedCacheRestore {
                crate::metrics::ProcessorProvenance::VerifiedCacheRestore
            } else {
                crate::metrics::ProcessorProvenance::FreshProcessorExecution
            },
        );
    }
    let processor_elapsed = processor_started.elapsed();
    // Source-empty artifacts can only be extracted from this already checksum-
    // pinned installer (or produced with matching official output hash).
    let mut generated = Vec::new();
    for req in audit
        .profile_libraries
        .iter()
        .chain(audit.derived_libraries.iter())
    {
        if matches!(&req.source, SourceRequirement::VerifiedInstallerOrGenerated) {
            let dest = exec_stage
                .join("libraries")
                .join(crate::safe_path(&req.relative_path).map_err(|e| e.to_string())?);
            if fs::symlink_metadata(&dest).is_err() {
                extract_verified_entry(
                    &installer,
                    &format!("maven/{}", req.relative_path),
                    &dest,
                    Some(&req.sha1),
                    Some(req.size_bytes),
                    MAX_LIB,
                )?;
            }
            verify(&dest, &req.sha1, Some(req.size_bytes), MAX_LIB)?;
            generated.push(VerifiedForgeLibrary {
                coordinate: req.coordinate.clone(),
                relative_path: req.relative_path.clone(),
                path: dest,
                official_sha1: req.sha1.clone(),
                size_bytes: req.size_bytes,
                origin: ForgeLibraryOrigin::VerifiedInstallerOrProcessor,
            });
        }
    }
    let mut maven = artifact_map.into_values().collect::<Vec<_>>();
    maven.sort_by(|a, b| a.coordinate.cmp(&b.coordinate));
    let generated_bytes = generated.iter().map(|item| item.size_bytes).sum::<u64>();
    metrics.record_phase(
        crate::metrics::ImportPhase::ForgeProcessor,
        processor_elapsed,
        generated_bytes,
        generated.len() as u64,
    );
    Ok(PreparedOfficialForge {
        selection,
        profile_json,
        derived,
        parent: version,
        execution: executed,
        java: VerifiedForgeJava {
            executable: java_path.to_owned(),
            sha1: java_sha,
            major: release.java_major(),
        },
        maven,
        generated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forge_maven_ipv4_fallback_is_limited_to_forge_host_404_and_timeout() {
        assert!(should_retry_maven_via_ipv4(
            Some("maven.minecraftforge.net"),
            Some(reqwest::StatusCode::NOT_FOUND),
            false
        ));
        assert!(should_retry_maven_via_ipv4(
            Some("maven.minecraftforge.net"),
            None,
            true
        ));
        assert!(!should_retry_maven_via_ipv4(
            Some("maven.minecraftforge.net"),
            Some(reqwest::StatusCode::BAD_GATEWAY),
            false
        ));
        assert!(!should_retry_maven_via_ipv4(
            Some("libraries.minecraft.net"),
            Some(reqwest::StatusCode::NOT_FOUND),
            false
        ));
        assert!(!should_retry_maven_via_ipv4(
            Some("repo.maven.apache.org"),
            None,
            true
        ));
    }

    #[test]
    fn forge_maven_response_diagnostic_includes_status_length_host_and_url() {
        let url =
            "https://maven.minecraftforge.net/net/minecraftforge/forge/1.20.1-47.4.10/forge.jar";
        let error = forge_maven_response_diagnostic(
            url,
            reqwest::StatusCode::NOT_FOUND,
            Some(347),
            MAX_LIB,
        );
        assert!(error.contains("status=404"), "{error}");
        assert!(error.contains("content_length=347"), "{error}");
        assert!(error.contains("host=maven.minecraftforge.net"), "{error}");
        assert!(error.contains(url), "{error}");
    }

    #[test]
    fn forge_maven_response_diagnostic_marks_unknown_content_length() {
        let url = "https://libraries.minecraft.net/example.jar";
        let error =
            forge_maven_response_diagnostic(url, reqwest::StatusCode::BAD_GATEWAY, None, MAX_LIB);
        assert!(error.contains("status=502"), "{error}");
        assert!(error.contains("content_length=unknown"), "{error}");
        assert!(error.contains("host=libraries.minecraft.net"), "{error}");
    }

    #[test]
    fn pinned_verified_release_metadata_is_complete() {
        let profile: Value = serde_json::from_str(include_str!(
            "../../tl-loader/tests/fixtures/forge_36229_official_profile.json"
        ))
        .unwrap();
        let derived: Value = serde_json::from_str(include_str!(
            "../../tl-loader/tests/fixtures/forge_36229_official_version.json"
        ))
        .unwrap();
        for key in ["_comment_", "icon", "logo", "mirrorList", "welcome"] {
            assert!(
                profile.get(key).is_some(),
                "missing official profile field {key}"
            );
        }
        for key in ["_comment_", "logging", "releaseTime", "time", "type"] {
            assert!(
                derived.get(key).is_some(),
                "missing official version field {key}"
            );
        }
    }

    #[test]
    fn supported_forge_1201_patch_regressions_remain_pinned() {
        for forge in ["47.4.0", "47.4.10"] {
            ensure_supported_forge_release("1.20.1", forge).unwrap_or_else(|error| {
                panic!("Forge 1.20.1/{forge} unexpectedly rejected: {error}")
            });
            assert_eq!(
                required_forge_java_major("1.20.1", forge).unwrap(),
                17,
                "Java compatibility changed for Forge {forge}"
            );
        }
    }

    #[test]
    fn direct_java_executable_remains_usable() {
        let temp = tempfile::tempdir().unwrap();
        let java = temp.path().join("java.exe");
        fs::write(&java, b"fixture").unwrap();
        assert_eq!(
            resolve_selected_java(&java).unwrap(),
            fs::canonicalize(&java).unwrap()
        );
    }

    #[cfg(windows)]
    #[test]
    fn forge_accepts_verified_java_path_alias_but_not_cache_links() {
        use std::os::windows::fs::{symlink_dir, symlink_file};
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("java.exe");
        fs::write(&real, b"fixture").unwrap();
        let alias = temp.path().join("java-alias.exe");
        if symlink_file(&real, &alias).is_err() {
            // Symlink creation may require Developer Mode or special privileges.
            return;
        }
        assert!(no_symlink(&alias).is_err());
        assert_eq!(
            resolve_selected_java(&alias).unwrap(),
            fs::canonicalize(&real).unwrap()
        );
        let safe_cache = temp.path().join("private");
        fs::create_dir(&safe_cache).unwrap();
        let linked_cache = temp.path().join("redirected-cache");
        if symlink_dir(&safe_cache, &linked_cache).is_ok() {
            let err = no_symlink(&linked_cache.join("forge.jar")).unwrap_err();
            assert!(err.contains("redirected-cache"), "{err}");
        }
    }
    #[test]
    fn processor_cache_population_is_verified_and_atomic() {
        use sha1::{Digest, Sha1};
        use tl_loader::runtime::{
            ApprovedProcessor, ExpectedOutput, ProcessorRunRequest, VerifiedProcessorJar,
        };
        let temp = tempfile::tempdir().unwrap();
        let stage = temp.path().join("fresh-stage");
        fs::create_dir(&stage).unwrap();
        fs::create_dir(stage.join("generated")).unwrap();
        let payload = b"verified forge output fixture";
        let source = stage.join("generated/forge-client.jar");
        fs::write(&source, payload).unwrap();
        let expected = format!("{:x}", Sha1::digest(payload));
        let request = ProcessorRunRequest {
            minecraft_version: "1.20.1".into(),
            java: temp.path().join("java.exe"),
            stage_root: stage,
            processors: vec![ApprovedProcessor {
                executable: VerifiedProcessorJar {
                    coordinate: "fixture:processor:1".into(),
                    path: temp.path().join("processor.jar"),
                    sha1: "0".repeat(40),
                    source: "https://maven.minecraftforge.net/".into(),
                },
                classpath: vec![],
                main_class: "fixture.Main".into(),
                arguments: vec![],
                outputs: vec![ExpectedOutput {
                    relative_path: "generated/forge-client.jar".into(),
                    sha1: expected,
                }],
                intermediate_outputs: vec![],
            }],
            timeout_seconds: 60,
        };
        let cache = temp.path().join("cache").join("key");
        let (bytes, files) =
            populate_processor_cache(&request, &cache, "cache-test-0001", &AtomicBool::new(false))
                .unwrap();
        assert_eq!(bytes, payload.len() as u64);
        assert_eq!(files, 1);
        assert_eq!(
            fs::read(cache.join("generated/forge-client.jar")).unwrap(),
            payload
        );
        fs::write(
            cache.join("generated/forge-client.jar"),
            b"one-byte-corruption",
        )
        .unwrap();
        let (rebuilt_bytes, rebuilt_files) =
            populate_processor_cache(&request, &cache, "cache-test-0003", &AtomicBool::new(false))
                .unwrap();
        assert_eq!((rebuilt_bytes, rebuilt_files), (payload.len() as u64, 1));
        assert_eq!(
            fs::read(cache.join("generated/forge-client.jar")).unwrap(),
            payload
        );
        assert!(!temp
            .path()
            .join("cache/.key-stage-cache-test-0001")
            .exists());
        assert!(!temp
            .path()
            .join("cache/.key-stage-cache-test-0003")
            .exists());
    }

    #[test]
    fn processor_cache_population_rejects_corrupt_source_without_publishing() {
        use tl_loader::runtime::{
            ApprovedProcessor, ExpectedOutput, ProcessorRunRequest, VerifiedProcessorJar,
        };
        let temp = tempfile::tempdir().unwrap();
        let stage = temp.path().join("fresh-stage");
        fs::create_dir(&stage).unwrap();
        fs::create_dir(stage.join("generated")).unwrap();
        fs::write(
            stage.join("generated/forge-client.jar"),
            b"one byte changed",
        )
        .unwrap();
        let request = ProcessorRunRequest {
            minecraft_version: "1.20.1".into(),
            java: temp.path().join("java.exe"),
            stage_root: stage,
            processors: vec![ApprovedProcessor {
                executable: VerifiedProcessorJar {
                    coordinate: "fixture:processor:1".into(),
                    path: temp.path().join("processor.jar"),
                    sha1: "0".repeat(40),
                    source: "https://maven.minecraftforge.net/".into(),
                },
                classpath: vec![],
                main_class: "fixture.Main".into(),
                arguments: vec![],
                outputs: vec![ExpectedOutput {
                    relative_path: "generated/forge-client.jar".into(),
                    sha1: "0".repeat(40),
                }],
                intermediate_outputs: vec![],
            }],
            timeout_seconds: 60,
        };
        let cache = temp.path().join("cache").join("key");
        assert!(populate_processor_cache(
            &request,
            &cache,
            "cache-test-0002",
            &AtomicBool::new(false),
        )
        .is_err());
        assert!(!cache.exists());
    }

    #[test]
    fn forge_download_parts_are_unique_when_stale_parts_exist() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("library.jar");
        let (first, first_file) = create_unique_forge_part(temp.path(), &target).unwrap();
        drop(first_file);
        let (second, second_file) = create_unique_forge_part(temp.path(), &target).unwrap();
        drop(second_file);
        assert_ne!(first, second);
        assert!(first.exists());
        assert!(second.exists());
        fs::remove_file(first).unwrap();
        fs::remove_file(second).unwrap();
    }

    #[test]
    fn replace_forge_cache_file_clears_readonly_target() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("forge-lib.jar");
        let part = temp.path().join(".forge-lib.jar.part");
        fs::write(&target, b"old-readonly-bytes").unwrap();
        let mut perms = fs::metadata(&target).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&target, perms).unwrap();
        fs::write(&part, b"new-verified-bytes").unwrap();

        replace_forge_cache_file(&part, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new-verified-bytes");
        assert!(!part.exists());
    }

    #[test]
    fn successful_forge_ipv4_fallback_is_remembered_for_the_session() {
        let prefer_ipv4 = AtomicBool::new(false);
        remember_ipv4_success(
            Some("maven.minecraftforge.net"),
            reqwest::StatusCode::OK,
            &prefer_ipv4,
        );
        assert!(prefer_ipv4.load(Ordering::Relaxed));

        let unrelated = AtomicBool::new(false);
        remember_ipv4_success(
            Some("repo.maven.apache.org"),
            reqwest::StatusCode::OK,
            &unrelated,
        );
        assert!(!unrelated.load(Ordering::Relaxed));
    }

    #[test]
    fn ipv4_fallback_is_limited_to_forge_maven_timeout_or_not_found() {
        assert!(should_retry_maven_via_ipv4(
            Some("maven.minecraftforge.net"),
            None,
            true
        ));
        assert!(should_retry_maven_via_ipv4(
            Some("maven.minecraftforge.net"),
            Some(reqwest::StatusCode::NOT_FOUND),
            false
        ));
        assert!(!should_retry_maven_via_ipv4(
            Some("repo.maven.apache.org"),
            None,
            true
        ));
        assert!(!should_retry_maven_via_ipv4(
            Some("maven.minecraftforge.net"),
            Some(reqwest::StatusCode::FORBIDDEN),
            false
        ));
    }

    #[test]
    fn processor_cache_lock_wait_observes_cancellation() {
        use std::sync::{atomic::AtomicBool, Arc};
        let temp = tempfile::tempdir().unwrap();
        let lock_path = temp.path().join("processor.lock");
        let held = acquire_processor_cache_lock(&lock_path, &AtomicBool::new(false)).unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let worker_path = lock_path.clone();
        let worker = std::thread::spawn(move || {
            acquire_processor_cache_lock(&worker_path, &worker_cancelled).is_err()
        });
        std::thread::sleep(Duration::from_millis(150));
        cancelled.store(true, Ordering::SeqCst);
        assert!(
            worker.join().unwrap(),
            "second writer must wait and honor cancellation"
        );
        drop(held);
        assert!(!lock_path.exists());
    }

    #[test]
    fn no_host_execution_without_consent_and_release_adapter() {
        let dir = tempfile::tempdir().unwrap();
        let no_consent = prepare_official_windows_1165(
            &"a".repeat(64),
            "1.16.5",
            "36.2.29",
            "pack-test-0001",
            dir.path(),
            &dir.path().join("java.exe"),
            false,
            &AtomicBool::new(false),
        );
        assert!(no_consent.is_err());
        let unsupported = prepare_official_windows_1165(
            &"a".repeat(64),
            "1.20.1",
            "47.3.0",
            "pack-test-0001",
            dir.path(),
            &dir.path().join("java.exe"),
            true,
            &AtomicBool::new(false),
        );
        assert!(unsupported.is_err());
    }
}
