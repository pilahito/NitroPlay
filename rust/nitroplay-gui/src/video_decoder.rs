//! Decodificador de video H.264/H.265 por Windows Media Foundation (Rust puro via crate `windows`).
//! Produce frames NV12 (planos Y + UV) listos para subirse a texturas `wgpu` DX12 sin pasar por CPU RGB.

#![cfg(windows)]

use nitroplay_core::session::VideoCodec;
use std::mem::ManuallyDrop;
use windows::core::{Interface, GUID};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFActivate, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform,
    MFCreateAlignedMemoryBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFShutdown, MFStartup, MFTEnumEx, MFMediaType_Video, MFVideoFormat_H264, MFVideoFormat_HEVC,
    MFVideoFormat_NV12, MFSTARTUP_NOSOCKET, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG_ASYNCMFT,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_INFO, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
};

#[derive(Debug, Clone)]
pub struct Nv12Frame {
    pub width: u32,
    pub height: u32,
    pub y_plane: Vec<u8>,
    pub uv_plane: Vec<u8>,
}

pub struct MfVideoDecoder {
    transform: ManuallyDrop<IMFTransform>,
    coded_width: u32,
    coded_height: u32,
    display_width: u32,
    display_height: u32,
    nominal_height: u32,
    stride: i32,
    sample_time: i64,
    provides_samples: bool,
    min_out_bytes: u32,
    com_inited: bool,
    mf_inited: bool,
}

impl MfVideoDecoder {
    pub fn new(codec: VideoCodec, width: u32, height: u32) -> Result<Self, String> {
        let w = width.max(64);
        let h = height.max(64);

        let hr_com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_inited = hr_com.is_ok();
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
                .map_err(|e| format!("MFStartup falló: {e}"))?;
        }

        let subtype = Self::subtype_for(codec);

        let transform = match Self::create_mft_transform(&subtype) {
            Ok(t) => t,
            Err(e) => {
                unsafe {
                    let _ = MFShutdown();
                    if com_inited {
                        CoUninitialize();
                    }
                }
                return Err(e);
            }
        };

        let mut dec = Self {
            transform: ManuallyDrop::new(transform),
            coded_width: w,
            coded_height: h,
            display_width: w,
            display_height: h,
            nominal_height: h,
            stride: w as i32,
            sample_time: 0,
            provides_samples: false,
            min_out_bytes: (w * h * 3) / 2,
            com_inited,
            mf_inited: true,
        };

