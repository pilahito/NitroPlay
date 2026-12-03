//! Remote game audio: decode the PS5's Opus units and play them through Windows.
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use nitroplay_core::takion::AudioFormat;
use opus_decoder::OpusDecoder;
use std::collections::VecDeque;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

enum Command {
    Format(AudioFormat),
    Packet(Vec<u8>),
}

pub struct AudioPlayback {
    tx: mpsc::SyncSender<Command>,
}

impl AudioPlayback {
    pub fn spawn() -> Self {
        let (tx, rx) = mpsc::sync_channel(32);
        if let Err(err) = thread::Builder::new().name("nitroplay-audio".into()).spawn(move || run(rx)) {
            crate::log_line(&format!("Audio: no se pudo iniciar el hilo: {err}"));
        }
        Self { tx }
    }

    pub fn configure(&self, format: AudioFormat) {
        let _ = self.tx.try_send(Command::Format(format));
    }

    pub fn packet(&self, packet: Vec<u8>) {
        // Never block video if Windows or Opus is slow.
        let _ = self.tx.try_send(Command::Packet(packet));
    }
}

fn run(rx: mpsc::Receiver<Command>) {
    let mut format = AudioFormat { sample_rate: 48_000, channels: 2 };
    let mut output: Option<Output> = None;
    let mut attempted = false;
    let mut pcm = vec![0.0f32; 5760 * 2];
    let mut reported_invalid = false;
    let mut reported_first = false;
    for command in rx {
        let packet = match command {
            Command::Format(next) => {
                if format != next {
                    format = next;
                    output = None;
                    attempted = false;
                }
                continue;
            }
            Command::Packet(data) => data,
        };
        if !attempted {
            attempted = true;
            match Output::open(format) {
                Ok(player) => {
                    crate::log_line(&format!("Audio Opus: salida Windows preparada, {} Hz, {} canal(es)", format.sample_rate, format.channels));
                    output = Some(player);
                }
                Err(err) => crate::log_line(&format!("Audio no disponible: {err}")),
            }
        }
        let Some(player) = output.as_mut() else { continue };
        match player.decoder.decode_float(&packet, &mut pcm, false) {
            Ok(samples) => {
                if let Ok(mut buffer) = player.buffer.lock() {
                    buffer.push(&pcm[..samples * usize::from(format.channels)], usize::from(format.channels));
                }
                if !reported_first && samples > 0 {
                    crate::log_line("Audio Opus: primeras muestras de la consola enviadas a la salida.");
                    reported_first = true;
                }
            }
            Err(err) if !reported_invalid => {
                crate::log_line(&format!("Audio Opus: unidad no decodificable: {err}"));
                reported_invalid = true;
            }
            Err(_) => {}
        }
    }
}

struct Output {
    _stream: cpal::Stream,
    decoder: OpusDecoder,
    buffer: Arc<Mutex<PcmBuffer>>,
}

impl Output {
    fn open(format: AudioFormat) -> Result<Self, String> {
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or("Windows no tiene una salida de sonido predeterminada")?;
        let supported = device.default_output_config().map_err(|e| e.to_string())?;
        let config = supported.config();
        if config.channels == 0 || config.sample_rate.0 == 0 {
            return Err("Formato de salida de Windows inválido".into());
        }
        let buffer = Arc::new(Mutex::new(PcmBuffer::new(format.sample_rate, config.sample_rate.0)));
        let decoder = OpusDecoder::new(format.sample_rate, usize::from(format.channels))
            .map_err(|e| e.to_string())?;
        let stream = match supported.sample_format() {
            SampleFormat::F32 => start::<f32>(&device, &config, Arc::clone(&buffer)),
            SampleFormat::I16 => start::<i16>(&device, &config, Arc::clone(&buffer)),
            SampleFormat::I32 => start::<i32>(&device, &config, Arc::clone(&buffer)),
            SampleFormat::U16 => start::<u16>(&device, &config, Arc::clone(&buffer)),
            SampleFormat::F64 => start::<f64>(&device, &config, Arc::clone(&buffer)),
            other => Err(format!("Formato de salida no admitido: {other:?}")),
        }?;
        stream.play().map_err(|e| e.to_string())?;
        Ok(Self { _stream: stream, decoder, buffer })
    }
}

