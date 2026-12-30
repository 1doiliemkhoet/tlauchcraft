use super::{
    error::{DedicatedServerError, Result},
    safe_fs::path_is_link_or_reparse,
};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

fn checked_eula_path(pack_root: &Path) -> Result<PathBuf> {
    if path_is_link_or_reparse(pack_root)? || !pack_root.is_dir() {
        return Err(DedicatedServerError::InvalidConfiguration(
            "server pack root is missing or unsafe".into(),
        ));
    }
    let path = pack_root.join("eula.txt");
    if path_is_link_or_reparse(&path)? {
        return Err(DedicatedServerError::InvalidConfiguration(
            "eula.txt must not be a symlink/reparse point".into(),
        ));
    }
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        if !metadata.is_file() {
            return Err(DedicatedServerError::InvalidConfiguration(
                "eula.txt must be a regular file".into(),
            ));
        }
    }
    Ok(path)
}

/// Returns true only when the pack's eula.txt explicitly contains eula=true.
pub fn is_eula_accepted(pack_root: &Path) -> Result<bool> {
    let path = checked_eula_path(pack_root)?;
    if !path.exists() {
        return Ok(false);
    }
    let content = fs::read_to_string(path)?;
    Ok(content.lines().any(|line| {
        line.split_once('=').is_some_and(|(key, value)| {
            key.trim().eq_ignore_ascii_case("eula") && value.trim().eq_ignore_ascii_case("true")
        })
    }))
}

/// Atomically writes the explicit EULA acceptance marker and returns its path.
pub fn accept_eula(pack_root: &Path) -> Result<PathBuf> {
    let path = checked_eula_path(pack_root)?;
    let temp = pack_root.join(format!(".eula-{}.tmp", std::process::id()));
    if path_is_link_or_reparse(&temp)? {
        return Err(DedicatedServerError::InvalidConfiguration(
            "temporary EULA path is unsafe".into(),
        ));
    }
    let result = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(b"eula=true\n")?;
        file.sync_all()?;
        drop(file);
        replace_file(&temp, &path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result?;
    Ok(path)
}

#[cfg(windows)]
fn replace_file(from: &Path, to: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "Kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    let from: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    if unsafe {
        MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(DedicatedServerError::Io(
            std::io::Error::last_os_error().to_string(),
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn replace_file(from: &Path, to: &Path) -> Result<()> {
    fs::rename(from, to)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_and_reads_eula() {
        let temp = tempfile::tempdir().unwrap();
        assert!(!is_eula_accepted(temp.path()).unwrap());
        let path = accept_eula(temp.path()).unwrap();
        assert_eq!(path, temp.path().join("eula.txt"));
        assert!(is_eula_accepted(temp.path()).unwrap());
        assert_eq!(fs::read_to_string(path).unwrap(), "eula=true\n");
    }

    #[test]
    fn rejects_eula_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let outside = temp.path().join("outside");
        fs::write(&outside, "eula=true\n").unwrap();
        let link = temp.path().join("eula.txt");
        #[cfg(unix)]
        if std::os::unix::fs::symlink(&outside, &link).is_err() {
            return;
        }
        #[cfg(windows)]
        if std::os::windows::fs::symlink_file(&outside, &link).is_err() {
            return;
        }
        assert!(accept_eula(temp.path()).is_err());
    }
}
