use super::{
    error::{DedicatedServerError, Result},
    safe_fs::path_is_link_or_reparse,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DedicatedServerManifest {
    pub schema_version: u32,
    pub server_id: String,
    pub display_name: String,
    pub minecraft_version: String,
    pub loader: String,
    pub created_unix_ms: u128,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DedicatedServerPaths {
    pub root: PathBuf,
    pub manifest: PathBuf,
    pub server_pack: PathBuf,
    pub runtime: PathBuf,
    pub world: PathBuf,
    pub logs: PathBuf,
    pub backups: PathBuf,
    pub metadata: PathBuf,
}

pub fn validate_server_id(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(DedicatedServerError::InvalidConfiguration(
            "server_id must be 1-64 ASCII letters, digits, '-' or '_'".into(),
        ));
    }
    Ok(())
}

fn reject_link(path: &Path) -> Result<()> {
    if path_is_link_or_reparse(path)? {
        return Err(DedicatedServerError::InvalidConfiguration(format!(
            "reparse/symlink path rejected: {}",
            path.display()
        )));
    }
    Ok(())
}

/// Creates a server tree under a dedicated root, never under the client instances directory.
/// The instance directory is created with create_dir (not create_dir_all), so an existing
/// server or a pre-planted link is never silently reused.
pub fn create_instance(
    dedicated_root: &Path,
    server_id: &str,
    display_name: &str,
) -> Result<DedicatedServerPaths> {
    validate_server_id(server_id)?;
    if display_name.trim().is_empty()
        || display_name.len() > 128
        || display_name.chars().any(char::is_control)
    {
        return Err(DedicatedServerError::InvalidConfiguration(
            "display_name must be 1-128 printable characters".into(),
        ));
    }
    fs::create_dir_all(dedicated_root)?;
    reject_link(dedicated_root)?;
    let base = fs::canonicalize(dedicated_root)?;
    let root = base.join(server_id);
    if root.exists() {
        return Err(DedicatedServerError::InstanceExists(server_id.into()));
    }
    fs::create_dir(&root)?;
    let paths = DedicatedServerPaths {
        manifest: root.join("server.json"),
        server_pack: root.join("server-pack"),
        runtime: root.join("runtime"),
        world: root.join("world"),
        logs: root.join("logs"),
        backups: root.join("backups"),
        metadata: root.join("metadata"),
        root,
    };
    let create_result = (|| -> Result<()> {
        for dir in [
            &paths.server_pack,
            &paths.runtime,
            &paths.world,
            &paths.logs,
            &paths.backups,
            &paths.metadata,
        ] {
            fs::create_dir(dir)?;
        }
        let created = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| DedicatedServerError::Io(e.to_string()))?
            .as_millis();
        let manifest = DedicatedServerManifest {
            schema_version: 1,
            server_id: server_id.into(),
            display_name: display_name.into(),
            minecraft_version: "1.20.1".into(),
            loader: "forge".into(),
            created_unix_ms: created,
        };
        let bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|e| DedicatedServerError::InvalidConfiguration(e.to_string()))?;
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&paths.manifest)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = create_result {
        let _ = fs::remove_dir_all(&paths.root);
        return Err(error);
    }
    Ok(paths)
}

/// Detects a legacy world stored directly in the imported pack root.
/// It is returned only when level.dat exists and the managed world is not already present.
pub fn detect_legacy_pack_world(paths: &DedicatedServerPaths) -> Result<Option<PathBuf>> {
    if path_is_link_or_reparse(&paths.server_pack)? || !paths.server_pack.is_dir() {
        return Ok(None);
    }
    let candidate = paths.server_pack.join("world");
    if path_is_link_or_reparse(&candidate)? {
        return Err(DedicatedServerError::InvalidConfiguration(
            "legacy pack world must not be a symlink/reparse point".into(),
        ));
    }
    let level = candidate.join("level.dat");
    if path_is_link_or_reparse(&level)? {
        return Err(DedicatedServerError::InvalidConfiguration(
            "legacy level.dat must not be a symlink/reparse point".into(),
        ));
    }
    let managed_level = paths.world.join("level.dat");
    if path_is_link_or_reparse(&managed_level)? {
        return Err(DedicatedServerError::InvalidConfiguration(
            "managed level.dat must not be a symlink/reparse point".into(),
        ));
    }
    if level.is_file() && !managed_level.exists() {
        Ok(Some(candidate))
    } else {
        Ok(None)
    }
}

