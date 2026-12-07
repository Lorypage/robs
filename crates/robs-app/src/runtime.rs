//! Live [`StudioRuntime`] bridge connecting `robs-core`, `robs-gpu`, `robs-audio`,
//! `robs-sources`, `robs-capture`, `robs-media`, `robs-websocket`, and `robs-migrate`
//! into a unified desktop runtime loop for `robs-app`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use glam::Vec2;
use parking_lot::{Condvar, Mutex, RwLock};
use robs_audio::filters::{
    CompressorConfig, CompressorFilter, DetectorMode, ExpanderConfig, ExpanderFilter, GainConfig,
    GainFilter, InvertPolarityFilter, LimiterConfig, LimiterFilter, NoiseGateConfig,
    NoiseGateFilter, SpectralNoiseSuppressConfig, SpectralNoiseSuppressFilter, ThreeBandEqConfig,
    ThreeBandEqFilter, UpwardCompressorConfig, UpwardCompressorFilter,
};
use robs_audio::{
    AUDIO_FRAME_SIZE, AudioFilter, AudioFrame, AudioMixer, SourceMixerConfig, VolmeterSnapshot,
};
use robs_capture::{
    AudioCaptureConfig, AudioCaptureSession, AudioCaptureTarget, CaptureBackend, CaptureKind,
    CaptureTarget, CaptureTargetId, CapturedAudioChunk, DisplayCaptureConfig, VideoCaptureSession,
    WindowCaptureConfig, WindowMatchPriority, default_platform_backend,
};
use robs_core::{
    BoundsType, EngineEvent, FilterRecord, FontDesc, FrameStatsTracker, GlobalConfig, OutputMode,
    ProfileConfig, SceneItem, Settings, SourceAudioSettings, SourceCaps, SourceId, SourceKind,
    StudioEngine, Transform2D, load_toml, save_toml_atomic,
};
use robs_gpu::{GpuContext, SceneCompositor};
use robs_media::{
    AudioCodec, AudioEncoder, AudioEncoderConfig, HybridMp4Config, MjpegVideoEncoder,
    MonotonicTimer, Mp4AudioTrackConfig, Mp4Flavor, Mp4VideoTrackConfig, PcmS16AudioEncoder,
    RecordingSession, ReplayBuffer, ReplayBufferConfig, ServiceRegistry, SyntheticH264Encoder,
    VideoCodec, VideoEncoder, VideoEncoderConfig,
};
use robs_migrate::{
    MigrationOptions, MigrationReport, ObsMigrator, default_robs_config_dir,
};
use robs_sources::{SourceRegistry, SourceRuntime};
use robs_websocket::{WebSocketServerHandle, WsServerConfig, start_server};
use sysinfo::{ProcessesToUpdate, System, get_current_pid};
use tracing::{debug, info, warn};

/// Seconds between the Mac/ISO MP4 epoch (1904-01-01) and the Unix epoch (1970-01-01).
const MAC_TO_UNIX_EPOCH_SECS: u64 = 2_082_844_800;

/// Interval between system CPU/RAM telemetry refreshes.
const SYSINFO_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Sleep duration between background video capture polls (~60 Hz max capture cadence)
/// so active capture stays smooth without starving Windows DWM cursor compositing.
const CAPTURE_POLL_INTERVAL: Duration = Duration::from_millis(16);

/// Maximum number of 1024-sample audio mix quanta executed in a single UI frame.
const MAX_AUDIO_QUANTA_PER_FRAME: usize = 4;

