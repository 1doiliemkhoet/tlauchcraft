//! Standalone game core. Chat 1 owns workspace wiring and shared public types.
//! No authentication or proprietary game files are provided by this crate.
pub mod foundation;
pub mod metadata;
pub mod vanilla;
pub mod vanilla_evidence;
use reqwest::blocking::Client;
use serde_json::Value;
use sha1::{Digest, Sha1};
use std::{
    collections::HashMap,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};

#[derive(Debug, thiserror::Error)]
pub enum GameError {
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("unsupported version: {0}")]
    UnsupportedVersion(String),
    #[error("integrity mismatch: {0}")]
    IntegrityMismatch(String),
    #[error("network failure: {0}")]
    NetworkFailure(String),
    #[error("cancelled")]
    Cancelled,
    #[error("java compatibility conflict: expected {expected}, found {actual}")]
    CompatibilityConflict { expected: u32, actual: u32 },
    #[error("launch failed: {0}")]
    LaunchFailed(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Environment {
    pub os: String,
    pub arch: String,
    pub os_version: String,
    pub features: HashMap<String, bool>,
}
impl Environment {
    pub fn current() -> Self {
        Self {
            os: match std::env::consts::OS {
                "windows" => "windows",
                "macos" => "osx",
                _ => "linux",
            }
            .into(),
            arch: match std::env::consts::ARCH {
                "x86_64" => "x86_64",
                "x86" => "x86",
                "aarch64" => "arm64",
                v => v,
            }
            .into(),
            os_version: String::new(),
            features: HashMap::new(),
        }
    }
}

/// Mojang rules are ordered: last matching action wins; a nonmatching rule does not reset it.
pub fn permitted(rules: Option<&Value>, env: &Environment) -> bool {
    let Some(items) = rules.and_then(Value::as_array) else {
        return true;
    };
    let mut result = false;
    for rule in items {
        let os_matches = rule.get("os").is_none_or(|os| {
            os.get("name")
                .and_then(Value::as_str)
                .is_none_or(|v| v == env.os)
                && os
                    .get("arch")
                    .and_then(Value::as_str)
                    .is_none_or(|v| v == env.arch || (v == "x86" && env.arch == "x86"))
                && os.get("version").and_then(Value::as_str).is_none_or(|v| {
                    // Fail closed on regex constraints until a tested regex engine is integrated.
                    !v.is_empty() && v == env.os_version
                })
        });
        let features_match = rule
            .get("features")
            .and_then(Value::as_object)
            .is_none_or(|f| {
                f.iter().all(|(k, v)| {
                    env.features.get(k).copied().unwrap_or(false) == v.as_bool().unwrap_or(false)
                })
            });
        if os_matches && features_match {
            result = rule.get("action").and_then(Value::as_str) == Some("allow");
        }
    }
    result
}

/// Maven libraries with the same group, artifact and classifier must not
/// coexist on one Java classpath just because their versions differ. The
/// classifier is preserved: native-only JARs are distinct from the base JAR.
fn maven_conflict_key(name: &str) -> Option<(&str, &str, Option<&str>)> {
    let mut parts = name.split(':');
    let group = parts.next()?;
    let artifact = parts.next()?;
    let version = parts.next()?;
    let classifier = parts.next();
    if group.is_empty()
        || artifact.is_empty()
        || version.is_empty()
        || classifier.is_some_and(str::is_empty)
        || parts.next().is_some()
    {
        return None;
    }
    Some((group, artifact, classifier))
}

/// Construct a launch-only metadata view for already published historical
/// instances whose serialized library list contains shadowed versions.
/// The immutable published receipt and on-disk library hashes are untouched.
/// An inherited child library appears later than its parent; keep the last
/// artifact with the same Maven group, name and classifier.
pub fn effective_launch_libraries(version: &Value) -> Result<Value, GameError> {
    let libraries = version["libraries"]
        .as_array()
        .ok_or_else(|| GameError::InvalidInput("launch libraries must be an array".into()))?;
    let mut last = HashMap::new();
    for (index, lib) in libraries.iter().enumerate() {
        if let Some(key) = lib["name"].as_str().and_then(maven_conflict_key) {
            last.insert(key, index);
        }
    }
    let mut effective = version.clone();
    effective["libraries"] = Value::Array(
        libraries
            .iter()
            .enumerate()
            .filter(|(index, lib)| {
                lib["name"]
                    .as_str()
                    .and_then(maven_conflict_key)
                    .is_none_or(|key| last.get(&key) == Some(index))
            })
            .map(|(_, lib)| lib.clone())
            .collect(),
    );
    Ok(effective)
}

/// Parent and child metadata merge: parent libraries first, child overrides
/// the same Maven group:artifact:classifier even with a different version.
/// Arguments append; scalar/object settings prefer the child.
pub fn inherit(parent: &Value, child: &Value) -> Result<Value, GameError> {
    let mut merged = parent.clone();
    let base = merged
        .as_object_mut()
        .ok_or_else(|| GameError::InvalidInput("parent must be JSON object".into()))?;
    let source = child
        .as_object()
        .ok_or_else(|| GameError::InvalidInput("child must be JSON object".into()))?;
    for (key, value) in source {
        if key == "libraries" {
            let mut libs = base
                .get(key)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for lib in value
                .as_array()
                .ok_or_else(|| GameError::InvalidInput("libraries must be array".into()))?
            {
                if let Some(name) = lib.get("name") {
                    let conflict_key = name.as_str().and_then(maven_conflict_key);
                    libs.retain(|old| {
                        if old.get("name") == Some(name) {
                            return false;
                        }
                        let old_key = old
                            .get("name")
                            .and_then(Value::as_str)
                            .and_then(maven_conflict_key);
                        // For an unparseable or synthetic library name, retain
                        // the legacy exact-name replacement behavior.
                        conflict_key.is_none() || old_key != conflict_key
                    });
                }
                libs.push(lib.clone());
            }
            base.insert(key.clone(), Value::Array(libs));
        } else if key == "arguments" {
            let mut args = base
                .get(key)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for (kind, entries) in value
                .as_object()
                .ok_or_else(|| GameError::InvalidInput("arguments must be object".into()))?
            {
                let mut old = args
                    .get(kind)
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                old.extend(
                    entries
                        .as_array()
                        .ok_or_else(|| {
                            GameError::InvalidInput("argument list must be array".into())
                        })?
                        .iter()
                        .cloned(),
                );
                args.insert(kind.clone(), Value::Array(old));
            }
            base.insert(key.clone(), Value::Object(args));
        } else if value.is_object() && base.get(key).is_some_and(Value::is_object) {
            let mut old = base
                .get(key)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for (k, v) in value.as_object().unwrap() {
                old.insert(k.clone(), v.clone());
            }
            base.insert(key.clone(), Value::Object(old));
        } else {
            base.insert(key.clone(), value.clone());
        }
    }
    Ok(merged)
}

/// Resolve inherited version JSON using already verified local metadata. Cycles and missing parents are errors.
pub fn resolve_version(id: &str, versions: &HashMap<String, Value>) -> Result<Value, GameError> {
    fn walk(
        id: &str,
        versions: &HashMap<String, Value>,
        stack: &mut Vec<String>,
    ) -> Result<Value, GameError> {
        if stack.iter().any(|v| v == id) {
            return Err(GameError::InvalidInput(format!("inheritance cycle: {id}")));
        }
        let version = versions
            .get(id)
            .ok_or_else(|| GameError::UnsupportedVersion(id.into()))?;
        stack.push(id.into());
        let result = if let Some(parent) = version.get("inheritsFrom").and_then(Value::as_str) {
            inherit(&walk(parent, versions, stack)?, version)?
        } else {
            version.clone()
        };
        stack.pop();
        Ok(result)
    }
    walk(id, versions, &mut Vec::new())
}

pub fn argument_list(value: &Value, env: &Environment) -> Result<Vec<String>, GameError> {
    let mut out = Vec::new();
    for arg in value
        .as_array()
        .ok_or_else(|| GameError::InvalidInput("argument list required".into()))?
    {
        if let Some(s) = arg.as_str() {
            out.push(s.into());
        } else if permitted(arg.get("rules"), env) {
            let v = arg
                .get("value")
                .ok_or_else(|| GameError::InvalidInput("missing argument value".into()))?;
            if let Some(s) = v.as_str() {
                out.push(s.into());
            } else if let Some(values) = v.as_array() {
                for s in values {
                    out.push(
                        s.as_str()
                            .ok_or_else(|| GameError::InvalidInput("argument must be text".into()))?
                            .into(),
                    );
                }
            } else {
                return Err(GameError::InvalidInput("unsupported argument value".into()));
            }
        }
    }
    Ok(out)
}

pub fn asset_object_path(root: &Path, sha1: &str) -> Result<PathBuf, GameError> {
    if sha1.len() != 40 || !sha1.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(GameError::InvalidInput("invalid asset sha1".into()));
    }
    Ok(root
        .join("assets")
        .join("objects")
        .join(&sha1[..2])
        .join(sha1))
}

