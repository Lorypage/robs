//! Source, filter, and scene transition records, plus Studio Mode T-bar state.
//!
//! This module defines the persistent data models for sources, attached audio/video
//! filters, transition presets, and active transitions (both timed automatic
//! transitions and torque-smoothed manual T-bar transitions).

use serde::{Deserialize, Serialize};

use crate::ids::{FilterId, SceneId, SourceId, TransitionId};
use crate::settings::Settings;
use crate::types::{DeinterlaceMode, MonitoringType, SourceCaps, SourceKind};

/// Threshold above which releasing the T-bar commits the transition (`>= 0.90`).
const TBAR_COMMIT_THRESHOLD: f32 = 0.90;

/// Threshold below which releasing the T-bar cancels the transition (`<= 0.10`).
const TBAR_CANCEL_THRESHOLD: f32 = 0.10;

/// Minimum clamped target value while actively dragging the T-bar.
const TBAR_DRAG_MIN: f32 = 0.01;

/// Maximum clamped target value while actively dragging the T-bar.
const TBAR_DRAG_MAX: f32 = 0.99;

/// Convergence epsilon used by T-bar torque interpolation.
const TBAR_EPSILON: f32 = 1e-4;

/// Record describing an audio or video filter attached to a [`SourceRecord`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FilterRecord {
    /// Unique identifier for this filter instance.
    pub id: FilterId,
    /// Plugin/built-in filter type identifier (e.g. `"chroma_key_filter"`, `"gain_filter"`).
    pub type_id: String,
    /// User-visible display name of the filter.
    pub name: String,
    /// Whether the filter is currently enabled in the processing chain.
    pub enabled: bool,
    /// `true` if this filter operates on audio samples; `false` for video/effect filters.
    pub is_audio: bool,
    /// Per-instance configuration overrides and defaults.
    pub settings: Settings,
}

impl FilterRecord {
    /// Creates a new enabled [`FilterRecord`] with a freshly generated [`FilterId`].
    #[must_use]
    pub fn new(
        type_id: impl Into<String>,
        name: impl Into<String>,
        is_audio: bool,
    ) -> Self {
        Self {
            id: FilterId::new(),
            type_id: type_id.into(),
            name: name.into(),
            enabled: true,
            is_audio,
            settings: Settings::default(),
        }
    }
}

/// Per-source audio routing, mixing, monitoring, and UI mixer state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceAudioSettings {
    /// Linear amplitude multiplier (`1.0` = `0.0 dB`, `0.0` = `-inf dB`).
    pub volume: f32,
    /// Whether the source audio is currently muted.
    pub muted: bool,
    /// Stereo pan/balance in `[0.0, 1.0]` (`0.0` = full left, `0.5` = center, `1.0` = full right).
    pub balance: f32,
    /// Downmix multi-channel audio to mono before metering and output.
    pub force_mono: bool,
    /// Audio synchronization delay offset in milliseconds (may be negative or positive).
    pub sync_offset_ms: i64,
    /// 6-bit mask of enabled output audio tracks (bits `0..6`; `0b0011_1111` enables all 6).
    pub mixers_mask: u8,
    /// Audio monitoring destination mode.
    pub monitoring: MonitoringType,
    /// Enable push-to-mute hotkey gating.
    pub push_to_mute: bool,
    /// Release delay for push-to-mute in milliseconds.
    pub push_to_mute_delay_ms: u32,
    /// Enable push-to-talk hotkey gating.
    pub push_to_talk: bool,
    /// Release delay for push-to-talk in milliseconds.
    pub push_to_talk_delay_ms: u32,
    /// Hide this source from the audio mixer dock.
    pub hidden_in_mixer: bool,
    /// Pin this source near the top of the audio mixer dock.
    pub pinned_in_mixer: bool,
    /// Prevent accidental volume fader adjustments in the mixer UI.
    pub volume_locked: bool,
}

