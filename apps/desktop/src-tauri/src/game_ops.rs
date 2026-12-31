//! Windows Vanilla + independently reverified published Forge 1.16.5 launch bridge.
//! A spawned Java process is NOT a gameplay or LAN acceptance verdict.
use std::{
    collections::HashMap,
    fs, path::{Path, PathBuf},
    process::Child,
    sync::{Arc,Mutex,atomic::{AtomicBool,Ordering}}
};
use serde::{Deserialize,Serialize};
use serde_json::{json,Value};
use tauri::{AppHandle,Emitter,State};
use tl_core::{GameInstance,InstanceState,LoaderKind,LoaderSpec,OfflineProfile};
use tl_storage::{default_data_dir,InstanceStore,ProfileStore,SqliteStore};
use uuid::Uuid;
use crate::java_settings;

#[derive(Default)]
pub struct GameState {
    installs: Mutex<HashMap<Uuid,Arc<AtomicBool>>>,
    children: Mutex<HashMap<Uuid,Child>>
}
#[derive(Serialize)]
pub struct GameStatus {
    pub instance_id:String,
    pub install_state:InstanceState,
    pub installing:bool,
    pub pid:Option<u32>,
    pub process_state:String,
    pub last_error:Option<String>,
}
#[derive(Serialize)]
pub struct StartedProcess {
    pub pid:u32,
    pub started_at:String,
    pub log_path:String,
    pub stderr_path:String,
    pub latest_log_path:String,
    pub termination_state:&'static str,
}
#[derive(Deserialize)]
pub struct NewVanillaInstance {
    pub name:String,
    pub version:String,
    pub profile_id:String,
}
fn id(raw:&str)->Result<Uuid,String>{
    Uuid::parse_str(raw).map_err(|_|"Invalid UUID".into())
}
fn db()->Result<SqliteStore,String>{
    SqliteStore::open(&default_data_dir().map_err(|e|e.to_string())?).map_err(|e|e.to_string())
}
fn find_instance(uuid:Uuid)->Result<GameInstance,String>{
    db()?.get_instance(uuid).map_err(|e|e.to_string())?
       .ok_or_else(||"Instance does not exist".into())
}
fn root(i:&GameInstance)->Result<PathBuf,String>{
    i.validate().map_err(|e|e.to_string())?;
    let base=default_data_dir().map_err(|e|e.to_string())?;
    if !matches!(&i.loader.kind,LoaderKind::Vanilla|LoaderKind::Forge){
        return Err("Only Vanilla and independently verified published Forge are supported".into())
    }
    let root=base.join(&i.root_path);
    for part in root.ancestors().take_while(|p|p.starts_with(&base)) {
        if part.exists() && fs::symlink_metadata(part).map_err(|e|e.to_string())?.file_type().is_symlink(){
            return Err("Refusing symlinked instance directory".into())
        }
    }
    Ok(root)
}
fn update_state(uuid:Uuid,next:InstanceState)->Result<(),String>{
    let mut store=db()?;
    let mut record=store.get_instance_versioned(uuid).map_err(|e|e.to_string())?
        .ok_or_else(||"Instance missing from SQLite".to_owned())?;
    if record.value.state==next {return Ok(())}
    record.value.state=next;
    store.update_instance_if_revision(&record.value,record.revision)
        .map_err(|e|format!("Instance revision conflict or storage failure: {e}"))?;
    Ok(())
}
fn error_file(uuid:Uuid)->Result<PathBuf,String>{
    let instance=find_instance(uuid)?;
    Ok(root(&instance)?.join("vanilla-install-error.txt"))
}
fn save_error(uuid:Uuid,error:&str){
    if let Ok(path)=error_file(uuid){
        if let Some(parent)=path.parent(){let _=fs::create_dir_all(parent);}
        // Keep diagnostics local, bounded, and useful across launcher restarts.
        let concise:String=error.chars().take(8192).collect();
        let _=fs::write(path,concise);
    }
}
fn clear_error(uuid:Uuid){
    if let Ok(path)=error_file(uuid){let _=fs::remove_file(path);}
}
fn read_error(uuid:Uuid)->Option<String>{
    let path=error_file(uuid).ok()?;
    if fs::metadata(&path).ok()?.len()>8192 {return None}
    fs::read_to_string(path).ok()
}
fn event(app:&AppHandle,instance:Uuid,phase:&str,key:&str){
    event_detail(app,instance,phase,key,json!({}));
}
fn event_detail(app:&AppHandle,instance:Uuid,phase:&str,key:&str,details:Value){
    // Only actual values reported by tl-game; bytes/percentage stay unknown.
    let _=app.emit("download-progress",json!({
        "contract_version":1,"operation_id":instance.to_string(),
        "instance_id":instance.to_string(),
        "timestamp":chrono::Utc::now().to_rfc3339(),
        "phase":phase,"message_key":key,"details":details,"percent":null
    }));
}
#[tauri::command]
pub async fn instance_create_vanilla(req:NewVanillaInstance)->Result<GameInstance,String>{
    tauri::async_runtime::spawn_blocking(move || {
        let profile=id(&req.profile_id)?;
        if db()?.get_profile(profile).map_err(|e|e.to_string())?.is_none(){
            return Err("Persisted offline profile not found".into())
        }
        let instance=GameInstance::new(req.name,req.version,LoaderSpec{kind:LoaderKind::Vanilla,version:None},profile)
           .map_err(|e|e.to_string())?;
        let mut store=db()?;
        store.create_instance(&instance).map_err(|e|e.to_string())?;
        Ok(instance)
    }).await.map_err(|e|format!("Instance create worker failed: {e}"))?
}
/// Removing an instance always preserves its private data (including saves)
/// in app-local deleted-instances/<uuid>, allowing manual recovery. The original
/// CurseForge installation is never used as a deletion target.
#[derive(Serialize)]
pub struct RemovedInstance {
    pub id: String,
    pub archived_path: Option<String>,
}

fn archive_instance_directory(i:&GameInstance)->Result<Option<PathBuf>,String> {
    let base=default_data_dir().map_err(|e|e.to_string())?;
    archive_instance_directory_under(&base,i)
}

