//! Session-scoped, private-LAN skin sharing service.
//! The HTTP implementation is deliberately small and bounded: one request per
//! connection, fixed-size headers, explicit Content-Length, no chunked encoding.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const MAX_PNG: usize = 2 * 1024 * 1024;
const MAX_DISK: usize = 32 * 1024 * 1024;
const MAX_RAM: usize = 16 * 1024 * 1024;
const MAX_PEERS: usize = 16;
const MAX_HEADERS: usize = 16 * 1024;
const MAX_JOIN_BODY: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkinModel {
    Classic,
    Slim,
}
impl SkinModel {
    fn texture_key(self) -> &'static str {
        match self {
            Self::Classic => "default",
            Self::Slim => "slim",
        }
    }
}
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub bind_ip: Ipv4Addr,
    pub port: u16,
    pub host_username: String,
}
#[derive(Clone, Serialize)]
pub struct SessionCredentials {
    pub skin_service_root: String,
    pub session_token: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct JoinResponse {
    peer_id: String,
    skin_service_root: String,
}
#[derive(Debug, Deserialize)]
struct JoinRequest {
    profile_id: String,
    offline_username: String,
}
#[derive(Debug, Clone)]
struct Peer {
    username: String,
    remote_ip: Ipv4Addr,
}
#[derive(Debug, Clone)]
struct SkinRecord {
    model: SkinModel,
    sha256: String,
}
struct Registry {
    peers: HashMap<String, Peer>,
    usernames: HashMap<String, String>,
    skins: HashMap<String, SkinRecord>,
    textures: HashMap<String, Vec<u8>>,
    disk_bytes: usize,
    ram_bytes: usize,
}
struct Shared {
    token: Mutex<Option<String>>,
    stop: Arc<AtomicBool>,
    bind_ip: Ipv4Addr,
    root: String,
    host_username: String,
    allow_loopback: bool,
    registry: Mutex<Registry>,
    storage_dir: PathBuf,
}
pub struct SkinSession {
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
    credentials: SessionCredentials,
}
impl SkinSession {
    pub fn credentials(&self) -> SessionCredentials {
        self.credentials.clone()
    }

    pub fn register_host_skin(
        &self,
        model: SkinModel,
        png: &[u8],
    ) -> Result<String, SkinServiceError> {
        register_skin(
            &self.shared,
            "host",
            &self.shared.host_username,
            self.shared.bind_ip,
            model,
            png,
        )
    }

    pub fn stop_session(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Ok(mut worker) = self.worker.lock() {
            if let Some(handle) = worker.take() {
                let _ = handle.join();
            }
        }
        if let Ok(mut token) = self.shared.token.lock() {
            token.take();
        }
        if let Ok(mut registry) = self.shared.registry.lock() {
            registry.peers.clear();
            registry.usernames.clear();
            registry.skins.clear();
            registry.textures.clear();
            registry.disk_bytes = 0;
            registry.ram_bytes = 0;
        }
        let _ = fs::remove_dir_all(&self.shared.storage_dir);
    }
}
impl Drop for SkinSession {
    fn drop(&mut self) {
        self.stop_session();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkinServiceError {
    InvalidBind(String),
    Io(String),
    Stopped,
    QuotaExceeded,
    InvalidInput(String),
}
impl From<std::io::Error> for SkinServiceError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value.to_string())
    }
}
pub type SkinResult<T> = std::result::Result<T, SkinServiceError>;

/// Accepts RFC1918 private LAN IPv4 addresses, Radmin VPN (`26.0.0.0/8`),
/// and CGNAT VPN (`100.64.0.0/10`) while rejecting loopback, unspecified,
/// link-local, multicast, broadcast, and general public Internet addresses.
pub fn is_trusted_lan_or_vpn_ipv4(ip: Ipv4Addr) -> bool {
    if ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
    {
        return false;
    }
    let octets = ip.octets();
    ip.is_private() || octets[0] == 26 || (octets[0] == 100 && (64..=127).contains(&octets[1]))
}

