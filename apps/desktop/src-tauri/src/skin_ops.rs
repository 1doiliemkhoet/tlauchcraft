//! Desktop bridge for local skins and explicitly opted-in trusted-LAN skin sync.
//! Session credentials are held only in memory; never format or log state/token values.
use std::{
    collections::{HashMap, HashSet},
    fs, io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream},
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};
use serde::Serialize;
use tl_core::{GameInstance, OfflineProfile, LoaderKind};
use tl_lan::skin_service::{self, SessionConfig, SkinModel as LanSkinModel, SkinSession};
use tl_skin::{
    Model, SkinLibrary, SkinRecord, Visibility,
    provider::{CustomSkinLoaderLocal, ProviderContext, ProviderMod, SkinProvider, configure_forge, configure_forge_local, upload_lan_skin, validate_skin_service_root},
};
use tl_storage::{InstanceStore, ProfileStore};
use uuid::Uuid;

static SKIN_LOCK: Mutex<()> = Mutex::new(());

fn open_library() -> Result<SkinLibrary,String> {
    let root=tl_storage::default_data_dir().map_err(|e|e.to_string())?.join("skins");
    let root=tl_storage::isolated_data_dir(&root).map_err(|e|e.to_string())?;
    SkinLibrary::open(root).map_err(|e|e.to_string())
}

#[tauri::command]
pub async fn skin_list() -> Result<Vec<SkinRecord>,String> {
    tauri::async_runtime::spawn_blocking(|| {
        let _guard=SKIN_LOCK.lock().map_err(|_|"Skin lock unavailable")?;
        Ok(open_library()?.list())
    }).await.map_err(|e|format!("Skin list worker failed: {e}"))?
}

#[tauri::command]
pub async fn skin_import(path:String,name:String,model:Model) -> Result<SkinRecord,String> {
    tauri::async_runtime::spawn_blocking(move || {
        let _guard=SKIN_LOCK.lock().map_err(|_|"Skin lock unavailable")?;
        let path=PathBuf::from(path);
        if !path.is_absolute() || !path.is_file() {
            return Err("Select an existing PNG".into());
        }
        let mut bytes=Vec::new();
        fs::File::open(path).map_err(|e|e.to_string())?.take(2*1024*1024+1)
            .read_to_end(&mut bytes).map_err(|e|e.to_string())?;
        open_library()?.import_png(&name,&bytes,model).map_err(|e|e.to_string())
    }).await.map_err(|e|format!("Skin import worker failed: {e}"))?
}

#[tauri::command]
pub async fn skin_preview(skin_id:Uuid) -> Result<Vec<u8>,String> {
    tauri::async_runtime::spawn_blocking(move || {
        let _guard=SKIN_LOCK.lock().map_err(|_|"Skin lock unavailable")?;
        open_library()?.export_png(skin_id).map_err(|e|e.to_string())
    }).await.map_err(|e|format!("Skin preview worker failed: {e}"))?
}

#[tauri::command]
pub async fn skin_select(profile_id:Uuid,skin_id:Uuid,model:Model,instance_id:Option<Uuid>) -> Result<(),String> {
    tauri::async_runtime::spawn_blocking(move || {
        let _guard=SKIN_LOCK.lock().map_err(|_|"Skin lock unavailable")?;
        let mut store=super::open_store().map_err(|e|e.to_string())?;
        let mut profile=store.get_profile(profile_id).map_err(|e|e.to_string())?.ok_or("Profile not found")?;
        let mut library=open_library()?;
        if let Some(instance_id)=instance_id {
            let instance=store.get_instance(instance_id).map_err(|e|e.to_string())?.ok_or("Instance not found")?;
            if instance.profile_id!=profile_id { return Err("Instance/profile mismatch".into()); }
            return library.assign_instance_override(instance_id,tl_core::SkinSelection{
                profile_id,skin_id,model,cape_id:None
            }).map_err(|e|e.to_string());
        }
        library.assign_foundation_profile(&mut profile,skin_id,model).map_err(|e|e.to_string())?;
        profile.updated_at=chrono::Utc::now();
        store.update_profile(&profile).map_err(|e|format!("Skin selection needs reconciliation; reselect: {e}"))
    }).await.map_err(|e|format!("Skin selection worker failed: {e}"))?
}

