//! Lossless updates for an opt-in Windows desktop session. The previous
//! image belongs to the stream, independently of the renderer's swap buffers.
#[cfg(test)]
mod tests;
use crate::{ImageFormat, ImageRgb};
use hbb_common::{
    anyhow::{anyhow, ensure},
    compress,
    message_proto::{DesktopMove, DesktopRect, DesktopRegionFrame},
    ResultType,
};

pub const MAX_RECTS: usize = 2048;
const MAX_PIXELS: usize = 4096 * 2160;
const MAX_WIRE: usize = 8 * 1024 * 1024;
const TILE: usize = 64;

pub fn supported_size(w: usize, h: usize) -> bool {
    w > 0 && h > 0 && w <= 8192 && h <= 8192 && w * h <= MAX_PIXELS
}

#[derive(Default)]
pub(crate) struct Damage {
    pub moves: Vec<DesktopMove>,
    pub dirty: Vec<DesktopRect>,
}

fn rect(x: usize, y: usize, w: usize, h: usize) -> DesktopRect {
    DesktopRect {
        x: x as _,
        y: y as _,
        w: w as _,
        h: h as _,
        ..Default::default()
    }
}

fn fits(r: &DesktopRect, w: usize, h: usize) -> bool {
    r.w > 0
        && r.h > 0
        && r.w as usize <= w
        && r.h as usize <= h
        && r.x as usize <= w - r.w as usize
        && r.y as usize <= h - r.h as usize
}

fn length(r: &DesktopRect) -> usize {
    r.w as usize * r.h as usize * 4
}

fn rows(r: &DesktopRect, stride: usize) -> impl Iterator<Item = std::ops::Range<usize>> {
    let (x, y, w, h) = (r.x as usize, r.y as usize, r.w as usize, r.h as usize);
    (y..y + h).map(move |row| {
        let start = row * stride + x * 4;
        start..start + w * 4
    })
}

fn append_rect(out: &mut Vec<u8>, data: &[u8], stride: usize, r: &DesktopRect) {
    for row in rows(r, stride) {
        out.extend_from_slice(&data[row]);
    }
}

fn put_rect(canvas: &mut [u8], stride: usize, r: &DesktopRect, data: &[u8]) {
    for (row, src) in rows(r, stride).zip(data.chunks_exact(r.w as usize * 4)) {
        canvas[row].copy_from_slice(src);
    }
}

fn checked_bytes<'a>(
    rects: impl Iterator<Item = &'a DesktopRect>,
    w: usize,
    h: usize,
) -> ResultType<usize> {
    let mut total = 0;
    for r in rects {
        ensure!(fits(r, w, h), "rectangle outside desktop");
        total += length(r);
        ensure!(total <= w * h * 4, "excessive desktop update area");
    }
    Ok(total)
}

fn validate_moves(moves: &[DesktopMove], w: usize, h: usize) -> ResultType<()> {
    ensure!(moves.len() <= MAX_RECTS, "too many desktop moves");
    checked_bytes(moves.iter().map(|m| &*m.destination), w, h)?;
    for m in moves {
        let dest = &m.destination;
        ensure!(
            m.source_x as usize <= w - dest.w as usize
                && m.source_y as usize <= h - dest.h as usize,
            "invalid desktop move source"
        );
    }
    Ok(())
}

fn apply_moves(canvas: &mut [u8], stride: usize, moves: &[DesktopMove]) {
    // The ordinary scroll is a single overlapping copy. Avoid allocating a
    // second viewport on both endpoints every time the mouse wheel moves.
    if let [movement] = moves {
        let dst = &movement.destination;
        let src_start = movement.source_y as usize * stride + movement.source_x as usize * 4;
        let dst_start = dst.y as usize * stride + dst.x as usize * 4;
        let row_bytes = dst.w as usize * 4;
        if row_bytes == stride {
            canvas.copy_within(src_start..src_start + length(dst), dst_start);
        } else {
            let copy_row = |row: usize| {
                let src = src_start + row * stride;
                canvas.copy_within(src..src + row_bytes, dst_start + row * stride);
            };
            let rows = 0..dst.h as usize;
            if dst.y > movement.source_y {
                rows.rev().for_each(copy_row);
            } else {
                rows.for_each(copy_row);
            }
        }
        return;
    }
    // Multiple moves, including swaps, must all read from the previous frame.
    let mut source = Vec::with_capacity(moves.iter().map(|m| length(&m.destination)).sum());
    for m in moves {
        let r = rect(
            m.source_x as _,
            m.source_y as _,
            m.destination.w as _,
            m.destination.h as _,
        );
        append_rect(&mut source, canvas, stride, &r);
    }
    let mut pos = 0;
    for m in moves {
        let end = pos + length(&m.destination);
        put_rect(canvas, stride, &m.destination, &source[pos..end]);
        pos = end;
    }
}