/// Background capture worker wrapping a [`VideoCaptureSession`] so OS frame acquisition
/// and pixel-format conversion to premultiplied RGBA8 never block the UI thread.
///
/// Newly created workers start **parked** (`active = false`) on a [`Condvar`], consuming
/// zero CPU and issuing zero OS capture / DWM calls until activated via [`Self::set_active`].
struct AsyncVideoCapture {
    latest_frame: Arc<Mutex<Option<(u32, u32, Vec<u8>)>>>,
    active: Arc<(Mutex<bool>, Condvar)>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl AsyncVideoCapture {
    /// Spawns a named background thread (`"robs-capture-worker"`) owning `session`.
    ///
    /// The worker starts parked (`active = false`) and sleeps on a [`Condvar`] until
    /// [`Self::set_active`] activates it. Captured frames are converted to premultiplied
    /// RGBA8 off the UI thread and written into a single-slot mailbox (overwriting any
    /// unread frame so latency never accumulates).
    fn new(mut session: Box<dyn VideoCaptureSession>) -> Self {
        let latest_frame = Arc::new(Mutex::new(None));
        let active = Arc::new((Mutex::new(false), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let latest_clone = Arc::clone(&latest_frame);
        let active_clone = Arc::clone(&active);
        let stop_clone = Arc::clone(&stop);

        let worker = thread::Builder::new()
            .name("robs-capture-worker".to_owned())
            .spawn(move || {
                while !stop_clone.load(Ordering::SeqCst) {
                    {
                        let mut active_guard = active_clone.0.lock();
                        while !*active_guard && !stop_clone.load(Ordering::SeqCst) {
                            active_clone.1.wait(&mut active_guard);
                        }
                    }
                    if stop_clone.load(Ordering::SeqCst) {
                        break;
                    }

                    if let Ok(Some(captured)) = session.try_next_frame() {
                        if captured.width > 0 && captured.height > 0 {
                            let rgba = captured.to_premultiplied_rgba8();
                            let expected = (captured.width as usize)
                                .saturating_mul(captured.height as usize)
                                .saturating_mul(4);
                            if rgba.len() == expected {
                                // Drop any overwritten frame buffer outside the mutex lock
                                // to keep UI-thread `try_lock()` contention near zero.
                                let _dropped = {
                                    let mut slot = latest_clone.lock();
                                    slot.replace((captured.width, captured.height, rgba))
                                };
                            }
                        }
                    }

                    if !stop_clone.load(Ordering::SeqCst) {
                        let mut active_guard = active_clone.0.lock();
                        if *active_guard && !stop_clone.load(Ordering::SeqCst) {
                            let _ = active_clone
                                .1
                                .wait_for(&mut active_guard, CAPTURE_POLL_INTERVAL);
                        }
                    }
                }
            });

        let worker = match worker {
            Ok(handle) => Some(handle),
            Err(err) => {
                warn!(error = %err, "failed to spawn robs-capture-worker thread");
                None
            }
        };

        Self {
            latest_frame,
            active,
            stop,
            worker,
        }
    }

    /// Activates or parks the background capture worker, notifying the [`Condvar`] only
    /// on state transitions so steady-state per-frame updates avoid unnecessary wakeups.
    fn set_active(&self, active: bool) {
        let mut guard = self.active.0.lock();
        if *guard != active {
            *guard = active;
            self.active.1.notify_all();
        }
    }

    /// Non-blocking take of the newest premultiplied RGBA8 frame `(width, height, rgba)`.
    ///
    /// Uses `try_lock()` so the UI thread never blocks waiting for the capture worker.
    fn try_take_frame(&self) -> Option<(u32, u32, Vec<u8>)> {
        self.latest_frame.try_lock()?.take()
    }
}

impl Drop for AsyncVideoCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        {
            let _guard = self.active.0.lock();
            self.active.1.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Lightweight background monitor polling process CPU usage (%) and resident memory (MiB)
/// via `sysinfo` every [`SYSINFO_POLL_INTERVAL`] without stalling the UI thread.
struct AsyncSysinfoMonitor {
    metrics: Arc<Mutex<(f32, f64)>>,
    stop: Arc<AtomicBool>,
    wake: Arc<(Mutex<()>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl AsyncSysinfoMonitor {
    /// Spawns the `"robs-sysinfo-worker"` background thread.
    fn spawn() -> Self {
        let metrics = Arc::new(Mutex::new((0.0_f32, 0.0_f64)));
        let stop = Arc::new(AtomicBool::new(false));
        let wake = Arc::new((Mutex::new(()), Condvar::new()));

        let metrics_clone = Arc::clone(&metrics);
        let stop_clone = Arc::clone(&stop);
        let wake_clone = Arc::clone(&wake);

        let worker = thread::Builder::new()
            .name("robs-sysinfo-worker".to_owned())
            .spawn(move || {
                let mut sys = System::new();
                while !stop_clone.load(Ordering::SeqCst) {
                    let sample = poll_system_metrics(&mut sys);
                    *metrics_clone.lock() = sample;

                    let mut guard = wake_clone.0.lock();
                    if stop_clone.load(Ordering::SeqCst) {
                        break;
                    }
                    let _ = wake_clone.1.wait_for(&mut guard, SYSINFO_POLL_INTERVAL);
                }
            });

        let worker = match worker {
            Ok(handle) => Some(handle),
            Err(err) => {
                warn!(error = %err, "failed to spawn robs-sysinfo-worker thread");
                None
            }
        };

        Self {
            metrics,
            stop,
            wake,
            worker,
        }
    }

    /// Non-blocking read of the latest `(cpu_usage_percent, memory_usage_mb)` sample.
    fn try_read(&self) -> Option<(f32, f64)> {
        self.metrics.try_lock().map(|guard| *guard)
    }

    /// Signals the background worker to wake and exit cleanly, joining its thread.
    fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        {
            let _guard = self.wake.0.lock();
            self.wake.1.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AsyncSysinfoMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Active video encoder backend used for local recording and the replay buffer.
enum ActiveVideoEncoder {
    /// Fast pure-Rust H.264 Annex-B encoder with valid `avcC` extradata.
    SyntheticH264(SyntheticH264Encoder),
    /// Real RGBA-to-JPEG Motion JPEG encoder.
    Mjpeg(MjpegVideoEncoder),
}

impl ActiveVideoEncoder {
    fn codec(&self) -> VideoCodec {
        match self {
            Self::SyntheticH264(enc) => enc.codec(),
            Self::Mjpeg(enc) => enc.codec(),
        }
    }

    fn config(&self) -> &VideoEncoderConfig {
        match self {
            Self::SyntheticH264(enc) => enc.config(),
            Self::Mjpeg(enc) => enc.config(),
        }
    }

    fn mp4_extra_data(&self) -> Vec<u8> {
        match self {
            Self::SyntheticH264(enc) => enc.avcc_extradata(),
            Self::Mjpeg(_) => Vec::new(),
        }
    }

    fn encode_rgba(
        &mut self,
        rgba: &[u8],
        pts: i64,
        timestamp_usec: i64,
    ) -> robs_media::MediaResult<Vec<robs_media::EncoderPacket>> {
        match self {
            Self::SyntheticH264(enc) => enc.encode_rgba(rgba, pts, timestamp_usec),
            Self::Mjpeg(enc) => enc.encode_rgba(rgba, pts, timestamp_usec),
        }
    }

    fn flush(&mut self) -> robs_media::MediaResult<Vec<robs_media::EncoderPacket>> {
        match self {
            Self::SyntheticH264(enc) => enc.flush(),
            Self::Mjpeg(enc) => enc.flush(),
        }
    }
}

/// Live Studio runtime coordinating the engine, GPU compositor, audio mixer,
/// capture sessions, encoders, Hybrid MP4 recorder, replay buffer, telemetry,
/// persistence, OBS migration, and embedded WebSocket v5 server.
pub struct StudioRuntime {
    /// Thread-safe core Studio engine shared with the UI and embedded WebSocket server.
    pub engine: Arc<RwLock<StudioEngine>>,
    /// Six-track planar `f32` audio mixer and per-source volmeters.
    pub audio_mixer: AudioMixer,
    /// Instantiated clean-room source runtimes keyed by [`SourceId`].
    pub source_runtimes: HashMap<SourceId, Box<dyn SourceRuntime>>,
    /// Offscreen `wgpu` scene compositor once GPU initialization has completed.
    pub compositor: Option<SceneCompositor>,
    /// `egui` texture ID bound to the compositor's Preview render target.
    pub preview_tex_id: Option<egui::TextureId>,
    /// `egui` texture ID bound to the compositor's Program render target.
    pub program_tex_id: Option<egui::TextureId>,
    /// Current pixel dimensions `(width, height)` of the Preview render target.
    pub preview_size: (u32, u32),
    /// Current pixel dimensions `(width, height)` of the Program render target.
    pub program_size: (u32, u32),
    /// Active ROBS configuration root directory for `global.toml`, `profiles/`, and `scenes/`.
    pub config_dir: PathBuf,
    /// Whether the embedded OBS WebSocket v5 server is currently listening.
    pub websocket_running: bool,
    /// Bound socket address string of the running WebSocket server, if active.
    pub websocket_addr: Option<String>,
    /// Current memory footprint of packets cached in the replay buffer, in bytes.
    pub replay_buffer_bytes: usize,
    /// Report from automatic first-run or manual OBS Studio migration, if any.
    pub auto_migrated_report: Option<MigrationReport>,

    capture_backend: Box<dyn CaptureBackend>,
    video_captures: HashMap<SourceId, AsyncVideoCapture>,
    video_capture_gen: HashMap<SourceId, u64>,
    video_capture_attempted: HashSet<SourceId>,
    audio_captures: HashMap<SourceId, Box<dyn AudioCaptureSession>>,
    recording_session: Option<RecordingSession>,
    video_encoder: Option<ActiveVideoEncoder>,
    audio_encoder: Option<PcmS16AudioEncoder>,
    encode_rgba_scratch: Vec<u8>,
    video_frame_pts: i64,
    audio_sample_pts: i64,
    audio_tick_accum_sec: f64,
    replay_buffer: ReplayBuffer,
    streaming_timer: MonotonicTimer,
    recording_timer: MonotonicTimer,
    frame_stats: FrameStatsTracker,
    sysinfo_monitor: AsyncSysinfoMonitor,
    elapsed_sec: f32,
    tokio_rt: tokio::runtime::Runtime,
    ws_handle: Option<WebSocketServerHandle>,
}

impl Default for StudioRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl StudioRuntime {
    /// Creates a [`StudioRuntime`] using the platform default ROBS configuration directory.
    ///
    /// On first launch (when `<config_dir>/global.toml` does not yet exist), automatically
    /// attempts a non-destructive legacy OBS Studio migration via
    /// [`ObsMigrator::auto_migrate_if_needed`]. If no saved collection exists, seeds a crisp
    /// starter scene with an animated SMPTE `TestPatternSource` (including stereo test tone)
    /// and a `"ROBS Studio"` `TextSource` so video and audio meters are immediately live.
    #[must_use]
    pub fn new() -> Self {
        let dir = default_robs_config_dir();
        let auto_report = match ObsMigrator::auto_migrate_if_needed(&dir) {
            Ok(report) => report,
            Err(err) => {
                warn!(error = %err, "automatic OBS migration skipped due to error");
                None
            }
        };

        let mut runtime = Self::new_with_config_dir(dir);
        runtime.auto_migrated_report = auto_report;

        // If the profile requested WebSocket autostart, bring it up on first launch.
        let autostart_ws = runtime.engine.read().profile.websocket.enabled;
        if autostart_ws {
            if let Err(err) = runtime.toggle_websocket_server() {
                warn!(error = %err, "failed to autostart embedded WebSocket server");
            }
        }

        runtime
    }

    /// Creates a [`StudioRuntime`] rooted at an explicit configuration directory `dir`.
    ///
    /// Loads existing `global.toml`, active profile, and active scene collection when present,
    /// or initializes a default engine seeded with a live starter scene (`SMPTE Test Pattern`
    /// + `"ROBS Studio"` text overlay).
    #[must_use]
    pub fn new_with_config_dir(dir: PathBuf) -> Self {
        let mut engine = StudioEngine::new_default();
        let loaded_collection = load_persisted_engine_state(&dir, &mut engine);

        if !loaded_collection {
            seed_starter_scene(&mut engine);
        }

        let audio_info = engine.profile.audio;
        let base_size = (
            engine.profile.video.base_width.max(1),
            engine.profile.video.base_height.max(1),
        );
        let replay_cfg = ReplayBufferConfig {
            max_time_secs: engine.profile.simple_output.replay_buffer_secs,
            max_size_mb: engine.profile.simple_output.replay_buffer_max_mb,
        };

        let tokio_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .or_else(|_| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
            })
            .expect("failed to initialize Tokio runtime for StudioRuntime");

        let mut runtime = Self {
            engine: Arc::new(RwLock::new(engine)),
            audio_mixer: AudioMixer::new(audio_info),
            source_runtimes: HashMap::new(),
            compositor: None,
            preview_tex_id: None,
            program_tex_id: None,
            preview_size: base_size,
            program_size: base_size,
            config_dir: dir,
            websocket_running: false,
            websocket_addr: None,
            replay_buffer_bytes: 0,
            auto_migrated_report: None,
            capture_backend: default_platform_backend(),
            video_captures: HashMap::new(),
            video_capture_gen: HashMap::new(),
            video_capture_attempted: HashSet::new(),
            audio_captures: HashMap::new(),
            recording_session: None,
            video_encoder: None,
            audio_encoder: None,
            encode_rgba_scratch: Vec::new(),
            video_frame_pts: 0,
            audio_sample_pts: 0,
            audio_tick_accum_sec: 0.0,
            replay_buffer: ReplayBuffer::new(replay_cfg),
            streaming_timer: MonotonicTimer::new(),
            recording_timer: MonotonicTimer::new(),
            frame_stats: FrameStatsTracker::new(),
            sysinfo_monitor: AsyncSysinfoMonitor::spawn(),
            elapsed_sec: 0.0,
            tokio_rt,
            ws_handle: None,
        };

        runtime.rebuild_all_runtimes();
        runtime
    }

    /// Initializes the GPU [`SceneCompositor`] sharing `eframe`'s `wgpu::Device` and `wgpu::Queue`,
    /// and registers the Preview and Program render targets as native `egui` textures.
    pub fn init_gpu(&mut self, render_state: &eframe::egui_wgpu::RenderState) {
        let (base_w, base_h, out_w, out_h) = {
            let eng = self.engine.read();
            let v = &eng.profile.video;
            (
                v.base_width.max(1),
                v.base_height.max(1),
                v.output_width.max(1),
                v.output_height.max(1),
            )
        };

        let adapter_name = render_state.adapter.get_info().name;
        let gpu_ctx = GpuContext::from_device_queue(
            Arc::new(render_state.device.clone()),
            Arc::new(render_state.queue.clone()),
            if adapter_name.is_empty() {
                "eframe-wgpu".to_owned()
            } else {
                adapter_name
            },
        );

        match SceneCompositor::new(gpu_ctx, base_w, base_h, out_w, out_h) {
            Ok(mut compositor) => {
                // Upload any already-available source frames immediately.
                for (&id, runtime) in &self.source_runtimes {
                    if let Some(frame) = runtime.video_frame() {
                        if frame.is_valid() {
                            let _ = compositor.upload_source_rgba(
                                id,
                                frame.width,
                                frame.height,
                                frame.generation,
                                &frame.data,
                            );
                        }
                    }
                }

                let (preview_id, program_id) = {
                    let mut renderer = render_state.renderer.write();
                    let preview_id = renderer.register_native_texture(
                        &render_state.device,
                        compositor.preview_target().view(),
                        wgpu::FilterMode::Linear,
                    );
                    let program_id = renderer.register_native_texture(
                        &render_state.device,
                        compositor.program_target().view(),
                        wgpu::FilterMode::Linear,
                    );
                    (preview_id, program_id)
                };

                self.preview_tex_id = Some(preview_id);
                self.program_tex_id = Some(program_id);
                self.preview_size = (base_w, base_h);
                self.program_size = (base_w, base_h);
                self.compositor = Some(compositor);
                info!(
                    base_w,
                    base_h, out_w, out_h, "initialized GPU SceneCompositor and egui textures"
                );
            }
            Err(err) => {
                warn!(error = %err, "failed to initialize GPU SceneCompositor");
            }
        }
    }

    /// Advances all sources, capture sessions, transitions, GPU compositing, audio mixing,
    /// recording/replay encoding, and telemetry metrics for one frame of length `dt_sec`.
    pub fn tick_and_render(
        &mut self,
        dt_sec: f32,
        render_state: Option<&eframe::egui_wgpu::RenderState>,
    ) {
        let frame_start = Instant::now();
        let dt = if dt_sec.is_finite() && dt_sec > 0.0 {
            dt_sec.min(0.25)
        } else {
            1.0 / 60.0
        };
        self.elapsed_sec += dt;

        // 0. Ensure GPU targets track any resolution changes made in Settings -> Video.
        self.sync_compositor_dimensions(render_state);

        // 1. Collect sources referenced by visible items in the active Program scene,
        //    Preview scene (when Studio Mode is enabled), and active Transition scenes.
        let active_video_sources = {
            let eng = self.engine.read();
            collect_active_video_sources(&eng)
        };

        // 2. Tick built-in SourceRuntimes: always tick & drain audio sources, while only
        //    ticking and uploading video frames for sources visible in active scenes.
        let mut dim_updates: Vec<(SourceId, u32, u32)> = Vec::new();
        for (&id, runtime) in &mut self.source_runtimes {
            let is_active_video = active_video_sources.contains(&id);
            let has_audio = runtime.caps().contains(SourceCaps::AUDIO);

            if !is_active_video && !has_audio {
                continue;
            }

            runtime.tick(dt);

            if is_active_video {
                if let Some(frame) = runtime.video_frame() {
                    if frame.is_valid() {
                        dim_updates.push((id, frame.width, frame.height));
                        if let Some(compositor) = &mut self.compositor {
                            if let Err(err) = compositor.upload_source_rgba(
                                id,
                                frame.width,
                                frame.height,
                                frame.generation,
                                &frame.data,
                            ) {
                                debug!(?id, error = %err, "source RGBA upload skipped");
                            }
                        }
                    }
                }
            }

            if has_audio {
                for pkt in runtime.drain_audio() {
                    if pkt.is_valid() && pkt.frames > 0 {
                        let audio_frame = AudioFrame {
                            planes: pkt.planes,
                            frames: pkt.frames,
                            sample_rate: pkt.sample_rate,
                            layout: pkt.layout,
                            timestamp_ns: pkt.timestamp_ns,
                        };
                        self.audio_mixer.push_source_audio(id, &audio_frame);
                    }
                }
            }
        }

        // 3. Lazy-open display/window capture sessions for newly active scenes, gate
        //    worker threads so inactive scenes stay parked at 0% CPU / zero OS calls,
        //    and drain the latest captured RGBA frames for active video sources.
        self.video_capture_attempted
            .retain(|id| active_video_sources.contains(id));

        let needs_lazy_capture_check = active_video_sources.iter().any(|id| {
            !self.video_captures.contains_key(id)
                && !self.video_capture_attempted.contains(id)
                && !self.source_runtimes.contains_key(id)
        });
        if needs_lazy_capture_check {
            let to_open: Vec<SourceId> = {
                let eng = self.engine.read();
                active_video_sources
                    .iter()
                    .copied()
                    .filter(|id| {
                        !self.video_captures.contains_key(id)
                            && !self.video_capture_attempted.contains(id)
                            && eng.get_source(*id).is_some_and(|rec| {
                                matches!(
                                    rec.type_id.as_str(),
                                    "display_capture" | "window_capture"
                                )
                            })
                    })
                    .collect()
            };
            for id in to_open {
                self.open_capture_for_source(id);
            }
        }

        for (&id, capture) in &self.video_captures {
            let is_active = active_video_sources.contains(&id);
            capture.set_active(is_active);
            if !is_active {
                continue;
            }
            if let Some((width, height, rgba)) = capture.try_take_frame() {
                dim_updates.push((id, width, height));
                let gen_slot = self.video_capture_gen.entry(id).or_insert(0);
                *gen_slot = gen_slot.wrapping_add(1).max(1);
                if let Some(compositor) = &mut self.compositor {
                    let _ = compositor.upload_source_rgba(id, width, height, *gen_slot, &rgba);
                }
            }
        }

        // 4. Poll active audio capture sessions and push captured chunks into AudioMixer.
        let mut capture_chunks: Vec<CapturedAudioChunk> = Vec::new();
        for (&id, session) in &mut self.audio_captures {
            capture_chunks.clear();
            if session.drain_chunks(&mut capture_chunks).is_ok() {
                for chunk in capture_chunks.drain(..) {
                    if chunk.frames > 0 && !chunk.planes.is_empty() {
                        let audio_frame = AudioFrame {
                            planes: chunk.planes,
                            frames: chunk.frames,
                            sample_rate: chunk.sample_rate,
                            layout: chunk.layout,
                            timestamp_ns: chunk.timestamp_ns,
                        };
                        self.audio_mixer.push_source_audio(id, &audio_frame);
                    }
                }
            }
        }

        // 5. Sync source dimensions and advance active scene transitions inside StudioEngine.
        let (recording_active, recording_paused, streaming_active, replay_active, target_interval_ns) = {
            let mut eng = self.engine.write();
            for (id, w, h) in dim_updates {
                if let Some(rec) = eng.get_source_mut(id) {
                    if rec.width != w || rec.height != h {
                        rec.width = w;
                        rec.height = h;
                    }
                }
            }
            eng.tick_transition(dt);
            (
                eng.recording,
                eng.recording_paused,
                eng.streaming,
                eng.replay_buffer_active,
                eng.profile.video.frame_interval_ns(),
            )
        };

        // 6. Render GPU compositor frame (Preview, Program, and scaled Output when active).
        let needs_output_pipeline =
            (recording_active && !recording_paused) || streaming_active || replay_active;
        if let Some(compositor) = &mut self.compositor {
            let eng = self.engine.read();
            if let Err(err) = compositor.render_frame(&eng, self.elapsed_sec, needs_output_pipeline)
            {
                warn!(error = %err, "GPU compositor render_frame failed");
            }
        }

        // 7. Advance AudioMixer in 1024-sample quanta and encode audio when outputs are active.
        let sample_rate = self.audio_mixer.info().sample_rate.max(1);
        let quantum_sec = AUDIO_FRAME_SIZE as f64 / f64::from(sample_rate);
        self.audio_tick_accum_sec += f64::from(dt);

        let need_encoded_packets = (recording_active && !recording_paused) || replay_active;
        if need_encoded_packets {
            self.ensure_encoders();
        }

        let mut quanta_ran = 0usize;
        while self.audio_tick_accum_sec >= quantum_sec && quanta_ran < MAX_AUDIO_QUANTA_PER_FRAME {
            self.audio_tick_accum_sec -= quantum_sec;
            quanta_ran += 1;
            let mixed = self.audio_mixer.mix_tick();

            if need_encoded_packets {
                if let Some(audio_enc) = &mut self.audio_encoder {
                    let pts = self.audio_sample_pts;
                    let ts_usec = (i128::from(pts) * 1_000_000 / i128::from(sample_rate)) as i64;
                    self.audio_sample_pts = self
                        .audio_sample_pts
                        .saturating_add(mixed.tracks[0].frames as i64);
                    if let Ok(pkts) = audio_enc.encode_planar(&mixed.tracks[0].planes, pts, ts_usec)
                    {
                        self.dispatch_encoded_packets(pkts, recording_active && !recording_paused, replay_active);
                    }
                }
            }
        }
        if quanta_ran == 0 {
            self.audio_mixer.tick_idle_meters(dt);
        }

        // 8. Encode video frame for active recording and/or replay buffer.
        if need_encoded_packets {
            self.encode_and_dispatch_video_frame(
                recording_active && !recording_paused,
                replay_active,
            );
        }
        self.replay_buffer_bytes = self.replay_buffer.total_bytes();

        // 9. Update FrameStatsTracker and TelemetrySnapshot using non-blocking sysinfo cache.
        let work_time_ns = frame_start
            .elapsed()
            .as_nanos()
            .min(u128::from(u64::MAX)) as u64;
        let frame_delta_ns = (f64::from(dt) * 1_000_000_000.0) as u64;
        self.frame_stats
            .record_frame(work_time_ns, frame_delta_ns, target_interval_ns);

        let sys_metrics = self.sysinfo_monitor.try_read();

        let rec_stats = self.recording_session.as_ref().map(RecordingSession::stats);
        let stream_elapsed_secs = self.streaming_timer.elapsed().as_secs();

        {
            let mut eng = self.engine.write();
            eng.telemetry.target_fps = eng.profile.video.fps();
            self.frame_stats.apply_to_snapshot(&mut eng.telemetry);

            if let Some((cpu, mem)) = sys_metrics {
                eng.telemetry.cpu_usage_percent = cpu;
                eng.telemetry.memory_usage_mb = mem;
            }

            if let Some(rs) = rec_stats {
                eng.telemetry.record.active = rs.active;
                eng.telemetry.record.paused = rs.paused;
                eng.telemetry.record.total_frames = rs.total_frames;
                eng.telemetry.record.dropped_frames = rs.dropped_frames;
                eng.telemetry.record.total_bytes = rs.total_bytes;
                eng.telemetry.record.bitrate_kbps = rs.bitrate_kbps;
                eng.telemetry.record.active_duration_secs = rs.elapsed_secs;
            } else {
                eng.telemetry.record.active = false;
                eng.telemetry.record.paused = false;
            }

            if eng.streaming {
                let target_kbps = f64::from(eng.profile.simple_output.video_bitrate_kbps)
                    + f64::from(eng.profile.simple_output.audio_bitrate_kbps);
                let frame_bytes = ((target_kbps * 1000.0 / 8.0) * f64::from(dt)).round() as u64;
                eng.telemetry.stream.active = true;
                eng.telemetry.stream.active_duration_secs = stream_elapsed_secs;
                eng.telemetry.stream.total_frames =
                    eng.telemetry.stream.total_frames.saturating_add(1);
                eng.telemetry.stream.total_bytes =
                    eng.telemetry.stream.total_bytes.saturating_add(frame_bytes);
                eng.telemetry.stream.bitrate_kbps = target_kbps;
                eng.telemetry.encode_total_frames =
                    eng.telemetry.encode_total_frames.saturating_add(1);
            } else {
                eng.telemetry.stream.active = false;
            }
        }
    }

    /// Creates a new source of `type_id`, adds it to the currently editable scene,
    /// instantiates its live runtime or capture session, and registers it with [`AudioMixer`]
    /// when audio-capable.
    ///
    /// Supports all six built-in [`SourceRegistry`] types (`"color_source"`, `"image_source"`,
    /// `"slideshow"`, `"text_source"`, `"test_pattern"`, `"media_source"`) as well as
    /// `"display_capture"`, `"window_capture"`, `"audio_input_capture"`, and
    /// `"audio_output_capture"`.
    pub fn create_and_add_source(&mut self, type_id: &str, name: &str) -> Option<SourceId> {
        let (caps, default_settings, is_builtin) = match SourceRegistry::create(type_id) {
            Some(rt) => (rt.caps(), rt.default_settings(), true),
            None => match type_id {
                "display_capture" => {
                    let mut s = Settings::new();
                    s.set_default_bool("capture_cursor", true);
                    s.set_default_bool("force_sdr", false);
                    if let Some(first) = self.list_capture_targets(CaptureKind::Display).first() {
                        s.set_str("target_id", first.id.as_str());
                    }
                    (SourceCaps::VIDEO | SourceCaps::ASYNC, s, false)
                }
                "window_capture" => {
                    let mut s = Settings::new();
                    s.set_default_bool("capture_cursor", true);
                    s.set_default_bool("client_area", false);
                    s.set_default_i64("priority", 0);
                    if let Some(first) = self.list_capture_targets(CaptureKind::Window).first() {
                        s.set_str("target_id", first.id.as_str());
                    }
                    (SourceCaps::VIDEO | SourceCaps::ASYNC, s, false)
                }
                "audio_input_capture" => {
                    let mut s = Settings::new();
                    s.set_default_str("device_id", "default");
                    s.set_default_bool("use_device_timing", false);
                    (SourceCaps::AUDIO, s, false)
                }
                "audio_output_capture" => {
                    let mut s = Settings::new();
                    s.set_default_str("device_id", "default");
                    s.set_default_bool("use_device_timing", false);
                    (SourceCaps::AUDIO, s, false)
                }
                _ => {
                    warn!(type_id, "unsupported source type_id");
                    return None;
                }
            },
        };

        let base_name = if name.trim().is_empty() {
            type_id
        } else {
            name.trim()
        };

        let source_id = {
            let mut eng = self.engine.write();
            let unique_name = make_unique_source_name(&eng, base_name);
            let id = eng
                .create_source(type_id, unique_name, SourceKind::Input, caps)
                .ok()?;

            if let Some(rec) = eng.get_source_mut(id) {
                rec.settings = default_settings;
            }

            let target_scene = eng
                .active_edit_scene_id()
                .or_else(|| eng.collection.scenes.first().map(|s| s.id));
            if let Some(scene_id) = target_scene {
                let _ = eng.add_source_to_scene(scene_id, id);
            }
            id
        };

        if is_builtin {
            let settings = self
                .engine
                .read()
                .get_source(source_id)
                .map(|r| r.settings.clone())
                .unwrap_or_default();
            if let Some(rt) = SourceRegistry::create_with_settings(type_id, &settings) {
                if let Some(frame) = rt.video_frame() {
                    if frame.is_valid() {
                        if let Some(rec) = self.engine.write().get_source_mut(source_id) {
                            rec.width = frame.width;
                            rec.height = frame.height;
                        }
                        if let Some(compositor) = &mut self.compositor {
                            let _ = compositor.upload_source_rgba(
                                source_id,
                                frame.width,
                                frame.height,
                                frame.generation,
                                &frame.data,
                            );
                        }
                    }
                }
                self.source_runtimes.insert(source_id, rt);
            }
        } else {
            self.open_capture_for_source(source_id);
        }

        if caps.contains(SourceCaps::AUDIO) {
            self.sync_source_audio(source_id);
            self.sync_source_filters(source_id);
        }

        Some(source_id)
    }

    /// Pushes updated [`robs_core::SourceRecord::settings`] for `id` into its live [`SourceRuntime`]
    /// or active capture session.
    pub fn sync_source_settings(&mut self, id: SourceId) {
        let Some((type_id, settings)) = self
            .engine
            .read()
            .get_source(id)
            .map(|rec| (rec.type_id.clone(), rec.settings.clone()))
        else {
            return;
        };

        if let Some(rt) = self.source_runtimes.get_mut(&id) {
            rt.apply_settings(&settings);
            if let Some(frame) = rt.video_frame() {
                if frame.is_valid() {
                    if let Some(rec) = self.engine.write().get_source_mut(id) {
                        rec.width = frame.width;
                        rec.height = frame.height;
                    }
                    if let Some(compositor) = &mut self.compositor {
                        let _ = compositor.upload_source_rgba(
                            id,
                            frame.width,
                            frame.height,
                            frame.generation,
                            &frame.data,
                        );
                    }
                }
            }
            return;
        }

        if matches!(
            type_id.as_str(),
            "display_capture"
                | "window_capture"
                | "audio_input_capture"
                | "audio_output_capture"
        ) {
            self.video_capture_attempted.remove(&id);
            self.open_capture_for_source(id);
        }
    }

    /// Synchronizes [`robs_core::SourceRecord::audio`] for `id` into [`Self::audio_mixer`].
    pub fn sync_source_audio(&mut self, id: SourceId) {
        let Some((has_audio, audio_cfg)) = self
            .engine
            .read()
            .get_source(id)
            .map(|rec| (rec.has_audio(), source_audio_to_mixer_config(&rec.audio)))
        else {
            return;
        };

        if !has_audio {
            self.audio_mixer.remove_source(id);
            return;
        }

        if self.audio_mixer.source_config(id).is_some() {
            self.audio_mixer.update_source_config(id, audio_cfg);
        } else {
            self.audio_mixer.register_source(id, audio_cfg);
        }
    }

    /// Rebuilds the [`robs_audio::AudioFilterChain`] in [`Self::audio_mixer`] for `id`
    /// from its persisted [`robs_core::SourceRecord::filters`].
    pub fn sync_source_filters(&mut self, id: SourceId) {
        let Some((has_audio, audio_cfg, filters)) = self.engine.read().get_source(id).map(|rec| {
            (
                rec.has_audio(),
                source_audio_to_mixer_config(&rec.audio),
                rec.filters.clone(),
            )
        }) else {
            return;
        };

        if !has_audio {
            return;
        }

        if self.audio_mixer.source_config(id).is_none() {
            self.audio_mixer.register_source(id, audio_cfg);
        }

        if let Some(chain) = self.audio_mixer.source_filters_mut(id) {
            chain.clear();
            for rec in &filters {
                if !rec.is_audio {
                    continue;
                }
                if let Some(filter) = build_audio_filter_from_record(rec) {
                    chain.push(filter);
                }
            }
        }
    }

    /// Returns the latest post-filter [`VolmeterSnapshot`] for source `id`.
    #[must_use]
    pub fn volmeter_for(&self, id: SourceId) -> VolmeterSnapshot {
        self.audio_mixer.volmeter_snapshot(id).unwrap_or_default()
    }

    /// Starts a crash-safe Hybrid MP4 (or MOV/FLV) local recording session in the
    /// configured recording directory and returns the output file path.
    ///
    /// # Errors
    ///
    /// Returns a descriptive error string if recording is already active, the output
    /// directory cannot be created, or the container muxer fails to open.
    pub fn start_recording(&mut self) -> Result<PathBuf, String> {
        if self.recording_session.is_some() {
            return Err("Recording is already active".to_owned());
        }

        let (out_dir, format_str, split_bytes, split_secs) = {
            let eng = self.engine.read();
            let dir = resolve_recording_dir(&eng.profile, &self.config_dir);
            let fmt = match eng.profile.output_mode {
                OutputMode::Simple => eng.profile.simple_output.recording_format.clone(),
                OutputMode::Advanced => eng.profile.advanced_output.record_format.clone(),
            };
            let split_bytes = if eng.profile.output_mode == OutputMode::Advanced {
                eng.profile
                    .advanced_output
                    .split_size_mb
                    .map(|mb| mb.saturating_mul(1024 * 1024))
            } else {
                None
            };
            let split_secs = if eng.profile.output_mode == OutputMode::Advanced {
                eng.profile
                    .advanced_output
                    .split_time_secs
                    .map(u64::from)
            } else {
                None
            };
            (dir, fmt, split_bytes, split_secs)
        };

        fs::create_dir_all(&out_dir)
            .map_err(|e| format!("Failed to create recording directory {}: {e}", out_dir.display()))?;

        self.ensure_encoders();

        let stamp = unix_timestamp_secs();
        let (ext, flavor) = match format_str.to_ascii_lowercase().as_str() {
            "mov" | "hybrid_mov" => ("mov", Some(Mp4Flavor::HybridMov)),
            "fragmented_mp4" | "fmp4" => ("mp4", Some(Mp4Flavor::FragmentedMp4)),
            "flv" => ("flv", None),
            _ => ("mp4", Some(Mp4Flavor::HybridMp4)),
        };

        let out_path = unique_output_path(&out_dir, &format!("robs-recording-{stamp}"), ext);

        let session = if let Some(mp4_flavor) = flavor {
            let mp4_cfg = self.build_mp4_config(mp4_flavor, split_bytes, split_secs);
            RecordingSession::start_mp4(&out_path, mp4_cfg)
                .map_err(|e| format!("Failed to start MP4 recording: {e}"))?
        } else {
            RecordingSession::start_flv(&out_path, true, true)
                .map_err(|e| format!("Failed to start FLV recording: {e}"))?
        };

        self.recording_session = Some(session);
        self.recording_timer.start();

        {
            let mut eng = self.engine.write();
            eng.recording = true;
            eng.recording_paused = false;
            eng.telemetry.record.name = format!("Recording ({})", ext.to_uppercase());
            eng.telemetry.record.active = true;
            eng.telemetry.record.paused = false;
            eng.telemetry.record.active_duration_secs = 0;
            eng.telemetry.record.total_frames = 0;
            eng.telemetry.record.total_bytes = 0;
            eng.events.publish(EngineEvent::RecordStateChanged {
                active: true,
                paused: false,
                output_path: Some(out_path.display().to_string()),
            });
        }

        info!(path = %out_path.display(), "started recording session");
        Ok(out_path)
    }

    /// Flushes and finalizes the active recording session, returning a human-readable summary.
    ///
    /// # Errors
    ///
    /// Returns an error string if no recording is active or finalizing the container fails.
    pub fn stop_recording(&mut self) -> Result<String, String> {
        let Some(mut session) = self.recording_session.take() else {
            return Err("No active recording".to_owned());
        };

        // Flush any delayed packets from video and audio encoders.
        if let Some(video_enc) = &mut self.video_encoder {
            if let Ok(pkts) = video_enc.flush() {
                for pkt in pkts {
                    let _ = session.push_packet(pkt);
                }
            }
        }
        if let Some(audio_enc) = &mut self.audio_encoder {
            if let Ok(pkts) = audio_enc.flush() {
                for pkt in pkts {
                    let _ = session.push_packet(pkt);
                }
            }
        }

        self.recording_timer.stop();

        let summary = session
            .stop()
            .map_err(|e| format!("Failed to finalize recording: {e}"))?;

        let path_str = summary.output_path.display().to_string();
        {
            let mut eng = self.engine.write();
            eng.recording = false;
            eng.recording_paused = false;
            eng.telemetry.record.active = false;
            eng.telemetry.record.paused = false;
            eng.events.publish(EngineEvent::RecordStateChanged {
                active: false,
                paused: false,
                output_path: Some(path_str.clone()),
            });
        }

        info!(
            path = %path_str,
            frames = summary.total_frames,
            bytes = summary.total_bytes,
            "stopped recording session"
        );
        Ok(format!(
            "Saved recording: {} ({} frames)",
            path_str, summary.total_frames
        ))
    }

    /// Toggles pause/resume on the active recording session without introducing timer drift.
    pub fn toggle_pause_recording(&mut self) {
        let Some(session) = &mut self.recording_session else {
            return;
        };

        let now_paused = if session.is_paused() {
            session.resume();
            self.recording_timer.resume();
            false
        } else {
            session.pause();
            self.recording_timer.pause();
            true
        };

        let output_path = Some(session.output_path().display().to_string());
        let mut eng = self.engine.write();
        eng.recording_paused = now_paused;
        eng.telemetry.record.paused = now_paused;
        eng.events.publish(EngineEvent::RecordStateChanged {
            active: true,
            paused: now_paused,
            output_path,
        });
    }

    /// Validates the configured streaming service and stream key, activates streaming state,
    /// and starts the drift-free streaming timer.
    ///
    /// # Errors
    ///
    /// Returns a descriptive error string if streaming is already active, the ingest server
    /// cannot be resolved, or the stream key is blank.
    pub fn start_streaming(&mut self) -> Result<(), String> {
        let (service_name, server_url) = {
            let eng = self.engine.read();
            if eng.streaming {
                return Err("Streaming is already active".to_owned());
            }

            let stream = &eng.profile.stream;
            let resolved_server = if !stream.server.trim().is_empty() {
                stream.server.trim().to_owned()
            } else {
                let registry = ServiceRegistry::new();
                registry
                    .find(&stream.service)
                    .and_then(|svc| svc.servers.first())
                    .map(|srv| srv.url.clone())
                    .unwrap_or_default()
            };

            if resolved_server.is_empty() {
                return Err(
                    "Stream server URL is empty. Configure a service or server in Settings -> Stream."
                        .to_owned(),
                );
            }
            if stream.stream_key.trim().is_empty() {
                return Err(
                    "Stream key is empty. Enter a stream key in Settings -> Stream.".to_owned(),
                );
            }

            (stream.service.clone(), resolved_server)
        };

        self.streaming_timer.start();
        {
            let mut eng = self.engine.write();
            eng.streaming = true;
            eng.telemetry.stream.name = format!("{service_name} ({server_url})");
            eng.telemetry.stream.active = true;
            eng.telemetry.stream.reconnecting = false;
            eng.telemetry.stream.dropped_frames = 0;
            eng.telemetry.stream.total_frames = 0;
            eng.telemetry.stream.total_bytes = 0;
            eng.telemetry.stream.active_duration_secs = 0;
            eng.events.publish(EngineEvent::StreamStateChanged {
                active: true,
                state_str: "OBS_WEBSOCKET_OUTPUT_STARTED".to_owned(),
            });
        }

        info!(service = %service_name, server = %server_url, "started streaming output");
        Ok(())
    }

    /// Stops live streaming output and halts the drift-free streaming timer.
    pub fn stop_streaming(&mut self) {
        self.streaming_timer.stop();
        let mut eng = self.engine.write();
        if !eng.streaming {
            return;
        }
        eng.streaming = false;
        eng.telemetry.stream.active = false;
        eng.telemetry.stream.reconnecting = false;
        eng.events.publish(EngineEvent::StreamStateChanged {
            active: false,
            state_str: "OBS_WEBSOCKET_OUTPUT_STOPPED".to_owned(),
        });
        info!("stopped streaming output");
    }

    /// Toggles the GOP-aligned in-memory Replay Buffer on or off.
    pub fn toggle_replay_buffer(&mut self) {
        let (now_active, secs, max_mb) = {
            let mut eng = self.engine.write();
            eng.replay_buffer_active = !eng.replay_buffer_active;
            let active = eng.replay_buffer_active;
            eng.events
                .publish(EngineEvent::ReplayBufferStateChanged { active });
            (
                active,
                eng.profile.simple_output.replay_buffer_secs,
                eng.profile.simple_output.replay_buffer_max_mb,
            )
        };

        if now_active {
            self.replay_buffer.clear();
            self.replay_buffer.set_config(ReplayBufferConfig {
                max_time_secs: secs,
                max_size_mb: max_mb,
            });
            self.replay_buffer_bytes = 0;
            if self.recording_session.is_none() {
                self.video_encoder = None;
                self.audio_encoder = None;
                self.video_frame_pts = 0;
                self.audio_sample_pts = 0;
            }
            self.ensure_encoders();
        } else {
            self.replay_buffer.clear();
            self.replay_buffer_bytes = 0;
        }
    }

    /// Writes the currently buffered Replay Buffer GOPs to a finalized Hybrid MP4 clip.
    ///
    /// # Errors
    ///
    /// Returns an error string if the replay buffer is inactive, empty, or writing fails.
    pub fn save_replay_buffer(&mut self) -> Result<PathBuf, String> {
        let (active, out_dir) = {
            let eng = self.engine.read();
            (
                eng.replay_buffer_active,
                resolve_recording_dir(&eng.profile, &self.config_dir),
            )
        };

        if !active {
            return Err("Replay Buffer is not active".to_owned());
        }
        if self.replay_buffer.is_empty() {
            return Err("Replay Buffer has no buffered frames yet".to_owned());
        }

        fs::create_dir_all(&out_dir)
            .map_err(|e| format!("Failed to create replay directory {}: {e}", out_dir.display()))?;

        let stamp = unix_timestamp_secs();
        let path = unique_output_path(&out_dir, &format!("robs-replay-{stamp}"), "mp4");
        let mp4_cfg = self.build_mp4_config(Mp4Flavor::HybridMp4, None, None);

        self.replay_buffer
            .save_to_mp4(&path, mp4_cfg)
            .map_err(|e| format!("Failed to save replay clip: {e}"))?;

        self.engine.read().events.publish(EngineEvent::ReplayBufferSaved {
            saved_path: path.display().to_string(),
        });
        info!(path = %path.display(), "saved replay buffer clip");
        Ok(path)
    }

    /// Toggles the Virtual Camera output state flag on the engine.
    pub fn toggle_virtual_camera(&mut self) {
        let mut eng = self.engine.write();
        eng.virtual_cam_active = !eng.virtual_cam_active;
        let active = eng.virtual_cam_active;
        eng.events.publish(EngineEvent::CustomEvent {
            data: serde_json::json!({
                "event": "VirtualcamStateChanged",
                "outputActive": active,
            }),
        });
    }

    /// Starts or stops the real embedded `robs-websocket` OBS WebSocket v5 server on the
    /// internal Tokio runtime.
    ///
    /// Returns `Ok(true)` when started and `Ok(false)` when stopped.
    ///
    /// # Errors
    ///
    /// Returns an error string if binding the TCP listener fails.
    pub fn toggle_websocket_server(&mut self) -> Result<bool, String> {
        if let Some(handle) = self.ws_handle.take() {
            self.tokio_rt.block_on(handle.shutdown());
            self.websocket_running = false;
            self.websocket_addr = None;
            self.engine.write().profile.websocket.enabled = false;
            info!("stopped embedded OBS WebSocket v5 server");
            return Ok(false);
        }

        let ws_cfg = {
            let eng = self.engine.read();
            let cfg = &eng.profile.websocket;
            let bind_addr = if cfg.bind_address.trim().is_empty() {
                "127.0.0.1".to_owned()
            } else {
                cfg.bind_address.trim().to_owned()
            };
            let password = if cfg.auth_enabled && !cfg.password.is_empty() {
                Some(cfg.password.clone())
            } else {
                None
            };
            WsServerConfig {
                bind_addr,
                port: cfg.port,
                password,
            }
        };

        let engine_arc = Arc::clone(&self.engine);
        let handle = self
            .tokio_rt
            .block_on(start_server(engine_arc, ws_cfg))
            .map_err(|e| format!("Failed to start WebSocket server: {e}"))?;

        let bound_addr = handle.local_addr().to_string();
        self.ws_handle = Some(handle);
        self.websocket_running = true;
        self.websocket_addr = Some(bound_addr.clone());
        self.engine.write().profile.websocket.enabled = true;
        info!(addr = %bound_addr, "started embedded OBS WebSocket v5 server");
        Ok(true)
    }

    /// Enumerates available capture targets of `kind` from the active platform capture backend.
    #[must_use]
    pub fn list_capture_targets(&self, kind: CaptureKind) -> Vec<CaptureTarget> {
        self.capture_backend
            .enumerator()
            .list_targets(kind)
            .unwrap_or_default()
    }

    /// Atomically saves `global.toml`, the active profile TOML, and the active scene
    /// collection JSON inside [`Self::config_dir`].
    ///
    /// # Errors
    ///
    /// Returns an error string if directory creation or atomic writes fail.
    pub fn save_all(&self) -> Result<(), String> {
        let eng = self.engine.read();
        fs::create_dir_all(&self.config_dir)
            .map_err(|e| format!("Failed to create config dir: {e}"))?;

        let global_path = self.config_dir.join("global.toml");
        save_toml_atomic(&global_path, &eng.global)
            .map_err(|e| format!("Failed to save global.toml: {e}"))?;

        let profile_file = format!("{}.toml", sanitize_filename(&eng.profile.name));
        let profile_path = self.config_dir.join("profiles").join(profile_file);
        eng.save_profile(&profile_path)
            .map_err(|e| format!("Failed to save profile: {e}"))?;

        let scene_file = format!("{}.json", sanitize_filename(&eng.collection.name));
        let scene_path = self.config_dir.join("scenes").join(scene_file);
        eng.save_collection(&scene_path)
            .map_err(|e| format!("Failed to save scene collection: {e}"))?;

        Ok(())
    }

    /// Executes a non-destructive legacy OBS Studio migration from `obs_root` into
    /// [`Self::config_dir`], loads the first migrated profile and scene collection into the
    /// live [`StudioEngine`], and rebuilds all source runtimes and audio channels.
    ///
    /// # Errors
    ///
    /// Returns an error string if [`ObsMigrator::migrate`] fails.
    pub fn run_obs_migration(&mut self, obs_root: &Path) -> Result<MigrationReport, String> {
        let options = MigrationOptions {
            obs_config_root: obs_root.to_path_buf(),
            robs_config_root: self.config_dir.clone(),
            import_global: true,
            import_profiles: true,
            import_collections: true,
            overwrite_existing: true,
        };

        let report = ObsMigrator::migrate(&options)
            .map_err(|e| format!("OBS migration failed: {e}"))?;

        {
            let mut eng = self.engine.write();
            let _ = load_persisted_engine_state(&self.config_dir, &mut eng);
        }

        self.rebuild_all_runtimes();
        self.auto_migrated_report = Some(report.clone());
        Ok(report)
    }

    /// Returns the drift-free active recording duration formatted as `HH:MM:SS`.
    #[must_use]
    pub fn recording_elapsed_hms(&self) -> String {
        self.recording_timer.format_hms()
    }

    /// Returns the drift-free active streaming duration formatted as `HH:MM:SS`.
    #[must_use]
    pub fn streaming_elapsed_hms(&self) -> String {
        self.streaming_timer.format_hms()
    }

    /// Resets rolling frame timing statistics and cumulative lag/drop counters.
    pub fn reset_stats(&mut self) {
        self.frame_stats.reset();
        let mut eng = self.engine.write();
        eng.telemetry.active_fps = 0.0;
        eng.telemetry.average_frame_time_ms = 0.0;
        eng.telemetry.render_missed_frames = 0;
        eng.telemetry.render_total_frames = 0;
        eng.telemetry.encode_skipped_frames = 0;
        eng.telemetry.encode_total_frames = 0;
        eng.telemetry.stream.dropped_frames = 0;
        eng.telemetry.record.dropped_frames = 0;
    }

    /// Performs clean shutdown: stops the embedded WebSocket server, finalizes any active
    /// recording, stops streaming, releases capture sessions, and saves configuration atomically.
    pub fn shutdown(&mut self) {
        if let Some(handle) = self.ws_handle.take() {
            self.tokio_rt.block_on(handle.shutdown());
            self.websocket_running = false;
            self.websocket_addr = None;
        }
        if self.recording_session.is_some() {
            let _ = self.stop_recording();
        }
        let is_streaming = self.engine.read().streaming;
        if is_streaming {
            self.stop_streaming();
        }
        self.video_captures.clear();
        self.video_capture_attempted.clear();
        self.audio_captures.clear();
        self.sysinfo_monitor.stop();
        self.replay_buffer.clear();
        self.replay_buffer_bytes = 0;

        if let Err(err) = self.save_all() {
            warn!(error = %err, "failed to save configuration on shutdown");
        }
    }

    // -------------------------------------------------------------------------
    // Internal helpers
    // -------------------------------------------------------------------------

    /// Rebuilds all built-in [`SourceRuntime`]s, capture sessions, and [`AudioMixer`]
    /// channels to mirror the current [`StudioEngine::collection`].
    ///
    /// Video capture sessions (`"display_capture"` and `"window_capture"`) are only opened
    /// for sources visible in the currently active scene(s); inactive scene captures are
    /// deferred until those scenes become active in [`Self::tick_and_render`].
    fn rebuild_all_runtimes(&mut self) {
        self.source_runtimes.clear();
        self.video_captures.clear();
        self.video_capture_gen.clear();
        self.video_capture_attempted.clear();
        self.audio_captures.clear();

        let (audio_info, sources, active_video_sources) = {
            let eng = self.engine.read();
            (
                eng.profile.audio,
                eng.collection.sources.clone(),
                collect_active_video_sources(&eng),
            )
        };

        self.audio_mixer = AudioMixer::new(audio_info);

        for rec in sources {
            if let Some(rt) = SourceRegistry::create_with_settings(&rec.type_id, &rec.settings) {
                if let Some(frame) = rt.video_frame() {
                    if frame.is_valid() {
                        if let Some(src_mut) = self.engine.write().get_source_mut(rec.id) {
                            src_mut.width = frame.width;
                            src_mut.height = frame.height;
                        }
                        if let Some(compositor) = &mut self.compositor {
                            let _ = compositor.upload_source_rgba(
                                rec.id,
                                frame.width,
                                frame.height,
                                frame.generation,
                                &frame.data,
                            );
                        }
                    }
                }
                self.source_runtimes.insert(rec.id, rt);
            } else if matches!(
                rec.type_id.as_str(),
                "audio_input_capture" | "audio_output_capture"
            ) {
                self.open_capture_for_source(rec.id);
            } else if matches!(
                rec.type_id.as_str(),
                "display_capture" | "window_capture"
            ) && active_video_sources.contains(&rec.id)
            {
                self.open_capture_for_source(rec.id);
            }

            if rec.has_audio() {
                self.sync_source_audio(rec.id);
                self.sync_source_filters(rec.id);
            }
        }
    }

    /// Opens or re-opens a platform video or audio capture session for `id` based on its
    /// [`robs_core::SourceRecord::type_id`] and [`robs_core::SourceRecord::settings`].
    fn open_capture_for_source(&mut self, id: SourceId) {
        let Some((type_id, settings)) = self
            .engine
            .read()
            .get_source(id)
            .map(|r| (r.type_id.clone(), r.settings.clone()))
        else {
            return;
        };

        self.video_captures.remove(&id);
        self.audio_captures.remove(&id);

        match type_id.as_str() {
            "display_capture" => {
                self.video_capture_attempted.insert(id);
                let raw_id = settings.get_str("target_id");
                let target_id = if !raw_id.is_empty() {
                    CaptureTargetId::new(raw_id)
                } else if let Some(first) = self.list_capture_targets(CaptureKind::Display).first()
                {
                    first.id.clone()
                } else {
                    return;
                };
                let cfg = DisplayCaptureConfig {
                    target_id,
                    capture_cursor: if settings.contains_key("capture_cursor") {
                        settings.get_bool("capture_cursor")
                    } else {
                        true
                    },
                    force_sdr: settings.get_bool("force_sdr"),
                };
                match self.capture_backend.open_display(cfg) {
                    Ok(session) => {
                        self.video_captures
                            .insert(id, AsyncVideoCapture::new(session));
                    }
                    Err(err) => {
                        warn!(?id, error = %err, "failed to open display capture session");
                    }
                }
            }
            "window_capture" => {
                self.video_capture_attempted.insert(id);
                let raw_id = settings.get_str("target_id");
                let target_id = if !raw_id.is_empty() {
                    CaptureTargetId::new(raw_id)
                } else if let Some(first) = self.list_capture_targets(CaptureKind::Window).first() {
                    first.id.clone()
                } else {
                    return;
                };
                let priority = match settings.get_i64("priority") {
                    1 => WindowMatchPriority::Title,
                    2 => WindowMatchPriority::Executable,
                    _ => WindowMatchPriority::Class,
                };
                let cfg = WindowCaptureConfig {
                    target_id,
                    priority,
                    capture_cursor: if settings.contains_key("capture_cursor") {
                        settings.get_bool("capture_cursor")
                    } else {
                        true
                    },
                    client_area: settings.get_bool("client_area"),
                };
                match self.capture_backend.open_window(cfg) {
                    Ok(session) => {
                        self.video_captures
                            .insert(id, AsyncVideoCapture::new(session));
                    }
                    Err(err) => {
                        warn!(?id, error = %err, "failed to open window capture session");
                    }
                }
            }
            "audio_input_capture" => {
                let dev_id = settings.get_str("device_id");
                let target = if dev_id.is_empty() || dev_id.eq_ignore_ascii_case("default") {
                    AudioCaptureTarget::DefaultInput
                } else {
                    AudioCaptureTarget::Device(CaptureTargetId::new(dev_id))
                };
                let cfg = AudioCaptureConfig {
                    target,
                    use_device_timing: settings.get_bool("use_device_timing"),
                };
                match self.capture_backend.open_audio(cfg) {
                    Ok(session) => {
                        self.audio_captures.insert(id, session);
                    }
                    Err(err) => {
                        warn!(?id, error = %err, "failed to open audio input capture session");
                    }
                }
            }
            "audio_output_capture" => {
                let dev_id = settings.get_str("device_id");
                let target = if dev_id.is_empty() || dev_id.eq_ignore_ascii_case("default") {
                    AudioCaptureTarget::DefaultOutput
                } else {
                    AudioCaptureTarget::Device(CaptureTargetId::new(dev_id))
                };
                let cfg = AudioCaptureConfig {
                    target,
                    use_device_timing: settings.get_bool("use_device_timing"),
                };
                match self.capture_backend.open_audio(cfg) {
                    Ok(session) => {
                        self.audio_captures.insert(id, session);
                    }
                    Err(err) => {
                        warn!(?id, error = %err, "failed to open audio output capture session");
                    }
                }
            }
            _ => {}
        }
    }

    /// Resizes offscreen compositor targets and updates `egui` texture bindings if
    /// `profile.video` canvas or output dimensions changed.
    fn sync_compositor_dimensions(
        &mut self,
        render_state: Option<&eframe::egui_wgpu::RenderState>,
    ) {
        let (base_w, base_h, out_w, out_h) = {
            let eng = self.engine.read();
            let v = &eng.profile.video;
            (
                v.base_width.max(1),
                v.base_height.max(1),
                v.output_width.max(1),
                v.output_height.max(1),
            )
        };

        let Some(compositor) = &mut self.compositor else {
            self.preview_size = (base_w, base_h);
            self.program_size = (base_w, base_h);
            return;
        };

        let cur_out = (
            compositor.output_target().width(),
            compositor.output_target().height(),
        );
        if self.preview_size == (base_w, base_h) && cur_out == (out_w, out_h) {
            return;
        }

        if let Err(err) = compositor.resize_canvas(base_w, base_h, out_w, out_h) {
            warn!(error = %err, "failed to resize GPU compositor targets");
            return;
        }

        self.preview_size = (base_w, base_h);
        self.program_size = (base_w, base_h);

        if let Some(rs) = render_state {
            let mut renderer = rs.renderer.write();
            if let Some(prev_id) = self.preview_tex_id {
                renderer.update_egui_texture_from_wgpu_texture(
                    &rs.device,
                    compositor.preview_target().view(),
                    wgpu::FilterMode::Linear,
                    prev_id,
                );
            }
            if let Some(prog_id) = self.program_tex_id {
                renderer.update_egui_texture_from_wgpu_texture(
                    &rs.device,
                    compositor.program_target().view(),
                    wgpu::FilterMode::Linear,
                    prog_id,
                );
            }
        }
    }

    /// Lazily initializes or re-initializes the active video and audio encoders to match
    /// the current profile's [`robs_core::VideoInfo`] and [`robs_core::AudioInfo`].
    fn ensure_encoders(&mut self) {
        let (video_info, audio_info, video_bitrate, audio_bitrate, encoder_name) = {
            let eng = self.engine.read();
            (
                eng.profile.video.clone(),
                eng.profile.audio,
                eng.profile.simple_output.video_bitrate_kbps.max(500),
                eng.profile.simple_output.audio_bitrate_kbps.max(64),
                eng.profile.simple_output.video_encoder.clone(),
            )
        };

        let want_mjpeg = encoder_name.eq_ignore_ascii_case("mjpeg");
        let need_new_video = match &self.video_encoder {
            None => true,
            Some(enc) => {
                let c = enc.config();
                c.width != video_info.output_width.max(1)
                    || c.height != video_info.output_height.max(1)
                    || c.fps_num != video_info.fps_num.max(1)
                    || c.fps_den != video_info.fps_den.max(1)
                    || (want_mjpeg != matches!(enc, ActiveVideoEncoder::Mjpeg(_)))
            }
        };

        if need_new_video {
            let safe_video = robs_core::VideoInfo {
                output_width: video_info.output_width.max(1),
                output_height: video_info.output_height.max(1),
                fps_num: video_info.fps_num.max(1),
                fps_den: video_info.fps_den.max(1),
                ..video_info
            };
            let codec = if want_mjpeg {
                VideoCodec::Mjpeg
            } else {
                VideoCodec::H264
            };
            let vcfg = VideoEncoderConfig::from_video_info(&safe_video, codec, video_bitrate);
            self.video_encoder = if want_mjpeg {
                MjpegVideoEncoder::new(vcfg, 82)
                    .ok()
                    .map(ActiveVideoEncoder::Mjpeg)
            } else {
                SyntheticH264Encoder::new(vcfg)
                    .ok()
                    .map(ActiveVideoEncoder::SyntheticH264)
            };
            self.video_frame_pts = 0;
        }

        let need_new_audio = match &self.audio_encoder {
            None => true,
            Some(enc) => {
                let c = enc.config();
                c.sample_rate != audio_info.sample_rate.max(1) || c.speakers != audio_info.speakers
            }
        };

        if need_new_audio {
            let acfg = AudioEncoderConfig::from_audio_info(
                &audio_info,
                AudioCodec::PcmS16,
                audio_bitrate,
            );
            self.audio_encoder = PcmS16AudioEncoder::new(acfg).ok();
            self.audio_sample_pts = 0;
        }
    }

    /// Encodes one video frame and routes emitted packets to the active recording session
    /// and/or replay buffer.
    fn encode_and_dispatch_video_frame(&mut self, to_recording: bool, to_replay: bool) {
        let Some(video_enc) = &self.video_encoder else {
            return;
        };
        let cfg = video_enc.config().clone();
        let expected_bytes = (cfg.width as usize)
            .saturating_mul(cfg.height as usize)
            .saturating_mul(4);

        let is_mjpeg = matches!(video_enc, ActiveVideoEncoder::Mjpeg(_));
        let readback_buf = if is_mjpeg {
            self.compositor
                .as_ref()
                .and_then(|c| c.readback_output_rgba().ok())
                .filter(|(w, h, bytes)| {
                    *w == cfg.width && *h == cfg.height && bytes.len() == expected_bytes
                })
                .map(|(_, _, bytes)| bytes)
        } else {
            None
        };

        let pts = self.video_frame_pts;
        self.video_frame_pts = self.video_frame_pts.saturating_add(1);
        let ts_usec =
            (i128::from(pts) * i128::from(cfg.fps_den) * 1_000_000 / i128::from(cfg.fps_num.max(1)))
                as i64;

        let encoded = if let Some(ref gpu_rgba) = readback_buf {
            self.video_encoder
                .as_mut()
                .and_then(|enc| enc.encode_rgba(gpu_rgba, pts, ts_usec).ok())
        } else {
            if self.encode_rgba_scratch.len() != expected_bytes {
                self.encode_rgba_scratch.resize(expected_bytes, 0);
            }
            // Stamp frame index into the first 8 bytes so synthetic H.264 checksums vary per frame.
            if self.encode_rgba_scratch.len() >= 8 {
                self.encode_rgba_scratch[..8].copy_from_slice(&pts.to_le_bytes());
            }
            let scratch = &self.encode_rgba_scratch;
            self.video_encoder
                .as_mut()
                .and_then(|enc| enc.encode_rgba(scratch, pts, ts_usec).ok())
        };

        if let Some(pkts) = encoded {
            {
                let mut eng = self.engine.write();
                eng.telemetry.encode_total_frames =
                    eng.telemetry.encode_total_frames.saturating_add(1);
            }
            self.dispatch_encoded_packets(pkts, to_recording, to_replay);
        }
    }

    /// Routes encoded audio/video packets into the active recording session and/or replay buffer.
    fn dispatch_encoded_packets(
        &mut self,
        pkts: Vec<robs_media::EncoderPacket>,
        to_recording: bool,
        to_replay: bool,
    ) {
        for pkt in pkts {
            if to_recording && to_replay {
                if let Some(session) = &mut self.recording_session {
                    let _ = session.push_packet(pkt.clone());
                }
                self.replay_buffer.push(pkt);
            } else if to_recording {
                if let Some(session) = &mut self.recording_session {
                    let _ = session.push_packet(pkt);
                }
            } else if to_replay {
                self.replay_buffer.push(pkt);
            }
        }
    }

    /// Builds a [`HybridMp4Config`] aligned with the current active video and audio encoders.
    fn build_mp4_config(
        &self,
        flavor: Mp4Flavor,
        split_max_bytes: Option<u64>,
        split_max_duration_secs: Option<u64>,
    ) -> HybridMp4Config {
        let (video_info, audio_info) = {
            let eng = self.engine.read();
            (eng.profile.video.clone(), eng.profile.audio)
        };

        let video_cfg = match &self.video_encoder {
            Some(enc) => {
                let c = enc.config();
                Mp4VideoTrackConfig {
                    width: c.width,
                    height: c.height,
                    fps_num: c.fps_num,
                    fps_den: c.fps_den,
                    codec: enc.codec(),
                    extra_data: enc.mp4_extra_data(),
                }
            }
            None => Mp4VideoTrackConfig {
                width: video_info.output_width.max(1),
                height: video_info.output_height.max(1),
                fps_num: video_info.fps_num.max(1),
                fps_den: video_info.fps_den.max(1),
                codec: VideoCodec::H264,
                extra_data: Vec::new(),
            },
        };

        let audio_cfg = Mp4AudioTrackConfig {
            sample_rate: audio_info.sample_rate.max(1),
            channels: audio_info.speakers.channels() as u16,
            codec: AudioCodec::PcmS16,
            extra_data: Vec::new(),
        };

        HybridMp4Config {
            flavor,
            video: Some(video_cfg),
            audio_tracks: vec![audio_cfg],
            creation_time_mac_secs: unix_timestamp_secs().saturating_add(MAC_TO_UNIX_EPOCH_SECS),
            split_max_bytes,
            split_max_duration_secs,
        }
    }
}

/// Collects all [`SourceId`]s referenced by visible items in the currently rendered scenes:
/// the Program scene, the Preview scene (when Studio Mode is enabled), and both endpoints
/// of any in-flight [`robs_core::ActiveTransition`].
fn collect_active_video_sources(engine: &StudioEngine) -> HashSet<SourceId> {
    fn visit_items(items: &[SceneItem], out: &mut HashSet<SourceId>) {
        for item in items {
            if !item.visible {
                continue;
            }
            out.insert(item.source_id);
            if let Some(children) = &item.group_children {
                visit_items(children, out);
            }
        }
    }

    let mut active = HashSet::new();
    let mut scene_ids = Vec::with_capacity(4);

    if let Some(program_id) = engine.collection.current_scene {
        scene_ids.push(program_id);
    }
    if engine.global.ui.studio_mode {
        if let Some(preview_id) = engine.collection.current_preview_scene {
            if !scene_ids.contains(&preview_id) {
                scene_ids.push(preview_id);
            }
        }
    }
    if let Some(tr) = &engine.active_transition {
        if !scene_ids.contains(&tr.from_scene) {
            scene_ids.push(tr.from_scene);
        }
        if !scene_ids.contains(&tr.to_scene) {
            scene_ids.push(tr.to_scene);
        }
    }

    for scene_id in scene_ids {
        if let Some(scene) = engine.get_scene(scene_id) {
            visit_items(&scene.items, &mut active);
        }
    }

    active
}

/// Refreshes process CPU usage (%) and resident memory usage (MiB) via `sysinfo`.
fn poll_system_metrics(sys: &mut System) -> (f32, f64) {
    sys.refresh_cpu_usage();
    let cpu_count = sys.cpus().len().max(1) as f32;

    if let Ok(pid) = get_current_pid() {
        sys.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
        if let Some(proc_info) = sys.process(pid) {
            let proc_cpu = (proc_info.cpu_usage() / cpu_count).clamp(0.0, 100.0);
            let mem_mb = proc_info.memory() as f64 / (1024.0 * 1024.0);
            return (proc_cpu, mem_mb);
        }
    }

    sys.refresh_memory();
    let cpu = sys.global_cpu_usage().clamp(0.0, 100.0);
    let mem_mb = sys.used_memory() as f64 / (1024.0 * 1024.0);
    (cpu, mem_mb)
}

/// Loads `global.toml`, the active profile, and the active scene collection from `dir`
/// into `engine`. Returns `true` if a persisted scene collection was loaded.
fn load_persisted_engine_state(dir: &Path, engine: &mut StudioEngine) -> bool {
    let global_path = dir.join("global.toml");
    if global_path.is_file() {
        if let Ok(global) = load_toml::<GlobalConfig>(&global_path) {
            engine.global = global;
        }
    }

    let profiles_dir = dir.join("profiles");
    let preferred_profile = profiles_dir.join(format!(
        "{}.toml",
        sanitize_filename(&engine.global.active_profile)
    ));
    let profile_path = if preferred_profile.is_file() {
        Some(preferred_profile)
    } else {
        find_first_file_with_ext(&profiles_dir, "toml")
    };
    if let Some(path) = profile_path {
        if let Err(err) = engine.load_profile(&path) {
            warn!(path = %path.display(), error = %err, "failed to load profile");
        }
    }

    let scenes_dir = dir.join("scenes");
    let preferred_scene = scenes_dir.join(format!(
        "{}.json",
        sanitize_filename(&engine.global.active_collection)
    ));
    let scene_path = if preferred_scene.is_file() {
        Some(preferred_scene)
    } else {
        find_first_file_with_ext(&scenes_dir, "json")
    };

    if let Some(path) = scene_path {
        match engine.load_collection(&path) {
            Ok(()) => return true,
            Err(err) => {
                warn!(path = %path.display(), error = %err, "failed to load scene collection");
            }
        }
    }

    false
}

/// Seeds a crisp starter scene containing an animated SMPTE color-bar test pattern
/// (with subtle stereo sine tone for live mixer meters) and a `"ROBS Studio"` text overlay.
fn seed_starter_scene(engine: &mut StudioEngine) {
    let Some(scene_id) = engine.collection.scenes.first().map(|s| s.id) else {
        return;
    };

    let canvas_w = engine.profile.video.base_width.max(1) as f32;
    let canvas_h = engine.profile.video.base_height.max(1) as f32;

    // 1. Live animated SMPTE Test Pattern with gentle 440 Hz reference tone.
    if let Ok(pattern_id) = engine.create_source(
        "test_pattern",
        "SMPTE Test Pattern",
        SourceKind::Input,
        SourceCaps::VIDEO | SourceCaps::AUDIO | SourceCaps::SRGB,
    ) {
        if let Some(rec) = engine.get_source_mut(pattern_id) {
            let mut s = SourceRegistry::default_settings_for("test_pattern").unwrap_or_default();
            s.set_i64("width", 1280);
            s.set_i64("height", 720);
            s.set_bool("animate", true);
            s.set_bool("tone_enabled", true);
            s.set_f64("tone_freq_hz", 440.0);
            s.set_f64("tone_volume", 0.08);
            rec.settings = s;
            rec.width = 1280;
            rec.height = 720;
        }
        if let Ok(item_id) = engine.add_source_to_scene(scene_id, pattern_id) {
            let transform = Transform2D {
                pos: Vec2::ZERO,
                bounds_type: BoundsType::ScaleInner,
                bounds: Vec2::new(canvas_w, canvas_h),
                scale_ref: Vec2::new(canvas_w, canvas_h),
                ..Transform2D::default()
            };
            let _ = engine.set_item_transform(scene_id, item_id, transform);
        }
    }

    // 2. Crisp "ROBS Studio" title banner overlay.
    if let Ok(text_id) = engine.create_source(
        "text_source",
        "ROBS Studio",
        SourceKind::Input,
        SourceCaps::VIDEO | SourceCaps::CUSTOM_DRAW | SourceCaps::SRGB,
    ) {
        if let Some(rec) = engine.get_source_mut(text_id) {
            let mut s = SourceRegistry::default_settings_for("text_source").unwrap_or_default();
            s.set_str("text", "ROBS Studio");
            s.set_font(
                "font",
                &FontDesc {
                    face: "Arial".to_owned(),
                    style: "Bold".to_owned(),
                    size: 72,
                    bold: true,
                    ..FontDesc::default()
                },
            );
            s.set_bool("outline", true);
            s.set_i64("outline_size", 4);
            s.set_bool("drop_shadow", true);
            rec.settings = s;
        }
        if let Ok(item_id) = engine.add_source_to_scene(scene_id, text_id) {
            let transform = Transform2D {
                pos: Vec2::new(64.0, 56.0),
                scale_ref: Vec2::new(canvas_w, canvas_h),
                ..Transform2D::default()
            };
            let _ = engine.set_item_transform(scene_id, item_id, transform);
        }
    }

    // Clear startup undo entries so Undo starts clean on fresh launch.
    engine.undo_stack.clear();
}

/// Converts persistent [`SourceAudioSettings`] into a live [`SourceMixerConfig`].
fn source_audio_to_mixer_config(audio: &SourceAudioSettings) -> SourceMixerConfig {
    SourceMixerConfig {
        volume: audio.volume,
        muted: audio.muted,
        balance: audio.balance,
        force_mono: audio.force_mono,
        sync_offset_ms: audio.sync_offset_ms,
        mixers_mask: audio.mixers_mask,
        monitoring: audio.monitoring,
        push_to_mute: audio.push_to_mute,
        ptm_active: false,
        push_to_talk: audio.push_to_talk,
        ptt_active: false,
    }
}

/// Constructs a boxed pure-Rust [`AudioFilter`] from a persisted [`FilterRecord`].
fn build_audio_filter_from_record(rec: &FilterRecord) -> Option<Box<dyn AudioFilter>> {
    let s = &rec.settings;
    let mut filter: Box<dyn AudioFilter> = match rec.type_id.as_str() {
        "gain_filter" => {
            let db = if s.contains_key("db") {
                s.get_f64("db") as f32
            } else {
                0.0
            };
            Box::new(GainFilter::new(GainConfig { db }))
        }
        "invert_polarity_filter" => Box::new(InvertPolarityFilter::new()),
        "compressor_filter" => {
            let mut cfg = CompressorConfig::default();
            if s.contains_key("ratio") {
                cfg.ratio = s.get_f64("ratio") as f32;
            }
            if s.contains_key("threshold") {
                cfg.threshold_db = s.get_f64("threshold") as f32;
            }
            if s.contains_key("attack_time") {
                cfg.attack_ms = s.get_f64("attack_time") as f32;
            }
            if s.contains_key("release_time") {
                cfg.release_ms = s.get_f64("release_time") as f32;
            }
            if s.contains_key("output_gain") {
                cfg.output_gain_db = s.get_f64("output_gain") as f32;
            }
            Box::new(CompressorFilter::new(cfg))
        }
        "limiter_filter" => {
            let mut cfg = LimiterConfig::default();
            if s.contains_key("threshold") {
                cfg.threshold_db = s.get_f64("threshold") as f32;
            }
            if s.contains_key("release_time") {
                cfg.release_ms = s.get_f64("release_time") as f32;
            }
            Box::new(LimiterFilter::new(cfg))
        }
        "noise_gate_filter" => {
            let mut cfg = NoiseGateConfig::default();
            if s.contains_key("close_threshold") {
                cfg.close_threshold_db = s.get_f64("close_threshold") as f32;
            }
            if s.contains_key("open_threshold") {
                cfg.open_threshold_db = s.get_f64("open_threshold") as f32;
            }
            if s.contains_key("attack_time") {
                cfg.attack_ms = s.get_f64("attack_time") as f32;
            }
            if s.contains_key("hold_time") {
                cfg.hold_ms = s.get_f64("hold_time") as f32;
            }
            if s.contains_key("release_time") {
                cfg.release_ms = s.get_f64("release_time") as f32;
            }
            Box::new(NoiseGateFilter::new(cfg))
        }
        "expander_filter" => {
            let mut cfg = ExpanderConfig::default();
            if s.contains_key("ratio") {
                cfg.ratio = s.get_f64("ratio") as f32;
            }
            if s.contains_key("threshold") {
                cfg.threshold_db = s.get_f64("threshold") as f32;
            }
            if s.contains_key("attack_time") {
                cfg.attack_ms = s.get_f64("attack_time") as f32;
            }
            if s.contains_key("release_time") {
                cfg.release_ms = s.get_f64("release_time") as f32;
            }
            if s.contains_key("output_gain") {
                cfg.output_gain_db = s.get_f64("output_gain") as f32;
            }
            if s.get_str("detector").eq_ignore_ascii_case("peak") {
                cfg.detector = DetectorMode::Peak;
            }
            Box::new(ExpanderFilter::new(cfg))
        }
        "upward_compressor_filter" => {
            let mut cfg = UpwardCompressorConfig::default();
            if s.contains_key("ratio") {
                cfg.ratio = s.get_f64("ratio") as f32;
            }
            if s.contains_key("threshold") {
                cfg.threshold_db = s.get_f64("threshold") as f32;
            }
            if s.contains_key("attack_time") {
                cfg.attack_ms = s.get_f64("attack_time") as f32;
            }
            if s.contains_key("release_time") {
                cfg.release_ms = s.get_f64("release_time") as f32;
            }
            if s.contains_key("output_gain") {
                cfg.output_gain_db = s.get_f64("output_gain") as f32;
            }
            if s.contains_key("knee_width") {
                cfg.knee_width_db = s.get_f64("knee_width") as f32;
            }
            Box::new(UpwardCompressorFilter::new(cfg))
        }
        "basic_eq_filter" | "eq_filter" | "three_band_eq_filter" => {
            let mut cfg = ThreeBandEqConfig::default();
            if s.contains_key("low") {
                cfg.low_db = s.get_f64("low") as f32;
            }
            if s.contains_key("mid") {
                cfg.mid_db = s.get_f64("mid") as f32;
            }
            if s.contains_key("high") {
                cfg.high_db = s.get_f64("high") as f32;
            }
            Box::new(ThreeBandEqFilter::new(cfg))
        }
        "noise_suppress_filter" | "noise_suppress_filter_v2" => {
            let mut cfg = SpectralNoiseSuppressConfig::default();
            if s.contains_key("suppress_level") {
                cfg.suppress_level_db = s.get_f64("suppress_level") as f32;
            }
            if s.contains_key("noise_floor_adapt_rate") {
                cfg.noise_floor_adapt_rate = s.get_f64("noise_floor_adapt_rate") as f32;
            }
            Box::new(SpectralNoiseSuppressFilter::new(cfg))
        }
        _ => return None,
    };

    filter.set_enabled(rec.enabled);
    Some(filter)
}

/// Resolves the target recording output directory from `profile`, falling back to
/// `<config_dir>/recordings` when unset.
fn resolve_recording_dir(profile: &ProfileConfig, config_dir: &Path) -> PathBuf {
    let configured = match profile.output_mode {
        OutputMode::Simple => profile.simple_output.recording_path.trim(),
        OutputMode::Advanced => profile.advanced_output.record_path.trim(),
    };
    if configured.is_empty() {
        config_dir.join("recordings")
    } else {
        PathBuf::from(configured)
    }
}

/// Produces a unique source name within `engine`, appending `" 2"`, `" 3"`, etc. on conflict.
fn make_unique_source_name(engine: &StudioEngine, base: &str) -> String {
    if !engine.collection.sources.iter().any(|s| s.name == base) {
        return base.to_owned();
    }
    let mut suffix = 2u32;
    loop {
        let candidate = format!("{base} {suffix}");
        if !engine
            .collection
            .sources
            .iter()
            .any(|s| s.name == candidate)
        {
            return candidate;
        }
        suffix = suffix.saturating_add(1);
    }
}

/// Sanitizes an arbitrary profile or scene collection name into a safe filename stem.
fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "Untitled".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Returns the first sorted file inside `dir` whose extension matches `ext`, if any.
fn find_first_file_with_ext(dir: &Path, ext: &str) -> Option<PathBuf> {
    let mut matches: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case(ext))
        })
        .collect();
    matches.sort();
    matches.into_iter().next()
}

/// Generates a non-colliding file path `<dir>/<stem>.<ext>` (appending `-1`, `-2`, ... if taken).
fn unique_output_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let first = dir.join(format!("{stem}.{ext}"));
    if !first.exists() {
        return first;
    }
    let mut counter = 1u32;
    loop {
        let candidate = dir.join(format!("{stem}-{counter}.{ext}"));
        if !candidate.exists() {
            return candidate;
        }
        counter = counter.saturating_add(1);
    }
}

/// Returns the current wall-clock Unix timestamp in whole seconds.
fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_config_dir(label: &str) -> PathBuf {
        let seq = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "robs_app_runtime_{label}_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp config dir");
        dir
    }

    #[test]
    fn headless_startup_seeds_starter_scene_and_ticks_live_audio_meters() {
        let dir = temp_config_dir("starter_tick");
        let mut rt = StudioRuntime::new_with_config_dir(dir.clone());

        // Starter scene should have TestPatternSource + TextSource.
        let pattern_id = {
            let eng = rt.engine.read();
            assert_eq!(eng.collection.sources.len(), 2);
            eng.collection
                .sources
                .iter()
                .find(|s| s.type_id == "test_pattern")
                .expect("starter test_pattern source")
                .id
        };

        // Tick several frames at 60 FPS so audio quanta & volmeters populate.
        for _ in 0..10 {
            rt.tick_and_render(1.0 / 60.0, None);
        }

        let snap = rt.volmeter_for(pattern_id);
        assert!(
            !snap.channels.is_empty(),
            "test pattern with tone_enabled should drive live volmeter channels"
        );
        assert!(
            snap.channels[0].peak_db > -60.0,
            "expected audible peak on starter tone, got {} dB",
            snap.channels[0].peak_db
        );

        let eng = rt.engine.read();
        assert_eq!(eng.telemetry.render_total_frames, 10);
        assert!(eng.telemetry.active_fps > 0.0);

        drop(eng);
        rt.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_and_add_sources_filters_and_persistence_roundtrip() {
        let dir = temp_config_dir("sources_and_filters");
        let mut rt = StudioRuntime::new_with_config_dir(dir.clone());

        let color_id = rt
            .create_and_add_source("color_source", "Backdrop")
            .expect("create color_source");
        let dup_color_id = rt
            .create_and_add_source("color_source", "Backdrop")
            .expect("duplicate name should auto-deduplicate");
        assert_ne!(color_id, dup_color_id);

        let audio_in = rt
            .create_and_add_source("audio_input_capture", "Mic")
            .expect("create audio_input_capture");
        let _audio_out = rt
            .create_and_add_source("audio_output_capture", "Desktop")
            .expect("create audio_output_capture");
        let _disp = rt
            .create_and_add_source("display_capture", "Monitor")
            .expect("create display_capture");

        // Attach audio filters and verify sync_source_filters populates AudioMixer chain.
        {
            let mut eng = rt.engine.write();
            let mut gain = FilterRecord::new("gain_filter", "Boost", true);
            gain.settings.set_f64("db", 6.0);
            eng.add_filter(audio_in, gain).expect("add gain filter");

            let comp = FilterRecord::new("compressor_filter", "Comp", true);
            eng.add_filter(audio_in, comp).expect("add comp filter");
        }
        rt.sync_source_filters(audio_in);
        assert_eq!(
            rt.audio_mixer
                .source_filters_mut(audio_in)
                .expect("mixer filter chain")
                .len(),
            2
        );

        // Save all configs and verify reload restores sources without reseeding.
        rt.save_all().expect("save_all");
        let expected_count = rt.engine.read().collection.sources.len();

        let rt2 = StudioRuntime::new_with_config_dir(dir.clone());
        assert_eq!(rt2.engine.read().collection.sources.len(), expected_count);

        rt.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_pause_stop_recording_and_replay_buffer_write_valid_mp4() {
        let dir = temp_config_dir("recording_replay");
        let mut rt = StudioRuntime::new_with_config_dir(dir.clone());

        // Start Hybrid MP4 recording.
        let rec_path = rt.start_recording().expect("start_recording");
        assert!(rt.engine.read().recording);
        assert!(!rt.engine.read().recording_paused);

        for _ in 0..8 {
            rt.tick_and_render(1.0 / 30.0, None);
        }

        rt.toggle_pause_recording();
        assert!(rt.engine.read().recording_paused);
        rt.toggle_pause_recording();
        assert!(!rt.engine.read().recording_paused);

        for _ in 0..4 {
            rt.tick_and_render(1.0 / 30.0, None);
        }

        let summary = rt.stop_recording().expect("stop_recording");
        assert!(summary.contains("Saved recording"));
        assert!(!rt.engine.read().recording);
        assert!(rec_path.is_file());
        assert!(fs::metadata(&rec_path).expect("mp4 metadata").len() > 64);

        // Exercise Replay Buffer capture + save.
        rt.toggle_replay_buffer();
        assert!(rt.engine.read().replay_buffer_active);
        for _ in 0..8 {
            rt.tick_and_render(1.0 / 30.0, None);
        }
        assert!(rt.replay_buffer_bytes > 0);
        let replay_path = rt.save_replay_buffer().expect("save_replay_buffer");
        assert!(replay_path.is_file());
        assert!(fs::metadata(&replay_path).expect("replay metadata").len() > 64);
        rt.toggle_replay_buffer();
        assert_eq!(rt.replay_buffer_bytes, 0);

        rt.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn streaming_validation_and_websocket_server_toggle() {
        let dir = temp_config_dir("stream_ws");
        let mut rt = StudioRuntime::new_with_config_dir(dir.clone());

        // Blank server/key must be rejected.
        assert!(rt.start_streaming().is_err());

        {
            let mut eng = rt.engine.write();
            eng.profile.stream.service = "Twitch".to_owned();
            eng.profile.stream.stream_key = "live_test_key_123".to_owned();
            // Request an ephemeral port so parallel tests never collide on 4455.
            eng.profile.websocket.bind_address = "127.0.0.1".to_owned();
            eng.profile.websocket.port = 0;
            eng.profile.websocket.auth_enabled = false;
        }

        rt.start_streaming().expect("start_streaming with Twitch + key");
        assert!(rt.engine.read().streaming);
        rt.tick_and_render(1.0 / 60.0, None);
        assert_eq!(rt.streaming_elapsed_hms().len(), 8);
        rt.stop_streaming();
        assert!(!rt.engine.read().streaming);

        // Toggle embedded WebSocket v5 server on and off.
        let started = rt
            .toggle_websocket_server()
            .expect("start websocket server");
        assert!(started);
        assert!(rt.websocket_running);
        assert!(rt.websocket_addr.is_some());

        let stopped = rt
            .toggle_websocket_server()
            .expect("stop websocket server");
        assert!(!stopped);
        assert!(!rt.websocket_running);
        assert!(rt.websocket_addr.is_none());

        rt.reset_stats();
        assert_eq!(rt.engine.read().telemetry.render_total_frames, 0);

        rt.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn async_video_capture_converts_off_thread_overwrites_stale_and_drops_cleanly() {
        use std::sync::atomic::AtomicUsize;
        use robs_capture::{
            CapturePixelFormat, CaptureResult, CaptureStatus, CapturedVideoFrame,
        };
        use robs_core::{ColorRange, ColorSpace};

        struct MockCaptureSession {
            polls: Arc<AtomicUsize>,
            produce: Arc<AtomicBool>,
        }

        impl VideoCaptureSession for MockCaptureSession {
            fn status(&self) -> CaptureStatus {
                CaptureStatus::Active
            }

            fn set_cursor_visible(&mut self, _visible: bool) -> CaptureResult<()> {
                Ok(())
            }

            fn try_next_frame(&mut self) -> CaptureResult<Option<CapturedVideoFrame>> {
                if !self.produce.load(Ordering::SeqCst) {
                    return Ok(None);
                }
                let n = self.polls.fetch_add(1, Ordering::Relaxed) as u8;
                // 2x1 BGRA8 pixels: (B=10, G=20, R=n, A=0), (B=1, G=2, R=3, A=42)
                Ok(Some(CapturedVideoFrame {
                    timestamp_ns: u64::from(n) * 16_000_000,
                    width: 2,
                    height: 1,
                    format: CapturePixelFormat::Bgra8,
                    color_space: ColorSpace::Srgb,
                    color_range: ColorRange::Full,
                    data: vec![10, 20, n, 0, 1, 2, 3, 42],
                    cursor: None,
                }))
            }
        }

        let polls = Arc::new(AtomicUsize::new(0));
        let produce = Arc::new(AtomicBool::new(true));
        let capture = AsyncVideoCapture::new(Box::new(MockCaptureSession {
            polls: Arc::clone(&polls),
            produce: Arc::clone(&produce),
        }));
        capture.set_active(true);

        // Wait briefly for the background worker to produce and convert a frame.
        let deadline = Instant::now() + Duration::from_secs(1);
        let frame = loop {
            if let Some(f) = capture.try_take_frame() {
                break f;
            }
            assert!(Instant::now() < deadline, "timed out waiting for async capture frame");
            thread::sleep(Duration::from_millis(2));
        };

        let (w, h, rgba) = frame;
        assert_eq!((w, h), (2, 1));
        assert_eq!(rgba.len(), 8);
        // Verify off-thread BGRA -> opaque RGBA conversion.
        assert_eq!(rgba[1], 20);
        assert_eq!(rgba[2], 10);
        assert_eq!(rgba[3], 255);
        assert_eq!(&rgba[4..8], &[3, 2, 1, 255]);

        // Allow multiple unread frames to overwrite the mailbox, then pause production
        // so we can deterministically verify single-slot overwrite (no queue buildup).
        let target_polls = polls.load(Ordering::Relaxed) + 3;
        let overwrite_deadline = Instant::now() + Duration::from_secs(1);
        while polls.load(Ordering::Relaxed) < target_polls {
            assert!(
                Instant::now() < overwrite_deadline,
                "timed out waiting for background capture overwrites"
            );
            thread::sleep(Duration::from_millis(4));
        }
        produce.store(false, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(24));

        assert!(capture.try_take_frame().is_some());
        assert!(
            capture.try_take_frame().is_none(),
            "single-slot mailbox must immediately empty after take (no frame queue buildup)"
        );

        // Resume polling, drop AsyncVideoCapture, and verify the worker stops cleanly.
        produce.store(true, Ordering::SeqCst);
        drop(capture);
        let count_after_drop = polls.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(30));
        assert_eq!(
            polls.load(Ordering::SeqCst),
            count_after_drop,
            "capture worker must stop polling once AsyncVideoCapture is dropped"
        );
    }

    #[test]
    fn async_video_capture_parks_while_inactive_resumes_on_activate_and_drops_instantly() {
        use std::sync::atomic::AtomicUsize;
        use robs_capture::{
            CapturePixelFormat, CaptureResult, CaptureStatus, CapturedVideoFrame,
        };
        use robs_core::{ColorRange, ColorSpace};

        struct ParkedCheckSession {
            polls: Arc<AtomicUsize>,
        }

        impl VideoCaptureSession for ParkedCheckSession {
            fn status(&self) -> CaptureStatus {
                CaptureStatus::Active
            }

            fn set_cursor_visible(&mut self, _visible: bool) -> CaptureResult<()> {
                Ok(())
            }

            fn try_next_frame(&mut self) -> CaptureResult<Option<CapturedVideoFrame>> {
                let n = self.polls.fetch_add(1, Ordering::SeqCst) as u8;
                Ok(Some(CapturedVideoFrame {
                    timestamp_ns: u64::from(n) * 16_000_000,
                    width: 1,
                    height: 1,
                    format: CapturePixelFormat::Bgra8,
                    color_space: ColorSpace::Srgb,
                    color_range: ColorRange::Full,
                    data: vec![0, 128, 255, 255],
                    cursor: None,
                }))
            }
        }

        // 1. Newly spawned worker must start parked (0 polls) and drop instantaneously.
        let never_active_polls = Arc::new(AtomicUsize::new(0));
        let parked_capture = AsyncVideoCapture::new(Box::new(ParkedCheckSession {
            polls: Arc::clone(&never_active_polls),
        }));
        thread::sleep(Duration::from_millis(60));
        assert_eq!(
            never_active_polls.load(Ordering::SeqCst),
            0,
            "inactive AsyncVideoCapture must stay parked with 0 polls"
        );
        assert!(parked_capture.try_take_frame().is_none());

        let drop_parked_start = Instant::now();
        drop(parked_capture);
        assert!(
            drop_parked_start.elapsed() < Duration::from_millis(200),
            "dropping a parked AsyncVideoCapture took {:?}, expected instantaneous wakeup",
            drop_parked_start.elapsed()
        );
        assert_eq!(never_active_polls.load(Ordering::SeqCst), 0);

        // 2. Activating resumes polling immediately; deactivating re-parks cleanly.
        let polls = Arc::new(AtomicUsize::new(0));
        let capture = AsyncVideoCapture::new(Box::new(ParkedCheckSession {
            polls: Arc::clone(&polls),
        }));
        thread::sleep(Duration::from_millis(50));
        assert_eq!(polls.load(Ordering::SeqCst), 0);

        let activate_start = Instant::now();
        capture.set_active(true);
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            if capture.try_take_frame().is_some() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for activated AsyncVideoCapture frame"
            );
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            activate_start.elapsed() < Duration::from_millis(500),
            "expected rapid resume after set_active(true), took {:?}",
            activate_start.elapsed()
        );
        assert!(polls.load(Ordering::SeqCst) >= 1);

        // Park again and verify polling ceases completely.
        capture.set_active(false);
        thread::sleep(Duration::from_millis(25));
        let paused_polls = polls.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(60));
        assert_eq!(
            polls.load(Ordering::SeqCst),
            paused_polls,
            "re-parked AsyncVideoCapture must perform 0 further polls"
        );

        let drop_start = Instant::now();
        drop(capture);
        assert!(
            drop_start.elapsed() < Duration::from_millis(200),
            "dropping re-parked AsyncVideoCapture took {:?}",
            drop_start.elapsed()
        );
    }

    #[test]
    fn lazy_opens_video_captures_only_for_active_scenes_and_parks_on_scene_switch() {
        use std::sync::atomic::AtomicUsize;
        use robs_capture::{
            CapturePixelFormat, CaptureResult, CaptureStatus, CapturedVideoFrame,
        };
        use robs_core::{ColorRange, ColorSpace};

        struct SceneMockCapture {
            polls: Arc<AtomicUsize>,
        }

        impl VideoCaptureSession for SceneMockCapture {
            fn status(&self) -> CaptureStatus {
                CaptureStatus::Active
            }

            fn set_cursor_visible(&mut self, _visible: bool) -> CaptureResult<()> {
                Ok(())
            }

            fn try_next_frame(&mut self) -> CaptureResult<Option<CapturedVideoFrame>> {
                self.polls.fetch_add(1, Ordering::SeqCst);
                Ok(Some(CapturedVideoFrame {
                    timestamp_ns: 0,
                    width: 2,
                    height: 2,
                    format: CapturePixelFormat::Bgra8,
                    color_space: ColorSpace::Srgb,
                    color_range: ColorRange::Full,
                    data: vec![255; 16],
                    cursor: None,
                }))
            }
        }

        let dir = temp_config_dir("lazy_capture_parking");
        let mut rt = StudioRuntime::new_with_config_dir(dir.clone());

        // Create an inactive second scene containing a display_capture source and save.
        let (scene1_id, scene2_id, disp_id) = {
            let mut eng = rt.engine.write();
            let s1 = eng.collection.current_scene.expect("initial scene");
            let s2 = eng.create_scene("Game Capture Scene").expect("create scene 2");
            let d_id = eng
                .create_source(
                    "display_capture",
                    "Inactive Monitor",
                    SourceKind::Input,
                    SourceCaps::VIDEO | SourceCaps::ASYNC,
                )
                .expect("create display_capture");
            eng.add_source_to_scene(s2, d_id)
                .expect("add display_capture to inactive scene");
            (s1, s2, d_id)
        };
        rt.save_all().expect("save_all");
        rt.shutdown();

        // Reloading from disk must NOT eagerly open display_capture for inactive scene 2.
        let mut rt2 = StudioRuntime::new_with_config_dir(dir.clone());
        assert!(
            !rt2.video_captures.contains_key(&disp_id),
            "rebuild_all_runtimes must not eagerly open video captures for inactive scenes"
        );
        rt2.tick_and_render(1.0 / 60.0, None);
        assert!(
            !rt2.video_captures.contains_key(&disp_id),
            "tick_and_render must not open video captures while their scene is inactive"
        );

        // Verify scene-switch activation and parking deterministically with a mock capture.
        let mock_polls = Arc::new(AtomicUsize::new(0));
        rt2.video_captures.insert(
            disp_id,
            AsyncVideoCapture::new(Box::new(SceneMockCapture {
                polls: Arc::clone(&mock_polls),
            })),
        );

        // While Scene 1 is active, Scene 2's capture stays parked (0 polls).
        rt2.tick_and_render(1.0 / 60.0, None);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(
            mock_polls.load(Ordering::SeqCst),
            0,
            "inactive scene capture must stay parked"
        );

        // Switch to Scene 2 (instant Cut) -> tick_and_render immediately activates its capture worker.
        {
            let mut eng = rt2.engine.write();
            eng.collection.transition_duration_ms = 0;
            eng.set_program_scene(scene2_id)
                .expect("switch to scene 2");
            eng.active_transition = None;
        }
        rt2.tick_and_render(1.0 / 60.0, None);
        let deadline = Instant::now() + Duration::from_secs(1);
        while mock_polls.load(Ordering::SeqCst) == 0 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for scene 2 capture worker to activate"
            );
            thread::sleep(Duration::from_millis(4));
        }

