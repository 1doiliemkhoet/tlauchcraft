//! Explicit client-side skin provider boundary. Preparing PNG bytes is never proof of rendering.
//! No game JAR modification, mod installation, network requests, world writes or LAN transport.
use crate::{decode_skin, digest, Model, SkinError, SkinLibrary, Visibility};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream},
    path::{Path, PathBuf},
    time::Duration,
};
use tl_core::{derive_vanilla_offline_identity, GameInstance, LoaderKind, OfflineProfile};
use uuid::Uuid;

const MOD_ID: &str = "customskinloader";
const MAX_MOD_BYTES: u64 = 64 * 1024 * 1024;

/// A mod artifact independently obtained and approved by the user.
/// A matching JAR hash proves local artifact integrity, NOT that Minecraft loaded the mod.
#[derive(Debug, Clone)]
pub struct ProviderMod<'a> {
    pub mod_id: &'a str,
    pub jar_filename: &'a str,
    pub expected_sha256: &'a str,
}
#[derive(Debug)]
pub struct ProviderContext<'a> {
    pub profile: &'a OfflineProfile,
    pub instance: &'a GameInstance,
    /// Actual isolated game working directory, NOT shared .minecraft or the world directory.
    pub game_dir: &'a Path,
    pub consent: bool,
    pub client_mod: Option<ProviderMod<'a>>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderReason {
    ConsentRequired,
    UnsupportedVanilla,
    UnsupportedVersionOrLoader,
    SlimModelNotConfirmed,
    ProfileOrInstanceMismatch,
    SelectionMissing,
    ModMissingOrUntrusted,
    UnsafeGameDirectory,
    AssetConflict,
    ReadyUnverified,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderReport {
    pub status: Visibility,
    pub reason: ProviderReason,
    pub provider_id: String,
    pub profile_id: Uuid,
    pub instance_id: Uuid,
    pub skin_id: Option<Uuid>,
    pub model: Option<Model>,
    pub target: Option<PathBuf>,
    pub image_sha256: Option<String>,
}
impl ProviderReport {
    fn preview(ctx: &ProviderContext<'_>, reason: ProviderReason) -> Self {
        Self {
            status: Visibility::PreviewOnly,
            reason,
            provider_id: MOD_ID.to_owned(),
            profile_id: ctx.profile.id,
            instance_id: ctx.instance.id,
            skin_id: None,
            model: None,
            target: None,
            image_sha256: None,
        }
    }
}

/// A plan/check is read-only; stage writes a selected PNG ONLY after explicit consent.
/// Neither operation may elevate status to LocalVerified or PeerVerified.
pub trait SkinProvider {
    fn check(&self, library: &SkinLibrary, ctx: &ProviderContext<'_>) -> ProviderReport;
    fn stage(
        &self,
        library: &SkinLibrary,
        ctx: &ProviderContext<'_>,
    ) -> crate::Result<ProviderReport>;
}
#[derive(Debug, Default, Clone, Copy)]
pub struct CustomSkinLoaderLocal;

#[derive(Debug, Serialize, Deserialize)]
struct Receipt {
    profile_id: Uuid,
    instance_id: Uuid,
    username: String,
    previous_sha256: String,
}
fn safe_component(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|v| v.is_ascii_alphanumeric() || matches!(v, b'.' | b'_' | b'-'))
        && name != "."
        && name != ".."
        && !name.contains("..")
}
fn no_symlink_ancestors(path: &Path) -> bool {
    path.ancestors()
        .all(|ancestor| match fs::symlink_metadata(ancestor) {
            Ok(meta) => {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    if meta.file_attributes() & 0x400 != 0 {
                        return false;
                    }
                }
                !meta.file_type().is_symlink()
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
        })
}
fn safe_username_file(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    ![
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ]
    .contains(&upper.as_str())
}

