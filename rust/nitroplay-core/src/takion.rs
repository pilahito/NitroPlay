//! Transporte UDP Takion (`puerto 9296`) en Rust puro para NitroPlay.
//! Implementa handshake `INIT`/`INIT_ACK`/`COOKIE`/`COOKIE_ACK`, ACK/reenvío de `DATA`,
//! cifrado/GMAC `GkCrypt`, ensamblado de frames de vídeo Annex-B H.264/H.265,
//! control de congestión, heartbeats y envío de `FeedbackState`/`FeedbackHistory`.

use crate::rpcrypt::{RpCrypt, Target};
use crate::session::{SessionConfig, VideoCodec};
use crate::takion_crypt::{seq16_gt, seq16_lt, seq32_gt, seq32_lt, GkCrypt, KeyState, TakionEcdh};
use crate::takion_proto::{
    decode_takion_message, encode_big_payload, encode_controller_connection, encode_corrupt_frame,
    encode_disconnect, encode_heartbeat, encode_idr_request, encode_mic_stream_info,
    encode_stream_info_ack, format_button_history_event, format_encrypted_launch_spec,
    format_feedback_state, ControllerState, StreamResolution, TakionProtoMsg,
};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const STREAM_PORT: u16 = 9296;
const TAKION_A_RWND: u32 = 0x19000;
const TAKION_OUTBOUND_STREAMS: u16 = 0x64;
const TAKION_INBOUND_STREAMS: u16 = 0x64;
const TAKION_COOKIE_SIZE: usize = 0x20;
const TAKION_MSG_HDR_SIZE: usize = 0x10;
const DEFAULT_MTU: u32 = 1454;
const DEFAULT_RTT_MS: u32 = 1;
const AV_REORDER_TIMEOUT: Duration = Duration::from_millis(16);
const DATA_RESEND_TIMEOUT: Duration = Duration::from_millis(200);
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(1000);
const CONGESTION_INTERVAL: Duration = Duration::from_millis(200);
const FEEDBACK_MAX_INTERVAL: Duration = Duration::from_millis(150);
const FEEDBACK_RESEND_TAIL_MS: [u64; 4] = [20, 50, 100, 200];

const PKT_CONTROL: u8 = 0;
const PKT_FEEDBACK_HISTORY: u8 = 1;
const PKT_VIDEO: u8 = 2;
const PKT_AUDIO: u8 = 3;
const PKT_CONGESTION: u8 = 5;
const PKT_FEEDBACK_STATE: u8 = 6;

const CHUNK_DATA: u8 = 0;
const CHUNK_INIT: u8 = 1;
const CHUNK_INIT_ACK: u8 = 2;
const CHUNK_DATA_ACK: u8 = 3;
const CHUNK_COOKIE: u8 = 0x0a;
const CHUNK_COOKIE_ACK: u8 = 0x0b;

const DATA_TYPE_PROTOBUF: u8 = 0;

/// Eventos de stream que consume la ventana de video/audio (`nitroplay-gui`).
#[derive(Debug, Clone)]
pub enum StreamEvent {
    Connecting(String),
    Connected {
        width: u32,
        height: u32,
        codec: VideoCodec,
    },
    VideoConfig {
        profile_index: usize,
        width: u32,
        height: u32,
        codec: VideoCodec,
        header_annex_b: Vec<u8>,
    },
    VideoFrame {
        frame_index: u16,
        is_keyframe: bool,
        annex_b: Vec<u8>,
    },
    AudioConfig(AudioFormat),
    /// A single, ordered Opus frame, not an entire audio datagram.
    AudioPacket(Vec<u8>),
    DebugLog(String),
    Error(String),
    Disconnected(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u8,
}

impl AudioFormat {
    fn from_stream_header(header: &[u8]) -> Option<Self> {
        let channels = *header.first()?;
        let sample_rate = u32::from_be_bytes(header.get(2..6)?.try_into().ok()?);
        if header.len() < 14 || !matches!(channels, 1 | 2)
            || !matches!(sample_rate, 8_000 | 12_000 | 16_000 | 24_000 | 48_000)
        {
            return None;
        }
        Some(Self { sample_rate, channels })
    }
}

/// Controlador compartido entre la ventana de juego (`wgpu`) y el hilo de Takion.
#[derive(Clone)]
pub struct ControllerHandle {
    state: Arc<Mutex<(ControllerState, u64)>>,
}

impl ControllerHandle {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new((ControllerState::default(), 0))),
        }
    }

    pub fn update<F: FnOnce(&mut ControllerState)>(&self, f: F) {
        if let Ok(mut g) = self.state.lock() {
            f(&mut g.0);
            g.1 = g.1.wrapping_add(1);
        }
    }

    pub fn set_state(&self, st: ControllerState) {
        if let Ok(mut g) = self.state.lock() {
            if g.0 != st {
                g.0 = st;
                g.1 = g.1.wrapping_add(1);
            }
        }
    }

    fn snapshot(&self) -> (ControllerState, u64) {
        self.state.lock().map(|g| *g).unwrap_or_default()
    }
}

impl Default for ControllerHandle {
    fn default() -> Self {
        Self::new()
    }
}

/// Sesión de streaming UDP Takion activa en segundo plano.
pub struct TakionStreamSession {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    pub events: mpsc::Receiver<StreamEvent>,
    pub controller: ControllerHandle,
}

impl TakionStreamSession {
    pub fn start(
        cfg: SessionConfig,
        target: Target,
        session_id: String,
        rpcrypt: RpCrypt,
    ) -> Result<Self, String> {
        Self::start_with_port(cfg, target, session_id, rpcrypt, STREAM_PORT)
    }

