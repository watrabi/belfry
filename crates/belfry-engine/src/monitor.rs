//! Local audio monitoring: play the live mix to headphones or speakers.

use std::sync::Arc;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

use crate::audio::{AudioRing, CHANNELS, SAMPLE_RATE};

pub struct Monitor {
    _stream: cpal::Stream,
    ring: Arc<AudioRing>,
    rate: u32,
    // Resampler position between input samples.
    pos: f64,
    last: [f32; CHANNELS],
}

/// Names of output devices, for the settings screen.
pub fn output_devices() -> Vec<String> {
    let host = cpal::default_host();
    host.output_devices().map(|it| it.filter_map(|d| d.name().ok()).collect()).unwrap_or_default()
}

impl Monitor {
    /// Open `device` (by name) or the default output.
    pub fn start(device: Option<&str>) -> Result<Monitor, String> {
        let host = cpal::default_host();
        let dev = match device.filter(|d| !d.is_empty()) {
            Some(name) => host
                .output_devices()
                .map_err(|e| e.to_string())?
                .find(|d| d.name().map(|n| n == name).unwrap_or(false))
                .ok_or_else(|| format!("output device not found: {name}"))?,
            None => host.default_output_device().ok_or("no audio output device")?,
        };
        let cfg = dev.default_output_config().map_err(|e| e.to_string())?;
        if cfg.sample_format() != cpal::SampleFormat::F32 {
            return Err(format!("the output device uses {:?} samples; only float output is supported", cfg.sample_format()));
        }
        let rate = cfg.sample_rate().0;
        let out_ch = cfg.channels() as usize;
        let ring = Arc::new(AudioRing::new(0.25));
        let r = ring.clone();
        let mut scratch = Vec::new();
        let stream = dev
            .build_output_stream(
                &cfg.config(),
                move |data: &mut [f32], _| {
                    let frames = data.len() / out_ch.max(1);
                    r.pull(frames, &mut scratch);
                    for (i, f) in data.chunks_mut(out_ch.max(1)).enumerate() {
                        let (l, rr) = (scratch[i * 2], scratch[i * 2 + 1]);
                        match f.len() {
                            1 => f[0] = (l + rr) * 0.5,
                            _ => {
                                f[0] = l;
                                f[1] = rr;
                                for x in f.iter_mut().skip(2) {
                                    *x = 0.0;
                                }
                            }
                        }
                    }
                },
                |e| log::warn!("monitor output error: {e}"),
                None,
            )
            .map_err(|e| e.to_string())?;
        stream.play().map_err(|e| e.to_string())?;
        Ok(Monitor { _stream: stream, ring, rate, pos: 0.0, last: [0.0; CHANNELS] })
    }

    /// Queue 48 kHz stereo samples, converting to the device rate.
    pub fn push(&mut self, samples: &[f32]) {
        if self.rate == SAMPLE_RATE {
            self.ring.push(samples);
            return;
        }
        let step = SAMPLE_RATE as f64 / self.rate as f64;
        let frames = samples.len() / CHANNELS;
        let mut out = Vec::with_capacity((frames as f64 / step) as usize * CHANNELS + 4);
        while self.pos < frames as f64 {
            let i = self.pos.floor() as usize;
            let t = (self.pos - i as f64) as f32;
            for c in 0..CHANNELS {
                let a = if i == 0 { self.last[c] } else { samples[(i - 1) * CHANNELS + c] };
                let b = samples[i * CHANNELS + c];
                out.push(a + (b - a) * t);
            }
            self.pos += step;
        }
        self.pos -= frames as f64;
        if frames > 0 {
            self.last.copy_from_slice(&samples[(frames - 1) * CHANNELS..frames * CHANNELS]);
        }
        self.ring.push(&out);
    }
}
