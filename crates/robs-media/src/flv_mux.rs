//! Clean-room FLV container muxer and RTMP/Enhanced-FLV tag payload encoder.
//!
//! Implements the Adobe Flash Video (FLV v1) container specification alongside Enhanced RTMP/FLV
//! (`IsExHeader`) framing for HEVC (`hvc1`), AV1 (`av01`), and Opus (`Opus`):
//! - 9-byte FLV header (`FLV\x01`, audio/video flags, offset `9`) + `PreviousTagSize0 = 0`.
//! - AMF0 `@setDataFrame` / `onMetaData` script data tag encoding with exact byte-offset tracking
//!   for in-place patching of `duration` and `fileSize` on [`FlvMuxer::finalize`].
//! - Standalone [`encode_video_tag_payload`], [`encode_audio_tag_payload`], and [`FlvTagEncoder`]
//!   reusable directly by the pure-Rust RTMP streamer.

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;

use crate::error::{MediaError, MediaResult};
use crate::packet::{AudioCodec, EncoderPacket, NalPriority, PacketKind, VideoCodec};

/// FLV tag type identifier for audio tags.
pub const FLV_TAG_AUDIO: u8 = 8;

/// FLV tag type identifier for video tags.
pub const FLV_TAG_VIDEO: u8 = 9;

/// FLV tag type identifier for AMF0 script data (`onMetaData`) tags.
pub const FLV_TAG_SCRIPT: u8 = 18;

/// FLV tag header size in bytes.
const FLV_TAG_HEADER_SIZE: u32 = 11;

/// Configuration for [`FlvMuxer`] and [`FlvTagEncoder`] metadata generation.
#[derive(Clone, Debug)]
pub struct FlvMuxerConfig {
    /// Whether the FLV stream includes a video track.
    pub has_video: bool,
    /// Whether the FLV stream includes an audio track.
    pub has_audio: bool,
    /// Video codec (required when `has_video` is `true`).
    pub video_codec: Option<VideoCodec>,
    /// Audio codec (required when `has_audio` is `true`).
    pub audio_codec: Option<AudioCodec>,
    /// Video width in pixels.
    pub width: u32,
    /// Video height in pixels.
    pub height: u32,
    /// Video frame rate in frames per second.
    pub framerate: f64,
    /// Target video bitrate in kbps (`videodatarate`).
    pub video_bitrate_kbps: f64,
    /// Target audio bitrate in kbps (`audiodatarate`).
    pub audio_bitrate_kbps: f64,
    /// Audio sample rate in Hz.
    pub audio_sample_rate: u32,
    /// Number of audio channels.
    pub audio_channels: u16,
    /// Optional codec-specific video sequence header bytes (`avcC`, `hvcC`, `av1C`).
    pub video_extra_data: Vec<u8>,
    /// Optional codec-specific audio sequence header bytes (AAC `AudioSpecificConfig`, Opus header).
    pub audio_extra_data: Vec<u8>,
}

impl Default for FlvMuxerConfig {
    fn default() -> Self {
        Self {
            has_video: true,
            has_audio: true,
            video_codec: Some(VideoCodec::H264),
            audio_codec: Some(AudioCodec::Aac),
            width: 1920,
            height: 1080,
            framerate: 60.0,
            video_bitrate_kbps: 6000.0,
            audio_bitrate_kbps: 160.0,
            audio_sample_rate: 48_000,
            audio_channels: 2,
            video_extra_data: Vec::new(),
            audio_extra_data: Vec::new(),
        }
    }
}

/// Summary statistics returned by [`FlvMuxer::finalize`].
#[derive(Clone, Debug, PartialEq)]
pub struct FlvFinalStats {
    /// Total bytes written to the FLV container.
    pub bytes_written: u64,
    /// Total FLV tags written (including metadata and sequence headers).
    pub tags_written: u64,
    /// Total muxed stream duration in seconds (patched into `onMetaData.duration`).
    pub duration_secs: f64,
}

/// Encoded FLV metadata payload together with byte offsets for patching `duration` and `fileSize`.
#[derive(Clone, Debug)]
pub struct EncodedFlvMetadata {
    /// Serialized AMF0 script tag payload.
    pub payload: Vec<u8>,
    /// Byte offset inside `payload` of the 8-byte big-endian IEEE-754 `duration` value.
    pub duration_offset: usize,
    /// Byte offset inside `payload` of the 8-byte big-endian IEEE-754 `fileSize` value.
    pub filesize_offset: usize,
}

/// Stateless FLV tag and AMF0 metadata framing helper shared between [`FlvMuxer`] and RTMP streaming.
pub struct FlvTagEncoder;

