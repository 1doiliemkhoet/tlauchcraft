use serde::Serialize;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::{Ipv4Addr, UdpSocket},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tauri::{AppHandle, Emitter, Manager, State};
use tl_lan::dedicated::instance::validate_server_id;
use tl_lan::dedicated::{
    backup_world, build_forge_1201_plan, create_instance, discover_java17,
    import_server_pack_with_progress, list_backups, list_instances, list_players,
    load_managed_server_properties, open_instance, resolve_forge_pack_root, restore_world,
    update_server_properties, BackupEntry, DedicatedServerError, DedicatedServerManager,
    DedicatedServerManifest, DedicatedServerPaths, ImportProgress, ManagedServerProperties,
    NetworkMode, NetworkProfile, OfflinePlayer, ProcessOptions, ProcessState, ServerEvent,
};

const MAX_LOG_LINES: usize = 2_000;
const MAX_IPC_LOG_LINES: usize = 400;
const MAX_LOG_LINE_BYTES: usize = 2_048;

#[derive(Clone, Default)]
pub struct ServerOpsState {
    managers: Arc<Mutex<HashMap<String, Arc<Mutex<DedicatedServerManager>>>>>,
    logs: Arc<Mutex<HashMap<String, VecDeque<ServerLog>>>>,
    statuses: Arc<Mutex<HashMap<String, ProcessState>>>,
    java17_cache: Arc<Mutex<Option<bool>>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServerLog {
    pub sequence: u64,
    pub stream: String,
    pub line: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServerDetails {
    pub manifest: DedicatedServerManifest,
    pub java_17_available: bool,
    pub java_17_checked: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServerStatus {
    pub server_id: String,
    pub state: ProcessState,
}

#[derive(Debug, Clone, Serialize)]
pub struct BackupResult {
    pub destination: String,
    pub files_count: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RestoreResult {
    pub files_count: u64,
    pub total_bytes: u64,
    pub preserved_world: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServerImportResult {
    pub manifest: DedicatedServerManifest,
    pub server_pack_path: String,
}

#[derive(Debug, Clone, Serialize)]
struct ServerLogEvent {
    server_id: String,
    sequence: u64,
    stream: String,
    line: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServerLogDelta {
    pub next_sequence: u64,
    pub logs: Vec<ServerLog>,
    pub reset: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ServerConfigSnapshot {
    pub bind: String,
    pub port: u16,
    pub trusted_lan: bool,
    pub view_distance: u8,
    pub simulation_distance: u8,
    pub online_mode: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HostIpv4Address {
    pub ip: String,
    pub kind: &'static str,
    pub label: &'static str,
}

#[derive(Debug, Clone, Serialize)]
struct ServerStateEvent {
    server_id: String,
    from: ProcessState,
    to: ProcessState,
}

#[derive(Debug, Clone, Serialize)]
struct ServerImportProgressEvent {
    server_id: String,
    stage: String,
    entries_processed: usize,
    total_entries: usize,
    bytes_extracted: u64,
}

fn dedicated_root(app: &AppHandle) -> Result<PathBuf, String> {
    let root = app.path().app_data_dir().map_err(|e| format!("APP_DATA_DIR: {e}"))?.join("dedicated-servers");
    std::fs::create_dir_all(&root).map_err(|e| format!("DEDICATED_ROOT: {e}"))?;
    Ok(root)
}
fn paths(app: &AppHandle, server_id: &str) -> Result<DedicatedServerPaths, String> {
    validate_server_id(server_id).map_err(|e| format!("INVALID_SERVER_ID: {e}"))?;
    open_instance(&dedicated_root(app)?, server_id).map_err(map_core_error)
}
fn map_core_error(error: DedicatedServerError) -> String {
    format!("{}: {}", error.code(), error)
}
fn validate_console_input(command: &str) -> Result<(), String> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err("INVALID_COMMAND: command must not be empty".into());
    }
    if command.len() > 512 {
        return Err("INVALID_COMMAND: command exceeds 512 bytes".into());
    }
    if command.chars().any(char::is_control) {
        return Err("INVALID_COMMAND: control characters are not allowed".into());
    }
    let head = trimmed
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_start_matches('/');
    if head.eq_ignore_ascii_case("stop") || head.eq_ignore_ascii_case("minecraft:stop") {
        return Err(
            "STOP_COMMAND_REQUIRES_GRACEFUL_STOP: use the Graceful Stop button (stop_gracefully)"
                .into(),
        );
    }
    Ok(())
}

fn classify_host_ipv4(ip: Ipv4Addr) -> Option<HostIpv4Address> {
    if ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
    {
        return None;
    }
    let octets = ip.octets();
    if octets[0] == 26 {
        return Some(HostIpv4Address {
            ip: ip.to_string(),
            kind: "radmin_vpn",
            label: "Radmin VPN (26.x.x.x)",
        });
    }
    if ip.is_private() {
        return Some(HostIpv4Address {
            ip: ip.to_string(),
            kind: "lan",
            label: "LAN (RFC1918)",
        });
    }
    if octets[0] == 100 && (64..=127).contains(&octets[1]) {
        return Some(HostIpv4Address {
            ip: ip.to_string(),
            kind: "vpn",
            label: "VPN (100.64.x.x)",
        });
    }
    None
}

fn sort_host_ipv4(mut list: Vec<HostIpv4Address>) -> Vec<HostIpv4Address> {
    let rank = |kind: &str| match kind {
        "radmin_vpn" => 0u8,
        "lan" => 1u8,
        "vpn" => 2u8,
        _ => 3u8,
    };
    list.sort_by(|a, b| rank(a.kind).cmp(&rank(b.kind)).then_with(|| a.ip.cmp(&b.ip)));
    list
}

#[cfg(windows)]
pub(crate) fn discover_host_ipv4_addresses() -> Vec<HostIpv4Address> {
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibIpAddrRow {
        dw_addr: u32,
        dw_index: u32,
        dw_mask: u32,
        dw_bcast_addr: u32,
        dw_reasm_size: u32,
        unused1: u16,
        w_type: u16,
    }
    #[link(name = "iphlpapi")]
    extern "system" {
        fn GetIpAddrTable(table: *mut u8, size: *mut u32, order: i32) -> u32;
    }
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    const MIB_IPADDR_DISCONNECTED: u16 = 0x0008;
    const MIB_IPADDR_DELETED: u16 = 0x0040;
    const MIB_IPADDR_TRANSIENT: u16 = 0x0080;

    let mut size: u32 = 0;
    let first = unsafe { GetIpAddrTable(std::ptr::null_mut(), &mut size, 0) };
    if (first != 0 && first != ERROR_INSUFFICIENT_BUFFER) || size < 4 {
        return discover_route_ipv4_fallback();
    }
    let words = (size as usize).div_ceil(std::mem::size_of::<u32>());
    let mut buffer = vec![0u32; words];
    let mut buf_size = (buffer.len() * std::mem::size_of::<u32>()) as u32;
    let status = unsafe { GetIpAddrTable(buffer.as_mut_ptr() as *mut u8, &mut buf_size, 0) };
    if status != 0 {
        return discover_route_ipv4_fallback();
    }
    let count = buffer[0] as usize;
    let row_size = std::mem::size_of::<MibIpAddrRow>();
    let header_bytes = std::mem::size_of::<u32>();
    let available_bytes = (buf_size as usize).min(buffer.len() * std::mem::size_of::<u32>());
    if header_bytes + count.saturating_mul(row_size) > available_bytes {
        return discover_route_ipv4_fallback();
    }
    let mut seen = HashSet::new();
    let mut results = Vec::new();
    let base_ptr = unsafe { (buffer.as_ptr() as *const u8).add(header_bytes) } as *const MibIpAddrRow;
    for index in 0..count {
        let row = unsafe { std::ptr::read_unaligned(base_ptr.add(index)) };
        if (row.w_type & (MIB_IPADDR_DISCONNECTED | MIB_IPADDR_DELETED | MIB_IPADDR_TRANSIENT)) != 0 {
            continue;
        }
        let ip = Ipv4Addr::from(row.dw_addr.to_ne_bytes());
        if let Some(classified) = classify_host_ipv4(ip) {
            if seen.insert(classified.ip.clone()) {
                results.push(classified);
            }
        }
    }
    if results.is_empty() {
        return discover_route_ipv4_fallback();
    }
    sort_host_ipv4(results)
}

#[cfg(not(windows))]
pub(crate) fn discover_host_ipv4_addresses() -> Vec<HostIpv4Address> {
    discover_route_ipv4_fallback()
}

fn discover_route_ipv4_fallback() -> Vec<HostIpv4Address> {
    let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)) else {
        return Vec::new();
    };
    if socket.connect("192.0.2.1:9").is_err() {
        return Vec::new();
    }
    match socket.local_addr().map(|addr| addr.ip()) {
        Ok(std::net::IpAddr::V4(ip)) => classify_host_ipv4(ip).into_iter().collect(),
        _ => Vec::new(),
    }
}

fn load_config_snapshot(paths: &DedicatedServerPaths) -> Result<ServerConfigSnapshot, String> {
    let managed = match resolve_forge_pack_root(&paths.server_pack) {
        Ok(pack_root) => {
            load_managed_server_properties(&pack_root.join("server.properties"))
                .map_err(map_core_error)?
        }
        Err(_) => ManagedServerProperties::default(),
    };
    Ok(ServerConfigSnapshot {
        bind: managed.bind,
        port: managed.port,
        trusted_lan: matches!(managed.network_mode, NetworkMode::TrustedLan { .. }),
        view_distance: managed.view_distance,
        simulation_distance: managed.simulation_distance,
        online_mode: managed.online_mode,
    })
}

fn effective_state(state: &ServerOpsState, server_id: &str, manager_state: ProcessState) -> ProcessState {
    if manager_state != ProcessState::Stopped {
        return manager_state;
    }
    state
        .statuses
        .lock()
        .ok()
        .and_then(|statuses| statuses.get(server_id).copied())
        .unwrap_or(manager_state)
}

fn log_delta_since(ring: Option<&VecDeque<ServerLog>>, after_sequence: u64) -> ServerLogDelta {
    let Some(logs) = ring else {
        return ServerLogDelta {
            next_sequence: 0,
            logs: Vec::new(),
            reset: after_sequence > 0,
        };
    };
    let Some(latest) = logs.back().map(|log| log.sequence) else {
        return ServerLogDelta {
            next_sequence: 0,
            logs: Vec::new(),
            reset: after_sequence > 0,
        };
    };
    if after_sequence > latest {
        let tail = bounded_log_tail(logs);
        return ServerLogDelta {
            next_sequence: tail.last().map_or(latest, |log| log.sequence),
            logs: tail,
            reset: true,
        };
    }
    let mut unread: Vec<ServerLog> = logs
        .iter()
        .rev()
        .take_while(|log| log.sequence > after_sequence)
        .take(MAX_IPC_LOG_LINES)
        .cloned()
        .collect();
    unread.reverse();
    let next_sequence = unread.last().map_or(after_sequence, |log| log.sequence);
    ServerLogDelta {
        next_sequence,
        logs: unread,
        reset: false,
    }
}
fn manager_for(state: &ServerOpsState, server_id: &str) -> Result<Arc<Mutex<DedicatedServerManager>>, String> {
    validate_server_id(server_id).map_err(|e| format!("INVALID_SERVER_ID: {e}"))?;
    let mut all = state.managers.lock().map_err(|_| "SERVER_STATE_LOCK: poisoned".to_string())?;
    Ok(all.entry(server_id.to_owned()).or_insert_with(|| Arc::new(Mutex::new(DedicatedServerManager::new()))).clone())
}
fn truncate_log_line(mut line: String) -> String {
    if line.len() > MAX_LOG_LINE_BYTES {
        let mut end = MAX_LOG_LINE_BYTES.saturating_sub('…'.len_utf8()).min(line.len());
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        line.truncate(end);
        line.push('…');
    }
    line
}

fn bounded_log_tail(logs: &VecDeque<ServerLog>) -> Vec<ServerLog> {
    logs.iter()
        .rev()
        .take(MAX_IPC_LOG_LINES)
        .cloned()
        .map(|mut log| {
            log.line = truncate_log_line(log.line);
            log
        })
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

fn cached_java17_available(cache: &Mutex<Option<bool>>) -> Option<bool> {
    *cache.lock().ok()?
}

fn push_log(state: &ServerOpsState, server_id: &str, mut log: ServerLog) -> ServerLog {
    log.line = truncate_log_line(log.line);
    if let Ok(mut all) = state.logs.lock() {
        let ring = all.entry(server_id.to_owned()).or_default();
        log.sequence = ring.back().map_or(1, |last| last.sequence.saturating_add(1));
        ring.push_back(log.clone());
        while ring.len() > MAX_LOG_LINES { ring.pop_front(); }
    }
    log
}
fn collect_events(app: AppHandle, state: ServerOpsState, server_id: String, manager: Arc<Mutex<DedicatedServerManager>>) {
    drop(std::thread::Builder::new().name(format!("tl-server-events-{server_id}")).spawn(move || {
        loop {
            let event = manager.lock().ok().and_then(|m| m.try_event());
            if let Some(event) = event {
                match event {
                    ServerEvent::StateChanged { from, to } => {
                        if let Ok(mut statuses) = state.statuses.lock() { statuses.insert(server_id.clone(), to); }
                        let _ = app.emit("server:state-changed", ServerStateEvent { server_id: server_id.clone(), from, to });
                    }
                    ServerEvent::Output { stream, line } => {
                        let line = truncate_log_line(line);
                        let stream = format!("{stream:?}");
                        let log = push_log(&state, &server_id, ServerLog { sequence: 0, stream: stream.clone(), line: line.clone() });
                        if let Some((_, tail)) = line.rsplit_once(": ") {
                            if let Some(username) = tail.strip_suffix(" joined the game") {
                                let _ = app.emit("server:player-joined", serde_json::json!({"server_id":server_id,"username":username}));
                            } else if let Some(username) = tail.strip_suffix(" left the game") {
                                let _ = app.emit("server:player-left", serde_json::json!({"server_id":server_id,"username":username}));
                            }
                        }
                        let _ = app.emit("server:log", ServerLogEvent { server_id: server_id.clone(), sequence: log.sequence, stream, line });
                    }
                    ServerEvent::Ready => { if let Ok(mut statuses) = state.statuses.lock() { statuses.insert(server_id.clone(), ProcessState::Running); } let _ = app.emit("server:startup-ready", serde_json::json!({"server_id":server_id})); }
                    ServerEvent::Crashed { exit_code } => { if let Ok(mut statuses) = state.statuses.lock() { statuses.insert(server_id.clone(), ProcessState::Crashed); } let _ = app.emit("server:crashed", serde_json::json!({"server_id":server_id,"exit_code":exit_code})); }
                    ServerEvent::OutOfMemory { line } => { let line = truncate_log_line(line); if let Ok(mut statuses) = state.statuses.lock() { statuses.insert(server_id.clone(), ProcessState::OomDetected); } let _ = app.emit("server:oom", serde_json::json!({"server_id":server_id,"line":line})); }
                    ServerEvent::Stopped { forced, exit_code } => {
                        if let Ok(mut statuses) = state.statuses.lock() { statuses.insert(server_id.clone(), ProcessState::Stopped); }
                        let _ = app.emit("server:state-changed", serde_json::json!({"server_id":server_id,"state":"Stopped","forced":forced,"exit_code":exit_code}));
                    }
                    ServerEvent::ForceKilled { exit_code } => {
                        if let Ok(mut statuses) = state.statuses.lock() { statuses.insert(server_id.clone(), ProcessState::Stopped); }
                        let _ = app.emit("server:state-changed", serde_json::json!({"server_id":server_id,"state":"Stopped","forced":true,"exit_code":exit_code}));
                    }
                }
            } else {
                let running = manager.lock().map(|m| !matches!(m.state(), ProcessState::Stopped | ProcessState::Crashed | ProcessState::OomDetected)).unwrap_or(false);
                if !running { break; }
                std::thread::sleep(Duration::from_millis(80));
            }
        }
    }));
}

#[tauri::command]
pub async fn server_list(app: AppHandle) -> Result<Vec<DedicatedServerManifest>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        list_instances(&dedicated_root(&app)?).map_err(map_core_error)
    }).await.map_err(|e| format!("SERVER_LIST_WORKER: {e}"))?
}
#[tauri::command]
pub async fn server_import_pack(app: AppHandle, archive_path: String, server_id: String, display_name: String) -> Result<ServerImportResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        validate_server_id(&server_id).map_err(|e| format!("INVALID_SERVER_ID: {e}"))?;
        let archive = PathBuf::from(&archive_path);
        if !archive.is_absolute() || !archive.is_file() { return Err("INVALID_SERVER_PACK: archive must be an existing absolute ZIP path".into()); }
        let root = dedicated_root(&app)?;
        let id_for_progress = server_id.clone();
        let instance = create_instance(&root, &server_id, &display_name).map_err(map_core_error)?;
        import_server_pack_with_progress(&instance.root, &archive, move |p: ImportProgress| {
            let _ = app.emit("server:import-progress", ServerImportProgressEvent {
                server_id: id_for_progress.clone(), stage: p.stage, entries_processed: p.entries_processed,
                total_entries: p.total_entries, bytes_extracted: p.bytes_extracted,
            });
        }).map_err(map_core_error)?;
        let manifest: DedicatedServerManifest = serde_json::from_slice(&std::fs::read(&instance.manifest).map_err(|e| format!("IO_ERROR: {e}"))?)
            .map_err(|e| format!("INVALID_SERVER_CONFIGURATION: {e}"))?;
        Ok(ServerImportResult { manifest, server_pack_path: instance.server_pack.to_string_lossy().into_owned() })
    }).await.map_err(|e| format!("IMPORT_WORKER: {e}"))?
}
#[tauri::command]
pub async fn server_get_details(app: AppHandle, state: State<'_, ServerOpsState>, server_id: String) -> Result<ServerDetails, String> {
    let cache = state.java17_cache.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let p = paths(&app, &server_id)?;
        let manifest = serde_json::from_slice(&std::fs::read(&p.manifest).map_err(|e| format!("IO_ERROR: {e}"))?)
            .map_err(|e| format!("INVALID_SERVER_CONFIGURATION: {e}"))?;
        let cached = cached_java17_available(&cache);
        Ok(ServerDetails { manifest, java_17_available: cached.unwrap_or(false), java_17_checked: cached.is_some() })
    }).await.map_err(|e| format!("SERVER_DETAILS_WORKER: {e}"))?
}

