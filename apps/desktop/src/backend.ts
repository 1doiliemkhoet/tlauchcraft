import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';

export type SkinModel = 'classic' | 'slim';
export type SkinRecord = { id: string; name: string; sha256: string; model: SkinModel; legacy: boolean };
export type LanSkinHostSession = {
  bind_ip: string; skin_service_root: string; session_token: string;
  status: 'LAN Skin Configured (Unverified in-game)';
};
export type LanSkinJoinReceipt = {
  peer_id: string; skin_service_root: string;
  status: 'LAN Skin Configured (Unverified in-game)';
};
export type Feature = 'profiles' | 'instances' | 'versions' | 'modpacks' | 'pack_inspection' | 'skins' | 'lan' | 'game' | 'settings' | 'downloads';
export type Capabilities = { schema_version: number; features: Record<Feature, boolean>; provider: string };
// Matched to tl-core serde serialization. UUID and DateTime<Utc> serialize as strings.
export type OfflineProfile = { id: string; username: string; skin_id: string | null; created_at: string; updated_at: string };
export type LoaderKind = 'vanilla' | 'fabric' | 'forge' | 'neo_forge';
export type InstanceState = 'empty' | 'inspecting' | 'planned' | 'downloading' | 'verifying' | 'ready' | 'needs_action' | 'failed' | 'cancelled';
export type GameInstance = { id: string; display_name: string; root_path: string; minecraft_version: string; profile_id: string; state: InstanceState; loader: { kind: LoaderKind; version: string | null } };
export type ProgressEvent = { contract_version: number; operation_id: string; instance_id: string | null; timestamp: string; phase: string; message_key: string; details: Record<string, unknown>; percent: number | null };
export type LaunchRequest = { instance_id: string; profile_id: string; java_path?: string | null; min_ram_mb?: number | null; max_ram_mb?: number | null; extra_jvm_args?: string[] | null };
export type LaunchProcess = { pid: number; started_at: string; log_path: string; stderr_path: string; latest_log_path: string; termination_state: 'running' | 'exited' | 'crashed' };
export type JavaSettings = { instance_id: string; xms_mb: number; xmx_mb: number; java_path: string; revision: number };
export type DetectedJava8 = { path: string; major: number; source: string };
export type MemoryInfo = { total_mb: number; available_mb: number; reserved_mb: number };
export type LaunchPreflight = { instance_id: string; java_path: string; required_java: number; xms_mb: number; xmx_mb: number; skin_provider_status?: string };
export type GameStatus = { instance_id: string; install_state: InstanceState; installing: boolean; pid: number | null; process_state: string; last_error: string | null };
export type NewVanillaInstance = { name: string; version: string; profile_id: string };
export type RemovedInstance = { id: string; archived_path: string | null };
export type PackMetadata = { name: string; source: 'curseforge_zip' | 'modrinth_mrpack' | 'prism_zip'; game_version: string; loader: { kind: string; version: string | null }; archive_sha256: string; archive_entries: number; uncompressed_bytes: number; warnings: string[]; files: unknown[]; overrides: string[] };
export type CurseForgeResolvedFile = {
  project_id: number; file_id: number; required: boolean; file_name: string | null;
  download_url: string | null; sha1: string | null; expected_size: number | null;
  availability: 'available' | 'needs_manual_download' | 'permission_denied' | 'metadata_denied_403' | 'not_found' | 'invalid_metadata' | 'network_failure';
  project_page_url: string | null; reason: string;
};
export type CurseForgeResolveReport = {
  files: CurseForgeResolvedFile[]; resolved_count: number; needs_action_count: number; ready: false;
};
export type BlockedMod = {
  project_id: number; file_id: number; required: boolean; file_name: string | null;
  download_url: string | null; project_page_url: string | null;
  availability: 'needs_manual_download' | 'permission_denied' | 'metadata_denied_403' | 'not_found' | 'invalid_metadata' | 'network_failure';
  reason: string; can_manual_import: boolean;
};
export type CurseForgeStageReport = {
  status: 'needs_action' | 'failed' | 'cancelled';
  installed: { project_id: number; file_id: number; relative_path: string; actual_sha256: string; bytes: number }[];
  blocked: string[]; blocked_mods: BlockedMod[]; failures: string[]; staging_path: string; ready: false;
};
export type ManualImportResponse = { installed: InstalledPackMod; blocked_mods: BlockedMod[] };
export const FEATURE_NAMES: Feature[] = ['profiles', 'instances', 'versions', 'modpacks', 'pack_inspection', 'skins', 'lan', 'game', 'settings', 'downloads'];
export const EMPTY_CAPABILITIES: Capabilities = { schema_version: 1, provider: 'unavailable', features: Object.fromEntries(FEATURE_NAMES.map(f => [f, false])) as Record<Feature, boolean> };

