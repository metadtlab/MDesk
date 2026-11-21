use super::*;
use hbb_common::{message_proto::VideoFrame, protobuf::Message};

fn grid(w: usize, h: usize) -> Vec<u8> {
    (0..h)
        .flat_map(|y| {
            (0..w).flat_map(move |x| {
                [
                    (x % 251) as u8,
                    (y % 251) as u8,
                    ((x + y / 251) % 251) as u8,
                    255,
                ]
            })
        })
        .collect()
}

fn on_wire(frame: &DesktopRegionFrame) -> DesktopRegionFrame {
    let mut envelope = VideoFrame::new();
    envelope.set_desktop_regions(frame.clone());
    VideoFrame::parse_from_bytes(&envelope.write_to_bytes().unwrap())
        .unwrap()
        .take_desktop_regions()
}

#[test]
fn cell_edit_under_full_invalidation_and_idle() {
    let (w, h) = (1920, 1080);
    let stride = w * 4 + 32;
    let mut pixels = vec![0; stride * h];
    let mut sender = RegionSender::default();
    let mut viewer = RegionDecoder::default();
    let initial = sender.encode(w, h, stride, &pixels, None).unwrap().unwrap();
    viewer.apply(&on_wire(&initial)).unwrap();
    assert!(initial.snapshot);
    let cell = rect(520, 260, 14, 9);
    for row in rows(&cell, stride) {
        pixels[row].fill(111);
    }
    let damage = Damage {
        dirty: vec![rect(0, 0, w, h)],
        ..Default::default()
    };
    let edit = sender
        .encode(w, h, stride, &pixels, Some(&damage))
        .unwrap()
        .unwrap();
    assert!(!edit.snapshot);
    assert_eq!(edit.patches, [cell]);
    assert!(edit.moves.is_empty());
    viewer.apply(&on_wire(&edit)).unwrap();
    for (a, b) in viewer
        .pixels
        .chunks_exact(w * 4)
        .zip(pixels.chunks_exact(stride))
    {
        assert_eq!(a, &b[..w * 4]);
    }
    assert!(sender
        .encode(w, h, stride, &pixels, None)
        .unwrap()
        .is_none());
}

#[test]
fn scroll_reuses_rows_with_native_moves_or_only_repaint_metadata() {
    let (w, h, lines) = (320, 240, 17);
    let original = grid(w, h);
    let mut next = original.clone();
    next.copy_within(lines * w * 4.., 0);
    next[(h - lines) * w * 4..].fill(227);
    let mv = DesktopMove {
        destination: Some(rect(0, 0, w, h - lines)).into(),
        source_y: lines as _,
        ..Default::default()
    };
    let strip = rect(0, h - lines, w, lines);
    let native = Damage {
        moves: vec![mv.clone()],
        dirty: vec![strip.clone()],
    };
    let repaint = Damage {
        moves: vec![],
        dirty: vec![rect(0, 0, w, h)],
    };
    for metadata in [Some(&native), Some(&repaint), None] {
        let mut sender = RegionSender::default();
        let mut viewer = RegionDecoder::default();
        let baseline = sender
            .encode(w, h, w * 4, &original, None)
            .unwrap()
            .unwrap();
        viewer.apply(&baseline).unwrap();
        let frame = sender
            .encode(w, h, w * 4, &next, metadata)
            .unwrap()
            .unwrap();
        assert!(!frame.snapshot);
        assert_eq!(frame.moves, [mv.clone()]);
        assert_eq!(
            frame.patches.iter().map(length).sum::<usize>(),
            length(&strip)
        );
        viewer.apply(&on_wire(&frame)).unwrap();
        assert_eq!(viewer.pixels, next);
    }
}

#[test]
fn simultaneous_overlapping_moves_read_previous_frame_and_need_no_pixels() {
    let (w, h) = (16, 10);
    let pixels = grid(w, h);
    let mut expected = pixels.clone();
    expected.rotate_left(w * 5 * 4);
    let mut sender = RegionSender::default();
    let mut viewer = RegionDecoder::default();
    viewer
        .apply(&sender.encode(w, h, w * 4, &pixels, None).unwrap().unwrap())
        .unwrap();
    let damage = Damage {
        moves: vec![
            DesktopMove {
                destination: Some(rect(0, 0, w, 5)).into(),
                source_y: 5,
                ..Default::default()
            },
            DesktopMove {
                destination: Some(rect(0, 5, w, 5)).into(),
                ..Default::default()
            },
        ],
        dirty: vec![],
    };
    let frame = sender
        .encode(w, h, w * 4, &expected, Some(&damage))
        .unwrap()
        .unwrap();
    assert!(frame.patches.is_empty() && frame.pixels.is_empty());
    viewer.apply(&on_wire(&frame)).unwrap();
    assert_eq!(viewer.pixels, expected);
}

