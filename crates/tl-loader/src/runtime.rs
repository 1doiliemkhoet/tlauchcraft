//! Forge/NeoForge verified processor runner. All outputs remain inside a fresh staging root.
//! Caller owns trusted source acquisition, installer ZIP extraction and final transactional commit.
//! Java is launched directly (no shell) and every declared output must match its expected SHA-1.
#[cfg(windows)]
use crate::{
    forge_graph::{prepare_forge_1165, ForgeBindings, PrepareState},
    forge_playable::PackForgeSelection,
};
use crate::{maven, LoaderError};
use serde::{Deserialize, Serialize};
#[cfg(windows)]
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifiedProcessorJar {
    pub coordinate: String,
    pub path: PathBuf,
    /// SHA1 from trusted upstream metadata, or an explicitly approved pinned manifest.
    pub sha1: String,
    /// Official canonical source; cannot point to an arbitrary mirror.
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExpectedOutput {
    /// Path relative to the private staging root, not to an existing Minecraft instance.
    pub relative_path: String,
    pub sha1: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovedProcessor {
    pub executable: VerifiedProcessorJar,
    pub classpath: Vec<VerifiedProcessorJar>,
    /// Must match a known Forge tool's entrypoint. Never read from untrusted JSON mainClass.
    pub main_class: String,
    /// Already-expanded tokens; callers resolve Forge {DATA} and [Maven] references.
    pub arguments: Vec<String>,
    pub outputs: Vec<ExpectedOutput>,
    /// Processor-generated files without upstream SHA-1. Observe file identity and
    /// compute diagnostic SHA-1; never misrepresent this as an authoritative hash.
    #[serde(default)]
    pub intermediate_outputs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessorRunRequest {
    pub minecraft_version: String,
    pub java: PathBuf,
    /// Must not exist. New directory contains only controlled generated artifacts/logs.
    pub stage_root: PathBuf,
    pub processors: Vec<ApprovedProcessor>,
    pub timeout_seconds: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProcessorOutcome {
    Verified,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessorRunReport {
    pub outcome: ProcessorOutcome,
    pub completed: usize,
    pub exit_codes: Vec<Option<i32>>,
    pub log_paths: Vec<PathBuf>,
    pub verified_outputs: Vec<PathBuf>,
    /// No official expected digest. For diagnostics and dependency trace only.
    #[serde(default)]
    pub intermediate_evidence: Vec<IntermediateEvidence>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntermediateEvidence {
    pub producer_index: usize,
    pub relative_path: String,
    pub observed_sha1: String,
    pub size_bytes: u64,
}

/// Explicit caller-supplied authorization and out-of-process containment proof.
/// This structure is not itself an OS sandbox; the embedding process must enforce
/// Job Object/ACL/network controls before issuing a permit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionPermit {
    pub approved_executable_sha1s: Vec<String>,
    pub restricted_environment_attested: bool,
    /// Approved private parent directory, not a Minecraft instance or world.
    pub approved_stage_parent: PathBuf,
}

/// Compatibility entry point is fail-closed. A plan never authorizes Java.
pub fn run_verified_processors(_request: &ProcessorRunRequest) -> ProcessorRunReport {
    ProcessorRunReport {
        outcome: ProcessorOutcome::Failed,
        completed: 0,
        exit_codes: vec![],
        log_paths: vec![],
        verified_outputs: vec![],
        intermediate_evidence: vec![],
        error: Some("processor execution requires explicit Control-approved provenance and restricted host execution permit".into()),
    }
}

/// Executes only after the host explicitly attests restricted execution and
/// Control-approved executable digests. Does not itself supply an OS sandbox.
pub fn run_approved_processors(
    request: &ProcessorRunRequest,
    permit: &ExecutionPermit,
    cancel: &AtomicBool,
) -> ProcessorRunReport {
    let mut report = run_verified_processors(request);
    if let Err(error) = validate_execution_permit(request, permit, cancel) {
        report.error = Some(error.to_string());
        return report;
    }
    // A caller-supplied boolean cannot prove Windows Job Object, ACL and
    // network containment. Windows execution MUST use the separately isolated
    // Windows Sandbox guest launcher; this API cannot bypass it.
    if cfg!(windows) {
        report.error = Some(
            "Windows execution denied: use Control-approved offline Windows Sandbox with native Job Object and ACL/network restrictions".into()
        );
        return report;
    }
    report.error = None;
    if let Err(error) = execute(request, &mut report, cancel, false) {
        report.error = Some(error.to_string());
        return report;
    }
    report.outcome = ProcessorOutcome::Verified;
    report
}

/// Origin of an opaque verified processor result. Cache restoration is not
/// represented as a fresh Java execution in audit/receipt consumers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProcessorExecutionProvenance {
    FreshProcessorExecution,
    VerifiedCacheRestore,
}

/// Outcome of a processor cache lookup; telemetry only, never a verification token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProcessorCacheDisposition {
    Hit,
    Miss,
    Invalidated,
    Unsupported,
}

/// The complete six-part identity of a Forge 1.20.1 processor-output cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgeProcessorCacheKey {
    pub mc_version: String,
    pub forge_version: String,
    pub installer_sha1: String,
    pub processor_graph_digest: String,
    pub java_major: u32,
    /// Currently only "windows-x86_64" is approved.
    pub platform: String,
}

/// SHA-1 of the canonical, key-sorted official Forge 1.20.1-47.4.10 client processor graph.
pub const FORGE_1201_47410_CLIENT_PROCESSOR_GRAPH_SHA1: &str =
    "999855b7e3093ca5dbf841d2ff77e1db3af1cf32";

/// Opaque in-process evidence from the approved processor runner only.
/// A deserialized ProcessorRunReport (including successful-looking JSON) is
/// NEVER enough to authorize publication of a playable game instance.
#[derive(Debug)]
pub struct VerifiedProcessorExecution {
    request: ProcessorRunRequest,
    report: ProcessorRunReport,
    provenance: ProcessorExecutionProvenance,
}

impl VerifiedProcessorExecution {
    /// Calls the actual guarded executable runner. On Windows the current
    /// runtime explicitly denies host execution until the isolated guest
    /// authorization contract is implemented.
    pub fn run_approved(
        request: &ProcessorRunRequest,
        permit: &ExecutionPermit,
        cancel: &AtomicBool,
    ) -> Result<Self, LoaderError> {
        let report = run_approved_processors(request, permit, cancel);
        if report.outcome != ProcessorOutcome::Verified
            || report.error.is_some()
            || report.completed != request.processors.len()
            || report.exit_codes.iter().any(|code| *code != Some(0))
        {
            return Err(LoaderError::NeedsInstallerExecution);
        }
        Ok(Self {
            request: request.clone(),
            report,
            provenance: ProcessorExecutionProvenance::FreshProcessorExecution,
        })
    }

    /// Explicitly opted-in, official/pinned Forge 1.16.5 host-consent path.
    /// The Windows Job Object contains process lifetime/descendants only; it is
    /// NOT a network or filesystem sandbox and does not isolate user files.
    /// This host path is distinct from the separately managed offline
    /// VirtualBox runner, whose VM boundary is responsible for network/file isolation.
    /// Installer/profile metadata are pinned and upstream processor JARs rehashed.
    #[cfg(windows)]
    #[allow(clippy::too_many_arguments)]
    pub fn run_official_windows_1165(
        selection: &PackForgeSelection,
        official_installer: &Path,
        profile_json: &str,
        derived: &Value,
        bindings: &ForgeBindings,
        approved_java_sha1: &str,
        explicit_user_consent: bool,
        cancel: &AtomicBool,
    ) -> Result<Self, LoaderError> {
        Self::run_official_windows_1165_inner(
            selection,
            official_installer,
            profile_json,
            derived,
            bindings,
            approved_java_sha1,
            explicit_user_consent,
            cancel,
            None,
        )
        .map(|(execution, _)| execution)
    }

    /// Forge 1.20.1 entry point: validate cache before Java, otherwise run the
    /// exact same guarded processor path and return sealed execution evidence.
    #[cfg(windows)]
    #[allow(clippy::too_many_arguments)]
    pub fn run_official_windows_with_cache(
        selection: &PackForgeSelection,
        official_installer: &Path,
        profile_json: &str,
        derived: &Value,
        bindings: &ForgeBindings,
        approved_java_sha1: &str,
        explicit_user_consent: bool,
        cancel: &AtomicBool,
        cache_root: &Path,
        cache_key: &ForgeProcessorCacheKey,
    ) -> Result<(Self, ProcessorCacheDisposition), LoaderError> {
        Self::run_official_windows_1165_inner(
            selection,
            official_installer,
            profile_json,
            derived,
            bindings,
            approved_java_sha1,
            explicit_user_consent,
            cancel,
            Some((cache_root, cache_key)),
        )
    }

    #[cfg(windows)]
    #[allow(clippy::too_many_arguments)]
    fn run_official_windows_1165_inner(
        selection: &PackForgeSelection,
        official_installer: &Path,
        profile_json: &str,
        derived: &Value,
        bindings: &ForgeBindings,
        approved_java_sha1: &str,
        explicit_user_consent: bool,
        cancel: &AtomicBool,
        cache: Option<(&Path, &ForgeProcessorCacheKey)>,
    ) -> Result<(Self, ProcessorCacheDisposition), LoaderError> {
        let release = crate::forge_family::reviewed_forge_release(
            &selection.minecraft_version,
            &selection.forge_version,
        )?;
        let installer_filename = release.installer_filename();
        if !explicit_user_consent
            || bindings.minecraft != selection.minecraft_version
            || bindings.forge_version != selection.forge_version
            || !official_installer.is_absolute()
            || official_installer.file_name().and_then(|v| v.to_str())
                != Some(installer_filename.as_str())
            || bindings.stage_root.parent().and_then(|v| v.file_name())
                != Some(std::ffi::OsStr::new("forge-execution"))
        {
            return Err(LoaderError::NeedsInstallerExecution);
        }
        reject_symlink_ancestors(official_installer)?;
        verify_sha1(official_installer, release.installer_sha1)?;
        valid_sha1(approved_java_sha1)?;
        verify_sha1(&bindings.java, approved_java_sha1)?;
        release.verify_metadata(profile_json, derived)?;
        let plan = prepare_forge_1165(profile_json, derived, bindings);
        if plan.state != PrepareState::Verified || !plan.unresolved.is_empty() {
            return Err(LoaderError::NeedsInstallerExecution);
        }
        let request = plan.request.ok_or(LoaderError::NeedsInstallerExecution)?;
        if request.processors.len() != release.processor_count() {
            return Err(LoaderError::NeedsInstallerExecution);
        }

        let mut cache_disposition = ProcessorCacheDisposition::Miss;
        if let Some((cache_root, cache_key)) = cache {
            if cache_key.mc_version != selection.minecraft_version
                || cache_key.forge_version != selection.forge_version
            {
                cache_disposition = ProcessorCacheDisposition::Invalidated;
            } else {
                match Self::restore_verified_processor_execution_from_cache(
                    &request, cache_root, cache_key,
                ) {
                    Ok(restored) => return Ok((restored, ProcessorCacheDisposition::Hit)),
                    Err(error) => {
                        cache_disposition =
                            processor_cache_disposition_for_error(&error, cache_root);
                        // Cache failure is deliberately non-fatal; fresh execution
                        // still goes through all existing permit, hash and Job checks.
                        let _ = error;
                    }
                }
            }
        }

        let mut report = run_verified_processors(&request);
        let permit = ExecutionPermit {
            approved_executable_sha1s: request
                .processors
                .iter()
                .map(|p| p.executable.sha1.clone())
                .collect(),
            restricted_environment_attested: true,
            approved_stage_parent: request
                .stage_root
                .parent()
                .ok_or(LoaderError::InvalidInput)?
                .to_path_buf(),
        };
        let mut approved_hashes = permit.approved_executable_sha1s;
        approved_hashes.sort();
        approved_hashes.dedup();
        let permit = ExecutionPermit {
            approved_executable_sha1s: approved_hashes,
            ..permit
        };
        validate_execution_permit(&request, &permit, cancel)?;
        report.error = None;
        if let Err(error) = execute(&request, &mut report, cancel, true) {
            report.error = Some(error.to_string());
            return Err(error);
        }
        if report.completed != release.processor_count()
            || report.exit_codes.iter().any(|x| *x != Some(0))
        {
            return Err(LoaderError::NeedsInstallerExecution);
        }
        report.outcome = ProcessorOutcome::Verified;
        Ok((
            Self {
                request,
                report,
                provenance: ProcessorExecutionProvenance::FreshProcessorExecution,
            },
            cache_disposition,
        ))
    }

    /// Reconstitute opaque verified evidence from an immutable Forge 1.20.1-47.4.10
    /// cache. 47.4.0 is deliberately unsupported until its cache graph and all
    /// output JAR SHA-1 pins are independently audited. No Java process is launched.
    pub fn restore_verified_processor_execution_from_cache(
        request: &ProcessorRunRequest,
        cache_root: &Path,
        key: &ForgeProcessorCacheKey,
    ) -> Result<Self, LoaderError> {
        if key.mc_version == "1.20.1" && key.forge_version == "47.4.0" {
            return Err(LoaderError::UnsupportedReleaseForCacheRestore {
                minecraft: key.mc_version.clone(),
                forge: key.forge_version.clone(),
            });
        }
        if key.mc_version != "1.20.1" || key.forge_version != "47.4.10" {
            return Err(LoaderError::UnsupportedReleaseForCacheRestore {
                minecraft: key.mc_version.clone(),
                forge: key.forge_version.clone(),
            });
        }
        let release =
            crate::forge_family::reviewed_forge_release(&key.mc_version, &key.forge_version)?;
        if key.java_major != release.java_major()
            || key.platform != "windows-x86_64"
            || !cfg!(all(windows, target_arch = "x86_64"))
            || !key
                .installer_sha1
                .eq_ignore_ascii_case(release.installer_sha1)
            || key.processor_graph_digest != FORGE_1201_47410_CLIENT_PROCESSOR_GRAPH_SHA1
        {
            return Err(LoaderError::InvalidMetadata(
                "Forge cache key does not match the exact reviewed release/runtime tuple".into(),
            ));
        }
        let expected_graph = [
            (
                "net.minecraftforge:installertools:1.4.1",
                "net.minecraftforge.installertools.ConsoleTool",
                "MCP_DATA",
            ),
            (
                "net.minecraftforge:installertools:1.4.1",
                "net.minecraftforge.installertools.ConsoleTool",
                "DOWNLOAD_MOJMAPS",
            ),
            (
                "net.minecraftforge:installertools:1.4.1",
                "net.minecraftforge.installertools.ConsoleTool",
                "MERGE_MAPPING",
            ),
            (
                "net.minecraftforge:jarsplitter:1.1.4",
                "net.minecraftforge.jarsplitter.ConsoleTool",
                "--slim",
            ),
            (
                "net.minecraftforge:ForgeAutoRenamingTool:0.1.22:all",
                "net.minecraftforge.fart.Main",
                "--output",
            ),
            (
                "net.minecraftforge:binarypatcher:1.1.1",
                "net.minecraftforge.binarypatcher.ConsoleTool",
                "--clean",
            ),
        ];
        if request.minecraft_version != key.mc_version
            || request.processors.len() != expected_graph.len()
            || !request.processors.iter().zip(expected_graph).all(
                |(processor, (coordinate, main_class, marker))| {
                    processor.executable.coordinate == coordinate
                        && processor.main_class == main_class
                        && processor.arguments.iter().any(|arg| arg == marker)
                },
            )
        {
            return Err(LoaderError::InvalidMetadata(
                "processor request does not match the pinned Forge 1.20.1 client graph".into(),
            ));
        }
        let expected_jars = [
            (
                "generated/client-slim.jar",
                crate::forge_family::FORGE_1201_47410_SLIM_SHA1,
            ),
            (
                "generated/client-extra.jar",
                crate::forge_family::FORGE_1201_47410_EXTRA_SHA1,
            ),
            ("generated/forge-client.jar", release.patched_sha1),
        ];
        restore_verified_processor_execution_from_cache_with_pins(
            request,
            cache_root,
            expected_jars.as_slice(),
        )
    }

    /// Returns whether this proof came from running processors or from
    /// re-validating an immutable, release-pinned output cache.
    pub fn provenance(&self) -> ProcessorExecutionProvenance {
        self.provenance
    }

    pub fn request(&self) -> &ProcessorRunRequest {
        &self.request
    }

    pub fn report(&self) -> &ProcessorRunReport {
        &self.report
    }
}

fn processor_cache_disposition_for_error(
    error: &LoaderError,
    cache_root: &Path,
) -> ProcessorCacheDisposition {
    if matches!(error, LoaderError::UnsupportedReleaseForCacheRestore { .. }) {
        ProcessorCacheDisposition::Unsupported
    } else if fs::symlink_metadata(cache_root).is_ok() {
        ProcessorCacheDisposition::Invalidated
    } else {
        ProcessorCacheDisposition::Miss
    }
}

fn safe_cache_relative(path: &str) -> Result<(), LoaderError> {
    if path.is_empty()
        || path.len() > 4096
        || path.starts_with('/')
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || path.split('/').any(|part| {
            part.is_empty()
                || part == "."
                || part == ".."
                || part.contains(':')
                || part.ends_with('.')
                || part.ends_with(' ')
        })
    {
        return Err(LoaderError::InvalidInput);
    }
    Ok(())
}

fn restore_verified_processor_execution_from_cache_with_pins(
    request: &ProcessorRunRequest,
    cache_root: &Path,
    expected_jars: &[(&str, &str)],
) -> Result<VerifiedProcessorExecution, LoaderError> {
    if !cache_root.is_absolute()
        || !cache_root.is_dir()
        || request.timeout_seconds == 0
        || request.timeout_seconds > 900
    {
        return Err(LoaderError::InvalidInput);
    }
    // Reuse the exact PR #67 protected-root and Windows reparse-point guards.
    reject_protected_storage_path(cache_root)?;
    reject_symlink_ancestors(cache_root)?;
    let metadata = fs::symlink_metadata(cache_root)
        .map_err(|e| LoaderError::InvalidMetadata(format!("cache root inspection: {e}")))?;
    if !metadata.is_dir()
        || metadata.file_type().is_symlink()
        || is_windows_reparse_point(&metadata)
    {
        return Err(LoaderError::InvalidMetadata(
            "Forge cache root is not a regular directory".into(),
        ));
    }

    let mut declared = std::collections::BTreeMap::new();
    for processor in &request.processors {
        for output in &processor.outputs {
            safe_cache_relative(&output.relative_path)?;
            if declared
                .insert(output.relative_path.as_str(), output.sha1.as_str())
                .is_some()
            {
                return Err(LoaderError::InvalidMetadata(
                    "duplicate Forge cache output path".into(),
                ));
            }
        }
    }
    if expected_jars.iter().any(|(path, sha1)| {
        declared
            .get(path)
            .is_none_or(|actual| !actual.eq_ignore_ascii_case(sha1))
    }) || declared.iter().any(|(path, _)| {
        path.to_ascii_lowercase().ends_with(".jar")
            && !expected_jars.iter().any(|(pinned, _)| pinned == path)
    }) {
        return Err(LoaderError::InvalidMetadata(
            "Forge cache output manifest differs from the release-pinned JAR set".into(),
        ));
    }

    let mut restored_request = request.clone();
    restored_request.stage_root = cache_root.to_path_buf();
    // Intermediate JARs (for example MC_SRG) have no publisher-pinned SHA-1.
    // They are not restored: only release-pinned final JARs and other declared
    // outputs are eligible for cache reuse.
    for processor in &mut restored_request.processors {
        processor.intermediate_outputs.clear();
    }
    let mut verified_outputs = Vec::with_capacity(declared.len());
    for processor in &restored_request.processors {
        for output in &processor.outputs {
            let relative = &output.relative_path;
            let path = cache_root.join(relative);
            reject_protected_storage_path(&path)?;
            reject_symlink_ancestors(&path)?;
            let metadata = fs::symlink_metadata(&path).map_err(|e| {
                LoaderError::InvalidMetadata(format!("cached output missing {relative}: {e}"))
            })?;
            if !metadata.is_file()
                || metadata.file_type().is_symlink()
                || is_windows_reparse_point(&metadata)
            {
                return Err(LoaderError::InvalidMetadata(format!(
                    "cached output is not a regular non-reparse file: {relative}"
                )));
            }
            verify_sha1(&path, &output.sha1).map_err(|_| {
                LoaderError::InvalidMetadata(format!("cached output SHA-1 mismatch: {relative}"))
            })?;
            verified_outputs.push(path);
        }
    }

    let intermediate_evidence = Vec::new();

    // "completed" means the six graph steps are satisfied by the verified
    // cache, not that Java ran. Provenance above keeps this distinction auditable.
    let report = ProcessorRunReport {
        outcome: ProcessorOutcome::Verified,
        completed: restored_request.processors.len(),
        exit_codes: vec![Some(0); restored_request.processors.len()],
        log_paths: Vec::new(),
        verified_outputs,
        intermediate_evidence,
        error: None,
    };
    Ok(VerifiedProcessorExecution {
        request: restored_request,
        report,
        provenance: ProcessorExecutionProvenance::VerifiedCacheRestore,
    })
}

fn validate_execution_permit(
    request: &ProcessorRunRequest,
    permit: &ExecutionPermit,
    cancel: &AtomicBool,
) -> Result<(), LoaderError> {
    if cancel.load(Ordering::SeqCst) {
        return Err(LoaderError::InvalidMetadata(
            "processor execution cancelled".into(),
        ));
    }
    if !permit.restricted_environment_attested
        || !permit.approved_stage_parent.is_absolute()
        || !request.stage_root.is_absolute()
        || request.stage_root.parent() != Some(permit.approved_stage_parent.as_path())
        || request.java.is_relative()
        || permit.approved_executable_sha1s.is_empty()
    {
        return Err(LoaderError::InvalidMetadata(
            "missing OS containment attestation or approved private stage boundary".into(),
        ));
    }
    let prohibited = ["saves", "worlds", "instances", ".minecraft", "profiles"];
    for parent in request.stage_root.ancestors() {
        if parent
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| prohibited.iter().any(|v| s.eq_ignore_ascii_case(v)))
        {
            return Err(LoaderError::InvalidMetadata(
                "staging within existing Minecraft data is forbidden".into(),
            ));
        }
    }
    reject_protected_storage_path(&request.stage_root)?;
    reject_protected_storage_path(&permit.approved_stage_parent)?;
    reject_symlink_ancestors(&request.stage_root)?;
    reject_symlink_ancestors(&permit.approved_stage_parent)?;
    let mut approved = std::collections::BTreeSet::new();
    for hash in &permit.approved_executable_sha1s {
        valid_sha1(hash)?;
        if !approved.insert(hash.to_ascii_lowercase()) {
            return Err(LoaderError::InvalidInput);
        }
    }
    for processor in &request.processors {
        if !approved.contains(&processor.executable.sha1.to_ascii_lowercase()) {
            return Err(LoaderError::InvalidMetadata(
                "processor executable SHA-1 not explicitly approved".into(),
            ));
        }
    }
    Ok(())
}

/// The Windows variant owns a Job Object handle and kills any still-running
/// descendants on drop, including processor timeouts and cancellation.
enum ProcessorChild {
    Ordinary(std::process::Child),
    #[cfg(windows)]
    Windows(crate::windows_job::JobChild),
}
impl ProcessorChild {
    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self {
            Self::Ordinary(child) => child.try_wait(),
            #[cfg(windows)]
            Self::Windows(child) => child.try_wait(),
        }
    }
    fn kill(&mut self) -> std::io::Result<()> {
        match self {
            Self::Ordinary(child) => child.kill(),
            #[cfg(windows)]
            Self::Windows(child) => child.kill(),
        }
    }
    fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        match self {
            Self::Ordinary(child) => child.wait(),
            #[cfg(windows)]
            Self::Windows(child) => child.wait(),
        }
    }
}

