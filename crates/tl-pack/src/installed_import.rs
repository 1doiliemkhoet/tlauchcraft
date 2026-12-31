//! Import an ALREADY installed CurseForge app profile without a CurseForge API key.
//! Only an explicitly selected LAN add-on may require a separate download.
//! Only links manifest IDs with the local CurseForge minecraftinstance.json.
//! Local SHA-1/SHA-256 snapshots prove copy integrity, NOT upstream authenticity.
//! Never reads or copies saves; never alters the source profile.
use crate::{
    curseforge::safe_mod_file_name, staged_receipt::VerifiedModReceipt, PackMetadata, PackSource,
};
use serde::Deserialize;
use sha1::{Digest as _, Sha1};
use sha2::Sha256;
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Mutex,
    },
};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

const MAX_MOD_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const MAX_PROFILE_META_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LocalAddon {
    #[serde(rename = "addonID", alias = "addonId")]
    addon_id: u64,
    #[serde(default)]
    file_name_on_disk: Option<String>,
    installed_file: Option<LocalInstalledFile>,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LocalInstalledFile {
    id: u64,
    // CurseForge's minecraftinstance.json stores the *actual on-disk* JAR
    // name inside installedFile.fileNameOnDisk. fileName is not guaranteed
    // to be present and must only be a compatibility fallback.
    #[serde(default, alias = "FileNameOnDisk")]
    file_name_on_disk: Option<String>,
    #[serde(default)]
    file_name: Option<String>,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LocalProfile {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    game_version: Option<String>,
    #[serde(default)]
    installed_addons: Vec<LocalAddon>,
    #[serde(default)]
    base_mod_loader: Option<LocalLoader>,
}
#[derive(Debug, Clone, Deserialize)]
struct LocalLoader {
    name: String,
}

#[cfg(windows)]
fn is_import_reparse_point(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    metadata.file_attributes() & 0x0400 != 0
}
#[cfg(not(windows))]
fn is_import_reparse_point(_metadata: &fs::Metadata) -> bool {
    false
}

fn no_symlink_ancestors(path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err("Import path must be absolute".into());
    }
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata)
                if metadata.file_type().is_symlink() || is_import_reparse_point(&metadata) =>
            {
                return Err(format!(
                    "Unsafe link/reparse point inside imported profile or private staging at: {}",
                    ancestor.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(())
}

type MatchedMod = (u64, u64, bool, String);

fn local_disk_name(addon: &LocalAddon) -> Result<&str, String> {
    let installed = addon.installed_file.as_ref().ok_or_else(|| {
        format!(
            "CurseForge addon {} has no installedFile metadata",
            addon.addon_id
        )
    })?;
    installed
        .file_name_on_disk
        .as_deref()
        .filter(|name| !name.is_empty())
        .or(addon
            .file_name_on_disk
            .as_deref()
            .filter(|name| !name.is_empty()))
        .or(installed
            .file_name
            .as_deref()
            .filter(|name| !name.is_empty()))
        .ok_or_else(|| {
            format!(
                "CurseForge addon {} has no installed filename",
                addon.addon_id
            )
        })
}

fn read_profile_metadata(root: &Path) -> Result<LocalProfile, String> {
    let metadata_path = root.join("minecraftinstance.json");
    no_symlink_ancestors(&metadata_path)?;
    let info = fs::symlink_metadata(&metadata_path).map_err(|_| {
        "CurseForge minecraftinstance.json missing; choose the installed instance folder"
    })?;
    if !info.file_type().is_file() || info.len() == 0 || info.len() > MAX_PROFILE_META_BYTES {
        return Err("CurseForge profile metadata missing/oversized".into());
    }
    let raw = fs::read(&metadata_path).map_err(|e| e.to_string())?;
    serde_json::from_slice(&raw).map_err(|e| format!("CurseForge profile metadata invalid: {e}"))
}

fn checked_names(local: &LocalProfile, manifest: &PackMetadata) -> Result<Vec<MatchedMod>, String> {
    if manifest.source != PackSource::CurseforgeZip
        || manifest.loader.kind != "forge"
        || manifest.loader.version.as_deref().is_none_or(str::is_empty)
        || manifest.files.is_empty()
        || manifest.files.len() > 4096
    {
        return Err("A CurseForge Forge ZIP with mod IDs is required for local import".into());
    }
    // CurseForge's own profile metadata is not signed. Use it only for file ID
    // reconciliation and bind actual SHA-1/SHA-256 independently on disk.
    if let Some(loader) = &local.base_mod_loader {
        let version = manifest.loader.version.as_deref().unwrap_or_default();
        if !loader.name.to_ascii_lowercase().contains("forge") || !loader.name.ends_with(version) {
            return Err("Installed CurseForge profile selects a different Forge loader".into());
        }
    }
    if let Some(game_version) = local.game_version.as_deref() {
        if game_version != manifest.game_version {
            return Err(format!(
                "CurseForge profile Minecraft {game_version} does not match selected pack {}",
                manifest.game_version
            ));
        }
    }
    let wanted: HashSet<u64> = manifest.files.iter().filter_map(|f| f.project_id).collect();
    let mut map = BTreeMap::new();
    for (index, addon) in local.installed_addons.iter().enumerate() {
        let id = addon.addon_id;
        if id == 0 {
            return Err(format!(
                "CurseForge installedAddons[{index}] has an invalid project ID (0)"
            ));
        }
        let name = local_disk_name(addon)?;
        // CurseForge installedAddons may include the *modpack project itself*
        // (e.g. 590644: Rustic Waters II 1.16-1.16.zip). It is not a mod JAR;
        // exclude this record only if it is not referenced by manifest.files.
        // Never silently skip an unknown extra JAR.
        if name.to_ascii_lowercase().ends_with(".zip") && !wanted.contains(&id) {
            continue;
        }
        let installed = addon
            .installed_file
            .as_ref()
            .ok_or_else(|| format!("CurseForge addon {id} has no installedFile metadata"))?;
        if installed.id == 0 {
            return Err(format!("CurseForge addon {id} has an invalid file ID (0)"));
        }
        if !safe_mod_file_name(name) {
            return Err(format!(
                "CurseForge addon {id} file {name:?} is not a safe JAR filename"
            ));
        }
        if let Some((previous_file_id, previous_name)) = map.get(&id) {
            return Err(format!(
                "CurseForge installedAddons contains duplicate project ID {id}: file {previous_file_id} ({previous_name}) and file {} ({name})",
                installed.id
            ));
        }
        map.insert(id, (installed.id, name.to_owned()));
    }
    let mut names = HashSet::new();
    let mut matched = Vec::new();
    for file in &manifest.files {
        let id = file.project_id.ok_or("manifest project ID absent")?;
        let file_id = file.file_id.ok_or("manifest file ID absent")?;
        let (installed_id, name) = map
            .remove(&id)
            .ok_or_else(|| format!("missing local CurseForge addon ID {id}"))?;
        if installed_id != file_id {
            return Err(format!(
                "CurseForge local addon {id} uses file {installed_id}, ZIP requires {file_id}"
            ));
        }
        if !names.insert(name.to_ascii_lowercase()) {
            return Err("duplicate local mod filename on Windows".into());
        }
        matched.push((id, file_id, file.required, name));
    }
    if !map.is_empty() {
        return Err("Installed profile has additional addons not declared by ZIP; import exact profile only".into());
    }
    Ok(matched)
}

/// A folder-only import needs no user-provided ZIP or provider API key.
/// We create a temporary local *snapshot* manifest/archive only to reuse
/// the proven Forge staging/publish audit, never to imply upstream trust.
/// It includes only a strict allowlist of pack assets, NOT saves, worlds,
/// logs, user identity, caches or the actual mods (which are rehashed
/// separately by stage_installed_curseforge).
pub fn snapshot_installed_folder(
    installed_profile: &Path,
    private_snapshot: &Path,
    cancelled: &AtomicBool,
) -> Result<PackMetadata, String> {
    snapshot_installed_folder_with_progress(
        installed_profile,
        private_snapshot,
        cancelled,
        |_, _, _| {},
    )
}

/// Report only genuine completed file/directory counts, never estimated bytes or percentages.
/// The callback is invoked on the worker thread, and must not mutate the source profile.
pub fn snapshot_installed_folder_with_progress<F: FnMut(&'static str, usize, usize)>(
    installed_profile: &Path,
    private_snapshot: &Path,
    cancelled: &AtomicBool,
    progress: F,
) -> Result<PackMetadata, String> {
    snapshot_installed_folder_with_lan_addon(
        installed_profile,
        private_snapshot,
        cancelled,
        false,
        progress,
    )
}

/// Optional add-on is inserted into the private source snapshot only. It is
/// subsequently verified as an archive override by the Forge publisher.
pub fn snapshot_installed_folder_with_lan_addon<F: FnMut(&'static str, usize, usize)>(
    installed_profile: &Path,
    private_snapshot: &Path,
    cancelled: &AtomicBool,
    lan_properties: bool,
    progress: F,
) -> Result<PackMetadata, String> {
    snapshot_installed_folder_with_addons(
        installed_profile,
        private_snapshot,
        cancelled,
        lan_properties,
        false,
        progress,
    )
}

pub fn snapshot_installed_folder_with_addons<F: FnMut(&'static str, usize, usize)>(
    installed_profile: &Path,
    private_snapshot: &Path,
    cancelled: &AtomicBool,
    lan_properties: bool,
    custom_skin: bool,
    mut progress: F,
) -> Result<PackMetadata, String> {
    let root = fs::canonicalize(installed_profile)
        .map_err(|e| format!("Could not resolve installed CurseForge profile folder: {e}"))?;
    no_symlink_ancestors(&root)?;
    if !root.is_dir() || !private_snapshot.is_absolute() || private_snapshot.exists() {
        return Err(
            "Installed profile must be a directory and private snapshot must be new".into(),
        );
    }
    no_symlink_ancestors(private_snapshot)?;
    if private_snapshot.starts_with(&root) || root.starts_with(private_snapshot) {
        return Err("Cannot create a private snapshot inside the CurseForge source profile".into());
    }
    let local = read_profile_metadata(&root)?;
    let game = local
        .game_version
        .as_deref()
        .filter(|v| {
            !v.is_empty()
                && v.len() <= 40
                && v.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-' || c == b'_')
        })
        .ok_or("Installed CurseForge profile has invalid/missing gameVersion")?;
    let loader = local
        .base_mod_loader
        .as_ref()
        .ok_or("Installed CurseForge profile lacks baseModLoader.name")?;
    let (loader_kind, loader_version) = loader
        .name
        .split_once('-')
        .ok_or("Invalid baseModLoader.name: expected loader-version")?;
    if loader_kind != "forge"
        || loader_version.is_empty()
        || loader_version.len() > 40
        || !loader_version
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-')
    {
        return Err(format!(
            "Installed profile loader {:?} has no supported Forge version adapter",
            loader.name
        ));
    }
    let name = local
        .name
        .as_deref()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| root.file_name().and_then(|v| v.to_str()))
        .ok_or("Installed profile name not found")?;
    if name.len() > 160 || name.chars().any(char::is_control) {
        return Err("Installed profile name is too long/unsafe".into());
    }
    let mod_dir = root.join("mods");
    no_symlink_ancestors(&mod_dir)?;
    if !fs::symlink_metadata(&mod_dir).is_ok_and(|m| m.file_type().is_dir()) {
        return Err("Installed profile mods/ folder missing".into());
    }
    let mut files = Vec::new();
    let mut seen_projects = HashSet::new();
    let mut seen_names = HashSet::new();
    let total_addons = local.installed_addons.len();
    progress("local_import.hashing_mods", 0, total_addons);
    for (index, addon) in local.installed_addons.iter().enumerate() {
        let filename = local_disk_name(addon)?;
        if filename.to_ascii_lowercase().ends_with(".zip") {
            // Pack self-entry is metadata about its original download.
            // The archive itself is neither downloaded nor installed as a JAR.
            continue;
        }
        if addon.addon_id == 0 || !safe_mod_file_name(filename) {
            return Err(format!(
                "CurseForge addon {} contains an unsupported/unsafe mod filename {:?}",
                addon.addon_id, filename
            ));
        }
        let installed = addon
            .installed_file
            .as_ref()
            .ok_or("Installed addon missing file metadata")?;
        if installed.id == 0
            || !seen_projects.insert(addon.addon_id)
            || !seen_names.insert(filename.to_ascii_lowercase())
        {
            return Err(format!(
                "Duplicate/missing installed CurseForge addon/file ID or filename: {} ({filename})",
                addon.addon_id
            ));
        }
        let source = mod_dir.join(filename);
        validate_local_mod_metadata(&source)?;
        if index % 8 == 0 {
            progress("local_import.hashing_mods", index + 1, total_addons);
        }
        files.push(serde_json::json!({
            "projectID": addon.addon_id,
            "fileID": installed.id,
            "required": true,
        }));
    }
    progress("local_import.hashing_mods", total_addons, total_addons);
    if files.is_empty() || files.len() > 4096 {
        return Err("Installed profile has no supported JAR addons or exceeds limit".into());
    }
    // Preflight the actual local JAR directory, including any manually placed
    // untracked mod. No silent omission and no reliance on CurseForge API.
    for entry in fs::read_dir(&mod_dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        if kind.is_symlink() || (!kind.is_file() && !kind.is_dir()) {
            return Err("Installed mods directory contains a link/special entry".into());
        }
        if kind.is_file() {
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| "Invalid installed mod Unicode filename")?;
            if name.to_ascii_lowercase().ends_with(".jar")
                && !seen_names.contains(&name.to_ascii_lowercase())
            {
                return Err(format!("Untracked JAR in installed profile: {name}"));
            }
        }
    }
    let lan_addon = if lan_properties {
        if !crate::lan_compat::supports(game, loader_kind, loader_version) {
            return Err(
                "LAN Properties opt-in currently supports Forge 1.20.1/47.4.0 and 47.4.10 only"
                    .into(),
            );
        }
        if seen_names
            .iter()
            .any(|name| crate::lan_compat::possible_conflict(name))
        {
            return Err("Possible existing LAN mod; import without adding a duplicate".into());
        }
        progress("local_import.verifying_lan_addon", 0, 1);
        let bytes = crate::lan_compat::download(cancelled)?;
        progress("local_import.verifying_lan_addon", 1, 1);
        Some(bytes)
    } else {
        None
    };
    let skin_addon = if custom_skin {
        let spec = crate::skin_compat::candidate(game, loader_kind)
            .ok_or("Custom Skin currently supports Forge 1.16.5 and 1.20.1")?;
        if seen_names
            .iter()
            .any(|name| crate::skin_compat::possible_conflict(name))
        {
            return Err("Possible existing skin provider; refusing duplicate skin mods".into());
        }
        if let Some(reason) = seen_names
            .iter()
            .find_map(|name| crate::skin_compat::known_incompatible_mod(name))
        {
            return Err(reason.into());
        }
        progress("local_import.verifying_skin_addon", 0, 1);
        let bytes = crate::skin_compat::download(game, loader_kind, cancelled)?;
        progress("local_import.verifying_skin_addon", 1, 1);
        Some((spec, bytes))
    } else {
        None
    };
    let manifest = serde_json::json!({
        "manifestType": "minecraftModpack",
        "manifestVersion": 1,
        "name": name,
        "minecraft": {
            "version": game,
            "modLoaders": [{"id": loader.name, "primary": true}]
        },
        "files": files,
        "overrides": "overrides"
    });
    // Only known pack content is copied. The source's saved worlds, user
    // account information, screenshots and runtime logs are always excluded.
    const PACK_ASSET_DIRS: &[&str] = &[
        "config",
        "defaultconfigs",
        "scripts",
        "kubejs",
        "resourcepacks",
        "shaderpacks",
        "patchouli_books",
        "openloader",
        "global_data_packs",
        "global_packs",
        "thingpacks",        // Data-driven custom blocks/items consumed by Data & Thing.
        "journeymap/config", // Pack defaults only; exclude player maps/waypoints.
        "datapacks",
        "assets",
        "resources",
        "crafttweaker",
        "customnpcs",
        "flans",
        "modpack",
        "packmenu",
        "fancymenu",
        "tacz",
        "structures",
    ];
    let mut assets = Vec::<(String, PathBuf, u64)>::new();
    let mut seen_paths = HashSet::new();
    let mut total = 0u64;
    progress("local_import.scanning_assets", 0, PACK_ASSET_DIRS.len());
    for (index, folder) in PACK_ASSET_DIRS.iter().enumerate() {
        let dir = root.join(folder);
        if !dir.exists() {
            progress(
                "local_import.scanning_assets",
                index + 1,
                PACK_ASSET_DIRS.len(),
            );
            continue;
        }
        no_symlink_ancestors(&dir)?;
        if !fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_dir()) {
            return Err(format!(
                "Installed pack asset {folder} is not a regular directory"
            ));
        }
        collect_pack_assets(
            &root,
            &dir,
            cancelled,
            &mut assets,
            &mut seen_paths,
            &mut total,
        )?;
        progress(
            "local_import.scanning_assets",
            index + 1,
            PACK_ASSET_DIRS.len(),
        );
    }
    assets.sort_by(|a, b| a.0.cmp(&b.0));
    let output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(private_snapshot)
        .map_err(|e| format!("Private source snapshot failed: {e}"))?;
    let result = (|| -> Result<(), String> {
        let mut writer = ZipWriter::new(BufWriter::with_capacity(128 * 1024, output));
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        writer
            .start_file("manifest.json", opts)
            .map_err(|e| e.to_string())?;
        writer
            .write_all(&serde_json::to_vec(&manifest).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        if let Some(bytes) = &lan_addon {
            writer
                .start_file(
                    format!("overrides/{}", crate::lan_compat::RELATIVE_PATH),
                    opts,
                )
                .map_err(|e| e.to_string())?;
            writer.write_all(bytes).map_err(|e| e.to_string())?;
        }
        if let Some((spec, bytes)) = &skin_addon {
            writer
                .start_file(format!("overrides/{}", spec.relative_path()), opts)
                .map_err(|e| e.to_string())?;
            writer.write_all(bytes).map_err(|e| e.to_string())?;
        }
        let total_assets = assets.len();
        progress("local_import.copying_assets", 0, total_assets);
        for (index, (relative, source, original_size)) in assets.into_iter().enumerate() {
            if cancelled.load(Ordering::SeqCst) {
                return Err("Cancelled while creating private pack snapshot".into());
            }
            writer
                .start_file(format!("overrides/{relative}"), opts)
                .map_err(|e| e.to_string())?;
            let copied = std::io::copy(
                &mut File::open(&source).map_err(|e| e.to_string())?,
                &mut writer,
            )
            .map_err(|e| e.to_string())?;
            if copied != original_size
                || fs::symlink_metadata(&source)
                    .map_err(|e| e.to_string())?
                    .len()
                    != copied
            {
                return Err(format!("Pack asset changed while copying: {relative}"));
            }
            if index % 8 == 0 {
                progress("local_import.copying_assets", index + 1, total_assets);
            }
        }
        progress("local_import.copying_assets", total_assets, total_assets);
        let mut output = writer.finish().map_err(|e| e.to_string())?;
        output.flush().map_err(|e| e.to_string())?;
        output.get_ref().sync_all().map_err(|e| e.to_string())?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(private_snapshot);
        return Err(error);
    }
    let report = crate::inspect_archive(private_snapshot).map_err(|e| {
        let _ = fs::remove_file(private_snapshot);
        format!("Generated local-only manifest failed validation: {e}")
    })?;
    // Use the same ZIP manifest binding as the old import path, now derived
    // independently from the user's already-installed CurseForge profile.
    if let Err(error) = checked_names(&local, &report) {
        let _ = fs::remove_file(private_snapshot);
        return Err(error);
    }
    Ok(report)
}

/// Collect a whitelist of pack content; preserve relative paths and refuse
/// every linked/special input. Deterministic sorted ZIP evidence is created
/// from these files, with a hard limit before staging.
fn collect_pack_assets(
    root: &Path,
    current: &Path,
    cancelled: &AtomicBool,
    assets: &mut Vec<(String, PathBuf, u64)>,
    seen: &mut HashSet<String>,
    total: &mut u64,
) -> Result<(), String> {
    no_symlink_ancestors(current)?;
    for entry in fs::read_dir(current).map_err(|e| e.to_string())? {
        if cancelled.load(Ordering::SeqCst) {
            return Err("Cancelled while scanning local pack assets".into());
        }
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        no_symlink_ancestors(&path)?;
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        if kind.is_dir() {
            collect_pack_assets(root, &path, cancelled, assets, seen, total)?;
        } else if kind.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| e.to_string())?
                .to_str()
                .ok_or("Non-Unicode pack asset path")?
                .replace('\\', "/");
            crate::safe_path(&rel).map_err(|e| e.to_string())?;
            if !seen.insert(rel.to_ascii_lowercase()) {
                return Err(format!("Case-duplicate installed pack asset: {rel}"));
            }
            let size = entry.metadata().map_err(|e| e.to_string())?.len();
            if size > crate::MAX_SINGLE_FILE {
                return Err(format!("Pack asset too large: {rel}"));
            }
            *total = total
                .checked_add(size)
                .ok_or("Pack snapshot size overflow")?;
            if *total > crate::MAX_UNCOMPRESSED || assets.len() >= crate::MAX_FILES - 2 {
                return Err("Installed pack snapshot exceeds archive safety limits".into());
            }
            assets.push((rel, path, size));
        } else {
            return Err("Local pack assets contain a link or special file".into());
        }
    }
    Ok(())
}