export class BackendUnavailable extends Error {
  constructor(public feature: Feature, detail = 'Backend feature is not installed or negotiated') {
    super(`${feature}: ${detail}`);
    this.name = 'BackendUnavailable';
  }
}
export function requireFeature(caps: Capabilities, feature: Feature): void {
  if (caps.schema_version !== 1 || !caps.features[feature]) throw new BackendUnavailable(feature);
}
export async function negotiate(): Promise<Capabilities> {
  try {
    const result = await invoke<Capabilities>('desktop_capabilities');
    if (result.schema_version !== 1 || typeof result.provider !== 'string' || !result.features || FEATURE_NAMES.some(f => typeof result.features[f] !== 'boolean')) return EMPTY_CAPABILITIES;
    return result;
  } catch { return EMPTY_CAPABILITIES; }
}
export async function call<T>(caps: Capabilities, feature: Feature, command: string, args?: Record<string, unknown>): Promise<T> {
  requireFeature(caps, feature);
  // Missing backend command MUST reject, not return a mock success.
  return invoke<T>(command, args);
}
export type StagedPackReceipt = {
  source: string; minecraft_version: string; loader_kind: string; loader_version: string;
  archive_sha256: string; required_total: number; optional_total: number;
  verified: { project_id: number; file_id: number; required: boolean; relative_path: string; bytes: number; upstream_sha1: string; observed_sha256: string }[];
  blocked_required: string[]; blocked_optional: string[]; failures: string[];
  complete_mod_inventory: boolean; forge_runtime_verified: false; instance_ready: false;
};
export type InstalledPackMod = { project_id: number; file_id: number; relative_path: string; actual_sha256: string; bytes: number };
export const operations = {
  listProfiles: (c: Capabilities) => call<OfflineProfile[]>(c, 'profiles', 'profile_list'),
  createProfile: (c: Capabilities, username: string) => call<OfflineProfile>(c, 'profiles', 'profile_create', { username }),
  listInstances: (c: Capabilities) => call<GameInstance[]>(c, 'instances', 'instance_list'),
  removeInstance: (c: Capabilities, instanceId: string, confirmInstanceId: string) =>
    call<RemovedInstance>(c, 'instances', 'instance_remove', { instanceId, confirmInstanceId }),
  createVanillaInstance: (c: Capabilities, req: NewVanillaInstance) => call<GameInstance>(c, 'game', 'instance_create_vanilla', { req }),
  installVanilla: (c: Capabilities, instanceId: string) => call<string>(c, 'game', 'game_install', { instanceId }),
  gameStatus: (c: Capabilities, instanceId: string) => call<GameStatus>(c, 'game', 'game_status', { instanceId }),
  gamePreflight: (c: Capabilities, instanceId: string, profileId: string) => call<LaunchPreflight>(c, 'game', 'game_preflight', { instanceId, profileId }),
  stopGame: (c: Capabilities, instanceId: string) => call<void>(c, 'game', 'game_stop', { instanceId }),
  cancelInstall: (c: Capabilities, instanceId: string) => call<void>(c, 'game', 'game_cancel', { instanceId }),
  javaSettingsGet: (c: Capabilities, instanceId: string) => call<JavaSettings>(c, 'settings', 'java_settings_get', { instanceId }),
  javaSettingsSave: (c: Capabilities, value: JavaSettings) => call<JavaSettings>(c, 'settings', 'java_settings_save', {
    instanceId: value.instance_id, xmsMb: value.xms_mb, xmxMb: value.xmx_mb, javaPath: value.java_path, expectedRevision: value.revision
  }),
  javaMemoryInfo: (c: Capabilities) => call<MemoryInfo>(c, 'settings', 'java_memory_info'),
  detectJava8: (c: Capabilities) => call<DetectedJava8 | null>(c, 'settings', 'java_detect_8'),
  listVersions: (c: Capabilities) => call<string[]>(c, 'versions', 'version_list'),
  inspectPack: (c: Capabilities, archivePath: string) => call<PackMetadata>(c, 'pack_inspection', 'pack_inspect', { archivePath }),
  importPack: (c: Capabilities, archivePath: string) => call<unknown>(c, 'modpacks', 'pack_import', { archivePath }),
  curseForgeKeyConfigured: (c: Capabilities) => call<boolean>(c, 'pack_inspection', 'pack_api_key_configured'),
  resolveCurseForge: (c: Capabilities, archivePath: string) => call<CurseForgeResolveReport>(c, 'pack_inspection', 'pack_resolve', { archivePath }),
  stageCurseForge: (c: Capabilities, archivePath: string, operationId: string) => call<CurseForgeStageReport>(c, 'pack_inspection', 'pack_stage_curseforge', { archivePath, operationId }),
  stagedPackReceipt: (c: Capabilities, archivePath: string, operationId: string) => call<StagedPackReceipt>(c, 'pack_inspection', 'pack_staged_receipt', { archivePath, operationId }),
  importInstalledFolder: (c: Capabilities, installedProfilePath: string, operationId: string, profileId: string, javaPath: string, hostExecutionConsent: boolean, lanProperties = false, customSkin = false) =>
    call<GameInstance>(c, 'pack_inspection', 'pack_import_installed_folder', { installedProfilePath, operationId, profileId, javaPath, hostExecutionConsent, lanProperties, customSkin }),
  importInstalledCurseForge: (c: Capabilities, archivePath: string, installedProfilePath: string, operationId: string, profileId: string, javaPath: string, hostExecutionConsent: boolean) =>
    call<GameInstance>(c, 'pack_inspection', 'pack_import_installed_curseforge', { archivePath, installedProfilePath, operationId, profileId, javaPath, hostExecutionConsent }),
  installOfficialForge: (c: Capabilities, archivePath: string, operationId: string, displayName: string, profileId: string, javaPath: string, hostExecutionConsent: boolean) =>
    call<GameInstance>(c, 'pack_inspection', 'pack_install_official_forge', { archivePath, operationId, displayName, profileId, javaPath, hostExecutionConsent }),
  importRestrictedPackMod: (c: Capabilities, archivePath: string, operationId: string, projectId: number, fileId: number, localPath: string) => call<ManualImportResponse>(c, 'pack_inspection', 'pack_import_restricted_incremental', { archivePath, operationId, projectId, fileId, localPath }),
  cancelPackStage: (c: Capabilities, operationId: string) => call<void>(c, 'pack_inspection', 'pack_cancel', { operationId }),
  launch: (c: Capabilities, request: LaunchRequest) => call<LaunchProcess>(c, 'game', 'game_launch', { request }),
  cancel: (c: Capabilities, operationId: string) => call<void>(c, 'downloads', 'operation_cancel', { operationId }),
  listSkins: (c: Capabilities) => call<SkinRecord[]>(c, 'skins', 'skin_list'),
  importSkin: (c: Capabilities, path: string, name: string, model: SkinModel) => call<SkinRecord>(c, 'skins', 'skin_import', {path,name,model}),
  previewSkin: (c: Capabilities, skinId: string) => call<number[]>(c, 'skins', 'skin_preview', {skinId}),
  selectSkin: (c: Capabilities, profileId: string, skinId: string, model: SkinModel, instanceId: string | null = null) => call<void>(c, 'skins', 'skin_select', {profileId,skinId,model,instanceId}),
  lanStatus: (c: Capabilities) => call<unknown>(c, 'lan', 'lan_status'),
  listLanSkinIpv4: (c: Capabilities) => call<string[]>(c, 'lan', 'lan_skin_list_private_ipv4'),
  startLanSkinSession: (c: Capabilities, bindIp: string, profileId: string) =>
    call<LanSkinHostSession>(c, 'lan', 'lan_skin_start_session', { bindIp, profileId }),
  stopLanSkinSession: (c: Capabilities) => call<void>(c, 'lan', 'lan_skin_stop_session'),
  joinAndUploadLanSkin: (c: Capabilities, skinServiceRoot: string, sessionToken: string, profileId: string, instanceId: string) =>
    call<LanSkinJoinReceipt>(c, 'lan', 'lan_skin_join_and_upload', { skinServiceRoot, sessionToken, profileId, instanceId }),
};
export const EVENT_NAMES = ['profile-changed','instance-changed','download-progress','download-verified','pack-inspect','pack-needs_action','pack-ready','loader-installed','java-resolved','game-started','game-exited','lan-server_started','lan-peer_joined','skin-selected','skin-local_verified','skin-peer_verified'] as const;
export async function subscribeProgress(handler: (event: ProgressEvent) => void): Promise<() => void> {
  // Subscribe concurrently: sequential registrations made the initial "resolving" event
  // easy to miss. All listeners are installed before the UI negotiates/starts work.
  const subscriptions = await Promise.allSettled(EVENT_NAMES.map(name =>
    listen<ProgressEvent>(name, e => {
      const data = e.payload;
      if (data && data.contract_version === 1 && typeof data.operation_id === 'string' &&
          typeof data.phase === 'string' && typeof data.message_key === 'string') handler(data);
    })
  ));
  const cleanups: UnlistenFn[] = subscriptions.flatMap(result =>
    result.status === 'fulfilled' ? [result.value] : []);
  const rejected = subscriptions.find(result => result.status === 'rejected');
  if (rejected && rejected.status === 'rejected') {
    cleanups.forEach(fn => fn());
    throw rejected.reason;
  }
  return () => cleanups.forEach(fn => fn());
}
export function safeArchive(path: string): boolean { return /\.(zip|mrpack)$/i.test(path.trim()) && path.trim().length > 7; }
export function safePercent(value?: number | null): number | undefined { return typeof value === 'number' && Number.isFinite(value) ? Math.max(0, Math.min(100, value)) : undefined; }