#[derive(Debug, Clone)]
pub struct DownloadSpec {
    pub url: String,
    pub expected_sha1: String,
    pub expected_size: Option<u64>,
    pub target: PathBuf,
}
fn check_sha1(path: &Path, expected: &str, size: Option<u64>) -> Result<(), GameError> {
    if expected.len() != 40 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(GameError::InvalidInput(
            "sha1 must be 40 hex characters".into(),
        ));
    }
    let file = fs::File::open(path)?;
    if let Some(n) = size {
        if file.metadata()?.len() != n {
            return Err(GameError::IntegrityMismatch(format!(
                "size: {}",
                path.display()
            )));
        }
    }
    let mut reader = std::io::BufReader::new(file);
    let mut hash = Sha1::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    if format!("{:x}", hash.finalize()) != expected.to_ascii_lowercase() {
        return Err(GameError::IntegrityMismatch(format!(
            "sha1: {}",
            path.display()
        )));
    }
    Ok(())
}
/// Unique process-local sequence for downloader temporary files.
static DOWNLOAD_PART_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[cfg(windows)]
fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    metadata.file_attributes() & 0x0400 != 0
}
#[cfg(not(windows))]
fn is_reparse_point(_metadata: &fs::Metadata) -> bool {
    false
}

/// Reject symlink/reparse ancestors before reading or writing a managed path.
fn ensure_no_symlink_ancestors(path: &Path) -> Result<(), GameError> {
    for component in path.ancestors() {
        match fs::symlink_metadata(component) {
            Ok(metadata) if metadata.file_type().is_symlink() || is_reparse_point(&metadata) => {
                return Err(GameError::InvalidInput(format!(
                    "symlink/reparse path rejected: {}",
                    component.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(GameError::Io(error)),
        }
    }
    Ok(())
}

/// Only files below the application-owned cache/mojang subtree may be repaired in place.
/// User-selected files outside this subtree retain the original preserve-on-conflict policy.
fn is_internal_mojang_cache(path: &Path, allowed_cache_root: Option<&Path>) -> bool {
    use std::path::Component;
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return false;
    }
    let Some(root) = allowed_cache_root else {
        return false;
    };
    if root
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return false;
    }
    let Some(root_parent) = root.parent() else {
        return false;
    };
    if !root
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("mojang"))
        || !root_parent
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("cache"))
        || ensure_no_symlink_ancestors(root).is_err()
        || ensure_no_symlink_ancestors(path).is_err()
    {
        return false;
    }
    let (Ok(canonical_root), Some(parent), Some(filename)) =
        (fs::canonicalize(root), path.parent(), path.file_name())
    else {
        return false;
    };
    if filename == "." || filename == ".." {
        return false;
    }
    let mut existing = parent;
    let mut missing_tail = Vec::new();
    while fs::symlink_metadata(existing).is_err() {
        let Some(name) = existing.file_name() else {
            return false;
        };
        missing_tail.push(name.to_os_string());
        let Some(next_parent) = existing.parent() else {
            return false;
        };
        existing = next_parent;
    }
    let Ok(mut resolved_parent) = fs::canonicalize(existing) else {
        return false;
    };
    for segment in missing_tail.into_iter().rev() {
        resolved_parent.push(segment);
    }
    resolved_parent.starts_with(canonical_root)
}