        if let Err(e) = dec.configure(&subtype) {
            return Err(e);
        }
        Ok(dec)
    }

    fn subtype_for(codec: VideoCodec) -> GUID {
        match codec {
            VideoCodec::H264 => MFVideoFormat_H264,
            VideoCodec::H265 | VideoCodec::H265Hdr => MFVideoFormat_HEVC,
        }
    }

    /// Comprueba si Windows dispone de un decodificador MFT activable para el codec pedido.
    pub fn supports_codec(codec: VideoCodec) -> bool {
        let hr_com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com_inited = hr_com.is_ok();
        let mf_ok = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_ok() };
        let ok = if mf_ok {
            Self::create_mft_transform(&Self::subtype_for(codec)).is_ok()
        } else {
            false
        };
        unsafe {
            if mf_ok {
                let _ = MFShutdown();
            }
            if com_inited {
                CoUninitialize();
            }
        }
        ok
    }

    fn create_mft_transform(subtype: &GUID) -> Result<IMFTransform, String> {
        let input_type = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: *subtype,
        };
        // Preferimos MFT síncrono en CPU/sistema primero para evitar Async/D3D11 sin D3DManager;
        // si no existe síncrono, se recurre a local/async/hardware.
        let attempts = [
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            MFT_ENUM_FLAG_SYNCMFT
                | MFT_ENUM_FLAG_LOCALMFT
                | MFT_ENUM_FLAG_ASYNCMFT
                | MFT_ENUM_FLAG_HARDWARE
                | MFT_ENUM_FLAG_SORTANDFILTER,
        ];
        let mut last_err = String::new();
        for flags in attempts {
            let mut pp_activate: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            unsafe {
                if let Err(e) = MFTEnumEx(
                    MFT_CATEGORY_VIDEO_DECODER,
                    flags,
                    Some(&input_type),
                    None,
                    &mut pp_activate,
                    &mut count,
                ) {
                    last_err = format!("MFTEnumEx: {e}");
                    continue;
                }
            }
            if count == 0 || pp_activate.is_null() {
                if !pp_activate.is_null() {
                    unsafe { CoTaskMemFree(Some(pp_activate as *const _)) };
                }
                continue;
            }
            let slice = unsafe { std::slice::from_raw_parts_mut(pp_activate, count as usize) };
            let mut chosen: Option<IMFTransform> = None;
            for slot in slice.iter_mut() {
                if let Some(act) = slot.take() {
                    if chosen.is_none() {
                        match unsafe { act.ActivateObject::<IMFTransform>() } {
                            Ok(t) => chosen = Some(t),
                            Err(e) => last_err = format!("{e}"),
                        }
                    }
                    drop(act);
                }
            }
            unsafe {
                CoTaskMemFree(Some(pp_activate as *const _));
            }
            if let Some(t) = chosen {
                return Ok(t);
            }
        }
        Err(format!("No se pudo activar decodificador Media Foundation compatible ({last_err})"))
    }

    fn configure(&mut self, subtype: &GUID) -> Result<(), String> {
        unsafe {
            // Desbloquear MFT asíncronos (hardware/HEVC) y pedir baja latencia si existe el atributo
            if let Ok(attrs) = self.transform.GetAttributes() {
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                }
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }

            let in_mt: IMFMediaType = MFCreateMediaType().map_err(|e| format!("MFCreateMediaType in: {e}"))?;
            in_mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| format!("in major: {e}"))?;
            in_mt.SetGUID(&MF_MT_SUBTYPE, subtype).map_err(|e| format!("in subtype: {e}"))?;
            let _ = in_mt.SetUINT32(&MF_MT_INTERLACE_MODE, 2); // Progressive = 2
            let frame_sz = ((self.display_width as u64) << 32) | (self.display_height as u64);
            in_mt.SetUINT64(&MF_MT_FRAME_SIZE, frame_sz).map_err(|e| format!("in size: {e}"))?;
            self.transform
                .SetInputType(0, &in_mt, 0)
                .map_err(|e| format!("SetInputType falló: {e}"))?;

            self.select_nv12_output()?;

            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| format!("BEGIN_STREAMING: {e}"))?;
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| format!("START_OF_STREAM: {e}"))?;
        }
        Ok(())
    }

    fn select_nv12_output(&mut self) -> Result<(), String> {
        unsafe {
            let mut idx = 0u32;
            loop {
                let Ok(mt) = self.transform.GetOutputAvailableType(0, idx) else {
                    break;
                };
                if let Ok(sub) = mt.GetGUID(&MF_MT_SUBTYPE) {
                    if sub == MFVideoFormat_NV12 {
                        self.transform
                            .SetOutputType(0, &mt, 0)
                            .map_err(|e| format!("SetOutputType NV12: {e}"))?;
                        self.refresh_output_geometry(&mt);
                        return Ok(());
                    }
                }
                idx += 1;
            }
        }
        Err("El decodificador MFT no ofreció formato NV12.".into())
    }

    fn refresh_output_geometry(&mut self, mt: &IMFMediaType) {
        unsafe {
            if let Ok(packed) = mt.GetUINT64(&MF_MT_FRAME_SIZE) {
                let w = (packed >> 32) as u32;
                let h = (packed & 0xffff_ffff) as u32;
                if w >= 64 && h >= 64 {
                    self.coded_width = w;
                    self.coded_height = h;
                    self.display_width = w;
                    // Recortar relleno macrobloque H.264 (p. ej. 1088 -> 1080) manteniendo offset NV12 real.
                    self.display_height = if h == 1088 {
                        1080
                    } else if h > self.nominal_height && h - self.nominal_height < 16 {
                        self.nominal_height
                    } else {
                        h
                    };
                }
            }
            if let Ok(s) = mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) {
                let signed = s as i32;
                if signed != 0 {
                    self.stride = signed.abs();
                } else {
                    self.stride = self.coded_width as i32;
                }
            } else {
                self.stride = self.coded_width as i32;
            }
            let info: MFT_OUTPUT_STREAM_INFO = self.transform.GetOutputStreamInfo(0).unwrap_or_default();
            self.provides_samples = (info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;
            let expected_bytes = ((self.stride as u32).max(self.coded_width) * self.coded_height * 3) / 2;
            self.min_out_bytes = info.cbSize.max(expected_bytes);
        }
    }

    pub fn decode_annex_b(&mut self, bytes: &[u8]) -> Result<Vec<Nv12Frame>, String> {
        if bytes.is_empty() {
            return Ok(Vec::new());
        }
        let sample = unsafe {
            let s: IMFSample = MFCreateSample().map_err(|e| format!("MFCreateSample: {e}"))?;
            let buf: IMFMediaBuffer =
                MFCreateMemoryBuffer(bytes.len() as u32).map_err(|e| format!("MFCreateMemoryBuffer: {e}"))?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None).map_err(|e| format!("Buffer Lock: {e}"))?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
            let _ = buf.Unlock();
            buf.SetCurrentLength(bytes.len() as u32).map_err(|e| format!("SetCurrentLength: {e}"))?;
            s.AddBuffer(&buf).map_err(|e| format!("AddBuffer: {e}"))?;
            let _ = s.SetSampleTime(self.sample_time);
            let _ = s.SetSampleDuration(166_666); // ~60 fps en unidades 100ns
            self.sample_time += 166_666;
            s
        };

        let mut out_frames = Vec::new();
        for attempt in 0..2 {
            let hr = unsafe { self.transform.ProcessInput(0, &sample, 0) };
            match hr {
                Ok(()) => break,
                Err(e) if e.code() == MF_E_NOTACCEPTING && attempt == 0 => {
                    self.drain_output(&mut out_frames)?;
                }
                Err(e) => return Err(format!("ProcessInput falló: {e}")),
            }
        }
        self.drain_output(&mut out_frames)?;
        Ok(out_frames)
    }

    fn drain_output(&mut self, out_frames: &mut Vec<Nv12Frame>) -> Result<(), String> {
        for _ in 0..16 {
            let owned_sample = if !self.provides_samples {
                unsafe {
                    let s = MFCreateSample().map_err(|e| format!("out MFCreateSample: {e}"))?;
                    let b = MFCreateAlignedMemoryBuffer(self.min_out_bytes, 16)
                        .or_else(|_| MFCreateMemoryBuffer(self.min_out_bytes))
                        .map_err(|e| format!("out MFCreateMemoryBuffer: {e}"))?;
                    s.AddBuffer(&b).map_err(|e| format!("out AddBuffer: {e}"))?;
                    Some(s)
                }
            } else {
                None
            };

            let mut odb = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: owned_sample
                    .as_ref()
                    .map(|s| ManuallyDrop::new(Some(s.clone())))
                    .unwrap_or_else(|| ManuallyDrop::new(None)),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0u32;
            let res = unsafe {
                self.transform
                    .ProcessOutput(0, std::slice::from_mut(&mut odb), &mut status)
            };
            let out_sample = ManuallyDrop::into_inner(odb.pSample);
            let _ = ManuallyDrop::into_inner(odb.pEvents);

            match res {
                Ok(()) => {
                    if let Some(s) = out_sample {
                        if let Some(frame) = self.extract_nv12(&s)? {
                            out_frames.push(frame);
                        }
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    break;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.select_nv12_output()?;
                    continue;
                }
                Err(e) => {
                    return Err(format!("ProcessOutput falló: {e}"));
                }
            }
        }
        Ok(())
    }

    fn copy_nv12_planes(
        src: &[u8],
        disp_w: usize,
        disp_h: usize,
        coded_h: usize,
        row_stride: usize,
    ) -> Option<Nv12Frame> {
        let ch = coded_h.max(disp_h);
        if disp_w < 2 || disp_h < 2 || row_stride < disp_w {
            return None;
        }
        let needed = row_stride.checked_mul(ch + disp_h / 2)?;
        if src.len() < needed {
            return None;
        }
        let mut y_plane = Vec::with_capacity(disp_w * disp_h);
        let mut uv_plane = Vec::with_capacity(disp_w * (disp_h / 2));
        for r in 0..disp_h {
            let off = r * row_stride;
            y_plane.extend_from_slice(&src[off..off + disp_w]);
        }
        let uv_base = row_stride * ch;
        for r in 0..(disp_h / 2) {
            let off = uv_base + r * row_stride;
            uv_plane.extend_from_slice(&src[off..off + disp_w]);
        }
        Some(Nv12Frame {
            width: disp_w as u32,
            height: disp_h as u32,
            y_plane,
            uv_plane,
        })
    }

    fn extract_nv12(&mut self, sample: &IMFSample) -> Result<Option<Nv12Frame>, String> {
        unsafe {
            let buf: IMFMediaBuffer = sample
                .ConvertToContiguousBuffer()
                .map_err(|e| format!("ConvertToContiguousBuffer: {e}"))?;
            let w = self.display_width as usize;
            let h = self.display_height as usize;
            let ch = (self.coded_height as usize).max(h);

            if let Ok(buf2d) = buf.cast::<IMF2DBuffer>() {
                let mut scan0 = std::ptr::null_mut();
                let mut pitch = 0i32;
                if buf2d.Lock2D(&mut scan0, &mut pitch).is_ok() {
                    let row_stride = pitch.unsigned_abs() as usize;
                    let total_needed = row_stride * (ch + ch / 2);
                    let src = std::slice::from_raw_parts(scan0, total_needed);
                    let frame = Self::copy_nv12_planes(src, w, h, ch, row_stride);
                    let _ = buf2d.Unlock2D();
                    return Ok(frame);
                }
            }

            let mut ptr = std::ptr::null_mut();
            let mut cur_len = 0u32;
            buf.Lock(&mut ptr, None, Some(&mut cur_len))
                .map_err(|e| format!("Buffer Lock out: {e}"))?;
            let data = std::slice::from_raw_parts(ptr, cur_len as usize);
            let row_stride = (self.stride.max(self.coded_width as i32)) as usize;
            let frame = Self::copy_nv12_planes(data, w, h, ch, row_stride);
            let _ = buf.Unlock();
            Ok(frame)
        }
    }
}

