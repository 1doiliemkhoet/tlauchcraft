use super::{
    error::{DedicatedServerError, Result},
    network::{NetworkMode, NetworkProfile},
    safe_fs::path_is_link_or_reparse,
};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedServerProperties {
    pub online_mode: bool,
    pub bind: String,
    pub port: u16,
    pub network_mode: NetworkMode,
    pub view_distance: u8,
    pub simulation_distance: u8,
    pub enable_command_block: bool,
    pub sync_chunk_writes: bool,
}
impl Default for ManagedServerProperties {
    fn default() -> Self {
        Self {
            online_mode: false,
            bind: "127.0.0.1".into(),
            port: 25565,
            network_mode: NetworkMode::LocalOnly,
            view_distance: 8,
            simulation_distance: 5,
            enable_command_block: true,
            sync_chunk_writes: true,
        }
    }
}
impl ManagedServerProperties {
    pub fn from_network(network: &NetworkProfile) -> Result<Self> {
        network.validate()?;
        Ok(Self {
            bind: network.bind.to_string(),
            port: network.port,
            network_mode: network.mode,
            ..Self::default()
        })
    }
    fn pairs(&self) -> [(&'static str, String); 8] {
        [
            ("online-mode", self.online_mode.to_string()),
            ("server-ip", self.bind.clone()),
            ("server-port", self.port.to_string()),
            ("view-distance", self.view_distance.to_string()),
            ("simulation-distance", self.simulation_distance.to_string()),
            (
                "enable-command-block",
                self.enable_command_block.to_string(),
            ),
            ("sync-chunk-writes", self.sync_chunk_writes.to_string()),
            ("level-name", "world".into()),
        ]
    }
}

/// Loads the currently managed settings so Start can re-apply them without
/// silently resetting an explicitly configured Trusted LAN profile.
pub fn load_managed_server_properties(path: &Path) -> Result<ManagedServerProperties> {
    safe_file(path)?;
    if !path.exists() {
        return Ok(ManagedServerProperties::default());
    }
    let content = fs::read_to_string(path)?;
    let mut values = std::collections::HashMap::new();
    for line in content.lines() {
        if let Some((key, value)) = line.split_once('=') {
            values.insert(key.trim(), value.trim());
        }
    }
    let bind = values
        .get("server-ip")
        .copied()
        .filter(|v| !v.is_empty())
        .unwrap_or("127.0.0.1");
    let port = values
        .get("server-port")
        .copied()
        .unwrap_or("25565")
        .parse::<u16>()
        .map_err(|_| DedicatedServerError::InvalidConfiguration("server-port is invalid".into()))?;
    let network = if bind == "127.0.0.1" {
        NetworkProfile {
            bind: std::net::Ipv4Addr::LOCALHOST,
            port,
            mode: NetworkMode::LocalOnly,
        }
    } else {
        NetworkProfile::trusted_lan(
            bind.parse().map_err(|_| {
                DedicatedServerError::InvalidConfiguration("server-ip must be IPv4".into())
            })?,
            port,
        )?
    };
    let parse_bool = |key: &str, default: bool| -> Result<bool> {
        values
            .get(key)
            .copied()
            .map(str::parse::<bool>)
            .transpose()
            .map_err(|_| {
                DedicatedServerError::InvalidConfiguration(format!("{key} must be true or false"))
            })
            .map(|value| value.unwrap_or(default))
    };
    let parse_u8 = |key: &str, default: u8| -> Result<u8> {
        values
            .get(key)
            .copied()
            .map(str::parse::<u8>)
            .transpose()
            .map_err(|_| {
                DedicatedServerError::InvalidConfiguration(format!("{key} must be an integer"))
            })
            .map(|value| value.unwrap_or(default))
    };
    let mut managed = ManagedServerProperties::from_network(&network)?;
    // Dedicated Server sessions use offline identity; never inherit online-mode=true
    // from a downloaded pack because it breaks non-premium/LAN joins.
    managed.online_mode = false;
    managed.view_distance = parse_u8("view-distance", 8)?;
    managed.simulation_distance = parse_u8("simulation-distance", 5)?;
    managed.enable_command_block = parse_bool("enable-command-block", true)?;
    managed.sync_chunk_writes = parse_bool("sync-chunk-writes", true)?;
    Ok(managed)
}

fn safe_file(path: &Path) -> Result<()> {
    if path_is_link_or_reparse(path)? {
        return Err(DedicatedServerError::InvalidConfiguration(
            "server.properties must not be a symlink/reparse point".into(),
        ));
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.is_file() {
            return Err(DedicatedServerError::InvalidConfiguration(
                "server.properties must be a regular file".into(),
            ));
        }
    }
    Ok(())
}
fn unique_suffix() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|v| v.as_nanos())
        .unwrap_or(0)
        .to_string()
}