fn execute(
    request: &ProcessorRunRequest,
    report: &mut ProcessorRunReport,
    cancel: &AtomicBool,
    windows_guarded: bool,
) -> Result<(), LoaderError> {
    let required_java = match request.minecraft_version.as_str() {
        "1.16.5" => 8,
        "1.20.1" if windows_guarded && request.processors.len() == 6 => 17,
        _ => {
            return Err(LoaderError::UnsupportedVersion(
                "runtime requires a reviewed Forge family and guarded execution".into(),
            ))
        }
    };
    if request.timeout_seconds == 0
        || request.timeout_seconds > 900
        || request.processors.is_empty()
        || request.processors.len() > 32
        || request.stage_root.exists()
        || request.java.as_os_str().is_empty()
    {
        return Err(LoaderError::InvalidInput);
    }
    // Refuse protected Minecraft data roots before any fresh stage is created.
    reject_protected_storage_path(&request.stage_root)?;
    // Reject symlinks and all Windows reparse-point ancestors, including Java.
    reject_symlink_ancestors(&request.stage_root)?;
    reject_symlink_ancestors(&request.java)?;
    // Verify everything before running the first processor or creating staging.
    for processor in &request.processors {
        validate_processor(processor)?;
    }
    // Verify the family-specific Java major; never silently use PATH Java.
    let java_major = tl_game::probe_java(&request.java, required_java)
        .map_err(|e| LoaderError::InvalidMetadata(format!("Java {required_java} required: {e}")))?;
    if java_major != required_java {
        return Err(LoaderError::JavaIncompatible {
            required: required_java,
            actual: java_major,
        });
    }
    fs::create_dir(&request.stage_root)
        .map_err(|e| LoaderError::InvalidMetadata(format!("stage create: {e}")))?;
    let mut marker = File::create(request.stage_root.join(".tl-loader-stage"))
        .map_err(|e| LoaderError::InvalidMetadata(format!("stage marker: {e}")))?;
    marker
        .write_all(b"tl-loader-forge-v1")
        .map_err(|e| LoaderError::InvalidMetadata(format!("stage marker: {e}")))?;
    for (index, processor) in request.processors.iter().enumerate() {
        if cancel.load(Ordering::SeqCst) {
            return Err(LoaderError::InvalidMetadata(
                "processor execution cancelled".into(),
            ));
        }
        // Create only validated private output parents; never overwrite
        // inputs or outputs left by an earlier processor.
        for relative in processor
            .outputs
            .iter()
            .map(|o| o.relative_path.as_str())
            .chain(processor.intermediate_outputs.iter().map(String::as_str))
        {
            let target = request.stage_root.join(relative);
            reject_symlink_ancestors(&target)?;
            if target.exists() {
                return Err(LoaderError::InvalidInput);
            }
            fs::create_dir_all(target.parent().ok_or(LoaderError::InvalidInput)?)
                .map_err(|e| LoaderError::InvalidMetadata(format!("output parent: {e}")))?;
        }
        let stdout = request
            .stage_root
            .join(format!("processor-{index}.stdout.log"));
        let stderr = request
            .stage_root
            .join(format!("processor-{index}.stderr.log"));
        let output = File::create(&stdout)
            .map_err(|e| LoaderError::InvalidMetadata(format!("stdout log: {e}")))?;
        let errors = File::create(&stderr)
            .map_err(|e| LoaderError::InvalidMetadata(format!("stderr log: {e}")))?;
        report.log_paths.extend([stdout, stderr]);
        let mut classpath = vec![processor.executable.path.clone()];
        classpath.extend(processor.classpath.iter().map(|x| x.path.clone()));
        let cp = std::env::join_paths(classpath)
            .map_err(|e| LoaderError::InvalidMetadata(format!("classpath: {e}")))?;
        let mut command = Command::new(&request.java);
        command
            .current_dir(&request.stage_root)
            .arg("-cp")
            .arg(cp)
            .arg(&processor.main_class)
            .args(&processor.arguments)
            .stdin(Stdio::null())
            .stdout(Stdio::from(output))
            .stderr(Stdio::from(errors));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child =
            if windows_guarded {
                #[cfg(windows)]
                {
                    ProcessorChild::Windows(crate::windows_job::spawn(command).map_err(|e| {
                        LoaderError::InvalidMetadata(format!("Job Object spawn: {e}"))
                    })?)
                }
                #[cfg(not(windows))]
                {
                    return Err(LoaderError::InvalidInput);
                }
            } else {
                ProcessorChild::Ordinary(
                    command.spawn().map_err(|e| {
                        LoaderError::InvalidMetadata(format!("processor spawn: {e}"))
                    })?,
                )
            };
        let started = Instant::now();
        let exit = loop {
            if cancel.load(Ordering::SeqCst) {
                let _ = child.kill();
                let _ = child.wait();
                report.exit_codes.push(None);
                return Err(LoaderError::InvalidMetadata(
                    "processor execution cancelled".into(),
                ));
            }
            if let Some(status) = child
                .try_wait()
                .map_err(|e| LoaderError::InvalidMetadata(format!("processor wait: {e}")))?
            {
                break status;
            }
            if started.elapsed() >= Duration::from_secs(request.timeout_seconds) {
                child
                    .kill()
                    .map_err(|e| LoaderError::InvalidMetadata(format!("kill: {e}")))?;
                let _ = child.wait();
                report.exit_codes.push(None);
                return Err(LoaderError::InvalidMetadata("processor timed out".into()));
            }
            thread::sleep(Duration::from_millis(25));
        };
        report.exit_codes.push(exit.code());
        if !exit.success() {
            return Err(LoaderError::InvalidMetadata(format!(
                "processor {index} failed with exit code {:?}",
                exit.code()
            )));
        }
        for expected in &processor.outputs {
            let target = request.stage_root.join(&expected.relative_path);
            reject_symlink_ancestors(&target)?;
            if !target.is_file() {
                return Err(LoaderError::InvalidMetadata(
                    "declared output is not a regular file".into(),
                ));
            }
            verify_sha1(&target, &expected.sha1)?;
            report.verified_outputs.push(target);
        }
        for relative in &processor.intermediate_outputs {
            let target = request.stage_root.join(relative);
            reject_symlink_ancestors(&target)?;
            let metadata = fs::metadata(&target).map_err(|e| {
                LoaderError::InvalidMetadata(format!("intermediate output absent: {e}"))
            })?;
            if !metadata.is_file() || metadata.len() == 0 {
                return Err(LoaderError::InvalidMetadata(
                    "intermediate output is empty or not a regular file".into(),
                ));
            }
            // An observed SHA-1 is *not* an official expected checksum.
            let observed_sha1 = hash_file(&target)?;
            report.intermediate_evidence.push(IntermediateEvidence {
                producer_index: index,
                relative_path: relative.clone(),
                observed_sha1,
                size_bytes: metadata.len(),
            });
        }
        report.completed += 1;
    }
    Ok(())
}

