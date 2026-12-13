//! Lightweight speech-band energy/SNR estimation, VAD, and 20 ms crossfade.

use crate::frame::{PcmFrame, FRAME_SAMPLES, SAMPLE_RATE};
use std::f32::consts::TAU;

#[derive(Debug, Clone, Copy)]
pub struct AnalyzerConfig {
    pub vad_snr_db: f32,
    pub min_speech_dbfs: f32,
    pub hangover_frames: u32,
}

impl Default for AnalyzerConfig {
    fn default() -> Self {
        Self {
            vad_snr_db: 6.0,
            min_speech_dbfs: -52.0,
            hangover_frames: 10,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FrameMetrics {
    pub level_dbfs: f32,
    pub noise_floor_dbfs: f32,
    pub snr_db: f32,
    pub is_speech: bool,
}

/// Per-source speech-band energy and adaptive noise floor tracker.
#[derive(Debug, Clone)]
pub struct SignalAnalyzer {
    cfg: AnalyzerConfig,
    prev_x: f32,
    prev_y: f32,
    noise_floor_dbfs: f32,
    hangover: u32,
}

impl SignalAnalyzer {
    pub fn new(cfg: AnalyzerConfig) -> Self {
        Self {
            cfg,
            prev_x: 0.0,
            prev_y: 0.0,
            noise_floor_dbfs: -65.0,
            hangover: 0,
        }
    }

    pub fn reset(&mut self) {
        self.prev_x = 0.0;
        self.prev_y = 0.0;
        self.noise_floor_dbfs = -65.0;
        self.hangover = 0;
    }

    /// Analyze a 20 ms 16 kHz mono frame.
    pub fn analyze(&mut self, frame: &PcmFrame) -> FrameMetrics {
        // 1-pole high-pass (~250 Hz at 16 kHz) to attenuate fans/AC hum.
        const ALPHA: f32 = 0.90;
        let mut sum_sq = 0.0f32;
        for &raw in frame {
            let x = f32::from(raw) / 32768.0;
            let y = ALPHA * (self.prev_y + x - self.prev_x);
            self.prev_x = x;
            self.prev_y = y;
            sum_sq += y * y;
        }
        let rms = (sum_sq / FRAME_SAMPLES as f32).sqrt();
        let level_dbfs = if rms > 1e-5 {
            (20.0 * rms.log10()).max(-100.0)
        } else {
            -100.0
        };

        let snr_before = level_dbfs - self.noise_floor_dbfs;
        let raw_speech =
            snr_before >= self.cfg.vad_snr_db && level_dbfs >= self.cfg.min_speech_dbfs;

        if raw_speech {
            self.hangover = self.cfg.hangover_frames;
        } else if self.hangover > 0 {
            self.hangover -= 1;
        }

        // Track background floor slowly upward during non-speech, faster downward.
        if level_dbfs < self.noise_floor_dbfs {
            self.noise_floor_dbfs = self.noise_floor_dbfs * 0.85 + level_dbfs * 0.15;
        } else if !raw_speech {
            self.noise_floor_dbfs = (self.noise_floor_dbfs + 0.02).min(level_dbfs);
        }
        self.noise_floor_dbfs = self.noise_floor_dbfs.clamp(-75.0, -25.0);

        let snr_db = (level_dbfs - self.noise_floor_dbfs).max(0.0);
        FrameMetrics {
            level_dbfs,
            noise_floor_dbfs: self.noise_floor_dbfs,
            snr_db,
            is_speech: raw_speech || self.hangover > 0,
        }
    }
}

/// 20 ms linear crossfade between two frames during mic handoff.
pub fn crossfade(from: &PcmFrame, to: &PcmFrame) -> PcmFrame {
    let mut out = [0i16; FRAME_SAMPLES];
    let denom = FRAME_SAMPLES as f32;
    for i in 0..FRAME_SAMPLES {
        let w = i as f32 / denom;
        let v = f32::from(from[i]) * (1.0 - w) + f32::from(to[i]) * w;
        out[i] = v.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
    }
    out
}

/// Generate a 20 ms sine frame for testing and calibration.
pub fn generate_sine_frame(freq_hz: f32, gain_db: f32, phase: &mut f32) -> PcmFrame {
    let amp = 10f32.powf(gain_db / 20.0).clamp(0.0, 1.0) * 32767.0;
    let step = TAU * freq_hz / SAMPLE_RATE as f32;
    let mut out = [0i16; FRAME_SAMPLES];
    for sample in &mut out {
        *sample = (amp * phase.sin()).round() as i16;
        *phase = (*phase + step) % TAU;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_speech_from_silence_and_attenuates_low_hum() {
        let mut analyzer = SignalAnalyzer::new(AnalyzerConfig::default());
        let silence = [0i16; FRAME_SAMPLES];
        let m_sil = analyzer.analyze(&silence);
        assert!(!m_sil.is_speech);

        let mut phase_hum = 0.0;
        let hum = generate_sine_frame(60.0, -18.0, &mut phase_hum);
        let mut hum_analyzer = SignalAnalyzer::new(AnalyzerConfig::default());
        let m_hum = hum_analyzer.analyze(&hum);

        let mut phase_speech = 0.0;
        let speech = generate_sine_frame(600.0, -18.0, &mut phase_speech);
        let mut speech_analyzer = SignalAnalyzer::new(AnalyzerConfig::default());
        let m_speech = speech_analyzer.analyze(&speech);

        assert!(m_speech.is_speech);
        assert!(m_speech.snr_db > 20.0);
        assert!(
            m_speech.level_dbfs > m_hum.level_dbfs + 10.0,
            "expected HPF to attenuate 60 Hz hum: speech={}, hum={}",
            m_speech.level_dbfs,
            m_hum.level_dbfs
        );
    }

    #[test]
    fn crossfade_blends_smoothly() {
        let a = [1000i16; FRAME_SAMPLES];
        let b = [-1000i16; FRAME_SAMPLES];
        let mixed = crossfade(&a, &b);
        assert_eq!(mixed[0], 1000);
        assert!(mixed[FRAME_SAMPLES / 2].abs() <= 10);
        assert!(mixed[FRAME_SAMPLES - 1] < -980);
    }
}
