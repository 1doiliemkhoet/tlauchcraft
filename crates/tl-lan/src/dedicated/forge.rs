use super::{
    error::{DedicatedServerError, Result},
    java::{discover_java17, JavaInstallation},
    safe_fs::{metadata_is_link_or_reparse, path_is_link_or_reparse},
};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

/// Removes the Win32 verbatim prefix only for short local drive paths.
/// UNC paths and long paths retain their extended-path spelling.
pub fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    let value = path.to_string_lossy();
    if value.len() > 240 {
        return path.to_path_buf();
    }
    let Some(rest) = value.strip_prefix(r"\\?\") else {
        return path.to_path_buf();
    };
    let bytes = rest.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeLaunchPlan {
    pub java: JavaInstallation,
    pub working_directory: PathBuf,
    pub args: Vec<String>,
    pub forge_version: String,
    pub mod_count: usize,
    pub config_file_count: usize,
}

fn verify_tree_has_no_links(root: &Path) -> Result<()> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for item in fs::read_dir(dir)? {
            let item = item?;
            let metadata = fs::symlink_metadata(item.path())?;
            let ty = metadata.file_type();
            if metadata_is_link_or_reparse(&metadata) {
                return Err(DedicatedServerError::InvalidServerPack(format!(
                    "symlink/reparse point in server pack: {}",
                    item.path().display()
                )));
            }
            if ty.is_dir() {
                stack.push(item.path());
            } else if !ty.is_file() {
                return Err(DedicatedServerError::InvalidServerPack(
                    "special filesystem entry in server pack".into(),
                ));
            }
        }
    }
    Ok(())
}

fn count_files(root: &Path) -> Result<usize> {
    if !root.exists() {
        return Ok(0);
    }
    if !fs::symlink_metadata(root)?.is_dir() {
        return Err(DedicatedServerError::InvalidServerPack(format!(
            "{} is not a directory",
            root.display()
        )));
    }
    let mut count = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for item in fs::read_dir(dir)? {
            let item = item?;
            let ty = item.file_type()?;
            if ty.is_symlink() {
                return Err(DedicatedServerError::InvalidServerPack(
                    "symlink/reparse point inside server pack".into(),
                ));
            }
            if ty.is_dir() {
                stack.push(item.path());
            } else if ty.is_file() {
                count += 1;
            }
        }
    }
    Ok(count)
}

fn find_forge_args(root: &Path) -> Result<(PathBuf, String)> {
    let forge_root = root
        .join("libraries")
        .join("net")
        .join("minecraftforge")
        .join("forge");
    if !forge_root.is_dir() {
        return Err(DedicatedServerError::ForgeLauncherNotFound(
            "missing libraries/net/minecraftforge/forge".into(),
        ));
    }
    let mut matches = Vec::new();
    for entry in fs::read_dir(&forge_root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let version = entry.file_name().to_string_lossy().to_string();
        if !version.starts_with("1.20.1-") {
            continue;
        }
        let args = entry.path().join("win_args.txt");
        if args.is_file() {
            matches.push((args, version));
        }
    }
    if matches.len() != 1 {
        return Err(DedicatedServerError::ForgeLauncherNotFound(format!(
            "expected exactly one 1.20.1-*/win_args.txt, found {}",
            matches.len()
        )));
    }
    Ok(matches.remove(0))
}

fn find_forge_installer(root: &Path) -> Result<Option<PathBuf>> {
    let root = fs::canonicalize(root)?;
    let mut matches = Vec::new();
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let metadata = fs::symlink_metadata(entry.path())?;
        if metadata_is_link_or_reparse(&metadata) || !metadata.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.starts_with("forge-") && name.ends_with("-installer.jar") {
            let mut signature = [0u8; 4];
            let mut file = fs::File::open(entry.path())?;
            if file.read_exact(&mut signature).is_err() || signature != [0x50, 0x4b, 0x03, 0x04] {
                continue;
            }
            let canonical = fs::canonicalize(entry.path())?;
            if !canonical.starts_with(&root) {
                return Err(DedicatedServerError::InvalidServerPack(
                    "Forge installer escaped server pack".into(),
                ));
            }
            matches.push(canonical);
        }
    }
    if matches.len() > 1 {
        return Err(DedicatedServerError::ForgeLauncherNotFound(
            "multiple Forge installer JARs found in server-pack root".into(),
        ));
    }
    Ok(matches.pop())
}

