//! Standalone PyroWave C ABI 1.0 (pyrowave.h at a32b05e).
//! The optional DLL lives alongside the executable. A missing runtime leaves
//! the other codecs usable, including on machines without Vulkan.
use hbb_common::{
    anyhow::{anyhow, ensure},
    ResultType,
};
use libloading::os::windows::{
    Library, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use std::{ffi::c_void, ptr, sync::OnceLock};

type Handle = *mut c_void;
#[repr(C)]
struct EncoderInfo {
    device: Handle,
    width: i32,
    height: i32,
    chroma: i32,
}
#[repr(C)]
struct DecoderInfo {
    device: Handle,
    width: i32,
    height: i32,
    chroma: i32,
    fragment: bool,
}
#[repr(C)]
pub(super) struct Planes {
    pub data: [*mut u8; 3],
    pub strides: [usize; 3],
    pub sizes: [usize; 3],
    pub width: i32,
    pub height: i32,
    pub format: i32,
}
#[repr(C)]
struct Packet {
    offset: usize,
    size: usize,
}
#[repr(C)]
struct RateControl {
    maximum_bitstream_size: usize,
}

macro_rules! api {
    ($($name:ident : ($($arg:ty),*) -> $ret:ty),+ $(,)?) => {
        struct Api {
            $($name: unsafe extern "C" fn($($arg),*) -> $ret,)+
            _library: Library,
        }
        impl Api {
            fn load() -> ResultType<Self> {
                let path = std::env::current_exe()?.with_file_name("libpyrowave-shared-1.dll");
                let lib = unsafe { Library::load_with_flags(path, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32)? };
                let api = unsafe { Self {
                    $($name: *lib.get(concat!("pyrowave_", stringify!($name), "\0").as_bytes())?,)+
                    _library: lib,
                }};
                let (mut major, mut minor, mut patch) = (0, 0, 0);
                unsafe { (api.get_api_version)(&mut major, &mut minor, &mut patch) };
                ensure!((major, minor, patch) == (1, 0, 0), "unsupported PyroWave ABI {major}.{minor}.{patch}");
                Ok(api)
            }
        }
    }
}
api! {
    get_api_version: (*mut u32, *mut u32, *mut u32) -> (),
    create_default_device: (*mut Handle) -> i32,
    encoder_create: (*const EncoderInfo, *mut Handle) -> i32,
    encoder_destroy: (Handle) -> (),
    encoder_encode_cpu: (Handle, *const Planes, *const RateControl) -> i32,
    encoder_compute_num_packets: (Handle, usize, *mut usize) -> i32,
    encoder_packetize: (Handle, *mut Packet, usize, *mut usize, *mut u8, usize) -> i32,
    decoder_create: (*const DecoderInfo, *mut Handle) -> i32,
    decoder_destroy: (Handle) -> (),
    decoder_clear: (Handle) -> (),
    decoder_push_packet: (Handle, *const u8, usize) -> i32,
    decoder_decode_is_ready: (Handle, bool) -> bool,
    decoder_decode_cpu_buffer_synchronous: (Handle, *const Planes) -> i32,
}
fn check(status: i32, op: &str) -> ResultType<()> {
    ensure!(status == 0, "PyroWave {op} failed ({status})");
    Ok(())
}

pub(super) struct Session {
    api: &'static Api,
    codec: Handle,
    encode: bool,
}

// Granite uses process-wide Vulkan dispatch. Keep its device alive across
// stream restarts: older NVIDIA ICDs can still have driver threads executing
// when destroying the last VkInstance unloads the ICD. Codec buffers are
// released on every Session drop. All operations on the device are serialized.
struct Device(Handle);
unsafe impl Send for Device {} // Only accessed under DEVICE's mutex.
static DEVICE: std::sync::Mutex<Option<Device>> = std::sync::Mutex::new(None);

fn runtime() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| {
        Api::load()
            .map_err(|e| hbb_common::log::info!("PyroWave unavailable: {e}"))
            .ok()
    })
    .as_ref()
}

pub(super) fn available() -> bool {
    runtime().is_some()
}

impl Session {
    pub fn new(w: usize, h: usize, encode: bool) -> ResultType<Self> {
        let api = runtime().ok_or_else(|| anyhow!("PyroWave runtime unavailable"))?;
        let mut device = DEVICE.lock().unwrap();
        let mut codec = ptr::null_mut();
        unsafe {
            let device = match device.as_ref() {
                Some(d) => d.0,
                None => {
                    let mut handle = ptr::null_mut();
                    check((api.create_default_device)(&mut handle), "device")?;
                    ensure!(!handle.is_null(), "missing Vulkan device");
                    *device = Some(Device(handle));
                    handle
                }
            };
            let status = if encode {
                let info = EncoderInfo {
                    device,
                    width: w as _,
                    height: h as _,
                    chroma: 0,
                };
                (api.encoder_create)(&info, &mut codec)
            } else {
                let info = DecoderInfo {
                    device,
                    width: w as _,
                    height: h as _,
                    chroma: 0,
                    fragment: false,
                };
                (api.decoder_create)(&info, &mut codec)
            };
            check(status, "initialization")?;
            ensure!(!codec.is_null(), "missing Vulkan codec");
        }
        Ok(Self { api, codec, encode })
    }

    pub fn encode(&mut self, planes: &Planes, budget: usize) -> ResultType<Vec<u8>> {
        let _device = DEVICE.lock().unwrap();
        let rc = RateControl {
            maximum_bitstream_size: budget,
        };
        let mut count = 0;
        let capacity = budget * 2 + 65536;
        unsafe {
            check(
                (self.api.encoder_encode_cpu)(self.codec, planes, &rc),
                "encode",
            )?;
            // The C packetizer requires a sufficiently large array and byte buffer.
            // With a single packet at this boundary, both sizes are known before writing.
            check(
                (self.api.encoder_compute_num_packets)(self.codec, capacity, &mut count),
                "packet count",
            )?;
            ensure!(count == 1, "PyroWave frame exceeded its packet budget");
            let mut packet = Packet { offset: 0, size: 0 };
            let mut bytes = vec![0; capacity];
            check(
                (self.api.encoder_packetize)(
                    self.codec,
                    &mut packet,
                    capacity,
                    &mut count,
                    bytes.as_mut_ptr(),
                    capacity,
                ),
                "packetization",
            )?;
            ensure!(
                count == 1 && packet.offset == 0 && (8..=capacity).contains(&packet.size),
                "invalid PyroWave output"
            );
            bytes.truncate(packet.size);
            Ok(bytes)
        }
    }

    pub fn decode(&mut self, bytes: &[u8], planes: &Planes) -> ResultType<()> {
        let _device = DEVICE.lock().unwrap();
        unsafe {
            (self.api.decoder_clear)(self.codec);
            check(
                (self.api.decoder_push_packet)(self.codec, bytes.as_ptr(), bytes.len()),
                "packet",
            )?;
            ensure!(
                (self.api.decoder_decode_is_ready)(self.codec, false),
                "incomplete PyroWave frame"
            );
            check(
                (self.api.decoder_decode_cpu_buffer_synchronous)(self.codec, planes),
                "decode",
            )
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _device = DEVICE.lock().unwrap();
        unsafe {
            if self.encode {
                (self.api.encoder_destroy)(self.codec)
            } else {
                (self.api.decoder_destroy)(self.codec)
            }
        }
    }
}
