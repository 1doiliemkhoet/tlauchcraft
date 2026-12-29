//! Download only files explicitly resolved by the approved CurseForge API.
//! Creates an isolated staging directory and never publishes a READY instance.
use crate::{
    curseforge::{
        approved_download_url, CurseForgeFile, CurseForgeResolveReport, FileAvailability,
    },
    PackError, PackMetadata,
};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallStatus {
    NeedsAction,
    Failed,
    Cancelled,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstalledMod {
    pub project_id: u64,
    pub file_id: u64,
    pub relative_path: String,
    pub actual_sha256: String,
    pub bytes: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockedMod {
    pub project_id: u64,
    pub file_id: u64,
    pub required: bool,
    pub file_name: Option<String>,
    pub download_url: Option<String>,
    pub project_page_url: Option<String>,
    pub availability: FileAvailability,
    pub reason: String,
    pub can_manual_import: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StageReport {
    pub status: InstallStatus,
    pub installed: Vec<InstalledMod>,
    pub blocked: Vec<String>,
    #[serde(default)]
    pub blocked_mods: Vec<BlockedMod>,
    pub failures: Vec<String>,
    pub staging_path: String,
    /// Always false until a trusted Minecraft+Forge installer and final validator exist.
    pub ready: bool,
}
const MAX_MOD_BYTES: u64 = 1024 * 1024 * 1024;

/// Keep network connections pooled across all CurseForge file downloads.
fn download_http_client() -> Result<&'static reqwest::blocking::Client, String> {
    static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(180))
        .pool_max_idle_per_host(8)
        .build()
        .map_err(|_| "network client initialization failed".to_string())?;
    let _ = CLIENT.set(client);
    CLIENT
        .get()
        .ok_or_else(|| "network client initialization failed".to_string())
}

/// A conservative fixed cap; result ordering is restored to manifest order.
const MAX_PARALLEL_MOD_DOWNLOADS: usize = 4;

/// Validate the transfer using official size and SHA-1 when available.
/// A computed SHA-256 is recorded even when upstream publishes no hash.
fn copy_verify<R: Read>(
    mut reader: R,
    out: &mut File,
    expected_size: u64,
    expected_sha1: Option<&str>,
    cancelled: &AtomicBool,
) -> Result<(String, u64, u128), String> {
    if expected_size == 0 || expected_size > MAX_MOD_BYTES {
        return Err("invalid declared file size".into());
    }
    let mut sha1 = Sha1::new();
    let mut sha256 = Sha256::new();
    let mut total = 0u64;
    let mut hash_time = Duration::ZERO;
    let mut buf = [0u8; 64 * 1024];
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let count = reader.read(&mut buf).map_err(|_| "network read failed")?;
        if count == 0 {
            break;
        }
        total = total
            .checked_add(count as u64)
            .ok_or("download size overflow")?;
        if total > expected_size {
            return Err("download exceeds declared size".into());
        }
        out.write_all(&buf[..count])
            .map_err(|_| "disk write failed")?;
        let hash_started = Instant::now();
        sha1.update(&buf[..count]);
        sha256.update(&buf[..count]);
        hash_time += hash_started.elapsed();
    }
    if total != expected_size {
        return Err("download size mismatch".into());
    }
    if let Some(expected) = expected_sha1 {
        if expected.len() != 40 || !expected.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err("invalid expected SHA-1".into());
        }
        if format!("{:x}", sha1.finalize()) != expected.to_ascii_lowercase() {
            return Err("download SHA-1 mismatch".into());
        }
    }
    out.sync_all().map_err(|_| "disk flush failed")?;
    Ok((
        format!("{:x}", sha256.finalize()),
        total,
        hash_time.as_micros(),
    ))
}

/// Construct a completely anonymous CDN request. The key is deliberately
/// absent from this API so a future caller cannot accidentally leak it.
fn build_cdn_request(
    client: &reqwest::blocking::Client,
    url: &str,
) -> Result<reqwest::blocking::Request, String> {
    if !approved_download_url(url) {
        return Err("unapproved download origin".into());
    }
    client
        .get(url)
        .build()
        .map_err(|_| "invalid CDN request".into())
}

