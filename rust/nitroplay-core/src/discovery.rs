//! Deteccion de consolas por UDP y logica de encendido WAKEUP (protocolo SRCH/WAKEUP).

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

/// PS4 escucha en 987 y PS5 en 9302.
pub const PS4_PORT: u16 = 987;
pub const PS5_PORT: u16 = 9302;
const PS4_VERSION: &str = "00020020";
const PS5_VERSION: &str = "00030010";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Generation {
    Ps4,
    Ps5,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsoleState {
    /// `HTTP/1.1 200 Ok`: consola encendida y lista.
    Ready,
    /// `HTTP/1.1 620 Server Standby`: consola en reposo, admite `WAKEUP`.
    Standby,
    /// Otro codigo HTTP o estado desconocido.
    Unknown,
}

/// Alias de compatibilidad.
pub type State = ConsoleState;

impl ConsoleState {
    pub fn from_status_code(code: &str) -> Self {
        match code.trim() {
            "200" => Self::Ready,
            "620" => Self::Standby,
            _ => Self::Unknown,
        }
    }

    pub fn is_ready(self) -> bool {
        matches!(self, Self::Ready)
    }

    pub fn is_standby(self) -> bool {
        matches!(self, Self::Standby)
    }

    pub fn can_wakeup(self) -> bool {
        matches!(self, Self::Standby)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ready => "Encendida",
            Self::Standby => "En reposo",
            Self::Unknown => "Estado desconocido",
        }
    }

    pub fn protocol_code(self) -> &'static str {
        match self {
            Self::Ready => "200 Ok",
            Self::Standby => "620 Server Standby",
            Self::Unknown => "Unknown",
        }
    }

    /// Transicion de estado al recibir una nueva respuesta SRCH.
    pub fn transition(self, next: ConsoleState) -> ConsoleState {
        match (self, next) {
            (_, ConsoleState::Ready) => ConsoleState::Ready,
            (_, ConsoleState::Standby) => ConsoleState::Standby,
            (prev, ConsoleState::Unknown) => prev,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Console {
    pub name: String,
    pub kind: String,
    pub host_id: String,
    pub state: ConsoleState,
}

impl Console {
    pub fn generation(&self) -> Generation {
        if self.kind.to_ascii_uppercase().contains("PS5") {
            Generation::Ps5
        } else {
            Generation::Ps4
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredConsole {
    pub ip: String,
    pub console: Console,
}

pub fn port(g: Generation) -> u16 {
    match g {
        Generation::Ps4 => PS4_PORT,
        Generation::Ps5 => PS5_PORT,
    }
}

/// Paquete de busqueda SRCH para la generacion indicada.
pub fn srch_packet(g: Generation) -> String {
    let v = match g {
        Generation::Ps4 => PS4_VERSION,
        Generation::Ps5 => PS5_VERSION,
    };
    format!("SRCH * HTTP/1.1\ndevice-discovery-protocol-version:{v}\n")
}

/// Paquete WAKEUP para despertar una consola en reposo (`620 Server Standby` -> `200 Ok`).
pub fn wakeup_packet(g: Generation, user_credential: u64) -> String {
    let v = match g {
        Generation::Ps4 => PS4_VERSION,
        Generation::Ps5 => PS5_VERSION,
    };
    format!(
        "WAKEUP * HTTP/1.1\n\
         client-type:vr\n\
         auth-type:R\n\
         model:w\n\
         app-type:r\n\
         user-credential:{user_credential}\n\
         device-discovery-protocol-version:{v}\n"
    )
}

fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || " .-_()".contains(*c))
        .take(40)
        .collect()
}

/// Interpreta la respuesta de una consola: `200 Ok` = encendida, `620 Server Standby` = en reposo.
pub fn parse_response(data: &[u8]) -> Option<Console> {
    let text = String::from_utf8_lossy(data);
    let mut lines = text.lines();
    let mut first = lines.next()?.split_whitespace();
    if first.next()? != "HTTP/1.1" {
        return None;
    }
    let state = ConsoleState::from_status_code(first.next()?);
    let (mut name, mut kind, mut host_id) = (String::new(), String::new(), String::new());
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            match k.trim() {
                "host-name" => name = clean(v.trim()),
                "host-type" => kind = clean(v.trim()),
                "host-id" => host_id = clean(v.trim()),
                _ => {}
            }
        }
    }
    Some(Console { name, kind, host_id, state })
}

/// Broadcast de la subred (/24) de la interfaz por defecto. No envia datos.
fn subnet_broadcast() -> Option<String> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("8.8.8.8:80").ok()?;
    match s.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) => {
            let o = ip.octets();
            Some(format!("{}.{}.{}.255", o[0], o[1], o[2]))
        }
        _ => None,
    }
}