/// Cheap inventory preflight. Full SHA-1/SHA-256 is performed once when the
/// selected source is copied into the private stage, and the destination is
/// independently re-hashed at that trust boundary.
fn validate_local_mod_metadata(path: &Path) -> Result<u64, String> {
    no_symlink_ancestors(path)?;
    let metadata = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !metadata.file_type().is_file() || metadata.len() == 0 || metadata.len() > MAX_MOD_BYTES {
        return Err(format!(
            "Invalid local mod file size/type: {}",
            path.display()
        ));
    }
    Ok(metadata.len())
}

fn local_import_cancelled(cancelled: &AtomicBool, stop: Option<&AtomicBool>) -> bool {
    cancelled.load(Ordering::Relaxed) || stop.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

/// Hash source bytes; do not accept link/reparse-point mod inputs.
fn observed_hashes_cancelled(
    path: &Path,
    cancelled: &AtomicBool,
    stop: Option<&AtomicBool>,
) -> Result<(u64, String, String), String> {
    no_symlink_ancestors(path)?;
    let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.file_type().is_file() || meta.len() == 0 || meta.len() > MAX_MOD_BYTES {
        return Err(format!(
            "Invalid local mod file size/type: {}",
            path.display()
        ));
    }
    let mut input = File::open(path).map_err(|e| e.to_string())?;
    let mut sha1 = Sha1::new();
    let mut sha256 = Sha256::new();
    let mut seen = 0u64;
    let mut buf = [0u8; 65536];
    loop {
        if local_import_cancelled(cancelled, stop) {
            return Err("Local import cancelled".into());
        }
        let n = input.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        seen = seen
            .checked_add(n as u64)
            .ok_or("local mod byte overflow")?;
        if seen > meta.len() {
            return Err("local mod changed during hashing".into());
        }
        sha1.update(&buf[..n]);
        sha256.update(&buf[..n]);
    }
    if seen != meta.len() {
        return Err("local mod changed during hashing".into());
    }
    Ok((
        seen,
        format!("{:x}", sha1.finalize()),
        format!("{:x}", sha256.finalize()),
    ))
}

/// Copy a local mod while hashing the source stream once, then independently
/// hash the destination. The preview digest binds the bytes copied to the
/// earlier inventory pass; re-reading the source after the copy is redundant.
#[cfg(test)]
fn copy_verified_local_mod(
    source: &Path,
    target: &Path,
    expected: (u64, &str, &str),
    cancelled: &AtomicBool,
) -> Result<(), String> {
    copy_verified_local_mod_with_stop(source, target, expected, cancelled, &AtomicBool::new(false))
}

fn copy_verified_local_mod_with_stop(
    source: &Path,
    target: &Path,
    expected: (u64, &str, &str),
    cancelled: &AtomicBool,
    stop: &AtomicBool,
) -> Result<(), String> {
    no_symlink_ancestors(source)?;
    no_symlink_ancestors(target)?;
    let metadata = fs::symlink_metadata(source).map_err(|e| e.to_string())?;
    if !metadata.file_type().is_file() || metadata.len() != expected.0 {
        return Err("source file type/size changed since preview".into());
    }

    // Create the destination before entering the cleanup scope. If create_new
    // fails, the path belongs to somebody else and must never be removed here.
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .map_err(|e| format!("local mod destination is already occupied: {e}"))?;

    let result = (|| -> Result<(), String> {
        let mut input = File::open(source).map_err(|e| e.to_string())?;
        let mut sha1 = Sha1::new();
        let mut sha256 = Sha256::new();
        let mut copied = 0u64;
        let mut buffer = [0u8; 64 * 1024];
        loop {
            if local_import_cancelled(cancelled, Some(stop)) {
                return Err("local mod copy cancelled".into());
            }
            let count = input.read(&mut buffer).map_err(|e| e.to_string())?;
            if count == 0 {
                break;
            }
            copied = copied
                .checked_add(count as u64)
                .ok_or("local mod byte overflow")?;
            if copied > expected.0 {
                return Err("source grew during copy".into());
            }
            sha1.update(&buffer[..count]);
            sha256.update(&buffer[..count]);
            output
                .write_all(&buffer[..count])
                .map_err(|e| e.to_string())?;
        }
        output.flush().map_err(|e| e.to_string())?;
        let copied_hashes = (
            copied,
            format!("{:x}", sha1.finalize()),
            format!("{:x}", sha256.finalize()),
        );
        if copied_hashes.0 != expected.0
            || !copied_hashes.1.eq_ignore_ascii_case(expected.1)
            || !copied_hashes.2.eq_ignore_ascii_case(expected.2)
        {
            return Err("source bytes differ from the preview digest".into());
        }
        let source_after = fs::symlink_metadata(source).map_err(|e| e.to_string())?;
        if !source_after.file_type().is_file() || source_after.len() != copied {
            return Err("source changed type/size during copy".into());
        }
        Ok(())
    })();
    drop(output);

    let result = result.and_then(|()| {
        if observed_hashes_cancelled(target, cancelled, Some(stop))? != expected_to_owned(expected)
        {
            return Err("destination digest differs from copied source".into());
        }
        Ok(())
    });
    if result.is_err() {
        let _ = fs::remove_file(target);
    }
    result
}

#[cfg(test)]
fn observed_hashes(path: &Path) -> Result<(u64, String, String), String> {
    observed_hashes_cancelled(path, &AtomicBool::new(false), None)
}

fn expected_to_owned(expected: (u64, &str, &str)) -> (u64, String, String) {
    (
        expected.0,
        expected.1.to_ascii_lowercase(),
        expected.2.to_ascii_lowercase(),
    )
}

fn local_import_workers() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(4, 8))
        .unwrap_or(6)
}
const MAX_LOCAL_MOJANG_OBJECTS: usize = 100_000;
static LOCAL_OBJECT_PART_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Bounded, deterministic parallel map for local file hashing/copy. On the first error
/// or cancellation no additional work is scheduled; in-flight operations still check
/// the shared cancellation flag at their read/write boundaries.
fn bounded_local_import_map<T, R, F>(
    items: &[T],
    max_workers: usize,
    cancelled: &AtomicBool,
    operation: F,
) -> Result<Vec<R>, String>
where
    T: Sync,
    R: Send,
    F: Fn(&T, &AtomicBool) -> Result<R, String> + Sync,
{
    if items.is_empty() {
        return Ok(Vec::new());
    }
    if max_workers == 0 {
        return Err("local import worker count must be non-zero".into());
    }
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let results = Mutex::new((0..items.len()).map(|_| None).collect::<Vec<Option<R>>>());
    let first_error = Mutex::new(None::<String>);
    let workers = max_workers.min(items.len());

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let next = &next;
            let stop = &stop;
            let results = &results;
            let first_error = &first_error;
            let operation = &operation;
            scope.spawn(move || loop {
                if cancelled.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed) {
                    break;
                }
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = items.get(index) else {
                    break;
                };
                match operation(item, stop) {
                    Ok(value) => {
                        let mut slots = results
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        slots[index] = Some(value);
                    }
                    Err(error) => {
                        let mut slot = first_error
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if slot.is_none() {
                            *slot = Some(error);
                        }
                        stop.store(true, Ordering::SeqCst);
                        break;
                    }
                }
            });
        }
    });

    if let Some(error) = first_error
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        return Err(error);
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err("Local import cancelled".into());
    }
    results
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .into_iter()
        .map(|slot| slot.ok_or_else(|| "local import worker did not complete an item".into()))
        .collect()
}