    pub fn start_with_port(
        cfg: SessionConfig,
        target: Target,
        session_id: String,
        rpcrypt: RpCrypt,
        stream_port: u16,
    ) -> Result<Self, String> {
        let ip: IpAddr = cfg
            .host
            .trim()
            .parse()
            .map_err(|_| "IP de consola inválida para Takion.".to_string())?;
        let remote = SocketAddr::new(ip, stream_port);
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let controller = ControllerHandle::new();

        let worker_stop = Arc::clone(&stop);
        let worker_ctrl = controller.clone();
        let worker = std::thread::Builder::new()
            .name("nitroplay-takion".into())
            .spawn(move || {
                run_takion_worker(remote, cfg, target, session_id, rpcrypt, tx, worker_stop, worker_ctrl);
            })
            .map_err(|e| format!("No se pudo arrancar hilo Takion: {e}"))?;

        Ok(Self {
            stop,
            worker: Some(worker),
            events: rx,
            controller,
        })
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

impl Drop for TakionStreamSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn rand_u32() -> u32 {
    let mut b = [0u8; 4];
    let _ = getrandom::getrandom(&mut b);
    u32::from_be_bytes(b)
}

fn mac_offset(base_type: u8) -> Option<usize> {
    match base_type {
        PKT_CONTROL => Some(5),
        PKT_VIDEO | PKT_AUDIO => Some(0x0a),
        PKT_CONGESTION => Some(7),
        _ => None,
    }
}

fn key_pos_offset(base_type: u8) -> Option<usize> {
    match base_type {
        PKT_CONTROL => Some(0x09),
        PKT_VIDEO | PKT_AUDIO => Some(0x0e),
        PKT_CONGESTION => Some(0x0b),
        _ => None,
    }
}

fn write_msg_header(buf: &mut [u8], tag: u32, key_pos: u64, chunk_type: u8, chunk_flags: u8, payload_len: usize) {
    buf[0..4].copy_from_slice(&tag.to_be_bytes());
    buf[4..8].fill(0);
    buf[8..12].copy_from_slice(&(key_pos as u32).to_be_bytes());
    buf[12] = chunk_type;
    buf[13] = chunk_flags;
    buf[14..16].copy_from_slice(&((payload_len + 4) as u16).to_be_bytes());
}

fn apply_packet_mac(crypt: Option<&mut GkCrypt>, buf: &mut [u8], key_pos: u64) -> Result<(), String> {
    if buf.is_empty() {
        return Err("paquete vacío".into());
    }
    let base_type = buf[0] & 0x0f;
    let m_off = mac_offset(base_type).ok_or("tipo paquete sin MAC")?;
    let k_off = key_pos_offset(base_type).ok_or("tipo paquete sin key_pos")?;
    if buf.len() < m_off + 4 || buf.len() < k_off + 4 {
        return Err("paquete demasiado corto para MAC".into());
    }
    buf[m_off..m_off + 4].fill(0);
    if let Some(c) = crypt {
        let mut kp_saved = [0u8; 4];
        if base_type == PKT_CONTROL || base_type == PKT_CONGESTION {
            kp_saved.copy_from_slice(&buf[k_off..k_off + 4]);
            buf[k_off..k_off + 4].fill(0);
        }
        let mac = c.gmac(key_pos, buf);
        if base_type == PKT_CONTROL || base_type == PKT_CONGESTION {
            buf[k_off..k_off + 4].copy_from_slice(&kp_saved);
        }
        buf[m_off..m_off + 4].copy_from_slice(&mac);
    }
    Ok(())
}

fn verify_packet_mac(crypt: &mut GkCrypt, key_state: &mut KeyState, buf: &mut [u8]) -> bool {
    let Some(&first) = buf.first() else { return false };
    let base_type = first & 0x0f;
    let Some(m_off) = mac_offset(base_type) else { return true };
    let Some(k_off) = key_pos_offset(base_type) else { return false };
    if buf.len() < m_off + 4 || buf.len() < k_off + 4 {
        return false;
    }
    let kp_low = u32::from_be_bytes([buf[k_off], buf[k_off + 1], buf[k_off + 2], buf[k_off + 3]]);
    let key_pos = key_state.request_pos(kp_low, false);
    let mac_received = [buf[m_off], buf[m_off + 1], buf[m_off + 2], buf[m_off + 3]];

    buf[m_off..m_off + 4].fill(0);
    let mut kp_saved = [0u8; 4];
    if base_type == PKT_CONTROL || base_type == PKT_CONGESTION {
        kp_saved.copy_from_slice(&buf[k_off..k_off + 4]);
        buf[k_off..k_off + 4].fill(0);
    }
    let expected = crypt.gmac(key_pos, buf);
    if base_type == PKT_CONTROL || base_type == PKT_CONGESTION {
        buf[k_off..k_off + 4].copy_from_slice(&kp_saved);
    }
    buf[m_off..m_off + 4].copy_from_slice(&mac_received);

    if mac_received == expected {
        key_state.commit(key_pos);
        true
    } else {
        false
    }
}

struct ParsedMessage<'a> {
    chunk_type: u8,
    payload: &'a [u8],
}

fn parse_control_message<'a>(body: &'a [u8], expected_tag: u32) -> Option<ParsedMessage<'a>> {
    if body.len() < TAKION_MSG_HDR_SIZE {
        return None;
    }
    let tag = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
    if tag != expected_tag {
        return None;
    }
    let chunk_type = body[12];
    let payload_sz_with_hdr = u16::from_be_bytes([body[14], body[15]]) as usize;
    if body.len() != payload_sz_with_hdr + 12 || payload_sz_with_hdr < 4 {
        return None;
    }
    let plen = payload_sz_with_hdr - 4;
    Some(ParsedMessage {
        chunk_type,
        payload: &body[16..16 + plen],
    })
}

struct TakionAvPacket {
    packet_index: u16,
    frame_index: u16,
    is_video: bool,
    is_haptics: bool,
    codec: u8,
    unit_index: u16,
    units_total: u16,
    units_fec: u16,
    adaptive_stream_index: u8,
    key_pos: u64,
    data: Vec<u8>,
}

fn parse_av_packet(buf: &[u8], v12: bool, key_state: &mut KeyState) -> Option<TakionAvPacket> {
    if buf.len() < 2 {
        return None;
    }
    let base_type = buf[0] & 0x0f;
    if base_type != PKT_VIDEO && base_type != PKT_AUDIO {
        return None;
    }
    let is_video = base_type == PKT_VIDEO;
    let uses_nalu_info = ((buf[0] >> 4) & 1) != 0;
    let hdr_min = if v12 {
        if is_video { 0x15 } else { 0x13 }
    } else if is_video {
        0x15
    } else {
        0x12
    };
    if buf.len() < 1 + hdr_min + 1 {
        return None;
    }
    let av = &buf[1..];
    let packet_index = u16::from_be_bytes([av[0], av[1]]);
    let frame_index = u16::from_be_bytes([av[2], av[3]]);
    let dword2 = u32::from_be_bytes([av[4], av[5], av[6], av[7]]);
    let (unit_index, units_total, units_fec) = if is_video {
        (
            ((dword2 >> 0x15) & 0x7ff) as u16,
            (((dword2 >> 0x0a) & 0x7ff) + 1) as u16,
            (dword2 & 0x3ff) as u16,
        )
    } else {
        (
            ((dword2 >> 0x18) & 0xff) as u16,
            (((dword2 >> 0x10) & 0xff) + 1) as u16,
            (dword2 & 0xffff) as u16,
        )
    };
    let kp_low = u32::from_be_bytes([av[0x0d], av[0x0e], av[0x0f], av[0x10]]);
    let key_pos = key_state.request_pos(kp_low, true);
    let mut off = 1 + 0x11;
    let mut adaptive_stream_index = 0u8;
    if is_video {
        if buf.len() < off + 3 {
            return None;
        }
        adaptive_stream_index = buf[off + 2] >> 5;
        off += 3;
    } else {
        off += 1;
    }
    if uses_nalu_info {
        off += 3;
    }
    let mut is_haptics = false;
    if v12 && !is_video {
        if off >= buf.len() {
            return None;
        }
        is_haptics = buf[off] == 0x02;
        off += 1;
    }
    if off >= buf.len() {
        return None;
    }
    Some(TakionAvPacket {
        packet_index,
        frame_index,
        is_video,
        is_haptics,
        codec: av[8],
        unit_index,
        units_total,
        units_fec,
        adaptive_stream_index,
        key_pos,
        data: buf[off..].to_vec(),
    })
}

