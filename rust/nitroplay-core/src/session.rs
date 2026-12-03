//! Paso 2: sesion de juego remoto NitroPlay en Rust puro (`ConsoleBackend`, `NitroPlaySession`, `NitroPlayStream`).
//!
//! Implementa el protocolo real de sesion sobre TCP/9295:
//! 1) Negociacion HTTP de sesion (`GET /sie/ps5/rp/sess/init` o `/sie/ps4/rp/sess/init` o `/sce/rp/session`) con `RP-Nonce`.
//! 2) Derivacion de claves `RpCrypt::init_auth` (AES-128-CFB128 + HMAC-SHA256).
//! 3) Canal de control cifrado (`Ctrl` TCP): `SESSION_ID`, `HEARTBEAT_REQ`/`REP`, `LOGIN_PIN_REQ`/`REP`,
//!    `ENABLE_DUALSENSE_FEATURES`, `GO_HOME`, `GOTO_BED`, `MIC_TOGGLE`.
//! 4) Base de streaming `NitroPlayStream` y parseo de cabeceras Takion/NAL (puerto UDP 9296) para el Paso 3 (`wgpu`).

use crate::regist_payload::base64_encode;
use crate::rpcrypt::{RpCrypt, Target};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::Duration;

pub const SESSION_PORT: u16 = 9295;
pub const STREAM_PORT: u16 = 9296;
const RP_DID_SIZE: usize = 32;
const OS_TYPE: &[u8] = b"Win10.0.0\0";

// Codigos de aplicacion de Sony (RP-Application-Reason)
const REASON_INVALID_PSN_ID: u32 = 0x8010_8b02;
const REASON_REGIST_FAILED: u32 = 0x8010_8b09;
const REASON_IN_USE: u32 = 0x8010_8b10;
const REASON_IN_USE_ALT: u32 = 0x8010_8b13;
const REASON_RP_VERSION: u32 = 0x8010_8b11;
const REASON_CRASH: u32 = 0x8010_8b15;

// Tipos de mensaje del canal Ctrl (big-endian u16 en cabecera de 8 bytes)
const CTRL_MSG_DISPLAYA: u16 = 0x0001;
const CTRL_MSG_LOGIN_PIN_REQ: u16 = 0x0004;
const CTRL_MSG_LOGIN: u16 = 0x0005;
const CTRL_MSG_KEYBOARD_ENABLE: u16 = 0x000d;
const CTRL_MSG_DUALSENSE_CONNECT: u16 = 0x0011;
const CTRL_MSG_ENABLE_DUALSENSE: u16 = 0x0013;
const CTRL_MSG_GO_HOME: u16 = 0x0014;
const CTRL_MSG_DISPLAYB: u16 = 0x0016;
const CTRL_MSG_KEYBOARD_TOGGLE: u16 = 0x0020;
const CTRL_MSG_SESSION_ID: u16 = 0x0033;
const CTRL_MSG_MIC_TOGGLE: u16 = 0x0036;
const CTRL_MSG_GOTO_BED: u16 = 0x0050;
const CTRL_MSG_HEARTBEAT_REQ: u16 = 0x00fe;
const CTRL_MSG_HEARTBEAT_REP: u16 = 0x01fe;
const CTRL_MSG_DISPLAY_DEVICES: u16 = 0x0910;
const CTRL_MSG_LOGIN_PIN_REP: u16 = 0x8004;

/// Familia de consola detras del trait `ConsoleBackend`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsoleFamily {
    PlayStation,
    NintendoSwitch,
    Retro,
}

/// Ruta de conexion de la sesion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    LocalNetwork,
    InternetViaPsn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    H265,
    H265Hdr,
}

