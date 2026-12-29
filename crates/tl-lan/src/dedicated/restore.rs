use super::{
    backup::{
        publish_dir_noclobber, reject_link_chain, safe_relative_path, unique_suffix,
        walk_regular_files, BackupManifest,
    },
    error::{DedicatedServerError, Result},
    process::DedicatedServerManager,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    pub files_count: u64,
    pub total_bytes: u64,
    /// Existing world is preserved at this path; it is never deleted by restore.
    pub preserved_world: Option<PathBuf>,
}

fn hash_file(path: &Path) -> Result<(String, u64)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
        total = total
            .checked_add(count as u64)
            .ok_or_else(|| DedicatedServerError::BackupCorrupt("file size overflow".into()))?;
    }
    Ok((format!("{:x}", hasher.finalize()), total))
}

fn verify_backup(backup: &Path) -> Result<(BackupManifest, Vec<(String, PathBuf)>)> {
    reject_link_chain(backup)?;
    if !backup.is_dir() {
        return Err(DedicatedServerError::BackupCorrupt(
            "backup root is missing or not a directory".into(),
        ));
    }
    for entry in fs::read_dir(backup)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        reject_link_chain(&path)?;
        let metadata = fs::symlink_metadata(&path)?;
        match name.as_str() {
            "world" if metadata.is_dir() => {}
            "manifest.json" if metadata.is_file() => {}
            _ => {
                return Err(DedicatedServerError::BackupCorrupt(format!(
                    "unexpected or unsafe backup root entry: {name}"
                )));
            }
        }
    }
    let manifest_path = backup.join("manifest.json");
    reject_link_chain(&manifest_path)?;
    if !manifest_path.is_file() {
        return Err(DedicatedServerError::BackupCorrupt(
            "manifest.json is missing".into(),
        ));
    }
    let manifest: BackupManifest = serde_json::from_slice(&fs::read(&manifest_path)?)
        .map_err(|error| DedicatedServerError::BackupCorrupt(error.to_string()))?;
    if manifest.schema_version != 1 || manifest.files_count != manifest.files.len() as u64 {
        return Err(DedicatedServerError::BackupCorrupt(
            "manifest schema or files_count mismatch".into(),
        ));
    }

    let world = backup.join("world");
    let actual = walk_regular_files(&world)
        .map_err(|error| DedicatedServerError::BackupCorrupt(error.to_string()))?;
    let actual_map: BTreeMap<String, PathBuf> = actual.into_iter().collect();
    let mut expected = BTreeSet::new();
    let mut total = 0u64;
    for item in &manifest.files {
        if !safe_relative_path(&item.path)
            || item.sha256.len() != 64
            || !item.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
            || !expected.insert(item.path.clone())
        {
            return Err(DedicatedServerError::BackupCorrupt(format!(
                "invalid or duplicate manifest entry: {}",
                item.path
            )));
        }
        let source = actual_map.get(&item.path).ok_or_else(|| {
            DedicatedServerError::BackupCorrupt(format!("missing file: {}", item.path))
        })?;
        let (hash, bytes) = hash_file(source)?;
        if !hash.eq_ignore_ascii_case(&item.sha256) || bytes != item.bytes {
            return Err(DedicatedServerError::BackupCorrupt(format!(
                "SHA-256/size mismatch: {}",
                item.path
            )));
        }
        total = total.checked_add(bytes).ok_or_else(|| {
            DedicatedServerError::BackupCorrupt("manifest byte count overflow".into())
        })?;
    }
    if expected.len() != actual_map.len()
        || actual_map.keys().any(|path| !expected.contains(path))
        || total != manifest.total_bytes
    {
        return Err(DedicatedServerError::BackupCorrupt(
            "manifest does not describe the complete backup tree".into(),
        ));
    }
    Ok((manifest, actual_map.into_iter().collect()))
}

fn copy_verified_tree(
    files: &[(String, PathBuf)],
    manifest: &BackupManifest,
    destination: &Path,
) -> Result<()> {
    for (relative, source) in files {
        let target = destination.join(relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
            reject_link_chain(parent)?;
        }
        reject_link_chain(source)?;
        let expected = manifest
            .files
            .iter()
            .find(|item| item.path == *relative)
            .ok_or_else(|| {
                DedicatedServerError::BackupCorrupt(format!("missing manifest entry: {relative}"))
            })?;
        let mut input = File::open(source)?;
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)?;
        let mut buffer = [0u8; 64 * 1024];
        let mut hasher = Sha256::new();
        let mut total = 0u64;
        loop {
            let count = input.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            output.write_all(&buffer[..count])?;
            hasher.update(&buffer[..count]);
            total = total.checked_add(count as u64).ok_or_else(|| {
                DedicatedServerError::BackupCorrupt("restore byte count overflow".into())
            })?;
        }
        output.sync_all()?;
        let copied_hash = format!("{:x}", hasher.finalize());
        if !copied_hash.eq_ignore_ascii_case(&expected.sha256) || total != expected.bytes {
            return Err(DedicatedServerError::BackupCorrupt(format!(
                "backup changed during restore staging: {relative}"
            )));
        }
    }
    Ok(())
}