/// Retriable responses are transient; authorization and missing files are not.
fn is_transient_http_status(status: u16) -> bool {
    matches!(status, 429 | 502 | 503 | 504)
}

/// Wait for a bounded retry delay while observing cancellation at 25 ms intervals.
fn cancellable_backoff(delay: Duration, cancelled: &AtomicBool) -> bool {
    let deadline = Instant::now() + delay;
    while Instant::now() < deadline {
        if cancelled.load(Ordering::Relaxed) {
            return false;
        }
        std::thread::sleep(
            Duration::from_millis(25).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
    !cancelled.load(Ordering::Relaxed)
}

/// Retry only safe anonymous GET requests with a bounded attempt count.
/// SHA-1 mismatches, 403/404 and disk errors are never retried.
fn fetch_verified_origin(
    client: &reqwest::blocking::Client,
    url: &str,
    cancelled: &AtomicBool,
) -> Result<reqwest::blocking::Response, String> {
    for attempt in 0..3u64 {
        if cancelled.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let request = build_cdn_request(client, url)?;
        match client.execute(request) {
            Ok(response) if response.status().is_success() => return Ok(response),
            Ok(response) => {
                let status = response.status().as_u16();
                if !is_transient_http_status(status) || attempt == 2 {
                    return Err(format!("mod CDN HTTP {status}"));
                }
            }
            Err(_) if attempt == 2 => return Err("mod download network failure".into()),
            Err(_) => {}
        }
        // Rebuild request per attempt; no body, cookies, credentials or redirects.
        // Wait in short slices so cancellation does not wait for the whole backoff.
        let delay = Duration::from_millis(200 * (attempt + 1));
        if !cancellable_backoff(delay, cancelled) {
            return Err("cancelled".into());
        }
    }
    Err("mod download attempts exhausted".into())
}

/// Download a CurseForge file only through an exact officially approved HTTPS host.
/// Redirects disabled: no SSRF escape or leaking the key to redirect destinations.
fn download_file(
    entry: &CurseForgeFile,
    stage: &Path,
    cancelled: &AtomicBool,
) -> Result<(InstalledMod, u128), String> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    if entry.availability != FileAvailability::Available {
        return Err(format!(
            "file {}:{} unavailable: {}",
            entry.project_id, entry.file_id, entry.reason
        ));
    }
    let url = entry.download_url.as_deref().ok_or("no download URL")?;
    if !approved_download_url(url) {
        return Err("unapproved download origin".into());
    }
    let filename = entry.file_name.as_deref().ok_or("missing file name")?;
    if !crate::curseforge::safe_mod_file_name(filename) {
        return Err("unsafe mod filename".into());
    }
    let expected_size = entry.expected_size.ok_or("missing expected size")?;
    // Upstream must provide an independently known checksum; a freshly computed
    // SHA-256 alone cannot establish that the downloaded bytes are authentic.
    let expected_sha1 = entry
        .sha1
        .as_deref()
        .ok_or("missing trusted SHA-1; manual verification required")?;
    let relative_path = format!("mods/{filename}");
    crate::safe_path(&relative_path).map_err(|_| "unsafe mod relative path")?;
    let destination = stage.join(&relative_path);
    if destination.exists() {
        return Err("mod file collides with overrides or another mod".into());
    }
    let part = stage.join(format!("mods/{filename}.part"));
    if part.exists() {
        return Err("partial download collision".into());
    }
    let client = download_http_client()?;
    // The CDN request contains no CurseForge key or Authorization header.
    let response = fetch_verified_origin(client, url, cancelled)?;
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .map_err(|_| "cannot create isolated partial download")?;
    let result = copy_verify(
        response,
        &mut out,
        expected_size,
        Some(expected_sha1),
        cancelled,
    );
    drop(out);
    match result {
        Ok((actual_sha256, bytes, hash_time_us)) => {
            fs::rename(&part, &destination).map_err(|_| {
                let _ = fs::remove_file(&part);
                "atomic mod rename failed"
            })?;
            Ok((
                InstalledMod {
                    project_id: entry.project_id,
                    file_id: entry.file_id,
                    relative_path,
                    actual_sha256,
                    bytes,
                },
                hash_time_us,
            ))
        }
        Err(err) => {
            let _ = fs::remove_file(&part);
            Err(err)
        }
    }
}

/// Generic bounded worker pool. Results are stored by input index, not
/// completion order, so callers retain deterministic manifest ordering.
fn bounded_parallel_map<T, R, F>(items: &[T], max_workers: usize, operation: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    if items.is_empty() {
        return Vec::new();
    }
    let next = AtomicUsize::new(0);
    let results = Mutex::new((0..items.len()).map(|_| None).collect::<Vec<Option<R>>>());
    let workers = max_workers.max(1).min(items.len());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let operation = &operation;
            let next = &next;
            let results = &results;
            scope.spawn(move || loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= items.len() {
                    break;
                }
                let result = operation(&items[index]);
                if let Ok(mut slots) = results.lock() {
                    slots[index] = Some(result);
                } else {
                    break;
                }
            });
        }
    });
    results
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .into_iter()
        .map(|slot| slot.expect("bounded worker omitted an indexed result"))
        .collect()
}

