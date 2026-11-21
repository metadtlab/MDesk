use super::*;
use crate::{
    aom::AomEncoderConfig,
    codec::{Decoder, Encoder, EncodingUpdate},
    CodecFormat, ImageFormat, ImageTexture, VpxEncoderConfig, VpxVideoCodecId,
};
use hbb_common::{
    message_proto::{supported_decoding::PreferCodec, video_frame, SupportedDecoding},
    protobuf::Message,
};

static NEGOTIATION: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn rejects_invalid_headers_lengths_and_dimensions() {
    for bytes in [&[][..], &[0; 7], &[0; 8], &[255; 8]] {
        assert!(packet_size(bytes).is_err());
    }
    let mut header = Vec::from((1u32 << 31 | 95 << 14 | 127).to_le_bytes());
    header.extend(1u32.to_le_bytes());
    assert!(packet_size(&header).is_err()); // Missing declared block
    header.extend([1, 0, 0, 0, 0, 0, 0, 0]);
    assert!(packet_size(&header).is_err()); // Zero-length block
}

#[test]
fn old_viewer_and_failed_pyrowave_use_vp9() {
    let _guard = NEGOTIATION.lock().unwrap();
    let id = -739;
    let mut caps = SupportedDecoding::new();
    caps.ability_vp9 = 1;
    caps.ability_pyrowave = 1;
    caps.prefer = PreferCodec::PyroWave.into();
    disable();
    Encoder::update(EncodingUpdate::Update(id, caps));
    assert_eq!(Encoder::negotiated_codec(), CodecFormat::VP9);
    Encoder::update(EncodingUpdate::NewOnlyVP9(id - 1));
    assert_eq!(Encoder::negotiated_codec(), CodecFormat::VP9);
    Encoder::update(EncodingUpdate::Remove(id));
    Encoder::update(EncodingUpdate::Remove(id - 1));
}

fn roundtrip(cfg: EncoderCfg, format: CodecFormat) -> ResultType<()> {
    let mut encoder = Encoder::new(cfg, false)?;
    let layout = encoder.yuvfmt();
    let mut yuv = vec![128u8; layout.h * layout.stride[0] * 2];
    let mut decoder = Decoder::new(format, None);
    assert!(decoder.valid());
    for pts in [0, 33, 66] {
        for row in 0..layout.h {
            let y = &mut yuv[row * layout.stride[0]..][..layout.w];
            for (x, pixel) in y.iter_mut().enumerate() {
                *pixel = if (x + pts as usize) / 16 % 2 == 0 {
                    64
                } else {
                    180
                };
            }
        }
        let original = encoder.encode_to_message(EncodeInput::YUV(&yuv), pts)?;
        let frame = VideoFrame::parse_from_bytes(&original.write_to_bytes()?)?;
        assert_eq!(CodecFormat::from(&frame), format);
        let wire = frame.union.unwrap();
        let mut rgb = ImageRgb::new(ImageFormat::ARGB, 4);
        if let video_frame::Union::Pyrowaves(f) = &wire {
            assert!(f.frames[0].key && f.frames[0].pts == pts);
            let data = &f.frames[0].data;
            let mut damaged = f.clone();
            damaged.frames[0].data = data.slice(..data.len() - 4);
            assert!(decoder
                .handle_video_frame(
                    &video_frame::Union::Pyrowaves(damaged),
                    &mut rgb,
                    &mut ImageTexture::default(),
                    &mut true,
                    &mut None
                )
                .is_err());
        }
        assert!(decoder.handle_video_frame(
            &wire,
            &mut rgb,
            &mut ImageTexture::default(),
            &mut true,
            &mut None
        )?);
        assert_eq!((rgb.w, rgb.h), (layout.w, layout.h));
        assert!(rgb.raw.chunks_exact(4).any(|c| c[0] < 95));
        assert!(rgb.raw.chunks_exact(4).any(|c| c[0] > 140));
    }
    Ok(())
}

#[test]
fn av1_and_vp9_wire_roundtrips() -> ResultType<()> {
    roundtrip(
        EncoderCfg::VPX(VpxEncoderConfig {
            width: 128,
            height: 96,
            quality: 1.0,
            codec: VpxVideoCodecId::VP9,
            keyframe_interval: Some(30),
        }),
        CodecFormat::VP9,
    )?;
    roundtrip(
        EncoderCfg::AOM(AomEncoderConfig {
            width: 128,
            height: 96,
            quality: 1.0,
            keyframe_interval: Some(30),
        }),
        CodecFormat::AV1,
    )
}

#[test]
#[ignore = "requires the bundled PyroWave DLL beside the test binary and a Vulkan GPU"]
fn vulkan_wire_roundtrip() -> ResultType<()> {
    use crate::hwcodec::HwCodecConfig;
    let _guard = NEGOTIATION.lock().unwrap();
    probe()?;
    struct Restore(Option<HwCodecConfig>);
    impl Drop for Restore {
        fn drop(&mut self) {
            set_recording("test-monitor", false);
            for id in [-741, -742] {
                Encoder::update(EncodingUpdate::Remove(id));
            }
            HwCodecConfig::swap_test_config(self.0.take());
        }
    }
    let _restore = Restore(HwCodecConfig::swap_test_config(Some(HwCodecConfig {
        pyrowave: true,
        ..Default::default()
    })));
    let caps = SupportedDecoding {
        ability_pyrowave: 1,
        ability_vp9: 1,
        prefer: PreferCodec::PyroWave.into(),
        ..Default::default()
    };
    Encoder::update(EncodingUpdate::Update(-741, caps));
    assert_eq!(Encoder::negotiated_codec(), CodecFormat::PyroWave);
    Encoder::update(EncodingUpdate::NewOnlyVP9(-742));
    assert_eq!(Encoder::negotiated_codec(), CodecFormat::VP9);
    Encoder::update(EncodingUpdate::Remove(-742));
    set_recording("test-monitor", true);
    Encoder::update(EncodingUpdate::Check);
    assert_eq!(Encoder::negotiated_codec(), CodecFormat::VP9);
    set_recording("test-monitor", false);
    Encoder::update(EncodingUpdate::Check);
    assert_eq!(Encoder::negotiated_codec(), CodecFormat::PyroWave);
    for (width, height) in [(128, 96), (1920, 1080)] {
        roundtrip(
            EncoderCfg::PyroWave {
                width,
                height,
                quality: 1.5,
            },
            CodecFormat::PyroWave,
        )?;
    }
    Ok(())
}

#[test]
#[ignore = "hardware inventory; use --nocapture on both AV1 and VP9-only hosts"]
fn nvenc_inventory() {
    println!(
        "Verified NVENC AV1 adapters: {:?}",
        super::super::nvenc_av1::probe_adapters()
    );
}