// Trim unchanged rows and columns within a candidate tile. Broad invalidation
// from a repainting application need not turn a one-cell edit into a full frame.
fn difference(
    r: &DesktopRect,
    previous: &[u8],
    width: usize,
    current: &[u8],
    stride: usize,
) -> Option<DesktopRect> {
    let (mut left, mut top, mut right, mut bottom) = (r.w as usize, r.h as usize, 0, 0);
    for (y, (old, new)) in rows(r, width * 4).zip(rows(r, stride)).enumerate() {
        let (a, b) = (&previous[old], &current[new]);
        if a == b {
            continue;
        }
        let mut pixels = a.chunks_exact(4).zip(b.chunks_exact(4));
        let first = pixels.position(|(a, b)| a != b).unwrap();
        let last = pixels
            .rposition(|(a, b)| a != b)
            .map_or(first, |offset| first + 1 + offset);
        left = left.min(first);
        right = right.max(last + 1);
        top = top.min(y);
        bottom = y + 1;
    }
    (right > left).then(|| {
        rect(
            r.x as usize + left,
            r.y as usize + top,
            right - left,
            bottom - top,
        )
    })
}

#[derive(Default)]
pub(crate) struct RegionSender {
    previous: Vec<u8>,
    stream: u64,
    sequence: u64,
    size: (usize, usize),
}

// Some compositors report a scrolled grid as one large repaint. Find a
// vertical translation in that repaint, then verify every byte of the move.
fn find_scroll(
    patches: &[DesktopRect],
    previous: &[u8],
    w: usize,
    current: &[u8],
    stride: usize,
) -> Option<DesktopMove> {
    let x = patches.iter().map(|r| r.x).min()? as usize;
    let y = patches.iter().map(|r| r.y).min()? as usize;
    let right = patches.iter().map(|r| r.x + r.w).max()? as usize;
    let bottom = patches.iter().map(|r| r.y + r.h).max()? as usize;
    let height = bottom - y;
    let width = right - x;
    if height < 32 || width < 32 || patches.iter().map(length).sum::<usize>() < width * height {
        return None;
    }
    let old_row = |row: usize| &previous[(row * w + x) * 4..(row * w + right) * 4];
    let new_row = |row: usize| &current[row * stride + x * 4..row * stride + right * 4];
    let mut tried = Vec::new();
    for fraction in [4, 2, 6, 1, 7, 3, 5] {
        let anchor = y + (height - 3) * fraction / 8;
        if (0..3).all(|i| new_row(anchor + i) == old_row(anchor + i)) {
            continue;
        }
        let mut matches =
            (y..bottom - 2).filter(|&src| (0..3).all(|i| old_row(src + i) == new_row(anchor + i)));
        let Some(src) = matches.next() else { continue };
        if matches.next().is_some() {
            continue;
        }
        let shift = src as isize - anchor as isize;
        if tried.contains(&shift) {
            continue;
        }
        tried.push(shift);
        let same = |dst: usize| {
            let src = dst as isize + shift;
            (y as isize..bottom as isize).contains(&src) && old_row(src as usize) == new_row(dst)
        };
        let (mut top, mut end) = (anchor, anchor + 3);
        while top > y && same(top - 1) {
            top -= 1;
        }
        while end < bottom && same(end) {
            end += 1;
        }
        if end - top >= height.div_ceil(2) {
            return Some(DesktopMove {
                destination: Some(rect(x, top, width, end - top)).into(),
                source_x: x as _,
                source_y: (top as isize + shift) as _,
                ..Default::default()
            });
        }
    }
    None
}

