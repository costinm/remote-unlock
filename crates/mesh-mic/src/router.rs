//! Deterministic multi-source mic router: opt-in arming, headset priority, SNR hysteresis, and crossfade.

use crate::dsp::{crossfade, AnalyzerConfig, FrameMetrics, SignalAnalyzer};
use crate::frame::{ssrc_for_id, PcmFrame, FRAME_SAMPLES};
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    Headset,
    Array,
    Phone,
    Host,
}

impl SourceKind {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "headset" => Some(Self::Headset),
            "array" | "esp32" => Some(Self::Array),
            "phone" | "android" => Some(Self::Phone),
            "host" => Some(Self::Host),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RouterConfig {
    pub hysteresis_db: f32,
    pub switch_hold_frames: u32,
    pub active_holdover_ms: u64,
    pub source_timeout_ms: u64,
    pub max_queue_frames: usize,
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            hysteresis_db: 4.0,
            switch_hold_frames: 12,
            active_holdover_ms: 1500,
            source_timeout_ms: 1500,
            max_queue_frames: 4,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceInfo {
    pub id: String,
    pub room: String,
    pub kind: SourceKind,
    pub ssrc: u32,
    pub armed: bool,
    pub muted: bool,
    pub connected: bool,
    pub in_use: bool,
    pub is_speech: bool,
    pub level_dbfs: f32,
    pub noise_floor_dbfs: f32,
    pub snr_db: f32,
    pub notify_addr: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RouterSnapshot {
    pub active_id: Option<String>,
    pub pinned_id: Option<String>,
    pub sources: Vec<SourceInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusUpdate {
    pub id: String,
    pub room: String,
    pub armed: bool,
    pub in_use: bool,
    pub notify_addr: Option<SocketAddr>,
}

pub struct TickResult {
    pub active_id: Option<String>,
    pub switched_from: Option<String>,
    pub output: PcmFrame,
    pub focus: Vec<FocusUpdate>,
}

struct SourceState {
    id: String,
    room: String,
    kind: SourceKind,
    ssrc: u32,
    armed: bool,
    muted: bool,
    notify_addr: Option<SocketAddr>,
    last_seen_ms: Option<u64>,
    last_speech_ms: Option<u64>,
    queue: VecDeque<PcmFrame>,
    analyzer: SignalAnalyzer,
    metrics: FrameMetrics,
}

impl SourceState {
    fn is_connected(&self, now_ms: u64, timeout_ms: u64) -> bool {
        self.last_seen_ms
            .is_some_and(|seen| now_ms.saturating_sub(seen) <= timeout_ms)
    }

    fn is_eligible(&self, now_ms: u64, timeout_ms: u64) -> bool {
        self.armed && !self.muted && self.is_connected(now_ms, timeout_ms)
    }
}

pub struct MicRouter {
    cfg: RouterConfig,
    sources: BTreeMap<String, SourceState>,
    ssrc_index: BTreeMap<u32, String>,
    active_id: Option<String>,
    pinned_id: Option<String>,
    challenger_id: Option<String>,
    challenger_frames: u32,
    prev_out_frame: PcmFrame,
}

impl MicRouter {
    pub fn new(cfg: RouterConfig) -> Self {
        Self {
            cfg,
            sources: BTreeMap::new(),
            ssrc_index: BTreeMap::new(),
            active_id: None,
            pinned_id: None,
            challenger_id: None,
            challenger_frames: 0,
            prev_out_frame: [0i16; FRAME_SAMPLES],
        }
    }

    /// Register or update a source. New sources always start disarmed (`armed = false`).
    pub fn register(
        &mut self,
        id: String,
        room: String,
        kind: SourceKind,
        ssrc: Option<u32>,
        notify_addr: Option<SocketAddr>,
    ) -> Result<u32> {
        if id.trim().is_empty() {
            bail!("source id cannot be empty");
        }
        let assigned_ssrc = ssrc.unwrap_or_else(|| ssrc_for_id(&id));
        if assigned_ssrc == 0 {
            bail!("ssrc must be non-zero");
        }
        if let Some(existing) = self.ssrc_index.get(&assigned_ssrc) {
            if existing != &id {
                bail!("ssrc {assigned_ssrc} is already bound to {existing}");
            }
        }
        if let Some(prev) = self.sources.get_mut(&id) {
            let old_ssrc = prev.ssrc;
            if old_ssrc != assigned_ssrc {
                self.ssrc_index.remove(&old_ssrc);
                self.ssrc_index.insert(assigned_ssrc, id.clone());
                prev.ssrc = assigned_ssrc;
            }
            prev.room = room;
            prev.kind = kind;
            if notify_addr.is_some() {
                prev.notify_addr = notify_addr;
            }
            return Ok(assigned_ssrc);
        }

        self.ssrc_index.insert(assigned_ssrc, id.clone());
        self.sources.insert(
            id.clone(),
            SourceState {
                id,
                room,
                kind,
                ssrc: assigned_ssrc,
                armed: false,
                muted: false,
                notify_addr,
                last_seen_ms: None,
                last_speech_ms: None,
                queue: VecDeque::new(),
                analyzer: SignalAnalyzer::new(AnalyzerConfig::default()),
                metrics: FrameMetrics::default(),
            },
        );
        Ok(assigned_ssrc)
    }

    pub fn unregister(&mut self, id: &str) -> bool {
        let Some(removed) = self.sources.remove(id) else {
            return false;
        };
        self.ssrc_index.remove(&removed.ssrc);
        if self.active_id.as_deref() == Some(id) {
            self.active_id = None;
        }
        if self.pinned_id.as_deref() == Some(id) {
            self.pinned_id = None;
        }
        if self.challenger_id.as_deref() == Some(id) {
            self.challenger_id = None;
            self.challenger_frames = 0;
        }
        true
    }

    pub fn has_ssrc(&self, ssrc: u32) -> bool {
        self.ssrc_index.contains_key(&ssrc)
    }

    pub fn source_id_for_ssrc(&self, ssrc: u32) -> Option<&str> {
        self.ssrc_index.get(&ssrc).map(String::as_str)
    }

    /// Arm or disarm matching sources by `id`, `room`, or `"all"`.
    pub fn set_armed(&mut self, targets: &[String], armed: bool) -> Vec<String> {
        let match_all = targets.iter().any(|t| t == "all");
        let mut changed = Vec::new();
        for (id, src) in &mut self.sources {
            let matched = match_all || targets.iter().any(|t| t == id || t == &src.room);
            if !matched {
                continue;
            }
            if src.armed != armed {
                src.armed = armed;
                changed.push(id.clone());
            }
            if !armed {
                src.queue.clear();
                src.analyzer.reset();
                src.metrics = FrameMetrics::default();
                src.last_speech_ms = None;
                if self.active_id.as_deref() == Some(id.as_str()) {
                    self.active_id = None;
                }
                if self.challenger_id.as_deref() == Some(id.as_str()) {
                    self.challenger_id = None;
                    self.challenger_frames = 0;
                }
            }
        }
        changed
    }

    pub fn set_muted(&mut self, id: &str, muted: bool) -> Result<()> {
        let src = self
            .sources
            .get_mut(id)
            .ok_or_else(|| anyhow::anyhow!("unknown source {id:?}"))?;
        src.muted = muted;
        if muted {
            src.queue.clear();
            src.metrics.is_speech = false;
            if self.active_id.as_deref() == Some(id) {
                self.active_id = None;
            }
        }
        Ok(())
    }

    pub fn set_pin(&mut self, id: Option<&str>) -> Result<()> {
        if let Some(target) = id {
            if !self.sources.contains_key(target) {
                bail!("unknown source {target:?}");
            }
        }
        self.pinned_id = id.map(str::to_owned);
        Ok(())
    }

    pub fn heartbeat(&mut self, ssrc: u32, now_ms: u64) -> bool {
        let Some(id) = self.ssrc_index.get(&ssrc) else {
            return false;
        };
        if let Some(src) = self.sources.get_mut(id) {
            src.last_seen_ms = Some(now_ms);
            return true;
        }
        false
    }

    pub fn update_notify_addr(&mut self, id: &str, addr: SocketAddr) {
        if let Some(src) = self.sources.get_mut(id) {
            src.notify_addr = Some(addr);
        }
    }

    /// Push a decoded 20 ms PCM frame for `ssrc`. Drops audio while disarmed or muted.
    pub fn push_frame(&mut self, ssrc: u32, frame: PcmFrame, now_ms: u64) -> bool {
        let Some(id) = self.ssrc_index.get(&ssrc) else {
            return false;
        };
        let Some(src) = self.sources.get_mut(id) else {
            return false;
        };
        src.last_seen_ms = Some(now_ms);
        if !src.armed || src.muted {
            return true;
        }
        while src.queue.len() >= self.cfg.max_queue_frames {
            src.queue.pop_front();
        }
        src.queue.push_back(frame);
        true
    }

    /// Advance the router by one 20 ms tick and produce the selected/crossfaded output frame.
    pub fn tick(&mut self, now_ms: u64) -> TickResult {
        let mut popped_frames: BTreeMap<String, PcmFrame> = BTreeMap::new();
        for (id, src) in &mut self.sources {
            if !src.armed || src.muted {
                src.queue.clear();
                src.metrics.is_speech = false;
                continue;
            }
            if let Some(frame) = src.queue.pop_front() {
                let metrics = src.analyzer.analyze(&frame);
                src.metrics = metrics;
                if metrics.is_speech {
                    src.last_speech_ms = Some(now_ms);
                }
                popped_frames.insert(id.clone(), frame);
            } else {
                src.metrics.is_speech = false;
            }
        }

        let prev_active = self.active_id.clone();
        let next_active = self.select_active(now_ms);
        let switched_from = if next_active != prev_active {
            prev_active.clone()
        } else {
            None
        };
        self.active_id = next_active.clone();

        let target_frame = next_active
            .as_ref()
            .and_then(|id| popped_frames.get(id).copied())
            .unwrap_or([0i16; FRAME_SAMPLES]);

        let output = if switched_from.is_some() || (prev_active.is_none() && next_active.is_some())
        {
            crossfade(&self.prev_out_frame, &target_frame)
        } else {
            target_frame
        };
        self.prev_out_frame = output;

        let focus = self
            .sources
            .values()
            .map(|src| FocusUpdate {
                id: src.id.clone(),
                room: src.room.clone(),
                armed: src.armed,
                in_use: next_active.as_deref() == Some(src.id.as_str()),
                notify_addr: src.notify_addr,
            })
            .collect();

        TickResult {
            active_id: next_active,
            switched_from,
            output,
            focus,
        }
    }

    fn select_active(&mut self, now_ms: u64) -> Option<String> {
        let timeout = self.cfg.source_timeout_ms;

        // 1. Explicit manual pin (intercom / override) if eligible.
        if let Some(pinned) = &self.pinned_id {
            if self
                .sources
                .get(pinned)
                .is_some_and(|s| s.is_eligible(now_ms, timeout))
            {
                self.challenger_id = None;
                self.challenger_frames = 0;
                return Some(pinned.clone());
            }
        }

        // 2. Armed, unmuted, connected headset always preempts ambient room mics.
        let best_headset = self
            .sources
            .values()
            .filter(|s| s.kind == SourceKind::Headset && s.is_eligible(now_ms, timeout))
            .max_by(|a, b| a.metrics.snr_db.total_cmp(&b.metrics.snr_db))
            .map(|s| s.id.clone());
        if let Some(headset) = best_headset {
            self.challenger_id = None;
            self.challenger_frames = 0;
            return Some(headset);
        }

        // 3. Ambient room mics: pick highest-SNR speech with hysteresis + holdover.
        let best_speaking = self
            .sources
            .values()
            .filter(|s| s.is_eligible(now_ms, timeout) && s.metrics.is_speech)
            .max_by(|a, b| a.metrics.snr_db.total_cmp(&b.metrics.snr_db))
            .map(|s| (s.id.clone(), s.metrics.snr_db));

        let current_valid = self
            .active_id
            .as_ref()
            .and_then(|id| self.sources.get(id))
            .filter(|s| s.kind != SourceKind::Headset && s.is_eligible(now_ms, timeout));

        if let Some(current) = current_valid {
            if current.metrics.is_speech {
                if let Some((challenger_id, challenger_snr)) = best_speaking {
                    if challenger_id != current.id
                        && challenger_snr >= current.metrics.snr_db + self.cfg.hysteresis_db
                    {
                        if self.challenger_id.as_deref() == Some(challenger_id.as_str()) {
                            self.challenger_frames += 1;
                        } else {
                            self.challenger_id = Some(challenger_id.clone());
                            self.challenger_frames = 1;
                        }
                        if self.challenger_frames >= self.cfg.switch_hold_frames {
                            self.challenger_id = None;
                            self.challenger_frames = 0;
                            return Some(challenger_id);
                        }
                    } else {
                        self.challenger_id = None;
                        self.challenger_frames = 0;
                    }
                }
                return Some(current.id.clone());
            }

            // Current stopped speaking: switch immediately if another room is speaking.
            if let Some((speaker_id, _)) = best_speaking {
                self.challenger_id = None;
                self.challenger_frames = 0;
                return Some(speaker_id);
            }

            // Keep current during short pauses between sentences.
            if current
                .last_speech_ms
                .is_some_and(|t| now_ms.saturating_sub(t) <= self.cfg.active_holdover_ms)
            {
                return Some(current.id.clone());
            }
            self.challenger_id = None;
            self.challenger_frames = 0;
            return None;
        }

        self.challenger_id = None;
        self.challenger_frames = 0;
        best_speaking.map(|(id, _)| id)
    }

    pub fn snapshot(&self, now_ms: u64) -> RouterSnapshot {
        let sources = self
            .sources
            .values()
            .map(|src| SourceInfo {
                id: src.id.clone(),
                room: src.room.clone(),
                kind: src.kind,
                ssrc: src.ssrc,
                armed: src.armed,
                muted: src.muted,
                connected: src.is_connected(now_ms, self.cfg.source_timeout_ms),
                in_use: self.active_id.as_deref() == Some(src.id.as_str()),
                is_speech: src.metrics.is_speech,
                level_dbfs: src.metrics.level_dbfs,
                noise_floor_dbfs: src.metrics.noise_floor_dbfs,
                snr_db: src.metrics.snr_db,
                notify_addr: src.notify_addr.map(|a| a.to_string()),
            })
            .collect();
        RouterSnapshot {
            active_id: self.active_id.clone(),
            pinned_id: self.pinned_id.clone(),
            sources,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::generate_sine_frame;

    #[test]
    fn off_by_default_and_room_arming_work() {
        let mut router = MicRouter::new(RouterConfig::default());
        let ssrc_a = router
            .register(
                "office-esp".into(),
                "office".into(),
                SourceKind::Array,
                None,
                None,
            )
            .unwrap();
        let ssrc_b = router
            .register(
                "kitchen-esp".into(),
                "kitchen".into(),
                SourceKind::Array,
                None,
                None,
            )
            .unwrap();

        let mut phase = 0.0;
        let speech = generate_sine_frame(600.0, -14.0, &mut phase);
        router.push_frame(ssrc_a, speech, 100);
        let tick = router.tick(100);
        assert_eq!(tick.active_id, None);
        assert!(tick.output.iter().all(|&s| s == 0));

        let changed = router.set_armed(&["office".into()], true);
        assert_eq!(changed, vec!["office-esp".to_string()]);
        assert!(!router.sources["kitchen-esp"].armed);

        router.push_frame(ssrc_a, speech, 120);
        router.push_frame(ssrc_b, speech, 120);
        let tick2 = router.tick(120);
        assert_eq!(tick2.active_id.as_deref(), Some("office-esp"));
        assert!(tick2.output.iter().any(|&s| s != 0));
    }

    #[test]
    fn hysteresis_prevents_ping_pong_and_switches_when_sustained() {
        let mut router = MicRouter::new(RouterConfig::default());
        let ssrc_a = router
            .register(
                "office".into(),
                "office".into(),
                SourceKind::Array,
                None,
                None,
            )
            .unwrap();
        let ssrc_b = router
            .register(
                "kitchen".into(),
                "kitchen".into(),
                SourceKind::Array,
                None,
                None,
            )
            .unwrap();
        router.set_armed(&["all".into()], true);

        let mut phase_a = 0.0;
        let mut phase_b = 0.0;
        let mut now = 1000u64;

        // Office speaks at -16 dBFS, kitchen slightly louder (-14 dBFS, only +2 dB < 4 dB hysteresis).
        for i in 0..20 {
            let f_a = generate_sine_frame(600.0, -16.0, &mut phase_a);
            let f_b = generate_sine_frame(600.0, if i < 2 { -24.0 } else { -14.0 }, &mut phase_b);
            router.push_frame(ssrc_a, f_a, now);
            router.push_frame(ssrc_b, f_b, now);
            let res = router.tick(now);
            assert_eq!(res.active_id.as_deref(), Some("office"));
            now += 20;
        }

        // Kitchen is now +8 dB louder (-8 dBFS vs -16 dBFS), but brief spike (5 frames < 12) stays on office.
        for _ in 0..5 {
            let f_a = generate_sine_frame(600.0, -16.0, &mut phase_a);
            let f_b = generate_sine_frame(600.0, -8.0, &mut phase_b);
            router.push_frame(ssrc_a, f_a, now);
            router.push_frame(ssrc_b, f_b, now);
            let res = router.tick(now);
            assert_eq!(res.active_id.as_deref(), Some("office"));
            now += 20;
        }

        // Sustained > 12 frames total switches cleanly to kitchen.
        let mut switched = false;
        for _ in 0..10 {
            let f_a = generate_sine_frame(600.0, -16.0, &mut phase_a);
            let f_b = generate_sine_frame(600.0, -8.0, &mut phase_b);
            router.push_frame(ssrc_a, f_a, now);
            router.push_frame(ssrc_b, f_b, now);
            let res = router.tick(now);
            if res.active_id.as_deref() == Some("kitchen") {
                switched = true;
            }
            now += 20;
        }
        assert!(switched);
    }

    #[test]
    fn headset_preempts_room_and_falls_back_on_disable_or_timeout() {
        let mut router = MicRouter::new(RouterConfig::default());
        let ssrc_room = router
            .register(
                "kitchen".into(),
                "kitchen".into(),
                SourceKind::Array,
                None,
                None,
            )
            .unwrap();
        let ssrc_hs = router
            .register(
                "bt-headset".into(),
                "mobile".into(),
                SourceKind::Headset,
                None,
                None,
            )
            .unwrap();
        router.set_armed(&["kitchen".into()], true);

        let mut phase_r = 0.0;
        let mut phase_h = 0.0;
        let room_loud = generate_sine_frame(500.0, -10.0, &mut phase_r);
        let hs_quiet = generate_sine_frame(700.0, -24.0, &mut phase_h);

        router.push_frame(ssrc_room, room_loud, 100);
        assert_eq!(router.tick(100).active_id.as_deref(), Some("kitchen"));

        // Enable headset: preempts even when quieter than room mic.
        router.set_armed(&["bt-headset".into()], true);
        router.push_frame(ssrc_room, room_loud, 120);
        router.push_frame(ssrc_hs, hs_quiet, 120);
        let res = router.tick(120);
        assert_eq!(res.active_id.as_deref(), Some("bt-headset"));
        assert_eq!(res.switched_from.as_deref(), Some("kitchen"));

        // Muting headset falls back to room mic immediately.
        router.set_muted("bt-headset", true).unwrap();
        router.push_frame(ssrc_room, room_loud, 140);
        assert_eq!(router.tick(140).active_id.as_deref(), Some("kitchen"));

        // Unmuting preempts again, then timing out falls back.
        router.set_muted("bt-headset", false).unwrap();
        router.push_frame(ssrc_hs, hs_quiet, 160);
        assert_eq!(router.tick(160).active_id.as_deref(), Some("bt-headset"));

        router.push_frame(ssrc_room, room_loud, 2000);
        assert_eq!(router.tick(2000).active_id.as_deref(), Some("kitchen"));
    }

    #[test]
    fn manual_pin_overrides_headset_for_intercom() {
        let mut router = MicRouter::new(RouterConfig::default());
        let ssrc_room = router
            .register(
                "nursery".into(),
                "nursery".into(),
                SourceKind::Array,
                None,
                None,
            )
            .unwrap();
        let ssrc_hs = router
            .register(
                "bt-headset".into(),
                "mobile".into(),
                SourceKind::Headset,
                None,
                None,
            )
            .unwrap();
        router.set_armed(&["all".into()], true);
        router.set_pin(Some("nursery")).unwrap();

        let mut p = 0.0;
        let frame = generate_sine_frame(600.0, -20.0, &mut p);
        router.push_frame(ssrc_room, frame, 100);
        router.push_frame(ssrc_hs, frame, 100);
        assert_eq!(router.tick(100).active_id.as_deref(), Some("nursery"));
    }
}