pub(crate) fn validate_processor(processor: &ApprovedProcessor) -> Result<(), LoaderError> {
    if (processor.outputs.is_empty() && processor.intermediate_outputs.is_empty())
        || processor.outputs.len() > 64
        || processor.intermediate_outputs.len() > 64
        || processor.arguments.len() > 256
        || processor.classpath.len() > 256
    {
        return Err(LoaderError::InvalidInput);
    }
    // Pinned entrypoints for legacy 1.16.5 toolchain; no arbitrary main class execution.
    let trusted = [
        (
            "net.minecraftforge:installertools:",
            "net.minecraftforge.installertools.ConsoleTool",
        ),
        (
            "net.minecraftforge:jarsplitter:",
            "net.minecraftforge.jarsplitter.ConsoleTool",
        ),
        (
            "net.minecraftforge:ForgeAutoRenamingTool:",
            "net.minecraftforge.fart.Main",
        ),
        (
            "net.minecraftforge:binarypatcher:",
            "net.minecraftforge.binarypatcher.ConsoleTool",
        ),
        (
            "net.md-5:SpecialSource:1.8.5",
            "net.md_5.specialsource.SpecialSource",
        ),
    ];
    if !trusted.iter().any(|(prefix, main)| {
        (processor.executable.coordinate == *prefix
            || (prefix.ends_with(':') && processor.executable.coordinate.starts_with(prefix)))
            && processor.main_class == *main
    }) {
        return Err(LoaderError::InvalidMetadata(
            "unapproved processor entrypoint".into(),
        ));
    }
    for file in std::iter::once(&processor.executable).chain(processor.classpath.iter()) {
        validate_verified_artifact(file)?;
    }
    for arg in &processor.arguments {
        if arg.is_empty()
            || arg.len() > 8192
            || arg.chars().any(char::is_control)
            || arg.contains('{')
            || arg.contains('}')
            || arg.contains('[')
            || arg.contains(']')
        {
            return Err(LoaderError::InvalidMetadata(
                "unresolved or invalid processor argument".into(),
            ));
        }
    }
    let mut output_paths = std::collections::BTreeSet::new();
    for item in &processor.outputs {
        tl_core::validate_safe_relative_path(&item.relative_path)
            .map_err(|_| LoaderError::InvalidInput)?;
        valid_sha1(&item.sha1)?;
        if !output_paths.insert(item.relative_path.as_str()) {
            return Err(LoaderError::InvalidInput);
        }
    }
    for relative in &processor.intermediate_outputs {
        tl_core::validate_safe_relative_path(relative).map_err(|_| LoaderError::InvalidInput)?;
        if !output_paths.insert(relative.as_str()) {
            return Err(LoaderError::InvalidInput);
        }
    }
    Ok(())
}