#[cfg(windows)]
fn atomic_replace(from: &Path, to: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "Kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    let from: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    let ok = unsafe {
        MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        return Err(DedicatedServerError::Io(
            std::io::Error::last_os_error().to_string(),
        ));
    }
    Ok(())
}
#[cfg(not(windows))]
fn atomic_replace(from: &Path, to: &Path) -> Result<()> {
    fs::rename(from, to)?;
    Ok(())
}

/// Updates only managed keys, preserving all unrelated Server Pack keys and comments.
/// A durable backup is created before the same-volume atomic replacement.
pub fn update_server_properties(
    path: &Path,
    managed: &ManagedServerProperties,
    backup_dir: &Path,
) -> Result<PathBuf> {
    if managed.port == 0
        || managed.view_distance == 0
        || managed.view_distance > 32
        || managed.simulation_distance == 0
        || managed.simulation_distance > 32
    {
        return Err(DedicatedServerError::InvalidConfiguration(
            "port/distance outside supported range".into(),
        ));
    }
    let bind: std::net::Ipv4Addr = managed
        .bind
        .parse()
        .map_err(|_| DedicatedServerError::InvalidConfiguration("server-ip must be IPv4".into()))?;
    match managed.network_mode {
        NetworkMode::LocalOnly if bind == std::net::Ipv4Addr::LOCALHOST && managed.bind == "127.0.0.1" => {}
        NetworkMode::TrustedLan { bind: trusted } if trusted == bind => super::network::validate_trusted_lan_bind(bind)?,
        _ => return Err(DedicatedServerError::UnsafeNetworkBind("private interface requires explicit Trusted LAN opt-in; Local-only must bind 127.0.0.1".into())),
    }
    safe_file(path)?;
    let original = if path.exists() {
        fs::read_to_string(path)?
    } else {
        String::new()
    };
    let pairs = managed.pairs();
    let keys: std::collections::HashSet<&str> = pairs.iter().map(|(k, _)| *k).collect();
    let mut output = Vec::new();
    let mut written = std::collections::HashSet::new();
    for line in original.lines() {
        let key = line.split_once('=').map(|(k, _)| k.trim());
        if let Some(key) = key.filter(|k| keys.contains(k)) {
            if written.insert(key.to_string()) {
                let value = pairs
                    .iter()
                    .find(|(k, _)| *k == key)
                    .expect("managed key exists")
                    .1
                    .clone();
                output.push(format!("{key}={value}"));
            }
        } else {
            output.push(line.to_string());
        }
    }
    for (key, value) in &pairs {
        if written.insert((*key).to_string()) {
            output.push(format!("{key}={value}"));
        }
    }
    let mut bytes = output.join("\n").into_bytes();
    bytes.push(b'\n');
    // Avoid churn and duplicate .bak files when only line endings differ or
    // the managed properties already have the requested semantic values.
    let output_text = String::from_utf8_lossy(&bytes);
    if original.lines().eq(output_text.lines()) {
        return Ok(PathBuf::new());
    }
    if path_is_link_or_reparse(backup_dir)? {
        return Err(DedicatedServerError::InvalidConfiguration(
            "backup directory must not be a symlink/reparse point".into(),
        ));
    }
    fs::create_dir_all(backup_dir)?;
    if path_is_link_or_reparse(backup_dir)? || !backup_dir.is_dir() {
        return Err(DedicatedServerError::InvalidConfiguration(
            "backup directory is not a safe directory".into(),
        ));
    }
    let suffix = unique_suffix();
    let backup = backup_dir.join(format!("server.properties.{suffix}.bak"));
    let temp = path.with_file_name(format!("server.properties.{suffix}.tmp"));
    if path.exists() {
        fs::copy(path, &backup)?;
        fs::OpenOptions::new()
            .write(true)
            .open(&backup)?
            .sync_all()?;
    }
    let result = (|| -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        atomic_replace(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result?;
    Ok(backup)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_profile_matches_local_only_policy() {
        let p = ManagedServerProperties::default();
        assert!(!p.online_mode);
        assert_eq!(p.bind, "127.0.0.1");
        assert_eq!(p.port, 25565);
        assert_eq!(p.view_distance, 8);
        assert_eq!(p.simulation_distance, 5);
        assert!(p.enable_command_block);
        assert!(p.sync_chunk_writes);
    }
    #[test]
    fn preserves_unmanaged_server_pack_keys_and_comments() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("server.properties");
        let backup = tmp.path().join("backups");
        fs::write(&path, "# original pack\nmotd=My Modded Server\nmax-players=12\nonline-mode=true\nserver-port=25570\n").unwrap();
        update_server_properties(&path, &ManagedServerProperties::default(), &backup).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# original pack"));
        assert!(text.contains("motd=My Modded Server"));
        assert!(text.contains("max-players=12"));
        assert!(text.contains("online-mode=false"));
        assert!(text.contains("server-port=25565"));
        assert_eq!(fs::read_dir(&backup).unwrap().count(), 1);
    }
    #[test]
    fn identical_properties_do_not_create_another_backup() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("server.properties");
        let backup = tmp.path().join("backups");
        let original = "online-mode=false\r\nserver-ip=127.0.0.1\r\nserver-port=25565\r\nview-distance=8\r\nsimulation-distance=5\r\nenable-command-block=true\r\nsync-chunk-writes=true\r\nlevel-name=world\r\n";
        fs::write(&path, original).unwrap();
        let result =
            update_server_properties(&path, &ManagedServerProperties::default(), &backup).unwrap();
        assert!(result.as_os_str().is_empty());
        assert!(!backup.exists() || fs::read_dir(&backup).unwrap().count() == 0);
        assert_eq!(fs::read_to_string(path).unwrap(), original);
    }

    #[test]
    fn seeds_missing_server_properties_with_exact_managed_values() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("server.properties");
        let backup = tmp.path().join("backups");
        update_server_properties(&path, &ManagedServerProperties::default(), &backup).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        for expected in [
            "server-ip=127.0.0.1",
            "server-port=25565",
            "online-mode=false",
            "level-name=world",
        ] {
            assert!(
                text.lines().any(|line| line == expected),
                "missing {expected}"
            );
        }
        assert_eq!(fs::read_dir(&backup).unwrap().count(), 0);
    }

    #[test]
    fn loads_existing_trusted_lan_profile_for_start_sync() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("server.properties");
        fs::write(&path, "server-ip=192.168.1.10\nserver-port=25570\nonline-mode=true\nview-distance=10\nsimulation-distance=6\n").unwrap();
        let managed = load_managed_server_properties(&path).unwrap();
        assert_eq!(managed.bind, "192.168.1.10");
        assert_eq!(managed.port, 25570);
        assert_eq!(
            managed.network_mode,
            NetworkMode::TrustedLan {
                bind: "192.168.1.10".parse().unwrap()
            }
        );
        assert!(!managed.online_mode);
        assert_eq!(managed.view_distance, 10);
        assert_eq!(managed.simulation_distance, 6);
    }

    #[test]
    fn trusted_lan_wildcard_bind_and_non_premium_properties_are_applied() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = NetworkProfile::trusted_lan("0.0.0.0".parse().unwrap(), 25571).unwrap();
        let managed = ManagedServerProperties::from_network(&profile).unwrap();
        let path = tmp.path().join("server.properties");
        fs::write(&path, "online-mode=true\nlevel-name=old_world\nmotd=Pack\n").unwrap();
        update_server_properties(&path, &managed, &tmp.path().join("backups")).unwrap();
        let text = fs::read_to_string(path).unwrap();
        assert!(text.lines().any(|line| line == "server-ip=0.0.0.0"));
        assert!(text.lines().any(|line| line == "online-mode=false"));
        assert!(text.lines().any(|line| line == "level-name=world"));
        assert!(text.lines().any(|line| line == "motd=Pack"));
    }

    #[test]
    fn trusted_lan_requires_explicit_opt_in() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = NetworkProfile::trusted_lan("192.168.1.10".parse().unwrap(), 25565).unwrap();
        let managed = ManagedServerProperties::from_network(&profile).unwrap();
        let path = tmp.path().join("server.properties");
        update_server_properties(&path, &managed, &tmp.path().join("backups")).unwrap();
        assert!(fs::read_to_string(path)
            .unwrap()
            .contains("server-ip=192.168.1.10"));
    }
    #[test]
    fn rejects_wildcard_and_public_server_ip() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("server.properties");
        for bind in ["0.0.0.0", "8.8.8.8", "1.1.1.1", "192.168.1.10"] {
            let managed = ManagedServerProperties {
                bind: bind.into(),
                ..ManagedServerProperties::default()
            };
            assert!(
                update_server_properties(&path, &managed, &tmp.path().join("backups")).is_err()
            );
        }
    }
}
