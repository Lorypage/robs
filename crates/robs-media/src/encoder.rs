//! Video and audio encoder traits, pure-Rust built-in encoders, and an
//! RAII-managed `ffmpeg` CLI recording bridge.
//!
//! This module provides zero-C-dependency encoders suitable for real-time MJPEG
//! recording, PCM audio capture, and end-to-end bitstream testing
//! ([`MjpegVideoEncoder`], [`SyntheticH264Encoder`], [`PcmS16AudioEncoder`]), as
//! well as [`FfmpegCliRecorder`] for hardware/software H.264/AAC encoding when
//! an external `ffmpeg` binary is available on `PATH`.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;

use image::ExtendedColorType;
use image::codecs::jpeg::JpegEncoder;
use robs_core::types::{AudioInfo, SpeakerLayout, VideoInfo};
use serde::{Deserialize, Serialize};

use crate::error::{MediaError, MediaResult};
use crate::packet::{
    AudioCodec, EncoderPacket, NalPriority, PacketKind, VideoCodec, parse_avc_nal_priority,
};

/// Bitrate and quality allocation strategy for a video encoder.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RateControl {
    /// Constant Bitrate (preferred for live streaming).
    Cbr,
    /// Variable Bitrate targeting an average bitrate.
    Vbr,
    /// Constant Rate Factor (perceptual quality target).
    Crf,
    /// Constant Quantization Parameter.
    Cqp,
}

/// Configuration parameters for a [`VideoEncoder`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoEncoderConfig {
    /// Output video width in pixels.
    pub width: u32,
    /// Output video height in pixels.
    pub height: u32,
    /// Frame rate numerator (frames).
    pub fps_num: u32,
    /// Frame rate denominator (seconds).
    pub fps_den: u32,
    /// Target video bitrate in kilobits per second.
    pub bitrate_kbps: u32,
    /// Keyframe interval in seconds (`0` emits an initial keyframe only).
    pub keyint_secs: u32,
    /// Rate control mode.
    pub rate_control: RateControl,
    /// Video codec produced by the encoder.
    pub codec: VideoCodec,
}

impl Default for VideoEncoderConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps_num: 60,
            fps_den: 1,
            bitrate_kbps: 6_000,
            keyint_secs: 2,
            rate_control: RateControl::Cbr,
            codec: VideoCodec::H264,
        }
    }
}

impl VideoEncoderConfig {
    /// Builds a [`VideoEncoderConfig`] from a core [`VideoInfo`] descriptor.
    #[must_use]
    pub fn from_video_info(info: &VideoInfo, codec: VideoCodec, bitrate_kbps: u32) -> Self {
        Self {
            width: info.output_width,
            height: info.output_height,
            fps_num: info.fps_num,
            fps_den: info.fps_den,
            bitrate_kbps,
            keyint_secs: 2,
            rate_control: RateControl::Cbr,
            codec,
        }
    }

    /// Validates dimensions and frame rate rational components.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::InvalidConfig`] if width, height, `fps_num`, or
    /// `fps_den` is zero.
    pub fn validate(&self) -> MediaResult<()> {
        if self.width == 0 || self.height == 0 {
            return Err(MediaError::InvalidConfig(format!(
                "video encoder dimensions must be non-zero, got {}x{}",
                self.width, self.height
            )));
        }
        if self.fps_num == 0 || self.fps_den == 0 {
            return Err(MediaError::InvalidConfig(format!(
                "video encoder fps must be non-zero, got {}/{}",
                self.fps_num, self.fps_den
            )));
        }
        Ok(())
    }

    /// Returns the expected RGBA8 frame buffer length in bytes (`width * height * 4`).
    fn expected_rgba_bytes(&self) -> MediaResult<usize> {
        let pixels = (self.width as usize)
            .checked_mul(self.height as usize)
            .ok_or_else(|| MediaError::InvalidConfig("video dimensions overflow".into()))?;
        pixels
            .checked_mul(4)
            .ok_or_else(|| MediaError::InvalidConfig("RGBA buffer size overflow".into()))
    }

    /// Computes the keyframe interval in frames (`0` if `keyint_secs == 0`).
    fn keyint_frames(&self) -> u64 {
        if self.keyint_secs == 0 || self.fps_den == 0 {
            return 0;
        }
        let frames = (u64::from(self.keyint_secs) * u64::from(self.fps_num))
            / u64::from(self.fps_den);
        frames.max(1)
    }
}

/// Configuration parameters for an [`AudioEncoder`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioEncoderConfig {
    /// Audio sample rate in Hertz (e.g. `48_000` or `44_100`).
    pub sample_rate: u32,
    /// Speaker channel layout.
    pub speakers: SpeakerLayout,
    /// Target audio bitrate in kilobits per second.
    pub bitrate_kbps: u32,
    /// Audio codec produced by the encoder.
    pub codec: AudioCodec,
}

impl Default for AudioEncoderConfig {
    fn default() -> Self {
        Self {
            sample_rate: 48_000,
            speakers: SpeakerLayout::Stereo,
            bitrate_kbps: 160,
            codec: AudioCodec::PcmS16,
        }
    }
}

impl AudioEncoderConfig {
    /// Builds an [`AudioEncoderConfig`] from a core [`AudioInfo`] descriptor.
    #[must_use]
    pub fn from_audio_info(info: &AudioInfo, codec: AudioCodec, bitrate_kbps: u32) -> Self {
        Self {
            sample_rate: info.sample_rate,
            speakers: info.speakers,
            bitrate_kbps,
            codec,
        }
    }