fn acceptable_game_dir(ctx: &ProviderContext<'_>) -> bool {
    ctx.game_dir.is_absolute() && ctx.game_dir.is_dir() && no_symlink_ancestors(ctx.game_dir)
}
fn verified_mod(ctx: &ProviderContext<'_>) -> bool {
    let Some(ref spec) = ctx.client_mod else {
        return false;
    };
    if spec.mod_id != MOD_ID
        || !safe_component(spec.jar_filename)
        || !spec.jar_filename.to_ascii_lowercase().ends_with(".jar")
        || spec.expected_sha256.len() != 64
        || !spec
            .expected_sha256
            .bytes()
            .all(|ch| ch.is_ascii_hexdigit())
    {
        return false;
    }
    let path = ctx.game_dir.join("mods").join(spec.jar_filename);
    if !no_symlink_ancestors(&path) || !path.is_file() {
        return false;
    }
    let Ok(meta) = fs::metadata(&path) else {
        return false;
    };
    if !(4..=MAX_MOD_BYTES).contains(&meta.len()) {
        return false;
    }
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    // ZIP/JAR signature is a sanity check only, not full mod identity verification.
    bytes.starts_with(b"PK\x03\x04") && digest(&bytes).eq_ignore_ascii_case(spec.expected_sha256)
}
fn target(ctx: &ProviderContext<'_>) -> PathBuf {
    ctx.game_dir
        .join("CustomSkinLoader")
        .join("LocalSkin")
        .join("skins")
        .join(format!("{}.png", ctx.profile.username))
}
fn receipt_path(ctx: &ProviderContext<'_>) -> PathBuf {
    ctx.game_dir
        .join("CustomSkinLoader")
        .join("LocalSkin")
        .join(".tlauchcraft")
        .join(format!("{}-{}.json", ctx.instance.id, ctx.profile.id))
}
fn checked_receipt(
    ctx: &ProviderContext<'_>,
    destination: &Path,
) -> crate::Result<Option<Receipt>> {
    let path = receipt_path(ctx);
    if !no_symlink_ancestors(&path) || !no_symlink_ancestors(destination) {
        return Err(SkinError::InvalidInput(
            "unsafe symlink in cosmetic path".into(),
        ));
    }
    if !path.exists() {
        if destination.exists() {
            return Err(SkinError::InvalidInput(
                "existing unmanaged local skin; refusing overwrite".into(),
            ));
        }
        return Ok(None);
    }
    if fs::metadata(&path)?.len() > 16 * 1024 {
        return Err(SkinError::InvalidInput("oversized skin receipt".into()));
    }
    let receipt: Receipt = serde_json::from_slice(&fs::read(path)?)?;
    if receipt.profile_id != ctx.profile.id
        || receipt.instance_id != ctx.instance.id
        || receipt.username != ctx.profile.username
        || !destination.is_file()
        || fs::metadata(destination)?.len() > 2 * 1024 * 1024
        || digest(&fs::read(destination)?) != receipt.previous_sha256
    {
        return Err(SkinError::InvalidInput(
            "managed skin changed externally or profile renamed".into(),
        ));
    }
    Ok(Some(receipt))
}
fn write_new(path: &Path, contents: &[u8]) -> crate::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| SkinError::InvalidInput("missing parent".into()))?;
    if !no_symlink_ancestors(parent) || !no_symlink_ancestors(path) {
        return Err(SkinError::InvalidInput("unsafe cosmetic path".into()));
    }
    fs::create_dir_all(parent)?;
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)?;
    if let Err(e) = file.write_all(contents).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(e.into());
    }
    Ok(())
}
impl SkinProvider for CustomSkinLoaderLocal {
    fn check(&self, library: &SkinLibrary, ctx: &ProviderContext<'_>) -> ProviderReport {
        let fail = |reason| ProviderReport::preview(ctx, reason);
        if !ctx.consent {
            return fail(ProviderReason::ConsentRequired);
        }
        if ctx.instance.profile_id != ctx.profile.id
            || ctx.instance.validate().is_err()
            || library.validate_foundation_profile(ctx.profile).is_err()
        {
            return fail(ProviderReason::ProfileOrInstanceMismatch);
        }
        if ctx.instance.loader.kind == LoaderKind::Vanilla {
            return fail(ProviderReason::UnsupportedVanilla);
        }
        let fabric = ctx.instance.loader.kind == LoaderKind::Fabric
            && ctx.instance.minecraft_version == "1.21.1";
        let forge = ctx.instance.loader.kind == LoaderKind::Forge
            && matches!(ctx.instance.minecraft_version.as_str(), "1.16.5" | "1.20.1");
        if !fabric && !forge {
            return fail(ProviderReason::UnsupportedVersionOrLoader);
        }
        if !acceptable_game_dir(ctx) || !safe_username_file(&ctx.profile.username) {
            return fail(ProviderReason::UnsafeGameDirectory);
        }
        let Some(selection) = library.selection(ctx.profile.id, Some(ctx.instance.id)) else {
            return fail(ProviderReason::SelectionMissing);
        };
        // Forge's explicit local-only Legacy config selects default/slim for the
        // active profile; Fabric keeps the original conservative Classic gate.
        if fabric && selection.model == Model::Slim {
            return fail(ProviderReason::SlimModelNotConfirmed);
        }
        let Ok(bytes) = library.export_png(selection.skin_id) else {
            return fail(ProviderReason::SelectionMissing);
        };
        let Ok(image) = decode_skin(&bytes) else {
            return fail(ProviderReason::SelectionMissing);
        };
        if selection.model == Model::Slim && image.height != 64 {
            return fail(ProviderReason::SlimModelNotConfirmed);
        }
        if !verified_mod(ctx) {
            return fail(ProviderReason::ModMissingOrUntrusted);
        }
        let destination = target(ctx);
        if checked_receipt(ctx, &destination).is_err() {
            return fail(ProviderReason::AssetConflict);
        }
        ProviderReport {
            status: Visibility::ProviderReadyUnverified,
            reason: ProviderReason::ReadyUnverified,
            provider_id: MOD_ID.to_owned(),
            profile_id: ctx.profile.id,
            instance_id: ctx.instance.id,
            skin_id: Some(selection.skin_id),
            model: Some(selection.model.clone()),
            target: Some(destination),
            image_sha256: Some(digest(&bytes)),
        }
    }