export type DedicatedProcessState = 'Stopped' | 'Starting' | 'Running' | 'Stopping' | 'Crashed' | 'OomDetected';
export type DedicatedServerManifest = { schema_version:number; server_id:string; display_name:string; minecraft_version:string; loader:string; created_unix_ms:number };
export type DedicatedServerDetails = { manifest:DedicatedServerManifest; java_17_available:boolean; java_17_checked:boolean };
export type DedicatedServerStatus = { server_id:string; state:DedicatedProcessState };
export type DedicatedServerLog = { sequence:number; stream:string; line:string };
export type DedicatedServerLogDelta = { next_sequence:number; logs:DedicatedServerLog[]; reset?:boolean };
export type DedicatedServerConfig = { bind:string; port:number; trusted_lan:boolean; view_distance:number; simulation_distance:number; online_mode:boolean };
export type DedicatedHostIpv4 = { ip:string; kind:'radmin_vpn'|'lan'|'vpn'|string; label:string };
export type DedicatedServerPlayer = { uuid:string; username:string|null };
export type DedicatedServerBackup = { backup_id:string; created_at:number; files_count:number; total_bytes:number; status:string };
export type DedicatedImportProgress = { server_id:string; stage:string; entries_processed:number; total_entries:number; bytes_extracted:number };
export type DedicatedBackupResult = { destination:string; files_count:number; total_bytes:number };
export type DedicatedRestoreResult = { files_count:number; total_bytes:number; preserved_world:string|null };