/// Download a set of distinct manifest destinations with bounded worker count.
fn download_files_bounded(
    files: &[&CurseForgeFile],
    stage: &Path,
    cancelled: &AtomicBool,
) -> Vec<Result<(InstalledMod, u128), String>> {
    bounded_parallel_map(files, MAX_PARALLEL_MOD_DOWNLOADS, |entry| {
        if cancelled.load(Ordering::Relaxed) {
            Err("cancelled".into())
        } else {
            download_file(entry, stage, cancelled)
        }
    })
}

/// Starts a new staging transaction, retains incomplete staging on failure for
/// diagnosis/manual repair, and reports EVERY required missing mod.
/// Caller must never treat a staged directory as a playable, READY instance.
pub fn stage_curseforge_downloads(
    archive: &Path,
    metadata: &PackMetadata,
    resolved: &CurseForgeResolveReport,
    new_staging: &Path,
    cancelled: &AtomicBool,
) -> Result<StageReport, PackError> {
    let mut metrics = crate::metrics::ImportMetrics::default();
    stage_curseforge_downloads_with_metrics(
        archive,
        metadata,
        resolved,
        new_staging,
        cancelled,
        &mut metrics,
    )
}

/// Instrumented staging entry point. Metrics are advisory and do not influence
/// any checksum, cancellation, or READY decision.
pub fn stage_curseforge_downloads_with_metrics(
    archive: &Path,
    metadata: &PackMetadata,
    resolved: &CurseForgeResolveReport,
    new_staging: &Path,
    cancelled: &AtomicBool,
    metrics: &mut crate::metrics::ImportMetrics,
) -> Result<StageReport, PackError> {
    if metadata.source != crate::PackSource::CurseforgeZip {
        return Err(PackError::Unsupported("not a CurseForge export".into()));
    }
    if resolved.files.len() != metadata.files.len() {
        return Err(PackError::Metadata(
            "incomplete dependency resolution".into(),
        ));
    }
    if cancelled.load(Ordering::Relaxed) {
        return Ok(StageReport {
            status: InstallStatus::Cancelled,
            installed: Vec::new(),
            blocked: Vec::new(),
            blocked_mods: Vec::new(),
            failures: Vec::new(),
            staging_path: new_staging.display().to_string(),
            ready: false,
        });
    }
    // Validate the complete resolver plan before touching disk or network.
    for (declared, file) in metadata.files.iter().zip(&resolved.files) {
        if declared.project_id != Some(file.project_id)
            || declared.file_id != Some(file.file_id)
            || declared.required != file.required
        {
            return Err(PackError::Metadata(
                "resolver plan does not match archive".into(),
            ));
        }
    }
    // On Windows two distinct IDs may resolve to the same case-folded mod path.
    // Detect collisions *before* extracting or making any network requests.
    let mut planned_mod_names = HashSet::new();
    for file in &resolved.files {
        if file.availability != FileAvailability::Available {
            continue;
        }
        let name = file
            .file_name
            .as_deref()
            .ok_or_else(|| PackError::Metadata("approved file has no target filename".into()))?;
        if !crate::curseforge::safe_mod_file_name(name)
            || !planned_mod_names.insert(name.to_ascii_lowercase())
        {
            return Err(PackError::Metadata(
                "unsafe or duplicate Windows mod destination".into(),
            ));
        }
        if file
            .sha1
            .as_ref()
            .is_none_or(|sha| sha.len() != 40 || !sha.bytes().all(|c| c.is_ascii_hexdigit()))
            || file
                .expected_size
                .is_none_or(|size| size == 0 || size > MAX_MOD_BYTES)
        {
            return Err(PackError::Metadata(
                "approved file has no valid trusted SHA-1/size".into(),
            ));
        }
    }
    // ZIP integrity and override extraction happen before any remote requests.
    let stage_started = Instant::now();
    crate::stage_overrides(archive, metadata, new_staging)?;
    metrics.record_phase(
        crate::metrics::ImportPhase::Stage,
        stage_started.elapsed(),
        metadata.uncompressed_bytes,
        metadata.archive_entries as u64,
    );
    let mods = new_staging.join("mods");
    fs::create_dir_all(&mods)?;
    let mut installed = Vec::new();
    let mut blocked_mods = Vec::new();
    let mut blocked = resolved
        .dependency_actions
        .iter()
        .map(|action| {
            format!(
                "dependency projectID={} parent={}/{} required={} fileID=UNRESOLVED: {}",
                action.project_id,
                action.parent_project_id,
                action.parent_file_id,
                action.required,
                action.reason
            )
        })
        .collect::<Vec<_>>();
    let mut failures = Vec::new();
    let mut downloadable = Vec::new();
    for (declared, file) in metadata.files.iter().zip(&resolved.files) {
        if declared.project_id != Some(file.project_id)
            || declared.file_id != Some(file.file_id)
            || declared.required != file.required
        {
            failures.push(format!(
                "mismatched resolver entry {}:{}",
                file.project_id, file.file_id
            ));
            break;
        }
        if file.availability != FileAvailability::Available {
            blocked.push(format!(
                "{}:{} {:?} name={} project_page={} reason={}",
                file.project_id,
                file.file_id,
                file.availability,
                file.file_name.as_deref().unwrap_or("unknown"),
                file.project_page_url.as_deref().unwrap_or("unavailable"),
                file.reason
            ));
            blocked_mods.push(BlockedMod {
                project_id: file.project_id,
                file_id: file.file_id,
                required: file.required,
                file_name: file.file_name.clone(),
                download_url: file.download_url.clone(),
                project_page_url: file.project_page_url.clone(),
                availability: file.availability.clone(),
                reason: file.reason.clone(),
                can_manual_import: file.allows_manual_import(),
            });
        } else {
            downloadable.push(file);
        }
    }
    if !failures.is_empty() {
        return Ok(StageReport {
            status: InstallStatus::Failed,
            installed,
            blocked,
            blocked_mods,
            failures,
            staging_path: new_staging.display().to_string(),
            ready: false,
        });
    }

    let download_started = Instant::now();
    let results = download_files_bounded(&downloadable, new_staging, cancelled);
    let download_elapsed = download_started.elapsed();
    let mut hash_time_us = 0u128;
    let mut was_cancelled = cancelled.load(Ordering::Relaxed);
    for (file, result) in downloadable.iter().zip(results) {
        match result {
            Ok((item, hash_us)) => {
                hash_time_us = hash_time_us.saturating_add(hash_us);
                installed.push(item);
            }
            Err(error) if error == "cancelled" => was_cancelled = true,
            Err(error) => failures.push(format!("{}:{} {error}", file.project_id, file.file_id)),
        }
    }
    let downloaded_bytes = installed.iter().map(|item| item.bytes).sum::<u64>();
    metrics.record_phase(
        crate::metrics::ImportPhase::Download,
        download_elapsed,
        downloaded_bytes,
        installed.len() as u64,
    );
    metrics.record_phase(
        crate::metrics::ImportPhase::Hash,
        Duration::from_micros(hash_time_us.min(u64::MAX as u128) as u64),
        downloaded_bytes,
        installed.len() as u64,
    );
    if was_cancelled {
        return Ok(StageReport {
            status: InstallStatus::Cancelled,
            installed,
            blocked,
            blocked_mods,
            failures,
            staging_path: new_staging.display().to_string(),
            ready: false,
        });
    }
    Ok(StageReport {
        status: if failures.is_empty() {
            InstallStatus::NeedsAction
        } else {
            InstallStatus::Failed
        },
        installed,
        blocked,
        blocked_mods,
        failures,
        staging_path: new_staging.display().to_string(),
        ready: false,
    })
}

