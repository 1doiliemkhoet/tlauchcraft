pub mod backup;
pub mod config;
pub mod console;
pub mod error;
pub mod eula;
pub mod forge;
pub mod identity;
pub mod import;
pub mod instance;
pub mod java;
pub mod network;
pub mod process;
pub mod restore;
mod safe_fs;

pub use config::{
    load_managed_server_properties, update_server_properties, ManagedServerProperties,
};
pub use error::{DedicatedServerError, Result};
pub use eula::{accept_eula, is_eula_accepted};
pub use forge::{build_forge_1201_plan, resolve_forge_pack_root, ForgeLaunchPlan};
pub use import::{import_server_pack, import_server_pack_with_progress, ImportProgress};
pub use instance::{
    create_instance, detect_legacy_pack_world, list_instances, open_instance,
    DedicatedServerManifest, DedicatedServerPaths,
};
pub use java::{discover_java17, parse_java_major, JavaInstallation};
pub use network::{
    expected_offline_server_uuid, offline_server_uuid_matches, validate_trusted_lan_bind,
    NetworkMode, NetworkProfile,
};

pub use backup::{
    backup_world, list_backups, BackupEntry, BackupFile, BackupManifest, BackupReport,
};
pub use console::{OutputStream, ProcessState, ServerEvent};
pub use identity::{
    list_players, offline_player_uuid, rename_player_files, OfflinePlayer, PlayerIdentityRename,
};
pub use process::{validate_console_command, DedicatedServerManager, ProcessError, ProcessOptions};
pub use restore::{restore_world, RestoreReport};