fn strip_windows_verbatim_prefix(path: &Path) -> Option<String> {
    let raw = path.to_str()?;
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    if raw.starts_with(r"\\?\UNC\") || raw.starts_with(r"\\?\unc\") {
        return None;
    }
    let normalized = raw.strip_prefix(r"\\?\").unwrap_or(raw);
    if normalized.is_empty() {
        return None;
    }
    Some(normalized.to_owned())
}

fn resolve_executable_in_paths(executable: &Path, path_env: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    if executable.is_absolute() {
        return executable.is_file().then(|| {
            fs::canonicalize(executable).unwrap_or_else(|_| executable.to_path_buf())
        });
    }
    let has_exe = executable
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
    let with_exe = if has_exe {
        None
    } else {
        executable
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| PathBuf::from(format!("{name}.exe")))
    };
    let search_paths = path_env?;
    for dir in std::env::split_paths(search_paths) {
        let direct = dir.join(executable);
        if direct.is_file() {
            return Some(fs::canonicalize(&direct).unwrap_or(direct));
        }
        if let Some(ref exe_name) = with_exe {
            let candidate = dir.join(exe_name);
            if candidate.is_file() {
                return Some(fs::canonicalize(&candidate).unwrap_or(candidate));
            }
        }
    }
    None
}

#[cfg(windows)]
mod gpu_pref {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    type Hkey = *mut c_void;
    const HKEY_CURRENT_USER: Hkey = 0x8000_0001u32 as usize as Hkey;
    const KEY_QUERY_VALUE: u32 = 0x0001;
    const KEY_SET_VALUE: u32 = 0x0002;
    const REG_SZ: u32 = 1;
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const USER_GPU_PREFS_SUBKEY: &str = "Software\\Microsoft\\DirectX\\UserGpuPreferences";
    const HIGH_PERFORMANCE_VALUE: &str = "GpuPreference=2;";

    #[link(name = "advapi32")]
    extern "system" {
        fn RegCreateKeyExW(
            hkey: Hkey,
            sub_key: *const u16,
            reserved: u32,
            class: *const u16,
            options: u32,
            sam_desired: u32,
            security_attributes: *const c_void,
            phk_result: *mut Hkey,
            disposition: *mut u32,
        ) -> i32;
        fn RegQueryValueExW(
            hkey: Hkey,
            value_name: *const u16,
            reserved: *mut u32,
            value_type: *mut u32,
            data: *mut u8,
            data_len: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            hkey: Hkey,
            value_name: *const u16,
            reserved: u32,
            value_type: u32,
            data: *const u8,
            cb_data: u32,
        ) -> i32;
        fn RegCloseKey(hkey: Hkey) -> i32;
    }

    struct RegKeyGuard(Hkey);
    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }

    fn to_wide_null(text: &str) -> Vec<u16> {
        std::ffi::OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// Ensure Windows assigns High Performance GPU (`GpuPreference=2;`) to the
    /// client Java executable without overwriting any existing user preference.
    pub fn ensure_high_performance_gpu_for_subkey(
        subkey: &str,
        executable_path: &str,
    ) -> Result<bool, String> {
        let subkey_w = to_wide_null(subkey);
        let value_name_w = to_wide_null(executable_path);
        let mut hkey: Hkey = std::ptr::null_mut();
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                0,
                std::ptr::null(),
                0,
                KEY_QUERY_VALUE | KEY_SET_VALUE,
                std::ptr::null(),
                &mut hkey,
                std::ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(format!("RegCreateKeyExW failed with code {status}"));
        }
        let _guard = RegKeyGuard(hkey);

        let query_status = unsafe {
            RegQueryValueExW(
                hkey,
                value_name_w.as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if query_status == ERROR_SUCCESS {
            return Ok(false);
        }
        if query_status != ERROR_FILE_NOT_FOUND {
            return Err(format!("RegQueryValueExW failed with code {query_status}"));
        }

        let data_w = to_wide_null(HIGH_PERFORMANCE_VALUE);
        let byte_len = u32::try_from(data_w.len() * std::mem::size_of::<u16>())
            .map_err(|_| "GPU preference registry value length overflow")?;
        let set_status = unsafe {
            RegSetValueExW(
                hkey,
                value_name_w.as_ptr(),
                0,
                REG_SZ,
                data_w.as_ptr().cast::<u8>(),
                byte_len,
            )
        };
        if set_status != ERROR_SUCCESS {
            return Err(format!("RegSetValueExW failed with code {set_status}"));
        }
        Ok(true)
    }

    pub fn ensure_high_performance_gpu_preference(java: &Path) -> Result<bool, String> {
        let Some(resolved) =
            super::resolve_executable_in_paths(java, std::env::var_os("PATH").as_deref())
        else {
            return Ok(false);
        };
        let Some(normalized) = super::strip_windows_verbatim_prefix(&resolved) else {
            return Ok(false);
        };
        ensure_high_performance_gpu_for_subkey(USER_GPU_PREFS_SUBKEY, &normalized)
    }
}

#[cfg(not(windows))]
mod gpu_pref {
    use std::path::Path;
    pub fn ensure_high_performance_gpu_preference(_java: &Path) -> Result<bool, String> {
        Ok(false)
    }
}

fn is_transient_dir_lock(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::PermissionDenied
        || matches!(error.raw_os_error(), Some(5) | Some(32))
}

fn format_archive_rename_error(error: &std::io::Error) -> String {
    if is_transient_dir_lock(error) {
        format!(
            "Unable to archive instance: another app (Minecraft, Crash Assistant, File Explorer, or an editor) is still using files inside this instance folder. Close them and retry. ({error})"
        )
    } else {
        format!("Unable to archive instance: {error}")
    }
}

fn rename_instance_dir_with_retry(source: &Path, target: &Path) -> Result<(), String> {
    const MAX_ATTEMPTS: usize = 6;
    for attempt in 1..=MAX_ATTEMPTS {
        match fs::rename(source, target) {
            Ok(()) => return Ok(()),
            Err(error) if is_transient_dir_lock(&error) && attempt < MAX_ATTEMPTS => {
                std::thread::sleep(std::time::Duration::from_millis(150));
            }
            Err(error) => return Err(format_archive_rename_error(&error)),
        }
    }
    Err("Unable to archive instance: directory rename exhausted retries".into())
}

fn archive_instance_directory_under(base:&Path,i:&GameInstance)->Result<Option<PathBuf>,String> {
    i.validate().map_err(|e|e.to_string())?;
    let source=base.join(&i.root_path);
    if source != base.join("instances").join(i.id.to_string()) {
        return Err("Instance removal refused unsafe or unexpected root".into());
    }
    for part in source.ancestors().take_while(|path|path.starts_with(base)) {
        if fs::symlink_metadata(part).is_ok_and(|meta|meta.file_type().is_symlink()) {
            return Err("Refusing symlinked instance or data root".into());
        }
    }
    match fs::symlink_metadata(&source) {
        Err(error) if error.kind()==std::io::ErrorKind::NotFound=>return Ok(None),
        Err(error)=>return Err(format!("Unable to inspect instance directory: {error}")),
        Ok(metadata) if !metadata.is_dir() || metadata.file_type().is_symlink()=>
            return Err("Instance removal requires a regular private directory".into()),
        _=>{}
    }
    let parent=base.join("deleted-instances");
    if parent.exists() {
        let metadata=fs::symlink_metadata(&parent).map_err(|e|e.to_string())?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err("Unsafe deleted-instances directory".into());
        }
    } else {
        fs::create_dir(&parent).map_err(|e|e.to_string())?;
    }
    let target=parent.join(i.id.to_string());
    if fs::symlink_metadata(&target).is_ok() {
        return Err("Deleted instance backup already exists; refusing overwrite".into());
    }
    rename_instance_dir_with_retry(&source, &target)?;
    Ok(Some(target))
}

