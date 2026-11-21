mod api;
#[cfg(test)]
mod tests;

use self::api::{Planes, Session};
use crate::{
    codec::{EncoderApi, EncoderCfg},
    common::GoogleImage,
    EncodeInput, EncodeYuvFormat, ImageRgb, Pixfmt,
};
use hbb_common::{
    anyhow::{anyhow, ensure},
    message_proto::{Chroma, EncodedVideoFrame, EncodedVideoFrames, VideoFrame},
    ResultType,
};
use std::sync::atomic::{AtomicBool, Ordering};

const MAX_PIXELS: usize = 4096 * 2160;
const MAX_PACKET: usize = 16 * 1024 * 1024;
static FAILED: AtomicBool = AtomicBool::new(false);
lazy_static::lazy_static! {
    static ref RECORDING: std::sync::Mutex<std::collections::HashSet<String>> = Default::default();
}

pub fn set_recording(service: &str, active: bool) {
    let mut recording = RECORDING.lock().unwrap();
    if active {
        recording.insert(service.to_owned());
    } else {
        recording.remove(service);
    }
}

pub(crate) fn can_encode() -> bool {
    !FAILED.load(Ordering::Relaxed) && RECORDING.lock().unwrap().is_empty() && available()
}

pub(crate) fn available() -> bool {
    crate::codec::enable_hwcodec_option()
        && crate::hwcodec::HwCodecConfig::get().pyrowave
        && api::available()
}
pub(crate) fn reset_failure() {
    FAILED.store(false, Ordering::Relaxed);
}
pub fn disable() {
    FAILED.store(true, Ordering::Relaxed);
}

#[derive(Clone, Copy, PartialEq, Debug)]
struct Size {
    w: usize,
    h: usize,
}

impl Size {
    fn new(w: usize, h: usize) -> ResultType<Self> {
        ensure!(
            (2..=8192).contains(&w)
                && (2..=8192).contains(&h)
                && w % 2 == 0
                && h % 2 == 0
                && w * h <= MAX_PIXELS,
            "unsupported PyroWave I420 size {w}x{h}"
        );
        Ok(Size { w, h })
    }
    fn len(self) -> usize {
        self.w * self.h * 3 / 2
    }
    fn planes(self, ptr: *mut u8, len: usize) -> ResultType<Planes> {
        ensure!(len >= self.len(), "short I420 buffer");
        let y = self.w * self.h;
        Ok(Planes {
            data: [ptr, ptr.wrapping_add(y), ptr.wrapping_add(y + y / 4)],
            strides: [self.w, self.w / 2, self.w / 2],
            sizes: [y, y / 4, y / 4],
            width: self.w as i32,
            height: self.h as i32,
            format: 1,
        })
    }
}

// A protobuf frame contains exactly one complete upstream packet. Validate
// lengths before passing remote data to the native parser and GPU shaders.
fn packet_size(bytes: &[u8]) -> ResultType<Size> {
    ensure!(
        (8..=MAX_PACKET).contains(&bytes.len()) && bytes.len() % 4 == 0,
        "invalid PyroWave packet size"
    );
    let header = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let flags = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    ensure!(
        header >> 31 == 1 && (flags >> 24) & 7 == 0,
        "expected PyroWave I420 frame header"
    );
    let size = Size::new(
        (header as usize & 0x3fff) + 1,
        ((header >> 14) as usize & 0x3fff) + 1,
    )?;
    let seq = (header >> 28) as u8 & 7;
    let mut rest = &bytes[8..];
    let mut previous = None;
    let mut count = 0;
    while !rest.is_empty() {
        ensure!(
            rest.len() >= 8 && rest[3] >> 4 == seq,
            "invalid PyroWave block header"
        );
        let length = (u16::from_le_bytes([rest[2], rest[3]]) as usize & 0xfff) * 4;
        let block = u32::from_le_bytes([rest[4], rest[5], rest[6], rest[7]]) >> 8;
        ensure!(
            previous.map_or(true, |p| block > p),
            "unordered PyroWave blocks"
        );
        let n = u16::from_le_bytes([rest[0], rest[1]]).count_ones() as usize;
        ensure!(
            n > 0 && length >= 8 + n * 3 && length <= rest.len(),
            "invalid PyroWave block length"
        );
        let payload = &rest[8 + n * 3..length];
        let mut offset = 0;
        let mut signs = 0;
        for i in 0..n {
            let code = u16::from_le_bytes([rest[8 + i * 2], rest[9 + i * 2]]);
            let base = rest[8 + n * 2 + i] as usize & 15;
            for sub in 0..8 {
                let planes = base + ((code >> (sub * 2)) as usize & 3);
                let group = payload
                    .get(offset..offset + planes)
                    .ok_or_else(|| anyhow!("short PyroWave magnitudes"))?;
                signs += group.iter().fold(0u8, |a, &b| a | b).count_ones() as usize;
                offset += planes;
            }
        }
        ensure!(
            offset + (signs + 7) / 8 <= payload.len(),
            "short PyroWave sign data"
        );
        previous = Some(block);
        count += 1;
        rest = &rest[length..];
    }
    ensure!(count == flags & 0xff_ffff, "incomplete PyroWave blocks");
    Ok(size)
}

