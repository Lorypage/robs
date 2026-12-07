//! Pure-Rust RTMP 1.0 streaming client with OBS-grade congestion control.
//!
//! Includes:
//! - Full RTMP 1.0 TCP handshake (`C0/C1/S0/S1/S2/C2`), chunk stream
//!   multiplexing/demultiplexing, protocol control messages, and AMF0 publish
//!   negotiation (`connect`, `releaseStream`, `FCPublish`, `createStream`,
//!   `publish`, `@setDataFrame`/`onMetaData`).
//! - [`FrameDropController`]: OBS priority-based frame dropping (`Disposable` ->
//!   `High` at 700 ms -> `Highest` at 900 ms) that never drops audio or
//!   keyframes.
//! - [`DynamicBitrateController`]: OBS Dynamic Bitrate (DBR) throughput
//!   estimator with congestion step-down and 4-second recovery ramp.
//! - [`ReconnectBackoff`]: exponential reconnect backoff (`1.5x`, capped at
//!   15 minutes).

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::{Duration, Instant};

use crate::amf0::{self, Amf0Value};
use crate::error::{MediaError, MediaResult};
use crate::flv_mux::{encode_audio_tag_payload, encode_video_tag_payload};
use crate::packet::{AudioCodec, EncoderPacket, NalPriority, PacketKind, VideoCodec};

/// Default RTMP TCP port.
pub const DEFAULT_RTMP_PORT: u16 = 1935;
/// Default RTMPS TCP port.
pub const DEFAULT_RTMPS_PORT: u16 = 443;
/// RTMP 1.0 version byte sent in C0/S0.
const RTMP_VERSION: u8 = 0x03;
/// RTMP 1.0 handshake payload size (C1, S1, C2, S2).
const HANDSHAKE_SIZE: usize = 1536;
/// Default outbound RTMP chunk size negotiated after handshake.
const DEFAULT_OUTBOUND_CHUNK_SIZE: usize = 4096;
/// Initial RTMP chunk size defined by the specification prior to `SetChunkSize`.
const INITIAL_CHUNK_SIZE: usize = 128;

/// Chunk stream ID for protocol control messages.
const CSID_PROTOCOL_CONTROL: u32 = 2;
/// Chunk stream ID for NetConnection AMF0 commands.
const CSID_COMMAND: u32 = 3;
/// Chunk stream ID for AMF0 metadata / audio payloads.
const CSID_AUDIO_AND_DATA: u32 = 4;
/// Chunk stream ID for video payloads.
const CSID_VIDEO: u32 = 6;
/// Chunk stream ID for NetStream publish command.
const CSID_STREAM_COMMAND: u32 = 8;

/// RTMP message type: Set Chunk Size.
const MSG_SET_CHUNK_SIZE: u8 = 1;
/// RTMP message type: Abort Message.
const MSG_ABORT: u8 = 2;
/// RTMP message type: Acknowledgement.
const MSG_ACK: u8 = 3;
/// RTMP message type: User Control Message.
const MSG_USER_CONTROL: u8 = 4;
/// RTMP message type: Window Acknowledgement Size.
const MSG_WINDOW_ACK_SIZE: u8 = 5;
/// RTMP message type: Set Peer Bandwidth.
const MSG_SET_PEER_BANDWIDTH: u8 = 6;
/// RTMP message type: Audio data (FLV audio tag payload).
const MSG_AUDIO: u8 = 8;
/// RTMP message type: Video data (FLV video tag payload).
const MSG_VIDEO: u8 = 9;
/// RTMP message type: AMF0 Data message (`@setDataFrame` / `onMetaData`).
const MSG_DATA_AMF0: u8 = 18;
/// RTMP message type: AMF0 Command message (`connect`, `publish`, etc.).
const MSG_COMMAND_AMF0: u8 = 20;

/// User control event: Ping Request.
const USER_CTRL_PING_REQUEST: u16 = 6;
/// User control event: Ping Response.
const USER_CTRL_PING_RESPONSE: u16 = 7;

/// Maximum backoff delay for reconnection (15 minutes in milliseconds).
const MAX_RECONNECT_DELAY_MS: u64 = 900_000;

/// Configuration parameters for an RTMP 1.0 publishing session.
#[derive(Clone, Debug)]
pub struct RtmpConfig {
    /// RTMP ingest URL (`rtmp://host[:port]/app[/instance]`).
    pub url: String,
    /// Publishing stream key / name.
    pub stream_key: String,
    /// Queue latency threshold (ms) before dropping B-frames (`< High`).
    pub drop_threshold_ms: i64,
    /// Queue latency threshold (ms) before dropping P-frames (`< Highest`).
    pub pframe_drop_threshold_ms: i64,
    /// Enables OBS-style Dynamic Bitrate adaptation.
    pub dynamic_bitrate: bool,
    /// Starting video encoder bitrate in kilobits per second.
    pub initial_bitrate_kbps: u32,
    /// Minimum permitted video bitrate under DBR in kilobits per second.
    pub min_bitrate_kbps: u32,
    /// Maximum permitted video bitrate under DBR in kilobits per second.
    pub max_bitrate_kbps: u32,
    /// Audio stream bitrate in kilobits per second (reserved from link budget).
    pub audio_bitrate_kbps: u32,
    /// Whether automatic reconnection is enabled after disconnect.
    pub reconnect_enabled: bool,
    /// Initial reconnect delay in milliseconds (default: 2000 ms).
    pub reconnect_initial_delay_ms: u64,
    /// Maximum number of reconnect attempts before giving up (default: 20).
    pub reconnect_max_retries: u32,
}

impl Default for RtmpConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            stream_key: String::new(),
            drop_threshold_ms: 700,
            pframe_drop_threshold_ms: 900,
            dynamic_bitrate: false,
            initial_bitrate_kbps: 6000,
            min_bitrate_kbps: 300,
            max_bitrate_kbps: 6000,
            audio_bitrate_kbps: 160,
            reconnect_enabled: true,
            reconnect_initial_delay_ms: 2000,
            reconnect_max_retries: 20,
        }
    }
}

/// Parses an RTMP URL of the form `rtmp://host[:port]/app[/instance]` into
/// `(host, port, app)`.
///
/// Defaults to port `1935` for `rtmp://` and port `443` for `rtmps://`.
pub fn parse_rtmp_url(url: &str) -> MediaResult<(String, u16, String)> {
    let trimmed = url.trim();
    let (rest, default_port) = if let Some(r) = trimmed.strip_prefix("rtmp://") {
        (r, DEFAULT_RTMP_PORT)
    } else if let Some(r) = trimmed.strip_prefix("rtmps://") {
        (r, DEFAULT_RTMPS_PORT)
    } else {
        return Err(rtmp_invalid_input(format!(
            "unsupported RTMP URL scheme (expected rtmp:// or rtmps://): {url}"
        )));
    };

    let (authority, raw_app) = rest.split_once('/').ok_or_else(|| {
        rtmp_invalid_input(format!("RTMP URL missing application path: {url}"))
    })?;

    if authority.is_empty() {
        return Err(rtmp_invalid_input(format!(
            "RTMP URL missing hostname: {url}"
        )));
    }

    let (host, port) = if let Some(ipv6_rest) = authority.strip_prefix('[') {
        let (h, after) = ipv6_rest.split_once(']').ok_or_else(|| {
            rtmp_invalid_input(format!("unterminated IPv6 literal in RTMP URL: {url}"))
        })?;
        let p = if after.is_empty() {
            default_port
        } else if let Some(port_str) = after.strip_prefix(':') {
            parse_port(port_str, url)?
        } else {
            return Err(rtmp_invalid_input(format!(
                "invalid authority syntax in RTMP URL: {url}"
            )));
        };
        (h.to_owned(), p)
    } else if let Some((h, port_str)) = authority.rsplit_once(':') {
        (h.to_owned(), parse_port(port_str, url)?)
    } else {
        (authority.to_owned(), default_port)
    };

    if host.is_empty() {
        return Err(rtmp_invalid_input(format!(
            "RTMP URL has empty host: {url}"
        )));
    }

    let app = raw_app.trim_matches('/').to_owned();
    if app.is_empty() {
        return Err(rtmp_invalid_input(format!(
            "RTMP URL has empty application name: {url}"
        )));
    }

    Ok((host, port, app))
}