#[test]
fn overlapping_viewport_scroll_preserves_surrounding_cells() {
    let (w, h) = (48, 40);
    let original = grid(w, h);
    for (sx, sy, dx, dy) in [(4, 4, 6, 6), (6, 6, 4, 4), (4, 4, 6, 4)] {
        let destination = rect(dx, dy, 30, 22);
        let movement = DesktopMove {
            destination: Some(destination.clone()).into(),
            source_x: sx as _,
            source_y: sy as _,
            ..Default::default()
        };
        let mut expected = original.clone();
        for (dst, src) in rows(&destination, w * 4).zip(rows(&rect(sx, sy, 30, 22), w * 4)) {
            expected[dst].copy_from_slice(&original[src]);
        }
        let mut actual = original.clone();
        apply_moves(&mut actual, w * 4, &[movement]);
        assert_eq!(actual, expected);
    }
}

#[test]
fn invalid_frames_leave_baseline_intact_and_new_snapshot_recovers() {
    let (w, h) = (16, 10);
    let mut sender = RegionSender::default();
    let mut viewer = RegionDecoder::default();
    let mut pixels = grid(w, h);
    let first = sender.encode(w, h, w * 4, &pixels, None).unwrap().unwrap();
    viewer.apply(&first).unwrap();
    pixels[8] = 123;
    let edit = sender.encode(w, h, w * 4, &pixels, None).unwrap().unwrap();
    let mut bad_frames = Vec::new();
    let mut gap = edit.clone();
    gap.sequence += 1;
    bad_frames.push(gap);
    let mut foreign = edit.clone();
    foreign.stream_id += 1;
    bad_frames.push(foreign);
    let mut bounds = edit.clone();
    bounds.patches[0].x = u32::MAX;
    bad_frames.push(bounds);
    let mut payload = edit.clone();
    payload.pixels = vec![0, 0].into();
    bad_frames.push(payload);
    let mut size = edit.clone();
    size.height = u32::MAX;
    bad_frames.push(size);
    let mut bad_move = edit.clone();
    bad_move.moves.push(DesktopMove {
        destination: Some(rect(0, 0, 2, 2)).into(),
        source_x: u32::MAX,
        ..Default::default()
    });
    bad_frames.push(bad_move);
    let mut too_many = edit.clone();
    too_many.patches = vec![rect(0, 0, 1, 1); MAX_RECTS + 1];
    bad_frames.push(too_many);
    let mut wrong_len = edit.clone();
    wrong_len.pixels = compress::compress_file(&[1; 64]).into();
    bad_frames.push(wrong_len);
    let baseline = viewer.pixels.clone();
    for bad in bad_frames {
        assert!(viewer.apply(&bad).is_err());
        assert_eq!(viewer.pixels, baseline);
        assert_eq!(viewer.sequence, first.sequence);
    }
    viewer.apply(&edit).unwrap();
    assert_eq!(viewer.pixels, pixels);
    let resized = sender.encode(h, w, h * 4, &pixels, None).unwrap().unwrap();
    assert!(resized.snapshot);
    viewer.apply(&resized).unwrap();
    assert_eq!(viewer.size, (h, w));
}

#[test]
fn renders_opaque_colors_after_viewer_buffer_swap() {
    let mut src = vec![1, 2, 3, 0, 4, 5, 6, 0];
    for (fmt, expected) in [
        (ImageFormat::Raw, vec![3, 2, 1, 6, 5, 4]),
        (ImageFormat::ARGB, vec![1, 2, 3, 255, 4, 5, 6, 255]),
        (ImageFormat::ABGR, vec![3, 2, 1, 255, 6, 5, 4, 255]),
    ] {
        src[4] = 4;
        let mut viewer = RegionDecoder::default();
        let mut sender = RegionSender::default();
        let mut rgb = ImageRgb::new(fmt, 16);
        let frame = sender.encode(2, 1, 8, &src, None).unwrap().unwrap();
        viewer.render(&frame, &mut rgb).unwrap();
        assert_eq!(&rgb.raw[..expected.len()], expected);
        assert_eq!(rgb.raw.len(), 16);
        std::mem::take(&mut rgb.raw);
        src[4] = 9;
        let delta = sender.encode(2, 1, 8, &src, None).unwrap().unwrap();
        viewer.render(&delta, &mut rgb).unwrap();
        assert_eq!(&rgb.raw[..3], &expected[..3]);
        assert_eq!(viewer.pixels, src);
    }
}