    /// Validates sample rate configuration.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::InvalidConfig`] if `sample_rate` is zero.
    pub fn validate(&self) -> MediaResult<()> {
        if self.sample_rate == 0 {
            return Err(MediaError::InvalidConfig(
                "audio encoder sample_rate must be non-zero".into(),
            ));
        }
        Ok(())
    }
}

/// Trait implemented by all video encoders in `robs-media`.
pub trait VideoEncoder: Send {
    /// Returns the video codec produced by this encoder.
    fn codec(&self) -> VideoCodec;

    /// Returns the active encoder configuration.
    fn config(&self) -> &VideoEncoderConfig;

    /// Returns codec-specific sequence headers (e.g. Annex-B SPS/PPS for H.264),
    /// or an empty slice if the codec does not require out-of-band extra data.
    fn extra_data(&self) -> &[u8];

    /// Encodes a single packed 8-bit RGBA frame and returns zero or more output
    /// packets.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::Encoder`] if the frame buffer size does not match
    /// `width * height * 4` or encoding fails.
    fn encode_rgba(
        &mut self,
        rgba: &[u8],
        pts: i64,
        timestamp_usec: i64,
    ) -> MediaResult<Vec<EncoderPacket>>;

    /// Dynamically updates the target video bitrate (for adaptive congestion control).
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::InvalidConfig`] or [`MediaError::Encoder`] if the
    /// requested bitrate is invalid or unsupported.
    fn update_bitrate(&mut self, bitrate_kbps: u32) -> MediaResult<()>;

    /// Flushes any delayed or reordered frames buffered inside the encoder.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::Encoder`] if draining fails.
    fn flush(&mut self) -> MediaResult<Vec<EncoderPacket>>;
}

/// Trait implemented by all audio encoders in `robs-media`.
pub trait AudioEncoder: Send {
    /// Returns the audio codec produced by this encoder.
    fn codec(&self) -> AudioCodec;

    /// Returns the active encoder configuration.
    fn config(&self) -> &AudioEncoderConfig;

    /// Returns codec-specific configuration bytes (e.g. AAC AudioSpecificConfig),
    /// or an empty slice if none is required.
    fn extra_data(&self) -> &[u8];

    /// Encodes planar 32-bit floating-point audio (`planes[channel][sample]`)
    /// into zero or more output packets.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::Encoder`] if channel count or plane lengths are invalid.
    fn encode_planar(
        &mut self,
        planes: &[Vec<f32>],
        pts: i64,
        timestamp_usec: i64,
    ) -> MediaResult<Vec<EncoderPacket>>;

    /// Flushes any remaining buffered audio samples from the encoder.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::Encoder`] if draining fails.
    fn flush(&mut self) -> MediaResult<Vec<EncoderPacket>>;
}

// ---------------------------------------------------------------------------
// MjpegVideoEncoder
// ---------------------------------------------------------------------------

/// Pure-Rust Motion JPEG video encoder backed by the `image` crate.
///
/// Every encoded frame is a complete standalone JPEG image marked as a keyframe
/// with [`NalPriority::Highest`].
pub struct MjpegVideoEncoder {
    config: VideoEncoderConfig,
    quality: u8,
    rgb_scratch: Vec<u8>,
}