impl FlvTagEncoder {
    /// Encodes an AMF0 `onMetaData` script tag payload for an FLV file (without `@setDataFrame`),
    /// returning the payload and the exact byte offsets of `duration` and `fileSize`.
    pub fn encode_flv_metadata(cfg: &FlvMuxerConfig) -> EncodedFlvMetadata {
        build_metadata_amf0(cfg, false)
    }

    /// Encodes an AMF0 `@setDataFrame` + `onMetaData` script payload for RTMP publishing.
    pub fn encode_rtmp_metadata(cfg: &FlvMuxerConfig) -> Vec<u8> {
        build_metadata_amf0(cfg, true).payload
    }

    /// Encodes a video packet payload for FLV/RTMP framing (delegating to [`encode_video_tag_payload`]).
    pub fn encode_video_payload(
        pkt: &EncoderPacket,
        codec: VideoCodec,
        is_seq_header: bool,
    ) -> Vec<u8> {
        encode_video_tag_payload(pkt, codec, is_seq_header)
    }

    /// Encodes an audio packet payload for FLV/RTMP framing (delegating to [`encode_audio_tag_payload`]).
    pub fn encode_audio_payload(
        pkt: &EncoderPacket,
        codec: AudioCodec,
        is_seq_header: bool,
    ) -> Vec<u8> {
        encode_audio_tag_payload(pkt, codec, is_seq_header)
    }

    /// Wraps a raw tag payload in an 11-byte FLV tag header and trailing 4-byte `PreviousTagSize`.
    pub fn wrap_flv_tag(tag_type: u8, timestamp_ms: u32, payload: &[u8]) -> MediaResult<Vec<u8>> {
        if payload.len() > 0x00FF_FFFF {
            return Err(MediaError::Muxer(format!(
                "FLV tag payload length {} exceeds 24-bit maximum",
                payload.len()
            )));
        }
        let data_size = payload.len() as u32;
        let prev_tag_size = FLV_TAG_HEADER_SIZE + data_size;
        let mut out = Vec::with_capacity(prev_tag_size as usize + 4);
        out.push(tag_type);
        out.push(((data_size >> 16) & 0xFF) as u8);
        out.push(((data_size >> 8) & 0xFF) as u8);
        out.push((data_size & 0xFF) as u8);
        out.push(((timestamp_ms >> 16) & 0xFF) as u8);
        out.push(((timestamp_ms >> 8) & 0xFF) as u8);
        out.push((timestamp_ms & 0xFF) as u8);
        out.push(((timestamp_ms >> 24) & 0xFF) as u8); // TimestampExtended
        out.extend_from_slice(&[0u8; 3]); // StreamID = 0
        out.extend_from_slice(payload);
        out.extend_from_slice(&prev_tag_size.to_be_bytes());
        Ok(out)
    }
}