/// Replace only a previously validated cache object. Retry transient Windows
/// Defender/AV sharing violations and clear a read-only bit before replacement.
// Clearing the read-only attribute is intentional for replacing verified cache files.
#[allow(clippy::permissions_set_readonly_false)]
fn replace_cache_file(part: &Path, target: &Path) -> Result<(), GameError> {
    if let Ok(metadata) = fs::symlink_metadata(target) {
        if metadata.permissions().readonly() {
            let mut permissions = metadata.permissions();
            permissions.set_readonly(false);
            fs::set_permissions(target, permissions)?;
        }
    }
    for attempt in 0..5 {
        match fs::rename(part, target) {
            Ok(()) => return Ok(()),
            Err(error) => {
                let transient = error.kind() == std::io::ErrorKind::PermissionDenied
                    || matches!(error.raw_os_error(), Some(5 | 32));
                if !transient || attempt == 4 {
                    return Err(GameError::Io(error));
                }
                std::thread::sleep(Duration::from_millis(25 * (1 << attempt)));
            }
        }
    }
    unreachable!()
}

/// Verify an existing target without following links. A corrupt file under cache/mojang
/// is treated as a miss so a verified replacement can be downloaded; elsewhere it is fatal.
fn verify_existing_download_destination(
    target: &Path,
    expected_sha1: &str,
    expected_size: Option<u64>,
    allowed_cache_root: Option<&Path>,
) -> Result<bool, GameError> {
    let metadata = match fs::symlink_metadata(target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(GameError::Io(error)),
    };
    if metadata.file_type().is_symlink() || is_reparse_point(&metadata) {
        return Err(GameError::InvalidInput(format!(
            "download destination is a symlink/reparse point: {}",
            target.display()
        )));
    }
    if !metadata.is_file() {
        return Err(GameError::IntegrityMismatch(format!(
            "download destination is occupied by a non-file: {}",
            target.display()
        )));
    }
    match check_sha1(target, expected_sha1, expected_size) {
        Ok(()) => Ok(true),
        Err(error) if is_internal_mojang_cache(target, allowed_cache_root) => {
            eprintln!(
                "[mojang-cache] invalid existing object; verified replacement will be downloaded path={} reason={}",
                target.display(),
                error
            );
            Ok(false)
        }
        Err(error) => Err(GameError::IntegrityMismatch(format!(
            "destination occupied but failed manifest SHA-1/size verification at {}: {error}",
            target.display()
        ))),
    }
}