#[tauri::command]
pub async fn instance_remove(
    state:State<'_,Arc<GameState>>,
    instance_id:String,
    confirm_instance_id:String
)->Result<RemovedInstance,String>{
    let shared=state.inner().clone();
    tauri::async_runtime::spawn_blocking(move ||
        remove_instance_work(shared,&instance_id,&confirm_instance_id)
    ).await.map_err(|e|e.to_string())?
}

fn remove_instance_work(
    state:Arc<GameState>,instance_id:&str,confirm_instance_id:&str
)->Result<RemovedInstance,String>{
    let uuid=id(instance_id)?;
    if confirm_instance_id!=uuid.to_string() {
        return Err("Confirmation ID must exactly match the selected instance".into());
    }
    let instance=find_instance(uuid)?;
    // A pending install or Forge publish may still own private files.
    if !matches!(instance.state,InstanceState::Empty|InstanceState::Ready|
        InstanceState::NeedsAction|InstanceState::Failed|InstanceState::Cancelled) {
        return Err("Cannot remove an instance while install or publication is pending".into());
    }
    let installs=state.installs.lock().map_err(|_|"Install lock poisoned")?;
    if installs.contains_key(&uuid) {
        return Err("Cannot remove an instance while its install worker is active".into());
    }
    let mut children=state.children.lock().map_err(|_|"Process lock poisoned")?;
    if let Some(child)=children.get_mut(&uuid) {
        if child.try_wait().map_err(|e|e.to_string())?.is_none() {
            return Err("Stop the running Minecraft process before removing its instance".into());
        }
        children.remove(&uuid);
    }
    let archived=archive_instance_directory(&instance)?;
    let mut store=db()?;
    if let Err(error)=store.delete_instance_record(uuid) {
        if let Some(ref path)=archived {
            let original=root(&instance)?;
            if let Err(restore_error)=fs::rename(path,&original) {
                return Err(format!(
                    "SQLite removal failed ({error}); recovery archive at {} (restore failed: {restore_error})",
                    path.display()
                ));
            }
        }
        return Err(format!("SQLite instance removal failed: {error}"));
    }
    drop(children);
    drop(installs);
    Ok(RemovedInstance{
        id:uuid.to_string(),
        archived_path:archived.map(|p|p.to_string_lossy().into_owned())
    })
}