/// Record one already-verified local import against its exact blocked identity.
/// This function is local-only and never calls the pack resolver.
pub fn record_manual_import(
    report: &mut StageReport,
    imported: InstalledMod,
) -> Result<(), String> {
    if report.ready {
        return Err("cannot mutate a READY stage report".into());
    }
    if report
        .installed
        .iter()
        .any(|item| item.project_id == imported.project_id && item.file_id == imported.file_id)
    {
        return Err("manual import target is already installed".into());
    }
    let Some(index) = report.blocked_mods.iter().position(|item| {
        item.project_id == imported.project_id
            && item.file_id == imported.file_id
            && item.can_manual_import
            && item.availability == FileAvailability::NeedsManualDownload
    }) else {
        return Err("target pair is not an eligible blocked manual import".into());
    };
    let expected_path = format!(
        "mods/{}",
        report.blocked_mods[index]
            .file_name
            .as_deref()
            .ok_or("manual filename missing")?
    );
    if imported.relative_path != expected_path
        || imported.bytes == 0
        || imported.actual_sha256.len() != 64
        || !imported
            .actual_sha256
            .bytes()
            .all(|c| c.is_ascii_hexdigit())
    {
        return Err("manual import receipt does not match blocked target".into());
    }
    report.blocked_mods.remove(index);
    let prefix = format!("{}:{} ", imported.project_id, imported.file_id);
    report.blocked.retain(|line| !line.starts_with(&prefix));
    report.installed.push(imported);
    report.status = if report.failures.is_empty() {
        InstallStatus::NeedsAction
    } else {
        InstallStatus::Failed
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    #[test]
    fn pooled_download_client_is_reused() {
        let first = download_http_client().unwrap();
        let second = download_http_client().unwrap();
        assert!(std::ptr::eq(first, second));
    }

    #[test]
    fn bounded_workers_preserve_input_order_and_respect_limit() {
        use std::sync::atomic::AtomicUsize;
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let items = (0..32usize).collect::<Vec<_>>();
        let results = bounded_parallel_map(&items, 3, |item| {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(3));
            active.fetch_sub(1, Ordering::SeqCst);
            item * 2
        });
        assert_eq!(
            results,
            (0..32usize).map(|item| item * 2).collect::<Vec<_>>()
        );
        assert!(peak.load(Ordering::SeqCst) <= 3);
        assert!(peak.load(Ordering::SeqCst) > 1);
    }

    #[test]
    fn cdn_request_is_anonymous_even_when_api_key_is_configured() {
        // Fake HTTP request: does not send network traffic or need a real secret.
        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let secret = "fake-api-key-DO-NOT-TRANSMIT";
        let _ = secret; // Intentionally no credential argument to the request builder.
        let request = build_cdn_request(
            &client,
            "https://edge.forgecdn.net/files/100/200/example.jar",
        )
        .unwrap();
        assert_eq!(request.method(), reqwest::Method::GET);
        assert!(
            request.headers().is_empty(),
            "CDN request must have zero custom headers"
        );
        for name in [
            "x-api-key",
            "authorization",
            "proxy-authorization",
            "cookie",
        ] {
            assert!(!request.headers().contains_key(name), "leaked {name}");
        }
        assert_eq!(request.url().host_str(), Some("edge.forgecdn.net"));
    }

    #[test]
    fn cdn_request_rejects_redirect_target_and_credentials() {
        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        for url in [
            "https://127.0.0.1/x.jar",
            "https://edge.forgecdn.net.evil.test/x.jar",
            "https://user:pass@edge.forgecdn.net/x.jar",
            "http://edge.forgecdn.net/x.jar",
            "https://edge.forgecdn.net:8443/x.jar",
        ] {
            assert!(build_cdn_request(&client, url).is_err(), "{url}");
        }
    }

    #[test]
    fn retry_backoff_is_interruptible_by_cancellation() {
        let cancelled = std::sync::Arc::new(AtomicBool::new(false));
        let signal = cancelled.clone();
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            signal.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        assert!(!cancellable_backoff(Duration::from_secs(2), &cancelled));
        worker.join().unwrap();
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn transient_get_retry_is_bounded_and_never_retries_access_denied() {
        for status in [429, 502, 503, 504] {
            assert!(is_transient_http_status(status));
        }
        for status in [200, 301, 302, 400, 401, 403, 404, 500] {
            assert!(!is_transient_http_status(status));
        }
    }

    #[test]
    fn cancelled_staging_does_not_touch_disk_or_return_ready() {
        let cancelled = AtomicBool::new(true);
        let temp = tempfile::tempdir().unwrap();
        let archive = temp.path().join("unused.zip");
        let stage = temp.path().join("unused-stage");
        let metadata = PackMetadata {
            name: "fixture".into(),
            source: crate::PackSource::CurseforgeZip,
            game_version: "1.16.5".into(),
            loader: crate::Loader {
                kind: "forge".into(),
                version: Some("36.2.34".into()),
            },
            archive_sha256: String::new(),
            archive_entries: 0,
            uncompressed_bytes: 0,
            files: Vec::new(),
            overrides: Vec::new(),
            warnings: Vec::new(),
        };
        let resolved = CurseForgeResolveReport {
            files: Vec::new(),
            resolved_count: 0,
            needs_action_count: 0,
            dependency_actions: Vec::new(),
            ready: false,
        };
        let outcome =
            stage_curseforge_downloads(&archive, &metadata, &resolved, &stage, &cancelled).unwrap();
        assert_eq!(outcome.status, InstallStatus::Cancelled);
        assert!(!outcome.ready);
        assert!(!stage.exists());
    }

    #[test]
    fn untrusted_hash_is_rejected_before_any_network_request() {
        let item = CurseForgeFile {
            project_id: 100,
            file_id: 200,
            required: true,
            file_name: Some("fixture.jar".into()),
            download_url: Some("https://edge.forgecdn.net/files/100/200/fixture.jar".into()),
            project_page_url: None,
            sha1: None,
            expected_size: Some(12),
            availability: FileAvailability::Available,
            reason: String::new(),
            dependencies: Vec::new(),
        };
        let temp = tempfile::tempdir().unwrap();
        let outcome = download_file(&item, temp.path(), &AtomicBool::new(false));
        assert_eq!(
            outcome.unwrap_err(),
            "missing trusted SHA-1; manual verification required"
        );
    }

    #[test]
    fn verified_fixture_requires_matching_sha1_and_size() {
        let sample = b"sample mod binary fixture";
        let mut out = tempfile::tempfile().unwrap();
        let cancel = AtomicBool::new(false);
        let hash = format!("{:x}", Sha1::digest(sample));
        let (sha256, count, _hash_time_us) = copy_verify(
            Cursor::new(sample),
            &mut out,
            sample.len() as u64,
            Some(&hash),
            &cancel,
        )
        .unwrap();
        assert_eq!(count, sample.len() as u64);
        assert_eq!(sha256.len(), 64);
    }
    #[test]
    fn rejects_corruption_and_truncation() {
        let data = b"local fixture";
        let cancel = AtomicBool::new(false);
        assert!(copy_verify(
            Cursor::new(data),
            &mut tempfile::tempfile().unwrap(),
            data.len() as u64,
            Some(&"0".repeat(40)),
            &cancel
        )
        .is_err());
        assert!(copy_verify(
            Cursor::new(data),
            &mut tempfile::tempfile().unwrap(),
            data.len() as u64 + 1,
            None,
            &cancel
        )
        .is_err());
    }
    #[test]
    fn cancellation_stops_before_copy() {
        let cancel = AtomicBool::new(true);
        assert!(copy_verify(
            Cursor::new(b"data"),
            &mut tempfile::tempfile().unwrap(),
            4,
            None,
            &cancel
        )
        .is_err());
    }
    #[test]
    fn manual_import_updates_only_target_pair_in_large_stage_report() {
        let mut report = StageReport {
            status: InstallStatus::NeedsAction,
            installed: Vec::new(),
            blocked: Vec::new(),
            blocked_mods: Vec::new(),
            failures: Vec::new(),
            staging_path: "fixture.staging".into(),
            ready: false,
        };
        for index in 0..423u64 {
            let item = BlockedMod {
                project_id: 10_000 + index,
                file_id: 20_000 + index,
                required: true,
                file_name: Some(format!("mod-{index}.jar")),
                download_url: None,
                project_page_url: Some(format!(
                    "https://www.curseforge.com/projects/{}",
                    10_000 + index
                )),
                availability: FileAvailability::NeedsManualDownload,
                reason: "restricted CDN".into(),
                can_manual_import: true,
            };
            report.blocked.push(format!(
                "{}:{} NeedsManualDownload",
                item.project_id, item.file_id
            ));
            report.blocked_mods.push(item);
        }
        let target = InstalledMod {
            project_id: 10_123,
            file_id: 20_123,
            relative_path: "mods/mod-123.jar".into(),
            actual_sha256: "a".repeat(64),
            bytes: 123,
        };
        record_manual_import(&mut report, target.clone()).unwrap();
        assert_eq!(report.installed.len(), 1);
        assert_eq!(report.installed[0].project_id, target.project_id);
        assert_eq!(report.blocked_mods.len(), 422);
        assert_eq!(report.blocked.len(), 422);
        assert!(!report
            .blocked
            .iter()
            .any(|line| line.starts_with("10123:20123 ")));
        assert!(report
            .blocked
            .iter()
            .any(|line| line.starts_with("10122:20122 ")));
        assert!(report
            .blocked
            .iter()
            .any(|line| line.starts_with("10124:20124 ")));
    }

    #[test]
    fn metadata_denied_403_cannot_be_cleared_by_manual_receipt() {
        let mut report = StageReport {
            status: InstallStatus::NeedsAction,
            installed: Vec::new(),
            blocked: vec!["100:200 MetadataDenied403".into()],
            blocked_mods: vec![BlockedMod {
                project_id: 100,
                file_id: 200,
                required: true,
                file_name: None,
                download_url: None,
                project_page_url: None,
                availability: FileAvailability::MetadataDenied403,
                reason: "metadata denied".into(),
                can_manual_import: false,
            }],
            failures: Vec::new(),
            staging_path: "fixture.staging".into(),
            ready: false,
        };
        let imported = InstalledMod {
            project_id: 100,
            file_id: 200,
            relative_path: "mods/blind.jar".into(),
            actual_sha256: "b".repeat(64),
            bytes: 10,
        };
        assert!(record_manual_import(&mut report, imported).is_err());
        assert!(report.installed.is_empty());
        assert_eq!(report.blocked_mods.len(), 1);
        assert_eq!(report.blocked.len(), 1);
    }
}
