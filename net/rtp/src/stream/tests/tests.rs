// GStreamer RTP Stream Payloader / Depayloader - unit tests
//
// Copyright (C) 2026 Tim-Philipp Müller <tim centricular com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use crate::tests::{
    ExpectedBuffer, ExpectedPacket, Liveness, Source, run_test_pipeline_full_and_validate_data,
};

use std::sync::Mutex;

fn init() {
    use std::sync::Once;
    static INIT: Once = Once::new();

    INIT.call_once(|| {
        gst::init().unwrap();
        crate::plugin_register_static().expect("rtp stream test");
    });
}

#[test]
fn test_rtp_stream_depay_repay() {
    init();

    // gst-launch-1.0 audiotestsrc samplesperbuffer=480 num-buffers=100 wave=ticks \
    //   ! audio/x-raw,rate=48000,channels=2 ! opusenc frame-size=60 ! rtpopuspay2 \
    //   ! rtpstreampay ! gdppay ! filesink location=opus-rtp-stream.gdp -v
    const GDP_DATA: &[u8] = include_bytes!("opus-rtp-stream.gdp").as_slice();

    let buffers_source = Source::buffers_from_gdp(GDP_DATA);

    // we switch the depay/pay roles in this case as the intermediary format is RTP that way
    let pay = "rtpstreamdepay2";
    let depay = "rtpstreampay2";

    let pay_info = [
        // size, ts, flags
        (491usize, 0u64, 0u32, gst::BufferFlags::DISCONT),
        (491, 53500000, 2568, gst::BufferFlags::empty()),
        (491, 113500000, 5448, gst::BufferFlags::empty()),
        (491, 173500000, 8328, gst::BufferFlags::empty()),
        (491, 233500000, 11208, gst::BufferFlags::empty()),
        (491, 293500000, 14088, gst::BufferFlags::empty()),
        (20, 353500000, 16968, gst::BufferFlags::empty()),
        (20, 413500000, 19848, gst::BufferFlags::empty()),
        (20, 473500000, 22728, gst::BufferFlags::empty()),
        (20, 533500000, 25608, gst::BufferFlags::empty()),
        (20, 593500000, 28488, gst::BufferFlags::empty()),
        (20, 653500000, 31368, gst::BufferFlags::empty()),
        (20, 713500000, 34248, gst::BufferFlags::empty()),
        (20, 773500000, 37128, gst::BufferFlags::empty()),
        (20, 833500000, 40008, gst::BufferFlags::empty()),
        (20, 893500000, 42888, gst::BufferFlags::empty()),
        (336, 953500000, 45768, gst::BufferFlags::empty()),
    ];

    let mut expected_pay = Vec::with_capacity(17);
    for (i, info) in pay_info.iter().enumerate() {
        expected_pay.push(vec![
            ExpectedPacket::builder()
                .size(info.0)
                .pts(gst::ClockTime::from_nseconds(info.1))
                .rtp_time(info.2)
                .flags(info.3)
                .marker_bit(i == 0)
                .build(),
        ]);
    }

    let mut expected_depay = Vec::with_capacity(17);
    for info in pay_info.iter() {
        expected_depay.push(vec![
            ExpectedBuffer::builder()
                .size(2 + info.0)
                .pts(gst::ClockTime::from_nseconds(info.1))
                .flags(info.3)
                .build(),
        ]);
    }

    let expected_depay_caps = gst::Caps::builder("application/x-rtp-stream")
        .field("media", "audio")
        .field("encoding-name", "OPUS")
        .field("clock-rate", 48000i32)
        .field("sprop-stereo", "1")
        .field("encoding-params", "2")
        .field("sprop-maxcapturerate", "48000")
        .field("ssrc", 3814228009u32)
        .field("payload", 96i32)
        .build();

    let collect_data = Mutex::new(vec![]);

    run_test_pipeline_full_and_validate_data(
        buffers_source,
        pay,
        depay,
        expected_pay,
        expected_depay,
        Some(expected_depay_caps),
        Liveness::NonLive,
        |data, _, _| {
            collect_data.lock().unwrap().extend_from_slice(data);

            if data.len() < 3 || data[2] != 0x80 || data[3] & 0x7f != 96 {
                anyhow::bail!("Expected 2 bytes size + RTP header with pt 96, got {data:02x?}")
            } else {
                Ok(())
            }
        },
    );

    // This is the depayloaded and repayloaded RTP stream data
    let output_stream = collect_data.lock().unwrap();

    // Grab just the raw input stream data from the GDP
    let mut input_stream = vec![];
    {
        use crate::gdp;

        use std::io::Cursor;

        let items = gdp::ItemIter::new(Cursor::new(&GDP_DATA));

        for item in items {
            if let gdp::Item::Buffer(buffer) = item {
                let map = buffer.map_readable().unwrap();
                input_stream.extend_from_slice(&map);
            }
        }
    }

    assert_eq!(input_stream.len(), output_stream.len());

    assert_eq!(input_stream, *output_stream);
}
