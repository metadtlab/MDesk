use std::{cell::RefCell, io};
use zstd::bulk::Compressor;

// The library supports regular compression levels from 1 up to ZSTD_maxCLevel(),
// which is currently 22. Levels >= 20
// Default level is ZSTD_CLEVEL_DEFAULT==3.
// value 0 means default, which is controlled by ZSTD_CLEVEL_DEFAULT
thread_local! {
    static COMPRESSOR: RefCell<io::Result<Compressor<'static>>> = RefCell::new(Compressor::new(crate::config::COMPRESS_LEVEL));
    // File transfer favors latency/throughput; keep other consumers' level unchanged.
    static FILE_COMPRESSOR: RefCell<io::Result<Compressor<'static>>> = RefCell::new(Compressor::new(1));
}

pub fn compress(data: &[u8]) -> Vec<u8> {
    COMPRESSOR.with(|c| compress_with(data, c))
}

pub fn compress_file(data: &[u8]) -> Vec<u8> {
    FILE_COMPRESSOR.with(|c| compress_with(data, c))
}

fn compress_with(data: &[u8], c: &RefCell<io::Result<Compressor<'static>>>) -> Vec<u8> {
    let mut out = Vec::new();
    if let Ok(mut c) = c.try_borrow_mut() {
        match &mut *c {
            Ok(c) => match c.compress(data) {
                Ok(res) => out = res,
                Err(err) => {
                    crate::log::debug!("Failed to compress: {}", err);
                }
            },
            Err(err) => {
                crate::log::debug!("Failed to get compressor: {}", err);
            }
        }
    }
    out
}

pub fn decompress(data: &[u8]) -> Vec<u8> {
    zstd::decode_all(data).unwrap_or_default()
}

/// Bound both allocation and output for protocol fields with a known size.
pub fn decompress_exact(data: &[u8], expected: usize) -> io::Result<Vec<u8>> {
    let result = zstd::bulk::decompress(data, expected)?;
    if result.len() != expected {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected decompressed size"));
    }
    Ok(result)
}
