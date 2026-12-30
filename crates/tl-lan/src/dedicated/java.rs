use super::error::{DedicatedServerError, Result};
use std::{
    env,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JavaInstallation {
    pub executable: PathBuf,
    pub major_version: u32,
    pub version_output: String,
}

pub fn parse_java_major(output: &str) -> Option<u32> {
    for line in output.lines() {
        let lower = line.to_ascii_lowercase();
        let candidate = if let Some((_, tail)) = lower.split_once("version \"") {
            tail.split('"').next()
        } else if lower.contains("openjdk") || lower.starts_with("java ") {
            line.split_whitespace()
                .find(|part| part.chars().next().is_some_and(|c| c.is_ascii_digit()))
        } else {
            None
        };
        if let Some(version) = candidate {
            let first = version.split('.').next()?;
            if let Ok(major) = first.parse::<u32>() {
                return Some(if major == 1 {
                    version.split('.').nth(1)?.parse().ok()?
                } else {
                    major
                });
            }
        }
    }
    None
}

fn inspect(executable: &Path) -> Option<(u32, String)> {
    let mut command = Command::new(executable);
    command.arg("-version");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    Some((parse_java_major(&text)?, text))
}

fn validate_major_version(major: u32, output: &str) -> Result<()> {
    if major == 17 {
        Ok(())
    } else {
        Err(DedicatedServerError::JavaVersionMismatch {
            found: format!(
                "major {major}: {}",
                output.lines().next().unwrap_or("unknown")
            ),
            expected: 17,
        })
    }
}

fn discover_from_candidates(
    candidates: impl IntoIterator<Item = PathBuf>,
) -> Result<JavaInstallation> {
    let mut seen = std::collections::HashSet::new();
    let mut mismatch = None;
    for candidate in candidates {
        if !seen.insert(candidate.clone()) || !candidate.is_file() {
            continue;
        }
        if let Some((major, output)) = inspect(&candidate) {
            if validate_major_version(major, &output).is_ok() {
                return Ok(JavaInstallation {
                    executable: candidate,
                    major_version: major,
                    version_output: output,
                });
            }
            mismatch = Some((major, output));
        }
    }
    if let Some((major, output)) = mismatch {
        Err(DedicatedServerError::JavaVersionMismatch {
            found: format!(
                "major {major}: {}",
                output.lines().next().unwrap_or("unknown")
            ),
            expected: 17,
        })
    } else {
        Err(DedicatedServerError::Java17NotFound)
    }
}

pub fn discover_java17(explicit: Option<&Path>) -> Result<JavaInstallation> {
    let exe_name = if cfg!(windows) { "java.exe" } else { "java" };
    if let Some(path) = explicit {
        if !path.is_file() {
            return Err(DedicatedServerError::Java17NotFound);
        }
        let (major, output) = inspect(path).ok_or(DedicatedServerError::Java17NotFound)?;
        validate_major_version(major, &output)?;
        return Ok(JavaInstallation {
            executable: path.to_path_buf(),
            major_version: major,
            version_output: output,
        });
    }
    let mut candidates = Vec::<PathBuf>::new();
    if let Some(home) = env::var_os("JAVA_HOME") {
        candidates.push(PathBuf::from(home).join("bin").join(exe_name));
    }
    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path) {
            candidates.push(dir.join(exe_name));
        }
    }
    discover_from_candidates(candidates)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_major_version_parser() {
        assert_eq!(
            parse_java_major("openjdk version \"17.0.12\" 2024-07-16"),
            Some(17)
        );
        assert_eq!(parse_java_major("java version \"1.8.0_421\""), Some(8));
        assert_eq!(parse_java_major("openjdk 21.0.4 2024-07-16"), Some(21));
        assert_eq!(parse_java_major("not a java version"), None);
        assert_eq!(
            discover_from_candidates(Vec::<PathBuf>::new())
                .unwrap_err()
                .code(),
            "JAVA_17_NOT_FOUND"
        );
        assert_eq!(
            validate_major_version(8, "java version \"1.8.0\"")
                .unwrap_err()
                .code(),
            "JAVA_VERSION_MISMATCH"
        );
        assert_eq!(
            validate_major_version(21, "openjdk 21.0.4")
                .unwrap_err()
                .code(),
            "JAVA_VERSION_MISMATCH"
        );
        assert!(validate_major_version(17, "openjdk 17.0.12").is_ok());
    }
}