fn parse_port(port_str: &str, url: &str) -> MediaResult<u16> {
    let port: u16 = port_str
        .parse()
        .map_err(|_| rtmp_invalid_input(format!("invalid port '{port_str}' in RTMP URL: {url}")))?;
    if port == 0 {
        return Err(rtmp_invalid_input(format!(
            "port cannot be 0 in RTMP URL: {url}"
        )));
    }
    Ok(port)
}

/// OBS-style priority frame dropper protecting RTMP send queues from unbounded
/// bufferbloat while preserving audio and video keyframes.
#[derive(Clone, Debug)]
pub struct FrameDropController {
    drop_threshold_ms: i64,
    pframe_drop_threshold_ms: i64,
    min_priority: NalPriority,
    dropped_frames: u64,
    last_buffer_duration_ms: i64,
}

impl FrameDropController {
    /// Creates a new controller with the specified B-frame and P-frame drop
    /// thresholds in milliseconds (OBS defaults: `700` and `900`).
    pub fn new(drop_threshold_ms: i64, pframe_drop_threshold_ms: i64) -> Self {
        Self {
            drop_threshold_ms: drop_threshold_ms.max(0),
            pframe_drop_threshold_ms: pframe_drop_threshold_ms.max(drop_threshold_ms.max(0)),
            min_priority: NalPriority::Disposable,
            dropped_frames: 0,
            last_buffer_duration_ms: 0,
        }
    }

    /// Evaluates an incoming packet against the current send `queue`.
    ///
    /// Returns `true` if `incoming` should be accepted into `queue`, or `false`
    /// if it should be dropped. When queue latency exceeds
    /// `drop_threshold_ms` or `pframe_drop_threshold_ms`, lower-priority
    /// non-keyframe video packets already in `queue` are evicted immediately.
    ///
    /// Audio packets and video keyframes are never dropped.
    pub fn evaluate(
        &mut self,
        queue: &mut VecDeque<EncoderPacket>,
        incoming: &EncoderPacket,
    ) -> bool {
        // Audio is never dropped.
        if incoming.kind == PacketKind::Audio {
            return true;
        }

        let last_dts_ms = packet_dts_ms(incoming);
        let first_non_kf_dts_ms = queue
            .iter()
            .find(|p| p.kind == PacketKind::Video && !p.keyframe)
            .map(packet_dts_ms)
            .unwrap_or(last_dts_ms);

        let buffer_duration_ms = (last_dts_ms - first_non_kf_dts_ms).max(0);
        self.last_buffer_duration_ms = buffer_duration_ms;

        if buffer_duration_ms > self.pframe_drop_threshold_ms {
            self.purge_below(queue, NalPriority::Highest);
            if self.min_priority < NalPriority::Highest {
                self.min_priority = NalPriority::Highest;
            }
        } else if buffer_duration_ms > self.drop_threshold_ms {
            self.purge_below(queue, NalPriority::High);
            if self.min_priority < NalPriority::High {
                self.min_priority = NalPriority::High;
            }
        }

        // Video keyframes are never dropped and reset recovery state.
        if incoming.keyframe {
            self.min_priority = NalPriority::Disposable;
            return true;
        }

        if incoming.priority < self.min_priority {
            self.dropped_frames += 1;
            false
        } else {
            // Once an incoming video packet meets min_priority, clear drop filter.
            self.min_priority = NalPriority::Disposable;
            true
        }
    }

    /// Current minimum accepted NAL priority for non-keyframe video packets.
    pub fn min_priority(&self) -> NalPriority {
        self.min_priority
    }

    /// Total number of video frames dropped (both evicted from queue and
    /// rejected on ingress).
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames
    }

    /// Most recently measured queue buffer duration in milliseconds.
    pub fn buffer_duration_ms(&self) -> i64 {
        self.last_buffer_duration_ms
    }

    /// Normalized congestion indicator in `0.0..=1.0`.
    pub fn congestion(&self) -> f32 {
        if self.pframe_drop_threshold_ms <= 0 {
            return 0.0;
        }
        (self.last_buffer_duration_ms as f32 / self.pframe_drop_threshold_ms as f32).clamp(0.0, 1.0)
    }

    /// Resets drop state and counters.
    pub fn reset(&mut self) {
        self.min_priority = NalPriority::Disposable;
        self.dropped_frames = 0;
        self.last_buffer_duration_ms = 0;
    }

    fn purge_below(&mut self, queue: &mut VecDeque<EncoderPacket>, threshold: NalPriority) {
        let mut dropped_now = 0u64;
        queue.retain(|pkt| {
            let keep = pkt.kind == PacketKind::Audio || pkt.keyframe || pkt.priority >= threshold;
            if !keep {
                dropped_now += 1;
            }
            keep
        });
        self.dropped_frames += dropped_now;
    }
}

/// Sample recorded by [`DynamicBitrateController`] for throughput estimation.
#[derive(Clone, Copy, Debug)]
struct SendSample {
    at: Instant,
    bytes: usize,
    send_duration: Duration,
}

/// OBS-style Dynamic Bitrate (DBR) controller.
///
/// Estimates link throughput over a 1000–2000 ms sliding window, lowers the
/// target video bitrate in 100 kbps steps (down to a floor of `50` kbps) when
/// queue latency reaches `>= 200 ms`, and ramps back up by
/// `original_bitrate / 10` every 4 seconds once uncongested.
#[derive(Clone, Debug)]
pub struct DynamicBitrateController {
    original_bitrate_kbps: u32,
    current_bitrate_kbps: u32,
    min_bitrate_kbps: u32,
    max_bitrate_kbps: u32,
    audio_bitrate_kbps: u32,
    samples: VecDeque<SendSample>,
    est_bitrate_kbps: Option<u32>,
    recovery_armed_at: Option<Instant>,
    uncongested_since: Option<Instant>,
    congested: bool,
}

impl DynamicBitrateController {
    /// Minimum absolute floor for DBR video bitrate in kbps.
    pub const ABSOLUTE_MIN_BITRATE_KBPS: u32 = 50;
    /// Queue latency threshold (ms) that triggers bitrate reduction.
    pub const CONGESTION_THRESHOLD_MS: i64 = 200;
    /// Step size (kbps) when lowering bitrate under congestion.
    pub const STEP_DOWN_KBPS: u32 = 100;
    /// Minimum uncongested duration before stepping bitrate back up.
    pub const RECOVERY_HOLD: Duration = Duration::from_secs(4);
    /// Minimum sampling window duration (ms) before estimating throughput.
    pub const MIN_WINDOW_MS: u64 = 1000;
    /// Maximum sampling window duration (ms) retained in history.
    pub const MAX_WINDOW_MS: u64 = 2000;

    /// Creates a new DBR controller from video and audio bitrate limits.
    pub fn new(
        initial_bitrate_kbps: u32,
        min_bitrate_kbps: u32,
        max_bitrate_kbps: u32,
        audio_bitrate_kbps: u32,
    ) -> Self {
        let floor = min_bitrate_kbps.max(Self::ABSOLUTE_MIN_BITRATE_KBPS);
        let ceiling = max_bitrate_kbps.max(floor);
        let initial = initial_bitrate_kbps.clamp(floor, ceiling);
        Self {
            original_bitrate_kbps: initial,
            current_bitrate_kbps: initial,
            min_bitrate_kbps: floor,
            max_bitrate_kbps: ceiling,
            audio_bitrate_kbps,
            samples: VecDeque::new(),
            est_bitrate_kbps: None,
            recovery_armed_at: None,
            uncongested_since: None,
            congested: false,
        }
    }

    /// Records a completed socket write at timestamp `now` and updates the
    /// sliding-window throughput estimate.
    pub fn record_send(&mut self, bytes: usize, send_duration: Duration, now: Instant) {
        self.samples.push_back(SendSample {
            at: now,
            bytes,
            send_duration,
        });

        let max_window = Duration::from_millis(Self::MAX_WINDOW_MS);
        while let Some(front) = self.samples.front() {
            if now.saturating_duration_since(front.at) > max_window {
                self.samples.pop_front();
            } else {
                break;
            }
        }

        self.recompute_estimate(now);
    }

