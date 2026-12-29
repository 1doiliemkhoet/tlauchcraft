use std::{fmt, io};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DedicatedServerError {
    InvalidServerPack(String),
    UnsafeArchiveEntry(String),
    Java17NotFound,
    JavaVersionMismatch { found: String, expected: u32 },
    ForgeLauncherNotFound(String),
    UnsafeNetworkBind(String),
    InvalidConfiguration(String),
    InstanceExists(String),
    PlayerUuidConflict(String),
    BackupWorldBusy,
    BackupDestinationExists(String),
    BackupCorrupt(String),
    WorldRestoreConflict(String),
    Io(String),
}

impl DedicatedServerError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidServerPack(_) => "INVALID_SERVER_PACK",
            Self::UnsafeArchiveEntry(_) => "UNSAFE_ARCHIVE_ENTRY",
            Self::Java17NotFound => "JAVA_17_NOT_FOUND",
            Self::JavaVersionMismatch { .. } => "JAVA_VERSION_MISMATCH",
            Self::ForgeLauncherNotFound(_) => "FORGE_LAUNCHER_NOT_FOUND",
            Self::UnsafeNetworkBind(_) => "UNSAFE_NETWORK_BIND",
            Self::InvalidConfiguration(_) => "INVALID_SERVER_CONFIGURATION",
            Self::InstanceExists(_) => "INSTANCE_EXISTS",
            Self::PlayerUuidConflict(_) => "PLAYER_UUID_CONFLICT",
            Self::BackupWorldBusy => "BACKUP_WORLD_BUSY",
            Self::BackupDestinationExists(_) => "BACKUP_DESTINATION_EXISTS",
            Self::BackupCorrupt(_) => "BACKUP_CORRUPT",
            Self::WorldRestoreConflict(_) => "WORLD_RESTORE_CONFLICT",
            Self::Io(_) => "IO_ERROR",
        }
    }
}

impl fmt::Display for DedicatedServerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidServerPack(v) => write!(f, "invalid server pack: {v}"),
            Self::UnsafeArchiveEntry(v) => write!(f, "unsafe archive entry: {v}"),
            Self::Java17NotFound => write!(f, "Java 17 executable not found"),
            Self::JavaVersionMismatch { found, expected } => {
                write!(
                    f,
                    "Java major version mismatch: found {found}, expected {expected}"
                )
            }
            Self::ForgeLauncherNotFound(v) => write!(f, "Forge 1.20.1 launcher not found: {v}"),
            Self::UnsafeNetworkBind(v) => write!(f, "unsafe network bind: {v}"),
            Self::InvalidConfiguration(v) => write!(f, "invalid server configuration: {v}"),
            Self::InstanceExists(v) => write!(f, "dedicated server instance already exists: {v}"),
            Self::PlayerUuidConflict(v) => write!(f, "player UUID destination already exists: {v}"),
            Self::BackupWorldBusy => {
                f.write_str("backup requires the dedicated server to be stopped")
            }
            Self::BackupDestinationExists(v) => write!(f, "backup destination already exists: {v}"),
            Self::BackupCorrupt(v) => write!(f, "backup verification failed: {v}"),
            Self::WorldRestoreConflict(v) => write!(f, "world restore destination conflict: {v}"),
            Self::Io(v) => write!(f, "dedicated server I/O error: {v}"),
        }
    }
}
impl std::error::Error for DedicatedServerError {}
impl From<io::Error> for DedicatedServerError {
    fn from(value: io::Error) -> Self {
        Self::Io(value.to_string())
    }
}
pub type Result<T> = std::result::Result<T, DedicatedServerError>;