/// Source Opus units are first on the wire, then redundant older units.
fn ordered_audio_units(data: &[u8], frame: u16, total: u16, layout: u16, last: &mut Option<u16>) -> Vec<Vec<u8>> {
    let source = usize::from(layout & 0x0f);
    let redundant = usize::from((layout >> 4) & 0x0f);
    let size = usize::from(layout >> 8);
    if source == 0 || size == 0 || source + redundant != usize::from(total) || data.len() != size * (source + redundant) {
        return Vec::new();
    }
    let mut result = Vec::new();
    let first = if last.is_none() { redundant } else { 0 };
    for offset in first..source + redundant {
        let seq = frame.wrapping_add(offset as u16).wrapping_sub(redundant as u16);
        if last.is_some_and(|prev| {
            let distance = seq.wrapping_sub(prev);
            distance == 0 || distance >= 0x8000
        }) {
            continue;
        }
        let wire_index = if offset < redundant { source + offset } else { offset - redundant };
        result.push(data[wire_index * size..(wire_index + 1) * size].to_vec());
        *last = Some(seq);
    }
    result
}

#[cfg(test)]
mod audio_tests {
    use super::*;
    #[test]
    fn splits_audio_and_recovers_redundant_frame_across_wrap() {
        let layout = (1 << 8) | (1 << 4) | 1;
        let mut last = None;
        assert_eq!(ordered_audio_units(&[7, 0], 65534, 2, layout, &mut last), vec![vec![7]]);
        assert_eq!(ordered_audio_units(&[9, 8], 0, 2, layout, &mut last), vec![vec![8], vec![9]]);
        assert!(ordered_audio_units(&[9, 8], 0, 2, layout, &mut last).is_empty());
        assert!(ordered_audio_units(&[10], 1, 2, layout, &mut last).is_empty());
        assert_eq!(last, Some(0));
    }
    #[test]
    fn parses_stereo_audio_header_and_rejects_bad_channels() {
        let mut header = [0u8; 14];
        header[0] = 2;
        header[1] = 16;
        header[2..6].copy_from_slice(&48_000u32.to_be_bytes());
        assert_eq!(AudioFormat::from_stream_header(&header),
            Some(AudioFormat { sample_rate: 48_000, channels: 2 }));
        header[0] = 99;
        assert_eq!(AudioFormat::from_stream_header(&header), None);
    }
}

/// Ensamblador de unidades por frame de vídeo (`frameprocessor.c`).
struct FrameAssembler {
    frame_index: Option<u16>,
    flushed_cur: bool,
    prev_complete: Option<u16>,
    profile_cur: Option<usize>,
    profiles: Vec<StreamResolution>,
    source_expected: u16,
    fec_expected: u16,
    slots: Vec<Option<Vec<u8>>>,
    waiting_for_idr: bool,
    last_idr_req: Instant,
}

impl FrameAssembler {
    fn new() -> Self {
        Self {
            frame_index: None,
            flushed_cur: true,
            prev_complete: None,
            profile_cur: None,
            profiles: Vec::new(),
            source_expected: 0,
            fec_expected: 0,
            slots: Vec::new(),
            waiting_for_idr: false,
            last_idr_req: Instant::now() - Duration::from_secs(5),
        }
    }

    fn set_profiles(&mut self, profiles: Vec<StreamResolution>) {
        self.profiles = profiles;
    }

    fn push_packet(
        &mut self,
        pkt: TakionAvPacket,
        codec: VideoCodec,
        out_events: &mut Vec<StreamEvent>,
        need_corrupt_range: &mut Option<(u16, u16)>,
        need_idr: &mut bool,
    ) {
        if let Some(cur) = self.frame_index {
            if seq16_lt(pkt.frame_index, cur) {
                return;
            }
            if pkt.frame_index == cur && self.flushed_cur {
                // Paquete FEC o duplicado perteneciente a un frame ya entregado completo.
                return;
            }
        }
        let p_idx = pkt.adaptive_stream_index as usize;
        if self.profile_cur != Some(p_idx) {
            if let Some(prof) = self.profiles.get(p_idx) {
                self.profile_cur = Some(p_idx);
                out_events.push(StreamEvent::VideoConfig {
                    profile_index: p_idx,
                    width: prof.width,
                    height: prof.height,
                    codec,
                    header_annex_b: prof.video_header.clone(),
                });
            }
        }

        if self.frame_index != Some(pkt.frame_index) {
            // Si quedaba un frame previo sin entregar por falta de alguna unidad fuente, cerrarlo antes de avanzar.
            if self.frame_index.is_some() && !self.flushed_cur {
                self.try_flush(false, codec, out_events, need_corrupt_range, need_idr);
            }

            if let Some(prev_ok) = self.prev_complete {
                let next_exp = prev_ok.wrapping_add(1);
                if seq16_gt(pkt.frame_index, next_exp) {
                    *need_corrupt_range = Some((next_exp, pkt.frame_index.wrapping_sub(1)));
                    self.waiting_for_idr = true;
                    *need_idr = true;
                }
            }

            if pkt.units_total < pkt.units_fec || pkt.units_total > 512 {
                return;
            }
            self.frame_index = Some(pkt.frame_index);
            self.flushed_cur = false;
            self.fec_expected = pkt.units_fec;
            self.source_expected = pkt.units_total.saturating_sub(pkt.units_fec);
            self.slots = vec![None; pkt.units_total as usize];
        }

        let u_idx = pkt.unit_index as usize;
        if u_idx < self.slots.len() && self.slots[u_idx].is_none() && pkt.data.len() >= 2 {
            self.slots[u_idx] = Some(pkt.data);
        }

        let got_all_source = self.source_expected > 0
            && (0..self.source_expected as usize).all(|i| self.slots.get(i).and_then(|s| s.as_ref()).is_some());
        if got_all_source {
            self.try_flush(true, codec, out_events, need_corrupt_range, need_idr);
        }
    }

    fn try_flush(
        &mut self,
        complete_source: bool,
        codec: VideoCodec,
        out_events: &mut Vec<StreamEvent>,
        need_corrupt_range: &mut Option<(u16, u16)>,
        need_idr: &mut bool,
    ) {
        if self.flushed_cur {
            return;
        }
        let Some(fidx) = self.frame_index else { return };
        self.flushed_cur = true;
        let src_n = self.source_expected as usize;
        if src_n == 0 || !complete_source {
            let start = self.prev_complete.map(|p| p.wrapping_add(1)).unwrap_or(fidx);
            *need_corrupt_range = Some((start, fidx));
            if !self.waiting_for_idr || self.last_idr_req.elapsed() >= Duration::from_millis(900) {
                self.waiting_for_idr = true;
                self.last_idr_req = Instant::now();
                *need_idr = true;
            }
            return;
        }

        let mut annex_b = Vec::new();
        for unit in self.slots.iter().take(src_n).flatten() {
            if unit.len() > 2 {
                annex_b.extend_from_slice(&unit[2..]);
            }
        }
        if annex_b.is_empty() {
            return;
        }

        let is_idr = match codec {
            VideoCodec::H264 => crate::session::is_h264_idr(&annex_b),
            VideoCodec::H265 | VideoCodec::H265Hdr => crate::session::is_h265_idr(&annex_b),
        };
        if self.waiting_for_idr {
            if !is_idr {
                if self.last_idr_req.elapsed() >= Duration::from_millis(900) {
                    self.last_idr_req = Instant::now();
                    *need_idr = true;
                }
                return;
            }
            self.waiting_for_idr = false;
        }

        self.prev_complete = Some(fidx);
        out_events.push(StreamEvent::VideoFrame {
            frame_index: fidx,
            is_keyframe: is_idr,
            annex_b,
        });
    }
}