/// Busca consolas PS4 y PS5 en la red local mediante UDP broadcast y sondeo directo a IPs conocidas.
pub fn scan_lan_with_targets(timeout: Duration, extra_targets: &[IpAddr]) -> Vec<DiscoveredConsole> {
    let socket = (9303u16..=9319)
        .find_map(|p| UdpSocket::bind(("0.0.0.0", p)).ok())
        .or_else(|| UdpSocket::bind(("0.0.0.0", 0)).ok());
    let Some(socket) = socket else { return vec![] };
    let _ = socket.set_broadcast(true);
    let _ = socket.set_read_timeout(Some(Duration::from_millis(250)));
    let deadline = Instant::now() + timeout;
    let mut last_send: Option<Instant> = None;
    let mut found: Vec<DiscoveredConsole> = Vec::new();
    let mut buf = [0u8; 2048];
    let sub_bcast = subnet_broadcast();
    while Instant::now() < deadline {
        if last_send.map_or(true, |t| t.elapsed() >= Duration::from_secs(1)) {
            for g in [Generation::Ps4, Generation::Ps5] {
                let pkt = srch_packet(g);
                let p = port(g);
                let _ = socket.send_to(pkt.as_bytes(), ("255.255.255.255", p));
                if let Some(ref b) = sub_bcast {
                    let _ = socket.send_to(pkt.as_bytes(), (b.as_str(), p));
                }
                for target_ip in extra_targets {
                    let _ = socket.send_to(pkt.as_bytes(), (*target_ip, p));
                }
            }
            last_send = Some(Instant::now());
        }
        if let Ok((n, addr)) = socket.recv_from(&mut buf) {
            if let Some(console) = parse_response(&buf[..n]) {
                let ip = clean(&addr.ip().to_string());
                if let Some(existing) = found.iter_mut().find(|f| f.ip == ip) {
                    existing.console = console;
                } else {
                    found.push(DiscoveredConsole { ip, console });
                }
            }
        }
    }
    found
}

/// Busca consolas PS4 y PS5 en la red local mediante UDP broadcast.
pub fn scan_lan(timeout: Duration) -> Vec<DiscoveredConsole> {
    scan_lan_with_targets(timeout, &[])
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WakeupError {
    InvalidHost,
    InvalidCredential,
    StillStandby,
    Timeout,
    Network(String),
}

impl std::fmt::Display for WakeupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidHost => write!(f, "La dirección de la consola no es válida."),
            Self::InvalidCredential => write!(f, "La credencial de registro (rp_regist_key) no es válida."),
            Self::StillStandby => write!(f, "La consola sigue en reposo (620 Server Standby) tras enviar WAKEUP."),
            Self::Timeout => write!(f, "La consola no respondió a la solicitud de encendido."),
            Self::Network(m) => write!(f, "Error de red al despertar la consola: {m}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeupResult {
    pub initial_state: ConsoleState,
    pub current_state: ConsoleState,
    pub console: Console,
}

impl WakeupResult {
    pub fn transitioned_from_standby(&self) -> bool {
        self.initial_state == ConsoleState::Standby && self.current_state == ConsoleState::Ready
    }
}

/// Convierte `rp_regist_key` (bytes ASCII hex terminados en `\0`, obtenidos al registrar) al `u64` que espera `WAKEUP`.
pub fn user_credential_from_regist_key(rp_regist_key: &[u8]) -> Result<u64, WakeupError> {
    let end = rp_regist_key
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(rp_regist_key.len());
    let s = std::str::from_utf8(&rp_regist_key[..end])
        .map_err(|_| WakeupError::InvalidCredential)?
        .trim();
    if s.is_empty() || s.len() > 16 {
        return Err(WakeupError::InvalidCredential);
    }
    u64::from_str_radix(s, 16).map_err(|_| WakeupError::InvalidCredential)
}

fn net_err<E: std::fmt::Display>(e: E) -> WakeupError {
    WakeupError::Network(e.to_string())
}

fn probe_console(udp: &UdpSocket, addr: SocketAddr, g: Generation, wait: Duration) -> Result<Option<Console>, WakeupError> {
    udp.send_to(srch_packet(g).as_bytes(), addr).map_err(net_err)?;
    let deadline = Instant::now() + wait;
    let mut buf = [0u8; 2048];
    while Instant::now() < deadline {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        udp.set_read_timeout(Some(left)).map_err(net_err)?;
        match udp.recv_from(&mut buf) {
            Ok((n, from)) if from.ip() == addr.ip() => {
                if let Some(c) = parse_response(&buf[..n]) {
                    return Ok(Some(c));
                }
            }
            Ok(_) => continue,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                break;
            }
            Err(e) => return Err(net_err(e)),
        }
    }
    Ok(None)
}

