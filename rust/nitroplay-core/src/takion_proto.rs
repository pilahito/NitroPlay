//! Codificador/decodificador Protobuf (`takion.proto`), `LaunchSpec` y `Feedback` en Rust puro.
//! Zero `protoc` y zero dependencias C. Basado en `lib/protobuf/takion.proto` y `lib/src/{launchspec,feedback}.c`.

use crate::regist_payload::base64_encode;
use crate::rpcrypt::{RpCrypt, Target};
use crate::session::{VideoCodec, VideoProfile};
use crate::takion_crypt::rpcrypt_keystream_xor_zero;

pub const PAYLOAD_BIG: u32 = 0;
pub const PAYLOAD_BANG: u32 = 1;
pub const PAYLOAD_INFO: u32 = 2;
pub const PAYLOAD_HEARTBEAT: u32 = 3;
pub const PAYLOAD_PACKETLOSS: u32 = 4;
pub const PAYLOAD_CORRUPTFRAME: u32 = 5;
pub const PAYLOAD_DISCONNECT: u32 = 8;
pub const PAYLOAD_SENKUSHA: u32 = 12;
pub const PAYLOAD_STREAMINFO: u32 = 13;
pub const PAYLOAD_STREAMINFOACK: u32 = 14;
pub const PAYLOAD_CONNECTIONQUALITY: u32 = 16;
pub const PAYLOAD_CONTROLLERCONNECTION: u32 = 21;
pub const PAYLOAD_IDRREQUEST: u32 = 25;
pub const PAYLOAD_TAKIONPROTOCOLREQUEST: u32 = 31;
pub const PAYLOAD_TAKIONPROTOCOLREQUESTACK: u32 = 32;

pub const CONTROLLER_DUALSHOCK4: u32 = 2;
pub const CONTROLLER_DUALSENSE: u32 = 6;

// --- Primitivas Protobuf wire format ---

#[inline]
fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

#[inline]
fn put_tag(out: &mut Vec<u8>, field: u32, wire_type: u8) {
    put_varint(out, ((field as u64) << 3) | (wire_type as u64));
}

#[inline]
fn put_varint_field(out: &mut Vec<u8>, field: u32, v: u64) {
    put_tag(out, field, 0);
    put_varint(out, v);
}

