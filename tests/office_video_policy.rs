//! Standalone runner for the actual production policy/controller unit tests.
//! rustc --edition=2021 --test tests/office_video_policy.rs -o <output.exe>
//! Only platform/protobuf plumbing is stubbed; no policy logic is copied.
#![allow(dead_code)]
extern crate self as hbb_common;
extern crate self as scrap;

use std::collections::HashMap;

#[derive(Debug, PartialEq)]
pub enum CodecFormat {
    VP8,
    VP9,
    AV1,
    H264,
    H265,
}

#[path = "../libs/scrap/src/common/codec_policy.rs"]
pub mod codec_policy;
pub mod codec {
    pub use crate::codec_policy::{Quality, BR_BALANCED, BR_BEST, BR_SPEED};
}

struct Config;
impl Config {
    fn get_option(_: &str) -> String {
        String::new()
    }
}

enum ImageQuality {
    Balanced,
    Low,
    Best,
}
impl ImageQuality {
    fn value(&self) -> i32 {
        match self {
            Self::Balanced => 2,
            Self::Low => 3,
            Self::Best => 4,
        }
    }
}

pub fn get_time() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

#[path = "../src/server/video_qos.rs"]
mod video_qos;