impl MjpegVideoEncoder {
    /// Creates a new MJPEG encoder with the given configuration and JPEG quality
    /// (`1..=100`, automatically clamped).
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::InvalidConfig`] if dimensions or FPS are zero.
    pub fn new(mut config: VideoEncoderConfig, quality: u8) -> MediaResult<Self> {
        config.validate()?;
        config.codec = VideoCodec::Mjpeg;
        let pixel_count = (config.width as usize)
            .checked_mul(config.height as usize)
            .ok_or_else(|| MediaError::InvalidConfig("video dimensions overflow".into()))?;
        let rgb_len = pixel_count
            .checked_mul(3)
            .ok_or_else(|| MediaError::InvalidConfig("RGB buffer size overflow".into()))?;
        Ok(Self {
            config,
            quality: quality.clamp(1, 100),
            rgb_scratch: vec![0u8; rgb_len],
        })
    }

    /// Returns the current JPEG encoding quality (`1..=100`).
    #[must_use]
    pub fn quality(&self) -> u8 {
        self.quality
    }

    /// Sets the JPEG encoding quality (`1..=100`, clamped).
    pub fn set_quality(&mut self, quality: u8) {
        self.quality = quality.clamp(1, 100);
    }
}

impl VideoEncoder for MjpegVideoEncoder {
    fn codec(&self) -> VideoCodec {
        VideoCodec::Mjpeg
    }

    fn config(&self) -> &VideoEncoderConfig {
        &self.config
    }

    fn extra_data(&self) -> &[u8] {
        &[]
    }

    fn encode_rgba(
        &mut self,
        rgba: &[u8],
        pts: i64,
        timestamp_usec: i64,
    ) -> MediaResult<Vec<EncoderPacket>> {
        let expected = self.config.expected_rgba_bytes()?;
        if rgba.len() != expected {
            return Err(MediaError::Encoder(format!(
                "MJPEG expected {expected} RGBA bytes for {}x{}, got {}",
                self.config.width,
                self.config.height,
                rgba.len()
            )));
        }

        // Convert RGBA8 -> RGB8 (JPEG JFIF does not carry alpha).
        for (src, dst) in rgba
            .chunks_exact(4)
            .zip(self.rgb_scratch.chunks_exact_mut(3))
        {
            dst[0] = src[0];
            dst[1] = src[1];
            dst[2] = src[2];
        }

        let mut jpeg_bytes = Vec::new();
        let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_bytes, self.quality);
        encoder
            .encode(
                &self.rgb_scratch,
                self.config.width,
                self.config.height,
                ExtendedColorType::Rgb8,
            )
            .map_err(|e| MediaError::Encoder(format!("JPEG encode failed: {e}")))?;

        Ok(vec![EncoderPacket {
            data: Arc::from(jpeg_bytes),
            kind: PacketKind::Video,
            track_idx: 0,
            pts,
            dts: pts,
            timebase_num: self.config.fps_den,
            timebase_den: self.config.fps_num,
            dts_usec: timestamp_usec,
            sys_dts_usec: timestamp_usec,
            keyframe: true,
            priority: NalPriority::Highest,
            drop_priority: NalPriority::Highest,
        }])
    }

    fn update_bitrate(&mut self, bitrate_kbps: u32) -> MediaResult<()> {
        if bitrate_kbps == 0 {
            return Err(MediaError::InvalidConfig(
                "video bitrate must be non-zero".into(),
            ));
        }
        self.config.bitrate_kbps = bitrate_kbps;
        // Map target bits-per-pixel per frame to a sensible JPEG quality in [20, 95].
        let fps = f64::from(self.config.fps_num) / f64::from(self.config.fps_den);
        let pixels_per_sec = f64::from(self.config.width) * f64::from(self.config.height) * fps;
        let bpp = (f64::from(bitrate_kbps) * 1000.0) / pixels_per_sec.max(1.0);
        let scaled = (bpp * 40.0).clamp(20.0, 95.0).round() as u8;
        self.quality = scaled;
        Ok(())
    }

    fn flush(&mut self) -> MediaResult<Vec<EncoderPacket>> {
        Ok(Vec::new())
    }
}

// ---------------------------------------------------------------------------
// SyntheticH264Encoder
// ---------------------------------------------------------------------------

/// Minimal MSB-first bitstream writer supporting unsigned/signed Exp-Golomb
/// codes for constructing syntactically valid H.264 SPS/PPS NAL units.
struct BitWriter {
    bytes: Vec<u8>,
    cur: u8,
    bit_count: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            cur: 0,
            bit_count: 0,
        }
    }

    fn write_bit(&mut self, bit: u8) {
        self.cur = (self.cur << 1) | (bit & 1);
        self.bit_count += 1;
        if self.bit_count == 8 {
            self.bytes.push(self.cur);
            self.cur = 0;
            self.bit_count = 0;
        }
    }

    fn write_bits(&mut self, value: u32, count: u8) {
        for shift in (0..count).rev() {
            self.write_bit(((value >> shift) & 1) as u8);
        }
    }

    fn write_ue(&mut self, value: u32) {
        let code_num = value + 1;
        let bits = 32 - code_num.leading_zeros() as u8;
        let leading_zeros = bits - 1;
        for _ in 0..leading_zeros {
            self.write_bit(0);
        }
        self.write_bits(code_num, bits);
    }

    fn write_se(&mut self, value: i32) {
        let mapped = if value <= 0 {
            ((-value) as u32) * 2
        } else {
            (value as u32) * 2 - 1
        };
        self.write_ue(mapped);
    }

    fn finish_rbsp(mut self) -> Vec<u8> {
        // rbsp_trailing_bits(): single '1' bit followed by zero-padding to byte boundary.
        self.write_bit(1);
        if self.bit_count > 0 {
            self.cur <<= 8 - self.bit_count;
            self.bytes.push(self.cur);
        }
        // Apply H.264 emulation prevention (0x00 0x00 0x00..=0x03 -> insert 0x03).
        let mut ebsp = Vec::with_capacity(self.bytes.len() + 4);
        let mut zero_run = 0u8;
        for b in self.bytes {
            if zero_run >= 2 && b <= 0x03 {
                ebsp.push(0x03);
                zero_run = 0;
            }
            ebsp.push(b);
            if b == 0x00 {
                zero_run = zero_run.saturating_add(1);
            } else {
                zero_run = 0;
            }
        }
        ebsp
    }
}

/// Builds a valid H.264 Baseline Profile SPS NAL unit (without Annex-B start code).
fn build_h264_sps(width: u32, height: u32) -> Vec<u8> {
    let mb_w = width.div_ceil(16);
    let mb_h = height.div_ceil(16);
    let crop_right = (mb_w * 16 - width) / 2;
    let crop_bottom = (mb_h * 16 - height) / 2;
    let has_crop = crop_right > 0 || crop_bottom > 0;

    let mut bw = BitWriter::new();
    // profile_idc = 66 (Baseline), constraint_set0_flag = 1 (0xC0), level_idc = 40 (4.0)
    bw.write_bits(66, 8);
    bw.write_bits(0xC0, 8);
    bw.write_bits(40, 8);
    bw.write_ue(0); // seq_parameter_set_id
    bw.write_ue(0); // log2_max_frame_num_minus4
    bw.write_ue(0); // pic_order_cnt_type
    bw.write_ue(0); // log2_max_pic_order_cnt_lsb_minus4
    bw.write_ue(1); // max_num_ref_frames
    bw.write_bit(0); // gaps_in_frame_num_value_allowed_flag
    bw.write_ue(mb_w.saturating_sub(1)); // pic_width_in_mbs_minus1
    bw.write_ue(mb_h.saturating_sub(1)); // pic_height_in_map_units_minus1
    bw.write_bit(1); // frame_mbs_only_flag
    bw.write_bit(1); // direct_8x8_inference_flag
    if has_crop {
        bw.write_bit(1); // frame_cropping_flag
        bw.write_ue(0); // left
        bw.write_ue(crop_right);
        bw.write_ue(0); // top
        bw.write_ue(crop_bottom);
    } else {
        bw.write_bit(0);
    }
    bw.write_bit(0); // vui_parameters_present_flag

    let mut nalu = vec![0x67]; // nal_ref_idc=3, nal_unit_type=7 (SPS)
    nalu.extend_from_slice(&bw.finish_rbsp());
    nalu
}

/// Builds a valid H.264 Baseline Profile PPS NAL unit (without Annex-B start code).
fn build_h264_pps() -> Vec<u8> {
    let mut bw = BitWriter::new();
    bw.write_ue(0); // pic_parameter_set_id
    bw.write_ue(0); // seq_parameter_set_id
    bw.write_bit(0); // entropy_coding_mode_flag (CAVLC)
    bw.write_bit(0); // bottom_field_pic_order_in_frame_present_flag
    bw.write_ue(0); // num_slice_groups_minus1
    bw.write_ue(0); // num_ref_idx_l0_default_active_minus1
    bw.write_ue(0); // num_ref_idx_l1_default_active_minus1
    bw.write_bit(0); // weighted_pred_flag
    bw.write_bits(0, 2); // weighted_bipred_idc
    bw.write_se(0); // pic_init_qp_minus26
    bw.write_se(0); // pic_init_qs_minus26
    bw.write_se(0); // chroma_qp_index_offset
    bw.write_bit(1); // deblocking_filter_control_present_flag
    bw.write_bit(0); // constrained_intra_pred_flag
    bw.write_bit(0); // redundant_pic_cnt_present_flag

    let mut nalu = vec![0x68]; // nal_ref_idc=3, nal_unit_type=8 (PPS)
    nalu.extend_from_slice(&bw.finish_rbsp());
    nalu
}

/// Pure-Rust synthetic H.264 Annex-B encoder emitting valid SPS/PPS/IDR/non-IDR
/// NAL unit streams for testing muxers, RTMP clients, replay buffers, and the
/// packet interleaver without native codec dependencies.
pub struct SyntheticH264Encoder {
    config: VideoEncoderConfig,
    sps_nalu: Vec<u8>,
    pps_nalu: Vec<u8>,
    extra_data: Vec<u8>,
    frame_index: u64,
    disposable_every: Option<u64>,
}

impl SyntheticH264Encoder {
    /// Creates a new synthetic H.264 encoder for the given configuration.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::InvalidConfig`] if dimensions or FPS are zero.
    pub fn new(mut config: VideoEncoderConfig) -> MediaResult<Self> {
        config.validate()?;
        config.codec = VideoCodec::H264;

        let sps_nalu = build_h264_sps(config.width, config.height);
        let pps_nalu = build_h264_pps();

        let mut extra_data = Vec::with_capacity(8 + sps_nalu.len() + pps_nalu.len());
        extra_data.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        extra_data.extend_from_slice(&sps_nalu);
        extra_data.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        extra_data.extend_from_slice(&pps_nalu);

        Ok(Self {
            config,
            sps_nalu,
            pps_nalu,
            extra_data,
            frame_index: 0,
            disposable_every: None,
        })
    }

    /// Configures the encoder to mark every `n`-th non-keyframe as a disposable
    /// non-reference slice (`nal_ref_idc == 0`) for testing congestion dropping.
    #[must_use]
    pub fn with_disposable_interval(mut self, interval: u64) -> Self {
        self.disposable_every = if interval > 0 { Some(interval) } else { None };
        self
    }

    /// Returns the raw SPS NAL unit bytes (without Annex-B start code).
    #[must_use]
    pub fn sps_nalu(&self) -> &[u8] {
        &self.sps_nalu
    }

    /// Returns the raw PPS NAL unit bytes (without Annex-B start code).
    #[must_use]
    pub fn pps_nalu(&self) -> &[u8] {
        &self.pps_nalu
    }

    /// Builds an ISO/IEC 14496-15 `AVCDecoderConfigurationRecord` (`avcC`) from
    /// this encoder's SPS and PPS NAL units.
    #[must_use]
    pub fn avcc_extradata(&self) -> Vec<u8> {
        let profile = self.sps_nalu.get(1).copied().unwrap_or(66);
        let compat = self.sps_nalu.get(2).copied().unwrap_or(0xC0);
        let level = self.sps_nalu.get(3).copied().unwrap_or(40);

        let mut out = Vec::with_capacity(11 + self.sps_nalu.len() + self.pps_nalu.len());
        out.push(1); // configurationVersion
        out.push(profile); // AVCProfileIndication
        out.push(compat); // profile_compatibility
        out.push(level); // AVCLevelIndication
        out.push(0xFF); // lengthSizeMinusOne = 3 (4-byte NAL lengths)
        out.push(0xE1); // numOfSequenceParameterSets = 1
        out.extend_from_slice(&(self.sps_nalu.len() as u16).to_be_bytes());
        out.extend_from_slice(&self.sps_nalu);
        out.push(1); // numOfPictureParameterSets = 1
        out.extend_from_slice(&(self.pps_nalu.len() as u16).to_be_bytes());
        out.extend_from_slice(&self.pps_nalu);
        out
    }
}