fn game_dir_for(root:&Path)->PathBuf {
    // Vanilla's established world location remains untouched.
    root.join("game")
}
fn launch_game_dir(i:&GameInstance,root:&Path)->PathBuf {
    // CurseForge staged overrides and mods/ are rooted at the Forge instance.
    // Saves stay here across subsequent launches, not in a new temporary dir.
    if matches!(&i.loader.kind,LoaderKind::Forge){root.to_path_buf()}
    else{game_dir_for(root)}
}
fn valid_installed_version(i:&GameInstance,version:&Value)->bool {
    match &i.loader.kind {
        LoaderKind::Vanilla=>version["id"]==i.minecraft_version,
        LoaderKind::Forge=>i.loader.version.as_ref().is_some_and(|v|{
                // The loader's audited receipt gates supported Minecraft/Forge
                // families. Desktop only checks the persisted exact selection.
                version["id"]==format!("{}-forge-{v}",i.minecraft_version)
                    && version["inheritsFrom"]==i.minecraft_version
                    && version["mainClass"].as_str().is_some_and(|s| !s.is_empty())
                    && tl_game::required_java(version).is_ok_and(|major| (8..=25).contains(&major))
            }),
        _=>false
    }
}
/// Vanilla preserves its original strict foundation gate. Forge opts into a
/// separate identity contract and can only launch after installed receipt
/// verification in installed_launch_metadata. No version fixture is assumed.
fn validate_game_identity_binding(
    instance:&GameInstance,
    profile:&OfflineProfile,
    request:&tl_core::LaunchRequest,
)->Result<(),String>{
    let outcome=match &instance.loader.kind{
        LoaderKind::Vanilla=>tl_game::foundation::validate_launch_context(instance,profile,request),
        LoaderKind::Forge=>tl_game::foundation::validate_forge_launch_context(instance,profile,request),
        _=>return Err("Unsupported game loader".into())
    };
    outcome.map_err(|e|e.to_string())
}
fn count_native_dlls(natives:&Path)->Result<usize,String>{
    let mut count=0;
    for entry in fs::read_dir(natives).map_err(|e|format!("Native extraction directory unreadable: {e}"))? {
        let entry=entry.map_err(|e|format!("Native extraction read failed: {e}"))?;
        let kind=entry.file_type().map_err(|e|e.to_string())?;
        if kind.is_symlink(){return Err("Native extraction contains unexpected symlink".into())}
        if kind.is_file() && entry.path().extension().and_then(|x|x.to_str())
            .is_some_and(|x|x.eq_ignore_ascii_case("dll")) {count+=1;}
    }
    if count==0 {return Err("Native extraction completed without Windows DLLs".into())}
    Ok(count)
}
fn install_work(app:AppHandle,uuid:Uuid,cancel:Arc<AtomicBool>)->Result<(),String>{
    let i=find_instance(uuid)?;
    if !matches!(&i.loader.kind,LoaderKind::Vanilla){
        return Err("Use the trusted Forge publication workflow, not Vanilla Install".into());
    }
    let dir=root(&i)?;
    if cancel.load(Ordering::Relaxed){return Err("Install cancelled".into())}
    event(&app,uuid,"resolving","Resolving official Mojang Vanilla metadata");
    let version=tl_game::vanilla::resolve_official_version(&i.minecraft_version).map_err(|e|e.to_string())?;
    if cancel.load(Ordering::Relaxed){return Err("Install cancelled".into())}
    update_state(uuid,InstanceState::Downloading)?;
    event(&app,uuid,"downloading","Downloading and verifying official Mojang files");
    let installed=tl_game::vanilla::install_vanilla(&version,&dir,&cancel).map_err(|e|e.to_string())?;
    event_detail(&app,uuid,"downloading","Official Mojang files downloaded with SHA-1 verification",
        json!({"downloaded_files":installed.downloaded_files,"native_archives":installed.native_archives.len()}));
    if cancel.load(Ordering::Relaxed){return Err("Install cancelled".into())}
    update_state(uuid,InstanceState::Verifying)?;
    event(&app,uuid,"verifying","Extracting verified native DLLs");
    // Unique native path prevents overwriting any existing game files/worlds.
    let natives=dir.join(format!("natives-{}",Uuid::new_v4()));
    tl_game::vanilla::extract_natives(&installed.native_archives,&natives).map_err(|e|e.to_string())?;
    let native_dll_count=count_native_dlls(&natives)?;
    if cancel.load(Ordering::Relaxed){return Err("Install cancelled".into())}
    event(&app,uuid,"verifying","Independently rehashing installed Mojang client, libraries, natives and assets");
    let evidence_dir=dir.join("evidence");
    fs::create_dir_all(&evidence_dir).map_err(|e|e.to_string())?;
    let attest=evidence_dir.join(format!("install-checksums-{}.json",Uuid::new_v4()));
    let verified_files=tl_game::vanilla_evidence::write_install_checksums(&version,&dir,&attest)
        .map_err(|e|format!("Installed checksum verification failed: {e}"))?;
    if verified_files != installed.downloaded_files {
        return Err(format!("Verified-file count mismatch: expected {}, got {}",installed.downloaded_files,verified_files))
    }
    event_detail(&app,uuid,"verifying","Independent SHA-1 file attestation complete",
        json!({"verified_files":verified_files,"native_dll_count":native_dll_count}));
    if cancel.load(Ordering::Relaxed){return Err("Install cancelled".into())}
    // Never remove or reinitialize the game directory; it owns persistent saves.
    fs::create_dir_all(game_dir_for(&dir)).map_err(|e|e.to_string())?;
    let metadata=json!({"version":version,"natives_dir":natives,"native_dll_count":native_dll_count,"verified_files":verified_files,"checksum_evidence":attest});
    let tmp=dir.join(format!(".vanilla-install-{}.tmp",Uuid::new_v4()));
    fs::write(&tmp,serde_json::to_vec(&metadata).map_err(|e|e.to_string())?)
        .map_err(|e|e.to_string())?;
    fs::rename(&tmp,dir.join("vanilla-install.json")).map_err(|e|e.to_string())?;
    update_state(uuid,InstanceState::Ready)?;
    clear_error(uuid);
    event(&app,uuid,"ready","Vanilla files verified; launch prerequisites still checked on Play");
    Ok(())
}
#[tauri::command]
pub async fn game_install(app:AppHandle,state:State<'_,Arc<GameState>>,instance_id:String)->Result<String,String>{
    let shared=state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let uuid=id(&instance_id)?;
        let i=find_instance(uuid)?;
        if !matches!(&i.loader.kind,LoaderKind::Vanilla){
            return Err("Forge/modpacks must use the verified Forge publisher".into());
        }
        root(&i)?;
        if !matches!(&i.state,InstanceState::Empty|InstanceState::Failed|InstanceState::Cancelled|InstanceState::NeedsAction){
            return Err(format!("Cannot install instance in state {:?}",i.state))
        }
        let mut installs=shared.installs.lock().map_err(|_|"Install lock poisoned")?;
        if installs.contains_key(&uuid){return Err("Install already in progress".into())}
        update_state(uuid,InstanceState::Planned)?;
        clear_error(uuid);
        let cancelled=Arc::new(AtomicBool::new(false));
        installs.insert(uuid,cancelled.clone());
        drop(installs);
        let worker=shared.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let outcome=install_work(app.clone(),uuid,cancelled.clone());
            if let Err(ref e)=outcome {
                let status=if cancelled.load(Ordering::Relaxed) || e=="Install cancelled"{
                    InstanceState::Cancelled
                }else{InstanceState::Failed};
                let is_cancelled=matches!(&status,InstanceState::Cancelled);
                save_error(uuid,e);
                let _=update_state(uuid,status);
                event(&app,uuid,if is_cancelled{"cancelled"}else{"failed"},e);
            }
            if let Ok(mut tasks)=worker.installs.lock(){tasks.remove(&uuid);}
        });
        Ok(instance_id)
    }).await.map_err(|e|format!("Install setup worker failed: {e}"))?
}
#[tauri::command]
pub fn game_cancel(state:State<'_,Arc<GameState>>,instance_id:String)->Result<(),String>{
    let uuid=id(&instance_id)?;
    let map=state.installs.lock().map_err(|_|"Install lock poisoned")?;
    let cancel=map.get(&uuid).ok_or("No cancellable install running")?;
    cancel.store(true,Ordering::Relaxed);
    Ok(())
}
#[tauri::command]
pub async fn game_status(state:State<'_,Arc<GameState>>,instance_id:String)->Result<GameStatus,String>{
    let shared=state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let uuid=id(&instance_id)?;
        let mut i=find_instance(uuid)?;
        let installing=shared.installs.lock().map_err(|_|"Install lock poisoned")?.contains_key(&uuid);
        if !installing && i.loader.kind==LoaderKind::Forge && i.state==InstanceState::Verifying {
            match reconcile_published_forge(&i) {
                Ok(true)=>{clear_error(uuid);i=find_instance(uuid)?;},
                Ok(false)=>{},
                Err(err)=>save_error(uuid,&format!("Forge publish recovery blocked: {err}"))
            }
        }
        if !installing && matches!(&i.state,InstanceState::Planned|InstanceState::Downloading|InstanceState::Verifying)
            && !(i.loader.kind==LoaderKind::Forge && i.state==InstanceState::Verifying) {
            let reason="Install worker was interrupted by a launcher restart; retry install to resume verification";
            save_error(uuid,reason);
            update_state(uuid,InstanceState::Failed)?;
            i=find_instance(uuid)?;
        }
        let mut children=shared.children.lock().map_err(|_|"Process lock poisoned")?;
        let mut pid=None;
        let mut process_state="not_running".to_owned();
        if let Some(child)=children.get_mut(&uuid) {
            match child.try_wait() {
                Ok(Some(result))=>{
                    process_state=if result.success(){"exited"}else{"crashed"}.into();
                    children.remove(&uuid);
                },
                Ok(None)=>{pid=Some(child.id());process_state="running".into();},
                Err(e)=>return Err(format!("Process status failed: {e}"))
            }
        }
        Ok(GameStatus{instance_id,install_state:i.state,installing,pid,process_state,last_error:read_error(uuid)})
    }).await.map_err(|e|format!("Game status worker failed: {e}"))?
}
fn installed_metadata(dir:&Path)->Result<(Value,PathBuf),String>{
    let meta=dir.join("vanilla-install.json");
    let bytes=fs::read(&meta).map_err(|_|"Verified install metadata missing; run Vanilla Install".to_owned())?;
    if bytes.len()>32*1024*1024{return Err("Install metadata is too large".into())}
    let data:Value=serde_json::from_slice(&bytes).map_err(|e|e.to_string())?;
    let version=data.get("version").cloned().ok_or("Version metadata missing")?;
    let native_str=data.get("natives_dir").and_then(Value::as_str).ok_or("Natives path missing")?;
    let natives=PathBuf::from(native_str);
    if !natives.is_dir() || !natives.starts_with(dir) {
       return Err("Unsafe or missing natives directory".into())
    }
    count_native_dlls(&natives)?;
    // For new installations, require the SHA-1 manifest generated by the merged G2 verifier.
    if let Some(path)=data.get("checksum_evidence").and_then(Value::as_str) {
        let evidence=PathBuf::from(path);
        if !evidence.starts_with(dir) || !evidence.is_file(){
            return Err("Installed checksum evidence missing or outside instance directory".into())
        }
    }
    Ok((version,natives))
}

