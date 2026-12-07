//! Built-in streaming service definitions, ingest server lists, and encoder
//! recommendation presets.
//!
//! [`ServiceRegistry`] ships pre-populated profiles for major live streaming
//! platforms (Twitch, YouTube, Kick, Facebook Live, Restream.io) as well as
//! custom RTMP and WHIP endpoints, along with bitrate clamping helpers.

use serde::{Deserialize, Serialize};

use crate::packet::{AudioCodec, VideoCodec};

/// Network transport protocol used by a [`StreamingService`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StreamProtocol {
    /// Unencrypted Real-Time Messaging Protocol (`rtmp://`).
    Rtmp,
    /// TLS-encrypted Real-Time Messaging Protocol (`rtmps://`).
    Rtmps,
    /// Secure Reliable Transport (`srt://`).
    Srt,
    /// Reliable Internet Stream Transport (`rist://`).
    Rist,
    /// WebRTC-HTTP Ingestion Protocol (`https://`).
    Whip,
}

/// A named ingest server endpoint for a streaming service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceServer {
    /// Human-readable server or region label (e.g. `"Auto (Recommended)"`).
    pub name: String,
    /// Base ingest URL excluding the user's private stream key.
    pub url: String,
}

/// Recommended and maximum encoder parameters published by a streaming service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceRecommendations {
    /// Recommended keyframe interval in seconds (typically `2`).
    pub keyint_secs: u32,
    /// Maximum supported video bitrate in kilobits per second.
    pub max_video_bitrate_kbps: u32,
    /// Maximum supported audio bitrate in kilobits per second.
    pub max_audio_bitrate_kbps: u32,
    /// Video codecs accepted by the service's ingest pipeline.
    pub supported_video_codecs: Vec<VideoCodec>,
    /// Audio codecs accepted by the service's ingest pipeline.
    pub supported_audio_codecs: Vec<AudioCodec>,
    /// Optional upper frame-rate limit in frames per second (`None` if unrestricted).
    pub max_fps: Option<u32>,
}

/// Configuration profile describing a live streaming destination.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamingService {
    /// Unique display name of the streaming service.
    pub name: String,
    /// Primary transport protocol used by the service's ingest servers.
    pub protocol: StreamProtocol,
    /// Available ingest server endpoints in preference order.
    pub servers: Vec<ServiceServer>,
    /// Recommended and maximum encoder constraints for this service.
    pub recommended: ServiceRecommendations,
}

/// Registry of built-in and user-registered [`StreamingService`] definitions.
#[derive(Clone, Debug)]
pub struct ServiceRegistry {
    services: Vec<StreamingService>,
}