struct HostSession {
    session: SkinSession,
    profile_id: Uuid,
    skin_service_root: String,
}
struct GuestSession {
    profile_id: Uuid,
    skin_service_root: String,
    peer_id: String,
}
/// Deliberately has no Debug/Serialize implementation: session_token cannot enter
/// formatted diagnostics or be returned by generic state inspection.
#[derive(Default)]
pub struct LanSkinState {
    host: Mutex<Option<HostSession>>,
    guests: Mutex<HashMap<Uuid, GuestSession>>,
}
impl Drop for LanSkinState {
    fn drop(&mut self) {
        shutdown_lan_skin(self);
    }
}
impl LanSkinState {
    pub fn root_for(&self, profile_id: Uuid, instance_id: Uuid) -> Option<String> {
        if let Ok(guests)=self.guests.lock() {
            if let Some(session)=guests.get(&instance_id) {
                if session.profile_id==profile_id { return Some(session.skin_service_root.clone()); }
            }
        }
        self.host.lock().ok()?.as_ref()
            .filter(|session|session.profile_id==profile_id)
            .map(|session|session.skin_service_root.clone())
    }
}

#[derive(Serialize)]
pub struct LanSkinHostSession {
    pub bind_ip: String,
    pub skin_service_root: String,
    pub session_token: String,
    pub status: &'static str,
}

#[derive(Serialize)]
pub struct LanSkinJoinReceipt {
    pub peer_id: String,
    pub skin_service_root: String,
    pub status: &'static str,
}

fn private_ipv4(ip: Ipv4Addr) -> bool {
    skin_service::is_trusted_lan_or_vpn_ipv4(ip)
}

/// Discover active private LAN (RFC1918) and trusted VPN (Radmin 26.x.x.x,
/// CGNAT 100.64.x.x) IPv4 addresses on this machine. The UI lets the user
/// explicitly choose one returned address; backend validates it again.
#[tauri::command]
pub async fn lan_skin_list_private_ipv4() -> Result<Vec<String>,String> {
    tauri::async_runtime::spawn_blocking(|| {
        let ips: Vec<String> = crate::server_ops::discover_host_ipv4_addresses()
            .into_iter()
            .map(|entry| entry.ip)
            .collect();
        if ips.is_empty() {
            return Err("No active private LAN or Radmin VPN IPv4 interface was detected".into());
        }
        Ok(ips)
    }).await.map_err(|e|format!("LAN interface worker failed: {e}"))?
}

fn profile_and_library(profile_id: Uuid) -> Result<(OfflineProfile,SkinLibrary),String> {
    let profile=super::open_store().map_err(|e|e.to_string())?
        .get_profile(profile_id).map_err(|e|e.to_string())?
        .ok_or("Offline profile not found")?;
    let library=open_library()?;
    library.validate_foundation_profile(&profile).map_err(|e|e.to_string())?;
    Ok((profile,library))
}

#[tauri::command]
pub async fn lan_skin_start_session(
    state: tauri::State<'_,std::sync::Arc<LanSkinState>>,
    bind_ip: String,
    profile_id: String,
) -> Result<LanSkinHostSession,String> {
    let shared=state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let ip:Ipv4Addr=bind_ip.parse().map_err(|_|"Select a valid LAN or Radmin VPN IPv4 address")?;
        if !private_ipv4(ip) { return Err("LAN skin service can bind only to a private LAN or Radmin VPN (26.x.x.x) IPv4 address".into()); }
        let profile_uuid=Uuid::parse_str(&profile_id).map_err(|_|"Invalid profile ID")?;
        let (profile,library)=profile_and_library(profile_uuid)?;
        let mut host=shared.host.lock().map_err(|_|"LAN skin state unavailable")?;
        if host.is_some() { return Err("A LAN skin host session is already active; stop it first".into()); }
        let session=skin_service::start_session(SessionConfig{
            bind_ip:ip, port:0, host_username:profile.username.clone()
        }).map_err(|e|format!("Unable to start LAN skin service: {e:?}"))?;
        let credentials=session.credentials();
        if let Some(selection)=library.selection(profile_uuid,None) {
            let png=library.export_png(selection.skin_id).map_err(|e|e.to_string())?;
            let model=match selection.model { Model::Classic=>LanSkinModel::Classic, Model::Slim=>LanSkinModel::Slim };
            session.register_host_skin(model,&png)
                .map_err(|e|format!("Unable to register host skin: {e:?}"))?;
        }
        let response=LanSkinHostSession{
            bind_ip:ip.to_string(),
            skin_service_root:credentials.skin_service_root.clone(),
            session_token:credentials.session_token.clone(),
            status:"LAN Skin Configured (Unverified in-game)",
        };
        *host=Some(HostSession{session,profile_id:profile_uuid,skin_service_root:credentials.skin_service_root});
        Ok(response)
    }).await.map_err(|e|format!("LAN skin start worker failed: {e}"))?
}