impl VideoCodec {
    pub fn streaming_type(self) -> u32 {
        match self {
            Self::H264 => 1,
            Self::H265 => 2,
            Self::H265Hdr => 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoProfile {
    pub width: u32,
    pub height: u32,
    pub max_fps: u32,
    pub bitrate_kbps: u32,
    pub codec: VideoCodec,
}

impl VideoProfile {
    pub fn preset_1080p60(codec: VideoCodec) -> Self {
        Self {
            width: 1920,
            height: 1080,
            max_fps: 60,
            bitrate_kbps: 25000,
            codec,
        }
    }

    pub fn preset_720p60(codec: VideoCodec) -> Self {
        Self {
            width: 1280,
            height: 720,
            max_fps: 60,
            bitrate_kbps: 10000,
            codec,
        }
    }
}

impl Default for VideoProfile {
    fn default() -> Self {
        Self::preset_1080p60(VideoCodec::H264)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionConfig {
    pub host: String,
    pub port: u16,
    pub is_ps5: bool,
    pub rp_regist_key: [u8; 16],
    pub rp_key: [u8; 16],
    pub video: VideoProfile,
    pub enable_dualsense: bool,
    pub enable_keyboard: bool,
    pub timeout: Duration,
}

impl SessionConfig {
    pub fn new(host: impl Into<String>, is_ps5: bool, rp_regist_key: [u8; 16], rp_key: [u8; 16]) -> Self {
        Self {
            host: host.into(),
            port: SESSION_PORT,
            is_ps5,
            rp_regist_key,
            rp_key,
            video: VideoProfile::default(),
            enable_dualsense: true,
            enable_keyboard: false,
            timeout: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    BadHost,
    InvalidConfig(String),
    ConnectionRefused,
    InUse,
    ConsoleCrash,
    RegistFailed,
    InvalidPsnId,
    VersionMismatch(String),
    Rejected { status: u16, reason: Option<u32> },
    InvalidResponse(String),
    Timeout,
    Network(String),
    UnsupportedRoute,
    NotImplemented,
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadHost => write!(f, "La dirección de la consola no es válida."),
            Self::InvalidConfig(m) => write!(f, "Configuración de sesión no válida: {m}"),
            Self::ConnectionRefused => write!(f, "La consola rechazó la conexión (¿Uso a distancia activado?)."),
            Self::InUse => write!(f, "El Uso a distancia ya está siendo utilizado por otra sesión."),
            Self::ConsoleCrash => write!(f, "El servicio de Uso a distancia de la consola falló."),
            Self::RegistFailed => write!(f, "La consola rechazó las credenciales de registro."),
            Self::InvalidPsnId => write!(f, "El Account-ID de PSN no es válido para esta consola."),
            Self::VersionMismatch(v) => write!(f, "Versión de protocolo incompatible (consola informó {v})."),
            Self::Rejected { status, reason } => write!(
                f,
                "La consola rechazó la sesión (HTTP {status}{}).",
                reason.map(|r| format!(", motivo {r:#x}")).unwrap_or_default()
            ),
            Self::InvalidResponse(m) => write!(f, "Respuesta inesperada de la consola: {m}"),
            Self::Timeout => write!(f, "La consola no respondió a tiempo."),
            Self::Network(m) => write!(f, "Error de red en la sesión: {m}"),
            Self::UnsupportedRoute => write!(f, "La ruta por Internet (PSN holepunch) aún no está disponible."),
            Self::NotImplemented => write!(f, "Backend aún no implementado."),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    Idle,
    RequestingSession,
    StartingCtrl,
    WaitingLoginPin,
    Connected,
    Stopped,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEvent {
    Connected { session_id: String, target: Target },
    LoginPinRequired { pin_incorrect: bool },
    Heartbeat,
    DisplayState { prohibited: bool },
    Disconnected(String),
}

/// Comandos que la interfaz o el usuario envian al canal Ctrl en vivo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CtrlCommand {
    SendLoginPin(Vec<u8>),
    GoHome,
    GotoBed,
    ToggleMic(bool),
    Stop,
}

/// Trait comun de backends de consola (hoy PS4/PS5; extensible a Switch y Retro).
pub trait ConsoleBackend {
    fn family(&self) -> ConsoleFamily;
    fn start_session(&self, config: &SessionConfig) -> Result<NitroPlaySession, SessionError>;
}

/// Backend nativo NitroPlay para PS4 y PS5 en Rust puro.
#[derive(Debug, Default, Clone, Copy)]
pub struct PlayStationBackend;

impl ConsoleBackend for PlayStationBackend {
    fn family(&self) -> ConsoleFamily {
        ConsoleFamily::PlayStation
    }

    fn start_session(&self, config: &SessionConfig) -> Result<NitroPlaySession, SessionError> {
        NitroPlaySession::connect(config)
    }
}

/// Identificador del protocolo propio NitroPlay.
pub struct NitroPlayProtocol;

impl NitroPlayProtocol {
    pub fn target_for(is_ps5: bool) -> Target {
        if is_ps5 {
            Target::Ps5_1
        } else {
            Target::Ps4_10
        }
    }

    pub fn rp_version(t: Target) -> &'static str {
        match t {
            Target::Ps4_8 => "8.0",
            Target::Ps4_9 => "9.0",
            Target::Ps4_10 => "10.0",
            Target::Ps5_1 => "1.0",
        }
    }

    pub fn parse_rp_version(ver: &str, is_ps5: bool) -> Option<Target> {
        let v = ver.trim();
        if is_ps5 {
            return (v == "1.0").then_some(Target::Ps5_1);
        }
        match v {
            "8.0" => Some(Target::Ps4_8),
            "9.0" | "5.0" => Some(Target::Ps4_9),
            "10.0" => Some(Target::Ps4_10),
            _ => None,
        }
    }

    pub fn session_init_path(t: Target) -> &'static str {
        match t {
            Target::Ps4_8 | Target::Ps4_9 => "/sce/rp/session",
            Target::Ps4_10 => "/sie/ps4/rp/sess/init",
            Target::Ps5_1 => "/sie/ps5/rp/sess/init",
        }
    }

    pub fn ctrl_path(t: Target) -> &'static str {
        match t {
            Target::Ps4_8 | Target::Ps4_9 => "/sce/rp/session/ctrl",
            Target::Ps4_10 => "/sie/ps4/rp/sess/ctrl",
            Target::Ps5_1 => "/sie/ps5/rp/sess/ctrl",
        }
    }

    /// Formatea la cabecera HTTP `GET /sie/ps.../rp/sess/init` para iniciar sesion.
    pub fn build_session_init_request(host: &str, port: u16, t: Target, rp_regist_key: &[u8; 16]) -> String {
        let end = rp_regist_key.iter().position(|&b| b == 0).unwrap_or(rp_regist_key.len());
        let regist_key_hex: String = rp_regist_key[..end].iter().map(|b| format!("{b:02x}")).collect();
        format!(
            "GET {} HTTP/1.1\r\n\
             Host: {host}:{port}\r\n\
             User-Agent: remoteplay Windows\r\n\
             Connection: close\r\n\
             Content-Length: 0\r\n\
             RP-Registkey: {regist_key_hex}\r\n\
             Rp-Version: {}\r\n\
             \r\n",
            Self::session_init_path(t),
            Self::rp_version(t)
        )
    }

    /// Genera el `RP-Did` de 32 bytes con prefijo/sufijo de Remote Play y parte aleatoria.
    pub fn generate_did() -> Result<[u8; RP_DID_SIZE], SessionError> {
        let mut did = [0u8; RP_DID_SIZE];
        let prefix = [0x00u8, 0x18, 0x00, 0x00, 0x00, 0x07, 0x00, 0x40, 0x00, 0x80];
        did[..prefix.len()].copy_from_slice(&prefix);
        getrandom::getrandom(&mut did[prefix.len()..RP_DID_SIZE - 6])
            .map_err(|e| SessionError::Network(e.to_string()))?;
        Ok(did)
    }

    /// Formatea la peticion HTTP `Ctrl` con las cabeceras cifradas en el orden exacto del protocolo.
    pub fn build_ctrl_request(
        host: &str,
        port: u16,
        t: Target,
        crypt: &RpCrypt,
        rp_regist_key: &[u8; 16],
        did: &[u8; RP_DID_SIZE],
        codec: VideoCodec,
        counter: &mut u64,
    ) -> String {
        let mut enc_enc = |plain: &[u8]| -> String {
            let mut buf = plain.to_vec();
            crypt.encrypt(*counter, &mut buf);
            *counter += 1;
            base64_encode(&buf)
        };
        let auth_b64 = enc_enc(rp_regist_key);
        let did_b64 = enc_enc(did);
        let ostype_b64 = enc_enc(OS_TYPE);

        let bitrate_line = if t.code() >= Target::Ps4_10.code() {
            format!("RP-StartBitrate: {}\r\n", enc_enc(&[0u8; 4]))
        } else {
            String::new()
        };
        let pad_line = if t.is_ps5() { "RP-PadProcNo: 3\r\n" } else { "" };
        let stream_line = if t.is_ps5() {
            format!(
                "RP-StreamingType: {}\r\n",
                enc_enc(&codec.streaming_type().to_le_bytes())
            )
        } else {
            String::new()
        };

        format!(
            "GET {} HTTP/1.1\r\n\
             Host: {host}:{port}\r\n\
             User-Agent: remoteplay Windows\r\n\
             Connection: keep-alive\r\n\
             Content-Length: 0\r\n\
             RP-Auth: {auth_b64}\r\n\
             RP-Version: {}\r\n\
             RP-Did: {did_b64}\r\n\
             RP-ControllerType: 3\r\n\
             RP-ClientType: 11\r\n\
             RP-OSType: {ostype_b64}\r\n\
             RP-ConPath: 1\r\n\
             {pad_line}\
             {bitrate_line}\
             {stream_line}\
             \r\n",
            Self::ctrl_path(t),
            Self::rp_version(t),
        )
    }
}

/// Decodifica base64 estandar (ignora espacios/saltos al final).
pub fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let s = input.trim();
    if s.is_empty() || s.len() % 4 != 0 {
        return None;
    }
    let val = |c: u8| -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((s.len() / 4) * 3);
    let bytes = s.as_bytes();
    for (idx, chunk) in bytes.chunks_exact(4).enumerate() {
        let is_last = (idx + 1) * 4 == bytes.len();
        let pad = chunk.iter().rev().take_while(|&&b| b == b'=').count();
        if pad > 2 || (pad > 0 && !is_last) {
            return None;
        }
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let c = if chunk[2] == b'=' { 0 } else { val(chunk[2])? };
        let d = if chunk[3] == b'=' { 0 } else { val(chunk[3])? };
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((n >> 16) & 0xff) as u8);
        if chunk[2] != b'=' {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if chunk[3] != b'=' {
            out.push((n & 0xff) as u8);
        }
    }
    Some(out)
}

fn read_http_header(stream: &mut TcpStream) -> Result<(u16, Vec<(String, String)>), SessionError> {
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 512];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 4096 {
            return Err(SessionError::InvalidResponse("cabecera HTTP demasiado grande".into()));
        }
        let n = stream.read(&mut chunk).map_err(map_io_err)?;
        if n == 0 {
            return Err(SessionError::Network("la consola cerró la conexión".into()));
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| SessionError::InvalidResponse("línea de estado HTTP inválida".into()))?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    Ok((status, headers))
}

fn map_io_err(e: std::io::Error) -> SessionError {
    match e.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => SessionError::Timeout,
        std::io::ErrorKind::ConnectionRefused => SessionError::ConnectionRefused,
        _ => SessionError::Network(e.to_string()),
    }
}

fn connect_tcp(addr: SocketAddr, timeout: Duration) -> Result<TcpStream, SessionError> {
    let tcp = TcpStream::connect_timeout(&addr, timeout).map_err(map_io_err)?;
    let _ = tcp.set_read_timeout(Some(timeout));
    let _ = tcp.set_write_timeout(Some(timeout));
    Ok(tcp)
}

fn request_session_once(addr: SocketAddr, host: &str, target: Target, cfg: &SessionConfig) -> Result<[u8; 16], SessionError> {
    let mut tcp = connect_tcp(addr, cfg.timeout)?;
    let req = NitroPlayProtocol::build_session_init_request(host, cfg.port, target, &cfg.rp_regist_key);
    tcp.write_all(req.as_bytes()).map_err(map_io_err)?;
    let (status, headers) = read_http_header(&mut tcp)?;

    let find = |name: &str| -> Option<&str> {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    if status == 200 {
        let nonce_b64 = find("RP-Nonce").ok_or_else(|| SessionError::InvalidResponse("falta RP-Nonce".into()))?;
        let nonce_vec = base64_decode(nonce_b64)
            .ok_or_else(|| SessionError::InvalidResponse("RP-Nonce base64 inválido".into()))?;
        return <[u8; 16]>::try_from(nonce_vec.as_slice())
            .map_err(|_| SessionError::InvalidResponse("RP-Nonce no mide 16 bytes".into()));
    }

    let reason = find("RP-Application-Reason")
        .and_then(|r| u32::from_str_radix(r.trim().trim_start_matches("0x"), 16).ok());
    let server_ver = find("RP-Version").map(str::to_string);
    match reason {
        Some(REASON_IN_USE) | Some(REASON_IN_USE_ALT) => Err(SessionError::InUse),
        Some(REASON_CRASH) => Err(SessionError::ConsoleCrash),
        Some(REASON_REGIST_FAILED) => Err(SessionError::RegistFailed),
        Some(REASON_INVALID_PSN_ID) => Err(SessionError::InvalidPsnId),
        Some(REASON_RP_VERSION) => Err(SessionError::VersionMismatch(server_ver.unwrap_or_default())),
        // Solo es "version incompatible" si la consola anuncia una version distinta de la enviada;
        // las consolas incluyen RP-Version en todas sus respuestas, aunque el rechazo sea por otro motivo.
        _ if server_ver
            .as_deref()
            .is_some_and(|v| v.trim() != NitroPlayProtocol::rp_version(target)) =>
        {
            Err(SessionError::VersionMismatch(server_ver.unwrap()))
        }
        _ => Err(SessionError::Rejected { status, reason }),
    }
}

fn request_session_with_retries(
    addr: SocketAddr,
    host: &str,
    cfg: &SessionConfig,
) -> Result<(Target, [u8; 16]), SessionError> {
    let mut target = NitroPlayProtocol::target_for(cfg.is_ps5);
    for attempt in 0..3 {
        match request_session_once(addr, host, target, cfg) {
            Ok(nonce) => return Ok((target, nonce)),
            Err(SessionError::VersionMismatch(ver)) if attempt < 2 => {
                if let Some(next_target) = NitroPlayProtocol::parse_rp_version(&ver, cfg.is_ps5) {
                    if next_target != target {
                        target = next_target;
                        continue;
                    }
                }
                return Err(SessionError::VersionMismatch(ver));
            }
            Err(e) => return Err(e),
        }
    }
    Err(SessionError::Timeout)
}

fn send_ctrl_frame(
    tcp: &mut TcpStream,
    crypt: &RpCrypt,
    local_counter: &mut u64,
    msg_type: u16,
    payload: &[u8],
) -> Result<(), SessionError> {
    let mut header = [0u8; 8];
    header[0..4].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    header[4..6].copy_from_slice(&msg_type.to_be_bytes());
    tcp.write_all(&header).map_err(map_io_err)?;
    if !payload.is_empty() {
        let mut enc = payload.to_vec();
        crypt.encrypt(*local_counter, &mut enc);
        *local_counter += 1;
        tcp.write_all(&enc).map_err(map_io_err)?;
    }
    Ok(())
}

fn send_enable_features(
    tcp: &mut TcpStream,
    crypt: &RpCrypt,
    local_counter: &mut u64,
    cfg: &SessionConfig,
) -> Result<(), SessionError> {
    if cfg.enable_dualsense {
        send_ctrl_frame(tcp, crypt, local_counter, CTRL_MSG_ENABLE_DUALSENSE, &[0x00, 0x40, 0x00])?;
        let ds_connect = [
            0xa0, 0xab, 0x51, 0xbd, 0xd1, 0x7e, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00,
        ];
        send_ctrl_frame(tcp, crypt, local_counter, CTRL_MSG_DUALSENSE_CONNECT, &ds_connect)?;
    }
    if cfg.enable_keyboard {
        let sig = [0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x05, 0xae, 0, 0, 0, 0, 0, 0, 0, 0];
        send_ctrl_frame(tcp, crypt, local_counter, CTRL_MSG_KEYBOARD_ENABLE, &sig)?;
        send_ctrl_frame(tcp, crypt, local_counter, CTRL_MSG_KEYBOARD_TOGGLE, &[1])?;
    }
    send_ctrl_frame(tcp, crypt, local_counter, CTRL_MSG_MIC_TOGGLE, &[0, 1, 1, 89])?;
    send_ctrl_frame(tcp, crypt, local_counter, CTRL_MSG_DISPLAY_DEVICES, &[0, 0, 0, 0])?;
    Ok(())
}

fn parse_session_id_payload(payload: &[u8]) -> Option<String> {
    if payload.len() < 25 {
        return None;
    }
    let body = &payload[1..];
    if body.len() > 79 || !body.iter().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some(String::from_utf8_lossy(body).into_owned())
}

fn fallback_session_id() -> Result<String, SessionError> {
    let mut rnd = [0u8; 48];
    getrandom::getrandom(&mut rnd).map_err(|e| SessionError::Network(e.to_string()))?;
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(1);
    Ok(format!("{secs}{}", base64_encode(&rnd)))
}

/// Sesion activa de NitroPlay (control cifrado en vivo).
pub struct NitroPlaySession {
    pub target: Target,
    pub session_id: String,
    cfg: SessionConfig,
    crypt: RpCrypt,
    cmd_tx: mpsc::Sender<CtrlCommand>,
    event_rx: mpsc::Receiver<SessionEvent>,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl NitroPlaySession {
    /// Ejecuta el handshake HTTP + Ctrl cifrado y deja el hilo de control escuchando heartbeats y eventos.
    pub fn connect(cfg: &SessionConfig) -> Result<Self, SessionError> {
        let ip: IpAddr = cfg.host.trim().parse().map_err(|_| SessionError::BadHost)?;
        let addr = SocketAddr::new(ip, cfg.port);

        let (target, nonce) = request_session_with_retries(addr, &cfg.host, cfg)?;
        let crypt = RpCrypt::init_auth(target, &nonce, &cfg.rp_key);
        let crypt_for_session = crypt.clone();
        let did = NitroPlayProtocol::generate_did()?;

        let mut tcp = connect_tcp(addr, cfg.timeout)?;
        let mut local_counter = 0u64;
        let mut remote_counter = 0u64;

        let ctrl_req = NitroPlayProtocol::build_ctrl_request(
            &cfg.host,
            cfg.port,
            target,
            &crypt,
            &cfg.rp_regist_key,
            &did,
            cfg.video.codec,
            &mut local_counter,
        );
        tcp.write_all(ctrl_req.as_bytes()).map_err(map_io_err)?;
        let (status, _) = read_http_header(&mut tcp)?;
        if status != 200 {
            return Err(SessionError::Rejected { status, reason: None });
        }

        // Lee mensajes iniciales de Ctrl hasta obtener SESSION_ID (o LOGIN_PIN_REQ -> queda esperando PIN).
        let _ = tcp.set_read_timeout(Some(Duration::from_millis(200)));
        let (cmd_tx, cmd_rx) = mpsc::channel::<CtrlCommand>();
        let (event_tx, event_rx) = mpsc::channel::<SessionEvent>();
        let stop_flag = Arc::new(AtomicBool::new(false));

        let mut session_id = String::new();
        let mut saw_pin_req = false;
        let wait_deadline = std::time::Instant::now() + cfg.timeout;
        while std::time::Instant::now() < wait_deadline {
            let mut hdr = [0u8; 8];
            match tcp.read_exact(&mut hdr) {
                Ok(()) => {
                    let plen = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
                    let mtype = u16::from_be_bytes([hdr[4], hdr[5]]);
                    if plen > 64 * 1024 {
                        return Err(SessionError::InvalidResponse("trama Ctrl demasiado grande".into()));
                    }
                    let mut payload = vec![0u8; plen];
                    if plen > 0 {
                        let _ = tcp.set_read_timeout(Some(cfg.timeout));
                        tcp.read_exact(&mut payload).map_err(map_io_err)?;
                        let _ = tcp.set_read_timeout(Some(Duration::from_millis(200)));
                        crypt.decrypt(remote_counter, &mut payload);
                        remote_counter += 1;
                    }
                    match mtype {
                        CTRL_MSG_SESSION_ID => {
                            if let Some(sid) = parse_session_id_payload(&payload) {
                                session_id = sid;
                                send_enable_features(&mut tcp, &crypt, &mut local_counter, cfg)?;
                                let _ = event_tx.send(SessionEvent::Connected {
                                    session_id: session_id.clone(),
                                    target,
                                });
                                break;
                            }
                        }
                        CTRL_MSG_LOGIN_PIN_REQ => {
                            saw_pin_req = true;
                            let _ = event_tx.send(SessionEvent::LoginPinRequired { pin_incorrect: false });
                            break;
                        }
                        CTRL_MSG_HEARTBEAT_REQ => {
                            send_ctrl_frame(&mut tcp, &crypt, &mut local_counter, CTRL_MSG_HEARTBEAT_REP, &[])?;
                            let _ = event_tx.send(SessionEvent::Heartbeat);
                        }
                        _ => {}
                    }
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                    continue;
                }
                Err(e) => return Err(map_io_err(e)),
            }
        }
        if session_id.is_empty() && !saw_pin_req {
            if let Ok(fb) = fallback_session_id() {
                session_id = fb;
                send_enable_features(&mut tcp, &crypt, &mut local_counter, cfg)?;
                let _ = event_tx.send(SessionEvent::Connected {
                    session_id: session_id.clone(),
                    target,
                });
            }
        }

        let worker_stop = Arc::clone(&stop_flag);
        let cfg_clone = cfg.clone();
        let worker = std::thread::spawn(move || {
            let mut cant_display_a = false;
            let mut cant_display_b = false;
            while !worker_stop.load(Ordering::Relaxed) {
                while let Ok(cmd) = cmd_rx.try_recv() {
                    let res = match cmd {
                        CtrlCommand::SendLoginPin(pin) => {
                            send_ctrl_frame(&mut tcp, &crypt, &mut local_counter, CTRL_MSG_LOGIN_PIN_REP, &pin)
                        }
                        CtrlCommand::GoHome => {
                            let mut home = [0u8; 16];
                            home[1] = 0xff;
                            send_ctrl_frame(&mut tcp, &crypt, &mut local_counter, CTRL_MSG_GO_HOME, &home)
                        }
                        CtrlCommand::GotoBed => {
                            send_ctrl_frame(&mut tcp, &crypt, &mut local_counter, CTRL_MSG_GOTO_BED, &[])
                        }
                        CtrlCommand::ToggleMic(muted) => {
                            let p = [0u8, 1, if muted { 0 } else { 1 }, 89];
                            send_ctrl_frame(&mut tcp, &crypt, &mut local_counter, CTRL_MSG_MIC_TOGGLE, &p)
                        }
                        CtrlCommand::Stop => {
                            worker_stop.store(true, Ordering::Relaxed);
                            let _ = event_tx.send(SessionEvent::Disconnected("Sesión finalizada por el usuario.".into()));
                            return;
                        }
                    };
                    if let Err(e) = res {
                        let _ = event_tx.send(SessionEvent::Disconnected(e.to_string()));
                        return;
                    }
                }

                let mut hdr = [0u8; 8];
                match tcp.read_exact(&mut hdr) {
                    Ok(()) => {
                        let plen = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
                        let mtype = u16::from_be_bytes([hdr[4], hdr[5]]);
                        if plen > 64 * 1024 {
                            let _ = event_tx.send(SessionEvent::Disconnected("Trama Ctrl inválida.".into()));
                            return;
                        }
                        let mut payload = vec![0u8; plen];
                        if plen > 0 {
                            if let Err(e) = tcp.read_exact(&mut payload) {
                                let _ = event_tx.send(SessionEvent::Disconnected(map_io_err(e).to_string()));
                                return;
                            }
                            crypt.decrypt(remote_counter, &mut payload);
                            remote_counter += 1;
                        }
                        match mtype {
                            CTRL_MSG_SESSION_ID => {
                                if let Some(sid) = parse_session_id_payload(&payload) {
                                    let _ = send_enable_features(&mut tcp, &crypt, &mut local_counter, &cfg_clone);
                                    let _ = event_tx.send(SessionEvent::Connected {
                                        session_id: sid,
                                        target,
                                    });
                                }
                            }
                            CTRL_MSG_HEARTBEAT_REQ => {
                                if let Err(e) = send_ctrl_frame(&mut tcp, &crypt, &mut local_counter, CTRL_MSG_HEARTBEAT_REP, &[]) {
                                    let _ = event_tx.send(SessionEvent::Disconnected(e.to_string()));
                                    return;
                                }
                                let _ = event_tx.send(SessionEvent::Heartbeat);
                            }
                            CTRL_MSG_LOGIN_PIN_REQ => {
                                let _ = event_tx.send(SessionEvent::LoginPinRequired { pin_incorrect: false });
                            }
                            CTRL_MSG_LOGIN => {
                                if payload.first() == Some(&1) {
                                    let _ = event_tx.send(SessionEvent::LoginPinRequired { pin_incorrect: true });
                                }
                            }
                            CTRL_MSG_DISPLAYA => {
                                if payload.first() == Some(&1) {
                                    cant_display_a = true;
                                } else if payload.first() == Some(&0) && !cant_display_b {
                                    cant_display_a = false;
                                    let _ = event_tx.send(SessionEvent::DisplayState { prohibited: false });
                                }
                            }
                            CTRL_MSG_DISPLAYB => {
                                if cant_display_a && !(payload.len() >= 2 && payload[0] == 1 && payload[1] == 0xff) && !cant_display_b {
                                    cant_display_b = true;
                                    let _ = event_tx.send(SessionEvent::DisplayState { prohibited: true });
                                } else if cant_display_b && payload.len() >= 2 && payload[0] == 1 && payload[1] == 0xff {
                                    cant_display_b = false;
                                }
                            }
                            _ => {}
                        }
                    }
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                        continue;
                    }
                    Err(e) => {
                        if !worker_stop.load(Ordering::Relaxed) {
                            let _ = event_tx.send(SessionEvent::Disconnected(map_io_err(e).to_string()));
                        }
                        return;
                    }
                }
            }
        });

        Ok(Self {
            target,
            session_id,
            cfg: cfg.clone(),
            crypt: crypt_for_session,
            cmd_tx,
            event_rx,
            stop_flag,
            worker: Some(worker),
        })
    }

    /// Abre la sesion de streaming UDP/9296 (Takion + ECDH + GKCrypt + Video/Audio/Feedback).
    pub fn start_takion_stream(
        &self,
        session_id_override: Option<&str>,
    ) -> Result<crate::takion::TakionStreamSession, String> {
        let sid = session_id_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.session_id.as_str());
        if sid.is_empty() {
            return Err("Aún no hay session_id activo (¿falta introducir PIN en la consola?).".into());
        }
        crate::takion::TakionStreamSession::start(
            self.cfg.clone(),
            self.target,
            sid.to_string(),
            self.crypt.clone(),
        )
    }

    pub fn try_recv_event(&self) -> Option<SessionEvent> {
        self.event_rx.try_recv().ok()
    }

    pub fn recv_event_timeout(&self, timeout: Duration) -> Option<SessionEvent> {
        self.event_rx.recv_timeout(timeout).ok()
    }

    pub fn send_login_pin(&self, pin: &[u8]) -> Result<(), SessionError> {
        self.cmd_tx
            .send(CtrlCommand::SendLoginPin(pin.to_vec()))
            .map_err(|_| SessionError::Network("la sesión ya se cerró".into()))
    }

    pub fn go_home(&self) -> Result<(), SessionError> {
        self.cmd_tx
            .send(CtrlCommand::GoHome)
            .map_err(|_| SessionError::Network("la sesión ya se cerró".into()))
    }

    pub fn goto_bed(&self) -> Result<(), SessionError> {
        self.cmd_tx
            .send(CtrlCommand::GotoBed)
            .map_err(|_| SessionError::Network("la sesión ya se cerró".into()))
    }

    pub fn toggle_mic(&self, muted: bool) -> Result<(), SessionError> {
        self.cmd_tx
            .send(CtrlCommand::ToggleMic(muted))
            .map_err(|_| SessionError::Network("la sesión ya se cerró".into()))
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        let _ = self.cmd_tx.send(CtrlCommand::Stop);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl Drop for NitroPlaySession {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Compatibilidad con la firma anterior de `session::start`.
pub fn start(route: Route) -> Result<(), SessionError> {
    match route {
        Route::LocalNetwork => Err(SessionError::InvalidConfig(
            "Usa PlayStationBackend::start_session(&SessionConfig) con la IP y claves de la consola.".into(),
        )),
        Route::InternetViaPsn => Err(SessionError::UnsupportedRoute),
    }
}

// ---- Base de recepcion multimedia Takion / AV (puerto UDP 9296, base para Paso 3 wgpu) ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakionPacketType {
    Control = 0,
    FeedbackHistory = 1,
    Video = 2,
    Audio = 3,
    Handshake = 4,
    Congestion = 5,
    FeedbackState = 6,
    ClientInfo = 8,
}

impl TakionPacketType {
    pub fn from_first_byte(b: u8) -> Option<Self> {
        match b & 0x0f {
            0 => Some(Self::Control),
            1 => Some(Self::FeedbackHistory),
            2 => Some(Self::Video),
            3 => Some(Self::Audio),
            4 => Some(Self::Handshake),
            5 => Some(Self::Congestion),
            6 => Some(Self::FeedbackState),
            8 => Some(Self::ClientInfo),
            _ => None,
        }
    }

    pub fn mac_offset(self) -> Option<usize> {
        match self {
            Self::Control => Some(5),
            Self::Video | Self::Audio => Some(0x0a),
            Self::Congestion => Some(7),
            _ => None,
        }
    }

    pub fn key_pos_offset(self) -> Option<usize> {
        match self {
            Self::Control => Some(0x09),
            Self::Video | Self::Audio => Some(0x0e),
            Self::Congestion => Some(0x0b),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    VideoH264,
    VideoH265,
    AudioOpus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaPacket {
    pub kind: MediaKind,
    pub frame_index: u16,
    pub unit_index: u16,
    pub units_total: u16,
    pub is_keyframe: bool,
    pub payload: Vec<u8>,
}

/// Detecta si un buffer Annex-B H.264 contiene una NAL IDR (tipo 5).
pub fn is_h264_idr(annex_b: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < annex_b.len() {
        if annex_b[i] == 0 && annex_b[i + 1] == 0 {
            let sc_len = if annex_b[i + 2] == 1 {
                3
            } else if i + 4 < annex_b.len() && annex_b[i + 2] == 0 && annex_b[i + 3] == 1 {
                4
            } else {
                i += 1;
                continue;
            };
            if let Some(&nal) = annex_b.get(i + sc_len) {
                if (nal & 0x1f) == 5 {
                    return true;
                }
            }
            i += sc_len;
        } else {
            i += 1;
        }
    }
    false
}

/// Detecta si un buffer Annex-B H.265/HEVC contiene una NAL IDR (tipos 19 o 20).
pub fn is_h265_idr(annex_b: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < annex_b.len() {
        if annex_b[i] == 0 && annex_b[i + 1] == 0 {
            let sc_len = if annex_b[i + 2] == 1 {
                3
            } else if i + 4 < annex_b.len() && annex_b[i + 2] == 0 && annex_b[i + 3] == 1 {
                4
            } else {
                i += 1;
                continue;
            };
            if let Some(&nal) = annex_b.get(i + sc_len) {
                let nal_type = (nal >> 1) & 0x3f;
                if matches!(nal_type, 19 | 20 | 21) {
                    return true;
                }
            }
            i += sc_len;
        } else {
            i += 1;
        }
    }
    false
}

/// Receptor de flujo multimedia `NitroPlayStream` (cola de paquetes de video y audio listos para decodificar).
#[derive(Debug, Default)]
pub struct NitroPlayStream {
    pub codec: Option<VideoCodec>,
    pub packets: Vec<MediaPacket>,
}

impl NitroPlayStream {
    pub fn new(codec: VideoCodec) -> Self {
        Self {
            codec: Some(codec),
            packets: Vec::new(),
        }
    }

    pub fn push_video(&mut self, frame_index: u16, unit_index: u16, units_total: u16, payload: Vec<u8>) {
        let codec = self.codec.unwrap_or(VideoCodec::H264);
        let (kind, is_keyframe) = match codec {
            VideoCodec::H264 => (MediaKind::VideoH264, is_h264_idr(&payload)),
            VideoCodec::H265 | VideoCodec::H265Hdr => (MediaKind::VideoH265, is_h265_idr(&payload)),
        };
        self.packets.push(MediaPacket {
            kind,
            frame_index,
            unit_index,
            units_total,
            is_keyframe,
            payload,
        });
    }

    pub fn push_audio(&mut self, frame_index: u16, payload: Vec<u8>) {
        self.packets.push(MediaPacket {
            kind: MediaKind::AudioOpus,
            frame_index,
            unit_index: 0,
            units_total: 1,
            is_keyframe: true,
            payload,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn test_keys() -> ([u8; 16], [u8; 16]) {
        let mut reg = [0u8; 16];
        reg[..8].copy_from_slice(b"1234abcd");
        let morning = [
            0x10, 0x21, 0x32, 0x43, 0x54, 0x65, 0x76, 0x87, 0x98, 0xa9, 0xba, 0xcb, 0xdc, 0xed, 0xfe, 0x0f,
        ];
        (reg, morning)
    }

    #[test]
    fn base64_decode_y_cabeceras_de_sesion() {
        let raw = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let enc = base64_encode(&raw);
        assert_eq!(base64_decode(&enc).unwrap(), raw);
        assert!(base64_decode("bad!").is_none());
        assert!(base64_decode("").is_none());

        let (reg, _) = test_keys();
        let req = NitroPlayProtocol::build_session_init_request("192.168.8.44", 9295, Target::Ps5_1, &reg);
        assert!(req.starts_with("GET /sie/ps5/rp/sess/init HTTP/1.1\r\n"));
        assert!(req.contains("RP-Registkey: 3132333461626364\r\n"));
        assert!(req.contains("Rp-Version: 1.0\r\n"));
    }

    #[test]
    fn takion_offsets_y_deteccion_idr() {
        assert_eq!(TakionPacketType::from_first_byte(0x22), Some(TakionPacketType::Video));
        assert_eq!(TakionPacketType::Video.mac_offset(), Some(0x0a));
        assert_eq!(TakionPacketType::Video.key_pos_offset(), Some(0x0e));
        assert_eq!(TakionPacketType::Control.mac_offset(), Some(5));

        let mut stream = NitroPlayStream::new(VideoCodec::H265Hdr);
        stream.push_video(1, 0, 1, vec![0, 0, 0, 1, 0x26, 0x01, 0xaa]); // H.265 IDR_W_RADL (type 19 -> 19<<1 = 0x26)
        stream.push_video(2, 0, 1, vec![0, 0, 0, 1, 0x02, 0x01, 0xbb]); // non-IDR
        stream.push_audio(1, vec![0xf8, 0x11, 0x22]);
        assert!(stream.packets[0].is_keyframe);
        assert!(!stream.packets[1].is_keyframe);
        assert_eq!(stream.packets[2].kind, MediaKind::AudioOpus);
        assert!(is_h264_idr(&[0, 0, 1, 0x65, 0x88]));
        assert!(!is_h264_idr(&[0, 0, 1, 0x61, 0x88]));
    }

    fn read_http_head_from_stream(s: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut c = [0u8; 512];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = s.read(&mut c).unwrap();
            assert!(n > 0);
            buf.extend_from_slice(&c[..n]);
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[test]
    fn sesion_completa_con_consola_simulada_en_local() {
        let (reg, morning) = test_keys();
        let nonce = [0x42u8; 16];
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = std::thread::spawn(move || {
            // 1) Primera conexion TCP: GET /sie/ps5/rp/sess/init -> 200 OK + RP-Nonce
            let (mut s1, _) = listener.accept().unwrap();
            let req1 = read_http_head_from_stream(&mut s1);
            assert!(req1.starts_with("GET /sie/ps5/rp/sess/init HTTP/1.1\r\n"));
            assert!(req1.contains("RP-Registkey: 3132333461626364\r\n"));
            let resp1 = format!("HTTP/1.1 200 OK\r\nRP-Nonce: {}\r\n\r\n", base64_encode(&nonce));
            s1.write_all(resp1.as_bytes()).unwrap();
            drop(s1);

            // 2) Segunda conexion TCP: GET /sie/ps5/rp/sess/ctrl -> 200 OK + canal binario cifrado
            let (mut s2, _) = listener.accept().unwrap();
            let req2 = read_http_head_from_stream(&mut s2);
            assert!(req2.starts_with("GET /sie/ps5/rp/sess/ctrl HTTP/1.1\r\n"));
            assert!(req2.contains("RP-StreamingType:"));
            let crypt = RpCrypt::init_auth(Target::Ps5_1, &nonce, &morning);

            // Verificar RP-Auth (counter 0) y RP-OSType (counter 2)
            let rp_auth = req2
                .lines()
                .find_map(|l| l.strip_prefix("RP-Auth: "))
                .unwrap()
                .trim();
            let mut auth_dec = base64_decode(rp_auth).unwrap();
            crypt.decrypt(0, &mut auth_dec);
            assert_eq!(auth_dec.as_slice(), &reg);

            s2.write_all(b"HTTP/1.1 200 OK\r\nRP-Prohibit: 0\r\n\r\n").unwrap();

            let mut srv_out_cnt = 0u64;
            let mut srv_in_cnt = 5u64; // cliente envio 5 cabeceras cifradas (0..4)

            // Enviar SESSION_ID (0x33)
            let mut sid_payload = vec![0x4a];
            sid_payload.extend_from_slice(b"SessionId1234567890ABCDEF");
            send_ctrl_frame(&mut s2, &crypt, &mut srv_out_cnt, CTRL_MSG_SESSION_ID, &sid_payload).unwrap();

            // Leer enable_features enviados por el cliente (4 mensajes: DualSense x2 + mic + display)
            for expected_type in [
                CTRL_MSG_ENABLE_DUALSENSE,
                CTRL_MSG_DUALSENSE_CONNECT,
                CTRL_MSG_MIC_TOGGLE,
                CTRL_MSG_DISPLAY_DEVICES,
            ] {
                let mut hdr = [0u8; 8];
                s2.read_exact(&mut hdr).unwrap();
                let plen = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
                let mtype = u16::from_be_bytes([hdr[4], hdr[5]]);
                assert_eq!(mtype, expected_type);
                let mut p = vec![0u8; plen];
                s2.read_exact(&mut p).unwrap();
                crypt.decrypt(srv_in_cnt, &mut p);
                srv_in_cnt += 1;
            }

            // Enviar HEARTBEAT_REQ (0xfe) y comprobar que el cliente responde HEARTBEAT_REP (0x1fe)
            send_ctrl_frame(&mut s2, &crypt, &mut srv_out_cnt, CTRL_MSG_HEARTBEAT_REQ, &[]).unwrap();
            let mut hb_hdr = [0u8; 8];
            s2.read_exact(&mut hb_hdr).unwrap();
            assert_eq!(u16::from_be_bytes([hb_hdr[4], hb_hdr[5]]), CTRL_MSG_HEARTBEAT_REP);

            // Leer GO_HOME (0x14) del cliente
            let mut home_hdr = [0u8; 8];
            s2.read_exact(&mut home_hdr).unwrap();
            assert_eq!(u16::from_be_bytes([home_hdr[4], home_hdr[5]]), CTRL_MSG_GO_HOME);
            let hlen = u32::from_be_bytes([home_hdr[0], home_hdr[1], home_hdr[2], home_hdr[3]]) as usize;
            let mut hp = vec![0u8; hlen];
            s2.read_exact(&mut hp).unwrap();
            crypt.decrypt(srv_in_cnt, &mut hp);
            assert_eq!(hp[1], 0xff);
        });

        let mut cfg = SessionConfig::new("127.0.0.1", true, reg, morning);
        cfg.port = port;
        cfg.video = VideoProfile::preset_1080p60(VideoCodec::H265);
        cfg.timeout = Duration::from_secs(3);

        let mut sess = PlayStationBackend.start_session(&cfg).unwrap();
        assert_eq!(sess.session_id, "SessionId1234567890ABCDEF");
        assert!(matches!(
            sess.recv_event_timeout(Duration::from_secs(2)),
            Some(SessionEvent::Connected { .. })
        ));
        assert!(matches!(
            sess.recv_event_timeout(Duration::from_secs(2)),
            Some(SessionEvent::Heartbeat)
        ));
        sess.go_home().unwrap();
        server.join().unwrap();
        sess.stop();
    }

    #[test]
    fn version_mismatch_reintenta_con_version_del_servidor() {
        let (reg, morning) = test_keys();
        let nonce = [0x99u8; 16];
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = std::thread::spawn(move || {
            // Primer intento: PS4 10.0 -> consola responde 403 con RP-Version: 9.0
            let (mut s1, _) = listener.accept().unwrap();
            let req1 = read_http_head_from_stream(&mut s1);
            assert!(req1.contains("Rp-Version: 10.0\r\n"));
            s1.write_all(b"HTTP/1.1 403 Forbidden\r\nRP-Application-Reason: 0x80108b11\r\nRP-Version: 9.0\r\n\r\n")
                .unwrap();
            drop(s1);

            // Reintento automatico: 9.0 -> 200 OK
            let (mut s2, _) = listener.accept().unwrap();
            let req2 = read_http_head_from_stream(&mut s2);
            assert!(req2.starts_with("GET /sce/rp/session HTTP/1.1\r\n"));
            assert!(req2.contains("Rp-Version: 9.0\r\n"));
            let resp = format!("HTTP/1.1 200 OK\r\nRP-Nonce: {}\r\n\r\n", base64_encode(&nonce));
            s2.write_all(resp.as_bytes()).unwrap();
        });

        let mut cfg = SessionConfig::new("127.0.0.1", false, reg, morning);
        cfg.port = port;
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let (target, got_nonce) = request_session_with_retries(addr, "127.0.0.1", &cfg).unwrap();
        server.join().unwrap();
        assert_eq!(target, Target::Ps4_9);
        assert_eq!(got_nonce, nonce);
    }

    #[test]
    fn login_pin_solicitado_y_enviado_en_ctrl() {
        let (reg, morning) = test_keys();
        let nonce = [0x77u8; 16];
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let server = std::thread::spawn(move || {
            let (mut s1, _) = listener.accept().unwrap();
            let _ = read_http_head_from_stream(&mut s1);
            s1.write_all(format!("HTTP/1.1 200 OK\r\nRP-Nonce: {}\r\n\r\n", base64_encode(&nonce)).as_bytes())
                .unwrap();
            drop(s1);

            let (mut s2, _) = listener.accept().unwrap();
            let _ = read_http_head_from_stream(&mut s2);
            s2.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();

            let crypt = RpCrypt::init_auth(Target::Ps5_1, &nonce, &morning);
            let mut srv_out = 0u64;
            let srv_in = 5u64;

            // Pedir PIN de inicio de sesion (0x04)
            send_ctrl_frame(&mut s2, &crypt, &mut srv_out, CTRL_MSG_LOGIN_PIN_REQ, &[]).unwrap();

            // Leer respuesta LOGIN_PIN_REP (0x8004)
            let mut hdr = [0u8; 8];
            s2.read_exact(&mut hdr).unwrap();
            let plen = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
            assert_eq!(u16::from_be_bytes([hdr[4], hdr[5]]), CTRL_MSG_LOGIN_PIN_REP);
            let mut pin_buf = vec![0u8; plen];
            s2.read_exact(&mut pin_buf).unwrap();
            crypt.decrypt(srv_in, &mut pin_buf);
            assert_eq!(pin_buf, b"0451");

            // Confirmar login OK (0x05, 0) y SESSION_ID (0x33)
            send_ctrl_frame(&mut s2, &crypt, &mut srv_out, CTRL_MSG_LOGIN, &[0]).unwrap();
            let mut sid_payload = vec![0x4a];
            sid_payload.extend_from_slice(b"PinOkSessionId1234567890ABCD");
            send_ctrl_frame(&mut s2, &crypt, &mut srv_out, CTRL_MSG_SESSION_ID, &sid_payload).unwrap();
        });

        let mut cfg = SessionConfig::new("127.0.0.1", true, reg, morning);
        cfg.port = port;
        cfg.enable_dualsense = false;
        cfg.timeout = Duration::from_secs(3);

        let mut sess = PlayStationBackend.start_session(&cfg).unwrap();
        assert!(matches!(
            sess.recv_event_timeout(Duration::from_secs(2)),
            Some(SessionEvent::LoginPinRequired { pin_incorrect: false })
        ));
        sess.send_login_pin(b"0451").unwrap();
        assert!(matches!(
            sess.recv_event_timeout(Duration::from_secs(2)),
            Some(SessionEvent::Connected { ref session_id, .. }) if session_id == "PinOkSessionId1234567890ABCD"
        ));
        server.join().unwrap();
        sess.stop();
    }
}