fn has_forge_installer(root: &Path) -> bool {
    find_forge_installer(root).ok().flatten().is_some()
}

fn run_forge_installer(java: &Path, installer: &Path, working_directory: &Path) -> Result<()> {
    let file_name = installer.file_name().ok_or_else(|| {
        DedicatedServerError::InvalidServerPack("Forge installer has no file name".into())
    })?;
    let mut command = Command::new(java);
    command
        .arg("-jar")
        .arg(file_name)
        .arg("--installServer")
        .current_dir(strip_windows_verbatim_prefix(working_directory))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = command.spawn().map_err(|error| {
        DedicatedServerError::ForgeLauncherNotFound(format!("cannot run Forge installer: {error}"))
    })?;
    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Err(DedicatedServerError::ForgeLauncherNotFound(format!(
                    "Forge installer exited with status {status}"
                )));
            }
            return Ok(());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(DedicatedServerError::ForgeLauncherNotFound(
                "Forge installer timed out after 300 seconds".into(),
            ));
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn has_forge_layout(root: &Path) -> bool {
    (root.join("user_jvm_args.txt").is_file() && find_forge_args(root).is_ok())
        || has_forge_installer(root)
}

fn discover_pack_root(root: &Path) -> Result<PathBuf> {
    if has_forge_layout(root) {
        return Ok(root.to_path_buf());
    }
    let mut candidates = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() && has_forge_layout(&entry.path()) {
            candidates.push(entry.path());
        }
    }
    if candidates.len() == 1 {
        Ok(candidates.remove(0))
    } else {
        Err(DedicatedServerError::ForgeLauncherNotFound(format!(
            "expected one Forge 1.20.1 server root at ZIP root or one wrapper directory, found {}",
            candidates.len()
        )))
    }
}

fn build_argfile_args(root: &Path, win_args: &Path, universe_root: &Path) -> Result<Vec<String>> {
    let relative = win_args.strip_prefix(root).map_err(|_| {
        DedicatedServerError::ForgeLauncherNotFound("Forge argfile escaped server pack".into())
    })?;
    let relative = relative.to_string_lossy().replace('\\', "/");
    Ok(vec![
        "-Djava.net.preferIPv4Stack=true".into(),
        "@user_jvm_args.txt".into(),
        format!("@{relative}"),
        "--universe".into(),
        strip_windows_verbatim_prefix(universe_root)
            .to_string_lossy()
            .into_owned(),
        "nogui".into(),
    ])
}