fn start<T>(device: &cpal::Device, config: &cpal::StreamConfig,
    buffer: Arc<Mutex<PcmBuffer>>,
) -> Result<cpal::Stream, String>
where T: SizedSample + FromSample<f32> + Sample
{
    let channels = usize::from(config.channels);
    let mut reported = false;
    device.build_output_stream(config, move |data: &mut [T], _| {
        if let Ok(mut queue) = buffer.try_lock() {
            for frame in data.chunks_mut(channels) {
                let [left, right] = queue.next();
                if frame.len() == 1 {
                    frame[0] = T::from_sample((left + right) * 0.5);
                } else {
                    frame[0] = T::from_sample(left);
                    frame[1] = T::from_sample(right);
                    frame[2..].fill(T::from_sample(0.0));
                }
            }
        } else {
            data.fill(T::from_sample(0.0));
        }
    }, move |err| {
        if !reported {
            crate::log_line(&format!("Error en la salida de audio Windows: {err}"));
            reported = true;
        }
    }, None).map_err(|err| err.to_string())
}

struct PcmBuffer {
    frames: VecDeque<[f32; 2]>,
    warmup: usize,
    capacity: usize,
    step: f64,
    phase: f64,
    running: bool,
}

impl PcmBuffer {
    fn new(source: u32, target: u32) -> Self {
        let warmup = (source as usize * 30 / 1000).max(2);
        let capacity = (source as usize * 140 / 1000).max(warmup);
        Self { frames: VecDeque::with_capacity(capacity), warmup, capacity,
            step: f64::from(source) / f64::from(target), phase: 0.0, running: false }
    }

    fn push(&mut self, pcm: &[f32], channels: usize) {
        for frame in pcm.chunks_exact(channels) {
            if self.frames.len() == self.capacity {
                self.frames.pop_front();
                self.phase = 0.0;
            }
            let left = frame[0].clamp(-1.0, 1.0);
            let right = frame.get(1).copied().unwrap_or(left).clamp(-1.0, 1.0);
            self.frames.push_back([left, right]);
        }
    }