/// Envia `WAKEUP` y espera la transicion `620 Server Standby` -> `200 Ok`.
pub fn wakeup_with(
    ip: IpAddr,
    target_port: u16,
    g: Generation,
    user_credential: u64,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<WakeupResult, WakeupError> {
    let bind_addr = if ip.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let udp = UdpSocket::bind(bind_addr).map_err(net_err)?;
    let target = SocketAddr::new(ip, target_port);

    let probe_wait = poll_interval.min(Duration::from_millis(300));
    let initial_console = probe_console(&udp, target, g, probe_wait)?;
    if let Some(c) = initial_console.as_ref().filter(|c| c.state.is_ready()) {
        return Ok(WakeupResult {
            initial_state: ConsoleState::Ready,
            current_state: ConsoleState::Ready,
            console: c.clone(),
        });
    }

    let mut state = initial_console
        .as_ref()
        .map(|c| c.state)
        .unwrap_or(ConsoleState::Unknown);
    let initial_state = state;
    let mut first_observed_standby = state == ConsoleState::Standby;

    let wake_pkt = wakeup_packet(g, user_credential);
    udp.send_to(wake_pkt.as_bytes(), target).map_err(net_err)?;
    let mut last_wakeup = Instant::now();
    let deadline = Instant::now() + timeout;

    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let step_wait = remaining.min(poll_interval);
        if let Some(c) = probe_console(&udp, target, g, step_wait)? {
            state = state.transition(c.state);
            match state {
                ConsoleState::Standby => {
                    first_observed_standby = true;
                    if last_wakeup.elapsed() >= Duration::from_secs(1) {
                        udp.send_to(wake_pkt.as_bytes(), target).map_err(net_err)?;
                        last_wakeup = Instant::now();
                    }
                }
                ConsoleState::Ready => {
                    return Ok(WakeupResult {
                        initial_state: if first_observed_standby {
                            ConsoleState::Standby
                        } else {
                            initial_state
                        },
                        current_state: ConsoleState::Ready,
                        console: c,
                    });
                }
                ConsoleState::Unknown => {}
            }
        }
    }

    if state.is_standby() || first_observed_standby {
        Err(WakeupError::StillStandby)
    } else {
        Err(WakeupError::Timeout)
    }
}