/// Resolves the Forge pack directory at the ZIP root or one wrapper level.
pub fn resolve_forge_pack_root(server_pack: &Path) -> Result<PathBuf> {
    if path_is_link_or_reparse(server_pack)? || !server_pack.is_dir() {
        return Err(DedicatedServerError::InvalidServerPack(
            "server-pack root is a reparse point or missing".into(),
        ));
    }
    let root = fs::canonicalize(server_pack)?;
    verify_tree_has_no_links(&root)?;
    discover_pack_root(&root)
}
/// Builds a direct Java argfile invocation. No run.bat, cmd.exe or shell is used.
pub fn build_forge_1201_plan(
    server_pack: &Path,
    universe_root: &Path,
    java_override: Option<&Path>,
) -> Result<ForgeLaunchPlan> {
    if path_is_link_or_reparse(server_pack)? || !server_pack.is_dir() {
        return Err(DedicatedServerError::InvalidServerPack(
            "server-pack root is a reparse point or missing".into(),
        ));
    }
    let root = fs::canonicalize(server_pack)?;
    if !root.is_dir() {
        return Err(DedicatedServerError::InvalidServerPack(
            "server-pack root is not a safe directory".into(),
        ));
    }
    verify_tree_has_no_links(&root)?;
    let pack_root = discover_pack_root(&root)?;
    let java = discover_java17(java_override)?;
    let user_args = pack_root.join("user_jvm_args.txt");
    if find_forge_args(&pack_root).is_err() || !user_args.is_file() {
        let installer = find_forge_installer(&pack_root)?.ok_or_else(|| {
            DedicatedServerError::ForgeLauncherNotFound(
                "missing Forge win_args.txt and forge-*-installer.jar".into(),
            )
        })?;
        run_forge_installer(&java.executable, &installer, &pack_root)?;
        verify_tree_has_no_links(&root)?;
    }

    if path_is_link_or_reparse(&user_args)? || !user_args.is_file() {
        return Err(DedicatedServerError::ForgeLauncherNotFound(
            "missing user_jvm_args.txt after Forge preparation".into(),
        ));
    }
    let (win_args, forge_version) = find_forge_args(&pack_root)?;
    if path_is_link_or_reparse(&win_args)? || !win_args.is_file() {
        return Err(DedicatedServerError::ForgeLauncherNotFound(
            "win_args.txt is missing or unsafe".into(),
        ));
    }
    let args = build_argfile_args(&pack_root, &win_args, universe_root)?;
    let mods = count_files(&pack_root.join("mods"))?;
    let configs = count_files(&pack_root.join("config"))?;
    Ok(ForgeLaunchPlan {
        java,
        working_directory: strip_windows_verbatim_prefix(&pack_root),
        args,
        forge_version,
        mod_count: mods,
        config_file_count: configs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn finds_forge_layout_in_root_or_single_wrapper_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let wrapped = tmp.path().join("Server Files");
        let forge = wrapped.join("libraries/net/minecraftforge/forge/1.20.1-47.3.0");
        fs::create_dir_all(&forge).unwrap();
        fs::create_dir_all(wrapped.join("mods")).unwrap();
        fs::create_dir_all(wrapped.join("config")).unwrap();
        fs::write(wrapped.join("user_jvm_args.txt"), "-Xmx4G").unwrap();
        fs::write(forge.join("win_args.txt"), "-cp libraries").unwrap();
        let root = discover_pack_root(tmp.path()).unwrap();
        assert_eq!(root, wrapped);
        let (win_args, version) = find_forge_args(&root).unwrap();
        assert_eq!(version, "1.20.1-47.3.0");
        assert_eq!(
            build_argfile_args(&root, &win_args, Path::new("C:/servers/test")).unwrap(),
            vec![
                "-Djava.net.preferIPv4Stack=true".to_string(),
                "@user_jvm_args.txt".to_string(),
                "@libraries/net/minecraftforge/forge/1.20.1-47.3.0/win_args.txt".to_string(),
                "--universe".to_string(),
                "C:/servers/test".to_string(),
                "nogui".to_string(),
            ]
        );
    }
    #[test]
    fn strips_only_short_local_verbatim_paths() {
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\C:\servers\test")),
            PathBuf::from(r"C:\servers\test")
        );
        let unc = Path::new(r"\\?\UNC\server\share\world");
        assert_eq!(strip_windows_verbatim_prefix(unc), unc);
        let long = PathBuf::from(format!(r"\\?\C:\{}", "x".repeat(250)));
        assert_eq!(strip_windows_verbatim_prefix(&long), long);
    }

    #[test]
    fn recognizes_safe_forge_installer_only_pack() {
        let tmp = tempfile::tempdir().unwrap();
        let installer = tmp.path().join("forge-1.20.1-47.3.0-installer.jar");
        fs::write(&installer, [0x50, 0x4b, 0x03, 0x04, 0, 0, 0, 0]).unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let expected_installer = fs::canonicalize(&installer).unwrap();
        assert_eq!(
            find_forge_installer(tmp.path()).unwrap(),
            Some(expected_installer)
        );
        assert_eq!(discover_pack_root(&root).unwrap(), root);
    }

    #[test]
    fn missing_forge_layout_has_stable_error_code() {
        let tmp = tempfile::tempdir().unwrap();
        let error = build_forge_1201_plan(tmp.path(), tmp.path(), None).unwrap_err();
        assert_eq!(error.code(), "FORGE_LAUNCHER_NOT_FOUND");
    }
}