fn observed_sha1_regular_file_cancelled(
    path: &Path,
    cancelled: &AtomicBool,
    stop: Option<&AtomicBool>,
) -> Result<(u64, String), String> {
    no_symlink_ancestors(path)?;
    let metadata = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    if !metadata.file_type().is_file() {
        return Err(format!(
            "Mojang asset object is not a regular file: {}",
            path.display()
        ));
    }
    let mut input = File::open(path).map_err(|error| error.to_string())?;
    let mut digest = Sha1::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        if local_import_cancelled(cancelled, stop) {
            return Err("Local import cancelled".into());
        }
        let count = input.read(&mut buffer).map_err(|error| error.to_string())?;
        if count == 0 {
            break;
        }
        total = total
            .checked_add(count as u64)
            .ok_or("Mojang asset object size overflow")?;
        if total > metadata.len() {
            return Err("Mojang asset object changed while hashing".into());
        }
        digest.update(&buffer[..count]);
    }
    if total != metadata.len() {
        return Err("Mojang asset object changed size while hashing".into());
    }
    Ok((total, format!("{:x}", digest.finalize())))
}

#[cfg(test)]
fn observed_sha1_regular_file(path: &Path) -> Result<(u64, String), String> {
    observed_sha1_regular_file_cancelled(path, &AtomicBool::new(false), None)
}