impl Default for ServiceRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ServiceRegistry {
    /// Creates a new registry pre-populated with standard streaming platforms
    /// and custom RTMP/WHIP templates.
    #[must_use]
    pub fn new() -> Self {
        Self {
            services: vec![
                StreamingService {
                    name: "Twitch".to_string(),
                    protocol: StreamProtocol::Rtmp,
                    servers: vec![
                        ServiceServer {
                            name: "Auto (Recommended)".to_string(),
                            url: "rtmp://ingest.global-contribute.live-video.net/app".to_string(),
                        },
                        ServiceServer {
                            name: "US East: Ashburn, VA".to_string(),
                            url: "rtmp://iad05.contribute.live-video.net/app".to_string(),
                        },
                        ServiceServer {
                            name: "US West: Los Angeles, CA".to_string(),
                            url: "rtmp://lax01.contribute.live-video.net/app".to_string(),
                        },
                        ServiceServer {
                            name: "EU: Frankfurt, DE".to_string(),
                            url: "rtmp://fra05.contribute.live-video.net/app".to_string(),
                        },
                    ],
                    recommended: ServiceRecommendations {
                        keyint_secs: 2,
                        max_video_bitrate_kbps: 6_000,
                        max_audio_bitrate_kbps: 320,
                        supported_video_codecs: vec![
                            VideoCodec::H264,
                            VideoCodec::Hevc,
                            VideoCodec::Av1,
                        ],
                        supported_audio_codecs: vec![AudioCodec::Aac],
                        max_fps: Some(60),
                    },
                },
                StreamingService {
                    name: "YouTube - RTMPS".to_string(),
                    protocol: StreamProtocol::Rtmps,
                    servers: vec![
                        ServiceServer {
                            name: "Primary YouTube Ingest Server".to_string(),
                            url: "rtmps://a.rtmps.youtube.com:443/live2".to_string(),
                        },
                        ServiceServer {
                            name: "Backup YouTube Ingest Server".to_string(),
                            url: "rtmps://b.rtmps.youtube.com:443/live2?backup=1".to_string(),
                        },
                    ],
                    recommended: ServiceRecommendations {
                        keyint_secs: 2,
                        max_video_bitrate_kbps: 51_000,
                        max_audio_bitrate_kbps: 384,
                        supported_video_codecs: vec![
                            VideoCodec::H264,
                            VideoCodec::Hevc,
                            VideoCodec::Av1,
                        ],
                        supported_audio_codecs: vec![AudioCodec::Aac],
                        max_fps: Some(60),
                    },
                },
                StreamingService {
                    name: "Kick".to_string(),
                    protocol: StreamProtocol::Rtmps,
                    servers: vec![ServiceServer {
                        name: "Global Ingest".to_string(),
                        url: "rtmps://fa723fc1b171.global-contribute.live-video.net:443/app"
                            .to_string(),
                    }],
                    recommended: ServiceRecommendations {
                        keyint_secs: 2,
                        max_video_bitrate_kbps: 8_000,
                        max_audio_bitrate_kbps: 320,
                        supported_video_codecs: vec![VideoCodec::H264],
                        supported_audio_codecs: vec![AudioCodec::Aac],
                        max_fps: Some(60),
                    },
                },
                StreamingService {
                    name: "Facebook Live".to_string(),
                    protocol: StreamProtocol::Rtmps,
                    servers: vec![ServiceServer {
                        name: "Default".to_string(),
                        url: "rtmps://live-api-s.facebook.com:443/rtmp/".to_string(),
                    }],
                    recommended: ServiceRecommendations {
                        keyint_secs: 2,
                        max_video_bitrate_kbps: 9_000,
                        max_audio_bitrate_kbps: 256,
                        supported_video_codecs: vec![VideoCodec::H264],
                        supported_audio_codecs: vec![AudioCodec::Aac],
                        max_fps: Some(60),
                    },
                },
                StreamingService {
                    name: "Restream.io".to_string(),
                    protocol: StreamProtocol::Rtmp,
                    servers: vec![
                        ServiceServer {
                            name: "Autodetect".to_string(),
                            url: "rtmp://live.restream.io/live".to_string(),
                        },
                        ServiceServer {
                            name: "US East (New York)".to_string(),
                            url: "rtmp://nyc.restream.io/live".to_string(),
                        },
                        ServiceServer {
                            name: "EU West (London)".to_string(),
                            url: "rtmp://lon.restream.io/live".to_string(),
                        },
                    ],
                    recommended: ServiceRecommendations {
                        keyint_secs: 2,
                        max_video_bitrate_kbps: 15_000,
                        max_audio_bitrate_kbps: 320,
                        supported_video_codecs: vec![VideoCodec::H264, VideoCodec::Hevc],
                        supported_audio_codecs: vec![AudioCodec::Aac],
                        max_fps: Some(60),
                    },
                },
                StreamingService {
                    name: "Custom RTMP".to_string(),
                    protocol: StreamProtocol::Rtmp,
                    servers: vec![ServiceServer {
                        name: "Custom".to_string(),
                        url: "rtmp://localhost/live".to_string(),
                    }],
                    recommended: ServiceRecommendations {
                        keyint_secs: 2,
                        max_video_bitrate_kbps: 50_000,
                        max_audio_bitrate_kbps: 320,
                        supported_video_codecs: vec![
                            VideoCodec::H264,
                            VideoCodec::Hevc,
                            VideoCodec::Av1,
                        ],
                        supported_audio_codecs: vec![AudioCodec::Aac, AudioCodec::Opus],
                        max_fps: None,
                    },
                },
                StreamingService {
                    name: "Custom WHIP".to_string(),
                    protocol: StreamProtocol::Whip,
                    servers: vec![ServiceServer {
                        name: "Custom".to_string(),
                        url: "https://localhost/whip".to_string(),
                    }],
                    recommended: ServiceRecommendations {
                        keyint_secs: 2,
                        max_video_bitrate_kbps: 20_000,
                        max_audio_bitrate_kbps: 256,
                        supported_video_codecs: vec![VideoCodec::H264, VideoCodec::Av1],
                        supported_audio_codecs: vec![AudioCodec::Opus],
                        max_fps: None,
                    },
                },
            ],
        }
    }