/// Verifies every manifest hash before touching the destination. An existing world is
/// atomically moved to a unique world.pre-restore-* sibling and retained after success.
pub fn restore_world(
    backup: &Path,
    world: &Path,
    manager: &DedicatedServerManager,
) -> Result<RestoreReport> {
    manager.with_stopped(DedicatedServerError::BackupWorldBusy, || {
        restore_world_stopped(backup, world)
    })
}

fn restore_world_stopped(backup: &Path, world: &Path) -> Result<RestoreReport> {
    // Hash verification completes before creating a staging or changing the old world.
    let (manifest, files) = verify_backup(backup)?;
    let parent = world.parent().ok_or_else(|| {
        DedicatedServerError::InvalidConfiguration("world path must have a parent".into())
    })?;
    reject_link_chain(parent)?;
    if !parent.is_dir() {
        return Err(DedicatedServerError::InvalidConfiguration(
            "world parent directory is missing".into(),
        ));
    }
    reject_link_chain(world)?;
    let world_exists = match fs::symlink_metadata(world) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    if world_exists {
        if !world.is_dir() {
            return Err(DedicatedServerError::WorldRestoreConflict(
                world.display().to_string(),
            ));
        }
        let _ = walk_regular_files(world)?;
    }

    let suffix = unique_suffix();
    let staging = parent.join(format!(".world.restore-staging-{suffix}"));
    fs::create_dir(&staging)?;
    if let Err(error) = copy_verified_tree(&files, &manifest, &staging) {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }

    let preserved = if world_exists {
        let old = parent.join(format!("world.pre-restore-{suffix}"));
        if let Err(error) = publish_dir_noclobber(world, &old) {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }
        Some(old)
    } else {
        None
    };

    if let Err(error) = publish_dir_noclobber(&staging, world) {
        if let Some(old) = &preserved {
            let _ = publish_dir_noclobber(old, world);
        }
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }

    Ok(RestoreReport {
        files_count: manifest.files_count,
        total_bytes: manifest.total_bytes,
        preserved_world: preserved,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dedicated::{
        backup::backup_world, instance::create_instance, process::DedicatedServerManager,
    };

    #[test]
    fn restore_verifies_hashes_and_preserves_previous_world() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = create_instance(tmp.path(), "restore_server", "Restore fixture").unwrap();
        fs::write(paths.world.join("level.dat"), b"old-world").unwrap();
        let manager = DedicatedServerManager::new();
        let backup = backup_world(&paths, "good", &manager).unwrap();
        fs::write(paths.world.join("level.dat"), b"mutated-world").unwrap();
        let report = restore_world(&backup.destination, &paths.world, &manager).unwrap();
        assert_eq!(
            fs::read(paths.world.join("level.dat")).unwrap(),
            b"old-world"
        );
        let preserved = report.preserved_world.unwrap();
        assert_eq!(
            fs::read(preserved.join("level.dat")).unwrap(),
            b"mutated-world"
        );
        assert!(preserved.is_dir());
    }

    #[test]
    fn corrupt_backup_is_rejected_before_old_world_is_touched() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = create_instance(tmp.path(), "corrupt_server", "Corrupt fixture").unwrap();
        fs::write(paths.world.join("level.dat"), b"original-world").unwrap();
        let manager = DedicatedServerManager::new();
        let backup = backup_world(&paths, "corrupt", &manager).unwrap();
        fs::write(backup.destination.join("world/level.dat"), b"tampered").unwrap();
        let error = restore_world(&backup.destination, &paths.world, &manager).unwrap_err();
        assert_eq!(error.code(), "BACKUP_CORRUPT");
        assert_eq!(
            fs::read(paths.world.join("level.dat")).unwrap(),
            b"original-world"
        );
    }

    #[test]
    fn restore_requires_stopped_state() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = create_instance(tmp.path(), "busy_restore", "Busy fixture").unwrap();
        let mut manager = DedicatedServerManager::new();
        let backup = backup_world(&paths, "empty", &manager).unwrap();
        manager.simulate_running_for_test();
        let error = restore_world(&backup.destination, &paths.world, &manager).unwrap_err();
        assert_eq!(error.code(), "BACKUP_WORLD_BUSY");
    }
}