/// Encodes an FLV video tag payload for legacy AVC (H.264) or Enhanced FLV ExHeader (HEVC/AV1).
///
/// - For [`VideoCodec::H264`]: writes legacy FLV `VIDEODATA` header (`FrameType | CodecID=7`,
///   `AVCPacketType` `0` for sequence header or `1` for NALU, signed 24-bit composition time
///   offset in milliseconds) followed by `pkt.data`.
/// - For [`VideoCodec::Hevc`] and [`VideoCodec::Av1`]: writes Enhanced FLV ExHeader
///   (`0x80 | (FrameType << 4) | PacketType`, 4-byte FourCC `hvc1`/`av01`, optional signed 24-bit
///   CTS for `CodedFrames`) followed by `pkt.data`.
pub fn encode_video_tag_payload(
    pkt: &EncoderPacket,
    codec: VideoCodec,
    is_seq_header: bool,
) -> Vec<u8> {
    let frame_type: u8 = if is_seq_header || pkt.keyframe { 1 } else { 2 };
    let cts_ms: i32 = if is_seq_header || pkt.timebase_den == 0 {
        0
    } else {
        (((pkt.pts - pkt.dts) as i128 * 1000 * pkt.timebase_num.max(1) as i128)
            / pkt.timebase_den as i128)
            .clamp(-8_388_608, 8_388_607) as i32
    };

    match codec {
        VideoCodec::H264 => {
            let mut out = Vec::with_capacity(5 + pkt.data.len());
            out.push((frame_type << 4) | 7); // CodecID = 7 (AVC)
            out.push(if is_seq_header { 0 } else { 1 }); // AVCPacketType
            write_si24(&mut out, cts_ms);
            out.extend_from_slice(&pkt.data);
            out
        }
        VideoCodec::Hevc => {
            let packet_type: u8 = if is_seq_header { 0 } else { 1 }; // SequenceStart / CodedFrames
            let extra = if is_seq_header { 5 } else { 8 };
            let mut out = Vec::with_capacity(extra + pkt.data.len());
            out.push(0x80 | (frame_type << 4) | packet_type);
            out.extend_from_slice(b"hvc1");
            if !is_seq_header {
                write_si24(&mut out, cts_ms);
            }
            out.extend_from_slice(&pkt.data);
            out
        }
        VideoCodec::Av1 => {
            if is_seq_header {
                let mut out = Vec::with_capacity(5 + pkt.data.len());
                out.push(0x80 | (frame_type << 4)); // PacketTypeSequenceStart = 0
                out.extend_from_slice(b"av01");
                out.extend_from_slice(&pkt.data);
                out
            } else if cts_ms == 0 {
                // PacketTypeCodedFramesX = 3 (no CTS bytes)
                let mut out = Vec::with_capacity(5 + pkt.data.len());
                out.push(0x80 | (frame_type << 4) | 3);
                out.extend_from_slice(b"av01");
                out.extend_from_slice(&pkt.data);
                out
            } else {
                // PacketTypeCodedFrames = 1 (with 24-bit CTS)
                let mut out = Vec::with_capacity(8 + pkt.data.len());
                out.push(0x80 | (frame_type << 4) | 1);
                out.extend_from_slice(b"av01");
                write_si24(&mut out, cts_ms);
                out.extend_from_slice(&pkt.data);
                out
            }
        }
        VideoCodec::Mjpeg | VideoCodec::RawRgba => {
            let fourcc = if codec == VideoCodec::Mjpeg {
                b"mjpa"
            } else {
                b"raw "
            };
            let packet_type: u8 = if is_seq_header { 0 } else { 3 };
            let mut out = Vec::with_capacity(5 + pkt.data.len());
            out.push(0x80 | (frame_type << 4) | packet_type);
            out.extend_from_slice(fourcc);
            out.extend_from_slice(&pkt.data);
            out
        }
    }
}

/// Encodes an FLV audio tag payload for AAC, Opus (Enhanced FLV), or raw PCM.
///
/// - For [`AudioCodec::Aac`]: writes `0xAF` (`SoundFormat=10`, 44 kHz flag, 16-bit, stereo) +
///   `AACPacketType` (`0` for `AudioSpecificConfig`, `1` for raw AAC frame) + `pkt.data`.
/// - For [`AudioCodec::Opus`]: writes Enhanced FLV Audio ExHeader (`SoundFormat=9`, `PacketType`
///   `0` for `SequenceStart` or `1` for `CodedFrames`, FourCC `Opus`) + `pkt.data`.
/// - For [`AudioCodec::PcmS16`] / [`AudioCodec::PcmF32`]: writes legacy PCM little-endian
///   header (`0x3F`) + `pkt.data`.
pub fn encode_audio_tag_payload(
    pkt: &EncoderPacket,
    codec: AudioCodec,
    is_seq_header: bool,
) -> Vec<u8> {
    match codec {
        AudioCodec::Aac => {
            let mut out = Vec::with_capacity(2 + pkt.data.len());
            out.push(0xAF);
            out.push(if is_seq_header { 0 } else { 1 });
            out.extend_from_slice(&pkt.data);
            out
        }
        AudioCodec::Opus => {
            let packet_type: u8 = if is_seq_header { 0 } else { 1 };
            let mut out = Vec::with_capacity(5 + pkt.data.len());
            out.push((9 << 4) | packet_type); // SoundFormat = 9 (ExHeader)
            out.extend_from_slice(b"Opus");
            out.extend_from_slice(&pkt.data);
            out
        }
        AudioCodec::PcmS16 | AudioCodec::PcmF32 => {
            let mut out = Vec::with_capacity(1 + pkt.data.len());
            out.push(0x3F); // SoundFormat=3 (Linear PCM LE), 44kHz, 16-bit, stereo
            out.extend_from_slice(&pkt.data);
            out
        }
    }
}

/// Streaming FLV container muxer supporting seeking finalization for `duration` and `fileSize`.
pub struct FlvMuxer<W: Write + Seek = BufWriter<File>> {
    writer: W,
    config: FlvMuxerConfig,
    duration_file_offset: u64,
    filesize_file_offset: u64,
    bytes_written: u64,
    tags_written: u64,
    first_dts_usec: Option<i64>,
    max_timestamp_ms: u32,
    video_seq_written: bool,
    audio_seq_written: bool,
    finalized: bool,
}