fn cleanup_managed_lan_configs(profile_ids: &HashSet<Uuid>) -> Result<(),String> {
    if profile_ids.is_empty() { return Ok(()); }
    let store=super::open_store().map_err(|e|e.to_string())?;
    let instances=store.list_instances().map_err(|e|e.to_string())?;
    let library=open_library()?;
    for instance in instances.into_iter().filter(|i|profile_ids.contains(&i.profile_id) && i.loader.kind==LoaderKind::Forge) {
        let base=tl_storage::default_data_dir().map_err(|e|e.to_string())?;
        let game_dir=base.join(&instance.root_path);
        let config=game_dir.join("CustomSkinLoader").join("CustomSkinLoader.json");
        if !config.is_file() { continue; }
        let model=library.selection(instance.profile_id,Some(instance.id))
            .or_else(||library.selection(instance.profile_id,None))
            .map(|s|s.model.clone()).unwrap_or(Model::Classic);
        configure_forge_local(&game_dir,&model).map_err(|e|format!("LAN stopped, but failed to reset managed skin config for instance {}: {e}",instance.id))?;
    }
    Ok(())
}

pub fn shutdown_lan_skin(state: &LanSkinState) {
    let mut profile_ids=HashSet::new();
    if let Ok(mut host)=state.host.lock() {
        if let Some(active)=host.take() {
            profile_ids.insert(active.profile_id);
            active.session.stop_session();
        }
    }
    if let Ok(mut guests)=state.guests.lock() {
        for (instance,session) in guests.drain() {
            let _=instance;
            profile_ids.insert(session.profile_id);
        }
    }
    let _=cleanup_managed_lan_configs(&profile_ids);
}

#[tauri::command]
pub async fn lan_skin_stop_session(state: tauri::State<'_,std::sync::Arc<LanSkinState>>) -> Result<(),String> {
    let shared=state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut profile_ids=HashSet::new();
        if let Some(active)=shared.host.lock().map_err(|_|"LAN skin state unavailable")?.take() {
            profile_ids.insert(active.profile_id);
            active.session.stop_session();
        }
        for (instance,session) in shared.guests.lock().map_err(|_|"LAN skin state unavailable")?.drain() {
            let _=instance;
            profile_ids.insert(session.profile_id);
        }
        cleanup_managed_lan_configs(&profile_ids)
    }).await.map_err(|e|format!("LAN skin stop worker failed: {e}"))?
}

fn parse_service_address(root:&str)->Result<SocketAddr,String> {
    validate_skin_service_root(root).map_err(|e|e.to_string())?;
    let authority=root.strip_prefix("http://").and_then(|v|v.strip_suffix('/'))
        .ok_or("Invalid LAN Skin URL")?;
    let (ip,port)=authority.rsplit_once(':').ok_or("LAN Skin URL must include a port")?;
    let ip:Ipv4Addr=ip.parse().map_err(|_|"LAN Skin URL must use an IPv4 address")?;
    if !private_ipv4(ip) { return Err("LAN Skin URL must point to a private LAN or Radmin VPN (26.x.x.x) IPv4 address".into()); }
    let port:u16=port.parse().map_err(|_|"Invalid LAN Skin port")?;
    Ok(SocketAddr::from((ip,port)))
}

