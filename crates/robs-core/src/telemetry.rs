//! Real-time engine, render, encoding, and output telemetry metrics.
//!
//! [`TelemetrySnapshot`] aggregates compositor frame pacing, system resource usage,
//! and streaming/recording [`OutputTelemetry`] for the Stats dock, status bar, and
//! WebSocket `GetStats` responses. [`FrameStatsTracker`] computes rolling 1-second
//! FPS, average frame work time, and missed-frame counts.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

/// One second expressed in nanoseconds (default rolling window for [`FrameStatsTracker`]).
pub const DEFAULT_STATS_WINDOW_NS: u64 = 1_000_000_000;

/// Live telemetry metrics for a single output (streaming or recording).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OutputTelemetry {
    /// Human-readable output name (for example `"RTMP Stream"` or `"MP4 Recording"`).
    pub name: String,
    /// Whether the output is currently running.
    pub active: bool,
    /// Whether the output is currently attempting to reconnect.
    pub reconnecting: bool,
    /// Whether the output is paused (applicable to recording).
    pub paused: bool,
    /// Number of frames dropped due to network congestion or encoder backpressure.
    pub dropped_frames: u64,
    /// Total frames submitted to this output since start.
    pub total_frames: u64,
    /// Total encoded bytes written or transmitted since start.
    pub total_bytes: u64,
    /// Instantaneous or rolling output bitrate in kilobits per second.
    pub bitrate_kbps: f64,
    /// Total elapsed active time in seconds.
    pub active_duration_secs: u64,
    /// Normalized network/buffer congestion indicator in `[0.0, 1.0]`.
    pub congestion: f32,
}

impl OutputTelemetry {
    /// Returns the percentage of dropped frames in `[0.0, 100.0]`, or `0.0` if no frames have been sent.
    #[must_use]
    pub fn dropped_percent(&self) -> f64 {
        if self.total_frames == 0 {
            0.0
        } else {
            (self.dropped_frames as f64 / self.total_frames as f64) * 100.0
        }
    }
}

/// Point-in-time snapshot of overall Studio engine performance and output health.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    /// Measured compositor frame rate over the rolling stats window.
    pub active_fps: f64,
    /// Configured target video frame rate.
    pub target_fps: f64,
    /// Mean compositor render/work time per frame in milliseconds.
    pub average_frame_time_ms: f64,
    /// Cumulative frames missed due to rendering lag.
    pub render_missed_frames: u64,
    /// Cumulative frames processed by the compositor.
    pub render_total_frames: u64,
    /// Cumulative frames skipped due to encoder overload.
    pub encode_skipped_frames: u64,
    /// Cumulative frames handed to video encoders.
    pub encode_total_frames: u64,
    /// Process or system CPU utilization percentage (`0.0..=100.0`).
    pub cpu_usage_percent: f32,
    /// Process resident memory usage in megabytes.
    pub memory_usage_mb: f64,
    /// Available free space on the recording disk in megabytes.
    pub available_disk_mb: f64,
    /// Telemetry for the primary streaming output.
    pub stream: OutputTelemetry,
    /// Telemetry for the primary recording output.
    pub record: OutputTelemetry,
}

impl TelemetrySnapshot {
    /// Returns the percentage of render frames missed due to rendering lag.
    #[must_use]
    pub fn render_missed_percent(&self) -> f64 {
        if self.render_total_frames == 0 {
            0.0
        } else {
            (self.render_missed_frames as f64 / self.render_total_frames as f64) * 100.0
        }
    }