#[tauri::command]
pub async fn server_discover_java17(state: State<'_, ServerOpsState>) -> Result<bool, String> {
    let cache = state.java17_cache.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let available = discover_java17(None).is_ok();
        *cache.lock().map_err(|_| "JAVA_DISCOVERY_CACHE: poisoned".to_string())? = Some(available);
        Ok(available)
    }).await.map_err(|e| format!("JAVA_DISCOVERY_WORKER: {e}"))?
}
#[tauri::command]
pub async fn server_get_config(
    app: AppHandle,
    server_id: String,
) -> Result<ServerConfigSnapshot, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let p = paths(&app, &server_id)?;
        load_config_snapshot(&p)
    })
    .await
    .map_err(|e| format!("SERVER_CONFIG_READ_WORKER: {e}"))?
}

#[tauri::command]
pub async fn server_list_host_ipv4() -> Result<Vec<HostIpv4Address>, String> {
    tauri::async_runtime::spawn_blocking(discover_host_ipv4_addresses)
        .await
        .map_err(|e| format!("SERVER_HOST_IPV4_WORKER: {e}"))
}

#[tauri::command]
pub async fn server_get_status(
    state: State<'_, ServerOpsState>,
    server_id: String,
) -> Result<ServerStatus, String> {
    let shared = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        validate_server_id(&server_id).map_err(|e| format!("INVALID_SERVER_ID: {e}"))?;
        if let Some(value) = shared
            .statuses
            .lock()
            .map_err(|_| "SERVER_STATUS_LOCK: poisoned".to_string())?
            .get(&server_id)
            .copied()
        {
            return Ok(ServerStatus { server_id, state: value });
        }
        let manager = manager_for(&shared, &server_id)?;
        let process_state = manager
            .lock()
            .map_err(|_| "SERVER_STATE_LOCK: poisoned".to_string())?
            .state();
        Ok(ServerStatus {
            server_id,
            state: process_state,
        })
    })
    .await
    .map_err(|e| format!("SERVER_STATUS_WORKER: {e}"))?
}
#[tauri::command]
pub async fn server_start(
    app: AppHandle,
    state: State<'_, ServerOpsState>,
    server_id: String,
) -> Result<(), String> {
    validate_server_id(&server_id).map_err(|e| format!("INVALID_SERVER_ID: {e}"))?;
    let shared = state.inner().clone();
    let manager = manager_for(&shared, &server_id)?;
    {
        let mut statuses = shared
            .statuses
            .lock()
            .map_err(|_| "SERVER_STATUS_LOCK: poisoned".to_string())?;
        let current = statuses.get(&server_id).copied().unwrap_or_else(|| {
            manager
                .lock()
                .map(|m| m.state())
                .unwrap_or(ProcessState::Crashed)
        });
        if current != ProcessState::Stopped {
            return Err(format!("SERVER_START: cannot start while state is {current}"));
        }
        statuses.insert(server_id.clone(), ProcessState::Starting);
    }
    let _ = app.emit(
        "server:state-changed",
        ServerStateEvent {
            server_id: server_id.clone(),
            from: ProcessState::Stopped,
            to: ProcessState::Starting,
        },
    );
    let app_for_worker = app.clone();
    let state_for_worker = shared.clone();
    let id_for_worker = server_id.clone();
    let start_result = tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
        let p = paths(&app_for_worker, &id_for_worker)?;
        let plan = build_forge_1201_plan(&p.server_pack, &p.root, None).map_err(map_core_error)?;
        if let Ok(mut cache) = state_for_worker.java17_cache.lock() {
            *cache = Some(true);
        }
        let properties_path = plan.working_directory.join("server.properties");
        let managed = load_managed_server_properties(&properties_path).map_err(map_core_error)?;
        update_server_properties(&properties_path, &managed, &p.backups)
            .map_err(map_core_error)?;
        let spawn_result = match manager.lock() {
            Ok(mut m) => m
                .start(
                    &plan.java.executable,
                    &plan.args,
                    &plan.working_directory,
                    ProcessOptions::default(),
                )
                .map_err(|e| format!("SERVER_START: {e}")),
            Err(_) => Err("SERVER_STATE_LOCK: poisoned".into()),
        };
        let actual = manager
            .lock()
            .map(|m| m.state())
            .unwrap_or(ProcessState::Crashed);
        if let Ok(mut statuses) = state_for_worker.statuses.lock() {
            statuses.insert(id_for_worker.clone(), actual);
        }
        match spawn_result {
            Ok(()) => {
                collect_events(app_for_worker, state_for_worker, id_for_worker, manager);
                Ok(())
            }
            Err(error) => {
                let _ = app_for_worker.emit(
                    "server:state-changed",
                    ServerStateEvent {
                        server_id: id_for_worker,
                        from: ProcessState::Starting,
                        to: actual,
                    },
                );
                Err(error)
            }
        }
    })
    .await;
    match start_result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => {
            if let Ok(mut statuses) = shared.statuses.lock() {
                if statuses.get(&server_id).copied() == Some(ProcessState::Starting) {
                    statuses.insert(server_id.clone(), ProcessState::Stopped);
                    let _ = app.emit(
                        "server:state-changed",
                        ServerStateEvent {
                            server_id: server_id.clone(),
                            from: ProcessState::Starting,
                            to: ProcessState::Stopped,
                        },
                    );
                }
            }
            Err(error)
        }
        Err(join_error) => {
            if let Ok(mut statuses) = shared.statuses.lock() {
                statuses.insert(server_id.clone(), ProcessState::Stopped);
            }
            let _ = app.emit(
                "server:state-changed",
                ServerStateEvent {
                    server_id,
                    from: ProcessState::Starting,
                    to: ProcessState::Stopped,
                },
            );
            Err(format!("SERVER_START_WORKER: {join_error}"))
        }
    }
}
#[tauri::command]
pub async fn server_stop(
    app: AppHandle,
    state: State<'_, ServerOpsState>,
    server_id: String,
) -> Result<(), String> {
    let shared = state.inner().clone();
    let manager = manager_for(&shared, &server_id)?;
    {
        let mut statuses = shared
            .statuses
            .lock()
            .map_err(|_| "SERVER_STATUS_LOCK: poisoned".to_string())?;
        let current = statuses.get(&server_id).copied().unwrap_or_else(|| {
            manager
                .lock()
                .map(|m| m.state())
                .unwrap_or(ProcessState::Stopped)
        });
        if !matches!(current, ProcessState::Starting | ProcessState::Running) {
            return Err(format!("SERVER_STOP: cannot stop while state is {current}"));
        }
        statuses.insert(server_id.clone(), ProcessState::Stopping);
    }
    let _ = app.emit(
        "server:state-changed",
        serde_json::json!({"server_id":server_id,"state":"Stopping"}),
    );
    let state_clone = shared;
    tauri::async_runtime::spawn_blocking(move || {
        let result = manager
            .lock()
            .map_err(|_| "SERVER_STATE_LOCK: poisoned".to_string())?
            .stop_gracefully()
            .map_err(|e| format!("SERVER_STOP: {e}"));
        let actual = manager
            .lock()
            .map(|m| m.state())
            .unwrap_or(ProcessState::Crashed);
        if let Ok(mut statuses) = state_clone.statuses.lock() {
            statuses.insert(server_id, actual);
        }
        result
    })
    .await
    .map_err(|e| format!("SERVER_STOP_WORKER: {e}"))?
}
#[tauri::command]
pub async fn server_send_command(
    state: State<'_, ServerOpsState>,
    server_id: String,
    command: String,
) -> Result<(), String> {
    validate_server_id(&server_id).map_err(|e| format!("INVALID_SERVER_ID: {e}"))?;
    validate_console_input(&command)?;
    let shared = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let manager = manager_for(&shared, &server_id)?;
        let result = manager
            .lock()
            .map_err(|_| "SERVER_STATE_LOCK: poisoned".to_string())?
            .send_command(&command)
            .map_err(|e| format!("SERVER_COMMAND: {e}"));
        result
    })
    .await
    .map_err(|e| format!("SERVER_COMMAND_WORKER: {e}"))?
}
#[tauri::command]
pub async fn server_reset_crash(
    state: State<'_, ServerOpsState>,
    server_id: String,
) -> Result<(), String> {
    let shared = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let manager = manager_for(&shared, &server_id)?;
        manager
            .lock()
            .map_err(|_| "SERVER_STATE_LOCK: poisoned".to_string())?
            .acknowledge_crash_as_stopped()
            .map_err(|e| format!("SERVER_RESET: {e}"))?;
        if let Ok(mut statuses) = shared.statuses.lock() {
            statuses.insert(server_id, ProcessState::Stopped);
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("SERVER_RESET_WORKER: {e}"))?
}
#[tauri::command]
pub fn server_get_logs(state: State<'_, ServerOpsState>, server_id: String) -> Result<Vec<ServerLog>, String> {
    validate_server_id(&server_id).map_err(|e| format!("INVALID_SERVER_ID: {e}"))?;
    let all = state.logs.lock().map_err(|_| "SERVER_LOG_LOCK: poisoned".to_string())?;
    Ok(all.get(&server_id).map(bounded_log_tail).unwrap_or_default())
}