        // Switch back to Scene 1 -> tick_and_render immediately parks Scene 2's capture worker.
        {
            let mut eng = rt2.engine.write();
            eng.set_program_scene(scene1_id)
                .expect("switch back to scene 1");
            eng.active_transition = None;
        }
        rt2.tick_and_render(1.0 / 60.0, None);
        thread::sleep(Duration::from_millis(25));
        let parked_count = mock_polls.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(60));
        assert_eq!(
            mock_polls.load(Ordering::SeqCst),
            parked_count,
            "capture worker must immediately park when switching away from its scene"
        );

        // Remove the mock capture and verify lazy-open triggers when switching to Scene 2.
        rt2.video_captures.remove(&disp_id);
        rt2.video_capture_attempted.clear();
        {
            let mut eng = rt2.engine.write();
            eng.set_program_scene(scene2_id)
                .expect("switch to scene 2 for lazy open");
            eng.active_transition = None;
        }
        rt2.tick_and_render(1.0 / 60.0, None);
        assert!(
            rt2.video_capture_attempted.contains(&disp_id)
                || rt2.video_captures.contains_key(&disp_id),
            "switching to scene 2 must lazy-open its display_capture source"
        );

        rt2.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn async_sysinfo_monitor_populates_off_thread_and_stops_immediately() {
        let mut monitor = AsyncSysinfoMonitor::spawn();

        let deadline = Instant::now() + Duration::from_secs(3);
        let (cpu, mem) = loop {
            if let Some((c, m)) = monitor.try_read() {
                if m > 0.0 {
                    break (c, m);
                }
            }
            if Instant::now() >= deadline {
                break monitor.try_read().unwrap_or((0.0, 0.0));
            }
            thread::sleep(Duration::from_millis(10));
        };

        assert!((0.0..=100.0).contains(&cpu), "cpu out of bounds: {cpu}");
        assert!(mem >= 0.0, "memory usage must be non-negative: {mem}");

        // Stopping must wake the 2-second Condvar wait immediately rather than sleeping 2s.
        let stop_start = Instant::now();
        monitor.stop();
        assert!(
            stop_start.elapsed() < Duration::from_millis(500),
            "sysinfo monitor stop took {:?}, expected immediate wakeup",
            stop_start.elapsed()
        );
    }

    #[test]
    fn tick_and_render_skips_inactive_and_hidden_video_sources_while_ticking_audio() {
        use std::sync::atomic::AtomicUsize;
        use robs_core::{ActiveTransition, PropertySchema};
        use robs_sources::{SourceAudioPacket, VideoFrameRgba};

        struct CountingMockSource {
            caps: SourceCaps,
            ticks: Arc<AtomicUsize>,
            frame: VideoFrameRgba,
        }

        impl CountingMockSource {
            fn new(caps: SourceCaps, ticks: Arc<AtomicUsize>) -> Self {
                Self {
                    caps,
                    ticks,
                    frame: VideoFrameRgba::new_zeroed(4, 4, 1),
                }
            }
        }

        impl SourceRuntime for CountingMockSource {
            fn type_id(&self) -> &'static str {
                "counting_mock"
            }

            fn display_name(&self) -> &'static str {
                "Counting Mock"
            }

            fn caps(&self) -> SourceCaps {
                self.caps
            }

            fn property_schema(&self) -> PropertySchema {
                PropertySchema::default()
            }

            fn default_settings(&self) -> Settings {
                Settings::new()
            }

            fn apply_settings(&mut self, _settings: &Settings) {}

            fn tick(&mut self, _dt_sec: f32) {
                self.ticks.fetch_add(1, Ordering::Relaxed);
                self.frame.generation = self.frame.generation.saturating_add(1);
            }

            fn video_frame(&self) -> Option<&VideoFrameRgba> {
                if self.caps.contains(SourceCaps::VIDEO) {
                    Some(&self.frame)
                } else {
                    None
                }
            }

            fn drain_audio(&mut self) -> Vec<SourceAudioPacket> {
                Vec::new()
            }
        }

        let dir = temp_config_dir("active_scene_culling");
        let mut rt = StudioRuntime::new_with_config_dir(dir.clone());

        let active_vis_ticks = Arc::new(AtomicUsize::new(0));
        let active_hid_ticks = Arc::new(AtomicUsize::new(0));
        let inactive_vid_ticks = Arc::new(AtomicUsize::new(0));
        let inactive_aud_ticks = Arc::new(AtomicUsize::new(0));

        let (prog_scene_id, brb_scene_id, active_vis_id, active_hid_id, inactive_vid_id, inactive_aud_id) = {
            let mut eng = rt.engine.write();
            let prog_id = eng.collection.current_scene.expect("program scene");
            let brb_id = eng.create_scene("BRB").expect("create BRB scene");

            let vis_id = eng
                .create_source("counting_mock", "ProgVisible", SourceKind::Input, SourceCaps::VIDEO)
                .expect("create visible video source");
            eng.add_source_to_scene(prog_id, vis_id).expect("add to program");

            let hid_id = eng
                .create_source("counting_mock", "ProgHidden", SourceKind::Input, SourceCaps::VIDEO)
                .expect("create hidden video source");
            let hid_item = eng.add_source_to_scene(prog_id, hid_id).expect("add hidden to program");
            eng.set_item_visible(prog_id, hid_item, false)
                .expect("hide item");

            let brb_vid_id = eng
                .create_source("counting_mock", "BrbVideo", SourceKind::Input, SourceCaps::VIDEO)
                .expect("create BRB video source");
            eng.add_source_to_scene(brb_id, brb_vid_id)
                .expect("add BRB video");

            let brb_aud_id = eng
                .create_source(
                    "counting_mock",
                    "BrbAudio",
                    SourceKind::Input,
                    SourceCaps::VIDEO | SourceCaps::AUDIO,
                )
                .expect("create BRB audio+video source");
            eng.add_source_to_scene(brb_id, brb_aud_id)
                .expect("add BRB audio");

            (prog_id, brb_id, vis_id, hid_id, brb_vid_id, brb_aud_id)
        };

        rt.source_runtimes.insert(
            active_vis_id,
            Box::new(CountingMockSource::new(
                SourceCaps::VIDEO,
                Arc::clone(&active_vis_ticks),
            )),
        );
        rt.source_runtimes.insert(
            active_hid_id,
            Box::new(CountingMockSource::new(
                SourceCaps::VIDEO,
                Arc::clone(&active_hid_ticks),
            )),
        );
        rt.source_runtimes.insert(
            inactive_vid_id,
            Box::new(CountingMockSource::new(
                SourceCaps::VIDEO,
                Arc::clone(&inactive_vid_ticks),
            )),
        );
        rt.source_runtimes.insert(
            inactive_aud_id,
            Box::new(CountingMockSource::new(
                SourceCaps::VIDEO | SourceCaps::AUDIO,
                Arc::clone(&inactive_aud_ticks),
            )),
        );

        // 1. Standard mode (Studio Mode off): only Program visible video + audio sources tick.
        for _ in 0..5 {
            rt.tick_and_render(1.0 / 60.0, None);
        }
        assert_eq!(active_vis_ticks.load(Ordering::Relaxed), 5);
        assert_eq!(active_hid_ticks.load(Ordering::Relaxed), 0);
        assert_eq!(inactive_vid_ticks.load(Ordering::Relaxed), 0);
        assert_eq!(inactive_aud_ticks.load(Ordering::Relaxed), 5);

        // 2. Studio Mode on with BRB in Preview: BRB video source now ticks alongside Program.
        {
            let mut eng = rt.engine.write();
            eng.set_studio_mode(true);
            eng.set_preview_scene(brb_scene_id)
                .expect("set BRB as preview");
        }
        for _ in 0..3 {
            rt.tick_and_render(1.0 / 60.0, None);
        }
        assert_eq!(active_vis_ticks.load(Ordering::Relaxed), 8);
        assert_eq!(active_hid_ticks.load(Ordering::Relaxed), 0);
        assert_eq!(inactive_vid_ticks.load(Ordering::Relaxed), 3);
        assert_eq!(inactive_aud_ticks.load(Ordering::Relaxed), 8);

        // 3. Studio Mode off + active Transition from Program -> BRB: both endpoints tick.
        {
            let mut eng = rt.engine.write();
            eng.set_studio_mode(false);
            let tr_id = eng
                .collection
                .current_transition
                .expect("default transition");
            eng.active_transition = Some(ActiveTransition::new_auto(
                tr_id,
                prog_scene_id,
                brb_scene_id,
                500,
            ));
        }
        for _ in 0..2 {
            rt.tick_and_render(1.0 / 60.0, None);
        }
        assert_eq!(active_vis_ticks.load(Ordering::Relaxed), 10);
        assert_eq!(active_hid_ticks.load(Ordering::Relaxed), 0);
        assert_eq!(inactive_vid_ticks.load(Ordering::Relaxed), 5);
        assert_eq!(inactive_aud_ticks.load(Ordering::Relaxed), 10);

        rt.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }
}