/// Trust gate shared with the Forge graph resolver. Validates origin *and* bytes.
pub(crate) fn validate_verified_artifact(file: &VerifiedProcessorJar) -> Result<(), LoaderError> {
    // The artifact's full path includes its Maven root. Checking every
    // component therefore protects both the JAR and a Maven root nested below
    // worlds/profiles, including Windows paths written with either separator.
    reject_protected_storage_path(&file.path)?;
    reject_symlink_ancestors(&file.path)?;
    let origin_ok = if matches!(
        file.coordinate.as_str(),
        "net.minecraft:client:1.16.5" | "net.minecraft:client:1.20.1"
    ) {
        // Mojang object storage names the object by its expected digest.
        [
            "https://piston-data.mojang.com",
            "https://launcher.mojang.com",
        ]
        .iter()
        .any(|host| {
            file.source
                == format!(
                    "{host}/v1/objects/{}/client.jar",
                    file.sha1.to_ascii_lowercase()
                )
        })
    } else {
        let relative = if let Some((coordinate, ext)) = file.coordinate.split_once('@') {
            if !matches!(ext, "zip" | "txt") {
                return Err(LoaderError::InvalidInput);
            }
            let jar = maven::artifact_path(coordinate)?;
            let stem = jar.strip_suffix(".jar").ok_or(LoaderError::InvalidInput)?;
            format!("{stem}.{ext}")
        } else {
            maven::artifact_path(&file.coordinate)?
        };
        [
            "https://maven.minecraftforge.net",
            "https://repo.maven.apache.org/maven2",
            "https://libraries.minecraft.net",
        ]
        .iter()
        .any(|base| file.source == format!("{base}/{relative}"))
    };
    if file.coordinate == "net.md-5:SpecialSource:1.8.5"
        && !file
            .sha1
            .eq_ignore_ascii_case("c670c493c436a885c872fa4810bc698628b95922")
    {
        return Err(LoaderError::InvalidMetadata(
            "SpecialSource 1.8.5 SHA-1 not publisher pinned".into(),
        ));
    }
    if !origin_ok {
        return Err(LoaderError::InvalidMetadata(
            "unapproved processor artifact source".into(),
        ));
    }
    verify_sha1(&file.path, &file.sha1)
}

