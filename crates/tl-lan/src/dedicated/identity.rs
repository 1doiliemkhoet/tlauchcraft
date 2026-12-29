use super::{
    error::{DedicatedServerError, Result},
    process::DedicatedServerManager,
    safe_fs::path_is_link_or_reparse,
};
use std::{
    fs,
    path::{Path, PathBuf},
};
/// The vanilla offline UUID implementation is owned exclusively by tl-core.
pub fn offline_player_uuid(username: &str) -> Result<String> {
    tl_core::identity::vanilla_offline_server_uuid(username)
        .map(|uuid| uuid.to_string())
        .map_err(|error| DedicatedServerError::InvalidConfiguration(error.to_string()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerIdentityRename {
    pub old_uuid: String,
    pub new_uuid: String,
    pub moved_files: Vec<PathBuf>,
}

fn rename_noclobber(source: &Path, destination: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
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
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        fs::hard_link(source, destination)?;
        fs::remove_file(source)
    }
}

/// Reassigns the vanilla offline player files after a username change.
/// Must only be called while the server is fully Stopped. Existing target UUID files
/// are never overwritten; the three-file operation rolls back earlier moves on failure.
pub fn rename_player_files(
    world: &Path,
    old_username: &str,
    new_username: &str,
    manager: &DedicatedServerManager,
) -> Result<PlayerIdentityRename> {
    manager.with_stopped(
        DedicatedServerError::InvalidConfiguration(
            "player identity rename requires server state Stopped".into(),
        ),
        || rename_player_files_stopped(world, old_username, new_username),
    )
}

fn rename_player_files_stopped(
    world: &Path,
    old_username: &str,
    new_username: &str,
) -> Result<PlayerIdentityRename> {
    if path_is_link_or_reparse(world)? || !world.is_dir() {
        return Err(DedicatedServerError::InvalidConfiguration(
            "world directory is missing or unsafe".into(),
        ));
    }
    let old_uuid = tl_core::identity::vanilla_offline_server_uuid(old_username)
        .map_err(|error| DedicatedServerError::InvalidConfiguration(error.to_string()))?
        .to_string();
    let new_uuid = tl_core::identity::vanilla_offline_server_uuid(new_username)
        .map_err(|error| DedicatedServerError::InvalidConfiguration(error.to_string()))?
        .to_string();
    if old_uuid == new_uuid {
        return Ok(PlayerIdentityRename {
            old_uuid,
            new_uuid,
            moved_files: Vec::new(),
        });
    }

    let areas = [
        ("playerdata", "dat"),
        ("advancements", "json"),
        ("stats", "json"),
    ];
    let mut pairs = Vec::new();
    for (directory, extension) in areas {
        let parent = world.join(directory);
        if path_is_link_or_reparse(&parent)? {
            return Err(DedicatedServerError::InvalidConfiguration(format!(
                "unsafe player identity directory: {}",
                parent.display()
            )));
        }
        let source = parent.join(format!("{old_uuid}.{extension}"));
        let destination = parent.join(format!("{new_uuid}.{extension}"));
        if path_is_link_or_reparse(&source)? {
            return Err(DedicatedServerError::InvalidConfiguration(format!(
                "unsafe player identity source: {}",
                source.display()
            )));
        }
        if path_is_link_or_reparse(&destination)? || destination.exists() {
            return Err(DedicatedServerError::PlayerUuidConflict(
                destination.display().to_string(),
            ));
        }
        if source.exists() {
            let metadata = fs::symlink_metadata(&source)?;
            if !metadata.is_file() {
                return Err(DedicatedServerError::InvalidConfiguration(format!(
                    "player identity source is not a regular file: {}",
                    source.display()
                )));
            }
            pairs.push((source, destination));
        }
    }

    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (source, destination) in pairs {
        if let Err(error) = rename_noclobber(&source, &destination) {
            for (original, current) in moved.iter().rev() {
                let _ = rename_noclobber(current, original);
            }
            return Err(DedicatedServerError::Io(error.to_string()));
        }
        moved.push((source, destination));
    }

    Ok(PlayerIdentityRename {
        old_uuid,
        new_uuid,
        moved_files: moved
            .into_iter()
            .map(|(_, destination)| destination)
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_tl_core_uuid_and_moves_all_vanilla_player_files() {
        let tmp = tempfile::tempdir().unwrap();
        let world = tmp.path();
        let old = "PlayerOld";
        let new = "PlayerNew";
        let old_uuid = tl_core::identity::vanilla_offline_server_uuid(old).unwrap();
        let new_uuid = tl_core::identity::vanilla_offline_server_uuid(new).unwrap();
        for (dir, ext) in [
            ("playerdata", "dat"),
            ("advancements", "json"),
            ("stats", "json"),
        ] {
            fs::create_dir_all(world.join(dir)).unwrap();
            fs::write(
                world.join(dir).join(format!("{old_uuid}.{ext}")),
                b"player-state",
            )
            .unwrap();
        }
        let manager = DedicatedServerManager::new();
        let result = rename_player_files(world, old, new, &manager).unwrap();
        assert_eq!(result.new_uuid, new_uuid.to_string());
        assert_eq!(result.moved_files.len(), 3);
        for (dir, ext) in [
            ("playerdata", "dat"),
            ("advancements", "json"),
            ("stats", "json"),
        ] {
            assert!(!world.join(dir).join(format!("{old_uuid}.{ext}")).exists());
            assert_eq!(
                fs::read(world.join(dir).join(format!("{new_uuid}.{ext}"))).unwrap(),
                b"player-state"
            );
        }
    }

    #[test]
    fn rejects_rename_while_server_is_not_stopped() {
        let tmp = tempfile::tempdir().unwrap();
        let mut manager = DedicatedServerManager::new();
        manager.simulate_running_for_test();
        let error = rename_player_files(tmp.path(), "OldName", "NewName", &manager).unwrap_err();
        assert!(error.to_string().contains("Stopped"));
    }

    #[test]
    fn refuses_existing_destination_uuid_files() {
        let tmp = tempfile::tempdir().unwrap();
        let old_uuid = tl_core::identity::vanilla_offline_server_uuid("OldName").unwrap();
        let new_uuid = tl_core::identity::vanilla_offline_server_uuid("NewName").unwrap();
        fs::create_dir_all(tmp.path().join("playerdata")).unwrap();
        fs::write(
            tmp.path()
                .join("playerdata")
                .join(format!("{old_uuid}.dat")),
            b"old",
        )
        .unwrap();
        fs::write(
            tmp.path()
                .join("playerdata")
                .join(format!("{new_uuid}.dat")),
            b"existing",
        )
        .unwrap();
        let manager = DedicatedServerManager::new();
        let error = rename_player_files(tmp.path(), "OldName", "NewName", &manager).unwrap_err();
        assert_eq!(error.code(), "PLAYER_UUID_CONFLICT");
        assert_eq!(
            fs::read(
                tmp.path()
                    .join("playerdata")
                    .join(format!("{old_uuid}.dat"))
            )
            .unwrap(),
            b"old"
        );
    }
}