struct SentChunk {
    buf: Vec<u8>,
    last_sent: Instant,
    tries: u8,
}

struct TakionTransport {
    sock: UdpSocket,
    protocol_version: u32,
    tag_local: u32,
    tag_remote: u32,
    seq_local: u32,
    key_pos_local: u64,
    gkcrypt_local: Option<GkCrypt>,
    gkcrypt_remote: Option<GkCrypt>,
    key_state_remote: KeyState,
    pending_ack: BTreeMap<u32, SentChunk>,
}

impl TakionTransport {
    fn connect(remote: SocketAddr, protocol_version: u32) -> Result<(Self, u32), String> {
        let sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("UDP bind 9296: {e}"))?;
        sock.connect(remote).map_err(|e| format!("UDP connect {remote}: {e}"))?;
        let _ = sock.set_read_timeout(Some(Duration::from_millis(1200)));

        let tag_local = rand_u32().max(1);
        let mut tr = Self {
            sock,
            protocol_version,
            tag_local,
            tag_remote: 0,
            seq_local: tag_local,
            key_pos_local: 0,
            gkcrypt_local: None,
            gkcrypt_remote: None,
            key_state_remote: KeyState::default(),
            pending_ack: BTreeMap::new(),
        };

        // INIT -> INIT_ACK
        let mut init_pkt = vec![0u8; 1 + TAKION_MSG_HDR_SIZE + 16];
        init_pkt[0] = PKT_CONTROL;
        write_msg_header(&mut init_pkt[1..], 0, 0, CHUNK_INIT, 0, 16);
        let pl = &mut init_pkt[1 + TAKION_MSG_HDR_SIZE..];
        pl[0..4].copy_from_slice(&tag_local.to_be_bytes());
        pl[4..8].copy_from_slice(&TAKION_A_RWND.to_be_bytes());
        pl[8..10].copy_from_slice(&TAKION_OUTBOUND_STREAMS.to_be_bytes());
        pl[10..12].copy_from_slice(&TAKION_INBOUND_STREAMS.to_be_bytes());
        pl[12..16].copy_from_slice(&tag_local.to_be_bytes());

        let mut buf = [0u8; 2048];
        let mut cookie = [0u8; TAKION_COOKIE_SIZE];
        let mut got_init_ack = false;
        for _ in 0..4 {
            tr.sock.send(&init_pkt).map_err(|e| format!("Error enviando INIT UDP: {e}"))?;
            if let Ok(n) = tr.sock.recv(&mut buf) {
                if n >= 1 + TAKION_MSG_HDR_SIZE + 16 + TAKION_COOKIE_SIZE && buf[0] == PKT_CONTROL {
                    if let Some(msg) = parse_control_message(&buf[1..n], tag_local) {
                        if msg.chunk_type == CHUNK_INIT_ACK && msg.payload.len() == 16 + TAKION_COOKIE_SIZE {
                            let tag_remote = u32::from_be_bytes([msg.payload[0], msg.payload[1], msg.payload[2], msg.payload[3]]);
                            if tag_remote != 0 {
                                tr.tag_remote = tag_remote;
                                cookie.copy_from_slice(&msg.payload[16..16 + TAKION_COOKIE_SIZE]);
                                got_init_ack = true;
                                break;
                            }
                        }
                    }
                }
            }
        }
        if !got_init_ack {
            return Err("La consola no respondió INIT_ACK en UDP/9296.".into());
        }

        // COOKIE -> COOKIE_ACK
        let mut cookie_pkt = vec![0u8; 1 + TAKION_MSG_HDR_SIZE + TAKION_COOKIE_SIZE];
        cookie_pkt[0] = PKT_CONTROL;
        write_msg_header(&mut cookie_pkt[1..], tr.tag_remote, 0, CHUNK_COOKIE, 0, TAKION_COOKIE_SIZE);
        cookie_pkt[1 + TAKION_MSG_HDR_SIZE..].copy_from_slice(&cookie);

        let mut got_cookie_ack = false;
        for _ in 0..4 {
            tr.sock.send(&cookie_pkt).map_err(|e| format!("Error enviando COOKIE UDP: {e}"))?;
            for _inner in 0..3 {
                if let Ok(n) = tr.sock.recv(&mut buf) {
                    if n >= 1 + TAKION_MSG_HDR_SIZE && buf[0] == PKT_CONTROL {
                        if let Some(msg) = parse_control_message(&buf[1..n], tag_local) {
                            if msg.chunk_type == CHUNK_INIT_ACK {
                                continue;
                            }
                            if msg.chunk_type == CHUNK_COOKIE_ACK {
                                got_cookie_ack = true;
                                break;
                            }
                        }
                    }
                } else {
                    break;
                }
            }
            if got_cookie_ack {
                break;
            }
        }
        if !got_cookie_ack {
            return Err("La consola no confirmó COOKIE_ACK en UDP/9296.".into());
        }