    /// Evaluates congestion at timestamp `now` given the current queue
    /// `buffer_duration_ms`.
    ///
    /// Returns `Some(new_bitrate_kbps)` if the target video bitrate changed, or
    /// `None` if it remains unchanged.
    pub fn update(&mut self, buffer_duration_ms: i64, now: Instant) -> Option<u32> {
        if buffer_duration_ms >= Self::CONGESTION_THRESHOLD_MS {
            self.congested = true;
            self.recovery_armed_at = Some(now);
            self.uncongested_since = None;

            let target = self
                .est_bitrate_kbps
                .unwrap_or_else(|| self.current_bitrate_kbps.saturating_sub(Self::STEP_DOWN_KBPS))
                .clamp(self.min_bitrate_kbps, self.current_bitrate_kbps);

            let stepped = self
                .current_bitrate_kbps
                .saturating_sub(Self::STEP_DOWN_KBPS)
                .max(target)
                .max(self.min_bitrate_kbps);

            // If target is strictly below current, ensure we lower by up to 100 kbps.
            let next = if target < self.current_bitrate_kbps {
                let delta = (self.current_bitrate_kbps - target).min(Self::STEP_DOWN_KBPS);
                self.current_bitrate_kbps
                    .saturating_sub(delta)
                    .max(self.min_bitrate_kbps)
            } else {
                stepped
            };

            if next < self.current_bitrate_kbps {
                self.current_bitrate_kbps = next;
                return Some(next);
            }
            return None;
        }

        // Uncongested path: arm / check the 4-second recovery timer.
        self.congested = false;
        if self.current_bitrate_kbps >= self.original_bitrate_kbps {
            self.uncongested_since = None;
            self.recovery_armed_at = None;
            return None;
        }

        let start = *self.uncongested_since.get_or_insert(now);
        let armed_elapsed = self
            .recovery_armed_at
            .map(|t| now.saturating_duration_since(t) >= Self::RECOVERY_HOLD)
            .unwrap_or(true);

        if armed_elapsed && now.saturating_duration_since(start) >= Self::RECOVERY_HOLD {
            let step_up = (self.original_bitrate_kbps / 10).max(Self::ABSOLUTE_MIN_BITRATE_KBPS);
            let next = self
                .current_bitrate_kbps
                .saturating_add(step_up)
                .min(self.original_bitrate_kbps)
                .min(self.max_bitrate_kbps);
            self.uncongested_since = Some(now);
            self.recovery_armed_at = Some(now);
            if next != self.current_bitrate_kbps {
                self.current_bitrate_kbps = next;
                return Some(next);
            }
        }

        None
    }

    /// Current target video bitrate in kbps.
    pub fn current_bitrate_kbps(&self) -> u32 {
        self.current_bitrate_kbps
    }

    /// Configured baseline video bitrate in kbps.
    pub fn original_bitrate_kbps(&self) -> u32 {
        self.original_bitrate_kbps
    }

    /// Most recent estimated available video throughput in kbps, if a full
    /// 1000 ms window of send samples has been observed.
    pub fn est_bitrate_kbps(&self) -> Option<u32> {
        self.est_bitrate_kbps
    }

    /// Returns `true` if the most recent [`Self::update`] observed congestion.
    pub fn is_congested(&self) -> bool {
        self.congested
    }

    fn recompute_estimate(&mut self, now: Instant) {
        let Some(oldest) = self.samples.front() else {
            self.est_bitrate_kbps = None;
            return;
        };

        let span = now.saturating_duration_since(oldest.at);
        let total_send_dur: Duration = self.samples.iter().map(|s| s.send_duration).sum();
        let effective_dur = span.max(total_send_dur);

        if effective_dur < Duration::from_millis(Self::MIN_WINDOW_MS) {
            return;
        }

        let total_bytes: u64 = self.samples.iter().map(|s| s.bytes as u64).sum();
        let secs = effective_dur.as_secs_f64();
        if secs <= 0.0 {
            return;
        }

        let total_kbps = ((total_bytes as f64 * 8.0) / (secs * 1000.0)).round() as u32;
        let video_kbps = total_kbps
            .saturating_sub(self.audio_bitrate_kbps)
            .max(Self::ABSOLUTE_MIN_BITRATE_KBPS);
        self.est_bitrate_kbps = Some(video_kbps);
    }
}

/// OBS-style exponential reconnect backoff scheduler.
///
/// Starts at `initial_delay_ms` (default 2000 ms), multiplies by `1.5` after
/// each failed attempt, caps at 15 minutes (`900_000` ms), and stops once
/// `max_retries` attempts have been issued.
#[derive(Clone, Debug)]
pub struct ReconnectBackoff {
    initial_delay_ms: u64,
    current_delay_ms: u64,
    max_retries: u32,
    attempts: u32,
}

impl ReconnectBackoff {
    /// Creates a new backoff scheduler.
    pub fn new(initial_delay_ms: u64, max_retries: u32) -> Self {
        let clamped_initial = initial_delay_ms.min(MAX_RECONNECT_DELAY_MS);
        Self {
            initial_delay_ms: clamped_initial,
            current_delay_ms: clamped_initial,
            max_retries,
            attempts: 0,
        }
    }

    /// Returns the delay to wait before the next reconnect attempt, or `None`
    /// if `max_retries` has been exhausted.
    pub fn next_delay(&mut self) -> Option<Duration> {
        if self.attempts >= self.max_retries {
            return None;
        }

        let delay_ms = self.current_delay_ms.min(MAX_RECONNECT_DELAY_MS);
        self.attempts += 1;

        let next = ((delay_ms as f64) * 1.5).round() as u64;
        self.current_delay_ms = next.min(MAX_RECONNECT_DELAY_MS);

        Some(Duration::from_millis(delay_ms))
    }

    /// Resets attempt counter and delay back to the initial value after a
    /// successful connection.
    pub fn reset(&mut self) {
        self.attempts = 0;
        self.current_delay_ms = self.initial_delay_ms;
    }

    /// Number of reconnect attempts already scheduled.
    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    /// Maximum configured reconnect attempts.
    pub fn max_retries(&self) -> u32 {
        self.max_retries
    }

    /// Returns `true` if further retry attempts are permitted.
    pub fn can_retry(&self) -> bool {
        self.attempts < self.max_retries
    }
}

/// Snapshot of runtime statistics for an [`RtmpClient`] session.
#[derive(Clone, Debug, Default)]
pub struct RtmpStats {
    /// Whether the RTMP TCP transport is currently connected and publishing.
    pub connected: bool,
    /// Cumulative payload and framing bytes written to the socket.
    pub total_bytes_sent: u64,
    /// Total video media packets transmitted.
    pub video_packets_sent: u64,
    /// Total audio media packets transmitted.
    pub audio_packets_sent: u64,
    /// Total video frames dropped due to congestion.
    pub dropped_frames: u64,
    /// Current target video bitrate in kbps (tracks DBR if enabled).
    pub current_bitrate_kbps: u32,
    /// Normalized congestion metric in `0.0..=1.0`.
    pub congestion: f32,
    /// Active outbound RTMP chunk size in bytes.
    pub chunk_size_out: usize,
    /// Active inbound RTMP chunk size in bytes.
    pub chunk_size_in: usize,
    /// Negotiated RTMP publish message stream ID.
    pub stream_id: u32,
}

/// Header state remembered per inbound chunk stream ID for delta chunk formats.
#[derive(Clone, Debug, Default)]
struct ChunkReadState {
    timestamp: u32,
    timestamp_delta: u32,
    message_length: usize,
    message_type_id: u8,
    payload: Vec<u8>,
}

/// Reassembled RTMP message read from the peer.
#[derive(Clone, Debug)]
struct RtmpMessage {
    message_type_id: u8,
    payload: Vec<u8>,
}

/// Pure-Rust RTMP 1.0 publishing client over TCP.
pub struct RtmpClient {
    stream: TcpStream,
    config: RtmpConfig,
    stream_id: u32,
    chunk_size_out: usize,
    chunk_size_in: usize,
    peer_window_ack_size: u32,
    connected: bool,
    total_bytes_sent: u64,
    video_packets_sent: u64,
    audio_packets_sent: u64,
    base_dts_ms: Option<i64>,
    read_states: HashMap<u32, ChunkReadState>,
    frame_dropper: FrameDropController,
    dbr: Option<DynamicBitrateController>,
}

