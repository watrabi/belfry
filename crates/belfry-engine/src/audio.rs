//! Audio plumbing: per-source sample buffers, level meters and the mixer.
//!
//! Everything is 48 kHz, stereo, interleaved f32.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};

use parking_lot::Mutex;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;

/// A bounded FIFO of interleaved stereo samples. The producer is a capture
/// thread, the consumer is the engine clock.
pub struct AudioRing {
    buf: Mutex<VecDeque<f32>>,
    max_samples: usize,
}

impl AudioRing {
    /// `max_seconds` caps latency: older samples are dropped beyond it.
    pub fn new(max_seconds: f32) -> Self {
        let max_samples = (SAMPLE_RATE as f32 * max_seconds) as usize * CHANNELS;
        AudioRing { buf: Mutex::new(VecDeque::with_capacity(max_samples)), max_samples }
    }

    pub fn push(&self, samples: &[f32]) {
        let mut b = self.buf.lock();
        b.extend(samples.iter().copied());
        let over = b.len().saturating_sub(self.max_samples);
        if over > 0 {
            // Drop whole frames so left/right stay aligned.
            b.drain(..over + over % CHANNELS);
        }
    }

    /// Take exactly `frames` stereo frames, padding with silence if short.
    pub fn pull(&self, frames: usize, out: &mut Vec<f32>) {
        out.clear();
        let want = frames * CHANNELS;
        let mut b = self.buf.lock();
        let n = want.min(b.len() - b.len() % CHANNELS);
        out.extend(b.drain(..n));
        out.resize(want, 0.0);
    }

    pub fn len_frames(&self) -> usize {
        self.buf.lock().len() / CHANNELS
    }

    pub fn clear(&self) {
        self.buf.lock().clear();
    }
}

/// Peak and RMS per channel, in linear amplitude. Readers get a decaying
/// peak so short spikes stay visible.
#[derive(Default)]
pub struct Meter {
    peak: [AtomicU32; CHANNELS],
    rms: [AtomicU32; CHANNELS],
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Levels {
    pub peak: [f32; CHANNELS],
    pub rms: [f32; CHANNELS],
}

impl Levels {
    pub fn to_db(v: f32) -> f32 {
        if v <= 1e-6 {
            -120.0
        } else {
            20.0 * v.log10()
        }
    }

    pub fn peak_db(&self) -> [f32; CHANNELS] {
        self.peak.map(Self::to_db)
    }

    pub fn rms_db(&self) -> [f32; CHANNELS] {
        self.rms.map(Self::to_db)
    }

    pub fn measure(samples: &[f32]) -> Levels {
        let mut peak = [0f32; CHANNELS];
        let mut sum = [0f64; CHANNELS];
        let frames = samples.len() / CHANNELS;
        for f in samples.chunks_exact(CHANNELS) {
            for c in 0..CHANNELS {
                let v = f[c].abs();
                peak[c] = peak[c].max(v);
                sum[c] += (v as f64) * (v as f64);
            }
        }
        let rms = if frames == 0 { [0.0; CHANNELS] } else { sum.map(|s| (s / frames as f64).sqrt() as f32) };
        Levels { peak, rms }
    }
}

impl Meter {
    pub fn update(&self, samples: &[f32]) {
        let l = Levels::measure(samples);
        for c in 0..CHANNELS {
            // Keep the max since the last read so the UI never misses a peak.
            let old = f32::from_bits(self.peak[c].load(Ordering::Relaxed));
            self.peak[c].store(old.max(l.peak[c]).to_bits(), Ordering::Relaxed);
            self.rms[c].store(l.rms[c].to_bits(), Ordering::Relaxed);
        }
    }

    /// Read and reset the held peak.
    pub fn take(&self) -> Levels {
        let mut out = Levels::default();
        for c in 0..CHANNELS {
            out.peak[c] = f32::from_bits(self.peak[c].swap(0, Ordering::Relaxed));
            out.rms[c] = f32::from_bits(self.rms[c].load(Ordering::Relaxed));
        }
        out
    }
}

/// Mix `inputs` (each `(samples, gain)`) into `out`, then soft-limit so loud
/// moments do not clip harshly.
pub fn mix_into(inputs: &[(&[f32], f32)], out: &mut [f32]) {
    out.iter_mut().for_each(|s| *s = 0.0);
    for (samples, gain) in inputs {
        if *gain == 0.0 {
            continue;
        }
        for (o, s) in out.iter_mut().zip(samples.iter()) {
            *o += s * gain;
        }
    }
    for s in out.iter_mut() {
        *s = soft_clip(*s);
    }
}

/// Transparent below 0.8, then a smooth knee to a ceiling of 1.0.
#[inline]
pub fn soft_clip(x: f32) -> f32 {
    let a = x.abs();
    if a <= 0.8 {
        x
    } else {
        let over = a - 0.8;
        let y = 0.8 + 0.2 * (over / 0.2).tanh();
        y.copysign(x)
    }
}

/// Smooths a displayed level: fast attack, slow release.
pub fn ballistics(shown: f32, new: f32, dt: f32) -> f32 {
    if new >= shown {
        new
    } else {
        // Fall 24 dB per second.
        (shown - 24.0 * dt).max(new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_pads_and_caps() {
        let r = AudioRing::new(0.001); // 48 frames
        r.push(&[0.5; 20]);
        let mut out = Vec::new();
        r.pull(20, &mut out);
        assert_eq!(out.len(), 40);
        assert_eq!(&out[..20], &[0.5; 20]);
        assert!(out[20..].iter().all(|&s| s == 0.0));
        r.push(&vec![0.1; 1000]);
        assert!(r.len_frames() <= 48);
    }

    #[test]
    fn meter_measures_sine() {
        let s: Vec<f32> = (0..4800).flat_map(|i| {
            let v = (i as f32 * 0.1).sin() * 0.5;
            [v, v]
        }).collect();
        let m = Meter::default();
        m.update(&s);
        let l = m.take();
        assert!((l.peak[0] - 0.5).abs() < 0.01);
        assert!((l.rms[0] - 0.3536).abs() < 0.01);
        assert!((l.peak_db()[0] + 6.02).abs() < 0.2);
        // Peak resets after a read.
        assert_eq!(m.take().peak[0], 0.0);
    }

    #[test]
    fn mixer_sums_with_gain_and_limits() {
        let a = [0.25f32; 4];
        let b = [0.5f32; 4];
        let mut out = [0f32; 4];
        mix_into(&[(&a, 1.0), (&b, 0.5)], &mut out);
        assert!((out[0] - 0.5).abs() < 1e-6);
        mix_into(&[(&a, 4.0), (&b, 4.0)], &mut out);
        assert!(out[0] <= 1.0 && out[0] > 0.9);
    }
}