impl Default for SourceAudioSettings {
    fn default() -> Self {
        Self {
            volume: 1.0,
            muted: false,
            balance: 0.5,
            force_mono: false,
            sync_offset_ms: 0,
            mixers_mask: 0b0011_1111,
            monitoring: MonitoringType::None,
            push_to_mute: false,
            push_to_mute_delay_ms: 0,
            push_to_talk: false,
            push_to_talk_delay_ms: 0,
            hidden_in_mixer: false,
            pinned_in_mixer: false,
            volume_locked: false,
        }
    }
}

/// Persistent record for a source instance within a scene collection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceRecord {
    /// Unique identifier for this source.
    pub id: SourceId,
    /// Registered source type identifier (e.g. `"color_source"`, `"image_source"`).
    pub type_id: String,
    /// User-visible unique name of the source.
    pub name: String,
    /// Structural classification of the source node.
    pub kind: SourceKind,
    /// Advertised capability bitflags (video, audio, async, media, etc.).
    pub caps: SourceCaps,
    /// Intrinsic source width in pixels (`0` if audio-only or not yet known).
    pub width: u32,
    /// Intrinsic source height in pixels (`0` if audio-only or not yet known).
    pub height: u32,
    /// Whether the source is globally enabled.
    pub enabled: bool,
    /// Deinterlacing algorithm applied to interlaced video frames.
    pub deinterlace: DeinterlaceMode,
    /// Source-specific configuration settings.
    pub settings: Settings,
    /// Audio mixer, routing, and monitoring settings for this source.
    pub audio: SourceAudioSettings,
    /// Ordered list of filters attached to this source (applied first-to-last).
    pub filters: Vec<FilterRecord>,
}

impl SourceRecord {
    /// Creates a new [`SourceRecord`] with a freshly generated [`SourceId`] and default settings.
    #[must_use]
    pub fn new(
        type_id: impl Into<String>,
        name: impl Into<String>,
        kind: SourceKind,
        caps: SourceCaps,
    ) -> Self {
        Self {
            id: SourceId::new(),
            type_id: type_id.into(),
            name: name.into(),
            kind,
            caps,
            width: 0,
            height: 0,
            enabled: true,
            deinterlace: DeinterlaceMode::Disable,
            settings: Settings::default(),
            audio: SourceAudioSettings::default(),
            filters: Vec::new(),
        }
    }

    /// Returns `true` if this source advertises video output capabilities.
    #[must_use]
    pub fn has_video(&self) -> bool {
        self.caps.contains(SourceCaps::VIDEO)
    }

    /// Returns `true` if this source advertises audio output capabilities.
    #[must_use]
    pub fn has_audio(&self) -> bool {
        self.caps.contains(SourceCaps::AUDIO)
    }

    /// Converts the source's linear volume multiplier into decibels (`20 * log10(volume)`).
    ///
    /// Returns [`f32::NEG_INFINITY`] when `volume <= 0.0`.
    #[must_use]
    pub fn volume_db(&self) -> f32 {
        if self.audio.volume <= 0.0 {
            f32::NEG_INFINITY
        } else {
            20.0 * self.audio.volume.log10()
        }
    }

    /// Sets the source's linear volume multiplier from a decibel value (`10^(db / 20)`).
    ///
    /// Passing [`f32::NEG_INFINITY`] or `NaN` silences the source (`volume = 0.0`).
    pub fn set_volume_db(&mut self, db: f32) {
        if db.is_nan() || (db.is_infinite() && db.is_sign_negative()) {
            self.audio.volume = 0.0;
        } else {
            self.audio.volume = 10.0_f32.powf(db / 20.0).max(0.0);
        }
    }

    /// Appends a filter to the end of this source's filter chain.
    pub fn add_filter(&mut self, filter: FilterRecord) {
        self.filters.push(filter);
    }