fn mojang_asset_hash_name(name: &str, prefix: &str) -> bool {
    name.len() == 40
        && name.bytes().all(|byte| byte.is_ascii_hexdigit())
        && prefix.len() == 2
        && name[..2].eq_ignore_ascii_case(prefix)
}

/// Locate CurseForge's shared Install/assets/objects sibling without assuming a fixed
/// number of parent directories (Profiles may be relocated under any Instances path).
fn find_curseforge_install_objects(installed_profile: &Path) -> Result<Option<PathBuf>, String> {
    for ancestor in installed_profile.ancestors() {
        let candidate = ancestor.join("Install").join("assets").join("objects");
        match fs::symlink_metadata(&candidate) {
            Ok(metadata) => {
                no_symlink_ancestors(&candidate)?;
                if !metadata.file_type().is_dir() {
                    return Err(format!(
                        "CurseForge Install/assets/objects is not a regular directory: {}",
                        candidate.display()
                    ));
                }
                return Ok(Some(candidate));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(None)
}

/// Inventory only the standard Mojang content-addressed layout: objects/<2-hex>/<40-hex>.
/// Any symlink/reparse or special entry invalidates the source rather than escaping it.
fn collect_curseforge_mojang_objects(
    objects_root: &Path,
    cache_objects_root: &Path,
) -> Result<Vec<(PathBuf, PathBuf, String)>, String> {
    no_symlink_ancestors(objects_root)?;
    let mut objects = Vec::new();
    for prefix_entry in fs::read_dir(objects_root).map_err(|error| error.to_string())? {
        let prefix_entry = prefix_entry.map_err(|error| error.to_string())?;
        let prefix_path = prefix_entry.path();
        let prefix_metadata =
            fs::symlink_metadata(&prefix_path).map_err(|error| error.to_string())?;
        if prefix_metadata.file_type().is_symlink() || is_import_reparse_point(&prefix_metadata) {
            eprintln!(
                "[curseforge-import] skipping linked object prefix: {}",
                prefix_path.display()
            );
            continue;
        }
        if !prefix_metadata.file_type().is_dir() {
            eprintln!(
                "[curseforge-import] skipping non-directory entry: {}",
                prefix_path.display()
            );
            continue;
        }
        let prefix = prefix_entry
            .file_name()
            .into_string()
            .map_err(|_| "Invalid CurseForge Mojang object prefix name")?;
        if prefix.len() != 2 || !prefix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            eprintln!("[curseforge-import] skipping invalid object prefix: {prefix}");
            continue;
        }
        for object_entry in fs::read_dir(&prefix_path).map_err(|error| error.to_string())? {
            let object_entry = object_entry.map_err(|error| error.to_string())?;
            let source = object_entry.path();
            let metadata = fs::symlink_metadata(&source).map_err(|error| error.to_string())?;
            if metadata.file_type().is_symlink() || is_import_reparse_point(&metadata) {
                eprintln!(
                    "[curseforge-import] skipping linked object: {}",
                    source.display()
                );
                continue;
            }
            if !metadata.file_type().is_file() {
                eprintln!(
                    "[curseforge-import] skipping non-file object: {}",
                    source.display()
                );
                continue;
            }
            let hash = object_entry
                .file_name()
                .into_string()
                .map_err(|_| "Invalid CurseForge Mojang object filename")?
                .to_ascii_lowercase();
            if !mojang_asset_hash_name(&hash, &prefix) {
                eprintln!("[curseforge-import] skipping invalid object name: {hash}");
                continue;
            }
            let target = cache_objects_root.join(&hash[..2]).join(&hash);
            objects.push((source, target, hash));
            if objects.len() > MAX_LOCAL_MOJANG_OBJECTS {
                return Err("CurseForge Mojang asset object count exceeds safety limit".into());
            }
        }
    }
    Ok(objects)
}

fn unique_local_object_part_path(parent: &Path, hash: &str) -> Result<PathBuf, String> {
    for _ in 0..256 {
        let sequence = LOCAL_OBJECT_PART_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let part = parent.join(format!(".{hash}.{}-{sequence}.part", std::process::id()));
        if !part.exists() {
            return Ok(part);
        }
    }
    Err("Could not allocate unique Mojang asset import staging path".into())
}

// Clearing the read-only attribute is intentional for replacing verified cache files.
#[allow(clippy::permissions_set_readonly_false)]
fn replace_local_cache_file(part: &Path, target: &Path) -> Result<(), String> {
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
                std::thread::sleep(std::time::Duration::from_millis(25 * (1 << attempt)));
            }
        }
    }
    unreachable!()
}