#[inline]
fn put_bytes_field(out: &mut Vec<u8>, field: u32, data: &[u8]) {
    put_tag(out, field, 2);
    put_varint(out, data.len() as u64);
    out.extend_from_slice(data);
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut res = 0u64;
    let mut shift = 0u32;
    while *pos < buf.len() {
        let b = buf[*pos];
        *pos += 1;
        res |= ((b & 0x7f) as u64) << shift;
        if (b & 0x80) == 0 {
            return Some(res);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

fn skip_field(buf: &[u8], pos: &mut usize, wire_type: u8) -> Option<()> {
    match wire_type {
        0 => {
            read_varint(buf, pos)?;
        }
        1 => {
            *pos = pos.checked_add(8)?;
            if *pos > buf.len() {
                return None;
            }
        }
        2 => {
            let len = read_varint(buf, pos)? as usize;
            *pos = pos.checked_add(len)?;
            if *pos > buf.len() {
                return None;
            }
        }
        5 => {
            *pos = pos.checked_add(4)?;
            if *pos > buf.len() {
                return None;
            }
        }
        _ => return None,
    }
    Some(())
}

fn read_bytes<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let len = read_varint(buf, pos)? as usize;
    let end = pos.checked_add(len)?;
    if end > buf.len() {
        return None;
    }
    let slice = &buf[*pos..end];
    *pos = end;
    Some(slice)
}

// --- Mensajes decodificados de Takion ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BangPayload {
    pub server_version: u32,
    pub token: u32,
    pub encrypted_key_accepted: bool,
    pub version_accepted: bool,
    pub session_key: String,
    pub server_version_string: String,
    pub ecdh_pub_key: Vec<u8>,
    pub ecdh_sig: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamResolution {
    pub width: u32,
    pub height: u32,
    pub video_header: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamInfoPayload {
    pub resolutions: Vec<StreamResolution>,
    pub audio_header: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SenkushaIncoming {
    pub command: u32,
    pub echo_state: Option<bool>,
    pub client_mtu_down: Option<u32>,
    pub client_mtu_state: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TakionProtoMsg {
    Bang(BangPayload),
    StreamInfo(StreamInfoPayload),
    StreamInfoAck,
    Disconnect(String),
    Heartbeat,
    CorruptFrame { start: u32, end: u32 },
    ConnectionQuality { target_bitrate: u32, rtt: u32 },
    Senkusha(SenkushaIncoming),
    Other(u32),
}

pub fn decode_takion_message(buf: &[u8]) -> Option<TakionProtoMsg> {
    let mut pos = 0usize;
    let mut msg_type: Option<u32> = None;
    let mut bang_raw: Option<&[u8]> = None;
    let mut stream_info_raw: Option<&[u8]> = None;
    let mut disconnect_raw: Option<&[u8]> = None;
    let mut senkusha_raw: Option<&[u8]> = None;
    let mut corrupt_raw: Option<&[u8]> = None;

    while pos < buf.len() {
        let key = read_varint(buf, &mut pos)?;
        let field = (key >> 3) as u32;
        let wire = (key & 7) as u8;
        match (field, wire) {
            (1, 0) => msg_type = Some(read_varint(buf, &mut pos)? as u32),
            (3, 2) => bang_raw = Some(read_bytes(buf, &mut pos)?),
            (6, 2) => corrupt_raw = Some(read_bytes(buf, &mut pos)?),
            (10, 2) => disconnect_raw = Some(read_bytes(buf, &mut pos)?),
            (14, 2) => senkusha_raw = Some(read_bytes(buf, &mut pos)?),
            (15, 2) => stream_info_raw = Some(read_bytes(buf, &mut pos)?),
            _ => skip_field(buf, &mut pos, wire)?,
        }
    }

    let t = msg_type?;
    match t {
        PAYLOAD_BANG => Some(TakionProtoMsg::Bang(decode_bang(bang_raw?)?)),
        PAYLOAD_STREAMINFO => Some(TakionProtoMsg::StreamInfo(decode_stream_info(stream_info_raw?)?)),
        PAYLOAD_STREAMINFOACK => Some(TakionProtoMsg::StreamInfoAck),
        PAYLOAD_HEARTBEAT => Some(TakionProtoMsg::Heartbeat),
        PAYLOAD_DISCONNECT => {
            let reason = disconnect_raw.and_then(decode_disconnect).unwrap_or_default();
            Some(TakionProtoMsg::Disconnect(reason))
        }
        PAYLOAD_CORRUPTFRAME => {
            let (s, e) = corrupt_raw.and_then(decode_corrupt).unwrap_or((0, 0));
            Some(TakionProtoMsg::CorruptFrame { start: s, end: e })
        }
        PAYLOAD_SENKUSHA => {
            let s = senkusha_raw.and_then(decode_senkusha).unwrap_or_default();
            Some(TakionProtoMsg::Senkusha(s))
        }
        other => Some(TakionProtoMsg::Other(other)),
    }
}

fn decode_bang(buf: &[u8]) -> Option<BangPayload> {
    let mut p = BangPayload::default();
    let mut pos = 0usize;
    while pos < buf.len() {
        let key = read_varint(buf, &mut pos)?;
        let field = (key >> 3) as u32;
        let wire = (key & 7) as u8;
        match (field, wire) {
            (1, 0) => p.server_version = read_varint(buf, &mut pos)? as u32,
            (2, 0) => p.token = read_varint(buf, &mut pos)? as u32,
            (3, 0) => p.encrypted_key_accepted = read_varint(buf, &mut pos)? != 0,
            (4, 0) => p.version_accepted = read_varint(buf, &mut pos)? != 0,
            (5, 2) => p.session_key = String::from_utf8_lossy(read_bytes(buf, &mut pos)?).into_owned(),
            (7, 2) => p.server_version_string = String::from_utf8_lossy(read_bytes(buf, &mut pos)?).into_owned(),
            (8, 2) => p.ecdh_pub_key = read_bytes(buf, &mut pos)?.to_vec(),
            (9, 2) => p.ecdh_sig = read_bytes(buf, &mut pos)?.to_vec(),
            _ => skip_field(buf, &mut pos, wire)?,
        }
    }
    Some(p)
}

fn decode_resolution(buf: &[u8]) -> Option<StreamResolution> {
    let mut r = StreamResolution::default();
    let mut pos = 0usize;
    while pos < buf.len() {
        let key = read_varint(buf, &mut pos)?;
        let field = (key >> 3) as u32;
        let wire = (key & 7) as u8;
        match (field, wire) {
            (1, 0) => r.width = read_varint(buf, &mut pos)? as u32,
            (2, 0) => r.height = read_varint(buf, &mut pos)? as u32,
            (3, 2) => r.video_header = read_bytes(buf, &mut pos)?.to_vec(),
            _ => skip_field(buf, &mut pos, wire)?,
        }
    }
    Some(r)
}

fn decode_stream_info(buf: &[u8]) -> Option<StreamInfoPayload> {
    let mut si = StreamInfoPayload::default();
    let mut pos = 0usize;
    while pos < buf.len() {
        let key = read_varint(buf, &mut pos)?;
        let field = (key >> 3) as u32;
        let wire = (key & 7) as u8;
        match (field, wire) {
            (1, 2) => {
                let raw = read_bytes(buf, &mut pos)?;
                if let Some(res) = decode_resolution(raw) {
                    si.resolutions.push(res);
                }
            }
            (2, 2) => si.audio_header = read_bytes(buf, &mut pos)?.to_vec(),
            _ => skip_field(buf, &mut pos, wire)?,
        }
    }
    Some(si)
}

fn decode_disconnect(buf: &[u8]) -> Option<String> {
    let mut pos = 0usize;
    while pos < buf.len() {
        let key = read_varint(buf, &mut pos)?;
        let field = (key >> 3) as u32;
        let wire = (key & 7) as u8;
        match (field, wire) {
            (1, 2) => return Some(String::from_utf8_lossy(read_bytes(buf, &mut pos)?).into_owned()),
            _ => skip_field(buf, &mut pos, wire)?,
        }
    }
    Some(String::new())
}

fn decode_corrupt(buf: &[u8]) -> Option<(u32, u32)> {
    let (mut s, mut e) = (0u32, 0u32);
    let mut pos = 0usize;
    while pos < buf.len() {
        let key = read_varint(buf, &mut pos)?;
        let field = (key >> 3) as u32;
        let wire = (key & 7) as u8;
        match (field, wire) {
            (1, 0) => s = read_varint(buf, &mut pos)? as u32,
            (2, 0) => e = read_varint(buf, &mut pos)? as u32,
            _ => skip_field(buf, &mut pos, wire)?,
        }
    }
    Some((s, e))
}

fn decode_senkusha(buf: &[u8]) -> Option<SenkushaIncoming> {
    let mut s = SenkushaIncoming::default();
    let mut pos = 0usize;
    while pos < buf.len() {
        let key = read_varint(buf, &mut pos)?;
        let field = (key >> 3) as u32;
        let wire = (key & 7) as u8;
        match (field, wire) {
            (1, 0) => s.command = read_varint(buf, &mut pos)? as u32,
            (2, 2) => {
                let raw = read_bytes(buf, &mut pos)?;
                let mut p = 0;
                while p < raw.len() {
                    let k = read_varint(raw, &mut p)?;
                    if (k >> 3) == 1 && (k & 7) == 0 {
                        s.echo_state = Some(read_varint(raw, &mut p)? != 0);
                    } else {
                        skip_field(raw, &mut p, (k & 7) as u8)?;
                    }
                }
            }
            (5, 2) => {
                let raw = read_bytes(buf, &mut pos)?;
                let mut p = 0;
                while p < raw.len() {
                    let k = read_varint(raw, &mut p)?;
                    match ((k >> 3) as u32, (k & 7) as u8) {
                        (3, 0) => s.client_mtu_state = Some(read_varint(raw, &mut p)? != 0),
                        (4, 0) => s.client_mtu_down = Some(read_varint(raw, &mut p)? as u32),
                        (_, w) => skip_field(raw, &mut p, w)?,
                    }
                }
            }
            _ => skip_field(buf, &mut pos, wire)?,
        }
    }
    Some(s)
}

// --- Encoders Takion ---

pub fn encode_big_payload(
    client_version: u32,
    session_key: &str,
    launch_spec_b64: &str,
    ecdh_pub_key: &[u8],
    ecdh_sig: &[u8],
) -> Vec<u8> {
    let mut sub = Vec::with_capacity(session_key.len() + launch_spec_b64.len() + 140);
    put_varint_field(&mut sub, 1, client_version as u64);
    put_bytes_field(&mut sub, 2, session_key.as_bytes());
    put_bytes_field(&mut sub, 3, launch_spec_b64.as_bytes());
    put_bytes_field(&mut sub, 4, &[0u8; 4]);
    if !ecdh_pub_key.is_empty() {
        put_bytes_field(&mut sub, 5, ecdh_pub_key);
    }
    if !ecdh_sig.is_empty() {
        put_bytes_field(&mut sub, 6, ecdh_sig);
    }

    let mut out = Vec::with_capacity(sub.len() + 8);
    put_varint_field(&mut out, 1, PAYLOAD_BIG as u64);
    put_bytes_field(&mut out, 2, &sub);
    out
}

pub fn encode_stream_info_ack() -> Vec<u8> {
    let mut out = Vec::with_capacity(4);
    put_varint_field(&mut out, 1, PAYLOAD_STREAMINFOACK as u64);
    out
}

pub fn encode_controller_connection(connected: bool, dualsense: bool) -> Vec<u8> {
    let mut sub = Vec::with_capacity(8);
    put_varint_field(&mut sub, 2, if connected { 1 } else { 0 });
    put_varint_field(
        &mut sub,
        3,
        if dualsense { CONTROLLER_DUALSENSE } else { CONTROLLER_DUALSHOCK4 } as u64,
    );
    let mut out = Vec::with_capacity(14);
    put_varint_field(&mut out, 1, PAYLOAD_CONTROLLERCONNECTION as u64);
    put_bytes_field(&mut out, 22, &sub);
    out
}

pub fn encode_mic_stream_info() -> Vec<u8> {
    // chiaki_audio_header_set(&h, 16, 1, 48000, 480) + chiaki_audio_header_save (lib/src/audio.c):
    // [0]=bits(16), [1]=channels(1), [2..6]=rate BE(48000), [6..10]=frame_size BE(480), [10..14]=1 BE
    let mut hdr = [0u8; 14];
    hdr[0] = 16;
    hdr[1] = 1;
    hdr[2..6].copy_from_slice(&48000u32.to_be_bytes());
    hdr[6..10].copy_from_slice(&480u32.to_be_bytes());
    hdr[10..14].copy_from_slice(&1u32.to_be_bytes());

    let mut sub = Vec::with_capacity(18);
    put_bytes_field(&mut sub, 2, &hdr);

    let mut out = Vec::with_capacity(26);
    put_varint_field(&mut out, 1, PAYLOAD_STREAMINFO as u64);
    put_bytes_field(&mut out, 15, &sub);
    out
}

pub fn encode_heartbeat() -> Vec<u8> {
    let mut out = Vec::with_capacity(4);
    put_varint_field(&mut out, 1, PAYLOAD_HEARTBEAT as u64);
    out
}

pub fn encode_disconnect(reason: &str) -> Vec<u8> {
    let mut sub = Vec::with_capacity(reason.len() + 4);
    put_bytes_field(&mut sub, 1, reason.as_bytes());
    let mut out = Vec::with_capacity(sub.len() + 8);
    put_varint_field(&mut out, 1, PAYLOAD_DISCONNECT as u64);
    put_bytes_field(&mut out, 10, &sub);
    out
}

pub fn encode_corrupt_frame(start: u32, end: u32) -> Vec<u8> {
    let mut sub = Vec::with_capacity(12);
    put_varint_field(&mut sub, 1, start as u64);
    put_varint_field(&mut sub, 2, end as u64);
    let mut out = Vec::with_capacity(18);
    put_varint_field(&mut out, 1, PAYLOAD_CORRUPTFRAME as u64);
    put_bytes_field(&mut out, 6, &sub);
    out
}

pub fn encode_idr_request() -> Vec<u8> {
    let mut out = Vec::with_capacity(4);
    put_varint_field(&mut out, 1, PAYLOAD_IDRREQUEST as u64);
    out
}

/// Formatea `LaunchSpec` identico a `lib/src/launchspec.c`, lo cifra con `RpCrypt` contador 0 y lo devuelve en base64.
pub fn format_encrypted_launch_spec(
    target: Target,
    video: VideoProfile,
    mtu: u32,
    rtt_ms: u32,
    handshake_key: &[u8; 16],
    rpcrypt: &RpCrypt,
) -> String {
    let handshake_b64 = base64_encode(handshake_key);
    let (extra_game, extra_codec, extra_hdr) = if target.is_ps5() {
        let codec_str = match video.codec {
            VideoCodec::H264 => "\"videoCodec\":\"avc\",",
            VideoCodec::H265 | VideoCodec::H265Hdr => "\"videoCodec\":\"hevc\",",
        };
        let hdr_str = match video.codec {
            VideoCodec::H265Hdr => "\"dynamicRange\":\"HDR\",",
            _ => "\"dynamicRange\":\"SDR\",",
        };
        (",\"adaptiveStreamMode\": \"resize\"", codec_str, hdr_str)
    } else {
        ("", "", "")
    };

    let json = format!(
        "{{\"sessionId\":\"sessionId4321\",\"streamResolutions\":[{{\"resolution\":{{\"width\":{},\"height\":{}}},\"maxFps\":{},\"score\":10}}],\"network\":{{\"bwKbpsSent\":{},\"bwLoss\":0.001000,\"mtu\":{mtu},\"rtt\":{rtt_ms},\"ports\":[53,2053]}},\"slotId\":1,\"appSpecification\":{{\"minFps\":30,\"minBandwidth\":0,\"extTitleId\":\"ps3\",\"version\":1,\"timeLimit\":1,\"startTimeout\":100,\"afkTimeout\":100,\"afkTimeoutDisconnect\":100}},\"konan\":{{\"ps3AccessToken\":\"accessToken\",\"ps3RefreshToken\":\"refreshToken\"}},\"requestGameSpecification\":{{\"model\":\"bravia_tv\",\"platform\":\"android\",\"audioChannels\":\"5.1\",\"language\":\"sp\",\"acceptButton\":\"X\",\"connectedControllers\":[\"xinput\",\"ds3\",\"ds4\"],\"yuvCoefficient\":\"bt601\",\"videoEncoderProfile\":\"hw4.1\",\"audioEncoderProfile\":\"audio1\"{extra_game}}},\"userProfile\":{{\"onlineId\":\"psnId\",\"npId\":\"npId\",\"region\":\"US\",\"languagesUsed\":[\"en\",\"jp\"]}},{extra_codec}{extra_hdr}\"handshakeKey\":\"{handshake_b64}\"}}\0",
        video.width, video.height, video.max_fps, video.bitrate_kbps
    );
    let enc = rpcrypt_keystream_xor_zero(rpcrypt, 0, json.as_bytes());
    base64_encode(&enc)
}

// --- ControllerState & Feedback Takion ---

pub mod btn {
    pub const CROSS: u32 = 1 << 0;
    pub const CIRCLE: u32 = 1 << 1;
    pub const SQUARE: u32 = 1 << 2;
    pub const TRIANGLE: u32 = 1 << 3;
    pub const DPAD_LEFT: u32 = 1 << 4;
    pub const DPAD_RIGHT: u32 = 1 << 5;
    pub const DPAD_UP: u32 = 1 << 6;
    pub const DPAD_DOWN: u32 = 1 << 7;
    pub const L1: u32 = 1 << 8;
    pub const R1: u32 = 1 << 9;
    pub const L3: u32 = 1 << 10;
    pub const R3: u32 = 1 << 11;
    pub const OPTIONS: u32 = 1 << 12;
    pub const SHARE: u32 = 1 << 13;
    pub const TOUCHPAD: u32 = 1 << 14;
    pub const PS: u32 = 1 << 15;
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ControllerState {
    pub buttons: u32,
    pub l2_state: u8,
    pub r2_state: u8,
    pub left_x: i16,
    pub left_y: i16,
    pub right_x: i16,
    pub right_y: i16,
    pub gyro_x: f32,
    pub gyro_y: f32,
    pub gyro_z: f32,
    pub accel_x: f32,
    pub accel_y: f32,
    pub accel_z: f32,
    pub orient_x: f32,
    pub orient_y: f32,
    pub orient_z: f32,
    pub orient_w: f32,
}

impl Default for ControllerState {
    fn default() -> Self {
        Self {
            buttons: 0,
            l2_state: 0,
            r2_state: 0,
            left_x: 0,
            left_y: 0,
            right_x: 0,
            right_y: 0,
            gyro_x: 0.0,
            gyro_y: 0.0,
            gyro_z: 0.0,
            accel_x: 0.0,
            accel_y: 0.0,
            accel_z: 1.0,
            orient_x: 0.0,
            orient_y: 0.0,
            orient_z: 0.0,
            orient_w: 1.0,
        }
    }
}

fn compress_quat(q: [f32; 4]) -> u32 {
    let mut largest_i = 0usize;
    for i in 1..4 {
        if q[i].abs() > q[largest_i].abs() {
            largest_i = i;
        }
    }
    let mut r = (if q[largest_i] < 0.0 { 1u32 } else { 0u32 }) | ((largest_i as u32) << 1);
    let inv_s2 = core::f32::consts::FRAC_1_SQRT_2;
    let mut slot = 0usize;
    for (idx, &val) in q.iter().enumerate() {
        if idx == largest_i {
            continue;
        }
        let clamped = val.clamp(-inv_s2, inv_s2) + inv_s2;
        let scaled = (clamped * (0x1ff as f32 / (2.0 * inv_s2))) as u32;
        r |= (scaled & 0x1ff) << (3 + slot * 9);
        slot += 1;
    }
    r
}

fn norm_u16(val: f32, min: f32, max: f32) -> u16 {
    let ratio = ((val - min) / (max - min)).clamp(0.0, 1.0);
    (65535.0 * ratio) as u16
}

/// Codifica `FeedbackState` (28 bytes para v12 / PS5, 25 para v9 / PS4).
pub fn format_feedback_state(state: &ControllerState, v12: bool) -> Vec<u8> {
    let mut buf = vec![0u8; if v12 { 0x1c } else { 0x19 }];
    buf[0] = 0xa0;
    buf[1..3].copy_from_slice(&norm_u16(state.gyro_x, -30.0, 30.0).to_le_bytes());
    buf[3..5].copy_from_slice(&norm_u16(state.gyro_y, -30.0, 30.0).to_le_bytes());
    buf[5..7].copy_from_slice(&norm_u16(state.gyro_z, -30.0, 30.0).to_le_bytes());
    buf[7..9].copy_from_slice(&norm_u16(state.accel_x, -5.0, 5.0).to_le_bytes());
    buf[9..11].copy_from_slice(&norm_u16(state.accel_y, -5.0, 5.0).to_le_bytes());
    buf[11..13].copy_from_slice(&norm_u16(state.accel_z, -5.0, 5.0).to_le_bytes());
    let qc = compress_quat([state.orient_x, state.orient_y, state.orient_z, state.orient_w]);
    buf[13..17].copy_from_slice(&qc.to_le_bytes());
    buf[17..19].copy_from_slice(&(state.left_x as u16).to_be_bytes());
    buf[19..21].copy_from_slice(&(state.left_y as u16).to_be_bytes());
    buf[21..23].copy_from_slice(&(state.right_x as u16).to_be_bytes());
    buf[23..25].copy_from_slice(&(state.right_y as u16).to_be_bytes());
    if v12 {
        buf[25] = 0;
        buf[26] = 0;
        buf[27] = 1;
    }
    buf
}

pub fn format_button_history_event(bit_or_analog: u32, val: u8) -> Option<Vec<u8>> {
    let pressed = val != 0;
    let out = match bit_or_analog {
        btn::DPAD_UP => vec![0x80, 0x80, val],
        btn::DPAD_DOWN => vec![0x80, 0x81, val],
        btn::DPAD_LEFT => vec![0x80, 0x82, val],
        btn::DPAD_RIGHT => vec![0x80, 0x83, val],
        btn::L1 => vec![0x80, 0x84, val],
        btn::R1 => vec![0x80, 0x85, val],
        0x1_0000 => vec![0x80, 0x86, val], // L2
        0x2_0000 => vec![0x80, 0x87, val], // R2
        btn::CROSS => vec![0x80, 0x88, val],
        btn::CIRCLE => vec![0x80, 0x89, val],
        btn::SQUARE => vec![0x80, 0x8a, val],
        btn::TRIANGLE => vec![0x80, 0x8b, val],
        btn::OPTIONS => vec![0x80, if pressed { 0xac } else { 0x8c }],
        btn::SHARE => vec![0x80, if pressed { 0xad } else { 0x8d }],
        btn::PS => vec![0x80, if pressed { 0xae } else { 0x8e }],
        btn::L3 => vec![0x80, if pressed { 0xaf } else { 0x8f }],
        btn::R3 => vec![0x80, if pressed { 0xb0 } else { 0x90 }],
        btn::TOUCHPAD => vec![0x80, if pressed { 0xb1 } else { 0x91 }],
        _ => return None,
    };
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_y_decode_takion_proto_roundtrip() {
        let ctrl = encode_controller_connection(true, true);
        assert_eq!(ctrl[0], 0x08);
        assert_eq!(ctrl[1], PAYLOAD_CONTROLLERCONNECTION as u8);

        let hb = encode_heartbeat();
        assert!(matches!(decode_takion_message(&hb), Some(TakionProtoMsg::Heartbeat)));

        let ack = encode_stream_info_ack();
        assert!(matches!(decode_takion_message(&ack), Some(TakionProtoMsg::StreamInfoAck)));

        let disc = encode_disconnect("Fin de prueba");
        assert_eq!(decode_takion_message(&disc), Some(TakionProtoMsg::Disconnect("Fin de prueba".into())));

        let big = encode_big_payload(12, "sess123", "b64spec", &[4, 1, 2], &[9; 32]);
        assert!(!big.is_empty());
    }

    #[test]
    fn bang_y_stream_info_se_decodifican() {
        let mut bang_sub = Vec::new();
        put_varint_field(&mut bang_sub, 1, 12);
        put_varint_field(&mut bang_sub, 3, 1);
        put_varint_field(&mut bang_sub, 4, 1);
        put_bytes_field(&mut bang_sub, 8, &[0x04; 65]);
        put_bytes_field(&mut bang_sub, 9, &[0xaa; 32]);
        let mut msg = Vec::new();
        put_varint_field(&mut msg, 1, PAYLOAD_BANG as u64);
        put_bytes_field(&mut msg, 3, &bang_sub);

        let decoded = decode_takion_message(&msg).unwrap();
        match decoded {
            TakionProtoMsg::Bang(b) => {
                assert!(b.version_accepted && b.encrypted_key_accepted);
                assert_eq!(b.ecdh_pub_key.len(), 65);
            }
            _ => panic!("esperaba BANG"),
        }

        let mut res_sub = Vec::new();
        put_varint_field(&mut res_sub, 1, 1920);
        put_varint_field(&mut res_sub, 2, 1080);
        put_bytes_field(&mut res_sub, 3, &[0, 0, 0, 1, 0x67, 0x42]);
        let mut si_sub = Vec::new();
        put_bytes_field(&mut si_sub, 1, &res_sub);
        put_bytes_field(&mut si_sub, 2, &[2, 16, 0, 0]);
        let mut si_msg = Vec::new();
        put_varint_field(&mut si_msg, 1, PAYLOAD_STREAMINFO as u64);
        put_bytes_field(&mut si_msg, 15, &si_sub);

        match decode_takion_message(&si_msg).unwrap() {
            TakionProtoMsg::StreamInfo(si) => {
                assert_eq!(si.resolutions.len(), 1);
                assert_eq!(si.resolutions[0].width, 1920);
                assert_eq!(si.resolutions[0].height, 1080);
                assert_eq!(si.resolutions[0].video_header, vec![0, 0, 0, 1, 0x67, 0x42]);
            }
            _ => panic!("esperaba STREAMINFO"),
        }
    }
}
