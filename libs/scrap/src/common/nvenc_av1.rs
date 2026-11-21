use super::aom::AomDecoder;
use hbb_common::{anyhow::bail, ResultType};
use hwcodec::{
    common::{DataFormat, Driver},
    vram::{encode::EncodeFrame, DynamicContext, FeatureContext},
};
use std::{ffi::c_void, ptr::NonNull, slice};

type Sink = unsafe extern "C" fn(*mut c_void, *const u8, u32, i64, i32);
extern "C" {
    fn scrap_av1_open(device: *mut c_void, w: u32, h: u32, bps: u32, gop: u32) -> *mut c_void;
    fn scrap_av1_close(session: *mut c_void);
    fn scrap_av1_encode(
        session: *mut c_void,
        texture: *mut c_void,
        pts: i64,
        sink: Sink,
        packet: *mut c_void,
    ) -> i32;
    fn scrap_av1_bitrate(session: *mut c_void, bps: u32) -> i32;
    fn scrap_av1_probe(index: u32, luid: *mut i64, sink: Sink, packet: *mut c_void) -> i32;
}

fn packet() -> EncodeFrame {
    EncodeFrame {
        data: Vec::new(),
        pts: 0,
        key: 0,
    }
}

// The driver only lends the bitstream until unlock. Both native callers invoke
// the callback synchronously with the Rust packet supplied by the caller.
unsafe extern "C" fn copy_packet(user: *mut c_void, data: *const u8, len: u32, pts: i64, key: i32) {
    let out = user.cast::<EncodeFrame>();
    (*out)
        .data
        .extend_from_slice(slice::from_raw_parts(data, len as usize));
    (*out).pts = pts;
    (*out).key = key;
}

pub(super) struct NvencAv1(NonNull<c_void>);

impl NvencAv1 {
    pub fn new(d: &DynamicContext) -> ResultType<Self> {
        let ptr = unsafe {
            scrap_av1_open(
                d.device.unwrap_or(std::ptr::null_mut()),
                d.width as u32,
                d.height as u32,
                (d.kbitrate as u32).saturating_mul(1000),
                d.gop as u32,
            )
        };
        Ok(Self(NonNull::new(ptr).ok_or_else(|| {
            hbb_common::anyhow::anyhow!("NVENC AV1 initialization failed")
        })?))
    }

    pub fn encode(&mut self, texture: *mut c_void, pts: i64) -> ResultType<Vec<EncodeFrame>> {
        let mut out = packet();
        let status = unsafe {
            scrap_av1_encode(
                self.0.as_ptr(),
                texture,
                pts,
                copy_packet,
                (&mut out as *mut EncodeFrame).cast(),
            )
        };
        if status != 0 || out.data.is_empty() {
            bail!("NVENC AV1 encode failed (status {})", status);
        }
        Ok(vec![out])
    }

    pub fn set_bitrate(&mut self, kbps: u32) -> ResultType<()> {
        let status = unsafe { scrap_av1_bitrate(self.0.as_ptr(), kbps.saturating_mul(1000)) };
        if status != 0 {
            bail!("NVENC AV1 bitrate update failed (status {})", status);
        }
        Ok(())
    }
}

impl Drop for NvencAv1 {
    fn drop(&mut self) {
        unsafe { scrap_av1_close(self.0.as_ptr()) };
    }
}

pub(super) fn probe_adapters() -> Vec<FeatureContext> {
    let mut verified = Vec::new();
    for index in 0.. {
        let mut luid = 0;
        let mut out = packet();
        match unsafe {
            scrap_av1_probe(
                index,
                &mut luid,
                copy_packet,
                (&mut out as *mut EncodeFrame).cast(),
            )
        } {
            0 => break,
            2 if out.key == 1 && !out.data.is_empty() => {
                if AomDecoder::new()
                    .and_then(|mut decoder| Ok(decoder.decode(&out.data)?.next().is_some()))
                    .unwrap_or(false)
                {
                    verified.push(FeatureContext {
                        driver: Driver::NV,
                        vendor: Driver::NV,
                        luid,
                        data_format: DataFormat::AV1,
                    });
                }
            }
            _ => {}
        }
    }
    verified
}
