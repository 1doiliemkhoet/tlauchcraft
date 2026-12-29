use super::{
    error::{DedicatedServerError, Result},
    instance::DedicatedServerPaths,
    process::DedicatedServerManager,
    safe_fs::{metadata_is_link_or_reparse, path_is_link_or_reparse},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupFile {
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupManifest {
    pub schema_version: u32,
    pub files_count: u64,
    pub total_bytes: u64,
    pub files: Vec<BackupFile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupReport {
    pub destination: PathBuf,
    pub manifest: BackupManifest,
}

pub(crate) fn unique_suffix() -> String {
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or_default();
    format!("{}-{time}", std::process::id())
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 80
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(DedicatedServerError::InvalidConfiguration(
            "backup name must be 1-80 ASCII letters, digits, '-' or '_'".into(),
        ));
    }
    Ok(())
}

pub(crate) fn reject_link_chain(path: &Path) -> Result<()> {
    for ancestor in path.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(metadata) if metadata_is_link_or_reparse(&metadata) => {
                return Err(DedicatedServerError::InvalidConfiguration(format!(
                    "symlink/reparse point in path: {}",
                    ancestor.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(DedicatedServerError::Io(format!(
                    "inspect path component {}: {error}",
                    ancestor.display()
                )));
            }
        }
    }
    Ok(())
}

pub(crate) fn walk_regular_files(root: &Path) -> Result<Vec<(String, PathBuf)>> {
    reject_link_chain(root)?;
    let metadata = fs::symlink_metadata(root)?;
    if !metadata.is_dir() || metadata_is_link_or_reparse(&metadata) {
        return Err(DedicatedServerError::InvalidConfiguration(format!(
            "expected a real directory: {}",
            root.display()
        )));
    }
    let mut stack = vec![root.to_path_buf()];
    let mut files = Vec::new();
    while let Some(directory) = stack.pop() {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            if metadata_is_link_or_reparse(&metadata) {
                return Err(DedicatedServerError::InvalidConfiguration(format!(
                    "symlink/reparse point in world tree: {}",
                    path.display()
                )));
            }
            if metadata.is_dir() {
                stack.push(path);
            } else if metadata.is_file() {
                let relative = path.strip_prefix(root).map_err(|error| {
                    DedicatedServerError::InvalidConfiguration(error.to_string())
                })?;
                let normalized = relative.to_string_lossy().replace('\\', "/");
                if !safe_relative_path(&normalized) {
                    return Err(DedicatedServerError::InvalidConfiguration(format!(
                        "unsafe relative world path: {normalized}"
                    )));
                }
                files.push((normalized, path));
            } else {
                return Err(DedicatedServerError::InvalidConfiguration(format!(
                    "special filesystem entry in world: {}",
                    path.display()
                )));
            }
        }
    }
    files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(files)
}

pub(crate) fn safe_relative_path(value: &str) -> bool {
    if value.is_empty() || value.contains('\\') || value.contains(':') {
        return false;
    }
    let path = Path::new(value);
    !path.is_absolute()
        && value
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn copy_and_hash(source: &Path, destination: &Path) -> Result<(String, u64)> {
    if path_is_link_or_reparse(source)? || path_is_link_or_reparse(destination)? {
        return Err(DedicatedServerError::InvalidConfiguration(
            "link/reparse point rejected while copying backup".into(),
        ));
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
        reject_link_chain(parent)?;
    }
    let mut input = File::open(source)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        output.write_all(&buffer[..count])?;
        hasher.update(&buffer[..count]);
        total = total.checked_add(count as u64).ok_or_else(|| {
            DedicatedServerError::InvalidConfiguration("backup byte count overflow".into())
        })?;
    }
    output.sync_all()?;
    Ok((format!("{:x}", hasher.finalize()), total))
}

#[cfg(windows)]
pub(crate) fn publish_dir_noclobber(source: &Path, destination: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "Kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    let from: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    let result = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) };
    if result == 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::AlreadyExists || error.raw_os_error() == Some(183) {
            return Err(DedicatedServerError::BackupDestinationExists(
                destination.display().to_string(),
            ));
        }
        return Err(DedicatedServerError::Io(error.to_string()));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn publish_dir_noclobber(source: &Path, destination: &Path) -> Result<()> {
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int};
    use std::os::unix::ffi::OsStrExt;
    extern "C" {
        fn renameat2(
            olddirfd: c_int,
            oldpath: *const c_char,
            newdirfd: c_int,
            newpath: *const c_char,
            flags: u32,
        ) -> c_int;
    }
    const AT_FDCWD: c_int = -100;
    const RENAME_NOREPLACE: u32 = 1;
    let from = CString::new(source.as_os_str().as_bytes())
        .map_err(|error| DedicatedServerError::Io(error.to_string()))?;
    let to = CString::new(destination.as_os_str().as_bytes())
        .map_err(|error| DedicatedServerError::Io(error.to_string()))?;
    let result = unsafe {
        renameat2(
            AT_FDCWD,
            from.as_ptr(),
            AT_FDCWD,
            to.as_ptr(),
            RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            Err(DedicatedServerError::BackupDestinationExists(
                destination.display().to_string(),
            ))
        } else {
            Err(DedicatedServerError::Io(error.to_string()))
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn publish_dir_noclobber(source: &Path, destination: &Path) -> Result<()> {
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int};
    use std::os::unix::ffi::OsStrExt;
    extern "C" {
        fn renamex_np(from: *const c_char, to: *const c_char, flags: c_int) -> c_int;
    }
    const RENAME_EXCL: c_int = 0x00000004;
    let from = CString::new(source.as_os_str().as_bytes())
        .map_err(|error| DedicatedServerError::Io(error.to_string()))?;
    let to = CString::new(destination.as_os_str().as_bytes())
        .map_err(|error| DedicatedServerError::Io(error.to_string()))?;
    if unsafe { renamex_np(from.as_ptr(), to.as_ptr(), RENAME_EXCL) } == 0 {
        Ok(())
    } else {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            Err(DedicatedServerError::BackupDestinationExists(
                destination.display().to_string(),
            ))
        } else {
            Err(DedicatedServerError::Io(error.to_string()))
        }
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub(crate) fn publish_dir_noclobber(source: &Path, destination: &Path) -> Result<()> {
    if fs::symlink_metadata(destination).is_ok() {
        return Err(DedicatedServerError::BackupDestinationExists(
            destination.display().to_string(),
        ));
    }
    fs::rename(source, destination)?;
    Ok(())
}

/// Stop-and-copy backup. The server must be in the explicit Stopped state.
/// The destination is atomically published without replacing an existing backup.
pub fn backup_world(
    paths: &DedicatedServerPaths,
    backup_name: &str,
    manager: &DedicatedServerManager,
) -> Result<BackupReport> {
    manager.with_stopped(DedicatedServerError::BackupWorldBusy, || {
        backup_world_stopped(paths, backup_name)
    })
}

fn backup_world_stopped(paths: &DedicatedServerPaths, backup_name: &str) -> Result<BackupReport> {
    validate_name(backup_name)?;
    reject_link_chain(&paths.world)?;
    reject_link_chain(&paths.backups)?;
    if path_is_link_or_reparse(&paths.backups)? || !paths.backups.is_dir() {
        return Err(DedicatedServerError::InvalidConfiguration(
            "backup root is missing or unsafe".into(),
        ));
    }
    let world = fs::canonicalize(&paths.world).map_err(|error| {
        DedicatedServerError::Io(format!(
            "canonicalize world {}: {error}",
            paths.world.display()
        ))
    })?;
    let backup_root = fs::canonicalize(&paths.backups).map_err(|error| {
        DedicatedServerError::Io(format!(
            "canonicalize backup root {}: {error}",
            paths.backups.display()
        ))
    })?;
    if backup_root.starts_with(&world) || world.starts_with(&backup_root) {
        return Err(DedicatedServerError::InvalidConfiguration(
            "world and backup roots must be separate trees".into(),
        ));
    }
    let destination = backup_root.join(backup_name);
    if fs::symlink_metadata(&destination).is_ok() {
        return Err(DedicatedServerError::BackupDestinationExists(
            destination.display().to_string(),
        ));
    }

    let staging = backup_root.join(format!(".{backup_name}.staging-{}", unique_suffix()));
    fs::create_dir(&staging)?;
    let result = (|| -> Result<BackupManifest> {
        let staging_world = staging.join("world");
        fs::create_dir(&staging_world)?;
        let files = walk_regular_files(&world)?;
        let mut manifest_files = Vec::with_capacity(files.len());
        let mut total_bytes = 0u64;
        for (relative, source) in files {
            let target = staging_world.join(&relative);
            let (sha256, bytes) = copy_and_hash(&source, &target)?;
            total_bytes = total_bytes.checked_add(bytes).ok_or_else(|| {
                DedicatedServerError::InvalidConfiguration("backup byte count overflow".into())
            })?;
            manifest_files.push(BackupFile {
                path: relative,
                sha256,
                bytes,
            });
        }
        let manifest = BackupManifest {
            schema_version: 1,
            files_count: manifest_files.len() as u64,
            total_bytes,
            files: manifest_files,
        };
        let manifest_path = staging.join("manifest.json");
        let bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|error| DedicatedServerError::BackupCorrupt(error.to_string()))?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(manifest_path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        publish_dir_noclobber(&staging, &destination)?;
        Ok(manifest)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result.map(|manifest| BackupReport {
        destination,
        manifest,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dedicated::instance::create_instance;

    fn paths() -> (tempfile::TempDir, DedicatedServerPaths) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = create_instance(tmp.path(), "server_backup", "Backup fixture").unwrap();
        fs::write(paths.world.join("level.dat"), b"level-data").unwrap();
        fs::create_dir_all(paths.world.join("playerdata")).unwrap();
        fs::write(paths.world.join("playerdata/player.dat"), b"player-data").unwrap();
        (tmp, paths)
    }

    #[test]
    fn backup_requires_stopped_state() {
        let (_tmp, paths) = paths();
        let mut manager = DedicatedServerManager::new();
        manager.simulate_running_for_test();
        let error = backup_world(&paths, "snapshot", &manager).unwrap_err();
        assert_eq!(error.code(), "BACKUP_WORLD_BUSY");
    }

    #[test]
    fn backup_manifest_hashes_real_files_and_is_no_clobber() {
        let (_tmp, paths) = paths();
        let manager = DedicatedServerManager::new();
        let report = backup_world(&paths, "snapshot", &manager).unwrap();
        assert_eq!(report.manifest.files_count, 2);
        assert_eq!(report.manifest.total_bytes, 21);
        assert_eq!(
            fs::read(report.destination.join("world/level.dat")).unwrap(),
            b"level-data"
        );
        let error = backup_world(&paths, "snapshot", &manager).unwrap_err();
        assert_eq!(error.code(), "BACKUP_DESTINATION_EXISTS");
    }
}