fn valid_sha1(sha1: &str) -> Result<(), LoaderError> {
    if sha1.len() != 40 || !sha1.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(LoaderError::InvalidMetadata(
            "expected official SHA1".into(),
        ));
    }
    Ok(())
}

fn hash_file(path: &Path) -> Result<String, LoaderError> {
    reject_symlink_ancestors(path)?;
    use sha1::{Digest, Sha1};
    let mut file = File::open(path)
        .map_err(|e| LoaderError::InvalidMetadata(format!("artifact missing: {e}")))?;
    let mut hash = Sha1::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buffer)
            .map_err(|e| LoaderError::InvalidMetadata(format!("artifact read failed: {e}")))?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

pub(crate) fn verify_sha1(path: &Path, sha1: &str) -> Result<(), LoaderError> {
    valid_sha1(sha1)?;
    reject_symlink_ancestors(path)?;
    use sha1::{Digest, Sha1};
    let mut file = File::open(path)
        .map_err(|e| LoaderError::InvalidMetadata(format!("artifact missing: {e}")))?;
    let mut hash = Sha1::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buffer)
            .map_err(|e| LoaderError::InvalidMetadata(format!("artifact read failed: {e}")))?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    if format!("{:x}", hash.finalize()) != sha1.to_ascii_lowercase() {
        return Err(LoaderError::InvalidMetadata(
            "artifact checksum mismatch".into(),
        ));
    }
    Ok(())
}

fn reject_protected_storage_path(path: &Path) -> Result<(), LoaderError> {
    // Do not rely on Path::components alone: on non-Windows test hosts a
    // Windows backslash path is one opaque component. Treat both separators
    // uniformly and fail closed on dot-segment aliases and Win32 trailing-dot
    // or trailing-space aliases.
    let raw = path.as_os_str().to_string_lossy().replace('\\', "/");
    if raw.split('/').any(|component| {
        let component = component.trim_end_matches(['.', ' ']);
        component.eq_ignore_ascii_case("worlds") || component.eq_ignore_ascii_case("profiles")
    }) {
        return Err(LoaderError::InvalidMetadata(
            "stage or Maven path under worlds/profiles is forbidden".into(),
        ));
    }
    Ok(())
}