export const dedicatedServer = {
  list: () => invoke<DedicatedServerManifest[]>('server_list'),
  importPack: (archivePath:string, serverId:string, displayName:string) =>
    invoke<{manifest:DedicatedServerManifest;server_pack_path:string}>('server_import_pack',{archivePath,serverId,displayName}),
  details: (serverId:string) => invoke<DedicatedServerDetails>('server_get_details',{serverId}),
  config: (serverId:string) => invoke<DedicatedServerConfig>('server_get_config',{serverId}),
  hostIpv4: () => invoke<DedicatedHostIpv4[]>('server_list_host_ipv4'),
  status: (serverId:string) => invoke<DedicatedServerStatus>('server_get_status',{serverId}),
  start: (serverId:string) => invoke<void>('server_start',{serverId}),
  resetCrash: (serverId:string) => invoke<void>('server_reset_crash',{serverId}),
  stop: (serverId:string) => invoke<void>('server_stop',{serverId}),
  command: (serverId:string, command:string) => invoke<void>('server_send_command',{serverId,command}),
  logs: (serverId:string) => invoke<DedicatedServerLog[]>('server_get_logs',{serverId}),
  logsSince: (serverId:string, afterSequence:number) => invoke<DedicatedServerLogDelta>('server_get_logs_since',{serverId,afterSequence}),
  discoverJava17: () => invoke<boolean>('server_discover_java17'),
  updateConfig: (serverId:string, config:{bind:string;port:number;trustedLan:boolean;viewDistance:number;simulationDistance:number;onlineMode:boolean}) =>
    invoke<string>('server_update_config',{serverId,...config}),
  players: (serverId:string) => invoke<DedicatedServerPlayer[]>('server_get_players',{serverId}),
  createBackup: (serverId:string, backupName:string) => invoke<DedicatedBackupResult>('server_create_backup',{serverId,backupName}),
  backups: (serverId:string) => invoke<DedicatedServerBackup[]>('server_list_backups',{serverId}),
  restoreBackup: (serverId:string, backupId:string) => invoke<DedicatedRestoreResult>('server_restore_backup',{serverId,backupId}),
};
export const DEDICATED_SERVER_EVENTS = [
  'server:state-changed','server:log','server:startup-ready','server:player-joined',
  'server:player-left','server:crashed','server:oom','server:backup-completed','server:import-progress'
] as const;
export async function subscribeDedicatedServerEvents(handler:(name:string,payload:any)=>void):Promise<()=>void>{
  const results=await Promise.all(DEDICATED_SERVER_EVENTS.map(name=>listen(name,event=>handler(name,event.payload))));
  return ()=>results.forEach(unlisten=>unlisten());
}