    /// Returns a slice of all registered streaming services.
    #[must_use]
    pub fn all(&self) -> &[StreamingService] {
        &self.services
    }

    /// Looks up a streaming service by name (case-insensitive ASCII comparison).
    #[must_use]
    pub fn find(&self, name: &str) -> Option<&StreamingService> {
        self.services
            .iter()
            .find(|service| service.name.eq_ignore_ascii_case(name))
    }

    /// Adds a custom streaming service definition to the registry.
    pub fn register(&mut self, service: StreamingService) {
        self.services.push(service);
    }

    /// Clamps requested `(video_kbps, audio_kbps)` bitrates to the maximums
    /// permitted by `service.recommended`.
    ///
    /// A configured limit of `0` is treated as unconstrained for that stream.
    #[must_use]
    pub fn apply_bitrate_limits(
        service: &StreamingService,
        video_kbps: u32,
        audio_kbps: u32,
    ) -> (u32, u32) {
        let clamped_video = if service.recommended.max_video_bitrate_kbps > 0 {
            video_kbps.min(service.recommended.max_video_bitrate_kbps)
        } else {
            video_kbps
        };
        let clamped_audio = if service.recommended.max_audio_bitrate_kbps > 0 {
            audio_kbps.min(service.recommended.max_audio_bitrate_kbps)
        } else {
            audio_kbps
        };
        (clamped_video, clamped_audio)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_contains_all_builtin_services() {
        let reg = ServiceRegistry::new();
        let expected = [
            ("Twitch", StreamProtocol::Rtmp),
            ("YouTube - RTMPS", StreamProtocol::Rtmps),
            ("Kick", StreamProtocol::Rtmps),
            ("Facebook Live", StreamProtocol::Rtmps),
            ("Restream.io", StreamProtocol::Rtmp),
            ("Custom RTMP", StreamProtocol::Rtmp),
            ("Custom WHIP", StreamProtocol::Whip),
        ];

        assert_eq!(reg.all().len(), expected.len());
        for (name, protocol) in expected {
            let svc = reg.find(name).unwrap_or_else(|| panic!("missing {name}"));
            assert_eq!(svc.protocol, protocol);
            assert!(!svc.servers.is_empty());
            assert!(!svc.recommended.supported_video_codecs.is_empty());
            assert!(!svc.recommended.supported_audio_codecs.is_empty());
        }
    }

    #[test]
    fn find_is_case_insensitive_and_handles_missing() {
        let reg = ServiceRegistry::default();
        assert_eq!(reg.find("twitch").map(|s| s.name.as_str()), Some("Twitch"));
        assert_eq!(
            reg.find("YOUTUBE - RTMPS").map(|s| s.name.as_str()),
            Some("YouTube - RTMPS")
        );
        assert!(reg.find("NonExistentService").is_none());
    }

    #[test]
    fn apply_bitrate_limits_clamps_correctly() {
        let reg = ServiceRegistry::new();
        let twitch = reg.find("Twitch").expect("Twitch preset");

        // Excess values are clamped to service limits.
        assert_eq!(
            ServiceRegistry::apply_bitrate_limits(twitch, 20_000, 512),
            (6_000, 320)
        );
        // Values below limits pass through untouched.
        assert_eq!(
            ServiceRegistry::apply_bitrate_limits(twitch, 4_500, 160),
            (4_500, 160)
        );

        // Zero limit means unconstrained.
        let mut unlimited = twitch.clone();
        unlimited.recommended.max_video_bitrate_kbps = 0;
        unlimited.recommended.max_audio_bitrate_kbps = 0;
        assert_eq!(
            ServiceRegistry::apply_bitrate_limits(&unlimited, 100_000, 1_024),
            (100_000, 1_024)
        );
    }

    #[test]
    fn service_serde_roundtrip() {
        let reg = ServiceRegistry::new();
        let yt = reg.find("YouTube - RTMPS").expect("YouTube preset");
        let json = serde_json::to_string(yt).expect("serialize");
        let back: StreamingService = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(&back, yt);
    }
}