impl Drop for MfVideoDecoder {
    fn drop(&mut self) {
        unsafe {
            ManuallyDrop::drop(&mut self.transform);
            if self.mf_inited {
                let _ = MFShutdown();
            }
            if self.com_inited {
                CoUninitialize();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h264_mft_se_inicializa_y_acepta_annex_b() {
        assert!(MfVideoDecoder::supports_codec(VideoCodec::H264));
        let mut dec = MfVideoDecoder::new(VideoCodec::H264, 1280, 720)
            .expect("El decodificador H.264 de Media Foundation debe iniciarse");

        // SPS (Baseline 16x16) + PPS Annex-B mínimo válido para probar ProcessInput sin fallos
        let sps_pps: &[u8] = &[
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x1e, 0xd9, 0x0f, 0xfc, 0x88,
            0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80,
        ];
        let res = dec.decode_annex_b(sps_pps);
        assert!(res.is_ok(), "ProcessInput SPS+PPS no debe fallar: {res:?}");

        let planes_ok = MfVideoDecoder::copy_nv12_planes(&[7u8; 4 * (6 + 2)], 4, 4, 6, 4)
            .expect("copy_nv12_planes debe construir buffer NV12 respetando altura codificada");
        assert_eq!(planes_ok.y_plane.len(), 16);
        assert_eq!(planes_ok.uv_plane.len(), 8);
    }
}