    fn stage(
        &self,
        library: &SkinLibrary,
        ctx: &ProviderContext<'_>,
    ) -> crate::Result<ProviderReport> {
        let report = self.check(library, ctx);
        if report.status != Visibility::ProviderReadyUnverified {
            return Ok(report);
        }
        let dst = report
            .target
            .as_ref()
            .ok_or_else(|| SkinError::InvalidInput("missing target".into()))?;
        let selected = library
            .selection(ctx.profile.id, Some(ctx.instance.id))
            .ok_or(SkinError::NotFound)?;
        let bytes = library.export_png(selected.skin_id)?;
        let original = checked_receipt(ctx, dst)?;
        let new_sha = digest(&bytes);
        if original
            .as_ref()
            .is_some_and(|r| r.previous_sha256 == new_sha)
        {
            return Ok(report);
        }
        // Never overwrite a user's pre-existing texture. Updates are limited to files
        // whose last staged hash matches our own receipt, with rollback on write failure.
        let nonce = Uuid::new_v4();
        let tmp = dst.with_extension(format!("{nonce}.tmp"));
        write_new(&tmp, &bytes)?;
        let backup = dst.with_extension(format!("{nonce}.bak"));
        if original.is_some() {
            if let Err(e) = fs::rename(dst, &backup) {
                let _ = fs::remove_file(&tmp);
                return Err(e.into());
            }
        }
        if let Err(e) = fs::rename(&tmp, dst) {
            if original.is_some() {
                let _ = fs::rename(&backup, dst);
            }
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }
        let receipt = Receipt {
            profile_id: ctx.profile.id,
            instance_id: ctx.instance.id,
            username: ctx.profile.username.clone(),
            previous_sha256: new_sha,
        };
        let receipt_file = receipt_path(ctx);
        // Stage receipts without clobbering an unknown existing file.
        let receipt_tmp = receipt_file.with_extension(format!("{nonce}.tmp"));
        let receipt_bytes = serde_json::to_vec_pretty(&receipt)?;
        let save_result = (|| -> crate::Result<()> {
            write_new(&receipt_tmp, &receipt_bytes)?;
            if original.is_some() {
                let receipt_backup = receipt_file.with_extension(format!("{nonce}.bak"));
                fs::rename(&receipt_file, &receipt_backup)?;
                if let Err(e) = fs::rename(&receipt_tmp, &receipt_file) {
                    let _ = fs::rename(&receipt_backup, &receipt_file);
                    return Err(e.into());
                }
                let _ = fs::remove_file(receipt_backup);
            } else {
                fs::rename(&receipt_tmp, &receipt_file)?;
            }
            Ok(())
        })();
        if let Err(e) = save_result {
            let _ = fs::remove_file(&receipt_tmp);
            let _ = fs::remove_file(dst);
            if original.is_some() {
                let _ = fs::rename(&backup, dst);
            }
            return Err(e);
        }
        if original.is_some() {
            let _ = fs::remove_file(backup);
        }
        Ok(report)
    }
}

