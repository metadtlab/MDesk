//! Office presets keep text detail without requiring a GPU or slower searches.
use crate::CodecFormat;

pub const BR_BEST: f32 = if cfg!(any(target_os = "android", target_os = "ios")) {
    1.5
} else {
    2.0
};
pub const BR_BALANCED: f32 = if cfg!(any(target_os = "android", target_os = "ios")) {
    0.67
} else {
    1.5
};
pub const BR_SPEED: f32 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Quality {
    Best,
    Balanced,
    Low,
    Custom(f32),
}

impl Default for Quality {
    fn default() -> Self {
        Self::Balanced
    }
}

impl Quality {
    pub fn is_custom(&self) -> bool {
        matches!(self, Self::Custom(_))
    }

    pub fn protect_text(&self) -> bool {
        !cfg!(any(target_os = "android", target_os = "ios"))
            && matches!(self, Self::Balanced | Self::Best)
    }

    pub fn ratio(&self) -> f32 {
        match self {
            Self::Best => BR_BEST,
            Self::Balanced => BR_BALANCED,
            Self::Low => BR_SPEED,
            Self::Custom(v) => *v,
        }
    }
}

pub struct AutoCodecCapabilities {
    pub desktop: bool,
    /// Windows Auto requires a verified texture encoder. Other platforms
    /// retain their existing policy.
    pub windows_gpu_av1: Option<bool>,
    pub vp8: bool,
    pub av1: bool,
    pub h264: bool,
    pub h265: bool,
    pub low_memory: bool,
    pub prefer_i444: bool,
}

/// Explicit codec preferences are resolved by the caller, outside Auto.
pub fn auto_codec(caps: AutoCodecCapabilities) -> CodecFormat {
    if let Some(verified) = caps.windows_gpu_av1 {
        return if verified && caps.av1 && !caps.prefer_i444 {
            CodecFormat::AV1
        } else {
            CodecFormat::VP9
        };
    }
    if !caps.desktop {
        if caps.h265 {
            return CodecFormat::H265;
        }
        if caps.h264 {
            return CodecFormat::H264;
        }
    }
    // Retain the lightweight fallback on <=4GB hosts, unless true color was
    // requested. VP8 cannot satisfy that request. VP9 is the protocol baseline.
    if caps.vp8 && caps.low_memory && !caps.prefer_i444 {
        return CodecFormat::VP8;
    }
    if !caps.desktop && caps.av1 {
        CodecFormat::AV1
    } else {
        CodecFormat::VP9
    }
}

/// Keep the real-time CPU preset unchanged; spend bits on edges instead of
/// forcing a nonzero quantizer even when the frame would fit in the budget.
pub fn vpx_quantizers(ratio: f32) -> (u32, u32) {
    let t = ((ratio * 100.0) as u32).min(200) as f32 / 200.0;
    let min = ((1.0 - t) * 36.0).round() as u32;
    let max = ((1.0 - t) * 56.0 + t * 37.0).round() as u32;
    if !cfg!(any(target_os = "android", target_os = "ios")) && ratio >= BR_BALANCED {
        (0, max.min(if ratio >= BR_BEST { 36 } else { 40 }))
    } else {
        (min.min(36), max.clamp(37, 56))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capabilities() -> AutoCodecCapabilities {
        AutoCodecCapabilities {
            desktop: true,
            windows_gpu_av1: None,
            vp8: true,
            av1: true,
            h264: true,
            h265: true,
            low_memory: false,
            prefer_i444: false,
        }
    }

    #[test]
    fn windows_auto_requires_verified_gpu_compatible_peers_and_420() {
        for verified in [false, true] {
            for av1 in [false, true] {
                for prefer_i444 in [false, true] {
                    let caps = AutoCodecCapabilities {
                        windows_gpu_av1: Some(verified),
                        av1,
                        prefer_i444,
                        low_memory: true,
                        ..capabilities()
                    };
                    let expected = if verified && av1 && !prefer_i444 {
                        CodecFormat::AV1
                    } else {
                        CodecFormat::VP9
                    };
                    assert_eq!(auto_codec(caps), expected);
                }
            }
        }
    }

    #[test]
    fn desktop_auto_is_not_changed_by_gpu_availability() {
        assert_eq!(auto_codec(capabilities()), CodecFormat::VP9);
        let mut caps = capabilities();
        caps.h264 = false;
        caps.h265 = false;
        caps.av1 = false;
        assert_eq!(auto_codec(caps), CodecFormat::VP9);
    }

    #[test]
    fn low_memory_fallback_respects_true_color_and_peer_support() {
        let mut caps = capabilities();
        caps.low_memory = true;
        assert_eq!(auto_codec(caps), CodecFormat::VP8);
        let mut caps = capabilities();
        caps.low_memory = true;
        caps.prefer_i444 = true;
        assert_eq!(auto_codec(caps), CodecFormat::VP9);
        let mut caps = capabilities();
        caps.low_memory = true;
        caps.vp8 = false;
        assert_eq!(auto_codec(caps), CodecFormat::VP9);
    }

    #[test]
    fn mobile_auto_retains_hardware_priority() {
        let mut caps = capabilities();
        caps.desktop = false;
        assert_eq!(auto_codec(caps), CodecFormat::H265);
        let mut caps = capabilities();
        caps.desktop = false;
        caps.h265 = false;
        assert_eq!(auto_codec(caps), CodecFormat::H264);
    }

    #[test]
    fn desktop_text_presets_allow_sharp_edges_with_bounded_quantization() {
        if cfg!(any(target_os = "android", target_os = "ios")) {
            return;
        }
        assert_eq!(vpx_quantizers(BR_BALANCED), (0, 40));
        assert_eq!(vpx_quantizers(BR_BEST), (0, 36));
        assert!(Quality::Balanced.protect_text());
        assert!(!Quality::Low.protect_text());
        assert!(!Quality::Custom(1.0).protect_text());
        assert!(BR_BEST > BR_BALANCED && BR_BALANCED > BR_SPEED);
    }

    #[test]
    fn low_bandwidth_retains_compression_escape() {
        assert_eq!(vpx_quantizers(0.5), (27, 51));
        for ratio in [0.0, 0.1, 0.5, 1.0, 1.5, 2.0, 40.0] {
            let (min, max) = vpx_quantizers(ratio);
            assert!(min <= max && max <= 63);
        }
    }
}