/// Never trust an instance READY flag alone: re-hash the published Forge
/// modpack, every official library/client/asset, overrides and natives at
/// preflight AND immediately before launching Java.
fn installed_launch_metadata(i:&GameInstance,dir:&Path)->Result<(Value,PathBuf,Option<tl_pack::skin_compat::Candidate>),String>{
    match &i.loader.kind {
        LoaderKind::Vanilla=>installed_metadata(dir).map(|(v,n)|(v,n,None)),
        LoaderKind::Forge=>{
            let trusted = db()?.get_forge_receipt_anchor(i.id)
                .map_err(|e|e.to_string())?
                .ok_or("Trusted Forge receipt digest missing from SQLite")?;
            let record=tl_pack::forge_publish::reverify_published_forge(dir,&trusted)?;
            if i.minecraft_version!=record.minecraft_version
                || i.loader.version.as_deref()!=Some(record.forge_version.as_str()){
                return Err("Published Forge version does not match SQLite instance".into())
            }
            let natives=dir.join(&record.natives_relative_path);
            let provider=tl_pack::skin_compat::candidate(&record.minecraft_version,"forge")
                .filter(|spec| record.verified_overrides.iter().any(|entry|
                    entry.relative_path==spec.relative_path() && entry.sha256==spec.sha256));
            Ok((record.version,natives,provider))
        },
        _=>Err("Unsupported loader for Desktop Play".into())
    }
}

#[derive(Serialize)]
pub struct LaunchPreflight {
    pub instance_id:String,
    pub java_path:String,
    pub required_java:u32,
    pub xms_mb:u32,
    pub xmx_mb:u32,
    pub skin_provider_status:String,
}
/// No process is created here. Checking readiness never claims G3.
#[tauri::command]
pub async fn game_preflight(instance_id:String,profile_id:String)->Result<LaunchPreflight,String>{
    tauri::async_runtime::spawn_blocking(move || preflight_work(instance_id,profile_id))
        .await.map_err(|e|e.to_string())?
}
fn preflight_work(instance_id:String,profile_id:String)->Result<LaunchPreflight,String>{
    let uuid=id(&instance_id)?;
    let profile_uuid=id(&profile_id)?;
    let i=find_instance(uuid)?;
    if !matches!(&i.state,InstanceState::Ready){
        return Err("Instance must be verified and READY".into())
    }
    let profile=db()?.get_profile(profile_uuid).map_err(|e|e.to_string())?
        .ok_or("Offline profile not in SQLite")?;
    let req=tl_core::LaunchRequest{
        instance_id:uuid,profile_id:profile_uuid,java_path:None,
        min_ram_mb:None,max_ram_mb:None,extra_jvm_args:None
    };
    validate_game_identity_binding(&i,&profile,&req)?;
    let dir=root(&i)?;
    let (version,natives,provider)=installed_launch_metadata(&i,&dir)?;
    if !valid_installed_version(&i,&version){
        return Err("Installed version metadata mismatch".into())
    }
    let prefs=java_settings::read(&instance_id)?;
    java_settings::validate(prefs.xms_mb,prefs.xmx_mb,&prefs.java_path,
        &java_settings::system_memory()?)?;
    let required=tl_game::required_java(&version).map_err(|e|e.to_string())?;
    let identity=tl_game::vanilla::VanillaIdentity::from_offline_profile(&profile)
        .map_err(|e|e.to_string())?;
    let paths=tl_game::vanilla::VanillaPaths{
        root:dir.clone(),game_dir:launch_game_dir(&i,&dir),natives_dir:natives,
        java:java_settings::java_executable(&prefs)
    };
    let _command=tl_game::vanilla::build_vanilla_launch(&version,&paths,&identity,prefs.xms_mb,prefs.xmx_mb)
        .map_err(|e|e.to_string())?;
    Ok(LaunchPreflight{
        instance_id,java_path:paths.java.to_string_lossy().into_owned(),
        required_java:required,xms_mb:prefs.xms_mb,xmx_mb:prefs.xmx_mb,
        skin_provider_status: if provider.is_some() { "ProviderInstalledUnverified".into() } else { "PreviewOnly".into() }
    })
}