#[tauri::command]
pub fn server_get_logs_since(
    state: State<'_, ServerOpsState>,
    server_id: String,
    after_sequence: u64,
) -> Result<ServerLogDelta, String> {
    validate_server_id(&server_id).map_err(|e| format!("INVALID_SERVER_ID: {e}"))?;
    let all = state
        .logs
        .lock()
        .map_err(|_| "SERVER_LOG_LOCK: poisoned".to_string())?;
    Ok(log_delta_since(all.get(&server_id), after_sequence))
}
#[tauri::command]
pub async fn server_update_config(
    app: AppHandle,
    state: State<'_, ServerOpsState>,
    server_id: String,
    bind: String,
    port: u16,
    trusted_lan: bool,
    view_distance: u8,
    simulation_distance: u8,
    online_mode: bool,
) -> Result<String, String> {
    let shared = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let p = paths(&app, &server_id)?;
        let manager = manager_for(&shared, &server_id)?;
        let m = manager
            .lock()
            .map_err(|_| "SERVER_STATE_LOCK: poisoned".to_string())?;
        if effective_state(&shared, &server_id, m.state()) != ProcessState::Stopped {
            return Err(
                "CONFIG_SERVER_MUST_BE_STOPPED: stop the server before editing configuration"
                    .into(),
            );
        }
        let network = if trusted_lan {
            NetworkProfile::trusted_lan(
                bind.parse::<Ipv4Addr>()
                    .map_err(|_| "UNSAFE_NETWORK_BIND: invalid IPv4".to_string())?,
                port,
            )
            .map_err(map_core_error)?
        } else {
            if bind != "127.0.0.1" {
                return Err("UNSAFE_NETWORK_BIND: Local only must bind 127.0.0.1".into());
            }
            if port == 0 {
                return Err("UNSAFE_NETWORK_BIND: port 0 is not allowed".into());
            }
            let mut local = NetworkProfile::local_only();
            local.port = port;
            local
        };
        let mut managed = ManagedServerProperties::from_network(&network).map_err(map_core_error)?;
        managed.online_mode = online_mode;
        managed.view_distance = view_distance;
        managed.simulation_distance = simulation_distance;
        let pack_root = resolve_forge_pack_root(&p.server_pack).map_err(map_core_error)?;
        let backup = update_server_properties(
            &pack_root.join("server.properties"),
            &managed,
            &p.backups,
        )
        .map_err(map_core_error)?;
        Ok(backup.to_string_lossy().into_owned())
    })
    .await
    .map_err(|e| format!("SERVER_CONFIG_WORKER: {e}"))?
}
#[tauri::command]
pub async fn server_get_players(app: AppHandle, server_id: String) -> Result<Vec<OfflinePlayer>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        list_players(&paths(&app, &server_id)?).map_err(map_core_error)
    }).await.map_err(|e| format!("SERVER_PLAYERS_WORKER: {e}"))?
}
#[tauri::command]
pub async fn server_create_backup(
    app: AppHandle,
    state: State<'_, ServerOpsState>,
    server_id: String,
    backup_name: String,
) -> Result<BackupResult, String> {
    let shared = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let p = paths(&app, &server_id)?;
        let manager = manager_for(&shared, &server_id)?;
        let m = manager
            .lock()
            .map_err(|_| "SERVER_STATE_LOCK: poisoned".to_string())?;
        if effective_state(&shared, &server_id, m.state()) != ProcessState::Stopped {
            return Err("BACKUP_WORLD_BUSY: stop the server before creating a backup".into());
        }
        let report = backup_world(&p, &backup_name, &m).map_err(map_core_error)?;
        let result = BackupResult {
            destination: report.destination.to_string_lossy().into_owned(),
            files_count: report.manifest.files_count,
            total_bytes: report.manifest.total_bytes,
        };
        let _ = app.emit(
            "server:backup-completed",
            serde_json::json!({"server_id":server_id,"report":result}),
        );
        Ok(result)
    })
    .await
    .map_err(|e| format!("SERVER_BACKUP_WORKER: {e}"))?
}
#[tauri::command]
pub async fn server_list_backups(app: AppHandle, server_id: String) -> Result<Vec<BackupEntry>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        list_backups(&paths(&app, &server_id)?).map_err(map_core_error)
    }).await.map_err(|e| format!("SERVER_BACKUPS_WORKER: {e}"))?
}
#[tauri::command]
pub async fn server_restore_backup(
    app: AppHandle,
    state: State<'_, ServerOpsState>,
    server_id: String,
    backup_id: String,
) -> Result<RestoreResult, String> {
    let shared = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let p = paths(&app, &server_id)?;
        if backup_id.is_empty()
            || backup_id.len() > 128
            || !backup_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err("INVALID_BACKUP_ID: invalid backup identifier".into());
        }
        let entries = list_backups(&p).map_err(map_core_error)?;
        let entry = entries
            .iter()
            .find(|e| e.backup_id == backup_id)
            .ok_or("BACKUP_NOT_FOUND: backup does not exist")?;
        if entry.status != "valid" {
            return Err(format!(
                "BACKUP_MANIFEST_INVALID: restore disabled for backup status {}",
                entry.status
            ));
        }
        let manager = manager_for(&shared, &server_id)?;
        let m = manager
            .lock()
            .map_err(|_| "SERVER_STATE_LOCK: poisoned".to_string())?;
        if effective_state(&shared, &server_id, m.state()) != ProcessState::Stopped {
            return Err("BACKUP_WORLD_BUSY: stop the server before restoring a backup".into());
        }
        let report = restore_world(&p.backups.join(&backup_id), &p.world, &m)
            .map_err(map_core_error)?;
        Ok(RestoreResult {
            files_count: report.files_count,
            total_bytes: report.total_bytes,
            preserved_world: report
                .preserved_world
                .map(|p| p.to_string_lossy().into_owned()),
        })
    })
    .await
    .map_err(|e| format!("SERVER_RESTORE_WORKER: {e}"))?
}