    /// Removes and returns the filter with the given [`FilterId`], if present.
    pub fn remove_filter(&mut self, filter_id: FilterId) -> Option<FilterRecord> {
        let idx = self.filters.iter().position(|f| f.id == filter_id)?;
        Some(self.filters.remove(idx))
    }

    /// Moves the filter identified by `filter_id` to `new_index` (clamped to valid bounds).
    ///
    /// Returns `true` if the filter was found and repositioned, or `false` if not found.
    pub fn reorder_filter(&mut self, filter_id: FilterId, new_index: usize) -> bool {
        let Some(old_index) = self.filters.iter().position(|f| f.id == filter_id) else {
            return false;
        };
        let target = new_index.min(self.filters.len().saturating_sub(1));
        if old_index != target {
            let filter = self.filters.remove(old_index);
            self.filters.insert(target, filter);
        }
        true
    }

    /// Returns a shared reference to the filter with the given [`FilterId`].
    #[must_use]
    pub fn get_filter(&self, filter_id: FilterId) -> Option<&FilterRecord> {
        self.filters.iter().find(|f| f.id == filter_id)
    }

    /// Returns a mutable reference to the filter with the given [`FilterId`].
    #[must_use]
    pub fn get_filter_mut(&mut self, filter_id: FilterId) -> Option<&mut FilterRecord> {
        self.filters.iter_mut().find(|f| f.id == filter_id)
    }
}

/// Persistent record for a scene transition preset (e.g. Cut, Fade, Stinger).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TransitionRecord {
    /// Unique identifier for this transition preset.
    pub id: TransitionId,
    /// Transition implementation identifier (e.g. `"fade_transition"`, `"cut_transition"`).
    pub type_id: String,
    /// User-visible display name of the transition.
    pub name: String,
    /// Fixed duration in milliseconds for non-configurable transitions (e.g. Cut = `Some(0)`).
    pub fixed_duration_ms: Option<u32>,
    /// Transition-specific settings (swipe direction, luma matte, stinger path, etc.).
    pub settings: Settings,
}

impl TransitionRecord {
    /// Creates a new [`TransitionRecord`] with a freshly generated [`TransitionId`].
    #[must_use]
    pub fn new(
        type_id: impl Into<String>,
        name: impl Into<String>,
        fixed_duration_ms: Option<u32>,
    ) -> Self {
        Self {
            id: TransitionId::new(),
            type_id: type_id.into(),
            name: name.into(),
            fixed_duration_ms,
            settings: Settings::default(),
        }
    }
}

/// Decision returned when the user releases the Studio Mode T-bar slider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TBarReleaseOutcome {
    /// T-bar reached or exceeded `0.90`; commit the transition to the incoming scene.
    Commit,
    /// T-bar fell to or below `0.10`; cancel the transition and restore the outgoing scene.
    Cancel,
    /// T-bar was released in the intermediate zone `(0.10, 0.90)`; hold the manual blend.
    Hold,
}

/// Manual Studio Mode T-bar transition state using OBS torque-smoothed interpolation.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TBarState {
    /// Whether a manual T-bar drag/hold transition is currently active.
    pub active: bool,
    /// Current smoothed transition progress in `[0.0, 1.0]`.
    pub progress: f32,
    /// Target progress set by the T-bar slider in `[0.0, 1.0]`.
    pub target: f32,
    /// Torque gain multiplier controlling how rapidly `progress` tracks `target` (default `8.0`).
    pub torque: f32,
    /// Minimum rate of change per second to avoid sluggish asymptotic tailing (default `0.05`).
    pub min_adjust: f32,
}

impl Default for TBarState {
    fn default() -> Self {
        Self {
            active: false,
            progress: 0.0,
            target: 0.0,
            torque: 8.0,
            min_adjust: 0.05,
        }
    }
}

impl TBarState {
    /// Updates the T-bar target while dragging, clamping to `[0.01, 0.99]` and activating the bar.
    pub fn set_target(&mut self, val: f32) {
        self.active = true;
        self.target = val.clamp(TBAR_DRAG_MIN, TBAR_DRAG_MAX);
    }