#[cfg(windows)]
#[test]
#[ignore = "requires an active DXGI desktop"]
fn live_dxgi_capture_matches_viewer_pixels() {
    use crate::{
        codec::{Decoder, Encoder, EncoderCfg},
        Capturer, CodecFormat, Display, EncodeInput, Frame, ImageTexture, TraitCapturer,
        TraitPixelBuffer,
    };
    use std::time::{Duration, Instant};
    use winapi::um::{
        winbase::SetThreadExecutionState,
        winnt::{ES_CONTINUOUS, ES_DISPLAY_REQUIRED},
    };
    use winapi::{shared::windef::HWND, um::winuser::*};
    // A real remote session holds a display wake lock. Without it a sleeping
    // monitor can expose a duplication object while producing no presents.
    struct DisplayWakeLock(u32);
    impl Drop for DisplayWakeLock {
        fn drop(&mut self) {
            unsafe {
                SetThreadExecutionState(self.0);
            }
        }
    }
    let previous = unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED) };
    assert_ne!(previous, 0);
    let _wake = DisplayWakeLock(previous);
    struct TestWindow(HWND);
    impl Drop for TestWindow {
        fn drop(&mut self) {
            unsafe {
                DestroyWindow(self.0);
            }
        }
    }
    let (mut capture, (x, y)) = Display::all()
        .unwrap()
        .into_iter()
        .filter_map(|d| {
            let origin = d.origin();
            Capturer::new(d).ok().map(|capture| (capture, origin))
        })
        .find(|(c, _)| c.supports_desktop_regions() && supported_size(c.width(), c.height()))
        .expect("a supported DXGI display");
    capture.set_desktop_regions(true);
    // After checking the startup image, create repeatable damage without
    // moving the user's pointer or taking focus from another application.
    let class: Vec<u16> = "STATIC".encode_utf16().chain(Some(0)).collect();
    let window = TestWindow(unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class.as_ptr(),
            std::ptr::null(),
            WS_POPUP | WS_BORDER,
            x + 32,
            y + 32,
            12,
            12,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    });
    assert!(!window.0.is_null(), "could not create the DXGI test window");
    let mut host = Encoder::new(EncoderCfg::DesktopRegions, false).unwrap();
    let mut viewer = Decoder::new(CodecFormat::DesktopRegions, None);
    let mut image = ImageRgb::new(ImageFormat::ARGB, 1);
    let mut texture = ImageTexture::default();
    let mut count = 0;
    let mut native_damage = 0;
    let mut step = 0;
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline && count < 8 {
        if count > 0 {
            step += 1;
            unsafe {
                let positioned = SetWindowPos(
                    window.0,
                    HWND_TOPMOST,
                    x + 32 + (step % 3) * 16,
                    y + 32,
                    12,
                    12,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                assert_ne!(positioned, 0);
                UpdateWindow(window.0);
            }
        }
        let frame = match capture.frame(Duration::from_millis(150)) {
            Ok(Frame::PixelBuffer(buffer)) => buffer,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(error) => panic!("desktop capture failed: {}", error),
            Ok(Frame::Texture(_)) => panic!("expected a desktop pixel buffer"),
        };
        let outgoing = host
            .encode_to_message(EncodeInput::Desktop(&frame), 0)
            .unwrap();
        let Some(update) = outgoing.union else {
            continue;
        };
        let mut buffer = true;
        viewer
            .handle_video_frame(&update, &mut image, &mut texture, &mut buffer, &mut None)
            .unwrap();
        assert!(buffer);
        assert_eq!((image.w, image.h), (frame.width(), frame.height()));
        let stride = frame.stride()[0];
        assert!(
            image
                .raw
                .chunks_exact(image.w * 4)
                .zip(frame.data().chunks_exact(stride))
                .all(|(a, b)| {
                    a.chunks_exact(4)
                        .zip(b.chunks_exact(4))
                        .all(|(viewer, host)| viewer[..3] == host[..3] && viewer[3] == 255)
                }),
            "reconstructed desktop differs from the captured frame"
        );
        native_damage += usize::from(frame.damage.is_some());
        count += 1;
        if capture.is_gdi() {
            use crate::vpxcodec::{VpxEncoderConfig, VpxVideoCodecId};
            assert!(!capture.supports_desktop_regions());
            assert!(count >= 2, "expected a baseline and a confirmed GDI change");
            let (width, height) = (capture.width(), capture.height());
            let mut vp9 = Encoder::new(
                EncoderCfg::VPX(VpxEncoderConfig {
                    width: width as _,
                    height: height as _,
                    quality: 1.0,
                    codec: VpxVideoCodecId::VP9,
                    keyframe_interval: None,
                }),
                false,
            )
            .unwrap();
            let mut ordinary_viewer = Decoder::new(CodecFormat::VP9, None);
            let captured = capture.frame(Duration::from_millis(150)).unwrap();
            let mut yuv = Vec::new();
            let input = captured
                .to(vp9.yuvfmt(), &mut yuv, &mut Vec::new())
                .unwrap();
            let message = vp9.encode_to_message(input, 0).unwrap();
            let packet = VideoFrame::parse_from_bytes(&message.write_to_bytes().unwrap()).unwrap();
            assert_eq!(CodecFormat::from(&packet), CodecFormat::VP9);
            assert!(ordinary_viewer
                .handle_video_frame(
                    &packet.union.unwrap(),
                    &mut image,
                    &mut texture,
                    &mut true,
                    &mut None
                )
                .unwrap());
            assert_eq!((image.w, image.h), (width, height));
            eprintln!("Verified {count} real region frames and GDI/VP9 recovery on a stalled DXGI display.");
            return;
        }
    }
    assert!(
        count >= 2 && native_damage > 0,
        "missing desktop snapshot or DXGI delta ({} frames, {} with metadata)",
        count,
        native_damage
    );
    eprintln!("Verified {count} live frames, {native_damage} with DXGI metadata.");
}