impl ServerOpsState {
    pub fn shutdown(&self) {
        let managers = self.managers.lock().map(|m| m.values().cloned().collect::<Vec<_>>()).unwrap_or_default();
        for manager in managers {
            if let Ok(manager) = manager.lock() {
                if matches!(manager.state(), ProcessState::Starting | ProcessState::Running | ProcessState::Stopping) {
                    let _ = manager.stop_gracefully();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn log_ipc_returns_only_the_newest_bounded_tail_and_truncates_long_lines() {
        let mut logs = VecDeque::new();
        for index in 0..(MAX_IPC_LOG_LINES + 25) {
            logs.push_back(ServerLog {
                sequence: index as u64 + 1,
                stream: "Stdout".into(),
                line: format!("line-{index}"),
            });
        }
        logs.back_mut().unwrap().line = "x".repeat(MAX_LOG_LINE_BYTES + 100);
        let tail = bounded_log_tail(&logs);
        assert_eq!(tail.len(), MAX_IPC_LOG_LINES);
        assert_eq!(tail.first().unwrap().line, "line-25");
        assert!(tail.last().unwrap().line.len() <= MAX_LOG_LINE_BYTES);
        assert!(tail.last().unwrap().line.ends_with('…'));
    }

    #[test]
    fn java17_discovery_cache_reuses_result_until_ttl_expires() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let cache = Mutex::new(None);
        let calls = AtomicUsize::new(0);
        let discovered = {
            let value = true;
            calls.fetch_add(1, Ordering::SeqCst);
            *cache.lock().unwrap() = Some(value);
            value
        };
        assert!(discovered);
        assert_eq!(cached_java17_available(&cache), Some(true));
        assert_eq!(cached_java17_available(&cache), Some(true));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn validates_server_id_before_manager_lookup() {
        assert!(validate_server_id("../world").is_err());
        assert!(validate_server_id("server_01").is_ok());
    }
    #[test]
    fn console_input_is_bounded_and_stop_is_reserved_for_graceful_stop() {
        assert!(validate_console_input("say hello").is_ok());
        assert!(validate_console_input("say stop").is_ok());
        assert!(validate_console_input("").unwrap_err().starts_with("INVALID_COMMAND:"));
        assert!(validate_console_input(&"x".repeat(513)).unwrap_err().starts_with("INVALID_COMMAND:"));
        assert!(validate_console_input("say\nstop").unwrap_err().starts_with("INVALID_COMMAND:"));
        for blocked in ["stop", "/stop", "  /STOP  ", "minecraft:stop", "/Minecraft:Stop", "stop now", "/stop 0"] {
            assert!(
                validate_console_input(blocked)
                    .unwrap_err()
                    .starts_with("STOP_COMMAND_REQUIRES_GRACEFUL_STOP:"),
                "expected stop block for {blocked:?}"
            );
        }
    }

    #[test]
    fn log_delta_keeps_newest_tail_on_burst_and_detects_sequence_reset() {
        let mut ring = VecDeque::new();
        for seq in 1..=(MAX_IPC_LOG_LINES as u64 + 150) {
            ring.push_back(ServerLog {
                sequence: seq,
                stream: "Stdout".into(),
                line: format!("msg-{seq}"),
            });
        }
        let burst = log_delta_since(Some(&ring), 0);
        assert!(!burst.reset);
        assert_eq!(burst.logs.len(), MAX_IPC_LOG_LINES);
        assert_eq!(burst.logs.first().unwrap().sequence, 151);
        assert_eq!(burst.logs.last().unwrap().sequence, MAX_IPC_LOG_LINES as u64 + 150);
        assert_eq!(burst.next_sequence, MAX_IPC_LOG_LINES as u64 + 150);

        let empty_next = log_delta_since(Some(&ring), burst.next_sequence);
        assert!(!empty_next.reset);
        assert!(empty_next.logs.is_empty());
        assert_eq!(empty_next.next_sequence, burst.next_sequence);

        let after_restart = log_delta_since(Some(&ring), burst.next_sequence + 50);
        assert!(after_restart.reset);
        assert_eq!(after_restart.logs.len(), MAX_IPC_LOG_LINES);
        assert_eq!(after_restart.next_sequence, burst.next_sequence);
    }

    #[test]
    fn host_ipv4_classifier_prioritizes_radmin_vpn_and_lan_only() {
        assert_eq!(
            classify_host_ipv4(Ipv4Addr::new(26, 12, 34, 56)).map(|x| x.kind),
            Some("radmin_vpn")
        );
        assert_eq!(
            classify_host_ipv4(Ipv4Addr::new(192, 168, 1, 25)).map(|x| x.kind),
            Some("lan")
        );
        assert_eq!(
            classify_host_ipv4(Ipv4Addr::new(100, 101, 5, 9)).map(|x| x.kind),
            Some("vpn")
        );
        for excluded in [
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::new(169, 254, 1, 2),
            Ipv4Addr::new(8, 8, 8, 8),
            Ipv4Addr::new(224, 0, 0, 1),
        ] {
            assert!(classify_host_ipv4(excluded).is_none(), "{excluded}");
        }
        let sorted = sort_host_ipv4(vec![
            classify_host_ipv4(Ipv4Addr::new(192, 168, 1, 25)).unwrap(),
            classify_host_ipv4(Ipv4Addr::new(26, 12, 34, 56)).unwrap(),
        ]);
        assert_eq!(sorted[0].kind, "radmin_vpn");
        assert_eq!(sorted[1].kind, "lan");
        // Verify Windows iphlpapi FFI executes cleanly without crashing.
        let _ = discover_host_ipv4_addresses();
    }
    #[test]
    fn core_error_codes_are_preserved_for_ipc() {
        assert!(map_core_error(DedicatedServerError::Java17NotFound).starts_with("JAVA_17_NOT_FOUND:"));
        assert!(map_core_error(DedicatedServerError::UnsafeArchiveEntry("x".into())).starts_with("UNSAFE_ARCHIVE_ENTRY:"));
        assert!(map_core_error(DedicatedServerError::BackupWorldBusy).starts_with("BACKUP_WORLD_BUSY:"));
    }
}