#[tauri::command]
pub async fn game_launch(
    app:AppHandle,
    state:State<'_,Arc<GameState>>,
    lan_state:State<'_,Arc<crate::skin_ops::LanSkinState>>,
    request:tl_core::LaunchRequest
)->Result<StartedProcess,String>{
    let shared=state.inner().clone();
    let lan_shared=lan_state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || launch_work(app,shared,lan_shared,request))
        .await.map_err(|e|e.to_string())?
}
fn launch_work(
    app:AppHandle,
    state:Arc<GameState>,
    lan_state:Arc<crate::skin_ops::LanSkinState>,
    request:tl_core::LaunchRequest
)->Result<StartedProcess,String>{
    let i=find_instance(request.instance_id)?;
    if !matches!(&i.state,InstanceState::Ready){
        return Err("Instance not READY; complete verified publication".into())
    }
    let profile:OfflineProfile=db()?.get_profile(request.profile_id).map_err(|e|e.to_string())?
        .ok_or("Persisted profile missing")?;
    validate_game_identity_binding(&i,&profile,&request)?;
    let dir=root(&i)?;
    let prefs=java_settings::read(&i.id.to_string())?;
    if request.min_ram_mb.is_some_and(|v|v!=prefs.xms_mb) || request.max_ram_mb.is_some_and(|v|v!=prefs.xmx_mb) {
        return Err("RAM overrides must be saved per instance with revision/CAS first".into())
    }
    let selected_xms=prefs.xms_mb;
    let selected_xmx=prefs.xmx_mb;
    // Prevent requests from circumventing persisted Java safety constraints.
    java_settings::validate(selected_xms,selected_xmx,&prefs.java_path,&java_settings::system_memory()?)?;
    if request.java_path.as_ref().is_some_and(|path|path!=&prefs.java_path){
       return Err("Java overrides must be saved in Settings before launch".into())
    }
    if request.extra_jvm_args.as_ref().is_some_and(|extra|!extra.is_empty()){
       return Err("Custom JVM args are not permitted by the Desktop bridge".into())
    }
    let (version,natives,provider)=installed_launch_metadata(&i,&dir)?;
    if !valid_installed_version(&i,&version){
        return Err("Installed version does not match instance".into())
    }
    let identity=tl_game::vanilla::VanillaIdentity::from_offline_profile(&profile)
        .map_err(|e|e.to_string())?;
    let paths=tl_game::vanilla::VanillaPaths{root:dir.clone(),game_dir:launch_game_dir(&i,&dir),natives_dir:natives,java:java_settings::java_executable(&prefs)};
    let launch=tl_game::vanilla::build_vanilla_launch(&version,&paths,&identity,selected_xms,selected_xmx)
        .map_err(|e|e.to_string())?;
    let mut children=state.children.lock().map_err(|_|"Process lock poisoned")?;
    if let Some(existing)=children.get_mut(&i.id){
        if existing.try_wait().map_err(|e|e.to_string())?.is_none(){
            return Err("Minecraft is already running for this instance".into())
        }
        children.remove(&i.id);
    }
    let lan_root=lan_state.root_for(profile.id,i.id);
    if let Some(spec)=provider {
        let status=crate::skin_ops::prepare(&profile,&i,&paths.game_dir,spec,lan_root.as_deref())?;
        let _=app.emit("skin-selected",json!({
            "contract_version":1,"operation_id":i.id.to_string(),
            "instance_id":i.id.to_string(),"timestamp":chrono::Utc::now().to_rfc3339(),
            "phase":"skin_prepared","message_key":status,"details":{},"percent":null
        }));
    } else if i.loader.kind==LoaderKind::Forge
        && matches!(i.minecraft_version.as_str(),"1.16.5"|"1.20.1") {
        crate::skin_ops::sync_launch_config(&profile,&i,&paths.game_dir,lan_root.as_deref())?;
    }
    let log_dir=dir.join("logs");
    fs::create_dir_all(&log_dir).map_err(|e|e.to_string())?;
    let launch_id=Uuid::new_v4();
    let stdout=log_dir.join(format!("minecraft-{launch_id}-stdout.log"));
    let stderr=log_dir.join(format!("minecraft-{launch_id}-stderr.log"));
    if let Err(err) = gpu_pref::ensure_high_performance_gpu_preference(&launch.java) {
        eprintln!("[gpu-preference] skipped for {}: {err}", launch.java.display());
    }
    let child=tl_game::launch(&launch,&stdout,&stderr).map_err(|e|e.to_string())?;
    let pid=child.id();
    children.insert(i.id,child);
    let _=app.emit("game-started",json!({
        "contract_version":1,"operation_id":i.id.to_string(),
        "instance_id":i.id.to_string(),"timestamp":chrono::Utc::now().to_rfc3339(),
        "phase":"started","message_key":"Java process created; Minecraft menu not verified",
        "details":{"pid":pid},"percent":null
    }));
    Ok(StartedProcess{pid,started_at:chrono::Utc::now().to_rfc3339(),
        log_path:stdout.to_string_lossy().into_owned(),
        stderr_path:stderr.to_string_lossy().into_owned(),
        latest_log_path:launch_game_dir(&i,&dir).join("logs").join("latest.log").to_string_lossy().into_owned(),
        termination_state:"running"})
}
#[tauri::command]
pub async fn game_stop(app:AppHandle,state:State<'_,Arc<GameState>>,instance_id:String)->Result<(),String>{
    let shared=state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let uuid=id(&instance_id)?;
        let mut children=shared.children.lock().map_err(|_|"Process lock poisoned")?;
        let mut child=children.remove(&uuid).ok_or("No launcher-owned Minecraft process")?;
        if child.try_wait().map_err(|e|e.to_string())?.is_none(){
            child.kill().map_err(|e|e.to_string())?;
            child.wait().map_err(|e|e.to_string())?;
        }
        let _=app.emit("game-exited",json!({
          "contract_version":1,"operation_id":instance_id,
          "instance_id":uuid.to_string(),"timestamp":chrono::Utc::now().to_rfc3339(),
          "phase":"stopped","message_key":"Launcher-owned Java process terminated",
          "details":{},"percent":null
        }));
        Ok(())
    }).await.map_err(|e|format!("Game stop worker failed: {e}"))?
}