    fn next(&mut self) -> [f32; 2] {
        if self.frames.len() < 2 {
            self.running = false;
            self.phase = 0.0;
            return [0.0, 0.0];
        }
        if !self.running {
            if self.frames.len() < self.warmup { return [0.0, 0.0]; }
            self.running = true;
        }
        let a = self.frames[0];
        let b = self.frames[1];
        let t = self.phase as f32;
        let result = [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t];
        self.phase += self.step;
        let consume = self.phase as usize;
        self.phase -= consume as f64;
        for _ in 0..consume.min(self.frames.len()) { self.frames.pop_front(); }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn opus_packet_decodes_and_resampler_preserves_audio_order() {
        let mut dec = OpusDecoder::new(48_000, 2).unwrap();
        let mut pcm = vec![0f32; 5760 * 2];
        let n = dec.decode_float(&[0xF8, 0xFF, 0xFE], &mut pcm, false).unwrap();
        assert_eq!(n, 960);
        // Consecutive 10 ms Opus frames from a synthetic 523 Hz sine wave.
        let mut tone_decoder = OpusDecoder::new(48_000, 2).unwrap();
        let frames: &[&[u8]] = &[&[0xf4, 0xb4, 0x69, 0x38, 0x2a, 0xcb, 0x32, 0x70, 0x3f, 0x3d, 0xbd, 0x19, 0xfc, 0x33, 0xe7, 0x40, 0x34, 0x31, 0x37, 0x99, 0x10, 0x7d, 0xa9, 0x59, 0xff, 0xf7, 0x27, 0x86, 0xb2, 0x4f, 0xf2, 0x33, 0xab, 0xd0, 0x70, 0x42, 0x2a, 0x4b, 0xb3, 0xee, 0xe7, 0x37, 0x3a, 0x82, 0xd6, 0x79, 0x39, 0xc3, 0xfe, 0x00, 0x5a, 0x19, 0x8d, 0xb3, 0x17, 0x37, 0x83, 0xac, 0x22, 0x60, 0xb8, 0x07, 0x9e, 0x67, 0x5c],
&[0xf4, 0xb3, 0xac, 0xac, 0xc4, 0xf2, 0xcc, 0xdf, 0x9d, 0xc0, 0xf6, 0x88, 0x39, 0x84, 0xde, 0x80, 0xbe, 0x23, 0x56, 0xc1, 0xa7, 0x8f, 0xec, 0x2d, 0x56, 0x0f, 0x90, 0x92, 0xfa, 0xc8, 0xc4, 0x5b, 0x63, 0xf3, 0x08, 0x7a, 0xea, 0x45, 0xa2, 0xf2, 0x20, 0x37, 0xeb, 0xd8, 0x1f, 0xa8, 0x84, 0x06, 0x45, 0x48, 0xee, 0xca, 0x3f, 0x58, 0x08, 0xb6, 0x9e, 0x50, 0x6d, 0x21, 0x3f, 0xdd],
&[0xf4, 0xb1, 0x29, 0x6d, 0x06, 0x17, 0xe4, 0xc5, 0x14, 0x29, 0xdd, 0x6e, 0xe0, 0x48, 0xf1, 0x3e, 0xbf, 0x2f, 0x7d, 0xda, 0xac, 0x9c, 0x5d, 0xf5, 0x49, 0x80, 0xa4, 0xca, 0x64, 0xeb, 0x5e, 0x88, 0xbb, 0x3b, 0xd1, 0xc1, 0x60, 0xb6, 0xd4, 0x9a, 0x2a, 0xd3, 0x63, 0x58, 0x43, 0xcd, 0xf4, 0xbe, 0xff, 0xe7, 0xff, 0xff, 0xf5, 0xdd],
&[0xf4, 0xad, 0x25, 0x75, 0x2e, 0x76, 0xfe, 0xc6, 0x39, 0xfb, 0x7a, 0xcf, 0x07, 0xc0, 0x65, 0x23, 0x07, 0x3f, 0x7d, 0x32, 0x8a, 0xc1, 0x5c, 0x0f, 0xb7, 0x9a, 0x35, 0x52, 0x70, 0xc3, 0x54, 0x24, 0xbd, 0xa6, 0xfe, 0xf7, 0x74, 0x51, 0xc3, 0x59, 0xd9, 0xbe, 0xdc, 0x5f, 0x27, 0x8d, 0xf8, 0x74, 0x4f, 0xdc, 0x69, 0xf0, 0x20, 0x5e, 0x7f, 0x93, 0xfc, 0x80, 0x13, 0xdd],
&[0xf4, 0xad, 0x25, 0x05, 0x96, 0x23, 0xde, 0x1d, 0x8b, 0x02, 0xcd, 0x7f, 0xab, 0xca, 0xd8, 0x71, 0x3b, 0x66, 0xb1, 0xe6, 0x8b, 0xb3, 0xd2, 0xe3, 0x6a, 0x24, 0xfb, 0x5e, 0x38, 0x68, 0xf0, 0x86, 0xa6, 0x7b, 0x07, 0xae, 0x17, 0xf6, 0xaa, 0x25, 0x48, 0x2f, 0xba, 0x4a, 0x92, 0x16, 0xb6, 0xf2, 0x51, 0x75, 0x00, 0x57, 0xff, 0xa1, 0x89, 0x48, 0xdb, 0x7f, 0x81, 0xdd]];
        let mut peak = 0.0f32;
        for data in frames {
            let n = tone_decoder.decode_float(data, &mut pcm, false).unwrap();
            assert_eq!(n, 480);
            peak = pcm[..n * 2].iter().fold(peak, |m, s| m.max(s.abs()));
        }
        assert!(peak > 0.001, "Opus fixture peak was {peak}");
        let mut q = PcmBuffer::new(48_000, 48_000);
        assert_eq!(q.next(), [0.0, 0.0]);
        q.push(&[0.5, -0.5].repeat(q.warmup), 2);
        assert_eq!(q.next(), [0.5, -0.5]);
        q.push(&[0.25, 0.75].repeat(q.capacity * 2), 2);
        assert_eq!(q.frames.len(), q.capacity);
        assert_eq!(q.next(), [0.25, 0.75]);
        let mut q = PcmBuffer::new(24_000, 48_000);
        q.push(&[0.0, 1.0].repeat(q.warmup), 1);
        assert_eq!(q.next(), [0.0, 0.0]);
        assert_eq!(q.next(), [0.5, 0.5]);
        assert_eq!(q.next(), [1.0, 1.0]);
    }

    #[test]
    #[ignore = "requires a Windows output device"]
    fn opens_default_output_without_capturing_microphone() {
        let output = Output::open(AudioFormat { sample_rate: 48_000, channels: 2 }).unwrap();
        output.buffer.lock().unwrap().push(&[0.0; 4800], 2);
        std::thread::sleep(std::time::Duration::from_millis(60));
        assert!(output.buffer.lock().unwrap().frames.len() < 2400);
    }
}