impl VideoEncoder for SyntheticH264Encoder {
    fn codec(&self) -> VideoCodec {
        VideoCodec::H264
    }

    fn config(&self) -> &VideoEncoderConfig {
        &self.config
    }

    fn extra_data(&self) -> &[u8] {
        &self.extra_data
    }

    fn encode_rgba(
        &mut self,
        rgba: &[u8],
        pts: i64,
        timestamp_usec: i64,
    ) -> MediaResult<Vec<EncoderPacket>> {
        let expected = self.config.expected_rgba_bytes()?;
        if rgba.len() != expected {
            return Err(MediaError::Encoder(format!(
                "SyntheticH264 expected {expected} RGBA bytes for {}x{}, got {}",
                self.config.width,
                self.config.height,
                rgba.len()
            )));
        }

        let keyint = self.config.keyint_frames();
        let is_keyframe =
            self.frame_index == 0 || (keyint > 0 && self.frame_index % keyint == 0);

        // Compute a lightweight deterministic checksum of the input frame.
        let mut checksum: u32 = 0x811C_9DC5;
        let step = (rgba.len() / 64).max(1);
        for &b in rgba.iter().step_by(step) {
            checksum ^= u32::from(b);
            checksum = checksum.wrapping_mul(0x0100_0193);
        }

        let mut annexb = Vec::with_capacity(64);
        if is_keyframe {
            annexb.extend_from_slice(&self.extra_data);
            annexb.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x65]); // IDR slice
        } else {
            let disposable = self
                .disposable_every
                .is_some_and(|n| self.frame_index % n == 0);
            let nal_header = if disposable { 0x01 } else { 0x41 };
            annexb.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, nal_header]);
        }

        // Write a minimal slice header + deterministic payload (avoiding 0x00 0x00 0x01 patterns).
        let mut bw = BitWriter::new();
        bw.write_ue(0); // first_mb_in_slice
        bw.write_ue(if is_keyframe { 7 } else { 5 }); // slice_type (I or P)
        bw.write_ue(0); // pic_parameter_set_id
        bw.write_bits((self.frame_index & 0x0F) as u32, 4); // frame_num
        if is_keyframe {
            bw.write_ue((self.frame_index as u32) & 0xFF); // idr_pic_id
        }
        bw.write_bits(checksum, 32);
        annexb.extend_from_slice(&bw.finish_rbsp());

        let (parsed_keyframe, priority) = parse_avc_nal_priority(&annexb);
        self.frame_index = self.frame_index.wrapping_add(1);

        Ok(vec![EncoderPacket {
            data: Arc::from(annexb),
            kind: PacketKind::Video,
            track_idx: 0,
            pts,
            dts: pts,
            timebase_num: self.config.fps_den,
            timebase_den: self.config.fps_num,
            dts_usec: timestamp_usec,
            sys_dts_usec: timestamp_usec,
            keyframe: parsed_keyframe,
            priority,
            drop_priority: priority,
        }])
    }

    fn update_bitrate(&mut self, bitrate_kbps: u32) -> MediaResult<()> {
        if bitrate_kbps == 0 {
            return Err(MediaError::InvalidConfig(
                "video bitrate must be non-zero".into(),
            ));
        }
        self.config.bitrate_kbps = bitrate_kbps;
        Ok(())
    }

    fn flush(&mut self) -> MediaResult<Vec<EncoderPacket>> {
        Ok(Vec::new())
    }
}