impl FlvMuxer<BufWriter<File>> {
    /// Creates a file-backed [`FlvMuxer`] at `path` with default H.264/AAC codec settings.
    pub fn create(path: &Path, has_video: bool, has_audio: bool) -> MediaResult<Self> {
        let file = File::create(path)?;
        let cfg = FlvMuxerConfig {
            has_video,
            has_audio,
            video_codec: has_video.then_some(VideoCodec::H264),
            audio_codec: has_audio.then_some(AudioCodec::Aac),
            ..Default::default()
        };
        Self::new(BufWriter::new(file), cfg)
    }
}

impl<W: Write + Seek> FlvMuxer<W> {
    /// Creates a new [`FlvMuxer`] wrapping `writer` with the given `config`.
    ///
    /// Writes the 9-byte FLV header, `PreviousTagSize0 = 0`, the `onMetaData` script tag (recording
    /// the exact file offsets of `duration` and `fileSize` for finalization), and any codec
    /// sequence headers supplied in `config`.
    pub fn new(mut writer: W, config: FlvMuxerConfig) -> MediaResult<Self> {
        if !config.has_video && !config.has_audio {
            return Err(MediaError::InvalidConfig(
                "FLV muxer requires at least video or audio".into(),
            ));
        }
        if config.has_video && config.video_codec.is_none() {
            return Err(MediaError::InvalidConfig(
                "FLV muxer has_video is true but video_codec is None".into(),
            ));
        }
        if config.has_audio && config.audio_codec.is_none() {
            return Err(MediaError::InvalidConfig(
                "FLV muxer has_audio is true but audio_codec is None".into(),
            ));
        }

        // 1. Write 9-byte FLV header + 4-byte PreviousTagSize0 = 0.
        let mut type_flags: u8 = 0;
        if config.has_video {
            type_flags |= 0x01;
        }
        if config.has_audio {
            type_flags |= 0x04;
        }
        let mut header = [0u8; 13];
        header[0..3].copy_from_slice(b"FLV");
        header[3] = 0x01; // Version 1
        header[4] = type_flags;
        header[5..9].copy_from_slice(&9u32.to_be_bytes()); // DataOffset = 9
        header[9..13].copy_from_slice(&0u32.to_be_bytes()); // PreviousTagSize0 = 0
        writer.write_all(&header)?;

        let mut bytes_written: u64 = header.len() as u64;

        // 2. Write `onMetaData` script tag and record exact file offsets of duration & fileSize.
        let meta = FlvTagEncoder::encode_flv_metadata(&config);
        let payload_start_in_file = bytes_written + FLV_TAG_HEADER_SIZE as u64;
        let duration_file_offset = payload_start_in_file + meta.duration_offset as u64;
        let filesize_file_offset = payload_start_in_file + meta.filesize_offset as u64;

        let meta_tag = FlvTagEncoder::wrap_flv_tag(FLV_TAG_SCRIPT, 0, &meta.payload)?;
        writer.write_all(&meta_tag)?;
        bytes_written += meta_tag.len() as u64;

        let mut muxer = Self {
            writer,
            config,
            duration_file_offset,
            filesize_file_offset,
            bytes_written,
            tags_written: 1,
            first_dts_usec: None,
            max_timestamp_ms: 0,
            video_seq_written: false,
            audio_seq_written: false,
            finalized: false,
        };

        // 3. Emit initial codec sequence headers if extra_data was provided.
        if muxer.config.has_video && !muxer.config.video_extra_data.is_empty() {
            let extra = muxer.config.video_extra_data.clone();
            muxer.write_video_sequence_header(&extra)?;
        }
        if muxer.config.has_audio && !muxer.config.audio_extra_data.is_empty() {
            let extra = muxer.config.audio_extra_data.clone();
            muxer.write_audio_sequence_header(&extra)?;
        }

        Ok(muxer)
    }

    /// Writes a video codec sequence header tag (`avcC`, `hvcC`, or `av1C`) at timestamp `0`.
    pub fn write_video_sequence_header(&mut self, extra_data: &[u8]) -> MediaResult<()> {
        let codec = self.config.video_codec.ok_or_else(|| {
            MediaError::InvalidConfig("cannot write video sequence header without video_codec".into())
        })?;
        let dummy = make_seq_header_packet(PacketKind::Video, extra_data);
        let payload = encode_video_tag_payload(&dummy, codec, true);
        self.write_raw_tag(FLV_TAG_VIDEO, 0, &payload)?;
        self.video_seq_written = true;
        Ok(())
    }