/// Allocate a unique exclusive .part file. PID + monotonic sequence prevents workers from
/// selecting the same name; create_new also safely handles stale files and PID reuse.
fn create_unique_download_part(
    parent: &Path,
    target: &Path,
) -> Result<(PathBuf, fs::File), GameError> {
    let stem = target
        .file_name()
        .ok_or_else(|| GameError::InvalidInput("target has no filename".into()))?
        .to_string_lossy();
    for _ in 0..256 {
        let sequence = DOWNLOAD_PART_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let part = parent.join(format!(".{stem}.{}-{sequence}.part", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part)
        {
            Ok(file) => return Ok((part, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(GameError::Io(error)),
        }
    }
    Err(GameError::NetworkFailure(
        "could not allocate a unique download staging file".into(),
    ))
}

/// Commit only verified bytes. Internal Mojang cache files are atomically replaced using
/// rename after a fresh link/type check. Outside the cache, publish is no-clobber and an
/// occupied destination is accepted only when it independently matches the manifest.
fn commit_download_part(
    part: &Path,
    target: &Path,
    expected_sha1: &str,
    expected_size: Option<u64>,
    allowed_cache_root: Option<&Path>,
) -> Result<(), GameError> {
    ensure_no_symlink_ancestors(target)?;
    if is_internal_mojang_cache(target, allowed_cache_root) {
        match fs::symlink_metadata(target) {
            Ok(metadata)
                if metadata.file_type().is_symlink()
                    || is_reparse_point(&metadata)
                    || !metadata.is_file() =>
            {
                return Err(GameError::InvalidInput(format!(
                    "Mojang cache destination is not a regular file: {}",
                    target.display()
                )));
            }
            Ok(_) | Err(_) => {}
        }
        replace_cache_file(part, target)?;
        return Ok(());
    }

    match fs::hard_link(part, target) {
        Ok(()) => {
            fs::remove_file(part)?;
            Ok(())
        }
        Err(link_error) => {
            match verify_existing_download_destination(
                target,
                expected_sha1,
                expected_size,
                allowed_cache_root,
            ) {
                Ok(true) => {
                    fs::remove_file(part)?;
                    Ok(())
                }
                Ok(false) => Err(GameError::Io(link_error)),
                Err(error) => {
                    let _ = fs::remove_file(part);
                    Err(error)
                }
            }
        }
    }
}

fn download_http_client() -> Result<Client, GameError> {
    Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(90))
        .pool_max_idle_per_host(32)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| GameError::NetworkFailure(error.to_string()))
}

/// Compatibility entry point. Batch installs must use install_file_with_client so all
/// requests share one HTTP connection pool and keep-alive state.
pub fn install_file(spec: &DownloadSpec, cancelled: &AtomicBool) -> Result<(), GameError> {
    let client = download_http_client()?;
    install_file_with_client(spec, cancelled, &client, None, None)
}

/// Download one manifest-pinned Mojang artifact through a caller-owned shared HTTP client.
pub(crate) fn install_file_with_client(
    spec: &DownloadSpec,
    cancelled: &AtomicBool,
    agent: &Client,
    allowed_cache_root: Option<&Path>,
    stop_scheduling: Option<&AtomicBool>,
) -> Result<(), GameError> {
    let parsed = reqwest::Url::parse(&spec.url)
        .map_err(|error| GameError::InvalidInput(error.to_string()))?;
    let loopback_http_test =
        cfg!(test) && parsed.scheme() == "http" && parsed.host_str() == Some("127.0.0.1");
    if (!spec.url.starts_with("https://") && !loopback_http_test)
        || spec.url.contains('@')
        || spec.url.contains('#')
    {
        return Err(GameError::InvalidInput(
            "only HTTPS URLs without credentials/fragments are allowed".into(),
        ));
    }
    let trusted = loopback_http_test
        || matches!(
            parsed.host_str(),
            Some(
                "piston-meta.mojang.com"
                    | "piston-data.mojang.com"
                    | "resources.download.minecraft.net"
                    | "libraries.minecraft.net"
                    | "launchermeta.mojang.com"
                    | "launcher.mojang.com"
            )
        );
    if !trusted || (parsed.port().is_some() && !loopback_http_test) {
        return Err(GameError::InvalidInput("unapproved download origin".into()));
    }
    ensure_no_symlink_ancestors(&spec.target)?;
    if verify_existing_download_destination(
        &spec.target,
        &spec.expected_sha1,
        spec.expected_size,
        allowed_cache_root,
    )? {
        return Ok(());
    }
    if cancelled.load(Ordering::Relaxed)
        || stop_scheduling.is_some_and(|stop| stop.load(Ordering::Relaxed))
    {
        return Err(GameError::Cancelled);
    }
    let parent = spec
        .target
        .parent()
        .ok_or_else(|| GameError::InvalidInput("target has no parent".into()))?;
    fs::create_dir_all(parent)?;
    ensure_no_symlink_ancestors(parent)?;

    for attempt in 0..3 {
        if cancelled.load(Ordering::Relaxed)
            || stop_scheduling.is_some_and(|stop| stop.load(Ordering::Relaxed))
        {
            return Err(GameError::Cancelled);
        }
        let mut part_to_cleanup = None;
        let attempt_result = (|| -> Result<(), GameError> {
            let mut response = agent
                .get(&spec.url)
                .send()
                .map_err(|error| GameError::NetworkFailure(error.to_string()))?;
            if response.status() != reqwest::StatusCode::OK {
                let status = response.status();
                if !status.is_server_error() && status.as_u16() != 429 {
                    return Err(GameError::NetworkFailure(format!("HTTP {status}")));
                }
                return Err(GameError::NetworkFailure(format!(
                    "transient HTTP {status}"
                )));
            }
            let (part, mut output) = create_unique_download_part(parent, &spec.target)?;
            part_to_cleanup = Some(part.clone());
            let mut buffer = [0u8; 64 * 1024];
            loop {
                if cancelled.load(Ordering::Relaxed)
                    || stop_scheduling.is_some_and(|stop| stop.load(Ordering::Relaxed))
                {
                    return Err(GameError::Cancelled);
                }
                let count = response
                    .read(&mut buffer)
                    .map_err(|error| GameError::NetworkFailure(error.to_string()))?;
                if count == 0 {
                    break;
                }
                output.write_all(&buffer[..count])?;
            }
            output.flush()?;
            drop(output);
            check_sha1(&part, &spec.expected_sha1, spec.expected_size)?;
            commit_download_part(
                &part,
                &spec.target,
                &spec.expected_sha1,
                spec.expected_size,
                allowed_cache_root,
            )?;
            part_to_cleanup = None;
            Ok(())
        })();
        if let Some(part) = part_to_cleanup {
            let _ = fs::remove_file(part);
        }
        match attempt_result {
            Ok(()) => return Ok(()),
            Err(GameError::Cancelled) => return Err(GameError::Cancelled),
            Err(GameError::NetworkFailure(message)) if message.starts_with("HTTP ") => {
                return Err(GameError::NetworkFailure(message));
            }
            Err(error) if attempt < 2 => {
                eprintln!(
                    "[mojang-download] retry attempt={} reason={}",
                    attempt + 1,
                    error
                );
                std::thread::sleep(Duration::from_millis(250 * (1 << attempt)));
            }
            Err(error) => return Err(error),
        }
    }
    Err(GameError::NetworkFailure("retries exhausted".into()))
}

/// Extract Java major from java -version output (8: 1.8, modern: 17, 21, 25).
pub fn parse_java_major(output: &str) -> Result<u32, GameError> {
    let version = output
        .split('"')
        .nth(1)
        .ok_or_else(|| GameError::UnsupportedVersion("unrecognized Java version".into()))?;
    let first = version.split('.').next().unwrap_or("");
    let major = if first == "1" {
        version.split('.').nth(1).unwrap_or("")
    } else {
        first
    };
    major
        .parse()
        .map_err(|_| GameError::UnsupportedVersion(version.into()))
}
pub fn probe_java(java: &Path, required: u32) -> Result<u32, GameError> {
    let mut probe = Command::new(java);
    probe.arg("-version");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        probe.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let result = probe
        .output()
        .map_err(|e| GameError::LaunchFailed(e.to_string()))?;
    if !result.status.success() {
        return Err(GameError::LaunchFailed("java -version failed".into()));
    }
    let info = format!(
        "{}{}",
        String::from_utf8_lossy(&result.stderr),
        String::from_utf8_lossy(&result.stdout)
    );
    let major = parse_java_major(&info)?;
    if major != required {
        return Err(GameError::CompatibilityConflict {
            expected: required,
            actual: major,
        });
    }
    Ok(major)
}

#[derive(Debug, Clone)]
pub struct LaunchConfig {
    pub java: PathBuf,
    pub classpath: Vec<PathBuf>,
    pub natives_dir: PathBuf,
    pub game_dir: PathBuf,
    pub main_class: String,
    pub jvm_args: Vec<String>,
    pub game_args: Vec<String>,
    pub min_ram_mb: u32,
    pub max_ram_mb: u32,
}
/// Mojang metadata may point unpacking caches at the same directory as
/// verified native binaries. Let these libraries use their own normal
/// OS/user temporary directories instead; keep java.library.path intact.
pub(crate) fn is_runtime_native_workdir_argument(argument: &str) -> bool {
    matches!(
        argument.split('=').next(),
        Some(
            "-Djna.tmpdir"
                | "-Dorg.lwjgl.system.SharedLibraryExtractPath"
                | "-Dio.netty.native.workdir"
        )
    )
}

pub fn build_command(config: &LaunchConfig) -> Result<Command, GameError> {
    if config.min_ram_mb < 256
        || config.max_ram_mb < config.min_ram_mb
        || config.max_ram_mb > 65_536
    {
        return Err(GameError::InvalidInput("unsafe RAM configuration".into()));
    }
    if config.main_class.is_empty() || config.classpath.is_empty() {
        return Err(GameError::InvalidInput(
            "missing mainClass or classpath".into(),
        ));
    }

    let cp = std::env::join_paths(&config.classpath)
        .map_err(|e| GameError::InvalidInput(e.to_string()))?;
    let mut cmd = Command::new(&config.java);
    cmd.current_dir(&config.game_dir)
        .arg(format!("-Xms{}M", config.min_ram_mb))
        .arg(format!("-Xmx{}M", config.max_ram_mb))
        .arg(format!(
            "-Djava.library.path={}",
            config.natives_dir.display()
        ))
        .args(
            config
                .jvm_args
                .iter()
                .filter(|arg| !is_runtime_native_workdir_argument(arg)),
        )
        .arg("-cp")
        .arg(cp)
        .arg(&config.main_class)
        .args(&config.game_args);

    Ok(cmd)
}
pub fn launch(config: &LaunchConfig, stdout: &Path, stderr: &Path) -> Result<Child, GameError> {
    fs::create_dir_all(&config.game_dir)?;
    let mut command = build_command(config)?;
    command
        .stdout(Stdio::from(fs::File::create(stdout)?))
        .stderr(Stdio::from(fs::File::create(stderr)?));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW; keep PID, exit code & captured logs.
    }
    command
        .spawn()
        .map_err(|e| GameError::LaunchFailed(e.to_string()))
}