impl RegionSender {
    pub(crate) fn encode(
        &mut self,
        w: usize,
        h: usize,
        stride: usize,
        pixels: &[u8],
        damage: Option<&Damage>,
    ) -> ResultType<Option<DesktopRegionFrame>> {
        ensure!(
            supported_size(w, h)
                && stride >= w * 4
                && stride.checked_mul(h).is_some_and(|len| len <= pixels.len()),
            "invalid captured desktop"
        );
        let whole = rect(0, 0, w, h);
        let mut snapshot = self.previous.is_empty() || self.size != (w, h);
        let mut patches = Vec::new();
        let mut moves = Vec::new();
        if !snapshot {
            let damage = damage.filter(|d| {
                d.dirty.len() <= MAX_RECTS
                    && checked_bytes(d.dirty.iter(), w, h).is_ok()
                    && validate_moves(&d.moves, w, h).is_ok()
                    && !(d.dirty.is_empty() && d.moves.is_empty())
            });
            if let Some(d) = damage {
                moves.clone_from(&d.moves);
                apply_moves(&mut self.previous, w * 4, &moves);
            }
            let dirty = damage.map_or(std::slice::from_ref(&whole), |d| d.dirty.as_slice());
            'regions: for area in dirty {
                let (end_x, end_y) = ((area.x + area.w) as usize, (area.y + area.h) as usize);
                for y in (area.y as usize..end_y).step_by(TILE) {
                    for x in (area.x as usize..end_x).step_by(TILE) {
                        let tile = rect(x, y, TILE.min(end_x - x), TILE.min(end_y - y));
                        if let Some(changed) = difference(&tile, &self.previous, w, pixels, stride)
                        {
                            patches.push(changed);
                            if patches.len() > MAX_RECTS {
                                snapshot = true;
                                break 'regions;
                            }
                        }
                    }
                }
            }
            if !snapshot && moves.is_empty() {
                if let Some(scroll) = find_scroll(&patches, &self.previous, w, pixels, stride) {
                    moves.push(scroll);
                    apply_moves(&mut self.previous, w * 4, &moves);
                    patches = patches
                        .into_iter()
                        .filter_map(|r| difference(&r, &self.previous, w, pixels, stride))
                        .collect();
                }
            }
            if !snapshot && patches.is_empty() && moves.is_empty() {
                return Ok(None);
            }
        }
        if snapshot {
            moves.clear();
            patches.clear();
            patches.push(whole);
            self.previous.resize(w * h * 4, 0);
            self.size = (w, h);
        }
        let mut raw = Vec::with_capacity(patches.iter().map(length).sum());
        for patch in &patches {
            let start = raw.len();
            append_rect(&mut raw, pixels, stride, patch);
            put_rect(&mut self.previous, w * 4, patch, &raw[start..]);
        }
        let compressed = if raw.is_empty() {
            Vec::new()
        } else {
            compress::compress_file(&raw)
        };
        ensure!(
            compressed.len() <= MAX_WIRE && (raw.is_empty() || !compressed.is_empty()),
            "desktop update exceeds transport budget"
        );
        if self.stream == 0 {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            self.stream = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.sequence += 1;
        Ok(Some(DesktopRegionFrame {
            stream_id: self.stream,
            sequence: self.sequence,
            width: w as _,
            height: h as _,
            snapshot,
            moves,
            patches,
            pixels: compressed.into(),
            ..Default::default()
        }))
    }
}

#[derive(Default)]
pub(crate) struct RegionDecoder {
    pixels: Vec<u8>,
    size: (usize, usize),
    stream: u64,
    sequence: u64,
}

impl RegionDecoder {
    fn apply(&mut self, frame: &DesktopRegionFrame) -> ResultType<()> {
        let (w, h) = (frame.width as usize, frame.height as usize);
        ensure!(
            supported_size(w, h) && frame.stream_id != 0 && frame.sequence != 0,
            "invalid desktop geometry or sequence"
        );
        ensure!(
            frame.patches.len() <= MAX_RECTS && frame.pixels.len() <= MAX_WIRE,
            "desktop update too large"
        );
        validate_moves(&frame.moves, w, h)?;
        let expected = checked_bytes(frame.patches.iter(), w, h)?;
        if frame.snapshot {
            ensure!(
                frame.moves.is_empty() && frame.patches.len() == 1 && expected == w * h * 4,
                "incomplete desktop snapshot"
            );
        } else {
            ensure!(
                self.stream == frame.stream_id
                    && self.sequence.checked_add(1) == Some(frame.sequence)
                    && self.size == (w, h),
                "desktop baseline missing"
            );
        }
        // Finish every fallible check before modifying the previous desktop.
        let raw = if expected == 0 {
            ensure!(
                frame.pixels.is_empty() && !frame.moves.is_empty(),
                "invalid empty desktop update"
            );
            Vec::new()
        } else {
            compress::decompress_exact(&frame.pixels, expected)?
        };
        if frame.snapshot {
            self.pixels = raw;
        } else {
            apply_moves(&mut self.pixels, w * 4, &frame.moves);
            let mut pos = 0;
            for patch in &frame.patches {
                let end = pos + length(patch);
                put_rect(&mut self.pixels, w * 4, patch, &raw[pos..end]);
                pos = end;
            }
        }
        self.size = (w, h);
        self.stream = frame.stream_id;
        self.sequence = frame.sequence;
        Ok(())
    }