    /// Writes an audio codec sequence header tag (`AudioSpecificConfig` or Opus header) at timestamp `0`.
    pub fn write_audio_sequence_header(&mut self, extra_data: &[u8]) -> MediaResult<()> {
        let codec = self.config.audio_codec.ok_or_else(|| {
            MediaError::InvalidConfig("cannot write audio sequence header without audio_codec".into())
        })?;
        let dummy = make_seq_header_packet(PacketKind::Audio, extra_data);
        let payload = encode_audio_tag_payload(&dummy, codec, true);
        self.write_raw_tag(FLV_TAG_AUDIO, 0, &payload)?;
        self.audio_seq_written = true;
        Ok(())
    }

    /// Writes an encoded video or audio packet as an FLV tag.
    pub fn write_packet(&mut self, pkt: &EncoderPacket) -> MediaResult<()> {
        if self.finalized {
            return Err(MediaError::Muxer("cannot write packet to finalized FLV muxer".into()));
        }

        let base_usec = *self.first_dts_usec.get_or_insert(pkt.dts_usec);
        let rel_ms = pkt.dts_usec.saturating_sub(base_usec).max(0) / 1000;
        let timestamp_ms = rel_ms.min(u32::MAX as i64) as u32;
        if timestamp_ms > self.max_timestamp_ms {
            self.max_timestamp_ms = timestamp_ms;
        }

        match pkt.kind {
            PacketKind::Video => {
                if !self.config.has_video {
                    return Err(MediaError::InvalidPacket(
                        "received video packet in audio-only FLV muxer".into(),
                    ));
                }
                let codec = self.config.video_codec.ok_or_else(|| {
                    MediaError::InvalidConfig("video_codec not configured".into())
                })?;
                let payload = encode_video_tag_payload(pkt, codec, false);
                self.write_raw_tag(FLV_TAG_VIDEO, timestamp_ms, &payload)?;
            }
            PacketKind::Audio => {
                if !self.config.has_audio {
                    return Err(MediaError::InvalidPacket(
                        "received audio packet in video-only FLV muxer".into(),
                    ));
                }
                let codec = self.config.audio_codec.ok_or_else(|| {
                    MediaError::InvalidConfig("audio_codec not configured".into())
                })?;
                let payload = encode_audio_tag_payload(pkt, codec, false);
                self.write_raw_tag(FLV_TAG_AUDIO, timestamp_ms, &payload)?;
            }
        }

        Ok(())
    }

    /// Patches `duration` and `fileSize` inside the `onMetaData` tag in place and flushes the stream,
    /// without consuming the muxer.
    pub fn finalize_in_place(&mut self) -> MediaResult<FlvFinalStats> {
        let duration_secs = self.max_timestamp_ms as f64 / 1000.0;
        let file_size = self.bytes_written as f64;

        self.writer.seek(SeekFrom::Start(self.duration_file_offset))?;
        self.writer.write_all(&duration_secs.to_be_bytes())?;

        self.writer.seek(SeekFrom::Start(self.filesize_file_offset))?;
        self.writer.write_all(&file_size.to_be_bytes())?;

        self.writer.seek(SeekFrom::End(0))?;
        self.writer.flush()?;
        self.finalized = true;

        Ok(FlvFinalStats {
            bytes_written: self.bytes_written,
            tags_written: self.tags_written,
            duration_secs,
        })
    }

    /// Consumes the muxer, patches `duration` and `fileSize` inside `onMetaData`, and flushes.
    pub fn finalize(mut self) -> MediaResult<FlvFinalStats> {
        self.finalize_in_place()
    }

    /// Consumes the muxer and returns the underlying writer.
    pub fn into_inner(self) -> W {
        self.writer
    }

    /// Returns total bytes written so far.
    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Returns total FLV tags written so far.
    pub fn tags_written(&self) -> u64 {
        self.tags_written
    }

    /// Returns whether a video sequence header tag has been emitted.
    pub fn video_seq_header_written(&self) -> bool {
        self.video_seq_written
    }

    /// Returns whether an audio sequence header tag has been emitted.
    pub fn audio_seq_header_written(&self) -> bool {
        self.audio_seq_written
    }

    fn write_raw_tag(&mut self, tag_type: u8, timestamp_ms: u32, payload: &[u8]) -> MediaResult<()> {
        let tag = FlvTagEncoder::wrap_flv_tag(tag_type, timestamp_ms, payload)?;
        self.writer.write_all(&tag)?;
        self.bytes_written += tag.len() as u64;
        self.tags_written += 1;
        Ok(())
    }
}

/// Writes a signed 24-bit big-endian integer.
fn write_si24(out: &mut Vec<u8>, value: i32) {
    let bytes = value.to_be_bytes();
    out.extend_from_slice(&bytes[1..4]);
}