/// Starts a real HTTP listener. Accepts private LAN (RFC1918) and trusted VPN
/// (Radmin `26.x.x.x`, CGNAT `100.64.x.x`) IPv4 addresses.
/// Port zero is permitted so the OS can choose an available port.
pub fn start_session(config: SessionConfig) -> SkinResult<SkinSession> {
    start_session_inner(config, false)
}
fn start_session_inner(config: SessionConfig, allow_loopback: bool) -> SkinResult<SkinSession> {
    if !(is_trusted_lan_or_vpn_ipv4(config.bind_ip)
        || (allow_loopback && config.bind_ip.is_loopback()))
        || config.bind_ip.is_unspecified()
    {
        return Err(SkinServiceError::InvalidBind(
            "skin service must bind a private LAN or trusted VPN (e.g. Radmin 26.x.x.x) IPv4 address"
                .into(),
        ));
    }
    validate_username(&config.host_username).map_err(SkinServiceError::InvalidInput)?;
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(config.bind_ip), config.port))?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    let root = format!("http://{}:{}/", address.ip(), address.port());
    let token = random_session_token()?;
    let storage_dir =
        std::env::temp_dir().join(format!("tl-lan-skins-{}", random_session_token()?));
    fs::create_dir_all(&storage_dir)?;
    let stop = Arc::new(AtomicBool::new(false));
    let shared = Arc::new(Shared {
        token: Mutex::new(Some(token.clone())),
        stop: Arc::clone(&stop),
        bind_ip: config.bind_ip,
        root: root.clone(),
        host_username: config.host_username.clone(),
        allow_loopback,
        registry: Mutex::new(Registry {
            peers: HashMap::new(),
            usernames: HashMap::new(),
            skins: HashMap::new(),
            textures: HashMap::new(),
            disk_bytes: 0,
            ram_bytes: 0,
        }),
        storage_dir,
    });
    let thread_shared = Arc::clone(&shared);
    let thread_stop = Arc::clone(&stop);
    let worker = thread::Builder::new()
        .name("tl-lan-skin-http".into())
        .spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, remote)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                        let response = handle_connection(&thread_shared, remote, &mut stream);
                        let _ = write_response(&mut stream, response);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        })?;
    Ok(SkinSession {
        shared,
        stop,
        worker: Mutex::new(Some(worker)),
        credentials: SessionCredentials {
            skin_service_root: root,
            session_token: token,
        },
    })
}

/// Host-side API used by the launcher/Tauri adapter.
pub fn register_host_skin(
    session: &SkinSession,
    model: SkinModel,
    png: &[u8],
) -> SkinResult<String> {
    session.register_host_skin(model, png)
}
pub fn stop_session(session: &SkinSession) {
    session.stop_session();
}

fn random_session_token() -> SkinResult<String> {
    let mut bytes = [0u8; 32];
    #[cfg(windows)]
    {
        #[link(name = "bcrypt")]
        extern "system" {
            fn BCryptGenRandom(
                algorithm: *mut core::ffi::c_void,
                buffer: *mut u8,
                length: u32,
                flags: u32,
            ) -> i32;
        }
        const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
        // SAFETY: CNG writes exactly 32 random bytes into this valid buffer.
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                bytes.as_mut_ptr(),
                bytes.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status != 0 {
            return Err(SkinServiceError::Io(format!(
                "Windows CNG RNG failed: {status:#x}"
            )));
        }
    }
    #[cfg(not(windows))]
    {
        fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    }
    let mut token = String::with_capacity(64);
    for byte in bytes {
        use std::fmt::Write as _;
        write!(&mut token, "{byte:02x}").expect("String write cannot fail");
    }
    Ok(token)
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.bytes()
        .zip(right.bytes())
        .fold(0u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}

fn validate_username(username: &str) -> Result<(), String> {
    if !(3..=16).contains(&username.len())
        || !username
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err("offline username must be 3-16 ASCII letters, digits or underscores".into());
    }
    Ok(())
}