/// Typed, read-only predicted identity for diagnostic display. No game login claim.
pub fn predicted_game_uuid(profile: &OfflineProfile) -> crate::Result<Uuid> {
    derive_vanilla_offline_identity(profile)
        .map(|identity| identity.offline_server_uuid)
        .map_err(|_| SkinError::InvalidInput("invalid Foundation username".into()))
}

const CONFIG_NAME: &str = "TLaunchCraftLocal";
const CONFIG_LAN_NAME: &str = "TLaunchCraftLAN";
const CONFIG_SKIN: &str = "LocalSkin/skins/{USERNAME}.png";
const MAX_LAN_SKIN_BYTES: usize = 2 * 1024 * 1024;
const LAN_SKIN_HTTP_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_HTTP_RESPONSE_HEAD: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LanSkinEndpoint {
    ip: Ipv4Addr,
    port: u16,
}

/// Accept only an explicit RFC1918 IPv4 HTTP root with a port and trailing slash.
/// Hostnames, public IPs, wildcard/loopback/link-local IPs, credentials, URL templates,
/// subpaths, queries and fragments are deliberately rejected.
fn parse_private_lan_skin_root(root: &str) -> crate::Result<LanSkinEndpoint> {
    let invalid = || SkinError::InvalidInput("invalid private LAN skin service root".into());
    if root.len() > 80
        || root.trim() != root
        || root.contains('{')
        || root.contains('}')
        || root.contains('@')
        || root.contains('\\')
    {
        return Err(invalid());
    }
    let authority = root
        .strip_prefix("http://")
        .and_then(|value| value.strip_suffix('/'))
        .ok_or_else(invalid)?;
    if authority.is_empty()
        || authority.contains('/')
        || authority.contains('?')
        || authority.contains('#')
    {
        return Err(invalid());
    }
    let (ip_text, port_text) = authority.rsplit_once(':').ok_or_else(invalid)?;
    if ip_text.contains(':') || ip_text.is_empty() || port_text.is_empty() {
        return Err(invalid());
    }
    let ip = ip_text.parse::<Ipv4Addr>().map_err(|_| invalid())?;
    if !ip.is_private() || ip.is_unspecified() || ip.is_loopback() || ip.is_link_local() {
        return Err(invalid());
    }
    let port = port_text.parse::<u16>().map_err(|_| invalid())?;
    if port == 0 {
        return Err(invalid());
    }
    Ok(LanSkinEndpoint { ip, port })
}

/// Validate a LAN-only CustomSkinAPI root before it is written or used for networking.
pub fn validate_skin_service_root(root: &str) -> crate::Result<()> {
    parse_private_lan_skin_root(root).map(|_| ())
}

/// A prepared Guest -> Host upload. The bearer token is intentionally private and this
/// type does not implement Debug, so accidental diagnostic formatting cannot expose it.
pub struct PreparedSkinUpload<'a> {
    endpoint: LanSkinEndpoint,
    offline_username: &'a str,
    skin_model: &'static str,
    skin_sha256: String,
    session_token: &'a str,
    peer_id: &'a str,
    png_bytes: &'a [u8],
}