impl RtmpClient {
    /// Connects to an RTMP server, performs the RTMP 1.0 C0/C1/S0/S1/S2/C2
    /// handshake, sets the outbound chunk size to 4096 bytes, and executes the
    /// AMF0 `connect`, `releaseStream`, `FCPublish`, `createStream`, and
    /// `publish` negotiation.
    pub fn connect(config: &RtmpConfig) -> MediaResult<Self> {
        let (host, port, app) = parse_rtmp_url(&config.url)?;
        if config.stream_key.is_empty() {
            return Err(rtmp_invalid_input("RTMP stream key cannot be empty"));
        }

        let stream = TcpStream::connect((host.as_str(), port))?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;

        let dbr = if config.dynamic_bitrate {
            Some(DynamicBitrateController::new(
                config.initial_bitrate_kbps,
                config.min_bitrate_kbps,
                config.max_bitrate_kbps,
                config.audio_bitrate_kbps,
            ))
        } else {
            None
        };

        let mut client = Self {
            stream,
            config: config.clone(),
            stream_id: 1,
            chunk_size_out: INITIAL_CHUNK_SIZE,
            chunk_size_in: INITIAL_CHUNK_SIZE,
            peer_window_ack_size: 2_500_000,
            connected: false,
            total_bytes_sent: 0,
            video_packets_sent: 0,
            audio_packets_sent: 0,
            base_dts_ms: None,
            read_states: HashMap::new(),
            frame_dropper: FrameDropController::new(
                config.drop_threshold_ms,
                config.pframe_drop_threshold_ms,
            ),
            dbr,
        };

        // 1. RTMP 1.0 handshake (C0/C1 -> S0/S1/S2 -> C2).
        client.perform_handshake()?;

        // 2. Negotiate larger outbound chunk size (4096 bytes).
        client.send_set_chunk_size(DEFAULT_OUTBOUND_CHUNK_SIZE as u32)?;
        client.chunk_size_out = DEFAULT_OUTBOUND_CHUNK_SIZE;

        // 3. AMF0 `connect` (transaction ID 1.0).
        let connect_obj = Amf0Value::Object(vec![
            ("app".to_owned(), Amf0Value::String(app)),
            ("type".to_owned(), Amf0Value::String("nonprivate".to_owned())),
            (
                "flashVer".to_owned(),
                Amf0Value::String("FMLE/3.0 (compatible; ROBS/0.3)".to_owned()),
            ),
            ("tcUrl".to_owned(), Amf0Value::String(config.url.clone())),
            ("fpad".to_owned(), Amf0Value::Boolean(false)),
            ("capabilities".to_owned(), Amf0Value::Number(15.0)),
            ("audioCodecs".to_owned(), Amf0Value::Number(3191.0)),
            ("videoCodecs".to_owned(), Amf0Value::Number(252.0)),
            ("videoFunction".to_owned(), Amf0Value::Number(1.0)),
        ]);
        client.send_amf0_command(
            CSID_COMMAND,
            0,
            &[
                Amf0Value::String("connect".to_owned()),
                Amf0Value::Number(1.0),
                connect_obj,
            ],
        )?;
        client.wait_for_tx_result(1.0)?;

        // 4. `releaseStream` (tx 2.0) and `FCPublish` (tx 3.0).
        client.send_amf0_command(
            CSID_COMMAND,
            0,
            &[
                Amf0Value::String("releaseStream".to_owned()),
                Amf0Value::Number(2.0),
                Amf0Value::Null,
                Amf0Value::String(config.stream_key.clone()),
            ],
        )?;
        client.send_amf0_command(
            CSID_COMMAND,
            0,
            &[
                Amf0Value::String("FCPublish".to_owned()),
                Amf0Value::Number(3.0),
                Amf0Value::Null,
                Amf0Value::String(config.stream_key.clone()),
            ],
        )?;

        // 5. `createStream` (tx 4.0) -> extract server-assigned stream ID.
        client.send_amf0_command(
            CSID_COMMAND,
            0,
            &[
                Amf0Value::String("createStream".to_owned()),
                Amf0Value::Number(4.0),
                Amf0Value::Null,
            ],
        )?;
        let create_resp = client.wait_for_tx_result(4.0)?;
        if let Some(id_num) = create_resp.get(3).and_then(Amf0Value::as_number)
            && id_num >= 1.0
        {
            client.stream_id = id_num as u32;
        }

        // 6. `publish(stream_key, "live")` on negotiated stream ID.
        client.send_amf0_command(
            CSID_STREAM_COMMAND,
            client.stream_id,
            &[
                Amf0Value::String("publish".to_owned()),
                Amf0Value::Number(5.0),
                Amf0Value::Null,
                Amf0Value::String(config.stream_key.clone()),
                Amf0Value::String("live".to_owned()),
            ],
        )?;
        client.wait_for_publish_start()?;

        client.connected = true;
        Ok(client)
    }

    /// Sends an AMF0 `@setDataFrame` / `onMetaData` script message describing
    /// the published video and audio streams.
    #[allow(clippy::too_many_arguments)]
    pub fn send_metadata(
        &mut self,
        width: u32,
        height: u32,
        fps: f64,
        video_bitrate_kbps: u32,
        audio_bitrate_kbps: u32,
        sample_rate: u32,
        stereo: bool,
    ) -> MediaResult<()> {
        self.ensure_connected()?;
        let meta = Amf0Value::EcmaArray(vec![
            ("width".to_owned(), Amf0Value::Number(f64::from(width))),
            ("height".to_owned(), Amf0Value::Number(f64::from(height))),
            ("framerate".to_owned(), Amf0Value::Number(fps)),
            (
                "videodatarate".to_owned(),
                Amf0Value::Number(f64::from(video_bitrate_kbps)),
            ),
            ("videocodecid".to_owned(), Amf0Value::Number(7.0)), // AVC
            (
                "audiodatarate".to_owned(),
                Amf0Value::Number(f64::from(audio_bitrate_kbps)),
            ),
            (
                "audiosamplerate".to_owned(),
                Amf0Value::Number(f64::from(sample_rate)),
            ),
            ("audiosamplesize".to_owned(), Amf0Value::Number(16.0)),
            ("stereo".to_owned(), Amf0Value::Boolean(stereo)),
            ("audiocodecid".to_owned(), Amf0Value::Number(10.0)), // AAC
            (
                "encoder".to_owned(),
                Amf0Value::String("ROBS 0.3".to_owned()),
            ),
        ]);

        let payload = amf0::encode_values(&[
            Amf0Value::String("@setDataFrame".to_owned()),
            Amf0Value::String("onMetaData".to_owned()),
            meta,
        ]);
        self.send_message(CSID_AUDIO_AND_DATA, 0, MSG_DATA_AMF0, self.stream_id, &payload)
    }

    /// Sends an AVC sequence header (AVCDecoderConfigurationRecord) prior to
    /// video NAL packets.
    pub fn send_video_sequence_header(&mut self, avc_config: &[u8]) -> MediaResult<()> {
        self.ensure_connected()?;
        let mut payload = Vec::with_capacity(5 + avc_config.len());
        // Keyframe (1 << 4) | AVC (7) = 0x17; AVCPacketType = 0 (seq header); CTS = 0.
        payload.extend_from_slice(&[0x17, 0x00, 0x00, 0x00, 0x00]);
        payload.extend_from_slice(avc_config);
        self.send_message(CSID_VIDEO, 0, MSG_VIDEO, self.stream_id, &payload)
    }

    /// Sends an AAC sequence header (AudioSpecificConfig) prior to audio frames.
    pub fn send_audio_sequence_header(&mut self, aac_config: &[u8]) -> MediaResult<()> {
        self.ensure_connected()?;
        let mut payload = Vec::with_capacity(2 + aac_config.len());
        // AAC (10 << 4) | 44kHz (3 << 2) | 16-bit (1 << 1) | stereo (1) = 0xAF; AACPacketType = 0.
        payload.extend_from_slice(&[0xAF, 0x00]);
        payload.extend_from_slice(aac_config);
        self.send_message(CSID_AUDIO_AND_DATA, 0, MSG_AUDIO, self.stream_id, &payload)
    }

    /// Encodes and transmits an encoded video packet as an RTMP video message.
    pub fn send_video_packet(&mut self, pkt: &EncoderPacket) -> MediaResult<()> {
        self.ensure_connected()?;
        let ts = self.relative_timestamp_ms(packet_dts_ms(pkt));
        let payload = encode_video_tag_payload(pkt, VideoCodec::H264, false);
        self.send_message(CSID_VIDEO, ts, MSG_VIDEO, self.stream_id, &payload)?;
        self.video_packets_sent += 1;
        Ok(())
    }

    /// Encodes and transmits an encoded audio packet as an RTMP audio message.
    pub fn send_audio_packet(&mut self, pkt: &EncoderPacket) -> MediaResult<()> {
        self.ensure_connected()?;
        let ts = self.relative_timestamp_ms(packet_dts_ms(pkt));
        let payload = encode_audio_tag_payload(pkt, AudioCodec::Aac, false);
        self.send_message(CSID_AUDIO_AND_DATA, ts, MSG_AUDIO, self.stream_id, &payload)?;
        self.audio_packets_sent += 1;
        Ok(())
    }