pub struct PyroEncoder {
    session: Session,
    size: Size,
    budget: usize,
}
impl EncoderApi for PyroEncoder {
    fn new(cfg: EncoderCfg, _: bool) -> ResultType<Self> {
        let EncoderCfg::PyroWave {
            width,
            height,
            quality,
        } = cfg
        else {
            return Err(anyhow!("encoder type mismatch"));
        };
        let size = Size::new(width, height)?;
        let mut enc = Self {
            session: Session::new(width, height, true)?,
            size,
            budget: 0,
        };
        enc.set_quality(quality)?;
        Ok(enc)
    }
    fn yuvfmt(&self) -> EncodeYuvFormat {
        let Size { w, h } = self.size;
        EncodeYuvFormat {
            pixfmt: Pixfmt::I420,
            w,
            h,
            stride: vec![w, w / 2, w / 2],
            u: w * h,
            v: w * h * 5 / 4,
        }
    }
    fn encode_to_message(&mut self, frame: EncodeInput, ms: i64) -> ResultType<VideoFrame> {
        let data = frame.yuv()?;
        let input = self.size.planes(data.as_ptr() as *mut u8, data.len())?;
        let bytes = self.session.encode(&input, self.budget)?;
        let mut msg = VideoFrame::new();
        msg.set_pyrowaves(EncodedVideoFrames {
            frames: vec![EncodedVideoFrame {
                pts: ms,
                key: true,
                data: bytes.into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        Ok(msg)
    }
    fn set_quality(&mut self, ratio: f32) -> ResultType<()> {
        // Per-frame budget for a high-bandwidth LAN. The transport supplies timing.
        self.budget = ((self.size.w * self.size.h) as f32 * ratio.clamp(0.1, 4.0) / 8.0) as usize;
        self.budget = self.budget.clamp(4096, MAX_PACKET / 4);
        Ok(())
    }
    fn bitrate(&self) -> u32 {
        (self.budget * 8 * 30 / 1000) as u32
    }
    fn input_texture(&self) -> bool {
        false
    }
    fn support_changing_quality(&self) -> bool {
        true
    }
    fn is_hardware(&self) -> bool {
        true
    }
    fn latency_free(&self) -> bool {
        true
    }
    fn disable(&self) {
        disable();
    }
}

struct Image {
    size: Size,
    data: Vec<u8>,
}
impl GoogleImage for Image {
    fn width(&self) -> usize {
        self.size.w
    }
    fn height(&self) -> usize {
        self.size.h
    }
    fn stride(&self) -> Vec<i32> {
        let w = self.size.w as i32;
        vec![w, w / 2, w / 2]
    }
    fn planes(&self) -> Vec<*mut u8> {
        let ptr = self.data.as_ptr() as *mut u8;
        let y = self.size.w * self.size.h;
        vec![ptr, ptr.wrapping_add(y), ptr.wrapping_add(y + y / 4)]
    }
    fn chroma(&self) -> Chroma {
        Chroma::I420
    }
}

#[derive(Default)]
pub struct PyroDecoder {
    active: Option<(Session, Image)>,
}
impl PyroDecoder {
    fn decode(&mut self, bytes: &[u8]) -> ResultType<&Image> {
        let size = packet_size(bytes)?;
        if self.active.as_ref().map(|(_, img)| img.size) != Some(size) {
            self.active = Some((
                Session::new(size.w, size.h, false)?,
                Image {
                    size,
                    data: vec![0; size.len()],
                },
            ));
        }
        let (session, img) = self
            .active
            .as_mut()
            .ok_or_else(|| anyhow!("missing PyroWave decoder"))?;
        let planes = size.planes(img.data.as_mut_ptr(), img.data.len())?;
        session.decode(bytes, &planes)?;
        Ok(img)
    }
    pub fn render(&mut self, frames: &EncodedVideoFrames, rgb: &mut ImageRgb) -> ResultType<bool> {
        let frame = frames
            .frames
            .last()
            .ok_or_else(|| anyhow!("empty PyroWave frame"))?;
        self.decode(&frame.data)?.to(rgb);
        Ok(true)
    }
}

pub(crate) fn probe() -> ResultType<()> {
    let size = Size::new(128, 96)?;
    let mut pixels = vec![128; size.len()];
    pixels[..size.w * size.h].fill(64);
    let planes = size.planes(pixels.as_mut_ptr(), pixels.len())?;
    let mut encoder = Session::new(size.w, size.h, true)?;
    let packet = encoder.encode(&planes, 16384)?;
    let mut decoder = PyroDecoder::default();
    let frame = decoder.decode(&packet)?;
    ensure!(
        frame.size == size && frame.data[size.w * 48 + 32].abs_diff(64) <= 8,
        "PyroWave probe pixel mismatch"
    );
    Ok(())
}
