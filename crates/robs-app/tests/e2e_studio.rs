//! Full-stack headless end-to-end integration tests spanning all 8 ROBS library crates:
//! `robs-core`, `robs-audio`, `robs-gpu`, `robs-sources`, `robs-capture`, `robs-media`,
//! `robs-websocket`, and `robs-migrate`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use parking_lot::RwLock;
use robs_audio::filters::GainFilter;
use robs_audio::{
    AUDIO_FRAME_SIZE, AudioFrame, AudioMixer, MeterDecayRate, PeakMeterType, SourceMixerConfig,
    Volmeter, generate_sine_frame, mul_to_db,
};
use robs_capture::{
    AudioCaptureConfig, AudioCaptureTarget, CaptureBackend, CaptureKind, CaptureStatus,
    CaptureTargetId, DisplayCaptureConfig, SYNTH_DISPLAY_ID, SyntheticCaptureBackend,
};
use robs_core::{
    AudioInfo, EventSubscription, GlobalConfig, ProfileConfig, SceneCollection, SceneId, Settings,
    SourceCaps, SourceId, SourceKind, SpeakerLayout, StudioEngine, load_json, load_toml,
};
use robs_gpu::{GpuContext, SceneCompositor};
use robs_media::{
    AudioCodec, AudioEncoder, AudioEncoderConfig, HybridMp4Config, Mp4AudioTrackConfig, Mp4Flavor,
    Mp4VideoTrackConfig, PcmS16AudioEncoder, RateControl, RecordingSession, ReplayBuffer,
    ReplayBufferConfig, SyntheticH264Encoder, VideoCodec, VideoEncoder, VideoEncoderConfig,
};
use robs_migrate::{MigrationOptions, ObsMigrator};
use robs_sources::{ColorSource, SourceRuntime, TestPatternSource, TextSource};
use robs_websocket::{
    EventData, HelloData, IdentifiedData, IdentifyData, RPC_VERSION, RequestData,
    RequestResponseData, RequestStatusCode, WsMessage, WsOpCode, WsServerConfig,
    compute_auth_response, start_server,
};
use serde_json::json;
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

/// RAII temporary directory guard ensuring automatic cleanup even if a test fails.
struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let unique = SceneId::new();
        let path = std::env::temp_dir().join(format!("robs_e2e_{label}_{unique}"));
        fs::create_dir_all(&path).expect("create e2e temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Recursively snapshots every relative file path and its exact bytes inside `root`.
fn snapshot_directory_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).expect("read_dir") {
            let entry = entry.expect("dir entry");
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, out);
            } else {
                let rel = path.strip_prefix(base).expect("strip prefix").to_path_buf();
                let bytes = fs::read(&path).expect("read snapshot file");
                out.insert(rel, bytes);
            }
        }
    }

    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// Minimal ISO BMFF / MP4 box descriptor parsed from disk bytes.
#[derive(Clone, Debug)]
struct ParsedMp4Box {
    fourcc: [u8; 4],
    file_offset: usize,
    header_size: usize,
    total_size: usize,
    is_extended_64: bool,
}

impl ParsedMp4Box {
    fn payload<'a>(&self, data: &'a [u8]) -> &'a [u8] {
        &data[self.file_offset + self.header_size..self.file_offset + self.total_size]
    }
}

/// Parses sequential ISO BMFF boxes within `data[start..end]`.
fn parse_mp4_boxes(data: &[u8], start: usize, end: usize) -> Vec<ParsedMp4Box> {
    let mut boxes = Vec::new();
    let mut cursor = start;
    while cursor + 8 <= end {
        let size32 = u32::from_be_bytes(data[cursor..cursor + 4].try_into().unwrap()) as usize;
        let fourcc: [u8; 4] = data[cursor + 4..cursor + 8].try_into().unwrap();
        let (header_size, total_size, is_extended_64) = if size32 == 1 {
            assert!(
                cursor + 16 <= end,
                "truncated 64-bit MP4 box header at offset {cursor}"
            );
            let largesize =
                u64::from_be_bytes(data[cursor + 8..cursor + 16].try_into().unwrap()) as usize;
            (16, largesize, true)
        } else if size32 == 0 {
            (8, end - cursor, false)
        } else {
            (8, size32, false)
        };
        assert!(
            total_size >= header_size && cursor + total_size <= end,
            "invalid MP4 box {:?} size {total_size} at offset {cursor} (end {end})",
            String::from_utf8_lossy(&fourcc)
        );
        boxes.push(ParsedMp4Box {
            fourcc,
            file_offset: cursor,
            header_size,
            total_size,
            is_extended_64,
        });
        cursor += total_size;
    }
    assert_eq!(cursor, end, "unexpected trailing bytes after MP4 boxes");
    boxes
}