    /// Returns a snapshot of current RTMP transport and congestion statistics.
    pub fn stats(&self) -> RtmpStats {
        let current_bitrate_kbps = self
            .dbr
            .as_ref()
            .map(DynamicBitrateController::current_bitrate_kbps)
            .unwrap_or(self.config.initial_bitrate_kbps);
        RtmpStats {
            connected: self.connected,
            total_bytes_sent: self.total_bytes_sent,
            video_packets_sent: self.video_packets_sent,
            audio_packets_sent: self.audio_packets_sent,
            dropped_frames: self.frame_dropper.dropped_frames(),
            current_bitrate_kbps,
            congestion: self.frame_dropper.congestion(),
            chunk_size_out: self.chunk_size_out,
            chunk_size_in: self.chunk_size_in,
            stream_id: self.stream_id,
        }
    }

    /// Shared access to the internal [`FrameDropController`].
    pub fn frame_dropper(&self) -> &FrameDropController {
        &self.frame_dropper
    }

    /// Mutable access to the internal [`FrameDropController`].
    pub fn frame_dropper_mut(&mut self) -> &mut FrameDropController {
        &mut self.frame_dropper
    }

    /// Shared access to the optional [`DynamicBitrateController`].
    pub fn dynamic_bitrate(&self) -> Option<&DynamicBitrateController> {
        self.dbr.as_ref()
    }

    /// Mutable access to the optional [`DynamicBitrateController`].
    pub fn dynamic_bitrate_mut(&mut self) -> Option<&mut DynamicBitrateController> {
        self.dbr.as_mut()
    }

    /// Gracefully unpublishes the stream, deletes the server stream ID, and
    /// shuts down the TCP socket.
    pub fn close(&mut self) -> MediaResult<()> {
        if !self.connected {
            return Ok(());
        }
        self.connected = false;

        let _ = self.send_amf0_command(
            CSID_COMMAND,
            0,
            &[
                Amf0Value::String("FCUnpublish".to_owned()),
                Amf0Value::Number(6.0),
                Amf0Value::Null,
                Amf0Value::String(self.config.stream_key.clone()),
            ],
        );
        let _ = self.send_amf0_command(
            CSID_COMMAND,
            0,
            &[
                Amf0Value::String("deleteStream".to_owned()),
                Amf0Value::Number(7.0),
                Amf0Value::Null,
                Amf0Value::Number(f64::from(self.stream_id)),
            ],
        );
        let _ = self.stream.flush();
        let _ = self.stream.shutdown(Shutdown::Both);
        Ok(())
    }

    fn ensure_connected(&self) -> MediaResult<()> {
        if !self.connected {
            return Err(MediaError::Disconnected(
                "RTMP client is not connected".to_owned(),
            ));
        }
        Ok(())
    }

    fn relative_timestamp_ms(&mut self, dts_ms: i64) -> u32 {
        let base = *self.base_dts_ms.get_or_insert(dts_ms);
        (dts_ms - base).max(0) as u32
    }

    fn perform_handshake(&mut self) -> MediaResult<()> {
        // Build C0 (1 byte) + C1 (1536 bytes).
        let mut c0c1 = vec![0u8; 1 + HANDSHAKE_SIZE];
        c0c1[0] = RTMP_VERSION;
        // Bytes 1..5: client epoch timestamp (0), bytes 5..9: zero.
        // Fill remaining 1528 bytes with deterministic LCG pseudo-random data.
        let mut seed: u32 = 0x524F_4253; // "ROBS"
        for byte in &mut c0c1[9..] {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *byte = (seed >> 24) as u8;
        }

        self.write_all_tracked(&c0c1)?;

        // Read S0 (1 byte) + S1 (1536 bytes) + S2 (1536 bytes).
        let mut s0 = [0u8; 1];
        self.stream.read_exact(&mut s0)?;
        if s0[0] != RTMP_VERSION {
            return Err(rtmp_invalid_data(format!(
                "unsupported RTMP server version 0x{:02X} (expected 0x03)",
                s0[0]
            )));
        }

        let mut s1 = vec![0u8; HANDSHAKE_SIZE];
        let mut s2 = vec![0u8; HANDSHAKE_SIZE];
        self.stream.read_exact(&mut s1)?;
        self.stream.read_exact(&mut s2)?;

        // Send C2 echoing S1 back to the server.
        let mut c2 = s1;
        c2[4..8].copy_from_slice(&0u32.to_be_bytes());
        self.write_all_tracked(&c2)?;
        self.stream.flush()?;
        Ok(())
    }

    fn send_set_chunk_size(&mut self, chunk_size: u32) -> MediaResult<()> {
        let clamped = chunk_size.clamp(1, 0x7FFF_FFFF);
        self.send_message(
            CSID_PROTOCOL_CONTROL,
            0,
            MSG_SET_CHUNK_SIZE,
            0,
            &clamped.to_be_bytes(),
        )
    }

    fn send_window_ack_size(&mut self, size: u32) -> MediaResult<()> {
        self.send_message(
            CSID_PROTOCOL_CONTROL,
            0,
            MSG_WINDOW_ACK_SIZE,
            0,
            &size.to_be_bytes(),
        )
    }

    fn send_ping_response(&mut self, timestamp: u32) -> MediaResult<()> {
        let mut payload = [0u8; 6];
        payload[0..2].copy_from_slice(&USER_CTRL_PING_RESPONSE.to_be_bytes());
        payload[2..6].copy_from_slice(&timestamp.to_be_bytes());
        self.send_message(CSID_PROTOCOL_CONTROL, 0, MSG_USER_CONTROL, 0, &payload)
    }

    fn send_amf0_command(
        &mut self,
        csid: u32,
        stream_id: u32,
        values: &[Amf0Value],
    ) -> MediaResult<()> {
        let payload = amf0::encode_values(values);
        self.send_message(csid, 0, MSG_COMMAND_AMF0, stream_id, &payload)
    }

    fn send_message(
        &mut self,
        csid: u32,
        timestamp: u32,
        msg_type: u8,
        stream_id: u32,
        payload: &[u8],
    ) -> MediaResult<()> {
        let msg_len = payload.len();
        let has_ext_ts = timestamp >= 0x00FF_FFFF;
        let header_ts = if has_ext_ts { 0x00FF_FFFF } else { timestamp };

        let mut wire = Vec::with_capacity(msg_len + 32);
        let chunk_size = self.chunk_size_out.max(1);
        let mut offset = 0usize;
        let mut first = true;

        loop {
            let fmt = if first { 0u8 } else { 3u8 };
            write_basic_header(&mut wire, fmt, csid);

            if first {
                // Type 0 header: 3-byte timestamp, 3-byte length, 1-byte type, 4-byte LE stream ID.
                wire.push(((header_ts >> 16) & 0xFF) as u8);
                wire.push(((header_ts >> 8) & 0xFF) as u8);
                wire.push((header_ts & 0xFF) as u8);

                wire.push(((msg_len >> 16) & 0xFF) as u8);
                wire.push(((msg_len >> 8) & 0xFF) as u8);
                wire.push((msg_len & 0xFF) as u8);

                wire.push(msg_type);
                wire.extend_from_slice(&stream_id.to_le_bytes());
                first = false;
            }

            if has_ext_ts {
                wire.extend_from_slice(&timestamp.to_be_bytes());
            }

            let take = (msg_len - offset).min(chunk_size);
            wire.extend_from_slice(&payload[offset..offset + take]);
            offset += take;

            if offset >= msg_len {
                break;
            }
        }

        self.write_all_tracked(&wire)?;
        Ok(())
    }

    fn write_all_tracked(&mut self, bytes: &[u8]) -> MediaResult<()> {
        let start = Instant::now();
        self.stream.write_all(bytes)?;
        let elapsed = start.elapsed();
        self.total_bytes_sent += bytes.len() as u64;

        if let Some(dbr) = &mut self.dbr {
            dbr.record_send(bytes.len(), elapsed, Instant::now());
        }
        Ok(())
    }