impl PreparedSkinUpload<'_> {
    pub fn endpoint(&self) -> String {
        format!(
            "http://{}:{}/api/v1/skins",
            self.endpoint.ip, self.endpoint.port
        )
    }

    pub fn offline_username(&self) -> &str {
        self.offline_username
    }

    pub fn skin_model(&self) -> &str {
        self.skin_model
    }

    pub fn skin_sha256(&self) -> &str {
        &self.skin_sha256
    }

    pub fn peer_id(&self) -> &str {
        self.peer_id
    }

    pub fn png_bytes(&self) -> &[u8] {
        self.png_bytes
    }
}

/// Validate PNG bytes and prepare the contract headers/payload without making a network call.
/// Classic accepts both 64x64 and legacy 64x32; Slim requires 64x64.
pub fn prepare_skin_upload<'a>(
    skin_service_root: &str,
    session_token: &'a str,
    peer_id: &'a str,
    offline_username: &'a str,
    model: &Model,
    png_bytes: &'a [u8],
) -> crate::Result<PreparedSkinUpload<'a>> {
    let endpoint = parse_private_lan_skin_root(skin_service_root)?;
    let invalid = || SkinError::InvalidInput("invalid LAN skin upload request".into());
    if !valid_http_header_value(session_token, 4096)
        || !valid_http_header_value(peer_id, 128)
        || tl_core::validate_username(offline_username).is_err()
        || png_bytes.is_empty()
        || png_bytes.len() > MAX_LAN_SKIN_BYTES
    {
        return Err(invalid());
    }
    let image = decode_skin(png_bytes)?;
    if matches!(model, Model::Slim) && image.height != 64 {
        return Err(SkinError::InvalidInput(
            "Slim skin upload requires a 64x64 PNG".into(),
        ));
    }
    let skin_model = match model {
        Model::Classic => "classic",
        Model::Slim => "slim",
    };
    Ok(PreparedSkinUpload {
        endpoint,
        offline_username,
        skin_model,
        skin_sha256: digest(png_bytes),
        session_token,
        peer_id,
        png_bytes,
    })
}