/// Creates a synthetic [`EncoderPacket`] carrying sequence header bytes.
fn make_seq_header_packet(kind: PacketKind, data: &[u8]) -> EncoderPacket {
    EncoderPacket {
        data: Arc::from(data.to_vec().into_boxed_slice()),
        kind,
        track_idx: 0,
        pts: 0,
        dts: 0,
        timebase_num: 1,
        timebase_den: 1000,
        dts_usec: 0,
        sys_dts_usec: 0,
        keyframe: true,
        priority: NalPriority::Highest,
        drop_priority: NalPriority::Highest,
    }
}

/// Builds the AMF0 `@setDataFrame`/`onMetaData` payload and tracks `duration`/`fileSize` offsets.
fn build_metadata_amf0(cfg: &FlvMuxerConfig, include_set_data_frame: bool) -> EncodedFlvMetadata {
    let mut buf = Vec::with_capacity(256);

    if include_set_data_frame {
        amf0_write_string(&mut buf, "@setDataFrame");
    }
    amf0_write_string(&mut buf, "onMetaData");

    // Count properties deterministically for the ECMA array header.
    let mut prop_count: u32 = 3; // duration, fileSize, encoder
    if cfg.has_video {
        prop_count += 5; // width, height, framerate, videodatarate, videocodecid
    }
    if cfg.has_audio {
        prop_count += 5; // audiodatarate, audiosamplerate, audiosamplesize, stereo, audiocodecid
    }

    buf.push(0x08); // AMF0 ECMA Array marker
    buf.extend_from_slice(&prop_count.to_be_bytes());

    let duration_offset = amf0_write_ecma_number(&mut buf, "duration", 0.0);
    let filesize_offset = amf0_write_ecma_number(&mut buf, "fileSize", 0.0);

    if cfg.has_video {
        amf0_write_ecma_number(&mut buf, "width", cfg.width as f64);
        amf0_write_ecma_number(&mut buf, "height", cfg.height as f64);
        amf0_write_ecma_number(&mut buf, "framerate", cfg.framerate);
        amf0_write_ecma_number(&mut buf, "videodatarate", cfg.video_bitrate_kbps);
        let vcodec_id: f64 = match cfg.video_codec.unwrap_or(VideoCodec::H264) {
            VideoCodec::H264 => 7.0,
            VideoCodec::Hevc => u32::from_be_bytes(*b"hvc1") as f64,
            VideoCodec::Av1 => u32::from_be_bytes(*b"av01") as f64,
            VideoCodec::Mjpeg => u32::from_be_bytes(*b"mjpa") as f64,
            VideoCodec::RawRgba => u32::from_be_bytes(*b"raw ") as f64,
        };
        amf0_write_ecma_number(&mut buf, "videocodecid", vcodec_id);
    }

    if cfg.has_audio {
        amf0_write_ecma_number(&mut buf, "audiodatarate", cfg.audio_bitrate_kbps);
        amf0_write_ecma_number(&mut buf, "audiosamplerate", cfg.audio_sample_rate as f64);
        amf0_write_ecma_number(&mut buf, "audiosamplesize", 16.0);
        amf0_write_ecma_bool(&mut buf, "stereo", cfg.audio_channels >= 2);
        let acodec_id: f64 = match cfg.audio_codec.unwrap_or(AudioCodec::Aac) {
            AudioCodec::Aac => 10.0,
            AudioCodec::Opus => u32::from_be_bytes(*b"Opus") as f64,
            AudioCodec::PcmS16 | AudioCodec::PcmF32 => 3.0,
        };
        amf0_write_ecma_number(&mut buf, "audiocodecid", acodec_id);
    }

    amf0_write_ecma_string(&mut buf, "encoder", "ROBS");

    // AMF0 Object End marker (0x00 0x00 0x09)
    buf.extend_from_slice(&[0x00, 0x00, 0x09]);

    EncodedFlvMetadata {
        payload: buf,
        duration_offset,
        filesize_offset,
    }
}

fn amf0_write_string(out: &mut Vec<u8>, s: &str) {
    out.push(0x02); // AMF0 String marker
    amf0_write_key(out, s);
}

fn amf0_write_key(out: &mut Vec<u8>, key: &str) {
    let bytes = key.as_bytes();
    out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(bytes);
}

/// Writes an ECMA Array number property and returns the byte offset of its 8-byte IEEE-754 value.
fn amf0_write_ecma_number(out: &mut Vec<u8>, key: &str, value: f64) -> usize {
    amf0_write_key(out, key);
    out.push(0x00); // AMF0 Number marker
    let value_offset = out.len();
    out.extend_from_slice(&value.to_be_bytes());
    value_offset
}