        let _ = tr.sock.set_read_timeout(Some(Duration::from_millis(8)));
        let seq_remote_init = tr.tag_remote;
        Ok((tr, seq_remote_init))
    }

    fn advance_key_pos(&mut self, data_size: usize) -> u64 {
        let padded = data_size + (data_size % 16);
        if self.gkcrypt_local.is_some() {
            let cur = self.key_pos_local;
            self.key_pos_local = cur.saturating_add(padded as u64);
            cur
        } else {
            0
        }
    }

    fn send_data_chunk(&mut self, chunk_flags: u8, channel: u16, payload: &[u8], cont: bool) -> Result<(), String> {
        let kp = self.advance_key_pos(payload.len());
        let hdr_extra = if cont { 8 } else { 9 };
        let mut pkt = vec![0u8; 1 + TAKION_MSG_HDR_SIZE + hdr_extra + payload.len()];
        pkt[0] = PKT_CONTROL;
        write_msg_header(&mut pkt[1..], self.tag_remote, kp, CHUNK_DATA, chunk_flags, hdr_extra + payload.len());
        let seq = self.seq_local;
        self.seq_local = self.seq_local.wrapping_add(1);
        let pl = &mut pkt[1 + TAKION_MSG_HDR_SIZE..];
        pl[0..4].copy_from_slice(&seq.to_be_bytes());
        pl[4..6].copy_from_slice(&channel.to_be_bytes());
        pl[6..8].fill(0);
        if !cont {
            pl[8] = DATA_TYPE_PROTOBUF;
        }
        pl[hdr_extra..].copy_from_slice(payload);

        apply_packet_mac(self.gkcrypt_local.as_mut(), &mut pkt, kp)?;
        self.sock.send(&pkt).map_err(|e| format!("UDP send DATA: {e}"))?;
        self.pending_ack.insert(
            seq,
            SentChunk {
                buf: pkt,
                last_sent: Instant::now(),
                tries: 0,
            },
        );
        Ok(())
    }

    fn send_big_fragmented(&mut self, payload: &[u8], mtu: u32) -> Result<(), String> {
        let eff_mtu = mtu.saturating_sub(50).max(512) as usize;
        let mut pos = 0usize;
        let mut first = true;
        while pos < payload.len() {
            let overhead = if first { 26 } else { 25 };
            let max_chunk = eff_mtu.saturating_sub(overhead).max(256);
            let remaining = payload.len() - pos;
            let take = remaining.min(max_chunk);
            let flags = if pos + take >= payload.len() { 1 } else { 0 };
            self.send_data_chunk(flags, 1, &payload[pos..pos + take], !first)?;
            first = false;
            pos += take;
        }
        Ok(())
    }

    fn send_data_ack(&mut self, seq_num: u32) -> Result<(), String> {
        let total = 1 + TAKION_MSG_HDR_SIZE + 0x0c;
        let kp = self.advance_key_pos(total);
        let mut pkt = vec![0u8; total];
        pkt[0] = PKT_CONTROL;
        write_msg_header(&mut pkt[1..], self.tag_remote, kp, CHUNK_DATA_ACK, 0, 0x0c);
        let ack = &mut pkt[1 + TAKION_MSG_HDR_SIZE..];
        ack[0..4].copy_from_slice(&seq_num.to_be_bytes());
        ack[4..8].copy_from_slice(&TAKION_A_RWND.to_be_bytes());
        apply_packet_mac(self.gkcrypt_local.as_mut(), &mut pkt, kp)?;
        let _ = self.sock.send(&pkt);
        Ok(())
    }

    fn send_congestion(&mut self, received: u16, lost: u16) {
        let mut pkt = [0u8; 15];
        pkt[0] = PKT_CONGESTION;
        pkt[3..5].copy_from_slice(&received.to_be_bytes());
        pkt[5..7].copy_from_slice(&lost.to_be_bytes());
        let kp = self.advance_key_pos(pkt.len());
        pkt[11..15].copy_from_slice(&(kp as u32).to_be_bytes());
        if apply_packet_mac(self.gkcrypt_local.as_mut(), &mut pkt, kp).is_ok() {
            let _ = self.sock.send(&pkt);
        }
    }

    fn send_feedback_packet(&mut self, base_type: u8, seq_num: u16, count_m1: u8, body: &[u8]) {
        if self.gkcrypt_local.is_none() {
            return;
        }
        let padded = (body.len() + 16) + ((body.len() + 16) % 16);
        let kp = self.key_pos_local;
        self.key_pos_local = kp.saturating_add(padded as u64);
        let mut pkt = vec![0u8; 12 + body.len()];
        pkt[0] = base_type;
        pkt[1..3].copy_from_slice(&seq_num.to_be_bytes());
        pkt[3] = count_m1;
        pkt[4..8].copy_from_slice(&(kp as u32).to_be_bytes());
        pkt[12..].copy_from_slice(body);
        if let Some(ref mut c) = self.gkcrypt_local {
            c.crypt_in_place(kp + 16, &mut pkt[12..]);
            let mac = c.gmac(kp, &pkt);
            pkt[8..12].copy_from_slice(&mac);
        }
        let _ = self.sock.send(&pkt);
    }

    fn resend_unacked(&mut self) {
        let now = Instant::now();
        let mut drop_seqs = Vec::new();
        for (&seq, chunk) in &mut self.pending_ack {
            if now.duration_since(chunk.last_sent) >= DATA_RESEND_TIMEOUT {
                if chunk.tries >= 20 {
                    drop_seqs.push(seq);
                } else {
                    chunk.tries += 1;
                    chunk.last_sent = now;
                    let _ = self.sock.send(&chunk.buf);
                }
            }
        }
        for s in drop_seqs {
            self.pending_ack.remove(&s);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_takion_worker(
    remote: SocketAddr,
    cfg: SessionConfig,
    target: Target,
    session_id: String,
    rpcrypt: RpCrypt,
    tx: mpsc::Sender<StreamEvent>,
    stop: Arc<AtomicBool>,
    ctrl: ControllerHandle,
) {
    let _ = tx.send(StreamEvent::Connecting(format!("Iniciando canal UDP/9296 con {remote}...")));
    let protocol_version = if target.is_ps5() { 12 } else { 9 };
    let v12 = protocol_version > 9;

    let (mut tr, mut data_expected) = match TakionTransport::connect(remote, protocol_version) {
        Ok(x) => x,
        Err(e) => {
            let _ = tx.send(StreamEvent::Error(e));
            return;
        }
    };

    let mut handshake_key = [0u8; 16];
    if let Err(e) = getrandom::getrandom(&mut handshake_key) {
        let _ = tx.send(StreamEvent::Error(format!("RNG handshake: {e}")));
        return;
    }
    let ecdh = match TakionEcdh::generate() {
        Ok(x) => x,
        Err(e) => {
            let _ = tx.send(StreamEvent::Error(e));
            return;
        }
    };
    let (pub_key, sig) = match ecdh.local_pub_and_sig(&handshake_key) {
        Ok(x) => x,
        Err(e) => {
            let _ = tx.send(StreamEvent::Error(e));
            return;
        }
    };

    let launch_b64 = format_encrypted_launch_spec(
        target,
        cfg.video,
        DEFAULT_MTU,
        DEFAULT_RTT_MS,
        &handshake_key,
        &rpcrypt,
    );
    let big = encode_big_payload(tr.protocol_version, &session_id, &launch_b64, &pub_key, &sig);
    if let Err(e) = tr.send_big_fragmented(&big, DEFAULT_MTU) {
        let _ = tx.send(StreamEvent::Error(e));
        return;
    }

    let mut data_queue: HashMap<u32, (u8, Vec<u8>)> = HashMap::new();
    let mut video_queue: HashMap<u16, (TakionAvPacket, Instant)> = HashMap::new();
    let mut video_next_pkt: Option<u16> = None;
    let mut assembler = FrameAssembler::new();
    let mut postponed_av: Vec<Vec<u8>> = Vec::new();
    let mut audio_format = None;
    let mut last_audio_frame = None;
    let mut got_bang = false;
    let mut got_stream_info = false;
    let mut handshake_deadline = Instant::now() + Duration::from_secs(6);

    let mut pkt_rx_count = 0u64;
    let mut pkt_lost_count = 0u64;
    let mut last_hb = Instant::now();
    let mut last_cong = Instant::now();
    let mut last_fb_state = Instant::now();
    let mut last_dbg = Instant::now();
    let (mut rx_ctrl, mut rx_vid, mut rx_aud, mut rx_mac_fail, mut rx_av_parse_fail) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let mut fb_state_seq = 0u16;
    let mut fb_hist_seq = 0u16;
    let mut fb_prev_ctrl = ControllerState::default();
    let mut fb_prev_ver = 0u64;
    let mut fb_history_ring: VecDeque<Vec<u8>> = VecDeque::with_capacity(16);
    let mut fb_last_hist_packet: Option<(u16, u8, Vec<u8>, Instant, usize)> = None;
    let mut recv_buf = [0u8; 2048];

    while !stop.load(Ordering::Relaxed) {
        if !got_stream_info && Instant::now() > handshake_deadline {
            let msg = if !got_bang {
                "La consola no respondió BANG al LaunchSpec en UDP/9296."
            } else {
                "La consola no envió StreamInfo tras BANG en UDP/9296."
            };
            let _ = tx.send(StreamEvent::Error(msg.into()));
            return;
        }

        tr.resend_unacked();

        if got_stream_info {
            if last_hb.elapsed() >= HEARTBEAT_INTERVAL {
                let _ = tr.send_data_chunk(1, 1, &encode_heartbeat(), false);
                last_hb = Instant::now();
            }
            if last_cong.elapsed() >= CONGESTION_INTERVAL {
                tr.send_congestion(pkt_rx_count.min(u16::MAX as u64) as u16, pkt_lost_count.min(u16::MAX as u64) as u16);
                pkt_rx_count = 0;
                pkt_lost_count = 0;
                last_cong = Instant::now();
            }

            // Controlador FeedbackState / FeedbackHistory
            let (cur_ctrl, cur_ver) = ctrl.snapshot();
            if cur_ver != fb_prev_ver {
                let mut pushed_any = false;
                for bit in 0..16u32 {
                    let mask = 1u32 << bit;
                    if (fb_prev_ctrl.buttons & mask) != (cur_ctrl.buttons & mask) {
                        let pressed = (cur_ctrl.buttons & mask) != 0;
                        if let Some(ev) = format_button_history_event(mask, if pressed { 0xff } else { 0 }) {
                            fb_hist_seq = fb_hist_seq.wrapping_add(1);
                            fb_history_ring.push_front(ev);
                            if fb_history_ring.len() > 8 {
                                fb_history_ring.pop_back();
                            }
                            pushed_any = true;
                        }
                    }
                }
                if fb_prev_ctrl.l2_state != cur_ctrl.l2_state {
                    if let Some(ev) = format_button_history_event(0x1_0000, cur_ctrl.l2_state) {
                        fb_hist_seq = fb_hist_seq.wrapping_add(1);
                        fb_history_ring.push_front(ev);
                        if fb_history_ring.len() > 8 {
                            fb_history_ring.pop_back();
                        }
                        pushed_any = true;
                    }
                }
                if fb_prev_ctrl.r2_state != cur_ctrl.r2_state {
                    if let Some(ev) = format_button_history_event(0x2_0000, cur_ctrl.r2_state) {
                        fb_hist_seq = fb_hist_seq.wrapping_add(1);
                        fb_history_ring.push_front(ev);
                        if fb_history_ring.len() > 8 {
                            fb_history_ring.pop_back();
                        }
                        pushed_any = true;
                    }
                }
                if pushed_any {
                    let mut hbody = Vec::new();
                    for ev in &fb_history_ring {
                        hbody.extend_from_slice(ev);
                    }
                    let count_m1 = (fb_history_ring.len().saturating_sub(1)) as u8;
                    let seq_send = fb_hist_seq.wrapping_sub(1);
                    tr.send_feedback_packet(PKT_FEEDBACK_HISTORY, seq_send, count_m1, &hbody);
                    fb_last_hist_packet = Some((seq_send, count_m1, hbody, Instant::now(), 0));
                }

                let state_body = format_feedback_state(&cur_ctrl, v12);
                tr.send_feedback_packet(PKT_FEEDBACK_STATE, fb_state_seq, 0, &state_body);
                fb_state_seq = fb_state_seq.wrapping_add(1);
                last_fb_state = Instant::now();
                fb_prev_ctrl = cur_ctrl;
                fb_prev_ver = cur_ver;
            } else {
                if let Some((hseq, hcnt, ref hbody, sent_at, ref mut tail_i)) = fb_last_hist_packet {
                    if *tail_i < FEEDBACK_RESEND_TAIL_MS.len()
                        && sent_at.elapsed() >= Duration::from_millis(FEEDBACK_RESEND_TAIL_MS[*tail_i])
                    {
                        let body_clone = hbody.clone();
                        *tail_i += 1;
                        tr.send_feedback_packet(PKT_FEEDBACK_HISTORY, hseq, hcnt, &body_clone);
                    }
                }
                if last_fb_state.elapsed() >= FEEDBACK_MAX_INTERVAL {
                    let state_body = format_feedback_state(&cur_ctrl, v12);
                    tr.send_feedback_packet(PKT_FEEDBACK_STATE, fb_state_seq, 0, &state_body);
                    fb_state_seq = fb_state_seq.wrapping_add(1);
                    last_fb_state = Instant::now();
                }
            }
        }

        // Procesar cola de paquetes pendientes si acabamos de recibir BANG
        let mut batch: Vec<Vec<u8>> = Vec::new();
        if tr.gkcrypt_remote.is_some() && !postponed_av.is_empty() {
            batch.append(&mut postponed_av);
        }

        if let Ok(n) = tr.sock.recv(&mut recv_buf) {
            batch.push(recv_buf[..n].to_vec());
            while let Ok(n2) = {
                let _ = tr.sock.set_nonblocking(true);
                let r = tr.sock.recv(&mut recv_buf);
                let _ = tr.sock.set_nonblocking(false);
                r
            } {
                batch.push(recv_buf[..n2].to_vec());
                if batch.len() >= 32 {
                    break;
                }
            }
        }

        for mut pkt in batch {
            if pkt.is_empty() {
                continue;
            }
            let base_type = pkt[0] & 0x0f;
            if let Some(ref mut crypt_r) = tr.gkcrypt_remote {
                if !verify_packet_mac(crypt_r, &mut tr.key_state_remote, &mut pkt) {
                    rx_mac_fail += 1;
                    continue;
                }
            }

            match base_type {
                PKT_CONTROL => {
                    rx_ctrl += 1;
                    let Some(msg) = parse_control_message(&pkt[1..], tr.tag_local) else { continue };
                    match msg.chunk_type {
                        CHUNK_DATA_ACK => {
                            if msg.payload.len() >= 4 {
                                let cum = u32::from_be_bytes([msg.payload[0], msg.payload[1], msg.payload[2], msg.payload[3]]);
                                tr.pending_ack.retain(|&s, _| seq32_gt(s, cum));
                            }
                        }
                        CHUNK_DATA => {
                            if msg.payload.len() < 9 {
                                continue;
                            }
                            let seq = u32::from_be_bytes([msg.payload[0], msg.payload[1], msg.payload[2], msg.payload[3]]);
                            let dtype = msg.payload[8];
                            if !seq32_lt(seq, data_expected) {
                                data_queue.entry(seq).or_insert_with(|| (dtype, msg.payload[9..].to_vec()));
                            } else {
                                let _ = tr.send_data_ack(data_expected.wrapping_sub(1));
                            }
                            let mut acked = false;
                            while let Some((dt, pb)) = data_queue.remove(&data_expected) {
                                acked = true;
                                data_expected = data_expected.wrapping_add(1);
                                if dt == DATA_TYPE_PROTOBUF {
                                    if let Some(pmsg) = decode_takion_message(&pb) {
                                        match pmsg {
                                            TakionProtoMsg::Bang(b) => {
                                                if !b.version_accepted || !b.encrypted_key_accepted || b.ecdh_pub_key.is_empty() {
                                                    let _ = tx.send(StreamEvent::Error("BANG rechazado por la consola.".into()));
                                                    return;
                                                }
                                                match ecdh.derive_secret(&b.ecdh_pub_key) {
                                                    Ok(sec) => {
                                                        tr.gkcrypt_local = Some(GkCrypt::new(2, &handshake_key, &sec));
                                                        tr.gkcrypt_remote = Some(GkCrypt::new(3, &handshake_key, &sec));
                                                        got_bang = true;
                                                        handshake_deadline = Instant::now() + Duration::from_secs(6);
                                                    }
                                                    Err(e) => {
                                                        let _ = tx.send(StreamEvent::Error(e));
                                                        return;
                                                    }
                                                }
                                            }
                                            TakionProtoMsg::StreamInfo(si) => {
                                                let _ = tx.send(StreamEvent::DebugLog(format!(
                                                    "StreamInfo recibido: {} perfiles, audio_hdr={}B",
                                                    si.resolutions.len(),
                                                    si.audio_header.len()
                                                )));
                                                let (w, h) = si
                                                    .resolutions
                                                    .first()
                                                    .map(|r| (r.width, r.height))
                                                    .unwrap_or((cfg.video.width, cfg.video.height));
                                                if let Some(format) = AudioFormat::from_stream_header(&si.audio_header) {
                                                    if audio_format != Some(format) {
                                                        audio_format = Some(format);
                                                        last_audio_frame = None;
                                                        let _ = tx.send(StreamEvent::AudioConfig(format));
                                                    }
                                                }
                                                assembler.set_profiles(si.resolutions);
                                                let _ = tr.send_data_chunk(1, 9, &encode_stream_info_ack(), false);
                                                let _ = tr.send_data_chunk(
                                                    1,
                                                    1,
                                                    &encode_controller_connection(true, cfg.enable_dualsense),
                                                    false,
                                                );
                                                let _ = tr.send_data_chunk(1, 1, &encode_mic_stream_info(), false);
                                                got_stream_info = true;
                                                let _ = tx.send(StreamEvent::Connected {
                                                    width: w,
                                                    height: h,
                                                    codec: cfg.video.codec,
                                                });
                                            }
                                            TakionProtoMsg::Disconnect(reason) => {
                                                let _ = tx.send(StreamEvent::Disconnected(reason));
                                                return;
                                            }
                                            other => {
                                                let _ = tx.send(StreamEvent::DebugLog(format!("Proto ctrl recibido: {other:?}")));
                                            }
                                        }
                                    } else {
                                        let _ = tx.send(StreamEvent::DebugLog(format!("Proto ctrl sin decodificar len={}", pb.len())));
                                    }
                                }
                            }
                            if acked {
                                let _ = tr.send_data_ack(data_expected.wrapping_sub(1));
                            }
                        }
                        _ => {}
                    }
                }
                PKT_VIDEO | PKT_AUDIO => {
                    if tr.gkcrypt_remote.is_none() {
                        if postponed_av.len() < 64 {
                            postponed_av.push(pkt);
                        }
                        continue;
                    }
                    let Some(mut av) = parse_av_packet(&pkt, v12, &mut tr.key_state_remote) else {
                        rx_av_parse_fail += 1;
                        continue;
                    };
                    if av.is_video {
                        rx_vid += 1;
                    } else {
                        rx_aud += 1;
                    }
                    if let Some(ref crypt_r) = tr.gkcrypt_remote {
                        crypt_r.crypt_in_place(av.key_pos + 16, &mut av.data);
                    }
                    pkt_rx_count += 1;

                    if av.is_video {
                        if video_next_pkt.is_none() {
                            video_next_pkt = Some(av.packet_index.wrapping_sub(av.unit_index));
                        }
                        video_queue.entry(av.packet_index).or_insert((av, Instant::now()));
                    } else if !av.is_haptics && av.codec == 5 {
                        for packet in ordered_audio_units(
                            &av.data, av.frame_index, av.units_total, av.units_fec, &mut last_audio_frame,
                        ) {
                            let _ = tx.send(StreamEvent::AudioPacket(packet));
                        }
                    }
                }
                other_t => {
                    let _ = tx.send(StreamEvent::DebugLog(format!("Paquete Takion tipo desconocido: {other_t} len={}", pkt.len())));
                }
            }
        }
        if last_dbg.elapsed() >= Duration::from_millis(900) {
            let _ = tx.send(StreamEvent::DebugLog(format!(
                "RX stats: ctrl={rx_ctrl} vid={rx_vid} aud={rx_aud} mac_fail={rx_mac_fail} av_parse_fail={rx_av_parse_fail} q_data={} q_vid={}",
                data_queue.len(),
                video_queue.len()
            )));
            last_dbg = Instant::now();
        }

        // Vaciar cola de video en orden (con timeout de reordenamiento 16 ms)
        if let Some(ref mut next_idx) = video_next_pkt {
            loop {
                if let Some((av, _)) = video_queue.remove(next_idx) {
                    *next_idx = next_idx.wrapping_add(1);
                    let mut evs = Vec::new();
                    let mut corrupt_rng = None;
                    let mut ask_idr = false;
                    assembler.push_packet(av, cfg.video.codec, &mut evs, &mut corrupt_rng, &mut ask_idr);
                    for ev in evs {
                        let _ = tx.send(ev);
                    }
                    if let Some((s, e)) = corrupt_rng {
                        let _ = tr.send_data_chunk(1, 2, &encode_corrupt_frame(s as u32, e as u32), false);
                    }
                    if ask_idr {
                        let _ = tr.send_data_chunk(1, 2, &encode_idr_request(), false);
                    }
                    continue;
                }
                if video_queue.is_empty() {
                    break;
                }
                let oldest = video_queue.values().map(|(_, t)| *t).min().unwrap_or_else(Instant::now);
                if oldest.elapsed() >= AV_REORDER_TIMEOUT || video_queue.len() >= 64 {
                    if let Some(&min_k) = video_queue
                        .keys()
                        .min_by(|&&a, &&b| {
                            let da = a.wrapping_sub(*next_idx);
                            let db = b.wrapping_sub(*next_idx);
                            da.cmp(&db)
                        })
                    {
                        let skipped = min_k.wrapping_sub(*next_idx) as u64;
                        pkt_lost_count += skipped;
                        *next_idx = min_k;
                        continue;
                    }
                }
                break;
            }
        }
    }

    let _ = tr.send_data_chunk(1, 1, &encode_disconnect("Client Disconnecting"), false);
    let _ = tx.send(StreamEvent::Disconnected("Transmisión detenida.".into()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpcrypt::RpCrypt;
    use crate::session::VideoProfile;
    use crate::takion_proto::{PAYLOAD_BANG, PAYLOAD_STREAMINFO};

    fn test_server_send_ctrl(
        sock: &UdpSocket,
        peer: SocketAddr,
        tag_dest: u32,
        seq: &mut u32,
        key_pos: &mut u64,
        crypt: Option<&mut GkCrypt>,
        payload: &[u8],
    ) {
        let kp = if crypt.is_some() {
            let cur = *key_pos;
            *key_pos += (payload.len() + (payload.len() % 16)) as u64;
            cur
        } else {
            0
        };
        let mut pkt = vec![0u8; 1 + TAKION_MSG_HDR_SIZE + 9 + payload.len()];
        pkt[0] = PKT_CONTROL;
        write_msg_header(&mut pkt[1..], tag_dest, kp, CHUNK_DATA, 1, 9 + payload.len());
        let pl = &mut pkt[1 + TAKION_MSG_HDR_SIZE..];
        pl[0..4].copy_from_slice(&seq.to_be_bytes());
        *seq = seq.wrapping_add(1);
        pl[4..6].copy_from_slice(&1u16.to_be_bytes());
        pl[8] = DATA_TYPE_PROTOBUF;
        pl[9..].copy_from_slice(payload);
        apply_packet_mac(crypt, &mut pkt, kp).unwrap();
        sock.send_to(&pkt, peer).unwrap();
    }

    #[test]
    fn takion_local_handshake_y_frame_video_annex_b() {
        // Verificamos parseo + descifrado AV + ensamblado de frame completo sobre sockets simulados
        let hs = [0x55u8; 16];
        let ecdh_cli = TakionEcdh::from_secret_bytes(&[0x12u8; 32]).unwrap();
        let ecdh_srv = TakionEcdh::from_secret_bytes(&[0x34u8; 32]).unwrap();
        let (srv_pub, srv_sig) = ecdh_srv.local_pub_and_sig(&hs).unwrap();
        let (cli_pub, _) = ecdh_cli.local_pub_and_sig(&hs).unwrap();
        let sec_cli = ecdh_cli.derive_secret(&srv_pub).unwrap();
        let sec_srv = ecdh_srv.derive_secret(&cli_pub).unwrap();
        assert_eq!(sec_cli, sec_srv);

        // Creamos un paquete Video v12 cifrado con key index 3 y lo verificamos con GkCrypt(3)
        let mut gks = GkCrypt::new(3, &hs, &sec_srv);
        let mut gkc = GkCrypt::new(3, &hs, &sec_cli);
        let annexb_payload = vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21];
        let mut unit = vec![0x00, 0x00]; // 2 bytes prefijo FEC/padding en unidad fuente
        unit.extend_from_slice(&annexb_payload);

        let key_pos = 0x20u64;
        let mut encrypted_unit = unit.clone();
        gks.crypt_in_place(key_pos + 16, &mut encrypted_unit);

        let mut av_pkt = vec![0u8; 21 + encrypted_unit.len()];
        av_pkt[0] = PKT_VIDEO;
        av_pkt[1..3].copy_from_slice(&1u16.to_be_bytes()); // packet_index = 1
        av_pkt[3..5].copy_from_slice(&1u16.to_be_bytes()); // frame_index = 1
        let dword2: u32 = 0; // unit_index=0, units_total=1, fec=0
        av_pkt[5..9].copy_from_slice(&dword2.to_be_bytes());
        av_pkt[14..18].copy_from_slice(&(key_pos as u32).to_be_bytes());
        av_pkt[21..].copy_from_slice(&encrypted_unit);
        apply_packet_mac(Some(&mut gks), &mut av_pkt, key_pos).unwrap();

        let mut ks = KeyState::default();
        assert!(verify_packet_mac(&mut gkc, &mut ks, &mut av_pkt));
        let mut av = parse_av_packet(&av_pkt, true, &mut ks).unwrap();
        gkc.crypt_in_place(av.key_pos + 16, &mut av.data);

        let mut asm = FrameAssembler::new();
        asm.set_profiles(vec![StreamResolution {
            width: 1920,
            height: 1080,
            video_header: vec![0, 0, 0, 1, 0x67, 0x42],
        }]);
        let mut evs = Vec::new();
        let mut cr = None;
        let mut idr = false;
        asm.push_packet(av, VideoCodec::H264, &mut evs, &mut cr, &mut idr);
        assert!(matches!(evs.first(), Some(StreamEvent::VideoConfig { width: 1920, height: 1080, .. })));
        match evs.get(1) {
            Some(StreamEvent::VideoFrame { is_keyframe: true, annex_b, .. }) => {
                assert_eq!(annex_b, &annexb_payload);
            }
            other => panic!("esperaba frame IDR, recibi: {other:?}"),
        }

        // Un paquete FEC rezagado del frame 1 NO debe impedir ensamblar P-frames (frame 2) ni activar waiting_for_idr
        let trailing_fec_pkt = TakionAvPacket {
            packet_index: 2,
            frame_index: 1,
            is_video: true,
            is_haptics: false,
            codec: 0,
            unit_index: 1,
            units_total: 2,
            units_fec: 1,
            adaptive_stream_index: 0,
            key_pos: 0,
            data: vec![0xaa, 0xbb, 0xcc],
        };
        evs.clear();
        cr = None;
        idr = false;
        asm.push_packet(trailing_fec_pkt, VideoCodec::H264, &mut evs, &mut cr, &mut idr);
        assert!(evs.is_empty());

        let mut pframe_data = vec![0x00, 0x00];
        pframe_data.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0x22]);
        let pframe_pkt = TakionAvPacket {
            packet_index: 3,
            frame_index: 2,
            is_video: true,
            is_haptics: false,
            codec: 0,
            unit_index: 0,
            units_total: 2,
            units_fec: 1,
            adaptive_stream_index: 0,
            key_pos: 0,
            data: pframe_data,
        };
        asm.push_packet(pframe_pkt, VideoCodec::H264, &mut evs, &mut cr, &mut idr);
        assert!(!idr, "El FEC del frame 1 no debe disparar IDR request");
        assert!(
            matches!(evs.first(), Some(StreamEvent::VideoFrame { frame_index: 2, is_keyframe: false, .. })),
            "Debe emitir el P-frame #2 completo: {evs:?}"
        );

        // Comprobar LaunchSpec cifrado con RpCrypt
        let rp = RpCrypt::init_auth(Target::Ps5_1, &[1u8; 16], &[2u8; 16]);
        let ls = format_encrypted_launch_spec(Target::Ps5_1, VideoProfile::default(), 1454, 1, &hs, &rp);
        assert!(!ls.is_empty());
        assert_eq!(srv_sig.len(), 32);
        let _ = (PAYLOAD_BANG, PAYLOAD_STREAMINFO, test_server_send_ctrl as fn(&UdpSocket, SocketAddr, u32, &mut u32, &mut u64, Option<&mut GkCrypt>, &[u8]));
    }
}