/// Verifies that `mp4_path` is a finalized soft-remuxed Hybrid MP4 containing
/// `ftyp` (`isom`), 64-bit `mdat`, and non-fragmented `moov` with video + audio `trak` boxes.
fn assert_valid_hybrid_mp4(mp4_path: &Path) {
    let bytes = fs::read(mp4_path).expect("read finalized MP4 from disk");
    assert!(bytes.len() > 64, "MP4 file should be non-trivial in size");

    let top = parse_mp4_boxes(&bytes, 0, bytes.len());
    assert_eq!(
        top.len(),
        3,
        "expected exactly [ftyp, mdat, moov] top-level boxes in {}",
        mp4_path.display()
    );
    assert_eq!(&top[0].fourcc, b"ftyp");
    assert_eq!(
        &top[0].payload(&bytes)[0..4],
        b"isom",
        "finalized Hybrid MP4 ftyp major brand must be 'isom'"
    );

    assert_eq!(&top[1].fourcc, b"mdat");
    assert!(
        top[1].is_extended_64,
        "soft-remuxed mdat must use 64-bit largesize box header"
    );
    assert!(
        top[1].total_size > top[1].header_size,
        "mdat payload must be non-empty"
    );

    assert_eq!(&top[2].fourcc, b"moov");
    let moov_children = parse_mp4_boxes(
        &bytes,
        top[2].file_offset + top[2].header_size,
        top[2].file_offset + top[2].total_size,
    );
    assert!(
        moov_children.iter().any(|b| &b.fourcc == b"mvhd"),
        "moov must contain mvhd"
    );
    assert!(
        moov_children.iter().all(|b| &b.fourcc != b"mvex"),
        "soft-remuxed non-fragmented moov must not contain mvex"
    );
    let trak_count = moov_children
        .iter()
        .filter(|b| &b.fourcc == b"trak")
        .count();
    assert_eq!(
        trak_count, 2,
        "expected 1 video track + 1 audio track inside moov"
    );
}

/// Populates a realistic legacy OBS Studio directory tree with `global.ini`, `user.ini`,
/// `basic/profiles/Main/{basic.ini, service.json}`, and `basic/scenes/Stream.json`.
fn create_realistic_legacy_obs_dir(obs_root: &Path) {
    fs::write(
        obs_root.join("global.ini"),
        "\
[Basic]
Profile=Main
SceneCollection=Stream
[BasicWindow]
StudioMode=false
SnappingEnabled=true
SnapDistance=10
[General]
ConfirmOnExit=true
WarnBeforeStartingStream=true
",
    )
    .expect("write global.ini");

    fs::write(
        obs_root.join("user.ini"),
        "\
[BasicWindow]
DrawSafeAreas=true
ShowSourceIcons=true
",
    )
    .expect("write user.ini");

    let profile_dir = obs_root.join("basic/profiles/Main");
    fs::create_dir_all(&profile_dir).expect("create profile dir");
    fs::write(
        profile_dir.join("basic.ini"),
        "\
[General]
Name=Main
[Video]
BaseCX=320
BaseCY=180
OutputCX=160
OutputCY=90
FPSType=0
FPSCommon=30
ScaleType=lanczos
ColorFormat=NV12
ColorSpace=709
ColorRange=Partial
[Audio]
SampleRate=48000
ChannelSetup=Stereo
[Output]
Mode=Simple
Reconnect=true
RetryDelay=5
MaxRetries=10
[SimpleOutput]
VBitrate=6000
ABitrate=160
RecFormat2=hybrid_mp4
RecRB=true
RecRBTime=15
RecRBSize=256
",
    )
    .expect("write basic.ini");

    fs::write(
        profile_dir.join("service.json"),
        r#"{
  "type": "rtmp_common",
  "settings": {
    "service": "Twitch",
    "server": "rtmp://live.twitch.tv/app",
    "key": "live_e2e_stream_key"
  }
}"#,
    )
    .expect("write service.json");

    let scenes_dir = obs_root.join("basic/scenes");
    fs::create_dir_all(&scenes_dir).expect("create scenes dir");
    fs::write(
        scenes_dir.join("Stream.json"),
        r#"{
  "name": "Stream",
  "version": 1,
  "resolution": { "x": 320, "y": 180 },
  "current_scene": "Main Scene",
  "current_transition": "Fade",
  "transition_duration": 300,
  "scene_order": [{ "name": "Main Scene" }],
  "transitions": [
    {
      "id": "fade_transition",
      "name": "Fade",
      "settings": {}
    }
  ],
  "sources": [
    {
      "id": "color_source_v3",
      "name": "Studio Backdrop",
      "uuid": "11111111-1111-4111-8111-111111111111",
      "settings": {
        "color": 4289935140,
        "width": 320,
        "height": 180
      },
      "filters": [
        {
          "id": "chroma_key_filter_v2",
          "name": "Chroma Key",
          "enabled": true,
          "settings": {
            "key_color_type": "green",
            "similarity": 350,
            "smoothness": 80,
            "spill": 100
          }
        }
      ]
    },
    {
      "id": "text_gdiplus_v3",
      "name": "Live Banner",
      "uuid": "22222222-2222-4222-8222-222222222222",
      "settings": {
        "text": "ROBS LIVE",
        "color": 4294967295,
        "opacity": 100,
        "outline": true,
        "outline_size": 2,
        "font": {
          "face": "Sans",
          "size": 32,
          "style": "Regular"
        }
      }
    },
    {
      "id": "wasapi_input_capture",
      "name": "Studio Mic",
      "uuid": "33333333-3333-4333-8333-333333333333",
      "volume": 1.0,
      "muted": false,
      "mixers": 3,
      "settings": {
        "device_id": "default"
      },
      "filters": [
        {
          "id": "gain_filter",
          "name": "Mic Boost",
          "enabled": true,
          "settings": {
            "db": 6.0
          }
        }
      ]
    },
    {
      "id": "scene",
      "name": "Main Scene",
      "uuid": "44444444-4444-4444-8444-444444444444",
      "settings": {
        "id_counter": 2,
        "items": [
          {
            "id": 1,
            "name": "Studio Backdrop",
            "source_uuid": "11111111-1111-4111-8111-111111111111",
            "visible": true,
            "pos": { "x": 0.0, "y": 0.0 },
            "scale": { "x": 1.0, "y": 1.0 }
          },
          {
            "id": 2,
            "name": "Live Banner",
            "source_uuid": "22222222-2222-4222-8222-222222222222",
            "visible": true,
            "pos": { "x": 20.0, "y": 24.0 },
            "scale": { "x": 1.0, "y": 1.0 }
          }
        ]
      }
    }
  ]
}"#,
    )
    .expect("write Stream.json");
}