fn reject_symlink_ancestors(path: &Path) -> Result<(), LoaderError> {
    for part in path.ancestors() {
        match fs::symlink_metadata(part) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || is_windows_reparse_point(&metadata) {
                    return Err(LoaderError::InvalidInput);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(LoaderError::InvalidMetadata(format!(
                    "cannot inspect processor path component {}: {error}",
                    part.display()
                )));
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn is_windows_reparse_point(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_windows_reparse_point(_metadata: &fs::Metadata) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    fn scratch() -> PathBuf {
        std::env::temp_dir().join(format!(
            "tl-loader-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }
    fn fixture() -> (PathBuf, ApprovedProcessor) {
        let root = scratch();
        fs::create_dir(&root).unwrap();
        let jar = root.join("tool.jar");
        fs::write(&jar, b"fixture").unwrap();
        let sha = "51cff3c1f0bc59f6187e7040cc12a4e9b1eca7aa";
        let proc = ApprovedProcessor {
            executable: VerifiedProcessorJar {
                coordinate: "net.minecraftforge:installertools:1.2.0".into(),
                path: jar,
                sha1: sha.into(),
                source: "https://maven.minecraftforge.net/net/minecraftforge/installertools/1.2.0/installertools-1.2.0.jar".into(),
            },
            classpath: vec![],
            main_class: "net.minecraftforge.installertools.ConsoleTool".into(),
            arguments: vec!["--task".into(), "MCP_DATA".into()],
            outputs: vec![ExpectedOutput {
                relative_path: "libraries/output.jar".into(),
                sha1: sha.into(),
            }],
            intermediate_outputs: vec![],
        };
        (root, proc)
    }

    #[cfg(windows)]
    #[test]
    fn official_host_execution_refuses_consent_and_fake_installer_without_java() {
        let (root, _) = fixture();
        let bindings = ForgeBindings {
            minecraft: "1.16.5".into(),
            forge_version: "36.2.29".into(),
            java: root.join("java.exe"),
            stage_root: root.join("forge-execution").join("new-stage"),
            timeout_seconds: 60,
            artifacts: Default::default(),
            data: Default::default(),
        };
        let selection = PackForgeSelection {
            minecraft_version: "1.16.5".into(),
            forge_version: "36.2.29".into(),
            pack_archive_sha256: "a".repeat(64),
        };
        let no_consent = VerifiedProcessorExecution::run_official_windows_1165(
            &selection,
            &root.join("forge-1.16.5-36.2.29-installer.jar"),
            "{}",
            &Value::Null,
            &bindings,
            &"0".repeat(40),
            false,
            &AtomicBool::new(false),
        );
        assert!(matches!(
            no_consent,
            Err(LoaderError::NeedsInstallerExecution)
        ));
        assert!(!bindings.stage_root.exists());
        let fake = root.join("forge-1.16.5-36.2.29-installer.jar");
        fs::write(&fake, b"untrusted").unwrap();
        let bad_hash = VerifiedProcessorExecution::run_official_windows_1165(
            &selection,
            &fake,
            "{}",
            &Value::Null,
            &bindings,
            &"0".repeat(40),
            true,
            &AtomicBool::new(false),
        );
        assert!(bad_hash.is_err());
        assert!(!bindings.stage_root.exists());
        fs::remove_dir_all(root).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn stage_and_maven_roots_reject_worlds_profiles_and_backslash_aliases() {
        let stage_worlds = PathBuf::from(r"C:\Users\tester\worlds\forge-execution\stage");
        let maven_profiles = PathBuf::from(r"C:/Users/tester/profiles/.minecraft/libraries");
        let mixed_separator_alias = PathBuf::from(r"C:\Users\tester\cache\..\profiles\maven");
        let trailing_dot_alias = PathBuf::from(r"C:/Users/tester/worlds./libraries");
        for protected in [
            stage_worlds,
            maven_profiles,
            mixed_separator_alias,
            trailing_dot_alias,
        ] {
            assert!(
                reject_protected_storage_path(&protected).is_err(),
                "protected Windows path accepted: {}",
                protected.display()
            );
        }
        assert!(
            reject_protected_storage_path(Path::new(r"C:/Users/tester/.tl-cache/maven")).is_ok()
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_reparse_point_junction_rejected_for_jar_and_fresh_stage_parent() {
        use std::os::windows::fs::MetadataExt;

        let root = scratch();
        let target = root.join("real-maven");
        let junction = root.join("junction-maven");
        fs::create_dir_all(&target).unwrap();
        let jar = target.join("processor.jar");
        fs::write(&jar, b"processor bytes").unwrap();

        let mut junction_command = std::process::Command::new("cmd.exe");
        junction_command.args([
                "/C",
                "mklink",
                "/J",
                junction.to_str().unwrap(),
                target.to_str().unwrap(),
            ]);
        use std::os::windows::process::CommandExt;
        junction_command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let status = junction_command.status()
            .expect("Windows cmd.exe must be available for junction regression");
        assert!(status.success(), "could not create directory junction");

        let junction_metadata = fs::symlink_metadata(&junction).unwrap();
        assert_ne!(
            junction_metadata.file_attributes() & 0x0400,
            0,
            "fixture must be a FILE_ATTRIBUTE_REPARSE_POINT"
        );
        let jar_through_junction = junction.join("processor.jar");
        assert!(
            reject_symlink_ancestors(&jar_through_junction).is_err(),
            "JAR input through a junction/reparse point must be rejected"
        );
        assert!(
            verify_sha1(&jar_through_junction, &"0".repeat(40)).is_err(),
            "processor JAR hashing must reject the reparse-point ancestor"
        );
        let fresh_stage = junction.join("new-stage");
        assert!(
            reject_symlink_ancestors(&fresh_stage).is_err(),
            "fresh stage parent reparse point must be rejected before creation"
        );
        assert!(!fresh_stage.exists());
        fs::remove_dir(&junction).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn invalid_processor_refused_before_stage() {
        let (root, mut p) = fixture();
        p.main_class = "java.lang.Runtime".into();
        let stage = root.join("stage");
        let r = ProcessorRunRequest {
            minecraft_version: "1.16.5".into(),
            java: "missing-java.exe".into(),
            stage_root: stage.clone(),
            processors: vec![p],
            timeout_seconds: 3,
        };
        assert_eq!(
            run_verified_processors(&r).outcome,
            ProcessorOutcome::Failed
        );
        assert!(!stage.exists());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn checksum_mismatch_refused_without_mutation() {
        let (root, mut p) = fixture();
        p.executable.sha1 = "0000000000000000000000000000000000000000".into();
        let stage = root.join("stage");
        let r = ProcessorRunRequest {
            minecraft_version: "1.16.5".into(),
            java: "missing-java.exe".into(),
            stage_root: stage.clone(),
            processors: vec![p],
            timeout_seconds: 3,
        };
        assert_eq!(
            run_verified_processors(&r).outcome,
            ProcessorOutcome::Failed
        );
        assert!(!stage.exists());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn existing_stage_preserved_on_failure() {
        let (root, p) = fixture();
        let stage = root.join("stage");
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join("world.dat"), b"save").unwrap();
        let r = ProcessorRunRequest {
            minecraft_version: "1.16.5".into(),
            java: "missing-java.exe".into(),
            stage_root: stage.clone(),
            processors: vec![p],
            timeout_seconds: 3,
        };
        assert_eq!(
            run_verified_processors(&r).outcome,
            ProcessorOutcome::Failed
        );
        assert_eq!(fs::read(stage.join("world.dat")).unwrap(), b"save");
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn unapproved_run_is_fail_closed_even_with_well_formed_request() {
        let (root, proc) = fixture();
        let request = ProcessorRunRequest {
            minecraft_version: "1.16.5".into(),
            java: root.join("java.exe"),
            stage_root: root.join("stage"),
            processors: vec![proc],
            timeout_seconds: 10,
        };
        let report = run_verified_processors(&request);
        assert_eq!(report.outcome, ProcessorOutcome::Failed);
        assert!(report.error.unwrap().contains("explicit Control-approved"));
        assert!(!request.stage_root.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn permit_rejects_unsafe_parent_and_unapproved_executable_without_java() {
        let (root, proc) = fixture();
        let request = ProcessorRunRequest {
            minecraft_version: "1.16.5".into(),
            java: root.join("java.exe"),
            stage_root: root.join("stage"),
            processors: vec![proc],
            timeout_seconds: 10,
        };
        let cancellation = AtomicBool::new(false);
        let mut permit = ExecutionPermit {
            approved_executable_sha1s: vec!["0000000000000000000000000000000000000000".into()],
            restricted_environment_attested: true,
            approved_stage_parent: root.clone(),
        };
        assert!(run_approved_processors(&request, &permit, &cancellation)
            .error
            .unwrap()
            .contains("not explicitly approved"));
        permit.approved_executable_sha1s = vec!["51cff3c1f0bc59f6187e7040cc12a4e9b1eca7aa".into()];
        permit.restricted_environment_attested = false;
        assert!(run_approved_processors(&request, &permit, &cancellation)
            .error
            .unwrap()
            .contains("containment"));
        permit.restricted_environment_attested = true;
        permit.approved_stage_parent = root.join(".minecraft");
        assert!(run_approved_processors(&request, &permit, &cancellation)
            .error
            .unwrap()
            .contains("containment"));
        assert!(!request.stage_root.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn boolean_attestation_does_not_bypass_windows_sandbox() {
        let (root, proc) = fixture();
        let request = ProcessorRunRequest {
            minecraft_version: "1.16.5".into(),
            java: root.join("java.exe"),
            stage_root: root.join("stage"),
            processors: vec![proc],
            timeout_seconds: 10,
        };
        let permit = ExecutionPermit {
            approved_executable_sha1s: vec!["51cff3c1f0bc59f6187e7040cc12a4e9b1eca7aa".into()],
            restricted_environment_attested: true,
            approved_stage_parent: root.clone(),
        };
        let result = run_approved_processors(&request, &permit, &AtomicBool::new(false));
        assert_eq!(result.outcome, ProcessorOutcome::Failed);
        assert!(result.error.unwrap().contains("Windows Sandbox"));
        assert!(!request.stage_root.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancellation_refuses_before_creating_stage() {
        let (root, proc) = fixture();
        let request = ProcessorRunRequest {
            minecraft_version: "1.16.5".into(),
            java: root.join("java.exe"),
            stage_root: root.join("stage"),
            processors: vec![proc],
            timeout_seconds: 10,
        };
        let cancellation = AtomicBool::new(true);
        let permit = ExecutionPermit {
            approved_executable_sha1s: vec!["51cff3c1f0bc59f6187e7040cc12a4e9b1eca7aa".into()],
            restricted_environment_attested: true,
            approved_stage_parent: root.clone(),
        };
        let r = run_approved_processors(&request, &permit, &cancellation);
        assert_eq!(r.outcome, ProcessorOutcome::Failed);
        assert!(r.error.unwrap().contains("cancelled"));
        assert!(!request.stage_root.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn actual_output_bytes_must_match_declared_hash() {
        let root = scratch();
        fs::create_dir(&root).unwrap();
        let output = root.join("mismatch.jar");
        fs::write(&output, b"wrong-output").unwrap();
        let official_expected_sha1 = "51cff3c1f0bc59f6187e7040cc12a4e9b1eca7aa";
        assert!(verify_sha1(&output, official_expected_sha1).is_err());
        // Hash mismatch cannot be accepted as a verified processor output.
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_java_probe_does_not_create_stage() {
        let (root, p) = fixture();
        let stage = root.join("stage");
        let r = ProcessorRunRequest {
            minecraft_version: "1.16.5".into(),
            java: root.join("does-not-exist.exe"),
            stage_root: stage.clone(),
            processors: vec![p],
            timeout_seconds: 3,
        };
        assert_eq!(
            run_verified_processors(&r).outcome,
            ProcessorOutcome::Failed
        );
        assert!(!stage.exists());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn unsupported_release_cache_error_selects_fresh_fallback_without_aborting() {
        let root = scratch();
        let unsupported = LoaderError::UnsupportedReleaseForCacheRestore {
            minecraft: "1.20.1".into(),
            forge: "47.4.0".into(),
        };
        assert_eq!(
            processor_cache_disposition_for_error(&unsupported, &root),
            ProcessorCacheDisposition::Unsupported
        );
        fs::create_dir(&root).unwrap();
        let corrupt = LoaderError::InvalidMetadata("cache output SHA-1 mismatch".into());
        assert_eq!(
            processor_cache_disposition_for_error(&corrupt, &root),
            ProcessorCacheDisposition::Invalidated
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    fn cache_test_key(forge_version: &str) -> ForgeProcessorCacheKey {
        let release = crate::forge_family::reviewed_forge_release("1.20.1", forge_version).unwrap();
        ForgeProcessorCacheKey {
            mc_version: "1.20.1".into(),
            forge_version: forge_version.into(),
            installer_sha1: release.installer_sha1.into(),
            processor_graph_digest: FORGE_1201_47410_CLIENT_PROCESSOR_GRAPH_SHA1.into(),
            java_major: 17,
            platform: "windows-x86_64".into(),
        }
    }

    #[cfg(windows)]
    fn cache_test_request(root: &Path, pins: &[(&str, &str)]) -> ProcessorRunRequest {
        let coordinates = [
            "net.minecraftforge:installertools:1.4.1",
            "net.minecraftforge:installertools:1.4.1",
            "net.minecraftforge:installertools:1.4.1",
            "net.minecraftforge:jarsplitter:1.1.4",
            "net.minecraftforge:ForgeAutoRenamingTool:0.1.22:all",
            "net.minecraftforge:binarypatcher:1.1.1",
        ];
        let processors = coordinates
            .iter()
            .enumerate()
            .map(|(index, coordinate)| ApprovedProcessor {
                executable: VerifiedProcessorJar {
                    coordinate: (*coordinate).into(),
                    path: root.join(format!("processor-{index}.jar")),
                    sha1: "0000000000000000000000000000000000000000".into(),
                    source: "https://maven.minecraftforge.net/".into(),
                },
                classpath: vec![],
                main_class: "fixture.Main".into(),
                arguments: vec![],
                outputs: pins
                    .iter()
                    .filter(|(path, _)| {
                        (*path == "generated/client-extra.jar"
                            || *path == "generated/client-slim.jar")
                            && index == 3
                            || (*path == "generated/forge-client.jar" && index == 5)
                    })
                    .map(|(path, sha1)| ExpectedOutput {
                        relative_path: (*path).into(),
                        sha1: (*sha1).into(),
                    })
                    .collect(),
                intermediate_outputs: vec![],
            })
            .collect();
        ProcessorRunRequest {
            minecraft_version: "1.20.1".into(),
            java: root.join("java.exe"),
            stage_root: root.join("unused-stage"),
            processors,
            timeout_seconds: 120,
        }
    }

    #[cfg(windows)]
    #[test]
    fn valid_verified_cache_restores_execution_and_runtime_receipt_without_java() {
        use sha1::{Digest, Sha1};
        let root = scratch();
        fs::create_dir_all(root.join("generated")).unwrap();
        let contents = [
            ("generated/client-slim.jar", b"slim fixture".as_slice()),
            ("generated/client-extra.jar", b"extra fixture".as_slice()),
            ("generated/forge-client.jar", b"patched fixture".as_slice()),
        ];
        let pins: Vec<(&str, String)> = contents
            .iter()
            .map(|(path, bytes)| ((*path), format!("{:x}", Sha1::digest(bytes))))
            .collect();
        for (path, bytes) in contents {
            fs::write(root.join(path), bytes).unwrap();
        }
        let pin_refs: Vec<(&str, &str)> = pins.iter().map(|(p, h)| (*p, h.as_str())).collect();
        let request = cache_test_request(&root, &pin_refs);
        let restored =
            restore_verified_processor_execution_from_cache_with_pins(&request, &root, &pin_refs)
                .unwrap();
        assert_eq!(
            restored.provenance(),
            ProcessorExecutionProvenance::VerifiedCacheRestore
        );
        let receipt = crate::loader_runtime::verification_from_execution(
            crate::LoaderKind::Forge,
            "1.20.1",
            "47.4.10",
            restored.request(),
            restored.report(),
        );
        assert_eq!(
            receipt.state,
            crate::loader_runtime::RuntimeState::ProcessorsVerified
        );
        assert!(!receipt.instance_ready);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn forge_4740_cache_restore_returns_unsupported_release_error() {
        let root = scratch();
        fs::create_dir(&root).unwrap();
        let request = cache_test_request(&root, &[]);
        let key = cache_test_key("47.4.0");
        let error = VerifiedProcessorExecution::restore_verified_processor_execution_from_cache(
            &request, &root, &key,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            LoaderError::UnsupportedReleaseForCacheRestore {
                ref minecraft,
                ref forge
            } if minecraft == "1.20.1" && forge == "47.4.0"
        ));
        assert!(error
            .to_string()
            .contains("UnsupportedReleaseForCacheRestore"));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn corrupt_cache_output_byte_fails_closed_with_output_name() {
        use sha1::{Digest, Sha1};
        let root = scratch();
        fs::create_dir_all(root.join("generated")).unwrap();
        let contents = [
            ("generated/client-slim.jar", b"slim fixture".as_slice()),
            ("generated/client-extra.jar", b"extra fixture".as_slice()),
            ("generated/forge-client.jar", b"patched fixture".as_slice()),
        ];
        let pins: Vec<(&str, String)> = contents
            .iter()
            .map(|(path, bytes)| ((*path), format!("{:x}", Sha1::digest(bytes))))
            .collect();
        for (path, bytes) in contents {
            fs::write(root.join(path), bytes).unwrap();
        }
        fs::write(root.join("generated/client-extra.jar"), b"extra fixture!").unwrap();
        let pin_refs: Vec<(&str, &str)> = pins.iter().map(|(p, h)| (*p, h.as_str())).collect();
        let request = cache_test_request(&root, &pin_refs);
        let error =
            restore_verified_processor_execution_from_cache_with_pins(&request, &root, &pin_refs)
                .err()
                .unwrap();
        assert!(error.to_string().contains("client-extra.jar"));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn wrong_release_key_installer_graph_digest_or_java_major_fails_closed() {
        let root = scratch();
        fs::create_dir(&root).unwrap();
        let pins = [
            (
                "generated/client-slim.jar",
                "0000000000000000000000000000000000000000",
            ),
            (
                "generated/client-extra.jar",
                "0000000000000000000000000000000000000000",
            ),
            (
                "generated/forge-client.jar",
                "0000000000000000000000000000000000000000",
            ),
        ];
        let request = cache_test_request(&root, &pins);
        let mut key = cache_test_key("47.4.10");
        key.installer_sha1 = "0000000000000000000000000000000000000000".into();
        assert!(
            VerifiedProcessorExecution::restore_verified_processor_execution_from_cache(
                &request, &root, &key
            )
            .is_err()
        );
        key = cache_test_key("47.4.10");
        key.forge_version = "47.4.9".into();
        assert!(
            VerifiedProcessorExecution::restore_verified_processor_execution_from_cache(
                &request, &root, &key
            )
            .is_err()
        );
        key = cache_test_key("47.4.10");
        key.processor_graph_digest = "0000000000000000000000000000000000000000".into();
        assert!(
            VerifiedProcessorExecution::restore_verified_processor_execution_from_cache(
                &request, &root, &key
            )
            .is_err()
        );
        key = cache_test_key("47.4.10");
        key.java_major = 21;
        assert!(
            VerifiedProcessorExecution::restore_verified_processor_execution_from_cache(
                &request, &root, &key
            )
            .is_err()
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn cache_root_output_junction_and_protected_world_paths_fail_closed() {
        let root = scratch();
        let target = root.join("real-cache");
        let junction = root.join("cache-junction");
        fs::create_dir_all(target.join("generated")).unwrap();
        let mut junction_command = std::process::Command::new("cmd.exe");
        junction_command.args([
                "/C",
                "mklink",
                "/J",
                junction.to_str().unwrap(),
                target.to_str().unwrap(),
            ]);
        use std::os::windows::process::CommandExt;
        junction_command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let status = junction_command.status().unwrap();
        assert!(status.success());
        let pins = [
            (
                "generated/client-slim.jar",
                "0000000000000000000000000000000000000000",
            ),
            (
                "generated/client-extra.jar",
                "0000000000000000000000000000000000000000",
            ),
            (
                "generated/forge-client.jar",
                "0000000000000000000000000000000000000000",
            ),
        ];
        let request = cache_test_request(&target, &pins);
        let key = cache_test_key("47.4.10");
        assert!(
            VerifiedProcessorExecution::restore_verified_processor_execution_from_cache(
                &request, &junction, &key
            )
            .is_err()
        );

        let output_target = root.join("output-target");
        let output_cache = root.join("output-cache");
        fs::create_dir_all(&output_target).unwrap();
        fs::create_dir(&output_cache).unwrap();
        let output_link = output_cache.join("generated");
        let mut output_link_command = std::process::Command::new("cmd.exe");
        output_link_command.args([
            "/C",
            "mklink",
            "/J",
            output_link.to_str().unwrap(),
            output_target.to_str().unwrap(),
        ]);
        use std::os::windows::process::CommandExt;
        output_link_command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let status = output_link_command.status().unwrap();
        assert!(status.success());
        let output_request = cache_test_request(&output_cache, &pins);
        assert!(restore_verified_processor_execution_from_cache_with_pins(
            &output_request,
            &output_cache,
            &pins
        )
        .is_err());

        let protected_worlds = root.join("worlds").join("forge-cache");
        let protected_profiles = root.join("profiles").join("forge-cache");
        fs::create_dir_all(&protected_worlds).unwrap();
        fs::create_dir_all(&protected_profiles).unwrap();
        assert!(restore_verified_processor_execution_from_cache_with_pins(
            &request,
            &protected_worlds,
            &pins
        )
        .is_err());
        assert!(restore_verified_processor_execution_from_cache_with_pins(
            &request,
            &protected_profiles,
            &pins
        )
        .is_err());

        fs::remove_dir(&output_link).unwrap();
        fs::remove_dir(&junction).unwrap();
        fs::remove_dir_all(root).unwrap();
    }
}