fn amf0_write_ecma_bool(out: &mut Vec<u8>, key: &str, value: bool) {
    amf0_write_key(out, key);
    out.push(0x01); // AMF0 Boolean marker
    out.push(u8::from(value));
}

fn amf0_write_ecma_string(out: &mut Vec<u8>, key: &str, value: &str) {
    amf0_write_key(out, key);
    amf0_write_string(out, value);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn make_pkt(
        kind: PacketKind,
        pts_ms: i64,
        dts_ms: i64,
        keyframe: bool,
        payload: &[u8],
    ) -> EncoderPacket {
        EncoderPacket {
            data: Arc::from(payload.to_vec().into_boxed_slice()),
            kind,
            track_idx: 0,
            pts: pts_ms,
            dts: dts_ms,
            timebase_num: 1,
            timebase_den: 1000,
            dts_usec: dts_ms * 1000,
            sys_dts_usec: dts_ms * 1000,
            keyframe,
            priority: NalPriority::Highest,
            drop_priority: NalPriority::Highest,
        }
    }

    #[test]
    fn flv_header_metadata_and_finalize_duration_filesize_patching() {
        let cfg = FlvMuxerConfig {
            video_extra_data: vec![0x01, 0x64, 0x00, 0x28],
            audio_extra_data: vec![0x11, 0x90],
            ..Default::default()
        };
        let cursor = Cursor::new(Vec::new());
        let mut muxer = FlvMuxer::new(cursor, cfg).unwrap();
        assert!(muxer.video_seq_header_written());
        assert!(muxer.audio_seq_header_written());

        // Write video & audio packets starting at 10_000 ms and ending at 13_500 ms (duration = 3.5s)
        muxer
            .write_packet(&make_pkt(PacketKind::Video, 10_000, 10_000, true, b"KEYFRAME_0"))
            .unwrap();
        muxer
            .write_packet(&make_pkt(PacketKind::Audio, 11_000, 11_000, true, b"AUDIO_1"))
            .unwrap();
        muxer
            .write_packet(&make_pkt(PacketKind::Video, 13_533, 13_500, false, b"PFRAME_2"))
            .unwrap();

        let duration_off = muxer.duration_file_offset as usize;
        let filesize_off = muxer.filesize_file_offset as usize;

        let stats = muxer.finalize_in_place().unwrap();
        assert!((stats.duration_secs - 3.5).abs() < 1e-6);
        assert_eq!(stats.tags_written, 6); // metadata + v_seq + a_seq + 3 media tags

        let bytes = muxer.into_inner().into_inner();
        assert_eq!(bytes.len() as u64, stats.bytes_written);

        // Verify 9-byte FLV header + PreviousTagSize0
        assert_eq!(&bytes[0..3], b"FLV");
        assert_eq!(bytes[3], 0x01);
        assert_eq!(bytes[4], 0x05); // video (0x01) | audio (0x04)
        assert_eq!(u32::from_be_bytes(bytes[5..9].try_into().unwrap()), 9);
        assert_eq!(u32::from_be_bytes(bytes[9..13].try_into().unwrap()), 0);

        // Verify patched `duration` and `fileSize` IEEE-754 doubles directly in the FLV stream
        let patched_duration =
            f64::from_be_bytes(bytes[duration_off..duration_off + 8].try_into().unwrap());
        let patched_filesize =
            f64::from_be_bytes(bytes[filesize_off..filesize_off + 8].try_into().unwrap());
        assert!((patched_duration - 3.5).abs() < 1e-9);
        assert!((patched_filesize - bytes.len() as f64).abs() < 1e-9);

        // Walk every FLV tag and verify PreviousTagSize integrity
        let mut pos = 13usize;
        let mut tag_types = Vec::new();
        while pos < bytes.len() {
            assert!(pos + 11 <= bytes.len());
            let tag_type = bytes[pos];
            let data_size = ((bytes[pos + 1] as usize) << 16)
                | ((bytes[pos + 2] as usize) << 8)
                | (bytes[pos + 3] as usize);
            let tag_end = pos + 11 + data_size;
            assert!(tag_end + 4 <= bytes.len());
            let prev_size = u32::from_be_bytes(bytes[tag_end..tag_end + 4].try_into().unwrap()) as usize;
            assert_eq!(prev_size, 11 + data_size);
            tag_types.push(tag_type);
            pos = tag_end + 4;
        }
        assert_eq!(
            tag_types,
            vec![
                FLV_TAG_SCRIPT,
                FLV_TAG_VIDEO,
                FLV_TAG_AUDIO,
                FLV_TAG_VIDEO,
                FLV_TAG_AUDIO,
                FLV_TAG_VIDEO,
            ]
        );
    }

    #[test]
    fn rtmp_metadata_includes_set_data_frame_prefix() {
        let cfg = FlvMuxerConfig::default();
        let rtmp_meta = FlvTagEncoder::encode_rtmp_metadata(&cfg);
        // Starts with AMF0 String "@setDataFrame"
        assert_eq!(rtmp_meta[0], 0x02);
        let len = u16::from_be_bytes(rtmp_meta[1..3].try_into().unwrap()) as usize;
        assert_eq!(&rtmp_meta[3..3 + len], b"@setDataFrame");
        // Followed immediately by AMF0 String "onMetaData"
        let next = 3 + len;
        assert_eq!(rtmp_meta[next], 0x02);
        let len2 = u16::from_be_bytes(rtmp_meta[next + 1..next + 3].try_into().unwrap()) as usize;
        assert_eq!(&rtmp_meta[next + 3..next + 3 + len2], b"onMetaData");
    }

    #[test]
    fn encode_video_tag_payload_avc_hevc_av1() {
        // Legacy AVC sequence header
        let seq = make_pkt(PacketKind::Video, 0, 0, true, &[0x01, 0x64]);
        let avc_seq = encode_video_tag_payload(&seq, VideoCodec::H264, true);
        assert_eq!(avc_seq, vec![0x17, 0x00, 0x00, 0x00, 0x00, 0x01, 0x64]);

        // Legacy AVC inter-frame with +33 ms CTS
        let inter = make_pkt(PacketKind::Video, 133, 100, false, &[0xDE, 0xAD]);
        let avc_nalu = encode_video_tag_payload(&inter, VideoCodec::H264, false);
        assert_eq!(avc_nalu, vec![0x27, 0x01, 0x00, 0x00, 33, 0xDE, 0xAD]);

        // Legacy AVC with negative CTS (-16 ms = 0xFFFFF0 in 24-bit two's complement)
        let neg = make_pkt(PacketKind::Video, 84, 100, false, &[0xAA]);
        let avc_neg = encode_video_tag_payload(&neg, VideoCodec::H264, false);
        assert_eq!(&avc_neg[2..5], &[0xFF, 0xFF, 0xF0]);

        // Enhanced FLV HEVC sequence start
        let hevc_seq = encode_video_tag_payload(&seq, VideoCodec::Hevc, true);
        assert_eq!(hevc_seq[0], 0x80 | (1 << 4) | 0);
        assert_eq!(&hevc_seq[1..5], b"hvc1");
        assert_eq!(&hevc_seq[5..], &[0x01, 0x64]);

        // Enhanced FLV HEVC coded frame with CTS = 33 ms
        let hevc_frame = encode_video_tag_payload(&inter, VideoCodec::Hevc, false);
        assert_eq!(hevc_frame[0], 0x80 | (2 << 4) | 1);
        assert_eq!(&hevc_frame[1..5], b"hvc1");
        assert_eq!(&hevc_frame[5..8], &[0x00, 0x00, 33]);
        assert_eq!(&hevc_frame[8..], &[0xDE, 0xAD]);

        // Enhanced FLV AV1 zero-CTS uses CodedFramesX (packet_type = 3)
        let av1_kf = make_pkt(PacketKind::Video, 0, 0, true, &[0x12, 0x34]);
        let av1_x = encode_video_tag_payload(&av1_kf, VideoCodec::Av1, false);
        assert_eq!(av1_x[0], 0x80 | (1 << 4) | 3);
        assert_eq!(&av1_x[1..5], b"av01");
        assert_eq!(&av1_x[5..], &[0x12, 0x34]);
    }

    #[test]
    fn encode_audio_tag_payload_aac_opus_pcm() {
        let a = make_pkt(PacketKind::Audio, 0, 0, true, &[0x11, 0x90]);
        assert_eq!(
            encode_audio_tag_payload(&a, AudioCodec::Aac, true),
            vec![0xAF, 0x00, 0x11, 0x90]
        );
        assert_eq!(
            encode_audio_tag_payload(&a, AudioCodec::Aac, false),
            vec![0xAF, 0x01, 0x11, 0x90]
        );

        let opus_seq = encode_audio_tag_payload(&a, AudioCodec::Opus, true);
        assert_eq!(opus_seq[0], (9 << 4) | 0);
        assert_eq!(&opus_seq[1..5], b"Opus");

        let pcm = encode_audio_tag_payload(&a, AudioCodec::PcmS16, false);
        assert_eq!(pcm, vec![0x3F, 0x11, 0x90]);
    }
}