// ---------------------------------------------------------------------------
// PcmS16AudioEncoder
// ---------------------------------------------------------------------------

/// Pure-Rust audio encoder converting planar `f32` audio buffers into packed
/// interleaved little-endian signed 16-bit PCM (`PcmS16`) packets.
pub struct PcmS16AudioEncoder {
    config: AudioEncoderConfig,
    track_idx: usize,
}

impl PcmS16AudioEncoder {
    /// Creates a new `PcmS16` audio encoder on track `0`.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::InvalidConfig`] if `sample_rate` is zero.
    pub fn new(mut config: AudioEncoderConfig) -> MediaResult<Self> {
        config.validate()?;
        config.codec = AudioCodec::PcmS16;
        Ok(Self {
            config,
            track_idx: 0,
        })
    }

    /// Assigns the zero-based audio track index stamped onto emitted packets.
    #[must_use]
    pub fn with_track_idx(mut self, track_idx: usize) -> Self {
        self.track_idx = track_idx;
        self
    }
}

/// Converts a single normalized floating-point audio sample in `[-1.0, 1.0]`
/// into signed 16-bit PCM, mapping `NaN` to `0`, `-1.0` to `i16::MIN`, and
/// `+1.0` to `i16::MAX`.
#[inline]
fn f32_to_pcm_s16(sample: f32) -> i16 {
    if !sample.is_finite() {
        return 0;
    }
    let clamped = sample.clamp(-1.0, 1.0);
    if clamped < 0.0 {
        (clamped * 32768.0).round().clamp(-32768.0, 0.0) as i16
    } else {
        (clamped * 32767.0).round().clamp(0.0, 32767.0) as i16
    }
}

impl AudioEncoder for PcmS16AudioEncoder {
    fn codec(&self) -> AudioCodec {
        AudioCodec::PcmS16
    }

    fn config(&self) -> &AudioEncoderConfig {
        &self.config
    }

    fn extra_data(&self) -> &[u8] {
        &[]
    }