    /// Advances the torque-smoothed `progress` toward `target` by `dt_sec` seconds.
    ///
    /// Implements OBS's torque step: `dist = (target - progress) * torque`, with `|dist|`
    /// floored to `min_adjust` and the resulting step clamped so `progress` never overshoots
    /// `target`. Returns the updated `progress`.
    pub fn tick(&mut self, dt_sec: f32) -> f32 {
        if dt_sec <= 0.0 || !dt_sec.is_finite() {
            return self.progress;
        }
        if (self.target - self.progress).abs() <= TBAR_EPSILON || self.torque == 0.0 {
            self.progress = self.target;
            return self.progress;
        }

        let mut dist = (self.target - self.progress) * self.torque;
        let min_step = self.min_adjust.abs();
        if dist > 0.0 {
            if dist < min_step {
                dist = min_step;
            }
            self.progress = (self.progress + dist * dt_sec).min(self.target);
        } else {
            if dist > -min_step {
                dist = -min_step;
            }
            self.progress = (self.progress + dist * dt_sec).max(self.target);
        }

        self.progress
    }

    /// Evaluates releasing the T-bar and updates state accordingly.
    ///
    /// - Returns [`TBarReleaseOutcome::Commit`] when `target >= 0.90`, snapping progress to `1.0`.
    /// - Returns [`TBarReleaseOutcome::Cancel`] when `target <= 0.10`, snapping progress to `0.0`.
    /// - Returns [`TBarReleaseOutcome::Hold`] otherwise, keeping the T-bar active in place.
    pub fn release(&mut self) -> TBarReleaseOutcome {
        if self.target >= TBAR_COMMIT_THRESHOLD {
            self.target = 1.0;
            self.progress = 1.0;
            self.active = false;
            TBarReleaseOutcome::Commit
        } else if self.target <= TBAR_CANCEL_THRESHOLD {
            self.target = 0.0;
            self.progress = 0.0;
            self.active = false;
            TBarReleaseOutcome::Cancel
        } else {
            TBarReleaseOutcome::Hold
        }
    }

    /// Resets the T-bar back to its inactive idle state while preserving `torque` and `min_adjust`.
    pub fn reset(&mut self) {
        self.active = false;
        self.progress = 0.0;
        self.target = 0.0;
    }
}

/// Live in-flight scene transition between two scenes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveTransition {
    /// Identifier of the [`TransitionRecord`] driving this blend.
    pub transition_id: TransitionId,
    /// Outgoing scene (`A`, visible at `progress == 0.0`).
    pub from_scene: SceneId,
    /// Incoming scene (`B`, visible at `progress == 1.0`).
    pub to_scene: SceneId,
    /// Nominal duration of an automatic transition in milliseconds.
    pub duration_ms: u32,
    /// Elapsed time of an automatic transition in milliseconds.
    pub elapsed_ms: f32,
    /// `true` if driven manually by [`Self::tbar`]; `false` if driven automatically by time.
    pub manual: bool,
    /// Manual T-bar state used when `manual == true`.
    pub tbar: TBarState,
}

impl ActiveTransition {
    /// Starts a timed automatic transition between `from_scene` and `to_scene`.
    #[must_use]
    pub fn new_auto(
        transition_id: TransitionId,
        from_scene: SceneId,
        to_scene: SceneId,
        duration_ms: u32,
    ) -> Self {
        Self {
            transition_id,
            from_scene,
            to_scene,
            duration_ms,
            elapsed_ms: 0.0,
            manual: false,
            tbar: TBarState::default(),
        }
    }

    /// Starts a manual T-bar-driven transition between `from_scene` and `to_scene`.
    #[must_use]
    pub fn new_manual(
        transition_id: TransitionId,
        from_scene: SceneId,
        to_scene: SceneId,
        duration_ms: u32,
    ) -> Self {
        let mut tbar = TBarState::default();
        tbar.active = true;
        Self {
            transition_id,
            from_scene,
            to_scene,
            duration_ms,
            elapsed_ms: 0.0,
            manual: true,
            tbar,
        }
    }