/// Reuse a single local Mojang object. Verify source bytes, hard-link on the same volume,
/// and stream-copy only when the source and app cache are on different volumes. Hash while copying, then publish by atomic rename.
/// Existing valid cache files are hits; invalid regular cache files are atomically repaired.
fn import_one_curseforge_mojang_object(
    source: &Path,
    target: &Path,
    expected_sha1: &str,
    cancelled: &AtomicBool,
    stop: &AtomicBool,
) -> Result<bool, String> {
    if local_import_cancelled(cancelled, Some(stop)) {
        return Err("Local import cancelled".into());
    }
    no_symlink_ancestors(source)?;
    no_symlink_ancestors(target)?;
    match fs::symlink_metadata(target) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink()
                || is_import_reparse_point(&metadata)
                || !metadata.file_type().is_file()
            {
                return Err(format!(
                    "Unsafe Mojang cache object destination: {}",
                    target.display()
                ));
            }
            if observed_sha1_regular_file_cancelled(target, cancelled, Some(stop))?.1
                == expected_sha1
            {
                return Ok(false);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.to_string()),
    }

    let parent = target
        .parent()
        .ok_or("invalid Mojang cache object parent")?;
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    no_symlink_ancestors(parent)?;
    if observed_sha1_regular_file_cancelled(source, cancelled, Some(stop))?.1 != expected_sha1 {
        return Err(format!(
            "CurseForge Mojang source SHA-1 mismatch: {}",
            source.display()
        ));
    }
    let part = unique_local_object_part_path(parent, expected_sha1)?;
    let result = (|| -> Result<(), String> {
        let source_before = fs::symlink_metadata(source).map_err(|error| error.to_string())?;
        if !source_before.file_type().is_file() {
            return Err("CurseForge Mojang asset source changed type".into());
        }
        match fs::hard_link(source, &part) {
            Ok(()) => {}
            Err(_) => {
                let mut input = File::open(source).map_err(|e| e.to_string())?;
                let mut output = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&part)
                    .map_err(|e| e.to_string())?;
                let mut digest = Sha1::new();
                let mut total = 0u64;
                let mut buffer = [0u8; 64 * 1024];
                loop {
                    if local_import_cancelled(cancelled, Some(stop)) {
                        return Err("Local import cancelled".into());
                    }
                    let count = input.read(&mut buffer).map_err(|e| e.to_string())?;
                    if count == 0 {
                        break;
                    }
                    total = total
                        .checked_add(count as u64)
                        .ok_or("Mojang asset object size overflow")?;
                    if total > source_before.len() {
                        return Err("CurseForge Mojang asset source grew while copying".into());
                    }
                    digest.update(&buffer[..count]);
                    output
                        .write_all(&buffer[..count])
                        .map_err(|e| e.to_string())?;
                }
                output.flush().map_err(|e| e.to_string())?;
                drop(output);
                if total != source_before.len()
                    || format!("{:x}", digest.finalize()) != expected_sha1
                {
                    return Err(format!(
                        "CurseForge Mojang object failed SHA-1/size verification: {}",
                        source.display()
                    ));
                }
            }
        }
        let source_after = fs::symlink_metadata(source).map_err(|error| error.to_string())?;
        if !source_after.file_type().is_file() || source_after.len() != source_before.len() {
            return Err("CurseForge Mojang asset source changed during import".into());
        }
        match fs::symlink_metadata(target) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink()
                    || is_import_reparse_point(&metadata)
                    || !metadata.file_type().is_file()
                {
                    return Err(format!(
                        "Unsafe Mojang cache object destination: {}",
                        target.display()
                    ));
                }
                if observed_sha1_regular_file_cancelled(target, cancelled, Some(stop))?.1
                    == expected_sha1
                {
                    fs::remove_file(&part).map_err(|e| e.to_string())?;
                    return Ok(());
                }
                replace_local_cache_file(&part, target)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::rename(&part, target).map_err(|e| e.to_string())?;
            }
            Err(error) => return Err(error.to_string()),
        }
        Ok(())
    })();
    if part.exists() {
        let _ = fs::remove_file(&part);
    }
    result.map(|()| true)
}

/// Copy verified Mojang objects from the selected CurseForge app's shared Install cache
/// into default_data_dir/cache/mojang/assets/objects. Missing source cache is not an error;
/// the normal launcher downloader will fill objects from Mojang on demand.
fn reuse_local_curseforge_mojang_assets(
    installed_profile: &Path,
    staging: &Path,
    cancelled: &AtomicBool,
) -> Result<(usize, usize), String> {
    let Some(source_root) = find_curseforge_install_objects(installed_profile)? else {
        return Ok((0, 0));
    };
    let instance_root = staging
        .parent()
        .ok_or("invalid local import stage parent")?;
    let data_root = instance_root
        .parent()
        .ok_or("invalid application data root for local import")?;
    let cache_objects_root = data_root
        .join("cache")
        .join("mojang")
        .join("assets")
        .join("objects");
    no_symlink_ancestors(&cache_objects_root)?;
    fs::create_dir_all(&cache_objects_root).map_err(|error| error.to_string())?;
    no_symlink_ancestors(&cache_objects_root)?;

    let objects = collect_curseforge_mojang_objects(&source_root, &cache_objects_root)?;
    let outcomes = bounded_local_import_map(
        &objects,
        local_import_workers(),
        cancelled,
        |(source, target, hash), stop| match import_one_curseforge_mojang_object(
            source, target, hash, cancelled, stop,
        ) {
            Ok(imported) => Ok(imported),
            Err(error) if local_import_cancelled(cancelled, Some(stop)) => Err(error),
            Err(error) => {
                eprintln!(
                    "[curseforge-import] skipping invalid Mojang object {}: {}",
                    source.display(),
                    error
                );
                Ok(false)
            }
        },
    )?;
    let imported = outcomes.iter().filter(|was_copied| **was_copied).count();
    eprintln!(
        "[curseforge-import] source=Install/assets/objects objects={} copied={} cache_hits={} workers={}",
        objects.len(),
        imported,
        objects.len().saturating_sub(imported),
        local_import_workers()
    );
    Ok((objects.len(), imported))
}

/// Fail-closed selection validation. May be used for UI preflight before any
/// Forge processor runs; no CurseForge API key is needed.
fn selection(
    archive: &Path,
    installed_profile: &Path,
    staging: &Path,
) -> Result<(PackMetadata, Vec<MatchedMod>), String> {
    no_symlink_ancestors(archive)?;
    no_symlink_ancestors(installed_profile)?;
    no_symlink_ancestors(staging)?;
    if archive.starts_with(installed_profile)
        || installed_profile.starts_with(staging)
        || staging.starts_with(installed_profile)
        || archive == staging
        || !fs::symlink_metadata(installed_profile).is_ok_and(|m| m.file_type().is_dir())
        || fs::symlink_metadata(staging).is_ok()
        || staging
            .file_name()
            .and_then(|v| v.to_str())
            .is_none_or(|v| !v.ends_with(".staging"))
    {
        return Err("Invalid/occupied private stage or installed CurseForge profile folder".into());
    }
    let pack = crate::inspect_archive(archive).map_err(|e| e.to_string())?;
    let local = read_profile_metadata(installed_profile)?;
    let matching = checked_names(&local, &pack)?;
    let mod_dir = installed_profile.join("mods");
    no_symlink_ancestors(&mod_dir)?;
    if !fs::symlink_metadata(&mod_dir).is_ok_and(|m| m.file_type().is_dir()) {
        return Err("Installed CurseForge mods/ directory missing".into());
    }
    let expected: HashSet<String> = matching.iter().map(|x| x.3.to_ascii_lowercase()).collect();
    let mut seen = HashSet::new();
    for entry in fs::read_dir(mod_dir).map_err(|e| e.to_string())? {
        let e = entry.map_err(|e| e.to_string())?;
        let name = e
            .file_name()
            .into_string()
            .map_err(|_| "Invalid Unicode in installed mod filename")?;
        let kind = e.file_type().map_err(|e| e.to_string())?;
        if kind.is_symlink() || (!kind.is_file() && !kind.is_dir()) {
            return Err("Installed mod directory contains a link or special entry".into());
        }
        if kind.is_file()
            && name.to_ascii_lowercase().ends_with(".jar")
            && (!expected.contains(&name.to_ascii_lowercase())
                || !seen.insert(name.to_ascii_lowercase()))
        {
            return Err(format!("Unmatched/additional local mod JAR: {name}"));
        }
    }
    if seen != expected {
        return Err("Local profile is missing one or more ZIP-declared mod JARs".into());
    }
    Ok((pack, matching))
}