    fn encode_planar(
        &mut self,
        planes: &[Vec<f32>],
        pts: i64,
        timestamp_usec: i64,
    ) -> MediaResult<Vec<EncoderPacket>> {
        let channels = self.config.speakers.channels();
        if planes.len() != channels {
            return Err(MediaError::Encoder(format!(
                "PcmS16 expected {channels} channel planes for {:?}, got {}",
                self.config.speakers,
                planes.len()
            )));
        }

        let num_frames = planes[0].len();
        if planes.iter().any(|p| p.len() != num_frames) {
            return Err(MediaError::Encoder(
                "all audio channel planes must have identical sample counts".into(),
            ));
        }

        if num_frames == 0 {
            return Ok(Vec::new());
        }

        let mut packed = Vec::with_capacity(num_frames * channels * 2);
        for frame_idx in 0..num_frames {
            for plane in planes {
                let s16 = f32_to_pcm_s16(plane[frame_idx]);
                packed.extend_from_slice(&s16.to_le_bytes());
            }
        }

        Ok(vec![EncoderPacket {
            data: Arc::from(packed),
            kind: PacketKind::Audio,
            track_idx: self.track_idx,
            pts,
            dts: pts,
            timebase_num: 1,
            timebase_den: self.config.sample_rate,
            dts_usec: timestamp_usec,
            sys_dts_usec: timestamp_usec,
            keyframe: true,
            priority: NalPriority::Highest,
            drop_priority: NalPriority::Highest,
        }])
    }

    fn flush(&mut self) -> MediaResult<Vec<EncoderPacket>> {
        Ok(Vec::new())
    }
}

// ---------------------------------------------------------------------------
// FfmpegCliRecorder
// ---------------------------------------------------------------------------

/// Returns `true` if an `ffmpeg` executable is installed on `PATH` and responds
/// successfully to `ffmpeg -version`.
#[must_use]
pub fn is_ffmpeg_available() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// RAII-managed `ffmpeg` subprocess recorder that streams packed RGBA8 video
/// frames over `stdin` into a real H.264 `.mp4`, `.mkv`, or `.flv` file.
///
/// Dropping [`FfmpegCliRecorder`] automatically closes the `stdin` pipe (so
/// `ffmpeg` flushes its encoder and writes the container trailer) and waits for
/// the child process to exit, ensuring zero leaked child processes or OS handles.
pub struct FfmpegCliRecorder {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    width: u32,
    height: u32,
    output_path: PathBuf,
    frames_written: u64,
}

impl FfmpegCliRecorder {
    /// Returns `true` if `ffmpeg` is installed and executable on `PATH`.
    #[must_use]
    pub fn is_ffmpeg_available() -> bool {
        is_ffmpeg_available()
    }

    /// Builds the `ffmpeg` command-line arguments used for raw RGBA stdin
    /// encoding into `output_path`.
    #[must_use]
    pub fn build_ffmpeg_args(output_path: &Path, config: &VideoEncoderConfig) -> Vec<String> {
        let gop = config.keyint_frames().max(1);
        let bitrate = config.bitrate_kbps.max(100);
        let mut args = vec![
            "-y".to_string(),
            "-hide_banner".to_string(),
            "-loglevel".to_string(),
            "error".to_string(),
            "-f".to_string(),
            "rawvideo".to_string(),
            "-pixel_format".to_string(),
            "rgba".to_string(),
            "-video_size".to_string(),
            format!("{}x{}", config.width, config.height),
            "-framerate".to_string(),
            format!("{}/{}", config.fps_num, config.fps_den),
            "-i".to_string(),
            "pipe:0".to_string(),
            "-c:v".to_string(),
            "libx264".to_string(),
            "-pix_fmt".to_string(),
            "yuv420p".to_string(),
            "-preset".to_string(),
            "veryfast".to_string(),
            "-b:v".to_string(),
            format!("{bitrate}k"),
            "-g".to_string(),
            gop.to_string(),
        ];

        let ext = output_path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        if matches!(ext.as_deref(), Some("mp4" | "mov")) {
            args.push("-movflags".to_string());
            args.push("+faststart".to_string());
        }

        args.push(output_path.to_string_lossy().into_owned());
        args
    }

    /// Spawns an `ffmpeg` subprocess configured to read raw RGBA8 frames from
    /// `stdin` and encode them to `output_path`.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::InvalidConfig`] if `config` is invalid, or
    /// [`MediaError::Encoder`] if `ffmpeg` cannot be spawned or its `stdin` pipe
    /// cannot be acquired.
    pub fn start(output_path: impl AsRef<Path>, config: &VideoEncoderConfig) -> MediaResult<Self> {
        config.validate()?;
        let output_path = output_path.as_ref().to_path_buf();
        let args = Self::build_ffmpeg_args(&output_path, config);

        let mut child = Command::new("ffmpeg")
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| MediaError::Encoder(format!("failed to spawn ffmpeg: {e}")))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| MediaError::Encoder("failed to open ffmpeg stdin pipe".into()))?;

        Ok(Self {
            child: Some(child),
            stdin: Some(stdin),
            width: config.width,
            height: config.height,
            output_path,
            frames_written: 0,
        })
    }

    /// Writes a single packed RGBA8 frame (`width * height * 4` bytes) to the
    /// `ffmpeg` `stdin` pipe.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::Encoder`] if the buffer length does not match the
    /// configured frame dimensions or if writing to the pipe fails.
    pub fn write_rgba_frame(&mut self, rgba: &[u8]) -> MediaResult<()> {
        let expected = (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|p| p.checked_mul(4))
            .ok_or_else(|| MediaError::InvalidConfig("frame size overflow".into()))?;
        if rgba.len() != expected {
            return Err(MediaError::Encoder(format!(
                "FfmpegCliRecorder expected {expected} RGBA bytes for {}x{}, got {}",
                self.width,
                self.height,
                rgba.len()
            )));
        }

        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| MediaError::Encoder("ffmpeg stdin already closed".into()))?;
        stdin
            .write_all(rgba)
            .map_err(|e| MediaError::Encoder(format!("failed writing frame to ffmpeg: {e}")))?;
        self.frames_written += 1;
        Ok(())
    }

    /// Returns the number of RGBA frames successfully written to `ffmpeg`.
    #[must_use]
    pub fn frames_written(&self) -> u64 {
        self.frames_written
    }

    /// Returns the target recording output file path.
    #[must_use]
    pub fn output_path(&self) -> &Path {
        &self.output_path
    }

    /// Explicitly finalizes the recording by closing `stdin`, waiting for
    /// `ffmpeg` to flush and write container headers, and checking its exit code.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::Encoder`] if `ffmpeg` exits with a non-zero status
    /// or waiting fails.
    pub fn finish(mut self) -> MediaResult<()> {
        // Close stdin first so ffmpeg receives EOF and finalizes the container.
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.flush();
            drop(stdin);
        }

        if let Some(mut child) = self.child.take() {
            let mut stderr_buf = String::new();
            if let Some(mut stderr) = child.stderr.take() {
                let _ = stderr.read_to_string(&mut stderr_buf);
            }
            let status = child
                .wait()
                .map_err(|e| MediaError::Encoder(format!("failed waiting on ffmpeg: {e}")))?;
            if !status.success() {
                return Err(MediaError::Encoder(format!(
                    "ffmpeg exited with {status}: {}",
                    stderr_buf.trim()
                )));
            }
        }
        Ok(())
    }
}