    /// Returns the normalized transition progress in `[0.0, 1.0]`.
    #[must_use]
    pub fn progress(&self) -> f32 {
        if self.manual {
            self.tbar.progress.clamp(0.0, 1.0)
        } else if self.duration_ms == 0 {
            1.0
        } else {
            (self.elapsed_ms / self.duration_ms as f32).clamp(0.0, 1.0)
        }
    }

    /// Advances the transition by `dt_sec` seconds and returns `true` when finished.
    ///
    /// Automatic transitions finish once `elapsed_ms >= duration_ms` (or immediately when
    /// `duration_ms == 0`). Manual transitions advance their T-bar smoothing and report
    /// finished only once the T-bar is no longer active.
    pub fn tick(&mut self, dt_sec: f32) -> bool {
        if dt_sec < 0.0 || !dt_sec.is_finite() {
            return false;
        }
        if self.manual {
            self.tbar.tick(dt_sec);
            !self.tbar.active
        } else if self.duration_ms == 0 {
            self.elapsed_ms = 0.0;
            true
        } else {
            self.elapsed_ms += dt_sec * 1000.0;
            let total = self.duration_ms as f32;
            if self.elapsed_ms >= total {
                self.elapsed_ms = total;
                true
            } else {
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_audio_settings_defaults() {
        let audio = SourceAudioSettings::default();
        assert_eq!(audio.volume, 1.0);
        assert!(!audio.muted);
        assert_eq!(audio.balance, 0.5);
        assert!(!audio.force_mono);
        assert_eq!(audio.sync_offset_ms, 0);
        assert_eq!(audio.mixers_mask, 0b0011_1111);
        assert_eq!(audio.monitoring, MonitoringType::None);
        assert!(!audio.push_to_mute);
        assert!(!audio.push_to_talk);
        assert!(!audio.hidden_in_mixer);
        assert!(!audio.pinned_in_mixer);
        assert!(!audio.volume_locked);
    }

    #[test]
    fn source_record_caps_volume_db_and_filters() {
        let mut src = SourceRecord::new(
            "ffmpeg_source",
            "Intro Video",
            SourceKind::Input,
            SourceCaps::VIDEO | SourceCaps::AUDIO,
        );
        assert!(src.has_video());
        assert!(src.has_audio());
        assert!((src.volume_db() - 0.0).abs() < 1e-6);

        src.set_volume_db(-6.0);
        assert!((src.volume_db() - (-6.0)).abs() < 1e-4);
        assert!((src.audio.volume - 0.501_187_2).abs() < 1e-4);

        src.set_volume_db(f32::NEG_INFINITY);
        assert_eq!(src.audio.volume, 0.0);
        assert!(src.volume_db().is_infinite() && src.volume_db().is_sign_negative());

        let f1 = FilterRecord::new("gain_filter", "Gain", true);
        let f2 = FilterRecord::new("compressor_filter", "Comp", true);
        let f3 = FilterRecord::new("chroma_key", "Key", false);
        let id1 = f1.id;
        let id2 = f2.id;
        let id3 = f3.id;

        src.add_filter(f1);
        src.add_filter(f2);
        src.add_filter(f3);
        assert_eq!(src.filters.len(), 3);

        assert!(src.reorder_filter(id3, 0));
        assert_eq!(src.filters[0].id, id3);
        assert_eq!(src.filters[1].id, id1);
        assert_eq!(src.filters[2].id, id2);

        // Out-of-bounds target clamps to end.
        assert!(src.reorder_filter(id3, 99));
        assert_eq!(src.filters[2].id, id3);

        // Non-existent filter fails gracefully.
        assert!(!src.reorder_filter(FilterId::new(), 0));

        let removed = src.remove_filter(id1).expect("filter should exist");
        assert_eq!(removed.id, id1);
        assert_eq!(src.filters.len(), 2);
        assert!(src.remove_filter(id1).is_none());
    }

    #[test]
    fn tbar_drag_clamping_torque_smoothing_and_no_overshoot() {
        let mut tbar = TBarState::default();
        assert_eq!(tbar.torque, 8.0);
        assert_eq!(tbar.min_adjust, 0.05);

        // Target is clamped to [0.01, 0.99] while dragging.
        tbar.set_target(1.5);
        assert!(tbar.active);
        assert_eq!(tbar.target, 0.99);

        tbar.set_target(-0.5);
        assert_eq!(tbar.target, 0.01);

        // Smooth forward approach without ever overshooting target.
        tbar.set_target(0.80);
        let mut prev = tbar.progress;
        for _ in 0..120 {
            let p = tbar.tick(1.0 / 60.0);
            assert!(p >= prev, "progress must advance monotonically toward target");
            assert!(p <= 0.80 + 1e-6, "progress must not overshoot target");
            prev = p;
        }
        assert!((tbar.progress - 0.80).abs() <= 1e-4);

        // Minimum adjustment floor prevents asymptotic stall when very close to target.
        let mut slow = TBarState {
            active: true,
            progress: 0.499,
            target: 0.500,
            torque: 8.0,
            min_adjust: 0.05,
        };
        // (0.500 - 0.499) * 8.0 = 0.008 < 0.05, so step uses min_adjust = 0.05.
        let next = slow.tick(0.01);
        // 0.499 + 0.05 * 0.01 = 0.4995 (not 0.49908).
        assert!((next - 0.4995).abs() < 1e-6);

        // Reverse direction also obeys min_adjust and never undershoots.
        slow.set_target(0.20);
        let mut prev_rev = slow.progress;
        for _ in 0..120 {
            let p = slow.tick(1.0 / 60.0);
            assert!(p <= prev_rev, "reverse progress must decrease monotonically");
            assert!(p >= 0.20 - 1e-6, "reverse progress must not undershoot target");
            prev_rev = p;
        }
        assert!((slow.progress - 0.20).abs() <= 1e-4);
    }

    #[test]
    fn tbar_release_commit_cancel_and_hold() {
        let mut commit_bar = TBarState::default();
        commit_bar.set_target(0.95);
        assert_eq!(commit_bar.release(), TBarReleaseOutcome::Commit);
        assert!(!commit_bar.active);
        assert_eq!(commit_bar.progress, 1.0);
        assert_eq!(commit_bar.target, 1.0);

        let mut cancel_bar = TBarState::default();
        cancel_bar.set_target(0.05);
        assert_eq!(cancel_bar.release(), TBarReleaseOutcome::Cancel);
        assert!(!cancel_bar.active);
        assert_eq!(cancel_bar.progress, 0.0);
        assert_eq!(cancel_bar.target, 0.0);

        let mut hold_bar = TBarState::default();
        hold_bar.set_target(0.50);
        assert_eq!(hold_bar.release(), TBarReleaseOutcome::Hold);
        assert!(hold_bar.active);
        assert_eq!(hold_bar.target, 0.50);
    }

    #[test]
    fn active_transition_auto_and_zero_duration() {
        let tr_id = TransitionId::new();
        let a = SceneId::new();
        let b = SceneId::new();

        let mut cut = ActiveTransition::new_auto(tr_id, a, b, 0);
        assert_eq!(cut.progress(), 1.0);
        assert!(cut.tick(0.016));

        let mut fade = ActiveTransition::new_auto(tr_id, a, b, 300);
        assert_eq!(fade.progress(), 0.0);
        assert!(!fade.tick(0.15));
        assert!((fade.progress() - 0.5).abs() < 1e-5);
        assert!(fade.tick(0.20));
        assert_eq!(fade.progress(), 1.0);
    }
}