/// Despierta una consola por IP y espera hasta 25s a que pase de `620 Server Standby` a `200 Ok`.
pub fn wakeup(console_ip: &str, g: Generation, user_credential: u64) -> Result<WakeupResult, WakeupError> {
    let ip: IpAddr = console_ip.trim().parse().map_err(|_| WakeupError::InvalidHost)?;
    wakeup_with(
        ip,
        port(g),
        g,
        user_credential,
        Duration::from_secs(25),
        Duration::from_millis(500),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paquetes_por_generacion() {
        assert!(srch_packet(Generation::Ps5).contains("00030010"));
        assert!(srch_packet(Generation::Ps4).contains("00020020"));
        assert_eq!((port(Generation::Ps4), port(Generation::Ps5)), (987, 9302));

        let wk = wakeup_packet(Generation::Ps5, 0x1234abcd);
        assert!(wk.starts_with("WAKEUP * HTTP/1.1\n"));
        assert!(wk.contains("user-credential:305441741\n"));
        assert!(wk.contains("device-discovery-protocol-version:00030010\n"));
    }

    #[test]
    fn respuesta_encendida_y_reposo() {
        let r = b"HTTP/1.1 200 Ok\nhost-name:Mi PS5\nhost-type:PS5\nhost-id:AABBCCDDEEFF\n";
        let c = parse_response(r).unwrap();
        assert_eq!(
            (c.name.as_str(), c.kind.as_str(), c.host_id.as_str(), c.state),
            ("Mi PS5", "PS5", "AABBCCDDEEFF", ConsoleState::Ready)
        );
        let st = parse_response(b"HTTP/1.1 620 Server Standby\nhost-name:X\n").unwrap();
        assert_eq!(st.state, ConsoleState::Standby);
        assert!(st.state.can_wakeup());
        assert_eq!(
            ConsoleState::Standby.transition(ConsoleState::Ready),
            ConsoleState::Ready
        );
        assert_eq!(
            parse_response(b"HTTP/1.1 500 Err\n").unwrap().state,
            ConsoleState::Unknown
        );
    }

    #[test]
    fn basura_se_descarta_y_nombre_se_limpia() {
        assert!(parse_response(b"hola").is_none());
        assert!(parse_response(b"").is_none());
        let c = parse_response(b"HTTP/1.1 200 Ok\nhost-name:<b>PS5</b>\n").unwrap();
        assert_eq!(c.name, "bPS5b");
    }

    #[test]
    fn credencial_wakeup_desde_rp_regist_key() {
        let mut key = [0u8; 16];
        key[..8].copy_from_slice(b"1234abcd");
        assert_eq!(user_credential_from_regist_key(&key), Ok(0x1234_abcd));
        assert_eq!(
            user_credential_from_regist_key(&[0u8; 16]),
            Err(WakeupError::InvalidCredential)
        );
        assert_eq!(
            user_credential_from_regist_key(b"no-hex!!"),
            Err(WakeupError::InvalidCredential)
        );
    }

    #[test]
    fn wakeup_transicion_standby_a_ready() {
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = udp.local_addr().unwrap().port();
        let _ = udp.set_read_timeout(Some(Duration::from_secs(3)));

        let server = std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            let mut awake = false;
            let mut saw_wakeup = false;
            let mut srch_after_wakeup = 0u32;

            for _ in 0..8 {
                let Ok((n, from)) = udp.recv_from(&mut buf) else { break };
                let msg = String::from_utf8_lossy(&buf[..n]);
                if msg.starts_with("SRCH * HTTP/1.1") {
                    if saw_wakeup {
                        srch_after_wakeup += 1;
                        if srch_after_wakeup >= 2 {
                            awake = true;
                        }
                    }
                    let resp = if awake {
                        "HTTP/1.1 200 Ok\nhost-name:PS5-Salón\nhost-type:PS5\nhost-id:AABBCCDDEEFF\n"
                    } else {
                        "HTTP/1.1 620 Server Standby\nhost-name:PS5-Salón\nhost-type:PS5\nhost-id:AABBCCDDEEFF\n"
                    };
                    udp.send_to(resp.as_bytes(), from).unwrap();
                    if awake {
                        break;
                    }
                } else if msg.starts_with("WAKEUP * HTTP/1.1") {
                    assert!(msg.contains("user-credential:305441741\n"));
                    assert!(msg.contains("device-discovery-protocol-version:00030010\n"));
                    saw_wakeup = true;
                }
            }
            assert!(saw_wakeup && awake);
        });

        let res = wakeup_with(
            "127.0.0.1".parse().unwrap(),
            port,
            Generation::Ps5,
            0x1234_abcd,
            Duration::from_secs(3),
            Duration::from_millis(80),
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(res.initial_state, ConsoleState::Standby);
        assert_eq!(res.current_state, ConsoleState::Ready);
        assert!(res.transitioned_from_standby());
        assert_eq!(res.console.kind, "PS5");
    }

    #[test]
    fn wakeup_sigue_en_reposo_devuelve_still_standby() {
        let udp = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = udp.local_addr().unwrap().port();
        let _ = udp.set_read_timeout(Some(Duration::from_millis(400)));

        let server = std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            while let Ok((n, from)) = udp.recv_from(&mut buf) {
                let msg = String::from_utf8_lossy(&buf[..n]);
                if msg.starts_with("SRCH * HTTP/1.1") {
                    let resp = "HTTP/1.1 620 Server Standby\nhost-name:PS5\nhost-type:PS5\n";
                    let _ = udp.send_to(resp.as_bytes(), from);
                }
            }
        });

        let err = wakeup_with(
            "127.0.0.1".parse().unwrap(),
            port,
            Generation::Ps5,
            0x1234_abcd,
            Duration::from_millis(350),
            Duration::from_millis(80),
        )
        .unwrap_err();
        let _ = server.join();
        assert_eq!(err, WakeupError::StillStandby);
    }
}