    fn wait_for_tx_result(&mut self, expected_tx: f64) -> MediaResult<Vec<Amf0Value>> {
        for _ in 0..64 {
            let msg = self.read_next_message()?;
            if msg.message_type_id != MSG_COMMAND_AMF0 {
                continue;
            }
            let vals = amf0::decode_all(&msg.payload)?;
            let cmd = vals.first().and_then(Amf0Value::as_str).unwrap_or("");
            let tx = vals.get(1).and_then(Amf0Value::as_number).unwrap_or(-1.0);
            if (tx - expected_tx).abs() < 0.001 {
                if cmd == "_result" {
                    return Ok(vals);
                }
                if cmd == "_error" {
                    return Err(rtmp_invalid_data(format!(
                        "RTMP server rejected transaction {expected_tx}: {vals:?}"
                    )));
                }
            }
        }
        Err(rtmp_invalid_data(format!(
            "timed out waiting for RTMP _result for transaction {expected_tx}"
        )))
    }

    fn wait_for_publish_start(&mut self) -> MediaResult<()> {
        for _ in 0..64 {
            let msg = self.read_next_message()?;
            if msg.message_type_id != MSG_COMMAND_AMF0 {
                continue;
            }
            let vals = amf0::decode_all(&msg.payload)?;
            let cmd = vals.first().and_then(Amf0Value::as_str).unwrap_or("");
            if cmd == "_error" {
                return Err(rtmp_invalid_data(format!(
                    "RTMP publish failed with _error: {vals:?}"
                )));
            }
            if cmd == "onStatus" {
                let info = vals.get(3);
                let level = info
                    .and_then(|v| v.get("level"))
                    .and_then(Amf0Value::as_str)
                    .unwrap_or("");
                let code = info
                    .and_then(|v| v.get("code"))
                    .and_then(Amf0Value::as_str)
                    .unwrap_or("");
                if level == "error" {
                    return Err(rtmp_invalid_data(format!(
                        "RTMP publish rejected by server: {code}"
                    )));
                }
                if code == "NetStream.Publish.Start" {
                    return Ok(());
                }
            }
        }
        Err(rtmp_invalid_data(
            "did not receive NetStream.Publish.Start from RTMP server",
        ))
    }

    fn read_next_message(&mut self) -> MediaResult<RtmpMessage> {
        loop {
            let (fmt, csid) = read_basic_header(&mut self.stream)?;
            let state = self.read_states.entry(csid).or_default();

            let mut raw_ts: u32 = match fmt {
                0 => {
                    let mut hdr = [0u8; 11];
                    self.stream.read_exact(&mut hdr)?;
                    let ts = u32::from_be_bytes([0, hdr[0], hdr[1], hdr[2]]);
                    state.message_length =
                        u32::from_be_bytes([0, hdr[3], hdr[4], hdr[5]]) as usize;
                    state.message_type_id = hdr[6];
                    let _message_stream_id = u32::from_le_bytes([hdr[7], hdr[8], hdr[9], hdr[10]]);
                    state.timestamp_delta = 0;
                    state.payload.clear();
                    ts
                }
                1 => {
                    let mut hdr = [0u8; 7];
                    self.stream.read_exact(&mut hdr)?;
                    let delta = u32::from_be_bytes([0, hdr[0], hdr[1], hdr[2]]);
                    state.message_length =
                        u32::from_be_bytes([0, hdr[3], hdr[4], hdr[5]]) as usize;
                    state.message_type_id = hdr[6];
                    state.timestamp_delta = delta;
                    state.payload.clear();
                    delta
                }
                2 => {
                    let mut hdr = [0u8; 3];
                    self.stream.read_exact(&mut hdr)?;
                    let delta = u32::from_be_bytes([0, hdr[0], hdr[1], hdr[2]]);
                    state.timestamp_delta = delta;
                    delta
                }
                3 => state.timestamp_delta,
                _ => {
                    return Err(rtmp_invalid_data(format!("invalid RTMP chunk fmt {fmt}")));
                }
            };

            if raw_ts == 0x00FF_FFFF {
                let mut ext = [0u8; 4];
                self.stream.read_exact(&mut ext)?;
                raw_ts = u32::from_be_bytes(ext);
            }

            if fmt == 0 {
                state.timestamp = raw_ts;
            } else if fmt == 1 || fmt == 2 {
                state.timestamp = state.timestamp.wrapping_add(raw_ts);
            }

            let remaining = state.message_length.saturating_sub(state.payload.len());
            let to_read = remaining.min(self.chunk_size_in.max(1));
            let old_len = state.payload.len();
            state.payload.resize(old_len + to_read, 0);
            if to_read > 0 {
                self.stream.read_exact(&mut state.payload[old_len..])?;
            }

            if state.payload.len() >= state.message_length {
                let msg = RtmpMessage {
                    message_type_id: state.message_type_id,
                    payload: std::mem::take(&mut state.payload),
                };

                if self.handle_control_message(&msg)? {
                    continue;
                }
                return Ok(msg);
            }
        }
    }