#[test]
fn e2e_legacy_obs_migrate_compose_audio_and_mp4_record() {
    let sandbox = TempDirGuard::new("full_pipeline");
    let obs_root = sandbox.path().join("obs-studio");
    let robs_root = sandbox.path().join("robs-config");
    let output_dir = sandbox.path().join("recordings");
    fs::create_dir_all(&obs_root).expect("create obs_root");
    fs::create_dir_all(&output_dir).expect("create output_dir");

    // -------------------------------------------------------------------------
    // Stage 1: Build realistic legacy OBS Studio folder & snapshot its bytes
    // -------------------------------------------------------------------------
    create_realistic_legacy_obs_dir(&obs_root);
    let obs_before = snapshot_directory_tree(&obs_root);

    // -------------------------------------------------------------------------
    // Stage 2: Run ObsMigrator::migrate() and verify zero mutation of source OBS
    // -------------------------------------------------------------------------
    let report = ObsMigrator::migrate(&MigrationOptions {
        obs_config_root: obs_root.clone(),
        robs_config_root: robs_root.clone(),
        import_global: true,
        import_profiles: true,
        import_collections: true,
        overwrite_existing: false,
        import_secrets: true,
    })
    .expect("ObsMigrator::migrate succeeds");

    let obs_after = snapshot_directory_tree(&obs_root);
    assert_eq!(
        obs_before, obs_after,
        "legacy OBS Studio source directory must never be mutated"
    );

    assert!(report.global_migrated);
    assert_eq!(report.profiles_migrated, vec!["Main".to_owned()]);
    assert_eq!(report.collections_migrated.len(), 1);
    assert_eq!(report.collections_migrated[0].0, "Stream");
    assert_eq!(report.collections_migrated[0].1.scenes_imported, 1);
    assert_eq!(report.collections_migrated[0].1.sources_imported, 3);
    assert_eq!(report.collections_migrated[0].1.filters_imported, 2);
    assert_eq!(report.collections_migrated[0].1.transitions_imported, 1);

    // -------------------------------------------------------------------------
    // Stage 3: Load migrated config into StudioEngine, instantiate live sources,
    //          exercise SyntheticCaptureBackend, and render on headless wgpu GPU
    // -------------------------------------------------------------------------
    let migrated_global: GlobalConfig =
        load_toml(robs_root.join("global.toml")).expect("load migrated global.toml");
    let migrated_profile: ProfileConfig =
        load_toml(robs_root.join("profiles/Main.toml")).expect("load migrated Main.toml");
    let migrated_collection: SceneCollection =
        load_json(robs_root.join("scenes/Stream.json")).expect("load migrated Stream.json");

    assert_eq!(migrated_global.active_profile, "Main");
    assert_eq!(migrated_global.active_collection, "Stream");
    assert!(migrated_global.ui.show_safe_areas);
    assert_eq!(migrated_profile.video.base_width, 320);
    assert_eq!(migrated_profile.video.base_height, 180);
    assert_eq!(migrated_profile.video.output_width, 160);
    assert_eq!(migrated_profile.video.output_height, 90);
    assert_eq!(migrated_profile.stream.service, "Twitch");
    assert_eq!(migrated_profile.stream.stream_key, "live_e2e_stream_key");

    let mut engine = StudioEngine::new_default();
    engine.global = migrated_global;
    engine.profile = migrated_profile;
    engine.collection = migrated_collection;

    let color_rec = engine
        .collection
        .sources
        .iter()
        .find(|s| s.type_id == "color_source")
        .expect("migrated color_source")
        .clone();
    let text_rec = engine
        .collection
        .sources
        .iter()
        .find(|s| s.type_id == "text_source")
        .expect("migrated text_source")
        .clone();
    let mic_rec = engine
        .collection
        .sources
        .iter()
        .find(|s| s.type_id == "audio_input_capture")
        .expect("migrated audio_input_capture")
        .clone();

    assert!(
        color_rec
            .filters
            .iter()
            .any(|f| f.type_id == "chroma_key_filter" && !f.is_audio),
        "migrated color source must carry chroma_key_filter"
    );
    let migrated_gain_db = mic_rec
        .filters
        .iter()
        .find(|f| f.type_id == "gain_filter" && f.is_audio)
        .expect("migrated mic must carry gain_filter")
        .settings
        .get_f64("db") as f32;
    assert!(
        (migrated_gain_db - 6.0).abs() < 1e-3,
        "migrated gain_filter db should be 6.0, got {migrated_gain_db}"
    );
    assert_eq!(mic_rec.audio.mixers_mask, 0b0000_0011);

    // Add a live TestPatternSource into the active scene so all three source runtimes
    // compose together on the GPU canvas.
    let main_scene_id = engine
        .collection
        .current_scene
        .expect("migrated current_scene");
    let test_pattern_id = engine
        .create_source(
            "test_pattern",
            "SMPTE Pattern",
            SourceKind::Input,
            SourceCaps::VIDEO | SourceCaps::AUDIO,
        )
        .expect("create test_pattern source");
    let tp_item_id = engine
        .add_source_to_scene(main_scene_id, test_pattern_id)
        .expect("add test_pattern item");
    // Place the test pattern cleanly in the bottom-right corner of the 320x180 canvas.
    let mut tp_tf = engine
        .get_scene(main_scene_id)
        .expect("main scene")
        .items
        .iter()
        .find(|i| i.id == tp_item_id)
        .expect("test pattern item")
        .transform
        .clone();
    tp_tf.pos = glam::Vec2::new(210.0, 96.0);
    engine
        .set_item_transform(main_scene_id, tp_item_id, tp_tf)
        .expect("position test pattern item");

    // Instantiate live robs-sources runtimes from migrated/configured Settings.
    let mut color_src = ColorSource::with_settings(&color_rec.settings);
    let mut text_src = TextSource::new();
    text_src.apply_settings(&text_rec.settings);

    let mut tp_settings = Settings::new();
    tp_settings.set_i64("width", 96);
    tp_settings.set_i64("height", 64);
    tp_settings.set_bool("animate", true);
    tp_settings.set_bool("tone_enabled", true);
    tp_settings.set_f64("tone_freq_hz", 440.0);
    tp_settings.set_f64("tone_volume", 0.25);
    let mut test_pattern_src = TestPatternSource::with_settings(&tp_settings);

    color_src.tick(1.0 / 30.0);
    text_src.tick(1.0 / 30.0);
    test_pattern_src.tick(1.0 / 30.0);

    let color_frame = color_src.video_frame().expect("ColorSource video frame");
    let text_frame = text_src.video_frame().expect("TextSource video frame");
    let tp_frame = test_pattern_src
        .video_frame()
        .expect("TestPatternSource video frame")
        .clone();
    assert!(color_frame.is_valid());
    assert!(text_frame.is_valid());
    assert!(tp_frame.is_valid());
    let tp_audio = test_pattern_src.drain_audio();
    assert!(
        !tp_audio.is_empty() && tp_audio.iter().all(|pkt| pkt.is_valid()),
        "TestPatternSource with tone_enabled=true must emit valid planar audio packets"
    );

    // Exercise robs-capture (SyntheticCaptureBackend) for display + audio capture.
    let capture_backend = SyntheticCaptureBackend::new();
    let display_targets = capture_backend
        .enumerator()
        .list_targets(CaptureKind::Display)
        .expect("list synthetic displays");
    assert!(!display_targets.is_empty());
    let mut display_session = capture_backend
        .open_display(DisplayCaptureConfig {
            target_id: CaptureTargetId::new(SYNTH_DISPLAY_ID),
            capture_cursor: true,
            force_sdr: false,
        })
        .expect("open synthetic display capture");
    assert_eq!(display_session.status(), CaptureStatus::Active);
    let captured_video = display_session
        .try_next_frame()
        .expect("poll synthetic display")
        .expect("synthetic display frame ready");
    assert!(captured_video.width > 0 && captured_video.height > 0);

    let mut audio_capture_session = capture_backend
        .open_audio(AudioCaptureConfig {
            target: AudioCaptureTarget::DefaultInput,
            use_device_timing: false,
        })
        .expect("open synthetic audio capture");
    let mut captured_audio_chunks = Vec::new();
    audio_capture_session
        .drain_chunks(&mut captured_audio_chunks)
        .expect("drain synthetic audio");
    assert!(
        !captured_audio_chunks.is_empty(),
        "synthetic audio capture must yield planar audio chunks"
    );

    // Initialize headless wgpu context and SceneCompositor, upload live source textures,
    // render a full Program + scaled Output frame, and read back RGBA8 pixels.
    let gpu = GpuContext::new_headless().expect("initialize headless wgpu context");
    let base_w = engine.profile.video.base_width;
    let base_h = engine.profile.video.base_height;
    let out_w = engine.profile.video.output_width;
    let out_h = engine.profile.video.output_height;

    let mut compositor =
        SceneCompositor::new(gpu, base_w, base_h, out_w, out_h).expect("create SceneCompositor");

    compositor
        .upload_source_rgba(
            color_rec.id,
            color_frame.width,
            color_frame.height,
            color_frame.generation,
            &color_frame.data,
        )
        .expect("upload ColorSource texture");
    compositor
        .upload_source_rgba(
            text_rec.id,
            text_frame.width,
            text_frame.height,
            text_frame.generation,
            &text_frame.data,
        )
        .expect("upload TextSource texture");
    compositor
        .upload_source_rgba(
            test_pattern_id,
            tp_frame.width,
            tp_frame.height,
            tp_frame.generation,
            &tp_frame.data,
        )
        .expect("upload TestPatternSource texture");

    compositor
        .render_frame(&engine, 0.0, true)
        .expect("render headless GPU frame");

    let (prog_w, prog_h, prog_rgba) = compositor
        .readback_program_rgba()
        .expect("readback Program RGBA8");
    assert_eq!((prog_w, prog_h), (base_w, base_h));
    assert_eq!(prog_rgba.len(), (base_w * base_h * 4) as usize);
    let non_zero_program_pixels = prog_rgba
        .chunks_exact(4)
        .filter(|px| px[3] > 0 && (px[0] > 0 || px[1] > 0 || px[2] > 0))
        .count();
    assert!(
        non_zero_program_pixels > (base_w * base_h / 2) as usize,
        "rendered GPU Program frame must contain non-empty composited pixels (got {non_zero_program_pixels})"
    );

    let (rb_out_w, rb_out_h, output_rgba) = compositor
        .readback_output_rgba()
        .expect("readback scaled Output RGBA8");
    assert_eq!((rb_out_w, rb_out_h), (out_w, out_h));
    assert_eq!(output_rgba.len(), (out_w * out_h * 4) as usize);
    let non_zero_output_pixels = output_rgba
        .chunks_exact(4)
        .filter(|px| px[3] > 0 && (px[0] > 0 || px[1] > 0 || px[2] > 0))
        .count();
    assert!(
        non_zero_output_pixels > (out_w * out_h / 2) as usize,
        "scaled GPU Output frame must contain non-empty pixels (got {non_zero_output_pixels})"
    );

    // -------------------------------------------------------------------------
    // Stage 4: AudioMixer + GainFilter (+6 dB) + Volmeter + multi-track routing
    // -------------------------------------------------------------------------
    let audio_info = AudioInfo {
        sample_rate: engine.profile.audio.sample_rate,
        speakers: engine.profile.audio.speakers,
    };
    assert_eq!(audio_info.sample_rate, 48_000);
    assert_eq!(audio_info.speakers, SpeakerLayout::Stereo);

    let mut mixer = AudioMixer::new(audio_info);
    mixer.set_meter_settings(PeakMeterType::TruePeak, MeterDecayRate::Fast);

    // Source 1 (migrated Studio Mic): tracks 1 & 2 (mask 0b0000_0011) + migrated +6 dB GainFilter.
    mixer.register_source(
        mic_rec.id,
        SourceMixerConfig {
            volume: mic_rec.audio.volume,
            muted: mic_rec.audio.muted,
            mixers_mask: mic_rec.audio.mixers_mask,
            ..SourceMixerConfig::default()
        },
    );
    mixer
        .source_filters_mut(mic_rec.id)
        .expect("mic filter chain")
        .push(Box::new(GainFilter::from_db(migrated_gain_db)));

    // Source 2 (TestPattern / synthetic capture): routed exclusively to track 3 (mask 0b0000_0100).
    let aux_source_id = SourceId::new();
    mixer.register_source(
        aux_source_id,
        SourceMixerConfig {
            volume: 1.0,
            muted: false,
            mixers_mask: 0b0000_0100,
            ..SourceMixerConfig::default()
        },
    );

    // Feed 1024-sample stereo sine audio into Source 1 (amplitude 0.25 -> after +6 dB gain ≈ 0.499,
    // which is ≈ -6.04 dBFS) and captured/test-pattern audio into Source 2.
    let mut mic_phase = 0.0_f32;
    let mut standalone_volmeter = Volmeter::new(PeakMeterType::TruePeak, MeterDecayRate::Fast);
    let mut mixed_ticks = Vec::new();

    for tick_idx in 0..4u64 {
        let ts_ns = tick_idx * 21_333_333;
        let mic_frame = generate_sine_frame(
            1000.0,
            0.25,
            audio_info.sample_rate,
            audio_info.speakers,
            AUDIO_FRAME_SIZE,
            &mut mic_phase,
            ts_ns,
        );
        mixer.push_source_audio(mic_rec.id, &mic_frame);

        let chunk = &captured_audio_chunks[0];
        let aux_frame = AudioFrame {
            planes: chunk.planes.clone(),
            frames: chunk.frames,
            sample_rate: chunk.sample_rate,
            layout: chunk.layout,
            timestamp_ns: ts_ns,
        };
        mixer.push_source_audio(aux_source_id, &aux_frame);

        let mixed = mixer.mix_tick();
        standalone_volmeter.process(&mixed.tracks[0], 1.0, false);
        standalone_volmeter.tick_ballistics(AUDIO_FRAME_SIZE as f32 / audio_info.sample_rate as f32);
        mixed_ticks.push(mixed);
    }

    // Verify accurate dB metering on Source 1 (+6 dB applied to 0.25 amplitude => ~ -6.0 dBFS peak).
    let mic_meter = mixer
        .volmeter_snapshot(mic_rec.id)
        .expect("mic volmeter snapshot");
    assert_eq!(mic_meter.channels.len(), 2);
    let expected_post_gain_peak_db = mul_to_db(0.25) + migrated_gain_db;
    for ch in &mic_meter.channels {
        assert!(
            (ch.peak_db - expected_post_gain_peak_db).abs() < 1.5,
            "expected post-gain peak near {expected_post_gain_peak_db:.2} dB, got {:.2} dB",
            ch.peak_db
        );
        assert!(
            ch.magnitude_db.is_finite() && ch.magnitude_db > -25.0,
            "VU magnitude should be active, got {:.2} dB",
            ch.magnitude_db
        );
        assert!(!ch.clipped, "0.5 peak must not clip");
    }

    let standalone_snap = standalone_volmeter.snapshot();
    assert_eq!(standalone_snap.channels.len(), 2);
    assert!(standalone_snap.channels[0].peak_db > -10.0);

    // Verify multi-track routing isolation on the mixed ticks:
    // - Track 0 & Track 1 receive Source 1 (non-zero, identical)
    // - Track 2 receives Source 2 exclusively (non-zero)
    // - Tracks 3, 4, 5 are completely silent
    let check_tick = &mixed_ticks[1];
    let peak_abs = |frame: &AudioFrame| -> f32 {
        frame
            .planes
            .iter()
            .flat_map(|p| p.iter())
            .fold(0.0_f32, |acc, &s| acc.max(s.abs()))
    };
    let track0_peak = peak_abs(&check_tick.tracks[0]);
    let track1_peak = peak_abs(&check_tick.tracks[1]);
    let track2_peak = peak_abs(&check_tick.tracks[2]);
    assert!(
        (track0_peak - 0.5).abs() < 0.05,
        "Track 1 peak should reflect +6 dB gain (~0.5), got {track0_peak}"
    );
    assert!(
        (track0_peak - track1_peak).abs() < 1e-5,
        "Track 1 and Track 2 should carry identical Source 1 mix"
    );
    assert!(
        track2_peak > 0.1,
        "Track 3 should carry Source 2 captured audio, got {track2_peak}"
    );
    for silent_idx in 3..6 {
        assert_eq!(
            peak_abs(&check_tick.tracks[silent_idx]),
            0.0,
            "Unrouted track {} must remain completely silent",
            silent_idx + 1
        );
    }

    // -------------------------------------------------------------------------
    // Stage 5: Encode video + audio (SyntheticH264Encoder + PcmS16AudioEncoder),
    //          feed RecordingSession::start_mp4 AND ReplayBuffer, finalize & verify MP4 boxes
    // -------------------------------------------------------------------------
    let fps_num = engine.profile.video.fps_num;
    let fps_den = engine.profile.video.fps_den;

    let mut video_encoder = SyntheticH264Encoder::new(VideoEncoderConfig {
        width: out_w,
        height: out_h,
        fps_num,
        fps_den,
        bitrate_kbps: engine.profile.simple_output.video_bitrate_kbps,
        keyint_secs: 1, // Keyframe every 30 frames -> 2+ GOPs across 65 frames
        rate_control: RateControl::Cbr,
        codec: VideoCodec::H264,
    })
    .expect("create SyntheticH264Encoder");

    let mut audio_encoder = PcmS16AudioEncoder::new(AudioEncoderConfig {
        sample_rate: audio_info.sample_rate,
        speakers: audio_info.speakers,
        bitrate_kbps: engine.profile.simple_output.audio_bitrate_kbps,
        codec: AudioCodec::PcmS16,
    })
    .expect("create PcmS16AudioEncoder");

    let mp4_cfg = HybridMp4Config {
        flavor: Mp4Flavor::HybridMp4,
        video: Some(Mp4VideoTrackConfig {
            width: out_w,
            height: out_h,
            fps_num,
            fps_den,
            codec: VideoCodec::H264,
            extra_data: video_encoder.avcc_extradata(),
        }),
        audio_tracks: vec![Mp4AudioTrackConfig {
            sample_rate: audio_info.sample_rate,
            channels: audio_info.speakers.channels() as u16,
            codec: AudioCodec::PcmS16,
            extra_data: Vec::new(),
        }],
        creation_time_mac_secs: 3_800_000_000,
        split_max_bytes: None,
        split_max_duration_secs: None,
    };

    let rec_path = output_dir.join("e2e_recording.mp4");
    let replay_path = output_dir.join("e2e_replay.mp4");

    let mut recording = RecordingSession::start_mp4(&rec_path, mp4_cfg.clone())
        .expect("start Hybrid MP4 recording session");
    recording.add_chapter("Stream Start");

    let mut replay_buffer = ReplayBuffer::new(ReplayBufferConfig {
        max_time_secs: 15,
        max_size_mb: 64,
    });

    // Encode 65 video frames (~2.17s at 30 fps => 3 keyframes / GOPs) interleaved with
    // corresponding 1024-sample audio packets at 48 kHz.
    let mut audio_sample_cursor: i64 = 0;
    for frame_idx in 0..65i64 {
        let video_ts_usec = frame_idx * 1_000_000 * i64::from(fps_den) / i64::from(fps_num);
        let video_pkts = video_encoder
            .encode_rgba(&output_rgba, frame_idx, video_ts_usec)
            .expect("encode synthetic H.264 frame");
        for pkt in video_pkts {
            replay_buffer.push(pkt.clone());
            recording.push_packet(pkt).expect("push video packet");
        }

        // Keep audio packets caught up with video timestamp.
        while (audio_sample_cursor * 1_000_000 / i64::from(audio_info.sample_rate)) <= video_ts_usec
        {
            let audio_ts_usec =
                audio_sample_cursor * 1_000_000 / i64::from(audio_info.sample_rate);
            let tick = &mixed_ticks[(audio_sample_cursor as usize / AUDIO_FRAME_SIZE) % mixed_ticks.len()];
            let audio_pkts = audio_encoder
                .encode_planar(&tick.tracks[0].planes, audio_sample_cursor, audio_ts_usec)
                .expect("encode PCM S16 audio packet");
            for pkt in audio_pkts {
                replay_buffer.push(pkt.clone());
                recording.push_packet(pkt).expect("push audio packet");
            }
            audio_sample_cursor += AUDIO_FRAME_SIZE as i64;
        }
    }

    // Flush encoders and verify ReplayBuffer + RecordingSession finalization.
    for pkt in video_encoder.flush().expect("flush video encoder") {
        replay_buffer.push(pkt.clone());
        recording.push_packet(pkt).expect("push flushed video");
    }
    for pkt in audio_encoder.flush().expect("flush audio encoder") {
        replay_buffer.push(pkt.clone());
        recording.push_packet(pkt).expect("push flushed audio");
    }

    let replay_stats = replay_buffer
        .save_to_mp4(&replay_path, mp4_cfg)
        .expect("save replay buffer to Hybrid MP4");
    assert!(replay_stats.soft_remuxed);
    assert!(replay_stats.packets_written > 65);
    assert!(replay_stats.fragments_written >= 2);

    let rec_summary = recording.stop().expect("finalize recording MP4");
    assert_eq!(rec_summary.output_path, rec_path);
    let rec_mp4_stats = rec_summary
        .mp4_stats
        .expect("MP4 recording must return Mp4FinalStats");
    assert!(rec_mp4_stats.soft_remuxed);
    assert!(rec_mp4_stats.packets_written > 65);
    assert!(rec_mp4_stats.fragments_written >= 2);

    // Validate ISO BMFF box structure (`ftyp` + 64-bit `mdat` + non-fragmented `moov`)
    // on BOTH finalized MP4 files on disk.
    assert_valid_hybrid_mp4(&rec_path);
    assert_valid_hybrid_mp4(&replay_path);
}