impl Drop for FfmpegCliRecorder {
    fn drop(&mut self) {
        // Always drop stdin before waiting so ffmpeg never deadlocks waiting for EOF.
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.flush();
            drop(stdin);
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::annexb_to_avcc;

    #[test]
    fn config_constructors_and_validation() {
        let vi = VideoInfo::default();
        let vc = VideoEncoderConfig::from_video_info(&vi, VideoCodec::H264, 6_000);
        assert_eq!(vc.width, 1920);
        assert_eq!(vc.height, 1080);
        assert_eq!(vc.fps_num, 60);
        assert_eq!(vc.fps_den, 1);
        assert!(vc.validate().is_ok());

        let bad_vc = VideoEncoderConfig {
            width: 0,
            ..vc.clone()
        };
        assert!(matches!(bad_vc.validate(), Err(MediaError::InvalidConfig(_))));

        let ai = AudioInfo::default();
        let ac = AudioEncoderConfig::from_audio_info(&ai, AudioCodec::PcmS16, 160);
        assert_eq!(ac.sample_rate, 48_000);
        assert_eq!(ac.speakers, SpeakerLayout::Stereo);
        assert!(ac.validate().is_ok());

        let bad_ac = AudioEncoderConfig {
            sample_rate: 0,
            ..ac
        };
        assert!(matches!(bad_ac.validate(), Err(MediaError::InvalidConfig(_))));
    }

    #[test]
    fn mjpeg_encoder_produces_valid_jpeg_keyframes() {
        let cfg = VideoEncoderConfig {
            width: 16,
            height: 16,
            fps_num: 30,
            fps_den: 1,
            bitrate_kbps: 2_000,
            keyint_secs: 2,
            rate_control: RateControl::Cbr,
            codec: VideoCodec::Mjpeg,
        };
        let mut enc = MjpegVideoEncoder::new(cfg, 85).expect("create MJPEG encoder");
        assert_eq!(enc.codec(), VideoCodec::Mjpeg);
        assert!(enc.extra_data().is_empty());
        assert_eq!(enc.quality(), 85);

        let rgba = vec![128u8; 16 * 16 * 4];
        let pkts = enc.encode_rgba(&rgba, 1, 33_333).expect("encode frame");
        assert_eq!(pkts.len(), 1);
        let pkt = &pkts[0];
        assert!(pkt.keyframe);
        assert_eq!(pkt.priority, NalPriority::Highest);
        assert_eq!(pkt.kind, PacketKind::Video);
        assert_eq!(pkt.pts, 1);
        assert_eq!(pkt.dts, 1);
        assert_eq!(pkt.dts_usec, 33_333);
        // Valid JPEG SOI (FF D8) and EOI (FF D9) markers.
        assert!(pkt.data.len() > 4);
        assert_eq!(&pkt.data[..2], &[0xFF, 0xD8]);
        assert_eq!(&pkt.data[pkt.data.len() - 2..], &[0xFF, 0xD9]);

        // Mismatched RGBA size fails cleanly.
        assert!(enc.encode_rgba(&[0u8; 10], 2, 66_666).is_err());

        // Dynamic bitrate update adjusts quality and updates config.
        enc.update_bitrate(500).expect("update bitrate");
        assert_eq!(enc.config().bitrate_kbps, 500);
        assert!(enc.update_bitrate(0).is_err());
        assert!(enc.flush().expect("flush").is_empty());
    }

    #[test]
    fn synthetic_h264_encoder_emits_valid_annexb_and_avcc() {
        let cfg = VideoEncoderConfig {
            width: 320,
            height: 180,
            fps_num: 30,
            fps_den: 1,
            bitrate_kbps: 2_500,
            keyint_secs: 1, // keyframe every 30 frames
            rate_control: RateControl::Cbr,
            codec: VideoCodec::H264,
        };
        let mut enc = SyntheticH264Encoder::new(cfg)
            .expect("create H.264 encoder")
            .with_disposable_interval(2);
        assert_eq!(enc.codec(), VideoCodec::H264);
        assert_eq!(enc.sps_nalu()[0], 0x67);
        assert_eq!(enc.pps_nalu()[0], 0x68);
        assert!(!enc.extra_data().is_empty());

        let avcc_cfg = enc.avcc_extradata();
        assert_eq!(avcc_cfg[0], 1); // configurationVersion
        assert_eq!(avcc_cfg[1], 66); // Baseline profile

        let rgba = vec![42u8; 320 * 180 * 4];

        // Frame 0: IDR keyframe (includes SPS + PPS + IDR).
        let p0 = enc.encode_rgba(&rgba, 0, 0).expect("frame 0");
        assert_eq!(p0.len(), 1);
        assert!(p0[0].keyframe);
        assert_eq!(p0[0].priority, NalPriority::Highest);
        assert_eq!(parse_avc_nal_priority(&p0[0].data), (true, NalPriority::Highest));
        assert!(!annexb_to_avcc(&p0[0].data).is_empty());

        // Frame 1: non-IDR reference P-slice.
        let p1 = enc.encode_rgba(&rgba, 1, 33_333).expect("frame 1");
        assert!(!p1[0].keyframe);
        assert_eq!(p1[0].priority, NalPriority::High);

        // Frame 2: disposable non-reference slice (interval 2).
        let p2 = enc.encode_rgba(&rgba, 2, 66_666).expect("frame 2");
        assert!(!p2[0].keyframe);
        assert_eq!(p2[0].priority, NalPriority::Disposable);

        // Advance to frame 30: next IDR keyframe.
        for f in 3..30 {
            let _ = enc.encode_rgba(&rgba, f, f * 33_333).expect("frame");
        }
        let p30 = enc.encode_rgba(&rgba, 30, 1_000_000).expect("frame 30");
        assert!(p30[0].keyframe);
        assert_eq!(p30[0].priority, NalPriority::Highest);
    }

    #[test]
    fn pcm_s16_audio_encoder_interleaves_and_clamps() {
        let cfg = AudioEncoderConfig {
            sample_rate: 48_000,
            speakers: SpeakerLayout::Stereo,
            bitrate_kbps: 1536,
            codec: AudioCodec::PcmS16,
        };
        let mut enc = PcmS16AudioEncoder::new(cfg)
            .expect("create PCM encoder")
            .with_track_idx(2);
        assert_eq!(enc.codec(), AudioCodec::PcmS16);
        assert!(enc.extra_data().is_empty());

        let left = vec![0.0f32, 1.0, -1.0, 2.5, f32::NAN];
        let right = vec![0.5f32, -0.5, -2.0, 0.0, f32::INFINITY];
        let pkts = enc.encode_planar(&[left, right], 1024, 21_333).expect("encode");
        assert_eq!(pkts.len(), 1);

        let pkt = &pkts[0];
        assert_eq!(pkt.kind, PacketKind::Audio);
        assert_eq!(pkt.track_idx, 2);
        assert_eq!(pkt.pts, 1024);
        assert_eq!(pkt.dts, 1024);
        assert_eq!(pkt.timebase_num, 1);
        assert_eq!(pkt.timebase_den, 48_000);
        assert_eq!(pkt.size(), 5 * 2 * 2);

        let samples: Vec<i16> = pkt
            .data
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(samples[0], 0); // L0 = 0.0
        assert_eq!(samples[1], 16384); // R0 = 0.5
        assert_eq!(samples[2], i16::MAX); // L1 = 1.0
        assert_eq!(samples[3], -16384); // R1 = -0.5
        assert_eq!(samples[4], i16::MIN); // L2 = -1.0
        assert_eq!(samples[5], i16::MIN); // R2 = -2.0 clamped
        assert_eq!(samples[6], i16::MAX); // L3 = 2.5 clamped
        assert_eq!(samples[7], 0); // R3 = 0.0
        assert_eq!(samples[8], 0); // L4 = NaN -> 0
        assert_eq!(samples[9], 0); // R4 = Inf -> 0

        // Empty planes produce no packet.
        assert!(enc.encode_planar(&[vec![], vec![]], 0, 0).expect("empty").is_empty());
        // Wrong channel count or mismatched plane lengths fail cleanly.
        assert!(enc.encode_planar(&[vec![0.0]], 0, 0).is_err());
        assert!(enc.encode_planar(&[vec![0.0], vec![0.0, 0.0]], 0, 0).is_err());
        assert!(enc.flush().expect("flush").is_empty());
    }

    #[test]
    fn ffmpeg_cli_args_and_availability_check() {
        let cfg = VideoEncoderConfig {
            width: 1280,
            height: 720,
            fps_num: 60,
            fps_den: 1,
            bitrate_kbps: 4_500,
            keyint_secs: 2,
            rate_control: RateControl::Cbr,
            codec: VideoCodec::H264,
        };

        let mp4_args = FfmpegCliRecorder::build_ffmpeg_args(Path::new("out.mp4"), &cfg);
        assert!(mp4_args.contains(&"1280x720".to_string()));
        assert!(mp4_args.contains(&"60/1".to_string()));
        assert!(mp4_args.contains(&"4500k".to_string()));
        assert!(mp4_args.contains(&"120".to_string()));
        assert!(mp4_args.contains(&"+faststart".to_string()));

        let mkv_args = FfmpegCliRecorder::build_ffmpeg_args(Path::new("out.mkv"), &cfg);
        assert!(!mkv_args.contains(&"+faststart".to_string()));

        // Availability helper should never panic regardless of whether ffmpeg is installed.
        let _ = is_ffmpeg_available();
        let _ = FfmpegCliRecorder::is_ffmpeg_available();
    }
}
