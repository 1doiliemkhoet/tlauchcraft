use super::{
    error::{DedicatedServerError, Result},
    java::{discover_java17, JavaInstallation},
    safe_fs::{metadata_is_link_or_reparse, path_is_link_or_reparse},
};
use std::{
    fs,
    path::{Path, PathBuf},
};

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

fn has_forge_layout(root: &Path) -> bool {
    root.join("user_jvm_args.txt").is_file() && find_forge_args(root).is_ok()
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

fn build_argfile_args(root: &Path, win_args: &Path) -> Result<Vec<String>> {
    let relative = win_args.strip_prefix(root).map_err(|_| {
        DedicatedServerError::ForgeLauncherNotFound("Forge argfile escaped server pack".into())
    })?;
    let relative = relative.to_string_lossy().replace('\\', "/");
    Ok(vec![
        "@user_jvm_args.txt".into(),
        format!("@{relative}"),
        "nogui".into(),
    ])
}

/// Builds a direct Java argfile invocation. No run.bat, cmd.exe or shell is used.
pub fn build_forge_1201_plan(
    server_pack: &Path,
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
    let user_args = pack_root.join("user_jvm_args.txt");
    if path_is_link_or_reparse(&user_args)? || !user_args.is_file() {
        return Err(DedicatedServerError::ForgeLauncherNotFound(
            "missing user_jvm_args.txt".into(),
        ));
    }
    let (win_args, forge_version) = find_forge_args(&pack_root)?;
    if path_is_link_or_reparse(&win_args)? || !win_args.is_file() {
        return Err(DedicatedServerError::ForgeLauncherNotFound(
            "win_args.txt is missing or unsafe".into(),
        ));
    }
    let args = build_argfile_args(&pack_root, &win_args)?;
    let mods = count_files(&pack_root.join("mods"))?;
    let configs = count_files(&pack_root.join("config"))?;
    let java = discover_java17(java_override)?;
    Ok(ForgeLaunchPlan {
        java,
        working_directory: pack_root,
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
            build_argfile_args(&root, &win_args).unwrap(),
            vec![
                "@user_jvm_args.txt".to_string(),
                "@libraries/net/minecraftforge/forge/1.20.1-47.3.0/win_args.txt".to_string(),
                "nogui".to_string(),
            ]
        );
    }
    #[test]
    fn missing_forge_layout_has_stable_error_code() {
        let tmp = tempfile::tempdir().unwrap();
        let error = build_forge_1201_plan(tmp.path(), None).unwrap_err();
        assert_eq!(error.code(), "FORGE_LAUNCHER_NOT_FOUND");
    }
}