    /// Returns the percentage of encoded frames skipped due to encoding lag.
    #[must_use]
    pub fn encode_skipped_percent(&self) -> f64 {
        if self.encode_total_frames == 0 {
            0.0
        } else {
            (self.encode_skipped_frames as f64 / self.encode_total_frames as f64) * 100.0
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct FrameSample {
    work_time_ns: u64,
    frame_delta_ns: u64,
}

/// Rolling-window frame timing tracker computing FPS, average render time, and missed frames.
#[derive(Clone, Debug)]
pub struct FrameStatsTracker {
    window_duration_ns: u64,
    samples: VecDeque<FrameSample>,
    window_work_ns: u128,
    window_delta_ns: u128,
    missed_frames: u64,
    total_frames: u64,
}

impl Default for FrameStatsTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameStatsTracker {
    /// Creates a new [`FrameStatsTracker`] with a 1-second rolling window.
    #[must_use]
    pub fn new() -> Self {
        Self::with_window_ns(DEFAULT_STATS_WINDOW_NS)
    }

    /// Creates a new [`FrameStatsTracker`] with a custom rolling window duration in nanoseconds.
    #[must_use]
    pub fn with_window_ns(window_duration_ns: u64) -> Self {
        Self {
            window_duration_ns: window_duration_ns.max(1),
            samples: VecDeque::new(),
            window_work_ns: 0,
            window_delta_ns: 0,
            missed_frames: 0,
            total_frames: 0,
        }
    }

    /// Records a single completed frame.
    ///
    /// - `work_time_ns`: Active CPU/GPU render work time spent producing the frame.
    /// - `frame_delta_ns`: Wall-clock interval since the previous frame.
    /// - `target_interval_ns`: Ideal frame period (`1_000_000_000 / target_fps`).
    pub fn record_frame(
        &mut self,
        work_time_ns: u64,
        frame_delta_ns: u64,
        target_interval_ns: u64,
    ) {
        self.total_frames += 1;

        if target_interval_ns > 0 {
            let delta_missed = (frame_delta_ns / target_interval_ns).saturating_sub(1);
            let work_missed = u64::from(work_time_ns > target_interval_ns);
            self.missed_frames += delta_missed.max(work_missed);
        }

        let sample = FrameSample {
            work_time_ns,
            frame_delta_ns,
        };
        self.samples.push_back(sample);
        self.window_work_ns += u128::from(work_time_ns);
        self.window_delta_ns += u128::from(frame_delta_ns);

        // Evict oldest samples while keeping the rolling window bounded to ~window_duration_ns
        // and always retaining at least the most recent sample.
        while self.samples.len() > 1 && self.window_delta_ns > u128::from(self.window_duration_ns) {
            if let Some(oldest) = self.samples.pop_front() {
                self.window_work_ns = self
                    .window_work_ns
                    .saturating_sub(u128::from(oldest.work_time_ns));
                self.window_delta_ns = self
                    .window_delta_ns
                    .saturating_sub(u128::from(oldest.frame_delta_ns));
            }
        }
    }

    /// Returns the measured active FPS over the current rolling window.
    #[must_use]
    pub fn active_fps(&self) -> f64 {
        if self.samples.is_empty() || self.window_delta_ns == 0 {
            return 0.0;
        }
        (self.samples.len() as f64) * 1_000_000_000.0 / (self.window_delta_ns as f64)
    }

    /// Returns the mean frame work time in milliseconds over the current rolling window.
    #[must_use]
    pub fn average_frame_time_ms(&self) -> f64 {
        if self.samples.is_empty() {
            return 0.0;
        }
        (self.window_work_ns as f64) / (self.samples.len() as f64) / 1_000_000.0
    }

    /// Returns cumulative missed frames recorded since creation or last [`FrameStatsTracker::reset`].
    #[must_use]
    pub fn missed_frames(&self) -> u64 {
        self.missed_frames
    }

    /// Returns cumulative frames recorded since creation or last [`FrameStatsTracker::reset`].
    #[must_use]
    pub fn total_frames(&self) -> u64 {
        self.total_frames
    }

    /// Returns the number of frame samples currently retained inside the rolling window.
    #[must_use]
    pub fn window_sample_count(&self) -> usize {
        self.samples.len()
    }

    /// Resets all rolling window samples and cumulative counters to zero.
    pub fn reset(&mut self) {
        self.samples.clear();
        self.window_work_ns = 0;
        self.window_delta_ns = 0;
        self.missed_frames = 0;
        self.total_frames = 0;
    }

    /// Copies the tracked render statistics into a [`TelemetrySnapshot`].
    pub fn apply_to_snapshot(&self, snapshot: &mut TelemetrySnapshot) {
        snapshot.active_fps = self.active_fps();
        snapshot.average_frame_time_ms = self.average_frame_time_ms();
        snapshot.render_missed_frames = self.missed_frames;
        snapshot.render_total_frames = self.total_frames;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_tracker_returns_zeros() {
        let tracker = FrameStatsTracker::new();
        assert_eq!(tracker.active_fps(), 0.0);
        assert_eq!(tracker.average_frame_time_ms(), 0.0);
        assert_eq!(tracker.missed_frames(), 0);
        assert_eq!(tracker.total_frames(), 0);
        assert_eq!(tracker.window_sample_count(), 0);
    }

    #[test]
    fn steady_60fps_computes_accurate_fps_and_frame_time() {
        let mut tracker = FrameStatsTracker::new();
        let target_60fps_ns = 16_666_667;
        let work_ns = 3_500_000; // 3.5 ms

        for _ in 0..120 {
            tracker.record_frame(work_ns, target_60fps_ns, target_60fps_ns);
        }

        assert_eq!(tracker.total_frames(), 120);
        assert_eq!(tracker.missed_frames(), 0);
        assert!((tracker.active_fps() - 60.0).abs() < 0.01);
        assert!((tracker.average_frame_time_ms() - 3.5).abs() < 1e-6);
        // Rolling 1s window should retain ~59-60 samples, not all 120.
        assert!(tracker.window_sample_count() <= 60);
        assert!(tracker.window_sample_count() >= 59);
    }

    #[test]
    fn rolling_window_adapts_when_fps_changes() {
        let mut tracker = FrameStatsTracker::new();
        let target_60 = 16_666_667;

        // First second at 60 FPS, 2ms work time.
        for _ in 0..60 {
            tracker.record_frame(2_000_000, target_60, target_60);
        }
        assert!((tracker.active_fps() - 60.0).abs() < 0.05);
        assert!((tracker.average_frame_time_ms() - 2.0).abs() < 1e-6);

        // Next second at 30 FPS, 10ms work time (evicts old 60 FPS samples).
        let delta_30 = 33_333_333;
        for _ in 0..35 {
            tracker.record_frame(10_000_000, delta_30, target_60);
        }
        assert!((tracker.active_fps() - 30.0).abs() < 0.05);
        assert!((tracker.average_frame_time_ms() - 10.0).abs() < 1e-6);
    }

    #[test]
    fn missed_frames_detection_handles_jitter_and_stalls() {
        let mut tracker = FrameStatsTracker::new();
        let target = 16_666_667;

        // Minor timer jitter (17.5ms) with fast work (4ms) is not a missed frame.
        tracker.record_frame(4_000_000, 17_500_000, target);
        assert_eq!(tracker.missed_frames(), 0);

        // Render work exceeded budget (20ms > 16.67ms) counts as 1 missed frame.
        tracker.record_frame(20_000_000, 20_000_000, target);
        assert_eq!(tracker.missed_frames(), 1);

        // 1 full skipped vsync (34ms delta, 25ms work) counts as 1 missed frame (not double-counted).
        tracker.record_frame(25_000_000, 34_000_000, target);
        assert_eq!(tracker.missed_frames(), 2);

        // Severe 3-frame stall (67ms delta) adds 3 missed frames.
        tracker.record_frame(4_000_000, 67_000_000, target);
        assert_eq!(tracker.missed_frames(), 5);

        // Zero target interval does not panic or add missed frames.
        tracker.record_frame(10_000_000, 50_000_000, 0);
        assert_eq!(tracker.missed_frames(), 5);
    }

    #[test]
    fn reset_and_snapshot_serialization() {
        let mut tracker = FrameStatsTracker::new();
        tracker.record_frame(5_000_000, 16_666_667, 16_666_667);

        let mut snap = TelemetrySnapshot {
            target_fps: 60.0,
            encode_skipped_frames: 2,
            encode_total_frames: 100,
            stream: OutputTelemetry {
                name: "Primary RTMP".into(),
                active: true,
                dropped_frames: 5,
                total_frames: 200,
                bitrate_kbps: 6000.0,
                ..OutputTelemetry::default()
            },
            ..TelemetrySnapshot::default()
        };
        tracker.apply_to_snapshot(&mut snap);
        assert_eq!(snap.render_total_frames, 1);
        assert!((snap.encode_skipped_percent() - 2.0).abs() < 1e-9);
        assert!((snap.stream.dropped_percent() - 2.5).abs() < 1e-9);

        let json = serde_json::to_string(&snap).expect("serialize snapshot");
        let parsed: TelemetrySnapshot = serde_json::from_str(&json).expect("deserialize snapshot");
        assert_eq!(snap, parsed);

        tracker.reset();
        assert_eq!(tracker.total_frames(), 0);
        assert_eq!(tracker.missed_frames(), 0);
        assert_eq!(tracker.active_fps(), 0.0);
        assert_eq!(tracker.average_frame_time_ms(), 0.0);
    }
}