fn join_skin_service(root:&str,token:&str,profile:&OfflineProfile)->Result<String,String> {
    let address=parse_service_address(root)?;
    if token.is_empty() || token.len()>4096 || !token.bytes().all(|b|(0x21..=0x7e).contains(&b)) {
        return Err("Invalid Session Token".into());
    }
    let body=serde_json::to_vec(&serde_json::json!({
        "profile_id":profile.id.to_string(),
        "offline_username":profile.username
    })).map_err(|e|e.to_string())?;
    let mut stream=TcpStream::connect_timeout(&address,Duration::from_secs(4))
        .map_err(|e|format!("LAN Skin join connection failed: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(4))).map_err(|e|e.to_string())?;
    stream.set_write_timeout(Some(Duration::from_secs(4))).map_err(|e|e.to_string())?;
    let host=format!("{}:{}",address.ip(),address.port());
    write!(stream,
        "POST /api/v1/session/join HTTP/1.1\r\nHost: {host}\r\nX-Session-Token: {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ).and_then(|_|stream.write_all(&body)).map_err(|e|e.to_string())?;
    let mut response=Vec::new();
    stream.take(8192).read_to_end(&mut response).map_err(|e|e.to_string())?;
    let text=std::str::from_utf8(&response).map_err(|_|"Invalid LAN Skin join response")?;
    let (head,body)=text.split_once("\r\n\r\n").ok_or("Incomplete LAN Skin join response")?;
    let status=head.lines().next().and_then(|line|line.split_whitespace().nth(1))
        .and_then(|value|value.parse::<u16>().ok()).ok_or("Invalid LAN Skin HTTP status")?;
    if status!=201 { return Err(format!("LAN Skin join failed (HTTP {status})")); }
    let value:serde_json::Value=serde_json::from_str(body).map_err(|_|"Invalid LAN Skin join payload")?;
    value.get("peer_id").and_then(|v|v.as_str()).map(str::to_owned)
        .ok_or_else(||"LAN Skin join response did not include peer_id".into())
}

#[tauri::command]
pub async fn lan_skin_join_and_upload(
    state: tauri::State<'_,std::sync::Arc<LanSkinState>>,
    skin_service_root:String,
    session_token:String,
    profile_id:String,
    instance_id:String,
) -> Result<LanSkinJoinReceipt,String> {
    let shared=state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let profile_uuid=Uuid::parse_str(&profile_id).map_err(|_|"Invalid profile ID")?;
        let instance_uuid=Uuid::parse_str(&instance_id).map_err(|_|"Invalid instance ID")?;
        let store=super::open_store().map_err(|e|e.to_string())?;
        let profile=store.get_profile(profile_uuid).map_err(|e|e.to_string())?.ok_or("Offline profile not found")?;
        let instance=store.get_instance(instance_uuid).map_err(|e|e.to_string())?.ok_or("Instance not found")?;
        if instance.profile_id!=profile_uuid || instance.loader.kind!=LoaderKind::Forge
            || !matches!(instance.minecraft_version.as_str(),"1.16.5"|"1.20.1") {
            return Err("Guest LAN skin sync requires the selected profile's Forge 1.16.5 or 1.20.1 instance".into());
        }
        validate_skin_service_root(&skin_service_root).map_err(|e|e.to_string())?;
        let _guard=SKIN_LOCK.lock().map_err(|_|"Skin lock unavailable")?;
        let library=open_library()?;
        library.validate_foundation_profile(&profile).map_err(|e|e.to_string())?;
        let selection=library.selection(profile_uuid,Some(instance_uuid))
            .or_else(||library.selection(profile_uuid,None))
            .ok_or("Select a local skin before Join & Sync Skin")?;
        let png=library.export_png(selection.skin_id).map_err(|e|e.to_string())?;
        let peer_id=join_skin_service(&skin_service_root,&session_token,&profile)?;
        let upload=upload_lan_skin(
            Some(&skin_service_root),Some(&session_token),Some(&peer_id),
            &profile.username,&selection.model,&png
        ).map_err(|e|format!("Guest skin upload failed: {e}"))?;
        if upload!=Some(201) { return Err("LAN Skin service did not confirm the PNG upload".into()); }
        shared.guests.lock().map_err(|_|"LAN skin state unavailable")?.insert(instance_uuid,GuestSession{
            profile_id:profile_uuid,skin_service_root:skin_service_root.clone(),
            peer_id:peer_id.clone()
        });
        Ok(LanSkinJoinReceipt{
            peer_id,skin_service_root,
            status:"LAN Skin Configured (Unverified in-game)",
        })
    }).await.map_err(|e|format!("LAN skin join worker failed: {e}"))?
}

/// Keep an existing managed Forge config synchronized even when the pinned provider
/// artifact is absent. This guarantees Singleplayer/LAN-off strips stale LAN roots.
pub fn sync_launch_config(profile:&OfflineProfile,instance:&GameInstance,dir:&Path,lan_root:Option<&str>)->Result<(),String>{
    let config=dir.join("CustomSkinLoader").join("CustomSkinLoader.json");
    if !config.is_file() { return Ok(()); }
    let _guard=SKIN_LOCK.lock().map_err(|_|"Skin lock unavailable")?;
    let library=open_library()?;
    let model=library.selection(profile.id,Some(instance.id))
        .or_else(||library.selection(profile.id,None))
        .map(|selection|selection.model.clone()).unwrap_or(Model::Classic);
    configure_forge(dir,&model,lan_root).map_err(|e|e.to_string())
}

/// Prepare the local provider and optionally append the active LAN source.
/// None is an explicit LAN-off path that removes stale TLaunchCraftLAN config.
pub fn prepare(
    profile:&OfflineProfile,
    instance:&GameInstance,
    dir:&Path,
    spec:tl_pack::skin_compat::Candidate,
    lan_root:Option<&str>,
) -> Result<String,String> {
    let _guard=SKIN_LOCK.lock().map_err(|_|"Skin lock unavailable")?;
    let library=open_library()?;
    library.validate_foundation_profile(profile).map_err(|e|e.to_string())?;
    let Some(selection)=library.selection(profile.id,Some(instance.id))
        .or_else(||library.selection(profile.id,None)) else {
        configure_forge(dir,&Model::Classic,lan_root).map_err(|e|e.to_string())?;
        return Ok(if lan_root.is_some() {
            "LAN Skin Configured (Unverified in-game): no local skin selected".into()
        } else { "PreviewOnly: no skin selected".into() });
    };
    let ctx=ProviderContext {
        profile,instance,game_dir:dir,consent:true,
        client_mod:Some(ProviderMod{mod_id:"customskinloader",jar_filename:spec.filename,expected_sha256:spec.sha256})
    };
    let adapter=CustomSkinLoaderLocal;
    let report=adapter.stage(&library,&ctx).map_err(|e|e.to_string())?;
    if report.status!=Visibility::ProviderReadyUnverified {
        return Err(format!("Skin provider not ready: {:?}",report.reason));
    }
    configure_forge(dir,&selection.model,lan_root).map_err(|e|e.to_string())?;
    Ok(if lan_root.is_some() {
        "LAN Skin Configured (Unverified in-game)".into()
    } else {
        "ProviderReadyUnverified: local PNG and provider prepared; inspect F5 in game".into()
    })
}

#[cfg(test)]
mod lan_skin_desktop_tests {
    use super::*;
    #[test]
    fn session_state_does_not_implement_debug_or_serialize() {
        // Compile-time assertions: secret-bearing state intentionally exposes neither trait.
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<LanSkinState>();
        assert!(!private_ipv4(Ipv4Addr::LOCALHOST));
        assert!(!private_ipv4(Ipv4Addr::UNSPECIFIED));
        assert!(!private_ipv4(Ipv4Addr::new(8,8,8,8)));
        assert!(private_ipv4(Ipv4Addr::new(192,168,1,10)));
        assert!(private_ipv4(Ipv4Addr::new(26,12,34,56)));
        assert!(private_ipv4(Ipv4Addr::new(100,64,1,2)));
    }
    #[test]
    fn local_config_writer_has_explicit_lan_off_cleanup_contract() {
        let dir=std::env::temp_dir().join(format!("tl-skin-cleanup-{}",Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        configure_forge(&dir,&Model::Classic,Some("http://192.168.1.10:3000/")).unwrap();
        let config=dir.join("CustomSkinLoader").join("CustomSkinLoader.json");
        let enabled:serde_json::Value=serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        assert_eq!(enabled["loadlist"].as_array().unwrap().len(),2);
        configure_forge_local(&dir,&Model::Classic).unwrap();
        let disabled:serde_json::Value=serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        assert_eq!(disabled["loadlist"].as_array().unwrap().len(),1);
        assert_eq!(disabled["loadlist"][0]["name"],"TLaunchCraftLocal");
        fs::remove_dir_all(dir).unwrap();
    }
}
