//! Camera telemetry records and stage tables: phone timing, stage names, the latency event. The
//! 10 Hz reporter that fills them is camera-windows' `telemetry`.

use crate::spsc::SpscRing;
pub use logging::percentile::{Pct, pct};
pub use logging::telemetry::{ClockEstimate, StageSummary};

/// Phone-side timestamps for one frame (phone mach_continuous_time, us).
#[derive(Clone, Copy, Default, Debug)]
pub struct PhoneTiming {
    pub frame_id: u64,
    pub capture_pts_us: u64,
    pub capture_callback_us: u64,
    pub encode_submit_us: u64,
    pub encode_output_us: u64,
    pub encode_complete_us: u64,
    pub first_byte_send_us: u64,
    pub last_byte_send_us: u64,
    pub frame_bytes: u32,
    pub is_idr: u8,
    pub slice_count: u8,
}
pub type PhoneTimingRing = SpscRing<PhoneTiming, 1024>;

pub const WARMUP_FRAMES: u64 = 120;

pub const S_XFER: usize = 0;
pub const S_BOUNDARY: usize = 1;
pub const S_TO_DECODE: usize = 2;
pub const S_DECODE_SUBMIT: usize = 3;
pub const S_TO_MAPPER: usize = 4;
pub const S_DECODE_WAIT: usize = 5;
pub const S_MAP: usize = 6;
pub const S_DMA_CPU: usize = 7;
pub const S_DMA_GPU: usize = 8;
pub const S_PUB_DS: usize = 9;
pub const S_PUB_MF: usize = 10;
pub const S_OURS_LAST: usize = 11;
pub const S_OURS_FIRST: usize = 12;
pub const S_CONS_DS: usize = 13;
pub const S_CONS_MF: usize = 14;
pub const S_PHONE_ISP: usize = 15;
pub const S_PHONE_APP: usize = 16;
pub const S_PHONE_ENCODE: usize = 17;
pub const S_PHONE_SEND: usize = 18;
pub const S_USB_ABS: usize = 19;
pub const S_GLASS_PUB: usize = 20;
pub const S_PIC_DROP: usize = 21;
pub const S_RESYNC: usize = 22;
pub const S_COUNT: usize = 23;

/// Stage names in the once-a-second latency event (short, lower case, stable).
pub const EVENT_NAMES: [&str; S_COUNT] = [
    "recv first to last byte",
    "boundary wait",
    "au to decode thread",
    "parse and decode submit",
    "submit to mapper",
    "decode completion",
    "map",
    "dma cpu",
    "dma gpu",
    "map to published ds",
    "map to published mf",
    "last byte to publish",
    "first byte to publish",
    "published to ds consumed",
    "published to mf delivered",
    "phone isp",
    "phone delegate to encode submit",
    "phone encode",
    "phone encode out to sent",
    "usb and relay",
    "glass to publish",
    "picture dropped",
    "drop to idr resync",
];

/// The latency event JSON; stages without samples are left out, negative samples count as 0.
pub fn latency_event(windows: &[&[f64]]) -> String {
    use logging::latency::{Stage, json};
    let mut stages = Vec::new();
    for (s, w) in windows.iter().enumerate().take(S_COUNT) {
        if w.is_empty() {
            continue;
        }
        let mut us: Vec<u64> = w
            .iter()
            .map(|x| if *x > 0.0 { x.round() as u64 } else { 0 })
            .collect();
        stages.push(Stage::from_samples(EVENT_NAMES[s], &mut us));
    }
    json("camera", &stages)
}

pub const NAMES: [&str; S_COUNT] = [
    "recv first->last byte",
    "boundary wait",
    "AU -> decode thread",
    "parse+decode submit",
    "submit -> mapper",
    "decode completion",
    "map",
    "DMA (cpu)",
    "DMA (gpu events)",
    "map -> published DS",
    "map -> published MF",
    "OURS last byte->publish",
    "OURS first byte->publish",
    "published -> DS consumed",
    "published -> MF delivered",
    "phone PTS->delegate (ISP)",
    "phone delegate->enc submit",
    "phone encode",
    "phone enc out->sent",
    "USB+AMDS (abs, +-clk)",
    "GLASS->publish (abs, +-clk)",
    "picture dropped (age)",
    "AU drop -> IDR resync",
];


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_event_skips_empty_stages_and_clamps_negatives() {
        let ours = [1812.0, 2455.0, 3568.0];
        let glass = [-5.0, 40_000.0];
        let mut w: Vec<&[f64]> = vec![&[]; S_COUNT];
        w[S_OURS_LAST] = &ours;
        w[S_GLASS_PUB] = &glass;
        let j = latency_event(&w);
        assert_eq!(
            j,
            r#"{"feature":"camera","stages":[{"name":"last byte to publish","p50_us":2455,"p99_us":3568,"max_us":3568,"n":3},{"name":"glass to publish","p50_us":0,"p99_us":40000,"max_us":40000,"n":2}]}"#
        );
        assert!(
            EVENT_NAMES
                .iter()
                .all(|n| n.chars().all(|c| c.is_ascii_lowercase() || c == ' '))
        );
    }
}