    /// Handles RTMP protocol control messages internally. Returns `true` if the
    /// message was consumed and the caller should read the next message.
    fn handle_control_message(&mut self, msg: &RtmpMessage) -> MediaResult<bool> {
        match msg.message_type_id {
            MSG_SET_CHUNK_SIZE if msg.payload.len() >= 4 => {
                let sz = u32::from_be_bytes([
                    msg.payload[0],
                    msg.payload[1],
                    msg.payload[2],
                    msg.payload[3],
                ]) & 0x7FFF_FFFF;
                if sz > 0 {
                    self.chunk_size_in = sz as usize;
                }
                Ok(true)
            }
            MSG_ABORT if msg.payload.len() >= 4 => {
                let csid = u32::from_be_bytes([
                    msg.payload[0],
                    msg.payload[1],
                    msg.payload[2],
                    msg.payload[3],
                ]);
                if let Some(st) = self.read_states.get_mut(&csid) {
                    st.payload.clear();
                }
                Ok(true)
            }
            MSG_ACK => Ok(true),
            MSG_WINDOW_ACK_SIZE if msg.payload.len() >= 4 => {
                let size = u32::from_be_bytes([
                    msg.payload[0],
                    msg.payload[1],
                    msg.payload[2],
                    msg.payload[3],
                ]);
                self.peer_window_ack_size = size;
                self.send_window_ack_size(size)?;
                Ok(true)
            }
            MSG_SET_PEER_BANDWIDTH if msg.payload.len() >= 5 => {
                let size = u32::from_be_bytes([
                    msg.payload[0],
                    msg.payload[1],
                    msg.payload[2],
                    msg.payload[3],
                ]);
                if size != self.peer_window_ack_size {
                    self.peer_window_ack_size = size;
                    self.send_window_ack_size(size)?;
                }
                Ok(true)
            }
            MSG_USER_CONTROL if msg.payload.len() >= 6 => {
                let event_type = u16::from_be_bytes([msg.payload[0], msg.payload[1]]);
                if event_type == USER_CTRL_PING_REQUEST {
                    let ts = u32::from_be_bytes([
                        msg.payload[2],
                        msg.payload[3],
                        msg.payload[4],
                        msg.payload[5],
                    ]);
                    self.send_ping_response(ts)?;
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

impl Drop for RtmpClient {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn write_basic_header(out: &mut Vec<u8>, fmt: u8, csid: u32) {
    let fmt_bits = (fmt & 0x03) << 6;
    if csid < 64 {
        out.push(fmt_bits | (csid as u8));
    } else if csid < 320 {
        out.push(fmt_bits);
        out.push((csid - 64) as u8);
    } else {
        out.push(fmt_bits | 1);
        let adj = (csid - 64) as u16;
        out.push((adj & 0xFF) as u8);
        out.push(((adj >> 8) & 0xFF) as u8);
    }
}

fn read_basic_header(reader: &mut impl Read) -> MediaResult<(u8, u32)> {
    let mut b0 = [0u8; 1];
    reader.read_exact(&mut b0)?;
    let fmt = (b0[0] >> 6) & 0x03;
    let low = b0[0] & 0x3F;
    let csid = match low {
        0 => {
            let mut b1 = [0u8; 1];
            reader.read_exact(&mut b1)?;
            64 + u32::from(b1[0])
        }
        1 => {
            let mut b = [0u8; 2];
            reader.read_exact(&mut b)?;
            64 + u32::from(b[0]) + u32::from(b[1]) * 256
        }
        n => u32::from(n),
    };
    Ok((fmt, csid))
}

/// Extracts the decoding timestamp in milliseconds from an [`EncoderPacket`].
fn packet_dts_ms(pkt: &EncoderPacket) -> i64 {
    pkt.dts_usec / 1_000
}

fn rtmp_invalid_input(msg: impl Into<String>) -> MediaError {
    MediaError::InvalidConfig(msg.into())
}

fn rtmp_invalid_data(msg: impl Into<String>) -> MediaError {
    MediaError::Protocol(msg.into())
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::thread;

    use super::*;

    fn make_video_pkt(dts_ms: i64, keyframe: bool, priority: NalPriority) -> EncoderPacket {
        EncoderPacket {
            kind: PacketKind::Video,
            data: Arc::from([0x00, 0x00, 0x00, 0x02, 0x65, 0x88]),
            pts: dts_ms * 1000,
            dts: dts_ms * 1000,
            timebase_num: 1,
            timebase_den: 1_000_000,
            dts_usec: dts_ms * 1000,
            sys_dts_usec: dts_ms * 1000,
            keyframe,
            priority,
            drop_priority: priority,
            track_idx: 0,
        }
    }

    fn make_audio_pkt(dts_ms: i64) -> EncoderPacket {
        EncoderPacket {
            kind: PacketKind::Audio,
            data: Arc::from([0xDE, 0x04, 0x00, 0x26]),
            pts: dts_ms * 1000,
            dts: dts_ms * 1000,
            timebase_num: 1,
            timebase_den: 1_000_000,
            dts_usec: dts_ms * 1000,
            sys_dts_usec: dts_ms * 1000,
            keyframe: true,
            priority: NalPriority::Highest,
            drop_priority: NalPriority::Highest,
            track_idx: 0,
        }
    }

    #[test]
    fn parse_rtmp_urls_valid_and_invalid() {
        assert_eq!(
            parse_rtmp_url("rtmp://live.twitch.tv/app").unwrap(),
            ("live.twitch.tv".to_owned(), 1935, "app".to_owned())
        );
        assert_eq!(
            parse_rtmp_url("rtmp://127.0.0.1:19350/live/instance/").unwrap(),
            ("127.0.0.1".to_owned(), 19350, "live/instance".to_owned())
        );
        assert_eq!(
            parse_rtmp_url("rtmps://a.rtmps.youtube.com/live2").unwrap(),
            ("a.rtmps.youtube.com".to_owned(), 443, "live2".to_owned())
        );
        assert_eq!(
            parse_rtmp_url("rtmp://[::1]:1936/live").unwrap(),
            ("::1".to_owned(), 1936, "live".to_owned())
        );

        assert!(parse_rtmp_url("http://example.com/app").is_err());
        assert!(parse_rtmp_url("rtmp://example.com").is_err());
        assert!(parse_rtmp_url("rtmp://example.com/").is_err());
        assert!(parse_rtmp_url("rtmp://example.com:0/app").is_err());
        assert!(parse_rtmp_url("rtmp://:1935/app").is_err());
    }

    #[test]
    fn frame_drop_controller_thresholds_and_recovery() {
        let mut ctrl = FrameDropController::new(700, 900);
        let mut queue = VecDeque::new();

        // Fill queue with keyframe, B-frame (Disposable), P-frame (High), and audio.
        queue.push_back(make_video_pkt(0, true, NalPriority::Highest));
        queue.push_back(make_video_pkt(33, false, NalPriority::Disposable));
        queue.push_back(make_video_pkt(66, false, NalPriority::High));
        queue.push_back(make_audio_pkt(80));

        // 1. Incoming B-frame at 750ms -> buffer_duration = 750 - 33 = 717ms > 700ms.
        //    Queued < High (33ms B-frame) is dropped, min_priority -> High, incoming B-frame dropped.
        let b_750 = make_video_pkt(750, false, NalPriority::Disposable);
        assert!(!ctrl.evaluate(&mut queue, &b_750));
        assert_eq!(ctrl.min_priority(), NalPriority::High);
        assert_eq!(ctrl.dropped_frames(), 2); // 1 queued + 1 incoming
        // Audio and keyframe and High P-frame remain intact.
        assert_eq!(queue.len(), 3);

        // 2. Audio is never dropped even while min_priority is High.
        let a_760 = make_audio_pkt(760);
        assert!(ctrl.evaluate(&mut queue, &a_760));

        // 3. Incoming P-frame (High) at 780ms meets min_priority -> accepted & resets to Disposable.
        let p_780 = make_video_pkt(780, false, NalPriority::High);
        assert!(ctrl.evaluate(&mut queue, &p_780));
        assert_eq!(ctrl.min_priority(), NalPriority::Disposable);
        queue.push_back(p_780);

        // 4. Push latency past 900ms (first non-kf is 66ms; incoming at 1000ms => 934ms > 900ms).
        //    Drops queued < Highest (both High P-frames) and sets min_priority = Highest.
        let p_1000 = make_video_pkt(1000, false, NalPriority::High);
        assert!(!ctrl.evaluate(&mut queue, &p_1000));
        assert_eq!(ctrl.min_priority(), NalPriority::Highest);
        // Only keyframe (0ms) and audio (80ms) remain in queue!
        assert_eq!(queue.len(), 2);
        assert!(queue[0].keyframe);
        assert_eq!(queue[1].kind, PacketKind::Audio);

        // 5. Keyframe is never dropped and resets min_priority back to Disposable.
        let kf_1033 = make_video_pkt(1033, true, NalPriority::Highest);
        assert!(ctrl.evaluate(&mut queue, &kf_1033));
        assert_eq!(ctrl.min_priority(), NalPriority::Disposable);
    }

    #[test]
    fn dynamic_bitrate_step_down_and_four_second_recovery() {
        let mut dbr = DynamicBitrateController::new(6000, 300, 6000, 160);
        let t0 = Instant::now();

        // Feed 1.2s of samples totaling ~250 KB (~1667 kbps total -> ~1507 kbps video).
        dbr.record_send(125_000, Duration::from_millis(600), t0);
        dbr.record_send(
            125_000,
            Duration::from_millis(600),
            t0 + Duration::from_millis(1200),
        );
        let est = dbr.est_bitrate_kbps().expect("throughput estimate available");
        assert!(est > 1000 && est < 2000, "unexpected est: {est}");

        // Under congestion (>= 200 ms), bitrate lowers in 100 kbps steps.
        let t1 = t0 + Duration::from_millis(1300);
        let b1 = dbr.update(250, t1).expect("should step down");
        assert_eq!(b1, 5900);
        let b2 = dbr.update(300, t1 + Duration::from_millis(100)).expect("step 2");
        assert_eq!(b2, 5800);

        // Uncongested before 4 seconds have elapsed: must NOT recover yet.
        let t_uncong = t1 + Duration::from_millis(200);
        assert_eq!(dbr.update(50, t_uncong), None);
        assert_eq!(dbr.update(50, t_uncong + Duration::from_secs(3)), None);

        // After >= 4 seconds uncongested: steps up by original / 10 (600 kbps), clamped to 6000.
        let recovered = dbr
            .update(50, t_uncong + Duration::from_secs(4))
            .expect("should step up after 4s");
        assert_eq!(recovered, 6000);
    }

    #[test]
    fn reconnect_backoff_exponential_and_cap() {
        let mut backoff = ReconnectBackoff::new(2000, 20);
        assert_eq!(backoff.next_delay(), Some(Duration::from_millis(2000)));
        assert_eq!(backoff.next_delay(), Some(Duration::from_millis(3000)));
        assert_eq!(backoff.next_delay(), Some(Duration::from_millis(4500)));

        let mut last = Duration::ZERO;
        while let Some(d) = backoff.next_delay() {
            assert!(d <= Duration::from_millis(MAX_RECONNECT_DELAY_MS));
            last = d;
        }
        assert_eq!(backoff.attempts(), 20);
        assert!(!backoff.can_retry());
        assert_eq!(backoff.next_delay(), None);
        assert_eq!(last, Duration::from_millis(MAX_RECONNECT_DELAY_MS));

        backoff.reset();
        assert_eq!(backoff.attempts(), 0);
        assert_eq!(backoff.next_delay(), Some(Duration::from_millis(2000)));
    }

    /// Helper used by the mock RTMP server in tests to send a Type-0 RTMP chunk.
    fn server_write_message(
        stream: &mut TcpStream,
        csid: u32,
        msg_type: u8,
        stream_id: u32,
        payload: &[u8],
    ) {
        let mut out = Vec::with_capacity(12 + payload.len());
        write_basic_header(&mut out, 0, csid);
        // timestamp = 0
        out.extend_from_slice(&[0, 0, 0]);
        let len = payload.len();
        out.push(((len >> 16) & 0xFF) as u8);
        out.push(((len >> 8) & 0xFF) as u8);
        out.push((len & 0xFF) as u8);
        out.push(msg_type);
        out.extend_from_slice(&stream_id.to_le_bytes());
        out.extend_from_slice(payload);
        stream.write_all(&out).unwrap();
    }

    /// Helper used by the mock RTMP server to read a single complete message.
    fn server_read_message(
        stream: &mut TcpStream,
        chunk_size: &mut usize,
    ) -> io::Result<(u8, u32, Vec<u8>)> {
        let mut states: HashMap<u32, (usize, u8, u32, Vec<u8>)> = HashMap::new();
        loop {
            let (fmt, csid) = read_basic_header(stream)
                .map_err(|e| io::Error::new(io::ErrorKind::UnexpectedEof, e.to_string()))?;
            let entry = states.entry(csid).or_insert((0, 0, 0, Vec::new()));
            match fmt {
                0 => {
                    let mut hdr = [0u8; 11];
                    stream.read_exact(&mut hdr)?;
                    let ts = u32::from_be_bytes([0, hdr[0], hdr[1], hdr[2]]);
                    if ts == 0x00FF_FFFF {
                        let mut ext = [0u8; 4];
                        stream.read_exact(&mut ext)?;
                    }
                    entry.0 = u32::from_be_bytes([0, hdr[3], hdr[4], hdr[5]]) as usize;
                    entry.1 = hdr[6];
                    entry.2 = u32::from_le_bytes([hdr[7], hdr[8], hdr[9], hdr[10]]);
                    entry.3.clear();
                }
                3 => {}
                _ => unreachable!("client only sends fmt 0 and fmt 3"),
            }
            let rem = entry.0.saturating_sub(entry.3.len());
            let take = rem.min(*chunk_size);
            let old = entry.3.len();
            entry.3.resize(old + take, 0);
            if take > 0 {
                stream.read_exact(&mut entry.3[old..])?;
            }
            if entry.3.len() >= entry.0 {
                let (_, mtype, sid, payload) = states.remove(&csid).unwrap();
                if mtype == MSG_SET_CHUNK_SIZE && payload.len() >= 4 {
                    *chunk_size = u32::from_be_bytes([
                        payload[0], payload[1], payload[2], payload[3],
                    ]) as usize;
                }
                return Ok((mtype, sid, payload));
            }
        }
    }

    #[test]
    fn mock_tcp_rtmp_handshake_publish_and_media_transfer() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();

        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("accept client");
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();

            // 1. Handshake: read C0 + C1, send S0 + S1 + S2, read C2.
            let mut c0c1 = vec![0u8; 1 + HANDSHAKE_SIZE];
            sock.read_exact(&mut c0c1).unwrap();
            assert_eq!(c0c1[0], RTMP_VERSION);

            let mut s0s1s2 = vec![0u8; 1 + HANDSHAKE_SIZE * 2];
            s0s1s2[0] = RTMP_VERSION;
            s0s1s2[1..1 + HANDSHAKE_SIZE].fill(0x5A);
            s0s1s2[1 + HANDSHAKE_SIZE..].copy_from_slice(&c0c1[1..]);
            sock.write_all(&s0s1s2).unwrap();

            let mut c2 = vec![0u8; HANDSHAKE_SIZE];
            sock.read_exact(&mut c2).unwrap();
            assert_eq!(&c2[8..], &s0s1s2[9..1 + HANDSHAKE_SIZE]);

            // 2. Process RTMP commands and media messages.
            let mut chunk_size = INITIAL_CHUNK_SIZE;
            let mut saw_set_chunk = false;
            let mut saw_connect = false;
            let mut saw_create_stream = false;
            let mut saw_publish = false;
            let mut saw_metadata = false;
            let mut saw_video = false;
            let mut saw_audio = false;

            while let Ok((mtype, sid, payload)) = server_read_message(&mut sock, &mut chunk_size) {
                match mtype {
                    MSG_SET_CHUNK_SIZE => {
                        saw_set_chunk = true;
                        assert_eq!(chunk_size, 4096);
                    }
                    MSG_COMMAND_AMF0 => {
                        let vals = amf0::decode_all(&payload).unwrap();
                        let cmd = vals[0].as_str().unwrap();
                        match cmd {
                            "connect" => {
                                saw_connect = true;
                                assert_eq!(
                                    vals[2].get("app").and_then(Amf0Value::as_str),
                                    Some("live")
                                );
                                // Send WindowAckSize + _result(1.0)
                                server_write_message(
                                    &mut sock,
                                    CSID_PROTOCOL_CONTROL,
                                    MSG_WINDOW_ACK_SIZE,
                                    0,
                                    &2_500_000u32.to_be_bytes(),
                                );
                                let res = amf0::encode_values(&[
                                    Amf0Value::String("_result".to_owned()),
                                    Amf0Value::Number(1.0),
                                    Amf0Value::Null,
                                    Amf0Value::Object(vec![(
                                        "code".to_owned(),
                                        Amf0Value::String(
                                            "NetConnection.Connect.Success".to_owned(),
                                        ),
                                    )]),
                                ]);
                                server_write_message(&mut sock, CSID_COMMAND, MSG_COMMAND_AMF0, 0, &res);
                            }
                            "createStream" => {
                                saw_create_stream = true;
                                let res = amf0::encode_values(&[
                                    Amf0Value::String("_result".to_owned()),
                                    Amf0Value::Number(4.0),
                                    Amf0Value::Null,
                                    Amf0Value::Number(7.0), // custom stream ID
                                ]);
                                server_write_message(&mut sock, CSID_COMMAND, MSG_COMMAND_AMF0, 0, &res);
                            }
                            "publish" => {
                                saw_publish = true;
                                assert_eq!(sid, 7);
                                assert_eq!(vals[3].as_str(), Some("secret_key"));
                                assert_eq!(vals[4].as_str(), Some("live"));
                                let status = amf0::encode_values(&[
                                    Amf0Value::String("onStatus".to_owned()),
                                    Amf0Value::Number(0.0),
                                    Amf0Value::Null,
                                    Amf0Value::Object(vec![
                                        ("level".to_owned(), Amf0Value::String("status".to_owned())),
                                        (
                                            "code".to_owned(),
                                            Amf0Value::String("NetStream.Publish.Start".to_owned()),
                                        ),
                                    ]),
                                ]);
                                server_write_message(
                                    &mut sock,
                                    CSID_STREAM_COMMAND,
                                    MSG_COMMAND_AMF0,
                                    7,
                                    &status,
                                );
                            }
                            "deleteStream" => break,
                            _ => {}
                        }
                    }
                    MSG_DATA_AMF0 => {
                        let vals = amf0::decode_all(&payload).unwrap();
                        assert_eq!(vals[0].as_str(), Some("@setDataFrame"));
                        assert_eq!(vals[1].as_str(), Some("onMetaData"));
                        saw_metadata = true;
                    }
                    MSG_VIDEO => {
                        assert_eq!(sid, 7);
                        assert!(!payload.is_empty());
                        saw_video = true;
                    }
                    MSG_AUDIO => {
                        assert_eq!(sid, 7);
                        assert!(!payload.is_empty());
                        saw_audio = true;
                    }
                    _ => {}
                }
            }

            (
                saw_set_chunk,
                saw_connect,
                saw_create_stream,
                saw_publish,
                saw_metadata,
                saw_video,
                saw_audio,
            )
        });

        let cfg = RtmpConfig {
            url: format!("rtmp://127.0.0.1:{port}/live"),
            stream_key: "secret_key".to_owned(),
            ..RtmpConfig::default()
        };

        let mut client = RtmpClient::connect(&cfg).expect("RTMP connect must succeed");
        assert_eq!(client.stats().stream_id, 7);
        assert_eq!(client.stats().chunk_size_out, 4096);

        client
            .send_metadata(1920, 1080, 60.0, 6000, 160, 48_000, true)
            .expect("send_metadata");
        client
            .send_video_packet(&make_video_pkt(0, true, NalPriority::Highest))
            .expect("send_video_packet");
        client
            .send_audio_packet(&make_audio_pkt(20))
            .expect("send_audio_packet");

        let stats = client.stats();
        assert!(stats.connected);
        assert_eq!(stats.video_packets_sent, 1);
        assert_eq!(stats.audio_packets_sent, 1);
        assert!(stats.total_bytes_sent > 1536);

        client.close().expect("close");
        assert!(!client.stats().connected);

        let flags = server.join().expect("server thread must not panic");
        assert_eq!(flags, (true, true, true, true, true, true, true));
    }
}
