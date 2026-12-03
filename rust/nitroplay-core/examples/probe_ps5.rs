//! Utilidad de diagnostico para verificar en directo vinculacion, sesion Ctrl y recepcion de frames Takion UDP/9296.
//! Nunca imprime credenciales, claves ni Account-ID.

use nitroplay_core::discovery::{scan_lan_with_targets, user_credential_from_regist_key, wakeup, ConsoleState, Generation};
use nitroplay_core::regist::{register, RegistRequest};
use nitroplay_core::session::{ConsoleBackend, PlayStationBackend, SessionConfig, SessionEvent};
use nitroplay_core::takion::StreamEvent;
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn hex_encode(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

fn config_file() -> PathBuf {
    PathBuf::from(r"D:\Proyectos\nitroplay-rust\nitroplay-data\config.txt")
}

fn read_kv() -> Vec<(String, String)> {
    std::fs::read_to_string(config_file())
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

fn save_kv(key: &str, val: &str) {
    let path = config_file();
    let mut rows: Vec<String> = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.split_once('=').map(|(k, _)| k.trim() != key).unwrap_or(false))
        .map(String::from)
        .collect();
    rows.push(format!("{key}={val}"));
    let _ = std::fs::write(path, rows.join("\n"));
}

fn find_saved(host_id: &str, ip: &str) -> Option<String> {
    let kvs = read_kv();
    let id_key = format!("console-id-{}", host_id.to_ascii_lowercase());
    if let Some((_, v)) = kvs.iter().find(|(k, _)| k == &id_key) {
        return Some(v.clone());
    }
    if let Some((_, v)) = kvs.iter().find(|(k, _)| k == &format!("console-{ip}")) {
        return Some(v.clone());
    }
    kvs.into_iter()
        .filter(|(k, _)| k.starts_with("console-"))
        .map(|(_, v)| v)
        .find(|v| v.split('|').nth(1).is_some_and(|m| m.trim().eq_ignore_ascii_case(host_id)))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let pin_arg = args.windows(2).find(|w| w[0] == "--pin").map(|w| w[1].clone());
    let wake_arg = args.iter().any(|a| a == "--wake");

    let saved_ips: Vec<IpAddr> = read_kv()
        .into_iter()
        .filter_map(|(k, _)| k.strip_prefix("console-").map(str::to_string))
        .filter(|rest| !rest.starts_with("id-"))
        .filter_map(|ip| ip.trim().parse::<IpAddr>().ok())
        .collect();

    println!("[1/4] Buscando consolas en LAN...");
    let list = scan_lan_with_targets(Duration::from_secs(3), &saved_ips);
    let Some(mut dev) = list.into_iter().next() else {
        eprintln!("No se detecto ninguna consola en LAN.");
        std::process::exit(1);
    };
    println!(
        "  Detectada: {} ({}) ip={} host_id={} estado={}",
        dev.console.name, dev.console.kind, dev.ip, dev.console.host_id, dev.console.state.protocol_code()
    );

    let kvs = read_kv();
    let account = kvs
        .iter()
        .find(|(k, _)| k == "account")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();

    let mut saved = find_saved(&dev.console.host_id, &dev.ip);

    if let Some(pin_s) = pin_arg {
        if let Ok(pin) = nitroplay_core::pin::parse_pin(&pin_s) {
            if !account.is_empty() {
                println!("[2/4] Intentando vincular con PIN proporcionado contra {}...", dev.ip);
                let req = RegistRequest {
                    console_ip: &dev.ip,
                    is_ps5: dev.console.kind.to_ascii_uppercase().contains("PS5"),
                    account_id_b64: &account,
                    pin,
                };
                match register(&req) {
                    Ok(c) => {
                        let mac_hex = hex_encode(&c.server_mac);
                        let v = format!(
                            "{}|{}|{}|{}|{}",
                            if dev.console.kind.to_ascii_uppercase().contains("PS5") { "ps5" } else { "ps4" },
                            mac_hex,
                            hex_encode(&c.rp_regist_key),
                            hex_encode(&c.rp_key),
                            c.rp_key_type
                        );
                        save_kv(&format!("console-{}", dev.ip), &v);
                        if !mac_hex.is_empty() {
                            save_kv(&format!("console-id-{}", mac_hex.to_ascii_lowercase()), &v);
                        }
                        println!("  Vinculacion OK (nickname={}, key_type={}).", c.nickname, c.rp_key_type);
                        saved = Some(v);
                    }
                    Err(e) => {
                        println!("  Registro con PIN no completado ({e:?}); usando clave previa si existe.");
                    }
                }
            }
        }
    }

    let Some(saved_rec) = saved else {
        eprintln!("No hay claves guardadas ni se pudo vincular.");
        std::process::exit(2);
    };

    let parts: Vec<&str> = saved_rec.split('|').collect();
    let is_ps5 = parts[0] == "ps5";
    let reg_b: [u8; 16] = hex_decode(parts[2]).unwrap().try_into().unwrap();
    let key_b: [u8; 16] = hex_decode(parts[3]).unwrap().try_into().unwrap();

    if wake_arg && dev.console.state == ConsoleState::Standby {
        println!("[2.5/4] Despertando consola {} (620 -> 200 Ok)...", dev.ip);
        let gen = if is_ps5 { Generation::Ps5 } else { Generation::Ps4 };
        let cred = user_credential_from_regist_key(&reg_b).expect("credencial wakeup valida");
        match wakeup(&dev.ip, gen, cred) {
            Ok(w) => {
                println!(
                    "  Wakeup resultado: {:?} -> {:?} ({})",
                    w.initial_state,
                    w.current_state,
                    w.current_state.protocol_code()
                );
                dev.console.state = w.current_state;
                std::thread::sleep(Duration::from_secs(2));
            }
            Err(e) => {
                eprintln!("  Error en WAKEUP: {e}");
            }
        }
    }

    let cfg = SessionConfig::new(&dev.ip, is_ps5, reg_b, key_b);

    println!("[3/4] Conectando sesion Ctrl (9295) con {}...", dev.ip);
    let sess = match PlayStationBackend.start_session(&cfg) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("  Error conectando sesion Ctrl: {e}");
            std::process::exit(3);
        }
    };
    let mut sid = sess.session_id.clone();
    println!("  Ctrl conectado. session_id_presente={} target={:?}", !sid.is_empty(), sess.target);

    if sid.is_empty() {
        let wait_t = Instant::now();
        while wait_t.elapsed() < Duration::from_secs(3) {
            if let Some(ev) = sess.recv_event_timeout(Duration::from_millis(200)) {
                println!("  Ctrl evento inicial: {ev:?}");
                if let SessionEvent::Connected { session_id, .. } = ev {
                    sid = session_id;
                    break;
                }
            }
        }
    }

    println!("[4/4] Iniciando Takion UDP/9296 (4s de captura)...");
    let mut stream = match sess.start_takion_stream(Some(&sid)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("  Error iniciando Takion: {e}");
            std::process::exit(4);
        }
    };

    let start = Instant::now();
    let mut frames = 0u32;
    let mut keyframes = 0u32;
    let mut audio_pkts = 0u32;
    while start.elapsed() < Duration::from_secs(4) {
        match stream.events.recv_timeout(Duration::from_millis(200)) {
            Ok(StreamEvent::Connecting(m)) => println!("  Takion: {m}"),
            Ok(StreamEvent::Connected { width, height, codec }) => {
                println!("  Takion CONECTADO: {width}x{height} codec={codec:?}");
            }
            Ok(StreamEvent::VideoConfig { width, height, codec, header_annex_b, .. }) => {
                println!("  VideoConfig: {width}x{height} {codec:?} header_bytes={}", header_annex_b.len());
            }
            Ok(StreamEvent::VideoFrame { frame_index, is_keyframe, annex_b }) => {
                frames += 1;
                if is_keyframe {
                    keyframes += 1;
                }
                if frames <= 3 || frames % 30 == 0 {
                    println!("  VideoFrame #{frame_index} idr={is_keyframe} bytes={}", annex_b.len());
                }
            }
            Ok(StreamEvent::AudioConfig(format)) => println!("Audio: {} Hz, {} canal(es)", format.sample_rate, format.channels),
            Ok(StreamEvent::AudioPacket(_)) => audio_pkts += 1,
            Ok(StreamEvent::DebugLog(msg)) => println!("  [DBG] {msg}"),
            Ok(StreamEvent::Error(e)) => {
                println!("  Takion ERROR: {e}");
                break;
            }
            Ok(StreamEvent::Disconnected(r)) => {
                println!("  Takion Disconnected: {r}");
                break;
            }
            Err(_) => {}
        }
    }
    stream.stop();
    println!("RESUMEN REAL PS5: frames_video={frames} (keyframes={keyframes}), paquetes_audio={audio_pkts}");
}