/// Copy only manifest-identified JARs plus overrides from the original ZIP.
/// The source's saves/ and CurseForge configuration stay untouched.
/// The returned receipt is a LOCAL HASH SNAPSHOT; not authenticated upstream.
pub fn stage_installed_curseforge(
    archive: &Path,
    installed_profile: &Path,
    staging: &Path,
    cancelled: &AtomicBool,
) -> Result<Vec<VerifiedModReceipt>, String> {
    // CurseForge's profile folder may itself be reached through a legitimate
    // Windows directory junction (for example, relocated Instances storage).
    // Canonicalize only the two EXISTING read-only source roots once. All
    // nested metadata/JAR paths and the NEW writable stage still undergo
    // fail-closed link checks. Never canonicalize an inner mod file to bypass
    // a symlink pointing outside the profile.
    let archive = fs::canonicalize(archive)
        .map_err(|e| format!("Could not resolve original CurseForge ZIP: {e}"))?;
    let installed_profile = fs::canonicalize(installed_profile)
        .map_err(|e| format!("Could not resolve installed CurseForge profile folder: {e}"))?;
    let (pack, names) = selection(&archive, &installed_profile, staging)?;
    if cancelled.load(Ordering::SeqCst) {
        return Err("Local import cancelled".into());
    }

    // Use the existing CurseForge app's shared Mojang object cache before any later
    // network install phase. Source and destination are independently link-checked.
    let _local_asset_reuse =
        reuse_local_curseforge_mojang_assets(&installed_profile, staging, cancelled)?;
    // Hash the selected mod JARs concurrently. Result order remains the same as
    // manifest order, so receipt output stays deterministic.
    let mod_sources = names
        .iter()
        .map(|(_, _, _, name)| installed_profile.join("mods").join(name))
        .collect::<Vec<_>>();
    let observed = bounded_local_import_map(
        &mod_sources,
        local_import_workers(),
        cancelled,
        |source, stop| observed_hashes_cancelled(source, cancelled, Some(stop)),
    )?;
    let mut preview = Vec::with_capacity(names.len());
    let mut total = 0u64;
    for ((project_id, file_id, required, name), (bytes, local_sha1, observed_sha256)) in
        names.iter().zip(observed)
    {
        total = total
            .checked_add(bytes)
            .ok_or("installed pack total size overflow")?;
        if total > MAX_TOTAL_BYTES {
            return Err("Installed mods exceed 8 GiB limit".into());
        }
        preview.push((
            *project_id,
            *file_id,
            *required,
            name.clone(),
            bytes,
            local_sha1,
            observed_sha256,
        ));
    }
    let parent = staging.parent().ok_or("invalid stage parent")?;
    no_symlink_ancestors(parent)?;
    crate::stage_overrides(&archive, &pack, staging).map_err(|e| e.to_string())?;
    let target_mods = staging.join("mods");
    if fs::symlink_metadata(&target_mods).is_ok() {
        no_symlink_ancestors(&target_mods)?;
    } else {
        fs::create_dir(&target_mods).map_err(|e| e.to_string())?;
    }
    let copied = bounded_local_import_map(
        &preview,
        local_import_workers(),
        cancelled,
        |(project_id, file_id, required, name, bytes, local_sha1, observed_sha256), stop| {
            let target = target_mods.join(name);
            no_symlink_ancestors(&target)?;
            let source = installed_profile.join("mods").join(name);
            copy_verified_local_mod_with_stop(
                &source,
                &target,
                (*bytes, local_sha1, observed_sha256),
                cancelled,
                stop,
            )
            .map_err(|error| format!("Local mod changed during copy ({name}): {error}"))?;
            Ok(VerifiedModReceipt {
                project_id: *project_id,
                file_id: *file_id,
                required: *required,
                relative_path: format!("mods/{name}"),
                bytes: *bytes,
                // For local import this is the OBSERVED hash, not an upstream provider hash.
                upstream_sha1: local_sha1.clone(),
                observed_sha256: observed_sha256.clone(),
            })
        },
    )?;
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Loader, PlannedFile};
    fn pack() -> PackMetadata {
        PackMetadata {
            name: "Test".into(),
            source: PackSource::CurseforgeZip,
            game_version: "1.16.5".into(),
            loader: Loader {
                kind: "forge".into(),
                version: Some("36.2.29".into()),
            },
            archive_sha256: "a".repeat(64),
            archive_entries: 1,
            uncompressed_bytes: 1,
            files: vec![PlannedFile {
                path: "mods/curseforge-12-34.jar".into(),
                provider: "curseforge".into(),
                project_id: Some(12),
                file_id: Some(34),
                urls: vec![],
                sha1: None,
                sha512: None,
                required: true,
                side: "both".into(),
            }],
            overrides: vec![],
            warnings: vec![],
        }
    }
    #[test]
    fn exact_local_file_id_and_name_required() {
        let good: LocalProfile = serde_json::from_str(r#"{"baseModLoader":{"name":"forge-36.2.29"},"installedAddons":[{"addonID":12,"installedFile":{"id":34,"fileName":"example.jar"}}]}"#).unwrap();
        assert_eq!(checked_names(&good, &pack()).unwrap()[0].3, "example.jar");
        let wrong: LocalProfile = serde_json::from_str(r#"{"installedAddons":[{"addonID":12,"installedFile":{"id":35,"fileName":"example.jar"}}]}"#).unwrap();
        assert!(checked_names(&wrong, &pack()).is_err());
        let extra: LocalProfile = serde_json::from_str(r#"{"installedAddons":[{"addonID":12,"installedFile":{"id":34,"fileName":"example.jar"}},{"addonID":77,"installedFile":{"id":88,"fileName":"extra.jar"}}]}"#).unwrap();
        assert!(checked_names(&extra, &pack()).is_err());
    }
    #[test]
    fn curseforge_installed_file_name_on_disk_is_preferred() {
        // Real CurseForge metadata uses installedFile.fileNameOnDisk.
        // A display/remote fileName may be absent or different.
        let data: LocalProfile = serde_json::from_str(
            r#"{"installedAddons":[{"addonID":12,"installedFile":{"id":34,"fileNameOnDisk":"actually-installed.jar","fileName":"remote-original.jar"}}]}"#,
        )
        .unwrap();
        assert_eq!(
            checked_names(&data, &pack()).unwrap()[0].3,
            "actually-installed.jar"
        );
    }

    #[test]
    fn outer_disk_filename_and_legacy_filename_remain_compatible() {
        let outer: LocalProfile = serde_json::from_str(
            r#"{"installedAddons":[{"addonID":12,"fileNameOnDisk":"outer.jar","installedFile":{"id":34}}]}"#,
        )
        .unwrap();
        assert_eq!(checked_names(&outer, &pack()).unwrap()[0].3, "outer.jar");
        let legacy: LocalProfile = serde_json::from_str(
            r#"{"installedAddons":[{"addonID":12,"installedFile":{"id":34,"fileName":"fallback.jar"}}]}"#,
        )
        .unwrap();
        assert_eq!(
            checked_names(&legacy, &pack()).unwrap()[0].3,
            "fallback.jar"
        );
    }

    #[test]
    fn duplicate_project_or_unsafe_disk_name_remain_blocked_and_diagnostic() {
        let duplicate: LocalProfile = serde_json::from_str(
            r#"{"installedAddons":[{"addonID":12,"installedFile":{"id":34,"fileNameOnDisk":"a.jar"}},{"addonID":12,"installedFile":{"id":34,"fileNameOnDisk":"a.jar"}}]}"#,
        )
        .unwrap();
        let err = checked_names(&duplicate, &pack()).unwrap_err();
        assert!(err.contains("duplicate project ID 12"), "{err}");

        let escaped: LocalProfile = serde_json::from_str(
            r#"{"installedAddons":[{"addonID":12,"installedFile":{"id":34,"fileNameOnDisk":"../escape.jar"}}]}"#,
        )
        .unwrap();
        let err = checked_names(&escaped, &pack()).unwrap_err();
        assert!(err.contains("addon 12"), "{err}");
        assert!(err.contains("safe JAR filename"), "{err}");

        let missing: LocalProfile = serde_json::from_str(
            r#"{"installedAddons":[{"addonID":12,"installedFile":{"id":34}}]}"#,
        )
        .unwrap();
        let err = checked_names(&missing, &pack()).unwrap_err();
        assert!(err.contains("addon 12"), "{err}");
        assert!(err.contains("no installed filename"), "{err}");
    }

    #[test]
    fn installed_modpack_zip_entry_is_not_a_mod_jar() {
        let data: LocalProfile = serde_json::from_str(
            r#"{"gameVersion":"1.16.5","baseModLoader":{"name":"forge-36.2.29"},"installedAddons":[{"addonID":590644,"installedFile":{"id":111,"fileNameOnDisk":"Rustic Waters II 1.16-1.16.zip"}},{"addonID":12,"installedFile":{"id":34,"fileNameOnDisk":"example.jar"}}]}"#,
        ).unwrap();
        let matched = checked_names(&data, &pack()).unwrap();
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].0, 12);
        let mut pack_with_bad_id = pack();
        pack_with_bad_id.files[0].project_id = Some(590644);
        assert!(checked_names(&data, &pack_with_bad_id).is_err());
    }

    #[test]
    fn folder_snapshot_does_not_require_original_zip_or_copy_saves() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Rustic Waters II");
        fs::create_dir_all(root.join("mods")).unwrap();
        fs::create_dir_all(root.join("config")).unwrap();
        fs::create_dir_all(root.join("saves/world")).unwrap();
        fs::create_dir_all(root.join("thingpacks/sf5_things/things/sf5_things/block")).unwrap();
        fs::create_dir_all(root.join("global_packs/required_data/sf5_worldgen/data")).unwrap();
        fs::create_dir_all(root.join("journeymap/config/5.10")).unwrap();
        fs::create_dir_all(root.join("journeymap/data/sp/world")).unwrap();
        let thing = "thingpacks/sf5_things/things/sf5_things/block/block_of_white_dye.json";
        let worldgen = "global_packs/required_data/sf5_worldgen/data/fixture.json";
        let map_config = "journeymap/config/5.10/journeymap.core.config";
        let map_data = "journeymap/data/sp/world/private.txt";
        for (path, bytes) in [
            (thing, b"custom block".as_slice()),
            (worldgen, b"worldgen reference".as_slice()),
            (map_config, b"map defaults".as_slice()),
            (map_data, b"private map".as_slice()),
        ] {
            fs::write(root.join(path), bytes).unwrap();
        }
        fs::write(root.join("mods/example.jar"), b"demo jar bytes").unwrap();
        fs::write(root.join("config/pack.toml"), b"key=1").unwrap();
        fs::write(root.join("saves/world/level.dat"), b"private world").unwrap();
        fs::write(root.join("minecraftinstance.json"), r#"{"name":"Rustic Waters II","gameVersion":"1.16.5","baseModLoader":{"name":"forge-36.2.29"},"installedAddons":[{"addonID":590644,"installedFile":{"id":123,"fileNameOnDisk":"Rustic Waters II 1.16-1.16.zip"}},{"addonID":12,"installedFile":{"id":34,"fileNameOnDisk":"example.jar"}}]}"#).unwrap();
        let archive = temp.path().join("private-source.zip");
        let cancel = AtomicBool::new(false);
        let mut progress = Vec::new();
        let planned = snapshot_installed_folder_with_progress(
            &root,
            &archive,
            &cancel,
            |stage, completed, total| progress.push((stage.to_owned(), completed, total)),
        )
        .unwrap();
        assert!(progress.iter().any(|(stage, completed, total)| stage
            == "local_import.hashing_mods"
            && completed == total));
        assert!(progress.iter().any(|(stage, completed, total)| stage
            == "local_import.scanning_assets"
            && completed == total));
        assert!(progress.iter().any(|(stage, completed, total)| stage
            == "local_import.copying_assets"
            && completed == total));
        assert_eq!(planned.game_version, "1.16.5");
        assert_eq!(planned.loader.version.as_deref(), Some("36.2.29"));
        assert_eq!(planned.files.len(), 1);
        assert!(planned.overrides.iter().any(|x| x == "config/pack.toml"));
        for path in [thing, worldgen, map_config] {
            assert!(planned.overrides.iter().any(|x| x == path), "{path}");
        }
        assert!(!planned.overrides.iter().any(|x| x == map_data));
        let zip = zip::ZipArchive::new(File::open(&archive).unwrap()).unwrap();
        assert!(!zip.file_names().any(|s| s.contains("saves")
            || s.contains("mods/")
            || s.contains(".jar")
            || s.contains("journeymap/data/")));
        let stage = temp.path().join("local-run-12345.staging");
        let imported = stage_installed_curseforge(&archive, &root, &stage, &cancel).unwrap();
        assert_eq!(imported.len(), 1);
        assert_eq!(
            fs::read(stage.join("mods/example.jar")).unwrap(),
            b"demo jar bytes"
        );
        assert_eq!(fs::read(stage.join("config/pack.toml")).unwrap(), b"key=1");
        for path in [thing, worldgen, map_config] {
            assert_eq!(
                fs::read(stage.join(path)).unwrap(),
                fs::read(root.join(path)).unwrap()
            );
        }
        assert!(!stage.join(map_data).exists());
        assert_eq!(
            fs::read(root.join("saves/world/level.dat")).unwrap(),
            b"private world"
        );
    }

    #[test]
    fn folder_snapshot_rejects_untracked_local_mod() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Test");
        fs::create_dir_all(root.join("mods")).unwrap();
        fs::write(root.join("mods/unknown.jar"), b"unknown").unwrap();
        fs::write(root.join("minecraftinstance.json"), r#"{"gameVersion":"1.16.5","baseModLoader":{"name":"forge-36.2.29"},"installedAddons":[{"addonID":590644,"installedFile":{"id":123,"fileNameOnDisk":"Rustic Waters II 1.16-1.16.zip"}}]}"#).unwrap();
        assert!(snapshot_installed_folder(
            &root,
            &temp.path().join("private.zip"),
            &AtomicBool::new(false)
        )
        .is_err());
    }
    #[test]
    fn existing_roots_resolve_to_real_absolute_directory() {
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("installed");
        fs::create_dir(&real).unwrap();
        let canonical = fs::canonicalize(&real).unwrap();
        assert!(canonical.is_absolute());
        assert!(canonical.is_dir());
        // The normalized source is safe to check; writable stage remains
        // separate and cannot redirect outside the private instance root.
        no_symlink_ancestors(&canonical).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn installed_profile_windows_directory_link_resolves_to_real_folder() {
        use std::os::windows::fs::symlink_dir;
        let temp = tempfile::tempdir().unwrap();
        let real = temp.path().join("real-installed");
        fs::create_dir(&real).unwrap();
        let linked = temp.path().join("selected-instances-link");
        if symlink_dir(&real, &linked).is_err() {
            // A Windows runner without Developer Mode/SeCreateSymbolicLinkPrivilege
            // cannot create this fixture; importer still relies on canonicalize.
            return;
        }
        assert!(no_symlink_ancestors(&linked).is_err());
        let resolved = fs::canonicalize(&linked).unwrap();
        assert_eq!(resolved, fs::canonicalize(&real).unwrap());
        no_symlink_ancestors(&resolved).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn linked_mod_file_under_real_profile_still_blocked() {
        use std::os::windows::fs::symlink_file;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("profile");
        fs::create_dir(&root).unwrap();
        let external = temp.path().join("other.jar");
        fs::write(&external, b"not-a-jar").unwrap();
        let mod_file = root.join("bad.jar");
        if symlink_file(&external, &mod_file).is_err() {
            return;
        }
        // Legitimate linked profile folder is allowed, but a linked
        // individual JAR is never trusted as part of the selected profile.
        assert!(observed_hashes(&mod_file).is_err());
    }
    #[test]
    fn local_curseforge_mojang_assets_are_reused_into_application_cache() {
        let temp = tempfile::tempdir().unwrap();
        let curseforge_root = temp.path().join("CurseForge").join("Minecraft");
        let installed_profile = curseforge_root.join("Instances").join("TestPack");
        let source_hash = "0123456789abcdef0123456789abcdef01234567";
        let source = curseforge_root
            .join("Install")
            .join("assets")
            .join("objects")
            .join(&source_hash[..2])
            .join(source_hash);
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::create_dir_all(installed_profile.join("mods")).unwrap();
        let bytes = b"local Mojang asset object";
        let hash = format!("{:x}", Sha1::digest(bytes));
        let source_hash = hash.clone();
        let source = curseforge_root
            .join("Install")
            .join("assets")
            .join("objects")
            .join(&source_hash[..2])
            .join(&source_hash);
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, bytes).unwrap();
        let objects_root = curseforge_root.join("Install/assets/objects");
        fs::write(objects_root.join("desktop.ini"), b"not an object").unwrap();
        let bad_hash = "aa".to_owned() + &"a".repeat(38);
        let bad_object = objects_root.join("aa").join(&bad_hash);
        fs::create_dir_all(bad_object.parent().unwrap()).unwrap();
        fs::write(&bad_object, b"corrupt object from another game version").unwrap();

        let data_root = temp.path().join("launcher-data");
        let stage = data_root.join("instances").join("local-run.staging");
        fs::create_dir_all(stage.parent().unwrap()).unwrap();
        let (objects, imported) = reuse_local_curseforge_mojang_assets(
            &installed_profile,
            &stage,
            &AtomicBool::new(false),
        )
        .unwrap();

        assert_eq!((objects, imported), (2, 1));
        let destination = data_root
            .join("cache")
            .join("mojang")
            .join("assets")
            .join("objects")
            .join(&hash[..2])
            .join(&hash);
        assert_eq!(observed_sha1_regular_file(&destination).unwrap().1, hash);
        let second = reuse_local_curseforge_mojang_assets(
            &installed_profile,
            &stage,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(
            second,
            (2, 0),
            "verified destination should be a cache hit; corrupt source is skipped"
        );
    }

    #[test]
    fn local_curseforge_mojang_cache_repairs_corrupt_destination() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("CurseForge").join("Minecraft");
        let installed_profile = root.join("Instances").join("TestPack");
        let bytes = b"valid local asset bytes";
        let hash = format!("{:x}", Sha1::digest(bytes));
        let source = root
            .join("Install/assets/objects")
            .join(&hash[..2])
            .join(&hash);
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, bytes).unwrap();

        let data_root = temp.path().join("launcher-data");
        let stage = data_root.join("instances").join("local-run.staging");
        fs::create_dir_all(stage.parent().unwrap()).unwrap();
        let target = data_root
            .join("cache/mojang/assets/objects")
            .join(&hash[..2])
            .join(&hash);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, b"corrupt").unwrap();

        reuse_local_curseforge_mojang_assets(&installed_profile, &stage, &AtomicBool::new(false))
            .unwrap();
        assert_eq!(observed_sha1_regular_file(&target).unwrap().1, hash);
        assert_eq!(fs::read(&target).unwrap(), bytes);
    }

    #[test]
    fn local_mod_copy_hashes_stream_and_verifies_destination() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source.jar");
        let target = temp.path().join("stage/mods/source.jar");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&source, b"stable mod bytes").unwrap();
        let expected = observed_hashes(&source).unwrap();
        copy_verified_local_mod(
            &source,
            &target,
            (expected.0, &expected.1, &expected.2),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(fs::read(&source).unwrap(), fs::read(&target).unwrap());
    }

    #[test]
    fn local_mod_copy_rejects_source_changed_after_preview() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source.jar");
        let target = temp.path().join("stage/mods/source.jar");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&source, b"original bytes").unwrap();
        let expected = observed_hashes(&source).unwrap();
        fs::write(&source, b"changed--bytes").unwrap();
        let result = copy_verified_local_mod(
            &source,
            &target,
            (expected.0, &expected.1, &expected.2),
            &AtomicBool::new(false),
        );
        assert!(result.is_err());
        assert!(!target.exists());
    }

    #[test]
    fn local_mod_copy_never_removes_an_existing_destination() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source.jar");
        let target = temp.path().join("stage/mods/source.jar");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&source, b"source bytes").unwrap();
        fs::write(&target, b"pre-existing bytes").unwrap();
        let expected = observed_hashes(&source).unwrap();
        let result = copy_verified_local_mod(
            &source,
            &target,
            (expected.0, &expected.1, &expected.2),
            &AtomicBool::new(false),
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&target).unwrap(), b"pre-existing bytes");
    }

    #[test]
    fn unsafe_filename_refused() {
        let bad: LocalProfile = serde_json::from_str(r#"{"installedAddons":[{"addonID":12,"installedFile":{"id":34,"fileName":"../evil.jar"}}]}"#).unwrap();
        assert!(checked_names(&bad, &pack()).is_err());
    }

    #[test]
    fn bounded_local_import_map_preserves_order_and_honors_cancellation() {
        assert!((4..=8).contains(&local_import_workers()));
        let items: Vec<usize> = (0..16).collect();
        let doubled = bounded_local_import_map(
            &items,
            local_import_workers(),
            &AtomicBool::new(false),
            |value, _stop| Ok(value * 2),
        )
        .unwrap();
        assert_eq!(doubled, (0..16).map(|value| value * 2).collect::<Vec<_>>());

        let invoked = AtomicUsize::new(0);
        let cancelled = bounded_local_import_map(
            &items,
            local_import_workers(),
            &AtomicBool::new(true),
            |value, _stop| {
                invoked.fetch_add(1, Ordering::SeqCst);
                Ok(*value)
            },
        );
        assert!(cancelled.is_err());
        assert_eq!(invoked.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn local_curseforge_mojang_asset_reuse_honors_cancellation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("CurseForge").join("Minecraft");
        let installed_profile = root.join("Instances").join("TestPack");
        let bytes = b"valid local asset bytes for cancel test";
        let hash = format!("{:x}", Sha1::digest(bytes));
        let source = root
            .join("Install/assets/objects")
            .join(&hash[..2])
            .join(&hash);
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, bytes).unwrap();

        let data_root = temp.path().join("launcher-data");
        let stage = data_root.join("instances").join("local-run.staging");
        fs::create_dir_all(stage.parent().unwrap()).unwrap();

        let result = reuse_local_curseforge_mojang_assets(
            &installed_profile,
            &stage,
            &AtomicBool::new(true),
        );
        assert!(result.is_err());
    }

    #[test]
    fn snapshot_includes_tacz_and_structures_assets() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("DeceasedCraft");
        let snapshot = temp.path().join("private-snapshot.zip");
        fs::create_dir_all(profile.join("mods")).unwrap();
        fs::create_dir_all(profile.join("tacz/tacz_default_gun")).unwrap();
        fs::create_dir_all(profile.join("structures/active")).unwrap();
        fs::create_dir_all(profile.join("saves/world")).unwrap();
        fs::write(profile.join("mods/example.jar"), b"fake jar bytes").unwrap();
        fs::write(profile.join("tacz/tacz-pre.toml"), b"gunpack = true").unwrap();
        fs::write(profile.join("tacz/tacz_default_gun/gun.json"), b"{}").unwrap();
        fs::write(profile.join("structures/active/ruin.rcst"), b"ruin").unwrap();
        fs::write(profile.join("saves/world/level.dat"), b"world").unwrap();
        fs::write(
            profile.join("minecraftinstance.json"),
            r#"{
                "name": "DeceasedCraft",
                "gameVersion": "1.20.1",
                "baseModLoader": { "name": "forge-47.4.10" },
                "installedAddons": [
                    { "addonID": 100, "installedFile": { "id": 200, "fileNameOnDisk": "example.jar" } }
                ]
            }"#,
        )
        .unwrap();

        let report =
            snapshot_installed_folder(&profile, &snapshot, &AtomicBool::new(false)).unwrap();
        assert!(report.overrides.iter().any(|p| p == "tacz/tacz-pre.toml"));
        assert!(report
            .overrides
            .iter()
            .any(|p| p == "tacz/tacz_default_gun/gun.json"));
        assert!(report
            .overrides
            .iter()
            .any(|p| p == "structures/active/ruin.rcst"));
        assert!(!report.overrides.iter().any(|p| p.starts_with("saves/")));
    }
}