struct Response {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
    no_cache: bool,
}
impl Response {
    fn json(status: u16, value: serde_json::Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: value.to_string().into_bytes(),
            no_cache: false,
        }
    }
    fn empty(status: u16) -> Self {
        Self {
            status,
            content_type: "text/plain",
            body: Vec::new(),
            no_cache: false,
        }
    }
    fn png(bytes: Vec<u8>) -> Self {
        Self {
            status: 200,
            content_type: "image/png",
            body: bytes,
            no_cache: false,
        }
    }
}
fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    }
}
fn write_response(stream: &mut TcpStream, response: Response) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        response.status,
        status_text(response.status),
        response.content_type,
        response.body.len()
    )?;
    if response.no_cache {
        stream.write_all(b"Cache-Control: no-cache\r\n")?;
    }
    stream.write_all(b"\r\n")?;
    stream.write_all(&response.body)?;
    stream.flush()
}
fn handle_connection(shared: &Arc<Shared>, remote: SocketAddr, stream: &mut TcpStream) -> Response {
    if shared.stop.load(Ordering::SeqCst) {
        return Response::empty(503);
    }
    if shared.registry.lock().is_err() {
        return Response::empty(503);
    }
    let remote_ip = match remote.ip() {
        IpAddr::V4(ip)
            if is_trusted_lan_or_vpn_ipv4(ip) || (shared.allow_loopback && ip.is_loopback()) =>
        {
            ip
        }
        _ => return Response::empty(403),
    };
    let mut header_bytes = Vec::with_capacity(2048);
    let mut one = [0u8; 1];
    while header_bytes.len() < MAX_HEADERS {
        match stream.read(&mut one) {
            Ok(0) => return Response::empty(400),
            Ok(_) => header_bytes.push(one[0]),
            Err(_) => return Response::empty(400),
        }
        if header_bytes.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    if !header_bytes.ends_with(b"\r\n\r\n") {
        return Response::empty(413);
    }
    let header_text = match std::str::from_utf8(&header_bytes) {
        Ok(v) => v,
        Err(_) => return Response::empty(400),
    };
    let mut lines = header_text.split("\r\n");
    let request_line = match lines.next() {
        Some(v) => v,
        None => return Response::empty(400),
    };
    let mut request_parts = request_line.split_whitespace();
    let method = request_parts.next().unwrap_or("");
    let path = request_parts.next().unwrap_or("");
    if request_parts.next().is_none() {
        return Response::empty(400);
    }
    let mut headers = HashMap::<String, String>::new();
    for line in lines.filter(|line| !line.is_empty()) {
        let Some((name, value)) = line.split_once(':') else {
            return Response::empty(400);
        };
        let key = name.trim().to_ascii_lowercase();
        if key.is_empty() || headers.insert(key, value.trim().to_string()).is_some() {
            return Response::empty(400);
        }
    }
    let content_length = match headers.get("content-length") {
        Some(v) => match v.parse::<usize>() {
            Ok(n) => n,
            Err(_) => return Response::empty(400),
        },
        None => 0,
    };
    let body_limit = if method == "POST" && path == "/api/v1/skins" {
        MAX_PNG
    } else {
        MAX_JOIN_BODY
    };
    if content_length > body_limit {
        return Response::empty(413);
    }
    let mut body = vec![0; content_length];
    if stream.read_exact(&mut body).is_err() {
        return Response::empty(400);
    }
    match (method, path) {
        ("POST", "/api/v1/session/join") => {
            let token_valid = shared
                .token
                .lock()
                .map(|token| {
                    token
                        .as_deref()
                        .zip(headers.get("x-session-token").map(String::as_str))
                        .is_some_and(|(expected, supplied)| constant_time_eq(expected, supplied))
                })
                .unwrap_or(false);
            if !token_valid {
                return Response::empty(401);
            }
            let request: JoinRequest = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(_) => return Response::empty(400),
            };
            if request.profile_id.trim().is_empty()
                || request.profile_id.len() > 128
                || validate_username(&request.offline_username).is_err()
            {
                return Response::empty(400);
            }
            if shared.stop.load(Ordering::SeqCst) {
                return Response::empty(503);
            }
            let mut registry = match shared.registry.lock() {
                Ok(v) => v,
                Err(_) => return Response::empty(503),
            };
            if request
                .offline_username
                .eq_ignore_ascii_case(&shared.host_username)
                || registry
                    .usernames
                    .contains_key(&request.offline_username.to_ascii_lowercase())
            {
                return Response::empty(409);
            }
            if registry.peers.len() >= MAX_PEERS {
                return Response::empty(413);
            }
            let peer_id = match random_session_token() {
                Ok(peer_id) => peer_id,
                Err(_) => return Response::empty(503),
            };
            registry.usernames.insert(
                request.offline_username.to_ascii_lowercase(),
                peer_id.clone(),
            );
            registry.peers.insert(
                peer_id.clone(),
                Peer {
                    username: request.offline_username,
                    remote_ip,
                },
            );
            Response::json(
                201,
                serde_json::to_value(JoinResponse {
                    peer_id,
                    skin_service_root: shared.root.clone(),
                })
                .unwrap(),
            )
        }
        ("POST", "/api/v1/skins") => {
            let token_valid = shared
                .token
                .lock()
                .map(|token| token.as_deref() == headers.get("x-session-token").map(String::as_str))
                .unwrap_or(false);
            if !token_valid {
                return Response::empty(401);
            }
            let peer_id = match headers.get("x-peer-id") {
                Some(v) => v,
                None => return Response::empty(400),
            };
            let username = match headers.get("x-offline-username") {
                Some(v) => v,
                None => return Response::empty(400),
            };
            let model = match headers.get("x-skin-model").map(|v| v.to_ascii_lowercase()) {
                Some(v) if v == "classic" => SkinModel::Classic,
                Some(v) if v == "slim" => SkinModel::Slim,
                _ => return Response::empty(400),
            };
            if headers.get("content-type").map(|v| v.to_ascii_lowercase())
                != Some("image/png".into())
            {
                return Response::empty(400);
            }
            let supplied_hash = match headers.get("x-skin-sha256") {
                Some(v) if is_sha256(v) => v.to_ascii_lowercase(),
                _ => return Response::empty(400),
            };
            if validate_username(username).is_err() {
                return Response::empty(400);
            }
            let peer = {
                let registry = match shared.registry.lock() {
                    Ok(v) => v,
                    Err(_) => return Response::empty(503),
                };
                match registry.peers.get(peer_id) {
                    Some(p) => p.clone(),
                    None => return Response::empty(403),
                }
            };
            if peer.username != *username || peer.remote_ip != remote_ip {
                return Response::empty(403);
            }
            if !valid_png(&body, model) {
                return Response::empty(400);
            }
            let actual_hash = format!("{:x}", Sha256::digest(&body));
            if actual_hash != supplied_hash {
                return Response::empty(400);
            }
            match register_skin(shared, peer_id, username, remote_ip, model, &body) {
                Ok(_) => Response::empty(201),
                Err(SkinServiceError::InvalidInput(_)) => Response::empty(400),
                Err(SkinServiceError::QuotaExceeded) => Response::empty(413),
                Err(SkinServiceError::Stopped) => Response::empty(503),
                Err(SkinServiceError::Io(_)) => Response::empty(500),
                Err(SkinServiceError::InvalidBind(_)) => Response::empty(500),
            }
        }
        ("GET", _) if path.starts_with("/textures/") => {
            let hash = &path["/textures/".len()..];
            if !is_sha256(hash) || hash.contains('/') {
                return Response::empty(404);
            }
            let registry = match shared.registry.lock() {
                Ok(v) => v,
                Err(_) => return Response::empty(503),
            };
            match registry.textures.get(&hash.to_ascii_lowercase()) {
                Some(bytes) => Response::png(bytes.clone()),
                None => Response::empty(404),
            }
        }
        ("GET", _) if path.starts_with('/') && path.ends_with(".json") => {
            let username = &path[1..path.len() - 5];
            if validate_username(username).is_err() || username.contains('/') {
                return Response::empty(404);
            }
            let registry = match shared.registry.lock() {
                Ok(v) => v,
                Err(_) => return Response::empty(503),
            };
            let record = match registry.skins.get(username) {
                Some(v) => v,
                None => return Response::empty(404),
            };
            let body = serde_json::json!({ "username": username, "textures": { (record.model.texture_key()): record.sha256 } });
            let mut response = Response::json(200, body);
            response.no_cache = true;
            response
        }
        _ => Response::empty(404),
    }
}
fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}
fn valid_png(bytes: &[u8], model: SkinModel) -> bool {
    if !(24..=MAX_PNG).contains(&bytes.len())
        || &bytes[..8] != b"\x89PNG\r\n\x1a\n"
        || &bytes[12..16] != b"IHDR"
    {
        return false;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    match model {
        SkinModel::Classic => (height == 32 || height == 64) && width == 64,
        SkinModel::Slim => width == 64 && height == 64,
    }
}
fn register_skin(
    shared: &Arc<Shared>,
    peer_id: &str,
    username: &str,
    remote_ip: Ipv4Addr,
    model: SkinModel,
    png: &[u8],
) -> SkinResult<String> {
    if shared.stop.load(Ordering::SeqCst) {
        return Err(SkinServiceError::Stopped);
    }
    if !valid_png(png, model) {
        return Err(SkinServiceError::InvalidInput(
            "invalid PNG dimensions or model".into(),
        ));
    }
    let hash = format!("{:x}", Sha256::digest(png));
    let mut registry = shared
        .registry
        .lock()
        .map_err(|_| SkinServiceError::Io("registry poisoned".into()))?;
    if peer_id != "host" {
        let peer = registry
            .peers
            .get(peer_id)
            .ok_or_else(|| SkinServiceError::InvalidInput("unknown peer".into()))?;
        if peer.username != username || peer.remote_ip != remote_ip {
            return Err(SkinServiceError::InvalidInput(
                "peer binding mismatch".into(),
            ));
        }
    }
    let already_present = registry.textures.contains_key(&hash);
    let new_disk = if already_present { 0 } else { png.len() };
    let new_ram = if already_present { 0 } else { png.len() };
    let ram_after = registry.ram_bytes.saturating_add(new_ram);
    let disk_after = registry.disk_bytes.saturating_add(new_disk);
    if png.len() > MAX_PNG || disk_after > MAX_DISK || ram_after > MAX_RAM {
        return Err(SkinServiceError::QuotaExceeded);
    }
    if !already_present {
        fs::write(shared.storage_dir.join(&hash), png)?;
        registry.textures.insert(hash.clone(), png.to_vec());
        registry.disk_bytes = disk_after;
        registry.ram_bytes = registry.ram_bytes.saturating_add(png.len());
    }
    registry.skins.insert(
        username.to_string(),
        SkinRecord {
            model,
            sha256: hash.clone(),
        },
    );
    Ok(hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpStream,
    };

    fn fixture_png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = vec![0u8; 33];
        bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        bytes[8..12].copy_from_slice(&13u32.to_be_bytes());
        bytes[12..16].copy_from_slice(b"IHDR");
        bytes[16..20].copy_from_slice(&width.to_be_bytes());
        bytes[20..24].copy_from_slice(&height.to_be_bytes());
        bytes[24] = 8;
        bytes[25] = 6;
        bytes[28..32].copy_from_slice(&0u32.to_be_bytes());
        bytes[32] = 0;
        bytes
    }
    fn request(
        root: &str,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        body: &[u8],
    ) -> (u16, String, Vec<u8>) {
        request_with_length(root, method, path, headers, body.len(), body)
    }

    fn request_with_length(
        root: &str,
        method: &str,
        path: &str,
        headers: &[(&str, String)],
        content_length: usize,
        body: &[u8],
    ) -> (u16, String, Vec<u8>) {
        let address = root.trim_start_matches("http://").trim_end_matches('/');
        let mut stream = TcpStream::connect(address).unwrap();
        let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: {address}\r\nContent-Length: {content_length}\r\nConnection: close\r\n");
        for (key, value) in headers {
            raw.push_str(&format!("{key}: {value}\r\n"));
        }
        raw.push_str("\r\n");
        stream.write_all(raw.as_bytes()).unwrap();
        if !body.is_empty() {
            let _ = stream.write_all(body);
        }
        let mut response = Vec::new();
        stream.read_to_end(&mut response).unwrap();
        let split = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&response[..split]).to_string();
        let status = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let body = response[split + 4..].to_vec();
        (status, head, body)
    }
    #[test]
    fn bind_policy_rejects_wildcard_and_public_ip() {
        assert!(is_trusted_lan_or_vpn_ipv4(Ipv4Addr::new(192, 168, 1, 10)));
        assert!(is_trusted_lan_or_vpn_ipv4(Ipv4Addr::new(26, 12, 34, 56)));
        assert!(is_trusted_lan_or_vpn_ipv4(Ipv4Addr::new(100, 64, 1, 2)));
        for ip in [
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::new(8, 8, 8, 8),
            Ipv4Addr::LOCALHOST,
            Ipv4Addr::new(169, 254, 1, 2),
        ] {
            assert!(!is_trusted_lan_or_vpn_ipv4(ip), "{ip}");
            assert!(start_session(SessionConfig {
                bind_ip: ip,
                port: 0,
                host_username: "HostPlayer".into()
            })
            .is_err());
        }
    }
    #[test]
    fn ram_quota_is_enforced_at_sixteen_mib() {
        let session = start_session_inner(
            SessionConfig {
                bind_ip: Ipv4Addr::LOCALHOST,
                port: 0,
                host_username: "HostPlayer".into(),
            },
            true,
        )
        .unwrap();
        for marker in 0..8u8 {
            let mut png = vec![marker; MAX_PNG];
            png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
            png[8..12].copy_from_slice(&13u32.to_be_bytes());
            png[12..16].copy_from_slice(b"IHDR");
            png[16..20].copy_from_slice(&64u32.to_be_bytes());
            png[20..24].copy_from_slice(&64u32.to_be_bytes());
            assert!(session.register_host_skin(SkinModel::Classic, &png).is_ok());
        }
        let mut overflow = vec![9u8; MAX_PNG];
        overflow[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        overflow[8..12].copy_from_slice(&13u32.to_be_bytes());
        overflow[12..16].copy_from_slice(b"IHDR");
        overflow[16..20].copy_from_slice(&64u32.to_be_bytes());
        overflow[20..24].copy_from_slice(&64u32.to_be_bytes());
        assert_eq!(
            session.register_host_skin(SkinModel::Classic, &overflow),
            Err(SkinServiceError::QuotaExceeded)
        );
        session.stop_session();
    }

    #[test]
    fn real_host_guest_round_trip_and_stop() {
        let session = start_session_inner(
            SessionConfig {
                bind_ip: Ipv4Addr::LOCALHOST,
                port: 0,
                host_username: "HostPlayer".into(),
            },
            true,
        )
        .unwrap();
        let credentials = session.credentials();
        assert_eq!(credentials.session_token.len(), 64);
        let host_png = fixture_png(64, 64);
        let host_hash = session
            .register_host_skin(SkinModel::Classic, &host_png)
            .unwrap();
        let join_body = br#"{"profile_id":"guest-profile","offline_username":"GuestPlayer"}"#;
        let (joined, _, join_response) = request(
            &credentials.skin_service_root,
            "POST",
            "/api/v1/session/join",
            &[("X-Session-Token", credentials.session_token.clone())],
            join_body,
        );
        assert_eq!(joined, 201);
        let join: JoinResponse = serde_json::from_slice(&join_response).unwrap();
        let guest_png = fixture_png(64, 64);
        let guest_hash = format!("{:x}", Sha256::digest(&guest_png));
        let upload_headers = [
            ("x-sEsSiOn-ToKeN", credentials.session_token.clone()),
            ("X-Peer-Id", join.peer_id.clone()),
            ("X-Offline-Username", "GuestPlayer".into()),
            ("X-Skin-Model", "slim".into()),
            ("X-Skin-Sha256", guest_hash.clone()),
            ("Content-Type", "image/png".into()),
        ];
        let (uploaded, _, _) = request(
            &credentials.skin_service_root,
            "POST",
            "/api/v1/skins",
            &upload_headers,
            &guest_png,
        );
        assert_eq!(uploaded, 201);
        for username in ["HostPlayer", "GuestPlayer"] {
            let (status, headers, body) = request(
                &credentials.skin_service_root,
                "GET",
                &format!("/{username}.json"),
                &[],
                &[],
            );
            assert_eq!(status, 200);
            assert!(headers
                .to_ascii_lowercase()
                .contains("cache-control: no-cache"));
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(json.get("textures").is_some());
            assert!(json.get("skins").is_none());
            if username == "HostPlayer" {
                assert_eq!(
                    json["textures"]["default"].as_str(),
                    Some(host_hash.as_str())
                );
                assert!(json["textures"].get("slim").is_none());
            } else {
                assert_eq!(json["textures"]["slim"].as_str(), Some(guest_hash.as_str()));
                assert!(json["textures"].get("default").is_none());
            }
        }
        for hash in [&host_hash, &guest_hash] {
            let (status, _, body) = request(
                &credentials.skin_service_root,
                "GET",
                &format!("/textures/{hash}"),
                &[],
                &[],
            );
            assert_eq!(status, 200);
            assert!(!body.is_empty());
        }
        let (missing, _, _) = request(
            &credentials.skin_service_root,
            "GET",
            "/Nobody.json",
            &[],
            &[],
        );
        assert_eq!(missing, 404);
        let (bad_hash, _, _) = request(
            &credentials.skin_service_root,
            "GET",
            "/textures/../secret",
            &[],
            &[],
        );
        assert_eq!(bad_hash, 404);
        let (bad_token, _, _) = request(
            &credentials.skin_service_root,
            "POST",
            "/api/v1/session/join",
            &[("X-Session-Token", "wrong".into())],
            join_body,
        );
        assert_eq!(bad_token, 401);
        let (bearer_only, _, _) = request(
            &credentials.skin_service_root,
            "POST",
            "/api/v1/session/join",
            &[(
                "Authorization",
                format!("Bearer {}", credentials.session_token),
            )],
            join_body,
        );
        assert_eq!(bearer_only, 401, "Bearer fallback must remain disabled");
        let (bad_model, _, _) = request(
            &credentials.skin_service_root,
            "POST",
            "/api/v1/skins",
            &[
                ("X-Session-Token", credentials.session_token.clone()),
                ("X-Peer-Id", join.peer_id.clone()),
                ("X-Offline-Username", "GuestPlayer".into()),
                ("X-Skin-Model", "slim".into()),
                ("X-Skin-Sha256", guest_hash.clone()),
                ("Content-Type", "image/png".into()),
            ],
            &fixture_png(64, 32),
        );
        assert_eq!(bad_model, 400);
        let (bad_hash_upload, _, _) = request(
            &credentials.skin_service_root,
            "POST",
            "/api/v1/skins",
            &[
                ("X-Session-Token", credentials.session_token.clone()),
                ("X-Peer-Id", join.peer_id.clone()),
                ("X-Offline-Username", "GuestPlayer".into()),
                ("X-Skin-Model", "slim".into()),
                ("X-Skin-Sha256", "0".repeat(64)),
                ("Content-Type", "image/png".into()),
            ],
            &guest_png,
        );
        assert_eq!(bad_hash_upload, 400);
        let (bad_peer, _, _) = request(
            &credentials.skin_service_root,
            "POST",
            "/api/v1/skins",
            &[
                ("X-Session-Token", credentials.session_token.clone()),
                ("X-Peer-Id", "unknown".into()),
                ("X-Offline-Username", "GuestPlayer".into()),
                ("X-Skin-Model", "slim".into()),
                ("X-Skin-Sha256", guest_hash.clone()),
                ("Content-Type", "image/png".into()),
            ],
            &guest_png,
        );
        assert_eq!(bad_peer, 403);
        let (duplicate, _, _) = request(
            &credentials.skin_service_root,
            "POST",
            "/api/v1/session/join",
            &[("X-Session-Token", credentials.session_token.clone())],
            br#"{"profile_id":"other","offline_username":"guestplayer"}"#,
        );
        assert_eq!(duplicate, 409);
        for index in 0..(MAX_PEERS - 1) {
            let username = format!("Peer{index}");
            let join =
                format!(r#"{{"profile_id":"profile-{index}","offline_username":"{username}"}}"#);
            let (status, _, _) = request(
                &credentials.skin_service_root,
                "POST",
                "/api/v1/session/join",
                &[("X-Session-Token", credentials.session_token.clone())],
                join.as_bytes(),
            );
            assert_eq!(status, 201);
        }
        let (peer_quota, _, _) = request(
            &credentials.skin_service_root,
            "POST",
            "/api/v1/session/join",
            &[("X-Session-Token", credentials.session_token.clone())],
            br#"{"profile_id":"overflow","offline_username":"Overflow"}"#,
        );
        assert_eq!(peer_quota, 413);

        let (too_large, _, _) = request_with_length(
            &credentials.skin_service_root,
            "POST",
            "/api/v1/skins",
            &upload_headers,
            MAX_PNG + 1,
            &[],
        );
        assert_eq!(too_large, 413);
        session.stop_session();
        assert!(TcpStream::connect(
            credentials
                .skin_service_root
                .trim_start_matches("http://")
                .trim_end_matches('/')
        )
        .is_err());
    }
}