    pub(crate) fn render(
        &mut self,
        frame: &DesktopRegionFrame,
        rgb: &mut ImageRgb,
    ) -> ResultType<bool> {
        self.apply(frame)?;
        let (w, h) = self.size;
        let bpp = if matches!(rgb.fmt, ImageFormat::Raw) {
            3
        } else {
            4
        };
        let alignment = rgb.align().max(1);
        let stride = (w * bpp).div_ceil(alignment) * alignment;
        rgb.raw.resize(h * stride, 0);
        let code = unsafe {
            match rgb.fmt {
                ImageFormat::ABGR => crate::ARGBToABGR(
                    self.pixels.as_ptr(),
                    (w * 4) as _,
                    rgb.raw.as_mut_ptr(),
                    stride as _,
                    w as _,
                    h as _,
                ),
                ImageFormat::Raw => crate::ARGBToRAW(
                    self.pixels.as_ptr(),
                    (w * 4) as _,
                    rgb.raw.as_mut_ptr(),
                    stride as _,
                    w as _,
                    h as _,
                ),
                ImageFormat::ARGB => {
                    for (dst, src) in rgb
                        .raw
                        .chunks_exact_mut(stride)
                        .zip(self.pixels.chunks_exact(w * 4))
                    {
                        dst[..w * 4].copy_from_slice(src);
                    }
                    0
                }
            }
        };
        ensure!(code == 0, "desktop pixel conversion failed");
        if bpp == 4 {
            for row in rgb.raw.chunks_exact_mut(stride) {
                for pixel in row[..w * 4].chunks_exact_mut(4) {
                    pixel[3] = 255;
                }
            }
        }
        rgb.w = w;
        rgb.h = h;
        Ok(true)
    }
}

#[cfg(windows)]
impl crate::codec::EncoderApi for RegionSender {
    fn new(_: crate::codec::EncoderCfg, _: bool) -> ResultType<Self> {
        Ok(Self::default())
    }

    fn encode_to_message(
        &mut self,
        input: crate::EncodeInput,
        _: i64,
    ) -> ResultType<hbb_common::message_proto::VideoFrame> {
        use crate::TraitPixelBuffer;
        let mut msg = hbb_common::message_proto::VideoFrame::new();
        if let crate::EncodeInput::Desktop(p) = input {
            if p.pixfmt() == crate::Pixfmt::BGRA {
                match self.encode(
                    p.width(),
                    p.height(),
                    p.stride()[0],
                    p.data(),
                    p.damage.as_ref(),
                ) {
                    Ok(update) => {
                        if let Some(update) = update {
                            msg.set_desktop_regions(update);
                        }
                        return Ok(msg);
                    }
                    Err(e) => hbb_common::log::warn!("Desktop region encoding failed: {e:#}"),
                }
            }
        }
        Err(anyhow!(crate::codec::ENCODE_NEED_SWITCH))
    }

    fn yuvfmt(&self) -> crate::EncodeYuvFormat {
        crate::EncodeYuvFormat {
            pixfmt: crate::Pixfmt::BGRA,
            w: self.size.0,
            h: self.size.1,
            stride: vec![],
            u: 0,
            v: 0,
        }
    }
    #[cfg(feature = "vram")]
    fn input_texture(&self) -> bool {
        false
    }
    fn set_quality(&mut self, _: f32) -> ResultType<()> {
        Ok(())
    }
    fn bitrate(&self) -> u32 {
        0
    }
    fn support_changing_quality(&self) -> bool {
        true
    }
    fn latency_free(&self) -> bool {
        true
    }
    fn is_hardware(&self) -> bool {
        false
    }
    fn disable(&self) {
        crate::codec::Encoder::disable_desktop_regions();
    }
}