/// Reads the next text WebSocket frame with a bounded timeout and decodes it as a [`WsMessage`].
async fn read_ws_message<S>(stream: &mut S) -> WsMessage
where
    S: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let frame = timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("timed out waiting for WebSocket frame")
        .expect("WebSocket stream closed unexpectedly")
        .expect("WebSocket receive error");
    match frame {
        Message::Text(text) => serde_json::from_str(&text).expect("valid WsMessage JSON"),
        other => panic!("expected WebSocket text frame, got {other:?}"),
    }
}

/// Serializes and sends an OBS WebSocket v5 message frame.
async fn send_ws_message<S>(stream: &mut S, op: WsOpCode, payload: &impl serde::Serialize)
where
    S: SinkExt<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let msg = WsMessage::from_payload(op, payload).expect("serialize WsMessage");
    let text = serde_json::to_string(&msg).expect("encode WsMessage JSON");
    stream
        .send(Message::Text(text.into()))
        .await
        .expect("send WebSocket text frame");
}

#[tokio::test]
async fn e2e_websocket_v5_controls_live_studio_engine_and_transitions() {
    // -------------------------------------------------------------------------
    // Stage 1: Boot StudioEngine + authenticated OBS WebSocket v5 server on :0
    // -------------------------------------------------------------------------
    let mut initial_engine = StudioEngine::new_default();
    initial_engine.telemetry.active_fps = 60.0;
    initial_engine.telemetry.cpu_usage_percent = 12.5;
    initial_engine.telemetry.memory_usage_mb = 256.0;
    initial_engine.telemetry.render_total_frames = 1200;
    initial_engine.telemetry.encode_total_frames = 1200;

    let engine = Arc::new(RwLock::new(initial_engine));
    let password = "robs-e2e-websocket-password";

    let server = start_server(
        Arc::clone(&engine),
        WsServerConfig {
            bind_addr: "127.0.0.1".to_owned(),
            port: 0,
            password: Some(password.to_owned()),
        },
    )
    .await
    .expect("start OBS WebSocket v5 server");

    let url = format!("ws://{}", server.local_addr());

    // -------------------------------------------------------------------------
    // Stage 2: Connect client and complete SHA-256 auth handshake (Hello -> Identify -> Identified)
    // -------------------------------------------------------------------------
    let (mut ws, _) = connect_async(&url)
        .await
        .expect("connect tokio_tungstenite client");

    let hello_msg = read_ws_message(&mut ws).await;
    assert_eq!(hello_msg.op_code(), Some(WsOpCode::Hello));
    let hello: HelloData = serde_json::from_value(hello_msg.d).expect("decode HelloData");
    assert_eq!(hello.rpc_version, RPC_VERSION);
    let challenge = hello
        .authentication
        .expect("server must send SHA-256 auth challenge");

    let auth_response = compute_auth_response(password, &challenge.salt, &challenge.challenge);
    send_ws_message(
        &mut ws,
        WsOpCode::Identify,
        &IdentifyData {
            rpc_version: RPC_VERSION,
            authentication: Some(auth_response),
            event_subscriptions: Some(EventSubscription::ALL_STANDARD.bits()),
        },
    )
    .await;

    let identified_msg = read_ws_message(&mut ws).await;
    assert_eq!(identified_msg.op_code(), Some(WsOpCode::Identified));
    let identified: IdentifiedData =
        serde_json::from_value(identified_msg.d).expect("decode IdentifiedData");
    assert_eq!(identified.negotiated_rpc_version, RPC_VERSION);

    // -------------------------------------------------------------------------
    // Stage 3: Execute RPC requests and assert both responses and live Events
    // -------------------------------------------------------------------------

    // 3a. CreateScene("Gameplay") -> RequestResponse + SceneCreated event
    send_ws_message(
        &mut ws,
        WsOpCode::Request,
        &RequestData {
            request_type: "CreateScene".to_owned(),
            request_id: "req-create-scene".to_owned(),
            request_data: Some(json!({ "sceneName": "Gameplay" })),
        },
    )
    .await;

    let mut got_create_resp = false;
    let mut got_scene_created_ev = false;
    while !(got_create_resp && got_scene_created_ev) {
        let msg = read_ws_message(&mut ws).await;
        match msg.op_code() {
            Some(WsOpCode::RequestResponse) => {
                let resp: RequestResponseData =
                    serde_json::from_value(msg.d).expect("RequestResponseData");
                assert_eq!(resp.request_id, "req-create-scene");
                assert!(resp.request_status.result);
                assert_eq!(resp.request_status.code, RequestStatusCode::Success.as_u32());
                got_create_resp = true;
            }
            Some(WsOpCode::Event) => {
                let ev: EventData = serde_json::from_value(msg.d).expect("EventData");
                if ev.event_type == "SceneCreated" {
                    assert_eq!(ev.event_data["sceneName"], "Gameplay");
                    assert_eq!(ev.event_intent, EventSubscription::SCENES.bits());
                    got_scene_created_ev = true;
                }
            }
            other => panic!("unexpected opcode while waiting for CreateScene: {other:?}"),
        }
    }

    // 3b. SetStudioModeEnabled(true) -> RequestResponse + StudioModeStateChanged event
    send_ws_message(
        &mut ws,
        WsOpCode::Request,
        &RequestData {
            request_type: "SetStudioModeEnabled".to_owned(),
            request_id: "req-studio-mode".to_owned(),
            request_data: Some(json!({ "studioModeEnabled": true })),
        },
    )
    .await;

    let mut got_studio_resp = false;
    let mut got_studio_ev = false;
    while !(got_studio_resp && got_studio_ev) {
        let msg = read_ws_message(&mut ws).await;
        match msg.op_code() {
            Some(WsOpCode::RequestResponse) => {
                let resp: RequestResponseData =
                    serde_json::from_value(msg.d).expect("RequestResponseData");
                assert_eq!(resp.request_id, "req-studio-mode");
                assert!(resp.request_status.result);
                got_studio_resp = true;
            }
            Some(WsOpCode::Event) => {
                let ev: EventData = serde_json::from_value(msg.d).expect("EventData");
                if ev.event_type == "StudioModeStateChanged" {
                    assert_eq!(ev.event_data["studioModeEnabled"], true);
                    assert_eq!(ev.event_intent, EventSubscription::UI.bits());
                    got_studio_ev = true;
                }
            }
            other => panic!("unexpected opcode while waiting for StudioModeStateChanged: {other:?}"),
        }
    }
    assert!(engine.read().global.ui.studio_mode);

    // 3c. SetCurrentPreviewScene("Gameplay") -> RequestResponse + CurrentPreviewSceneChanged event
    send_ws_message(
        &mut ws,
        WsOpCode::Request,
        &RequestData {
            request_type: "SetCurrentPreviewScene".to_owned(),
            request_id: "req-preview-scene".to_owned(),
            request_data: Some(json!({ "sceneName": "Gameplay" })),
        },
    )
    .await;

    let mut got_preview_resp = false;
    let mut got_preview_ev = false;
    while !(got_preview_resp && got_preview_ev) {
        let msg = read_ws_message(&mut ws).await;
        match msg.op_code() {
            Some(WsOpCode::RequestResponse) => {
                let resp: RequestResponseData =
                    serde_json::from_value(msg.d).expect("RequestResponseData");
                assert_eq!(resp.request_id, "req-preview-scene");
                assert!(resp.request_status.result);
                got_preview_resp = true;
            }
            Some(WsOpCode::Event) => {
                let ev: EventData = serde_json::from_value(msg.d).expect("EventData");
                if ev.event_type == "CurrentPreviewSceneChanged" {
                    assert_eq!(ev.event_data["sceneName"], "Gameplay");
                    assert_eq!(ev.event_intent, EventSubscription::SCENES.bits());
                    got_preview_ev = true;
                }
            }
            other => {
                panic!("unexpected opcode while waiting for CurrentPreviewSceneChanged: {other:?}")
            }
        }
    }

    // 3d. TriggerStudioModeTransition -> RequestResponse + SceneTransitionStarted + CurrentProgramSceneChanged
    send_ws_message(
        &mut ws,
        WsOpCode::Request,
        &RequestData {
            request_type: "TriggerStudioModeTransition".to_owned(),
            request_id: "req-trigger-transition".to_owned(),
            request_data: None,
        },
    )
    .await;

    let mut got_tr_resp = false;
    let mut got_tr_started_ev = false;
    let mut got_program_changed_ev = false;
    while !(got_tr_resp && got_tr_started_ev && got_program_changed_ev) {
        let msg = read_ws_message(&mut ws).await;
        match msg.op_code() {
            Some(WsOpCode::RequestResponse) => {
                let resp: RequestResponseData =
                    serde_json::from_value(msg.d).expect("RequestResponseData");
                assert_eq!(resp.request_id, "req-trigger-transition");
                assert!(resp.request_status.result);
                got_tr_resp = true;
            }
            Some(WsOpCode::Event) => {
                let ev: EventData = serde_json::from_value(msg.d).expect("EventData");
                match ev.event_type.as_str() {
                    "SceneTransitionStarted" => got_tr_started_ev = true,
                    "CurrentProgramSceneChanged" => {
                        assert_eq!(ev.event_data["sceneName"], "Gameplay");
                        got_program_changed_ev = true;
                    }
                    _ => {}
                }
            }
            other => {
                panic!("unexpected opcode while waiting for TriggerStudioModeTransition: {other:?}")
            }
        }
    }

    // Advance the active StudioEngine transition to completion and verify SceneTransitionEnded arrives.
    assert!(
        engine.write().tick_transition(0.5),
        "active 300ms Fade transition should complete after 0.5s tick"
    );
    let mut got_tr_ended_ev = false;
    while !got_tr_ended_ev {
        let msg = read_ws_message(&mut ws).await;
        if msg.op_code() == Some(WsOpCode::Event) {
            let ev: EventData = serde_json::from_value(msg.d).expect("EventData");
            if ev.event_type == "SceneTransitionEnded" {
                got_tr_ended_ev = true;
            }
        }
    }

    assert_eq!(
        engine.read().program_scene().map(|s| s.name.as_str()),
        Some("Gameplay"),
        "StudioEngine program scene must be 'Gameplay' after transition"
    );

    // 3e. GetStats -> verify live telemetry metrics returned accurately
    send_ws_message(
        &mut ws,
        WsOpCode::Request,
        &RequestData {
            request_type: "GetStats".to_owned(),
            request_id: "req-get-stats".to_owned(),
            request_data: None,
        },
    )
    .await;

    let stats_msg = read_ws_message(&mut ws).await;
    assert_eq!(stats_msg.op_code(), Some(WsOpCode::RequestResponse));
    let stats_resp: RequestResponseData =
        serde_json::from_value(stats_msg.d).expect("GetStats RequestResponseData");
    assert_eq!(stats_resp.request_id, "req-get-stats");
    assert!(stats_resp.request_status.result);
    let stats_data = stats_resp
        .response_data
        .expect("GetStats response_data present");
    assert_eq!(stats_data["activeFps"], 60.0);
    assert_eq!(stats_data["cpuUsage"], 12.5);
    assert_eq!(stats_data["memoryUsage"], 256.0);
    assert_eq!(stats_data["renderTotalFrames"], 1200);
    assert_eq!(stats_data["outputTotalFrames"], 1200);

    // -------------------------------------------------------------------------
    // Stage 4: Cleanly close client and shut down WebSocket server
    // -------------------------------------------------------------------------
    let _ = ws.close(None).await;
    drop(ws);
    server.shutdown().await;
}