fn valid_http_header_value(value: &str, maximum: usize) -> bool {
    !value.is_empty()
        && value.len() <= maximum
        && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

fn write_skin_upload_request(
    writer: &mut impl Write,
    request: &PreparedSkinUpload<'_>,
) -> crate::Result<()> {
    let host = format!("{}:{}", request.endpoint.ip, request.endpoint.port);
    let headers = format!(
        "POST /api/v1/skins HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {}\r\nX-Peer-Id: {}\r\nX-Offline-Username: {}\r\nX-Skin-Model: {}\r\nX-Skin-SHA256: {}\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        request.session_token,
        request.peer_id,
        request.offline_username,
        request.skin_model,
        request.skin_sha256,
        request.png_bytes.len()
    );
    writer.write_all(headers.as_bytes())?;
    writer.write_all(request.png_bytes)?;
    Ok(())
}

fn send_prepared_skin_upload(request: &PreparedSkinUpload<'_>) -> crate::Result<u16> {
    let address = SocketAddr::V4(SocketAddrV4::new(
        request.endpoint.ip,
        request.endpoint.port,
    ));
    let mut stream = TcpStream::connect_timeout(&address, LAN_SKIN_HTTP_TIMEOUT)?;
    stream.set_read_timeout(Some(LAN_SKIN_HTTP_TIMEOUT))?;
    stream.set_write_timeout(Some(LAN_SKIN_HTTP_TIMEOUT))?;

    write_skin_upload_request(&mut stream, request)?;

    // Bound the response headers; no response body is needed by this client adapter.
    let mut response = BufReader::new(stream).take((MAX_HTTP_RESPONSE_HEAD + 1) as u64);
    let mut status_line = String::new();
    let status_bytes = response.read_line(&mut status_line)?;
    if status_bytes == 0 || status_bytes > MAX_HTTP_RESPONSE_HEAD {
        return Err(SkinError::InvalidInput(
            "invalid skin service HTTP response".into(),
        ));
    }
    let mut fields = status_line.split_whitespace();
    let protocol = fields.next().unwrap_or_default();
    let status = fields
        .next()
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| SkinError::InvalidInput("invalid skin service HTTP status".into()))?;
    if protocol != "HTTP/1.0" && protocol != "HTTP/1.1" {
        return Err(SkinError::InvalidInput(
            "unsupported skin service HTTP protocol".into(),
        ));
    }
    let mut consumed = status_bytes;
    loop {
        let mut line = String::new();
        let count = response.read_line(&mut line)?;
        if count == 0 {
            return Err(SkinError::InvalidInput(
                "incomplete skin service HTTP response".into(),
            ));
        }
        consumed += count;
        if consumed > MAX_HTTP_RESPONSE_HEAD {
            return Err(SkinError::InvalidInput(
                "oversized skin service HTTP response".into(),
            ));
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
    }
    if !(200..300).contains(&status) {
        return Err(SkinError::InvalidInput(format!(
            "skin service rejected upload (HTTP {status})"
        )));
    }
    Ok(status)
}

/// Upload only when both a LAN session token and peer ID exist. Missing session metadata
/// is a no-op (Singleplayer, LAN disabled, or peer not joined); partial metadata is rejected.
pub fn upload_lan_skin(
    skin_service_root: Option<&str>,
    session_token: Option<&str>,
    peer_id: Option<&str>,
    offline_username: &str,
    model: &Model,
    png_bytes: &[u8],
) -> crate::Result<Option<u16>> {
    match (session_token, peer_id) {
        (None, None) => Ok(None),
        (Some(token), Some(peer)) => {
            let root = skin_service_root.ok_or_else(|| {
                SkinError::InvalidInput(
                    "LAN skin service root is required for an active peer session".into(),
                )
            })?;
            let request =
                prepare_skin_upload(root, token, peer, offline_username, model, png_bytes)?;
            send_prepared_skin_upload(&request).map(Some)
        }
        _ => Err(SkinError::InvalidInput(
            "LAN skin upload requires both session token and peer ID".into(),
        )),
    }
}

/// Configure the Forge CustomSkinLoader provider sources for a launch.
/// Passing None is the explicit Singleplayer/LAN-off path and removes any stale LAN root.
pub fn configure_forge(
    game_dir: &Path,
    model: &Model,
    skin_service_root: Option<&str>,
) -> crate::Result<()> {
    use serde_json::{json, Value};
    let lan_endpoint = skin_service_root
        .map(parse_private_lan_skin_root)
        .transpose()?;
    let root = game_dir.join("CustomSkinLoader");
    let config = root.join("CustomSkinLoader.json");
    let extras = root.join("ExtraList");
    let marker = root.join(".tlauchcraft-config");
    if !game_dir.is_absolute()
        || !no_symlink_ancestors(&config)
        || !no_symlink_ancestors(&extras)
        || !no_symlink_ancestors(&marker)
        || (extras.exists() && fs::read_dir(&extras)?.next().is_some())
    {
        return Err(SkinError::InvalidInput(
            "unsafe or conflicting skin configuration".into(),
        ));
    }
    let model = match model {
        Model::Classic => "default",
        Model::Slim => "slim",
    };
    let mut value = if config.exists() {
        if !marker.is_file()
            || fs::metadata(&marker)?.len() != 20
            || fs::read(&marker)? != b"tlauchcraft-local/v1"
            || fs::metadata(&config)?.len() > 64 * 1024
        {
            return Err(SkinError::InvalidInput(
                "unmanaged skin configuration".into(),
            ));
        }
        let value: Value = serde_json::from_slice(&fs::read(&config)?)?;
        let sources = value["loadlist"]
            .as_array()
            .ok_or_else(|| SkinError::InvalidInput("invalid managed skin configuration".into()))?;
        let local_owned = !sources.is_empty()
            && sources[0]["name"] == CONFIG_NAME
            && sources[0]["type"] == "Legacy"
            && sources[0]["skin"] == CONFIG_SKIN
            && sources[0]["model"]
                .as_str()
                .is_some_and(|m| m == "default" || m == "slim")
            && sources[0]["checkPNG"] == false
            && sources[0]["cape"].is_null()
            && sources[0]["elytra"].is_null();
        let lan_owned = sources.len() == 2
            && sources[1]["name"] == CONFIG_LAN_NAME
            && sources[1]["type"] == "CustomSkinAPI"
            && sources[1]["root"]
                .as_str()
                .is_some_and(|value| parse_private_lan_skin_root(value).is_ok());
        if !local_owned || (sources.len() != 1 && !lan_owned) {
            return Err(SkinError::InvalidInput(
                "managed skin sources were changed".into(),
            ));
        }
        value
    } else {
        json!({"loadlist": []})
    };
    let mut loadlist = vec![json!({
        "name": CONFIG_NAME,
        "type": "Legacy",
        "skin": CONFIG_SKIN,
        "model": model,
        "checkPNG": false
    })];
    if let (Some(service_root), Some(_)) = (skin_service_root, lan_endpoint) {
        loadlist.push(json!({
            "name": CONFIG_LAN_NAME,
            "type": "CustomSkinAPI",
            "root": service_root
        }));
    }
    value["loadlist"] = Value::Array(loadlist);
    value["enableCape"] = json!(false);
    value["forceLoadAllTextures"] = json!(false);
    value["enableLocalProfileCache"] = json!(false);
    value["cacheExpiry"] = json!(30);
    if marker.exists() {
        if fs::metadata(&marker)?.len() != 20 || fs::read(&marker)? != b"tlauchcraft-local/v1" {
            return Err(SkinError::InvalidInput("invalid skin config marker".into()));
        }
    } else {
        write_new(&marker, b"tlauchcraft-local/v1")?;
    }
    if config.exists() && fs::read(&config)? == serde_json::to_vec_pretty(&value)? {
        return Ok(());
    }
    crate::atomic_write(&config, &serde_json::to_vec_pretty(&value)?)
}

/// Backwards-compatible local-only helper. It also strips a previous LAN source/root.
pub fn configure_forge_local(game_dir: &Path, model: &Model) -> crate::Result<()> {
    configure_forge(game_dir, model, None)
}


#[cfg(test)]
mod lan_upload_request_tests {
    use super::*;

    #[test]
    fn post_request_contains_contract_headers_and_exact_png_body() {
        let png = b"validated-png-fixture";
        let request = PreparedSkinUpload {
            endpoint: LanSkinEndpoint {
                ip: Ipv4Addr::new(192, 168, 1, 42),
                port: 8765,
            },
            offline_username: "GuestPlayer",
            skin_model: "slim",
            skin_sha256: "sha256-fixture".into(),
            session_token: "opaque-session-token",
            peer_id: "peer-guest-01",
            png_bytes: png,
        };
        let mut wire = Vec::new();
        write_skin_upload_request(&mut wire, &request).unwrap();

        let boundary = wire
            .windows(4)
            .position(|window| window == b"\\r\\n\\r\\n")
            .expect("HTTP header terminator");
        let header = std::str::from_utf8(&wire[..boundary]).unwrap();
        assert!(header.starts_with("POST /api/v1/skins HTTP/1.1"));
        assert!(header.contains("Authorization: Bearer opaque-session-token"));
        assert!(header.contains("X-Peer-Id: peer-guest-01"));
        assert!(header.contains("X-Offline-Username: GuestPlayer"));
        assert!(header.contains("X-Skin-Model: slim"));
        assert!(header.contains("X-Skin-SHA256: sha256-fixture"));
        assert!(header.contains("Content-Type: image/png"));
        assert!(header.contains(&format!("Content-Length: {}", png.len())));
        assert_eq!(&wire[boundary + 4..], png);
    }
}