/// Lists only validated server instances directly beneath dedicated_root.
/// Reparse points, symlinks, malformed manifests and directories escaping the root are ignored.
pub fn list_instances(dedicated_root: &Path) -> Result<Vec<DedicatedServerManifest>> {
    reject_link(dedicated_root)?;
    let root_meta = fs::symlink_metadata(dedicated_root)?;
    if !root_meta.is_dir() {
        return Err(DedicatedServerError::InvalidConfiguration(
            "dedicated server root is not a directory".into(),
        ));
    }
    let base = fs::canonicalize(dedicated_root)?;
    let mut manifests = Vec::new();
    for entry in fs::read_dir(&base)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if validate_server_id(&name).is_err() {
            continue;
        }
        let directory = entry.path();
        let metadata = fs::symlink_metadata(&directory)?;
        if !metadata.is_dir() || super::safe_fs::metadata_is_link_or_reparse(&metadata) {
            continue;
        }
        let canonical = match fs::canonicalize(&directory) {
            Ok(path) if path.starts_with(&base) => path,
            _ => continue,
        };
        let manifest_path = canonical.join("server.json");
        let manifest_meta = match fs::symlink_metadata(&manifest_path) {
            Ok(meta) if meta.is_file() && !super::safe_fs::metadata_is_link_or_reparse(&meta) => {
                meta
            }
            _ => continue,
        };
        let _ = manifest_meta;
        let manifest_canonical = match fs::canonicalize(&manifest_path) {
            Ok(path) if path.starts_with(&base) => path,
            _ => continue,
        };
        let manifest = match fs::read(&manifest_canonical)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<DedicatedServerManifest>(&bytes).ok())
        {
            Some(manifest) => manifest,
            None => continue,
        };
        if manifest.schema_version == 1
            && manifest.server_id == name
            && validate_server_id(&manifest.server_id).is_ok()
        {
            manifests.push(manifest);
        }
    }
    manifests.sort_by(|left, right| left.server_id.cmp(&right.server_id));
    Ok(manifests)
}

pub fn open_instance(dedicated_root: &Path, server_id: &str) -> Result<DedicatedServerPaths> {
    validate_server_id(server_id)?;
    reject_link(dedicated_root)?;
    let base = fs::canonicalize(dedicated_root)?;
    let instance_path = base.join(server_id);
    reject_link(&instance_path)?;
    let root = fs::canonicalize(&instance_path)?;
    if !root.starts_with(&base) || !root.is_dir() {
        return Err(DedicatedServerError::InvalidConfiguration(
            "server root escaped dedicated-servers".into(),
        ));
    }
    reject_link(&root)?;
    let manifest_path = root.join("server.json");
    reject_link(&manifest_path)?;
    let manifest: DedicatedServerManifest = serde_json::from_slice(&fs::read(&manifest_path)?)
        .map_err(|e| DedicatedServerError::InvalidConfiguration(e.to_string()))?;
    if manifest.server_id != server_id || manifest.schema_version != 1 {
        return Err(DedicatedServerError::InvalidConfiguration(
            "server.json identity/schema mismatch".into(),
        ));
    }
    let paths = DedicatedServerPaths {
        manifest: manifest_path,
        server_pack: root.join("server-pack"),
        runtime: root.join("runtime"),
        world: root.join("world"),
        logs: root.join("logs"),
        backups: root.join("backups"),
        metadata: root.join("metadata"),
        root,
    };
    for path in [
        &paths.server_pack,
        &paths.runtime,
        &paths.world,
        &paths.logs,
        &paths.backups,
        &paths.metadata,
    ] {
        reject_link(path)?;
        if !path.is_dir() {
            return Err(DedicatedServerError::InvalidConfiguration(format!(
                "missing server directory: {}",
                path.display()
            )));
        }
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn creates_isolated_directory_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let p = create_instance(tmp.path(), "server_01", "Forge server").unwrap();
        for dir in [
            &p.server_pack,
            &p.runtime,
            &p.world,
            &p.logs,
            &p.backups,
            &p.metadata,
        ] {
            assert!(dir.is_dir());
        }
        assert!(p.manifest.is_file());
        assert!(open_instance(tmp.path(), "server_01").is_ok());
        assert!(create_instance(tmp.path(), "server_01", "duplicate").is_err());
    }
    #[test]
    fn detects_legacy_pack_world_only_when_managed_world_is_empty() {
        let temp = tempfile::tempdir().unwrap();
        let paths = create_instance(temp.path(), "legacy", "Legacy").unwrap();
        let legacy = paths.server_pack.join("world");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("level.dat"), b"legacy").unwrap();
        assert_eq!(
            detect_legacy_pack_world(&paths).unwrap(),
            Some(legacy.clone())
        );
        fs::write(paths.world.join("level.dat"), b"managed").unwrap();
        assert_eq!(detect_legacy_pack_world(&paths).unwrap(), None);
    }

    #[test]
    fn rejects_unsafe_ids() {
        let too_long = "x".repeat(65);
        for id in ["../client", "C:\\server", "", "a/b", too_long.as_str()] {
            assert!(validate_server_id(id).is_err(), "{id}");
        }
    }

    #[test]
    fn lists_only_valid_instances_in_stable_order() {
        let tmp = tempfile::tempdir().unwrap();
        create_instance(tmp.path(), "zeta", "Zeta").unwrap();
        create_instance(tmp.path(), "alpha", "Alpha").unwrap();
        fs::create_dir(tmp.path().join("invalid")).unwrap();
        fs::write(tmp.path().join("invalid/server.json"), b"{not json").unwrap();
        let listed = list_instances(tmp.path()).unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|item| item.server_id.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "zeta"]
        );
    }

    #[test]
    fn list_instances_ignores_symlinked_instance_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        create_instance(outside.path(), "outside", "Outside").unwrap();
        let link = tmp.path().join("linked");
        #[cfg(windows)]
        if std::os::windows::fs::symlink_dir(outside.path().join("outside"), &link).is_err() {
            return;
        }
        #[cfg(unix)]
        if std::os::unix::fs::symlink(outside.path().join("outside"), &link).is_err() {
            return;
        }
        #[cfg(not(any(windows, unix)))]
        return;
        assert!(list_instances(tmp.path()).unwrap().is_empty());
    }
}