/// Commit one NEW Forge instance after an opaque Control-approved processor
/// execution. This is deliberately an internal native handoff, NOT a Tauri
/// command accepting frontend JSON/report flags. The external isolated runner
/// is not yet wired on Windows, so there is no public way to forge READY.
///
/// A durable SQLite VERIFYING intent precedes atomic create-new publication.
/// If interrupted after rename, reconciliation can finish READY only after
/// rehashing all published artifacts and matching the persisted selection.
enum ForgeModEvidence<'a> {
    Provider(&'a tl_pack::curseforge::CurseForgeResolveReport),
    Local(&'a [tl_pack::staged_receipt::VerifiedModReceipt]),
}
pub(crate) fn finalize_approved_forge_instance(
    display_name:String,
    profile_id:Uuid,
    source_archive:&Path,
    pack_stage:&Path,
    resolved:&tl_pack::curseforge::CurseForgeResolveReport,
    approved:tl_pack::forge_publish::ApprovedForgePublishInputs<'_>,
    cancelled:&AtomicBool,
)->Result<GameInstance,String>{
    finalize_forge_with_mod_evidence(
        display_name, profile_id, source_archive, pack_stage,
        ForgeModEvidence::Provider(resolved), approved, cancelled
    )
}
pub(crate) fn finalize_approved_forge_local_instance(
    display_name:String,
    profile_id:Uuid,
    source_archive:&Path,
    pack_stage:&Path,
    local_mods:&[tl_pack::staged_receipt::VerifiedModReceipt],
    approved:tl_pack::forge_publish::ApprovedForgePublishInputs<'_>,
    cancelled:&AtomicBool,
)->Result<GameInstance,String>{
    finalize_forge_with_mod_evidence(
        display_name, profile_id, source_archive, pack_stage,
        ForgeModEvidence::Local(local_mods), approved, cancelled
    )
}
fn finalize_forge_with_mod_evidence(
    display_name:String,
    profile_id:Uuid,
    source_archive:&Path,
    pack_stage:&Path,
    mods:ForgeModEvidence<'_>,
    approved:tl_pack::forge_publish::ApprovedForgePublishInputs<'_>,
    cancelled:&AtomicBool,
)->Result<GameInstance,String>{
    let metadata=tl_pack::inspect_archive(source_archive).map_err(|e|e.to_string())?;
    if metadata.loader.kind!="forge" || metadata.loader.version.is_none(){
        return Err("Forge publication requires the original selected pack manifest".into())
    }
    if cancelled.load(Ordering::Relaxed){
        return Err("Forge publication cancelled before staging".into())
    }
    if db()?.get_profile(profile_id).map_err(|e|e.to_string())?.is_none(){
        return Err("Persisted offline profile missing".into())
    }
    let forge_version=metadata.loader.version.clone().ok_or("Missing Forge version")?;
    if metadata.game_version!=approved.selection.minecraft_version
        || forge_version!=approved.selection.forge_version
        || metadata.archive_sha256!=approved.selection.pack_archive_sha256{
        return Err("Original modpack and approved Forge execution differ".into())
    }
    let base=default_data_dir().map_err(|e|e.to_string())?;
    let cache=base.join("cache").join("mojang");
    // From a protected, approved execution receipt: stage Mojang/Forge
    // library bytes under the existing pack stage, with no redownload on
    // valid shared cache. Publication rechecks everything independently.
    tl_pack::forge_publish::assemble_from_approved_execution(
        pack_stage,&cache,&approved,cancelled
    )?;
    if cancelled.load(Ordering::Relaxed){
        return Err("Forge publication cancelled; private stage preserved".into())
    }
    let mut instance=GameInstance::new(
        display_name,metadata.game_version.clone(),
        LoaderSpec{kind:LoaderKind::Forge,version:Some(forge_version)},profile_id
    ).map_err(|e|e.to_string())?;
    instance.state=InstanceState::Verifying;
    let target=root(&instance)?;
    if pack_stage.parent()!=target.parent(){
        return Err("private stage and new instance must be siblings".into())
    }
    // Durable planned instance exists before any atomic directory move.
    // Never mutate an existing UUID's files, profile, or save directory.
    let mut store=db()?;
    store.create_instance(&instance).map_err(|e|e.to_string())?;
    let _written=match mods {
        ForgeModEvidence::Provider(resolved) =>
            tl_pack::forge_publish::publish_forge_from_execution(
                pack_stage,&target,source_archive,&metadata,resolved,approved,
                |sha256| store.insert_forge_receipt_anchor(instance.id,sha256)
                    .map_err(|e|format!("Cannot persist trusted Forge receipt anchor: {e}"))
            ),
        ForgeModEvidence::Local(local_mods) =>
            tl_pack::forge_publish::publish_forge_from_local_execution(
                pack_stage,&target,source_archive,&metadata,local_mods,approved,
                |sha256| store.insert_forge_receipt_anchor(instance.id,sha256)
                    .map_err(|e|format!("Cannot persist trusted local Forge receipt anchor: {e}"))
            ),
    }?;
    if cancelled.load(Ordering::Relaxed){
        return Err("cancelled after atomic publication; VERIFYING intent retained".into())
    }
    let trusted=store.get_forge_receipt_anchor(instance.id).map_err(|e|e.to_string())?
        .ok_or("Trusted Forge receipt digest missing after publication")?;
    let record=tl_pack::forge_publish::reverify_published_forge(&target,&trusted)?;
    if record.minecraft_version!=instance.minecraft_version
        || instance.loader.version.as_deref()!=Some(record.forge_version.as_str())
        || !valid_installed_version(&instance,&record.version){
        return Err("post-publish Forge record does not match SQLite intent".into())
    }
    let mut versioned=store.get_instance_versioned(instance.id).map_err(|e|e.to_string())?
        .ok_or("published Forge instance disappeared from SQLite")?;
    if versioned.value.state!=InstanceState::Verifying{
        return Err("Forge publish state changed concurrently".into())
    }
    versioned.value.state=InstanceState::Ready;
    store.update_instance_if_revision(&versioned.value,versioned.revision)
        .map_err(|e|format!("Forge READY CAS failed; recover on next list: {e}"))?;
    instance.state=InstanceState::Ready;
    Ok(instance)
}

/// Reconciles only a previously persisted VERIFYING Forge intent with an
/// existing final directory and a fully rehashed install marker. No pending
/// record is promoted merely because a stage, frontend flag or JSON exists.
pub(crate) fn reconcile_published_forge(instance:&GameInstance)->Result<bool,String>{
    if instance.loader.kind!=LoaderKind::Forge || instance.state!=InstanceState::Verifying{
        return Ok(false)
    }
    let target=root(instance)?;
    if !target.is_dir(){
        return Ok(false)
    }
    let trusted=db()?.get_forge_receipt_anchor(instance.id).map_err(|e|e.to_string())?
        .ok_or("Crash recovery denied: trusted Forge receipt anchor missing")?;
    let verified=tl_pack::forge_publish::reverify_published_forge(&target,&trusted)?;
    if verified.minecraft_version!=instance.minecraft_version
        || instance.loader.version.as_deref()!=Some(verified.forge_version.as_str())
        || !valid_installed_version(instance,&verified.version){
        return Err("incomplete or incompatible Forge commit intent".into())
    }
    let mut store=db()?;
    let mut existing=store.get_instance_versioned(instance.id).map_err(|e|e.to_string())?
        .ok_or("Forge intent no longer present")?;
    if existing.value.state!=InstanceState::Verifying {
        return Ok(false)
    }
    existing.value.state=InstanceState::Ready;
    store.update_instance_if_revision(&existing.value,existing.revision)
        .map_err(|e|format!("Forge crash recovery CAS conflict: {e}"))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn generated_command_contains_configured_real_jvm_heap_flags() {
        // Exercise exact tl-game executable command builder, not a mocked UI string.
        let config=tl_game::LaunchConfig{
            java:PathBuf::from("java.exe"),
            classpath:vec![PathBuf::from("client.jar")],
            natives_dir:PathBuf::from("natives"),
            game_dir:PathBuf::from("game"),
            main_class:"net.minecraft.client.main.Main".to_owned(),
            jvm_args:vec![],
            game_args:vec![],
            min_ram_mb:768,
            max_ram_mb:3072,
        };
        let command=tl_game::build_command(&config).expect("valid launch");
        let args:Vec<String>=command.get_args().map(|a|a.to_string_lossy().into_owned()).collect();
        assert!(args.contains(&"-Xms768M".to_owned()));
        assert!(args.contains(&"-Xmx3072M".to_owned()));
    }
    #[test]
    fn saved_world_path_stays_constant_across_native_reinstalls(){
        let root=PathBuf::from(r"C:\Users\Tester\AppData\Local\tlauchcraft\instances\123");
        let first=game_dir_for(&root).join("saves").join("OldWorld").join("level.dat");
        let second=game_dir_for(&root).join("saves").join("OldWorld").join("level.dat");
        assert_eq!(first,second);
        assert!(!first.to_string_lossy().contains("natives-"));
    }
    #[test]
    fn forge_launch_requires_exact_persisted_loader_and_merged_metadata(){
        let profile=OfflineProfile::new("PeerOne").unwrap();
        let forge=GameInstance::new("Pack","1.16.5",LoaderSpec{
            kind:LoaderKind::Forge,version:Some("36.2.34".into())
        },profile.id).unwrap();
        let correct=json!({
            "id":"1.16.5-forge-36.2.34",
            "inheritsFrom":"1.16.5",
            "mainClass":"cpw.mods.modlauncher.Launcher",
            "javaVersion":{"majorVersion":8}
        });
        assert!(valid_installed_version(&forge,&correct));
        let mut wrong=correct.clone();
        wrong["id"]=json!("1.16.5-forge-36.2.29");
        assert!(!valid_installed_version(&forge,&wrong));
        wrong=correct.clone();
        // This is a *structural* compatibility selector. Actual Forge main
        // class and Java-major authenticity come from the trusted installed
        // receipt, independently rehashed before Desktop Play.
        wrong["mainClass"]=json!("");
        assert!(!valid_installed_version(&forge,&wrong));
        wrong=correct;
        wrong["javaVersion"]["majorVersion"]=json!(0);
        assert!(!valid_installed_version(&forge,&wrong));
        assert_eq!(launch_game_dir(&forge,Path::new("C:/Pack")),PathBuf::from("C:/Pack"));
        // No Minecraft-family hardcode in the common Desktop selector.
        // A future audited Forge adapter can supply its own launch metadata.
        let future=GameInstance::new("Future","1.20.1",LoaderSpec{
            kind:LoaderKind::Forge,version:Some("47.3.0".into())
        },Uuid::new_v4()).unwrap();
        let future_meta=json!({
            "id":"1.20.1-forge-47.3.0",
            "inheritsFrom":"1.20.1",
            "mainClass":"cpw.mods.bootstraplauncher.BootstrapLauncher",
            "javaVersion":{"majorVersion":17}
        });
        assert!(valid_installed_version(&future,&future_meta));

    }
    #[test]
    fn native_verifier_rejects_empty_folder(){
        let path=std::env::temp_dir().join(format!("tl-native-check-{}",Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        assert!(count_native_dlls(&path).is_err());
        fs::write(path.join("lwjgl.dll"),b"test dll").unwrap();
        assert_eq!(count_native_dlls(&path).unwrap(),1);
        fs::remove_dir_all(&path).unwrap();
    }
    #[test]
    fn removed_instance_is_archived_without_touching_other_worlds() {
        let base=std::env::temp_dir().join(format!("tl-remove-instance-{}",Uuid::new_v4()));
        fs::create_dir_all(base.join("instances")).unwrap();
        let profile=Uuid::new_v4();
        let first=GameInstance::new(
            "Rustic Waters II","1.16.5",
            LoaderSpec{kind:LoaderKind::Forge,version:Some("36.2.29".into())},profile
        ).unwrap();
        let second=GameInstance::new(
            "Rustic Waters II","1.16.5",
            LoaderSpec{kind:LoaderKind::Forge,version:Some("36.2.29".into())},profile
        ).unwrap();
        let world=base.join(&first.root_path).join("saves").join("test-world");
        let other=base.join(&second.root_path).join("saves").join("untouched");
        fs::create_dir_all(&world).unwrap();
        fs::create_dir_all(&other).unwrap();
        fs::write(world.join("level.dat"),b"world bytes").unwrap();
        fs::write(other.join("level.dat"),b"other bytes").unwrap();

        let archived=archive_instance_directory_under(&base,&first).unwrap().unwrap();
        assert_eq!(archived,base.join("deleted-instances").join(first.id.to_string()));
        assert_eq!(fs::read(archived.join("saves/test-world/level.dat")).unwrap(),b"world bytes");
        assert!(!base.join(&first.root_path).exists());
        assert_eq!(fs::read(other.join("level.dat")).unwrap(),b"other bytes");
        assert!(archive_instance_directory_under(&base,&first).unwrap().is_none());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn rejects_jvm_memory_inversion_before_process_spawn() {
        let config=tl_game::LaunchConfig{
            java:PathBuf::from("java.exe"),
            classpath:vec![PathBuf::from("client.jar")],
            natives_dir:PathBuf::from("natives"),
            game_dir:PathBuf::from("game"),
            main_class:"Example".into(),
            jvm_args:vec![],game_args:vec![],
            min_ram_mb:4096,max_ram_mb:512
        };
        assert!(tl_game::build_command(&config).is_err());
    }

    #[test]
    fn archive_rename_error_explains_directory_lock() {
        let denied = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "Access is denied.");
        let msg = format_archive_rename_error(&denied);
        assert!(msg.contains("Crash Assistant"));
        assert!(msg.contains("File Explorer"));
        let other = std::io::Error::new(std::io::ErrorKind::NotFound, "missing");
        assert_eq!(
            format_archive_rename_error(&other),
            "Unable to archive instance: missing"
        );
    }

    #[test]
    fn gpu_pref_path_normalization_and_path_resolution() {
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\C:\Program Files\Java\bin\java.exe"))
                .as_deref(),
            Some(r"C:\Program Files\Java\bin\java.exe")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"C:\Program Files\Java\bin\java.exe"))
                .as_deref(),
            Some(r"C:\Program Files\Java\bin\java.exe")
        );
        assert!(strip_windows_verbatim_prefix(Path::new(r"\\?\UNC\server\share\java.exe")).is_none());

        let base = std::env::temp_dir().join(format!("tl-gpu-pref-path-{}", Uuid::new_v4()));
        let bin = base.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let fake_java = bin.join("java.exe");
        fs::write(&fake_java, b"fake").unwrap();

        let path_env = std::env::join_paths([&bin]).unwrap();
        let resolved_bare = resolve_executable_in_paths(Path::new("java"), Some(&path_env)).unwrap();
        assert_eq!(
            resolved_bare.file_name().and_then(|n| n.to_str()),
            Some("java.exe")
        );
        let resolved_abs = resolve_executable_in_paths(&fake_java, None).unwrap();
        assert_eq!(
            resolved_abs.file_name().and_then(|n| n.to_str()),
            Some("java.exe")
        );
        let _ = fs::remove_dir_all(&base);
    }
}