pub fn expand_arguments(
    args: &[String],
    values: &HashMap<String, String>,
) -> Result<Vec<String>, GameError> {
    args.iter()
        .map(|s| {
            let mut expanded = s.clone();
            for (name, value) in values {
                expanded = expanded.replace(&format!("${{{name}}}"), value);
            }
            if expanded.contains("${") {
                return Err(GameError::InvalidInput(format!(
                    "unresolved placeholder in {s}"
                )));
            }
            Ok(expanded)
        })
        .collect()
}

pub fn required_java(version: &Value) -> Result<u32, GameError> {
    version.get("javaVersion").and_then(|v| v.get("majorVersion")).and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| GameError::UnsupportedVersion("javaVersion.majorVersion not present; require explicit approved compatibility mapping".into()))
}

pub fn main_class(version: &Value) -> Result<&str, GameError> {
    version
        .get("mainClass")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| GameError::UnsupportedVersion("missing mainClass".into()))
}

pub fn libraries(version: &Value, env: &Environment) -> Vec<Value> {
    version
        .get("libraries")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|v| permitted(v.get("rules"), env))
        .cloned()
        .collect()
}

pub fn game_arguments(version: &Value, env: &Environment) -> Result<Vec<String>, GameError> {
    if let Some(args) = version.get("arguments").and_then(|v| v.get("game")) {
        argument_list(args, env)
    } else if let Some(legacy) = version.get("minecraftArguments").and_then(Value::as_str) {
        // Legacy Mojang arguments use whitespace tokens. Quoted legacy fields require a fuller lexer.
        if legacy.contains('"') || legacy.contains('\'') {
            return Err(GameError::UnsupportedVersion(
                "quoted legacy arguments require dedicated parser".into(),
            ));
        }
        Ok(legacy.split_whitespace().map(str::to_owned).collect())
    } else {
        Err(GameError::UnsupportedVersion("no game arguments".into()))
    }
}
pub fn jvm_arguments(version: &Value, env: &Environment) -> Result<Vec<String>, GameError> {
    version
        .get("arguments")
        .and_then(|v| v.get("jvm"))
        .map(|v| argument_list(v, env))
        .transpose()
        .map(|v| v.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn env() -> Environment {
        Environment {
            os: "windows".into(),
            arch: "x86_64".into(),
            os_version: "".into(),
            features: HashMap::new(),
        }
    }
    #[test]
    fn ordered_rules() {
        assert!(permitted(
            Some(
                &json!([{"action":"allow","os":{"name":"windows"}},{"action":"disallow","os":{"name":"linux"}}])
            ),
            &env()
        ));
        assert!(!permitted(
            Some(&json!([{"action":"allow","os":{"name":"linux"}}])),
            &env()
        ));
    }
    #[test]
    fn inheritance_and_cycle() {
        let mut v = HashMap::new();
        v.insert("p".into(),json!({"id":"p","mainClass":"net.minecraft.Main","libraries":[{"name":"a","x":1}],"arguments":{"game":["--parent"]}}));
        v.insert("c".into(),json!({"id":"c","inheritsFrom":"p","libraries":[{"name":"a","x":2}],"arguments":{"game":["--child"]}}));
        let resolved = resolve_version("c", &v).unwrap();
        assert_eq!(resolved["libraries"][0]["x"], 2);
        assert_eq!(
            resolved["arguments"]["game"],
            json!(["--parent", "--child"])
        );
        v.insert("p".into(), json!({"inheritsFrom":"c"}));
        assert!(resolve_version("c", &v).is_err());
    }
    #[test]
    fn old_published_forge_receipt_gets_safe_launch_only_library_view() {
        let published = json!({
            "mainClass":"cpw.mods.modlauncher.Launcher",
            "libraries":[
                {"name":"org.apache.logging.log4j:log4j-core:2.8.1"},
                {"name":"org.apache.logging.log4j:log4j-api:2.8.1"},
                {"name":"org.lwjgl:lwjgl:3.2.2:natives-windows"},
                {"name":"org.apache.logging.log4j:log4j-core:2.15.0"},
                {"name":"org.apache.logging.log4j:log4j-api:2.15.0"}
            ]
        });
        let effective = effective_launch_libraries(&published).unwrap();
        let names = effective["libraries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            vec![
                "org.lwjgl:lwjgl:3.2.2:natives-windows",
                "org.apache.logging.log4j:log4j-core:2.15.0",
                "org.apache.logging.log4j:log4j-api:2.15.0"
            ]
        );
        assert_eq!(published["libraries"].as_array().unwrap().len(), 5);
    }

    #[test]
    fn derived_maven_version_shadows_parent_not_both_on_classpath() {
        let parent = json!({
            "id":"1.16.5",
            "libraries":[
                {"name":"org.apache.logging.log4j:log4j-core:2.8.1"},
                {"name":"org.apache.logging.log4j:log4j-api:2.8.1"},
                {"name":"org.lwjgl:lwjgl:3.2.2"},
                {"name":"org.lwjgl:lwjgl:3.2.2:natives-windows"},
                {"name":"com.example:unrelated:1.0"}
            ]
        });
        let child = json!({
            "id":"1.16.5-forge-36.2.29",
            "libraries":[
                {"name":"org.apache.logging.log4j:log4j-api:2.15.0"},
                {"name":"org.apache.logging.log4j:log4j-core:2.15.0"},
                {"name":"org.lwjgl:lwjgl:3.3.0"}
            ]
        });
        let libs = inherit(&parent, &child).unwrap()["libraries"]
            .as_array()
            .unwrap()
            .clone();
        let names = libs
            .iter()
            .map(|v| v["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert!(!names.contains(&"org.apache.logging.log4j:log4j-core:2.8.1"));
        assert!(!names.contains(&"org.apache.logging.log4j:log4j-api:2.8.1"));
        assert!(names.contains(&"org.apache.logging.log4j:log4j-core:2.15.0"));
        assert!(names.contains(&"org.apache.logging.log4j:log4j-api:2.15.0"));
        assert_eq!(
            names.iter().filter(|v| v.contains("log4j-core:")).count(),
            1
        );
        assert_eq!(names.iter().filter(|v| v.contains("log4j-api:")).count(), 1);
        assert!(names.contains(&"org.lwjgl:lwjgl:3.3.0"));
        // Classifier-specific native artifacts must survive a version override.
        assert!(names.contains(&"org.lwjgl:lwjgl:3.2.2:natives-windows"));
        assert!(names.contains(&"com.example:unrelated:1.0"));
        assert!(!names.contains(&"org.lwjgl:lwjgl:3.2.2"));
    }

    #[test]
    fn java_versions() {
        assert_eq!(parse_java_major("java version \"1.8.0_321\"").unwrap(), 8);
        assert_eq!(parse_java_major("openjdk version \"21.0.2\"").unwrap(), 21);
    }
    #[test]
    fn argument_rules() {
        let a = json!(["--basic",{"rules":[{"action":"allow","os":{"name":"windows"}}],"value":["--win","yes"]},{"rules":[{"action":"allow","os":{"name":"osx"}}],"value":"--mac"}]);
        assert_eq!(
            argument_list(&a, &env()).unwrap(),
            vec!["--basic", "--win", "yes"]
        );
    }
    #[test]
    fn interrupted_response_body_is_retried_from_loopback_tcp() {
        use std::net::TcpListener;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0u8; 2048];
                let _ = stream.read(&mut request);
                if attempt == 0 {
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 128\r\nConnection: close\r\n\r\ntruncated",
                        )
                        .unwrap();
                } else {
                    let body = b"complete verified response after retry";
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .unwrap();
                    stream.write_all(body).unwrap();
                }
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("retried.bin");
        let body = b"complete verified response after retry";
        let spec = DownloadSpec {
            url: format!("http://{address}/asset"),
            expected_sha1: format!("{:x}", Sha1::digest(body)),
            expected_size: Some(body.len() as u64),
            target: target.clone(),
        };
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        install_file_with_client(&spec, &AtomicBool::new(false), &client, None, None).unwrap();
        server.join().unwrap();
        assert_eq!(fs::read(target).unwrap(), body);
    }

    #[test]
    fn sha_mismatch() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("sample");
        fs::write(&p, b"incorrect").unwrap();
        assert!(matches!(
            check_sha1(&p, "0000000000000000000000000000000000000000", None),
            Err(GameError::IntegrityMismatch(_))
        ));
    }
    #[test]
    fn windows_spaces_preserved_as_separate_args() {
        let c = LaunchConfig {
            java: "C:/Program Files/Java/bin/java.exe".into(),
            classpath: vec!["C:/Minecraft Instance/lib a.jar".into()],
            natives_dir: "C:/Minecraft Instance/natives".into(),
            game_dir: "C:/Minecraft Instance".into(),
            main_class: "net.minecraft.client.main.Main".into(),
            jvm_args: vec!["-Dcustom=hello world".into()],
            game_args: vec!["--username".into(), "Example".into()],
            min_ram_mb: 512,
            max_ram_mb: 2048,
        };
        let cmd = build_command(&c).unwrap();
        assert_eq!(cmd.get_program(), "C:/Program Files/Java/bin/java.exe");
        assert!(cmd.get_args().any(|v| v == "-Dcustom=hello world"));
    }
    #[test]
    fn native_workdirs_do_not_pollute_verified_native_inventory() {
        let config = LaunchConfig {
            java: "java.exe".into(),
            classpath: vec!["client.jar".into()],
            natives_dir: "C:/instance/natives".into(),
            game_dir: "C:/instance".into(),
            main_class: "net.minecraft.client.main.Main".into(),
            jvm_args: vec![
                "-Djna.tmpdir=C:/instance/natives".into(),
                "-Dorg.lwjgl.system.SharedLibraryExtractPath=C:/instance/natives".into(),
                "-Dio.netty.native.workdir=C:/instance/natives".into(),
                "-Dcustom=keep".into(),
            ],
            game_args: Vec::new(),
            min_ram_mb: 512,
            max_ram_mb: 2048,
        };
        let command = build_command(&config).unwrap();
        let args: Vec<_> = command.get_args().collect();
        assert!(args.iter().any(|a| *a == "-Dcustom=keep"));
        let expected = format!("-Djava.library.path={}", config.natives_dir.display());
        assert!(args.iter().any(|a| *a == std::ffi::OsStr::new(&expected)));
        assert!(!args
            .iter()
            .any(|a| is_runtime_native_workdir_argument(&a.to_string_lossy())));
    }

    #[test]
    fn sha_matching_file_cached() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("cached.jar");
        fs::write(&target, b"hello").unwrap();
        let expected = format!("{:x}", Sha1::digest(b"hello"));
        assert!(check_sha1(&target, &expected, Some(5)).is_ok());
        assert!(check_sha1(&target, &expected, Some(4)).is_err());
    }

    #[test]
    fn occupied_destination_matching_manifest_is_accepted_as_cache_hit() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("asset-object");
        let part = dir.path().join(".fresh.part");
        let bytes = b"manifest matching cache bytes";
        fs::write(&target, bytes).unwrap();
        fs::write(&part, b"verified incoming bytes").unwrap();
        let expected = format!("{:x}", Sha1::digest(bytes));

        commit_download_part(&part, &target, &expected, Some(bytes.len() as u64), None).unwrap();

        assert_eq!(fs::read(&target).unwrap(), bytes);
        assert!(!part.exists());
    }

    #[test]
    fn corrupt_internal_mojang_cache_is_atomically_replaced_after_verification() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir
            .path()
            .join("cache")
            .join("mojang")
            .join("assets")
            .join("objects")
            .join("ab")
            .join("abcdef");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, b"corrupt cache data").unwrap();
        let part = target.with_extension("part");
        let bytes = b"verified replacement bytes";
        fs::write(&part, bytes).unwrap();
        let expected = format!("{:x}", Sha1::digest(bytes));

        let cache_root = dir.path().join("cache").join("mojang");
        assert!(!verify_existing_download_destination(
            &target,
            &expected,
            Some(bytes.len() as u64),
            Some(&cache_root)
        )
        .unwrap());
        commit_download_part(
            &part,
            &target,
            &expected,
            Some(bytes.len() as u64),
            Some(&cache_root),
        )
        .unwrap();

        assert_eq!(fs::read(&target).unwrap(), bytes);
        assert!(!part.exists());
    }

    #[test]
    fn internal_cache_requires_canonical_root_and_rejects_parent_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let cache_root = dir.path().join("cache").join("mojang");
        fs::create_dir_all(&cache_root).unwrap();
        let canonical_root = fs::canonicalize(&cache_root).unwrap();
        let inside = canonical_root
            .join("assets")
            .join("objects")
            .join("ab")
            .join("object");
        let outside = dir.path().join("other").join("object");
        assert!(is_internal_mojang_cache(&inside, Some(&canonical_root)));
        assert!(!is_internal_mojang_cache(
            &canonical_root.join("../other/object"),
            Some(&canonical_root)
        ));
        assert!(!is_internal_mojang_cache(&outside, Some(&canonical_root)));
        assert!(!is_internal_mojang_cache(&inside, None));
        let fake_root = dir.path().join("other").join("mojang");
        fs::create_dir_all(&fake_root).unwrap();
        assert!(!is_internal_mojang_cache(
            &fake_root.join("object"),
            Some(&fake_root)
        ));
    }

    #[test]
    fn corrupt_readonly_internal_mojang_cache_is_atomically_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let cache_root = dir.path().join("cache").join("mojang");
        let target = cache_root.join("libraries").join("demo.jar");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, b"corrupt readonly data").unwrap();
        let mut perms = fs::metadata(&target).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&target, perms).unwrap();

        let part = target.with_extension("part");
        let bytes = b"fresh verified jar bytes";
        fs::write(&part, bytes).unwrap();
        let expected = format!("{:x}", Sha1::digest(bytes));

        commit_download_part(
            &part,
            &target,
            &expected,
            Some(bytes.len() as u64),
            Some(&cache_root),
        )
        .unwrap();
        assert_eq!(fs::read(&target).unwrap(), bytes);
        assert!(!part.exists());
    }

    #[test]
    fn wrong_sha_in_non_cache_destination_is_rejected_and_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("user-data.bin");
        let part = dir.path().join(".incoming.part");
        fs::write(&target, b"user-owned bytes").unwrap();
        fs::write(&part, b"expected bytes!!").unwrap();
        let expected = format!("{:x}", Sha1::digest(b"expected bytes!!"));

        let error = commit_download_part(&part, &target, &expected, Some(16), None).unwrap_err();
        assert!(matches!(error, GameError::IntegrityMismatch(_)), "{error}");
        assert_eq!(fs::read(&target).unwrap(), b"user-owned bytes");
        assert!(!part.exists());
    }

    #[test]
    fn concurrent_download_workers_allocate_distinct_exclusive_part_files() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().to_path_buf();
        let target = parent.join("same-object");
        let count = 32;
        let paths = std::thread::scope(|scope| {
            let handles = (0..count)
                .map(|_| {
                    let parent = parent.clone();
                    let target = target.clone();
                    scope.spawn(move || {
                        let (part, file) = create_unique_download_part(&parent, &target).unwrap();
                        file.sync_all().unwrap();
                        part
                    })
                })
                .collect::<Vec<_>>();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        let unique = paths.iter().collect::<std::collections::HashSet<_>>();
        assert_eq!(unique.len(), count);
        for path in paths {
            fs::remove_file(path).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_ancestor_rejected() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let safe = d.path().join("safe");
        fs::create_dir(&safe).unwrap();
        let alias = d.path().join("alias");
        symlink(&safe, &alias).unwrap();
        assert!(ensure_no_symlink_ancestors(&alias.join("child").join("file")).is_err());
    }
    #[test]
    fn rejects_unresolved_placeholders() {
        assert!(expand_arguments(
            &["--user".into(), "${auth_player_name}".into()],
            &HashMap::new()
        )
        .is_err());
    }
}
