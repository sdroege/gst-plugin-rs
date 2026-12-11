// Copyright (C) 2019 Sebastian Dröge <sebastian@centricular.com>
// Copyright (C) 2021 Jan Schmidt <jan@centricular.com>
//
// This Source Code Form is subject to the terms of the Mozilla Public License, v2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at
// <https://mozilla.org/MPL/2.0/>.
//
// SPDX-License-Identifier: MPL-2.0

use gst::debug;
use gst::prelude::*;

use std::sync::LazyLock;
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

const LATENCY: gst::ClockTime = gst::ClockTime::from_mseconds(10);

const WAIT_DEADLINE: Duration = Duration::from_secs(30);

static TEST_CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "fallbackswitch-test",
        gst::DebugColorFlags::empty(),
        Some("fallbackswitch test"),
    )
});

fn init() {
    use std::sync::Once;
    static INIT: Once = Once::new();

    INIT.call_once(|| {
        gst::init().unwrap();
        gstfallbackswitch::plugin_register_static().expect("gstfallbackswitch test");
    });
}

macro_rules! assert_fallback_buffer {
    ($buffer:expr, $ts:expr) => {
        assert_eq!($buffer.pts(), $ts);
        assert_eq!($buffer.size(), 160 * 120 * 4);
    };
}

macro_rules! assert_buffer {
    ($buffer:expr, $ts:expr) => {
        assert_eq!($buffer.pts(), $ts);
        assert_eq!($buffer.size(), 320 * 240 * 4);
    };
}

#[test]
fn test_no_fallback_no_drops() {
    let pipeline = setup_pipeline(None, None, None);

    push_buffer(&pipeline, gst::ClockTime::ZERO);
    advance_clock(&pipeline, gst::ClockTime::ZERO + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(gst::ClockTime::ZERO));

    push_buffer(&pipeline, 1.seconds());
    advance_clock(&pipeline, 1.seconds() + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(gst::ClockTime::SECOND));

    push_buffer(&pipeline, 2.seconds());
    advance_clock(&pipeline, 2.seconds() + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(2.seconds()));

    push_eos(&pipeline);
    wait_eos(&pipeline);

    stop_pipeline(pipeline);
}

#[test]
fn test_no_drops_live() {
    test_no_drops(true);
}

#[test]
fn test_no_drops_not_live() {
    test_no_drops(false);
}

fn test_no_drops(live: bool) {
    let pipeline = setup_pipeline(Some(live), None, None);

    push_buffer(&pipeline, gst::ClockTime::ZERO);
    push_fallback_buffer(&pipeline, gst::ClockTime::ZERO);
    advance_clock(&pipeline, gst::ClockTime::ZERO + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(gst::ClockTime::ZERO));

    push_fallback_buffer(&pipeline, 1.seconds());
    push_buffer(&pipeline, 1.seconds());
    advance_clock(&pipeline, 1.seconds() + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(gst::ClockTime::SECOND));

    push_buffer(&pipeline, 2.seconds());
    push_fallback_buffer(&pipeline, 2.seconds());
    advance_clock(&pipeline, 2.seconds() + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(2.seconds()));

    // EOS on the fallback should not be required
    push_eos(&pipeline);
    wait_eos(&pipeline);

    stop_pipeline(pipeline);
}

#[test]
fn test_no_drops_but_no_fallback_frames_live() {
    test_no_drops_but_no_fallback_frames(true);
}

#[test]
fn test_no_drops_but_no_fallback_frames_not_live() {
    test_no_drops_but_no_fallback_frames(false);
}

fn test_no_drops_but_no_fallback_frames(live: bool) {
    let pipeline = setup_pipeline(Some(live), None, None);

    push_buffer(&pipeline, gst::ClockTime::ZERO);
    // +10ms needed here because the immediate timeout will be always at running time 0, but
    // aggregator also adds the latency to it so we end up at 10ms instead.
    advance_clock(&pipeline, LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(gst::ClockTime::ZERO));

    push_buffer(&pipeline, 1.seconds());
    advance_clock(&pipeline, 1.seconds() + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(gst::ClockTime::SECOND));

    push_buffer(&pipeline, 2.seconds());
    advance_clock(&pipeline, 2.seconds() + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(2.seconds()));

    // EOS on the fallback should not be required
    push_eos(&pipeline);
    wait_eos(&pipeline);

    stop_pipeline(pipeline);
}

#[test]
fn test_short_drop_live() {
    test_short_drop(true);
}

#[test]
fn test_short_drop_not_live() {
    test_short_drop(false);
}

fn test_short_drop(live: bool) {
    let pipeline = setup_pipeline(Some(live), None, None);

    push_buffer(&pipeline, gst::ClockTime::ZERO);
    push_fallback_buffer(&pipeline, gst::ClockTime::ZERO);
    advance_clock(&pipeline, gst::ClockTime::ZERO + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(gst::ClockTime::ZERO));

    // Main has no frame at 1s, but the fallback timeout has not expired
    // yet. The fallback 1s frame must stay parked on its inactive-pad
    // wait instead of being output.
    push_fallback_buffer(&pipeline, 1.seconds());
    advance_clock(&pipeline, 1.seconds() + 10.mseconds());

    push_fallback_buffer(&pipeline, 2.seconds());
    push_buffer(&pipeline, 2.seconds());
    advance_clock(&pipeline, 2.seconds() + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(2.seconds()));

    push_eos(&pipeline);
    push_fallback_eos(&pipeline);
    wait_eos(&pipeline);

    stop_pipeline(pipeline);
}

#[test]
fn test_long_drop_and_eos_live() {
    test_long_drop_and_eos(true);
}

#[test]
fn test_long_drop_and_eos_not_live() {
    test_long_drop_and_eos(false);
}

fn test_long_drop_and_eos(live: bool) {
    let pipeline = setup_pipeline(Some(live), None, None);

    // Produce the first frame
    push_buffer(&pipeline, gst::ClockTime::ZERO);
    push_fallback_buffer(&pipeline, gst::ClockTime::ZERO);
    advance_clock(&pipeline, gst::ClockTime::ZERO + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(gst::ClockTime::ZERO));

    // Produce a second frame but only from the fallback source
    push_fallback_buffer(&pipeline, 1.seconds());
    advance_clock(&pipeline, 1.seconds() + 10.mseconds());

    // Produce a third frame but only from the fallback source
    push_fallback_buffer(&pipeline, 2.seconds());
    advance_clock(&pipeline, 2.seconds() + 10.mseconds());

    // Produce a fourth frame but only from the fallback source
    // The timeout has expired, so this frame is trailing and dropped
    push_fallback_buffer(&pipeline, 3.seconds());
    advance_clock(&pipeline, 3.seconds() + 10.mseconds());

    // Produce a fifth frame but only from the fallback source
    // This should be output now
    push_fallback_buffer(&pipeline, 4.seconds());
    advance_clock(&pipeline, 4.seconds() + 10.mseconds());
    let buffer = pull_buffer(&pipeline);
    assert_fallback_buffer!(buffer, Some(4.seconds()));

    // Wait for EOS to arrive at appsink
    push_eos(&pipeline);
    push_fallback_eos(&pipeline);
    wait_eos(&pipeline);

    stop_pipeline(pipeline);
}

#[test]
fn test_long_drop_and_recover_live() {
    test_long_drop_and_recover(true);
}

#[test]
fn test_long_drop_and_recover_not_live() {
    test_long_drop_and_recover(false);
}

fn test_long_drop_and_recover(live: bool) {
    let pipeline = setup_pipeline(Some(live), None, None);
    let switch = pipeline.by_name("switch").unwrap();
    let mainsink = switch.static_pad("sink_0").unwrap();

    // Produce the first frame
    push_buffer(&pipeline, gst::ClockTime::ZERO);
    push_fallback_buffer(&pipeline, gst::ClockTime::ZERO);
    advance_clock(&pipeline, gst::ClockTime::ZERO + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(gst::ClockTime::ZERO));
    assert!(mainsink.property::<bool>("is-healthy"));

    // Produce a second frame but only from the fallback source
    push_fallback_buffer(&pipeline, 1.seconds());
    advance_clock(&pipeline, 1.seconds() + 10.mseconds());

    // Produce a third frame but only from the fallback source
    push_fallback_buffer(&pipeline, 2.seconds());
    advance_clock(&pipeline, 2.seconds() + 10.mseconds());

    // Produce a fourth frame but only from the fallback source
    // The timeout has expired, so this frame is trailing and dropped
    push_fallback_buffer(&pipeline, 3.seconds());
    advance_clock(&pipeline, 3.seconds() + 10.mseconds());

    // Produce a fifth frame but only from the fallback source
    // This should be output now
    push_fallback_buffer(&pipeline, 4.seconds());
    advance_clock(&pipeline, 4.seconds() + 10.mseconds());
    let buffer = pull_buffer(&pipeline);
    assert_fallback_buffer!(buffer, Some(4.seconds()));

    // Produce a sixth frame from the normal source, which
    // will make it healthy again
    push_buffer(&pipeline, 5.seconds());
    advance_clock(&pipeline, 5.seconds() + 10.mseconds());
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(5.seconds()));
    assert!(mainsink.property::<bool>("is-healthy"));
    drop(mainsink);
    drop(switch);

    // Produce a seventh frame from the normal source but no fallback.
    // This should still be output immediately
    push_buffer(&pipeline, 6.seconds());
    advance_clock(&pipeline, 6.seconds() + 10.mseconds());
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(6.seconds()));

    // Produce a eight frame from the normal source
    push_buffer(&pipeline, 7.seconds());
    push_fallback_buffer(&pipeline, 7.seconds());
    advance_clock(&pipeline, 7.seconds() + 10.mseconds());
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(7.seconds()));

    // Wait for EOS to arrive at appsink
    push_eos(&pipeline);
    push_fallback_eos(&pipeline);
    wait_eos(&pipeline);

    stop_pipeline(pipeline);
}

// After a stall the higher-priority source can resume with a backlog that
// is still behind the current output position, e.g. when it keeps its
// running time across the stall instead of re-anchoring it. Those stale
// buffers must not switch the output away from the working fallback pad,
// but the switch must happen as soon as the data has caught up.
#[test]
fn test_stale_backlog_does_not_displace_fallback_live() {
    test_stale_backlog_does_not_displace_fallback(true);
}

#[test]
fn test_stale_backlog_does_not_displace_fallback_not_live() {
    test_stale_backlog_does_not_displace_fallback(false);
}

fn test_stale_backlog_does_not_displace_fallback(live: bool) {
    let pipeline = setup_pipeline(Some(live), None, None);
    let switch = pipeline.by_name("switch").unwrap();
    let mainsink = switch.static_pad("sink_0").unwrap();
    let fallbacksink = switch.static_pad("sink_1").unwrap();

    // Output the first frame from the main source, then stall it.
    push_buffer(&pipeline, gst::ClockTime::ZERO);
    push_fallback_buffer(&pipeline, gst::ClockTime::ZERO);
    advance_clock(&pipeline, gst::ClockTime::ZERO + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(gst::ClockTime::ZERO));

    // Only the fallback delivers frames, the timeout expires and the
    // fallback takes over.
    push_fallback_buffer(&pipeline, 1.seconds());
    advance_clock(&pipeline, 1.seconds() + 10.mseconds());
    push_fallback_buffer(&pipeline, 2.seconds());
    advance_clock(&pipeline, 2.seconds() + 10.mseconds());
    push_fallback_buffer(&pipeline, 3.seconds());
    advance_clock(&pipeline, 3.seconds() + 10.mseconds());
    push_fallback_buffer(&pipeline, 4.seconds());
    advance_clock(&pipeline, 4.seconds() + 10.mseconds());
    let buffer = pull_buffer(&pipeline);
    assert_fallback_buffer!(buffer, Some(4.seconds()));
    assert_eq!(
        switch.property::<Option<gst::Pad>>("active-pad").as_ref(),
        Some(&fallbacksink)
    );

    // The main source recovers, but only with its stale backlog from
    // before the stall: the last frame starts before the output position
    // even though it ends after it, and would be dropped as trailing after
    // a switch. All backlog frames start so far behind the output that
    // their start plus the timeout is still behind it, so they do not turn
    // the pad healthy again. Only the last frame does, which syncs this
    // test on its processing before the clock advances further.
    push_buffer(&pipeline, 500.mseconds());
    push_buffer(&pipeline, 900.mseconds());
    push_buffer_with_duration(&pipeline, 3.seconds() + 990.mseconds(), Some(20.mseconds()));
    wait_until_healthy(&mainsink, true);

    // The fallback must keep producing output.
    push_fallback_buffer(&pipeline, 5.seconds());
    advance_clock(&pipeline, 5.seconds() + 10.mseconds());
    let buffer = pull_buffer(&pipeline);
    assert_fallback_buffer!(buffer, Some(5.seconds()));
    assert_eq!(
        switch.property::<Option<gst::Pad>>("active-pad").as_ref(),
        Some(&fallbacksink)
    );

    // Once the main source has caught up it takes over again, well before
    // the straddling buffer's trailing wait would have expired at output +
    // timeout (7s): it must not stall the main pad's stream.
    push_buffer(&pipeline, 6.seconds());
    advance_clock(&pipeline, 6.seconds() + 10.mseconds());
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(6.seconds()));
    assert_eq!(
        switch.property::<Option<gst::Pad>>("active-pad").as_ref(),
        Some(&mainsink)
    );

    push_eos(&pipeline);
    push_fallback_eos(&pipeline);
    wait_eos(&pipeline);

    drop(mainsink);
    drop(fallbacksink);
    drop(switch);

    stop_pipeline(pipeline);
}

#[test]
fn test_phase_shifted_main_takes_over_again_live() {
    test_phase_shifted_main_takes_over_again(true, Some(1.seconds()));
}

#[test]
fn test_phase_shifted_main_takes_over_again_not_live() {
    test_phase_shifted_main_takes_over_again(false, Some(1.seconds()));
}

#[test]
fn test_duration_less_main_takes_over_again_live() {
    test_phase_shifted_main_takes_over_again(true, None);
}

#[test]
fn test_duration_less_main_takes_over_again_not_live() {
    test_phase_shifted_main_takes_over_again(false, None);
}

// A recovered main source with a steady phase shift behind the output must
// not stay locked out of the active pad forever. This also works without
// buffer durations, whose frames end where they start and so can never
// reach the output position.
fn test_phase_shifted_main_takes_over_again(live: bool, duration: Option<gst::ClockTime>) {
    let pipeline = setup_pipeline(Some(live), None, None);
    let switch = pipeline.by_name("switch").unwrap();
    let mainsink = switch.static_pad("sink_0").unwrap();
    let fallbacksink = switch.static_pad("sink_1").unwrap();

    // Output the first frame from the main source, then stall it.
    push_buffer(&pipeline, gst::ClockTime::ZERO);
    push_fallback_buffer(&pipeline, gst::ClockTime::ZERO);
    advance_clock(&pipeline, gst::ClockTime::ZERO + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(gst::ClockTime::ZERO));

    // Only the fallback delivers frames, the timeout expires and the
    // fallback takes over.
    push_fallback_buffer(&pipeline, 1.seconds());
    advance_clock(&pipeline, 1.seconds() + 10.mseconds());
    push_fallback_buffer(&pipeline, 2.seconds());
    advance_clock(&pipeline, 2.seconds() + 10.mseconds());
    push_fallback_buffer(&pipeline, 3.seconds());
    advance_clock(&pipeline, 3.seconds() + 10.mseconds());
    push_fallback_buffer(&pipeline, 4.seconds());
    advance_clock(&pipeline, 4.seconds() + 10.mseconds());
    let buffer = pull_buffer(&pipeline);
    assert_fallback_buffer!(buffer, Some(4.seconds()));
    assert_eq!(
        switch.property::<Option<gst::Pad>>("active-pad").as_ref(),
        Some(&fallbacksink)
    );

    // The main source recovers, but its frames consistently start 1ms
    // behind the output position. The first one must be processed before
    // anything else happens so that it is recorded as the start of the
    // recovered stream.
    wait_until_healthy(&mainsink, false);
    push_buffer_with_duration(&pipeline, 3.seconds() + 999.mseconds(), duration);
    wait_until_healthy(&mainsink, true);

    // The fallback must keep producing output.
    push_fallback_buffer(&pipeline, 5.seconds());
    advance_clock(&pipeline, 5.seconds() + 10.mseconds());
    let buffer = pull_buffer(&pipeline);
    assert_fallback_buffer!(buffer, Some(5.seconds()));
    assert_eq!(
        switch.property::<Option<gst::Pad>>("active-pad").as_ref(),
        Some(&fallbacksink)
    );

    // The next frame also starts before the output, but it arrives in real
    // time behind the previous one: the stream is flowing again, so the
    // switch happens even though this frame is trailing and gets dropped.
    // Without that rule the main pad would stay locked out as long as the
    // phase shift lasts, since the fallback keeps the output from timing
    // out.
    push_buffer_with_duration(&pipeline, 4.seconds() + 999.mseconds(), duration);
    wait_active_pad(&pipeline, &mainsink);

    // The frame after that is not trailing anymore and gets output.
    push_buffer_with_duration(&pipeline, 5.seconds() + 999.mseconds(), duration);
    advance_clock(&pipeline, 6.seconds() + 10.mseconds());
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(5.seconds() + 999.mseconds()));

    // The main source has now taken over and keeps producing output.
    push_buffer_with_duration(&pipeline, 6.seconds() + 999.mseconds(), duration);
    advance_clock(&pipeline, 6.seconds() + 999.mseconds() + 10.mseconds());
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(6.seconds() + 999.mseconds()));
    assert_eq!(
        switch.property::<Option<gst::Pad>>("active-pad").as_ref(),
        Some(&mainsink)
    );

    push_eos(&pipeline);
    push_fallback_eos(&pipeline);
    wait_eos(&pipeline);

    drop(mainsink);
    drop(fallbacksink);
    drop(switch);

    stop_pipeline(pipeline);
}

#[test]
fn test_far_behind_main_does_not_take_over() {
    let pipeline = setup_pipeline(Some(true), None, None);
    let switch = pipeline.by_name("switch").unwrap();
    let mainsink = switch.static_pad("sink_0").unwrap();
    let fallbacksink = switch.static_pad("sink_1").unwrap();

    // Output the first frame from the main source, then stall it.
    push_buffer(&pipeline, gst::ClockTime::ZERO);
    push_fallback_buffer(&pipeline, gst::ClockTime::ZERO);
    advance_clock(&pipeline, gst::ClockTime::ZERO + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(gst::ClockTime::ZERO));

    // Only the fallback delivers frames, the timeout expires and the
    // fallback takes over.
    push_fallback_buffer(&pipeline, 1.seconds());
    advance_clock(&pipeline, 1.seconds() + 10.mseconds());
    push_fallback_buffer(&pipeline, 2.seconds());
    advance_clock(&pipeline, 2.seconds() + 10.mseconds());
    push_fallback_buffer(&pipeline, 3.seconds());
    advance_clock(&pipeline, 3.seconds() + 10.mseconds());
    push_fallback_buffer(&pipeline, 4.seconds());
    advance_clock(&pipeline, 4.seconds() + 10.mseconds());
    let buffer = pull_buffer(&pipeline);
    assert_fallback_buffer!(buffer, Some(4.seconds()));
    assert_eq!(
        switch.property::<Option<gst::Pad>>("active-pad").as_ref(),
        Some(&fallbacksink)
    );

    wait_until_healthy(&mainsink, false);

    // The main source delivers one frame that is processed (turning the pad
    // healthy), then one far behind the output that is not (turning it
    // unhealthy again, which also syncs its processing).
    push_buffer(&pipeline, 3.seconds() + 999.mseconds());
    wait_until_healthy(&mainsink, true);
    push_buffer(&pipeline, 750.mseconds());
    wait_until_healthy(&mainsink, false);

    // The fallback must keep producing output.
    push_fallback_buffer(&pipeline, 5.seconds());
    advance_clock(&pipeline, 5.seconds() + 10.mseconds());
    let buffer = pull_buffer(&pipeline);
    assert_fallback_buffer!(buffer, Some(5.seconds()));
    push_fallback_buffer(&pipeline, 6.seconds());
    advance_clock(&pipeline, 6.seconds() + 10.mseconds());
    let buffer = pull_buffer(&pipeline);
    assert_fallback_buffer!(buffer, Some(6.seconds()));

    // A main frame 1s after the previous one in stream time but delivered
    // 2s later advances at half speed while starting far behind the
    // output: at that pace it would catch up only after more than a
    // timeout, so it must not switch. The frame behind it is close to the
    // output but arrives in the same instant, so it shows no real-time
    // flow either. Processing it turns the pad healthy, which shows the
    // frame before was processed.
    push_buffer(&pipeline, 1.seconds() + 750.mseconds());
    push_buffer(&pipeline, 4.seconds() + 999.mseconds());
    wait_until_healthy(&mainsink, true);
    assert_eq!(
        switch.property::<Option<gst::Pad>>("active-pad").as_ref(),
        Some(&fallbacksink)
    );

    push_eos(&pipeline);
    push_fallback_eos(&pipeline);
    wait_eos(&pipeline);

    drop(mainsink);
    drop(fallbacksink);
    drop(switch);

    stop_pipeline(pipeline);
}

// A main stream whose timestamps advance slower than real time must not
// take over from the working fallback even when it starts less than a
// timeout behind the output: at that pace it would catch up only after
// more than a timeout, freezing the output beyond the takeover timeout.
#[test]
fn test_half_speed_main_does_not_take_over() {
    let pipeline = setup_pipeline(Some(true), None, None);
    let switch = pipeline.by_name("switch").unwrap();
    let mainsink = switch.static_pad("sink_0").unwrap();
    let fallbacksink = switch.static_pad("sink_1").unwrap();

    // Output the first frame from the main source, then stall it.
    push_buffer(&pipeline, gst::ClockTime::ZERO);
    push_fallback_buffer(&pipeline, gst::ClockTime::ZERO);
    advance_clock(&pipeline, gst::ClockTime::ZERO + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(gst::ClockTime::ZERO));

    // Only the fallback delivers frames, the timeout expires and the
    // fallback takes over.
    push_fallback_buffer(&pipeline, 1.seconds());
    advance_clock(&pipeline, 1.seconds() + 10.mseconds());
    push_fallback_buffer(&pipeline, 2.seconds());
    advance_clock(&pipeline, 2.seconds() + 10.mseconds());
    push_fallback_buffer(&pipeline, 3.seconds());
    advance_clock(&pipeline, 3.seconds() + 10.mseconds());
    push_fallback_buffer(&pipeline, 4.seconds());
    advance_clock(&pipeline, 4.seconds() + 10.mseconds());
    let buffer = pull_buffer(&pipeline);
    assert_fallback_buffer!(buffer, Some(4.seconds()));
    assert_eq!(
        switch.property::<Option<gst::Pad>>("active-pad").as_ref(),
        Some(&fallbacksink)
    );

    // The main source delivers one frame that turns the pad healthy, one
    // far behind that turns it unhealthy again, and one advancing at half
    // real time. The last one starts less than a timeout behind the output
    // but would catch up only after more than a timeout, so it must not
    // take over; its health change shows it was processed, the active pad
    // shows it did not switch.
    wait_until_healthy(&mainsink, false);
    push_buffer(&pipeline, 3.seconds() + 999.mseconds());
    wait_until_healthy(&mainsink, true);
    advance_clock(&pipeline, 5.seconds() + 10.mseconds());
    push_buffer(&pipeline, 1.seconds());
    wait_until_healthy(&mainsink, false);
    advance_clock(&pipeline, 6.seconds() + 10.mseconds());
    push_buffer(&pipeline, 1.seconds() + 500.mseconds());
    wait_until_healthy(&mainsink, true);
    assert_eq!(
        switch.property::<Option<gst::Pad>>("active-pad").as_ref(),
        Some(&fallbacksink)
    );

    push_eos(&pipeline);
    push_fallback_eos(&pipeline);
    wait_eos(&pipeline);

    drop(mainsink);
    drop(fallbacksink);
    drop(switch);

    stop_pipeline(pipeline);
}

// A held-back buffer must not take over based on a sample pair that spans
// a long stall: it shows the stall's average rate instead of the current
// flow. Like for the health state, both samples must be within one timeout
// of each other.
#[test]
fn test_stall_average_does_not_take_over() {
    let pipeline = setup_pipeline(Some(true), None, None);
    let switch = pipeline.by_name("switch").unwrap();
    let mainsink = switch.static_pad("sink_0").unwrap();
    let fallbacksink = switch.static_pad("sink_1").unwrap();

    // Output the first frame from the main source, then stall it.
    push_buffer(&pipeline, gst::ClockTime::ZERO);
    push_fallback_buffer(&pipeline, gst::ClockTime::ZERO);
    advance_clock(&pipeline, gst::ClockTime::ZERO + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(gst::ClockTime::ZERO));

    // Only the fallback delivers frames, the timeout expires and the
    // fallback takes over.
    push_fallback_buffer(&pipeline, 1.seconds());
    advance_clock(&pipeline, 1.seconds() + 10.mseconds());
    push_fallback_buffer(&pipeline, 2.seconds());
    advance_clock(&pipeline, 2.seconds() + 10.mseconds());
    push_fallback_buffer(&pipeline, 3.seconds());
    advance_clock(&pipeline, 3.seconds() + 10.mseconds());
    push_fallback_buffer(&pipeline, 4.seconds());
    advance_clock(&pipeline, 4.seconds() + 10.mseconds());
    let buffer = pull_buffer(&pipeline);
    assert_fallback_buffer!(buffer, Some(4.seconds()));
    assert_eq!(
        switch.property::<Option<gst::Pad>>("active-pad").as_ref(),
        Some(&fallbacksink)
    );

    wait_until_healthy(&mainsink, false);

    // The main source delivers a frame just behind the output, recorded as
    // the start of a measurement at a running time of 4.02s.
    push_buffer(&pipeline, 1.seconds() + 50.mseconds());
    wait_until_healthy(&mainsink, true);

    // The fallback keeps producing for 4s while main stays stalled, so the
    // stored sample becomes older than a timeout and the frame falls out
    // of the health window behind the advancing output.
    for n in 5..=8u64 {
        push_fallback_buffer(&pipeline, n.seconds());
        advance_clock(&pipeline, n.seconds() + 10.mseconds());
        let buffer = pull_buffer(&pipeline);
        assert_fallback_buffer!(buffer, Some(n.seconds()));
    }

    wait_until_healthy(&mainsink, false);

    // The first recovered main frame 4s later starts 2.95s behind the
    // output: at its measured pace it would catch up within a timeout, but
    // the sample pair spans the whole stall instead of the live flow, so
    // it must not take over. The next frame continues no stream; the
    // health changes show when each of the two was processed.
    push_buffer(&pipeline, 5.seconds() + 50.mseconds());
    wait_until_healthy(&mainsink, true);
    push_buffer(&pipeline, 5.seconds());
    wait_until_healthy(&mainsink, false);
    assert_eq!(
        switch.property::<Option<gst::Pad>>("active-pad").as_ref(),
        Some(&fallbacksink)
    );

    // The next frame continues the stream from the new sample at real-time
    // pace and within one timeout, and takes over. It is trailing and gets
    // dropped.
    advance_clock(&pipeline, 9.seconds() + 10.mseconds());
    push_buffer(&pipeline, 6.seconds());
    wait_active_pad(&pipeline, &mainsink);

    push_eos(&pipeline);
    push_fallback_eos(&pipeline);
    wait_eos(&pipeline);

    drop(mainsink);
    drop(fallbacksink);
    drop(switch);

    stop_pipeline(pipeline);
}

// A held-back buffer must not panic or wrongly take over when the running
// time moved backwards since the last one was stored, e.g. across a pause
// that re-anchored the base time.
#[test]
fn test_main_takes_over_again_after_running_time_rewind() {
    let pipeline = setup_pipeline(Some(true), None, None);
    let switch = pipeline.by_name("switch").unwrap();
    let mainsink = switch.static_pad("sink_0").unwrap();
    let fallbacksink = switch.static_pad("sink_1").unwrap();

    // Output the first frame from the main source, then stall it.
    push_buffer(&pipeline, gst::ClockTime::ZERO);
    push_fallback_buffer(&pipeline, gst::ClockTime::ZERO);
    advance_clock(&pipeline, gst::ClockTime::ZERO + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(gst::ClockTime::ZERO));

    // Only the fallback delivers frames, the timeout expires and the
    // fallback takes over.
    push_fallback_buffer(&pipeline, 1.seconds());
    advance_clock(&pipeline, 1.seconds() + 10.mseconds());
    push_fallback_buffer(&pipeline, 2.seconds());
    advance_clock(&pipeline, 2.seconds() + 10.mseconds());
    push_fallback_buffer(&pipeline, 3.seconds());
    advance_clock(&pipeline, 3.seconds() + 10.mseconds());
    push_fallback_buffer(&pipeline, 4.seconds());
    advance_clock(&pipeline, 4.seconds() + 10.mseconds());
    let buffer = pull_buffer(&pipeline);
    assert_fallback_buffer!(buffer, Some(4.seconds()));
    assert_eq!(
        switch.property::<Option<gst::Pad>>("active-pad").as_ref(),
        Some(&fallbacksink)
    );

    // The main source delivers a frame just behind the output, which is
    // stored as the held-back sample at a running time of 4.01s.
    wait_until_healthy(&mainsink, false);
    push_buffer(&pipeline, 3.seconds() + 999.mseconds());
    wait_until_healthy(&mainsink, true);

    // The element's base time moves forward by 1.01s, which moves the
    // running time back by that much, like a pipeline resuming after a
    // pause (the test clock cannot go back). The next frame continues the
    // stream, but the stored sample is from a running time in the future:
    // it must be held back and replace that sample, not compare against
    // it.
    switch.set_base_time(gst::ClockTime::SECOND + 1_010.mseconds());
    push_buffer(&pipeline, 3_999_500.useconds());

    // A frame far behind the output turns the pad unhealthy, showing that
    // the previous frame was processed at the rewound running time. The
    // frame behind it continues the stream but arrives in the same instant,
    // so it is held back too and turns the pad healthy.
    push_buffer(&pipeline, gst::ClockTime::ZERO);
    wait_until_healthy(&mainsink, false);
    push_buffer(&pipeline, 3.seconds() + 950.mseconds());
    wait_until_healthy(&mainsink, true);
    assert_eq!(
        switch.property::<Option<gst::Pad>>("active-pad").as_ref(),
        Some(&fallbacksink)
    );

    // The next frame continues the stream from the rewound running time at
    // real-time pace (0.04s stream delta within a 0.6s real-time delta) and
    // takes over. It is trailing and gets dropped.
    advance_clock(&pipeline, 4.seconds() + 610.mseconds());
    push_buffer(&pipeline, 3.seconds() + 990.mseconds());
    wait_for_parked_buffer(&pipeline);
    // The frame first waits until its own running time has passed;
    // dropping it then announces the switch to the main pad.
    advance_clock(&pipeline, 5.seconds() + 10.mseconds());
    wait_active_pad(&pipeline, &mainsink);

    // The main source has now taken over and keeps producing output.
    push_buffer(&pipeline, 4.seconds() + 990.mseconds());
    advance_clock(&pipeline, 6.seconds() + 10.mseconds());
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(4.seconds() + 990.mseconds()));

    push_eos(&pipeline);
    push_fallback_eos(&pipeline);
    wait_eos(&pipeline);

    drop(mainsink);
    drop(fallbacksink);
    drop(switch);

    stop_pipeline(pipeline);
}

#[test]
fn test_initial_timeout_live() {
    test_initial_timeout(true);
}

#[test]
fn test_initial_timeout_not_live() {
    test_initial_timeout(false);
}

fn test_initial_timeout(live: bool) {
    let pipeline = setup_pipeline(Some(live), None, None);

    // Produce the first frame but only from the fallback source
    push_fallback_buffer(&pipeline, gst::ClockTime::ZERO);
    advance_clock(&pipeline, gst::ClockTime::ZERO + LATENCY);

    // Produce a second frame but only from the fallback source
    push_fallback_buffer(&pipeline, 1.seconds());
    advance_clock(&pipeline, 1.seconds() + 10.mseconds());

    // Produce a third frame but only from the fallback source
    push_fallback_buffer(&pipeline, 2.seconds());
    advance_clock(&pipeline, 2.seconds() + 10.mseconds());

    // Produce a fourth frame but only from the fallback source
    // The timeout has expired, so this frame is trailing and dropped
    push_fallback_buffer(&pipeline, 3.seconds());
    advance_clock(&pipeline, 3.seconds() + 10.mseconds());

    // Produce a fifth frame but only from the fallback source
    // This should be output now
    push_fallback_buffer(&pipeline, 4.seconds());
    advance_clock(&pipeline, 4.seconds() + 10.mseconds());
    let buffer = pull_buffer(&pipeline);
    assert_fallback_buffer!(buffer, Some(4.seconds()));

    // Wait for EOS to arrive at appsink
    push_eos(&pipeline);
    push_fallback_eos(&pipeline);
    wait_eos(&pipeline);

    stop_pipeline(pipeline);
}

#[test]
fn test_immediate_fallback_live() {
    test_immediate_fallback(true);
}

#[test]
fn test_immediate_fallback_not_live() {
    test_immediate_fallback(false);
}

fn test_immediate_fallback(live: bool) {
    let pipeline = setup_pipeline(Some(live), Some(true), None);

    // Produce the first frame but only from the fallback source
    push_fallback_buffer(&pipeline, gst::ClockTime::ZERO);
    advance_clock(&pipeline, gst::ClockTime::ZERO + LATENCY);

    let buffer = pull_buffer(&pipeline);
    assert_fallback_buffer!(buffer, Some(gst::ClockTime::ZERO));

    // Wait for EOS to arrive at appsink
    push_eos(&pipeline);
    push_fallback_eos(&pipeline);
    wait_eos(&pipeline);

    stop_pipeline(pipeline);
}

#[test]
fn test_manual_switch_live() {
    test_manual_switch(true);
}

#[test]
fn test_manual_switch_not_live() {
    test_manual_switch(false);
}

fn test_manual_switch(live: bool) {
    let pipeline = setup_pipeline(Some(live), None, Some(false));
    let switch = pipeline.by_name("switch").unwrap();
    let mainsink = switch.static_pad("sink_0").unwrap();
    let fallbacksink = switch.static_pad("sink_1").unwrap();

    switch.set_property("active-pad", &mainsink);
    push_buffer(&pipeline, gst::ClockTime::ZERO);
    push_fallback_buffer(&pipeline, gst::ClockTime::ZERO);
    advance_clock(&pipeline, gst::ClockTime::ZERO + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(gst::ClockTime::ZERO));

    wait_for_parked_buffer(&pipeline);

    switch.set_property("active-pad", &fallbacksink);
    push_fallback_buffer(&pipeline, 1.seconds());
    push_buffer(&pipeline, 1.seconds());
    advance_clock(&pipeline, 1.seconds() + LATENCY);

    let buffer = pull_buffer(&pipeline);
    assert_fallback_buffer!(buffer, Some(gst::ClockTime::ZERO));
    let buffer = pull_buffer(&pipeline);
    assert_fallback_buffer!(buffer, Some(gst::ClockTime::SECOND));

    wait_for_parked_buffer(&pipeline);

    switch.set_property("active-pad", &mainsink);
    push_buffer(&pipeline, 2.seconds());
    push_fallback_buffer(&pipeline, 2.seconds());
    advance_clock(&pipeline, 2.seconds() + LATENCY);

    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(gst::ClockTime::SECOND));
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(2.seconds()));

    drop(mainsink);
    drop(fallbacksink);
    drop(switch);
    // EOS on the fallback should not be required
    push_eos(&pipeline);
    wait_eos(&pipeline);

    stop_pipeline(pipeline);
}

#[test]
fn test_buffer_with_incorrect_timestamp_dropped() {
    let pipeline = setup_pipeline(None, None, None);

    push_buffer(&pipeline, gst::ClockTime::ZERO);
    advance_clock(&pipeline, LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(gst::ClockTime::ZERO));

    push_buffer_with_incorrect_timestamp(&pipeline);

    push_buffer(&pipeline, 1.seconds());
    advance_clock(&pipeline, 1.seconds() + LATENCY);

    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(gst::ClockTime::SECOND));

    push_eos(&pipeline);
    wait_eos(&pipeline);

    stop_pipeline(pipeline);
}

#[test]
fn test_buffer_with_incorrect_timestamp_pause_play() {
    let pipeline = setup_pipeline(None, None, None);

    push_buffer(&pipeline, gst::ClockTime::ZERO);
    advance_clock(&pipeline, LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(gst::ClockTime::ZERO));

    push_buffer_with_incorrect_timestamp(&pipeline);

    advance_clock(&pipeline, 4.seconds());

    let deadline = Instant::now() + WAIT_DEADLINE;
    loop {
        pipeline.set_state(gst::State::Paused).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();

        if try_push_buffer(&pipeline, 5.seconds(), None, Duration::from_millis(100)) {
            break;
        }

        assert!(
            Instant::now() < deadline,
            "The appsrc did not resume within {WAIT_DEADLINE:?}: pipeline state {:?}",
            pipeline.state(gst::ClockTime::ZERO),
        );
    }

    advance_clock(&pipeline, 5.seconds() + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(5.seconds()));

    push_buffer(&pipeline, 6.seconds());
    advance_clock(&pipeline, 6.seconds() + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_buffer!(buffer, Some(6.seconds()));

    push_eos(&pipeline);
    wait_eos(&pipeline);

    stop_pipeline(pipeline);
}

#[test]
fn test_push_during_flush() {
    let pipeline = setup_pipeline(Some(true), None, Some(false));
    let switch = pipeline.by_name("switch").unwrap();
    let mainsink = switch.static_pad("sink_0").unwrap();
    let fallbacksink = switch.static_pad("sink_1").unwrap();
    let srcpad = fallbacksink.peer().unwrap();
    let srcpad_clone = srcpad.clone();

    switch.set_property("active-pad", &fallbacksink);
    push_fallback_buffer(&pipeline, gst::ClockTime::ZERO);
    advance_clock(&pipeline, LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_fallback_buffer!(buffer, Some(gst::ClockTime::ZERO));
    switch.set_property("active-pad", &mainsink);

    // Hold a buffer at the chain entry of the inactive pad, after its
    // flushing check, then start the flush under it:
    // 1. the buffer enters the probe
    // 2. the flush starts
    // 3. the probe releases the buffer into chain()
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release = Mutex::new(release_rx);
    let probe_id = fallbacksink
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            let _ = entered_tx.send(());
            // Hold the buffer in the probe until the test started the flush.
            let _ = release.lock().unwrap().recv_timeout(WAIT_DEADLINE);
            gst::PadProbeReturn::Ok
        })
        .unwrap();

    // A future timestamp makes chain() wait if it does not refuse the
    // buffer.
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buffer = gst::Buffer::with_size(160 * 120 * 4).unwrap();
        buffer.get_mut().unwrap().set_pts(gst::ClockTime::SECOND);
        let _ = tx.send(srcpad.push(buffer));
    });

    entered_rx.recv_timeout(WAIT_DEADLINE).unwrap_or_else(|_| {
        panic!(
            "The buffer did not reach the probe: clock at {}, pending clock entries: {}",
            pipeline.clock.time(),
            pipeline.clock.peek_id_count(),
        )
    });

    assert!(fallbacksink.send_event(gst::event::FlushStart::new()));
    let _ = release_tx.send(());

    // chain() must refuse the buffer instead of parking on a clock wait.
    let result = rx
        .recv_timeout(WAIT_DEADLINE)
        .expect("The buffer push is still blocked: chain() parked on a clock wait");
    assert_eq!(result, Err(gst::FlowError::Flushing));

    fallbacksink.remove_probe(probe_id);
    assert!(fallbacksink.send_event(gst::event::FlushStop::new(true)));

    // The pad resumes after the flush. A flush removes the pad's stored
    // segment, so upstream re-sends it before the next buffer.
    switch.set_property("active-pad", &fallbacksink);
    let segment = gst::FormattedSegment::<gst::ClockTime>::new();
    assert!(srcpad_clone.push_event(gst::event::Segment::new(&segment)));
    push_fallback_buffer(&pipeline, 1.seconds());
    advance_clock(&pipeline, 1.seconds() + LATENCY);
    let buffer = pull_buffer(&pipeline);
    assert_fallback_buffer!(buffer, Some(gst::ClockTime::SECOND));

    drop(mainsink);
    drop(fallbacksink);
    drop(switch);
    stop_pipeline(pipeline);
}

struct Pipeline {
    pipeline: gst::Pipeline,
    clock: gst_check::TestClock,
    eos_rx: mpsc::Receiver<()>,
}

impl std::ops::Deref for Pipeline {
    type Target = gst::Pipeline;

    fn deref(&self) -> &gst::Pipeline {
        &self.pipeline
    }
}

fn setup_pipeline(
    with_live_fallback: Option<bool>,
    immediate_fallback: Option<bool>,
    auto_switch: Option<bool>,
) -> Pipeline {
    init();

    debug!(TEST_CAT, "Setting up pipeline");

    let clock = gst_check::TestClock::new();

    // basesrc computes first buffer's running time as clock time minus
    // base time on the first buffer.
    clock.set_time(gst::ClockTime::SECOND);
    let pipeline = gst::Pipeline::default();

    pipeline.use_clock(Some(&clock));
    pipeline.set_base_time(gst::ClockTime::SECOND);
    pipeline.set_start_time(gst::ClockTime::NONE);

    let src = gst_app::AppSrc::builder()
        .name("src")
        .is_live(true)
        .format(gst::Format::Time)
        .min_latency(LATENCY.nseconds() as i64)
        .caps(
            &gst_video::VideoCapsBuilder::new()
                .format(gst_video::VideoFormat::Argb)
                .width(320)
                .height(240)
                .framerate((0, 1).into())
                .build(),
        )
        .build();

    let switch = gst::ElementFactory::make("fallbackswitch")
        .name("switch")
        .property("timeout", 3.seconds())
        .property_if_some("immediate-fallback", immediate_fallback)
        .property_if_some("auto-switch", auto_switch)
        .build()
        .unwrap();

    let (eos_tx, eos_rx) = mpsc::channel();
    let sink = gst_app::AppSink::builder()
        .name("sink")
        .sync(false)
        .callbacks(
            gst_app::AppSinkCallbacks::builder()
                .eos(move |_sink| {
                    let _ = eos_tx.send(());
                })
                .build(),
        )
        .build();

    let queue = gst::ElementFactory::make("queue").build().unwrap();

    pipeline
        .add_many([src.upcast_ref(), &switch, &queue, sink.upcast_ref()])
        .unwrap();
    src.link_pads(Some("src"), &switch, Some("sink_0")).unwrap();
    switch.link_pads(Some("src"), &queue, Some("sink")).unwrap();
    queue.link_pads(Some("src"), &sink, Some("sink")).unwrap();

    let sink_pad = switch.static_pad("sink_0").unwrap();
    sink_pad.set_property("priority", 0u32);

    if let Some(live) = with_live_fallback {
        let fallback_src = gst_app::AppSrc::builder()
            .name("fallback-src")
            .is_live(live)
            .format(gst::Format::Time)
            .min_latency(LATENCY.nseconds() as i64)
            .caps(
                &gst_video::VideoCapsBuilder::new()
                    .format(gst_video::VideoFormat::Argb)
                    .width(160)
                    .height(120)
                    .framerate((0, 1).into())
                    .build(),
            )
            .build();

        pipeline.add(&fallback_src).unwrap();

        fallback_src
            .link_pads(Some("src"), &switch, Some("sink_1"))
            .unwrap();
        let sink_pad = switch.static_pad("sink_1").unwrap();
        sink_pad.set_property("priority", 1u32);
    }

    pipeline.set_state(gst::State::Playing).unwrap();

    // Query the latency once before any buffer is pushed so that
    // fallbackswitch's upstream latency is known when the first
    // timeout is armed.
    let sink = pipeline.by_name("sink").unwrap();
    let sink_pad = sink.static_pad("sink").unwrap();
    let mut latency_query = gst::query::Latency::new();
    assert!(sink_pad.peer_query(&mut latency_query));

    Pipeline {
        pipeline,
        clock,
        eos_rx,
    }
}

// See gsttestclock.c and gst_test_clock_process_next_clock_id.
fn drain_clock(pipeline: &Pipeline) -> usize {
    let mut processed = 0;

    while pipeline.clock.process_next_clock_id().is_some() {
        processed += 1;
    }

    processed
}

fn advance_clock(pipeline: &Pipeline, time: gst::ClockTime) {
    debug!(TEST_CAT, "Setting time to {}", time);

    pipeline.clock.set_time(gst::ClockTime::SECOND + time);
    let processed = drain_clock(pipeline);

    debug!(TEST_CAT, "Processed {processed} pending clock entries");
}

// The pending count must be exactly 2. The parked buffer and the switch
// timeout.
fn wait_for_parked_buffer(pipeline: &Pipeline) {
    let deadline = Instant::now() + WAIT_DEADLINE;
    let mut previous_count = None;

    loop {
        let pending = pipeline.clock.peek_id_count();

        if previous_count == Some(pending) {
            if pending == 2 {
                return;
            }

            if pending > 2 {
                panic!(
                    "Unexpected pending clock entries ({pending}) while waiting for the buffer \
                     to park: clock at {}, next entry at {:?}",
                    pipeline.clock.time(),
                    pipeline.clock.next_entry_time(),
                );
            }
        }

        if Instant::now() >= deadline {
            panic!(
                "Buffer did not park within {WAIT_DEADLINE:?}: clock at {}, \
                 pending clock entries: {pending}, next entry at {:?}",
                pipeline.clock.time(),
                pipeline.clock.next_entry_time(),
            );
        }

        previous_count = Some(pending);
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn push_buffer(pipeline: &Pipeline, time: gst::ClockTime) {
    push_buffer_with_duration(pipeline, time, None);
}

fn push_buffer_with_duration(
    pipeline: &Pipeline,
    time: gst::ClockTime,
    duration: Option<gst::ClockTime>,
) {
    assert!(
        try_push_buffer(pipeline, time, duration, WAIT_DEADLINE),
        "Pushing the buffer at {time} failed: the appsrc is still flushing: \
         pipeline state {:?}",
        pipeline.state(gst::ClockTime::ZERO),
    );
}

fn try_push_buffer(
    pipeline: &Pipeline,
    time: gst::ClockTime,
    duration: Option<gst::ClockTime>,
    timeout: Duration,
) -> bool {
    let src = pipeline
        .by_name("src")
        .unwrap()
        .downcast::<gst_app::AppSrc>()
        .unwrap();
    let mut buffer = gst::Buffer::with_size(320 * 240 * 4).unwrap();
    {
        let buffer = buffer.get_mut().unwrap();
        buffer.set_pts(time);
        buffer.set_duration(duration);
    }

    let deadline = Instant::now() + timeout;
    loop {
        match src.push_buffer(buffer.clone()) {
            Ok(_) => return true,
            Err(gst::FlowError::Flushing) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(gst::FlowError::Flushing) => return false,
            Err(err) => panic!(
                "Pushing the buffer at {time} failed: {err:?}: pipeline state {:?}",
                pipeline.state(gst::ClockTime::ZERO),
            ),
        }
    }
}

fn push_buffer_with_incorrect_timestamp(pipeline: &Pipeline) {
    let src = pipeline
        .by_name("src")
        .unwrap()
        .downcast::<gst_app::AppSrc>()
        .unwrap();
    let mut buffer = gst::Buffer::with_size(320 * 240 * 4).unwrap();
    {
        let buffer = buffer.get_mut().unwrap();
        buffer.set_pts(gst::ClockTime::MAX - gst::ClockTime::SECOND);
        buffer.set_duration(2 * gst::ClockTime::SECOND);
    }

    src.push_buffer(buffer).unwrap();
}

fn push_fallback_buffer(pipeline: &Pipeline, time: gst::ClockTime) {
    let src = pipeline
        .by_name("fallback-src")
        .unwrap()
        .downcast::<gst_app::AppSrc>()
        .unwrap();
    let mut buffer = gst::Buffer::with_size(160 * 120 * 4).unwrap();
    {
        let buffer = buffer.get_mut().unwrap();
        buffer.set_pts(time);
    }
    src.push_buffer(buffer).unwrap();
}

fn push_eos(pipeline: &Pipeline) {
    let src = pipeline
        .by_name("src")
        .unwrap()
        .downcast::<gst_app::AppSrc>()
        .unwrap();
    src.end_of_stream().unwrap();
}

fn push_fallback_eos(pipeline: &Pipeline) {
    let src = pipeline
        .by_name("fallback-src")
        .unwrap()
        .downcast::<gst_app::AppSrc>()
        .unwrap();
    src.end_of_stream().unwrap();
}

fn pull_buffer(pipeline: &Pipeline) -> gst::Buffer {
    let sink = pipeline
        .by_name("sink")
        .unwrap()
        .downcast::<gst_app::AppSink>()
        .unwrap();

    let deadline = Instant::now() + WAIT_DEADLINE;

    loop {
        if let Some(sample) = sink.try_pull_sample(5.mseconds()) {
            return sample.buffer_owned().unwrap();
        }

        if Instant::now() >= deadline {
            panic!(
                "No buffer arrived within {WAIT_DEADLINE:?}: clock at {}, \
                 pending clock entries: {}, next entry at {:?}",
                pipeline.clock.time(),
                pipeline.clock.peek_id_count(),
                pipeline.clock.next_entry_time(),
            );
        }

        drain_clock(pipeline);
    }
}

// Waits until the `prop` property of `obj` satisfies `cond`, blocking on
// a channel that the property's notify signal sends a token into instead
// of polling the property. The handler runs on a streaming thread and
// only sends the token, the condition is evaluated here only.
fn wait_for_property(
    obj: &impl IsA<gst::glib::Object>,
    prop: &str,
    timeout: Duration,
    cond: impl Fn() -> bool,
) -> bool {
    let (sender, receiver) = mpsc::channel::<()>();

    let handler_id = obj.connect_notify(Some(prop), move |_obj, _pspec| {
        let _ = sender.send(());
    });

    let deadline = Instant::now() + timeout;
    let result = loop {
        // Check the property first: it may already have changed before
        // the signal was connected, and each token only asks for a
        // re-check, it does not imply that the condition holds.
        if cond() {
            break true;
        }

        match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(()) => (),
            Err(_) => break false,
        }
    };

    obj.disconnect(handler_id);
    result
}

fn wait_active_pad(pipeline: &Pipeline, pad: &gst::Pad) {
    let switch = pipeline.by_name("switch").unwrap();
    assert!(
        wait_for_property(&switch, "active-pad", Duration::from_millis(500), || switch
            .property::<Option<gst::Pad>>("active-pad")
            .as_ref()
            == Some(pad)),
        "Pad did not become the active pad within 500ms"
    );
}

fn wait_until_healthy(pad: &gst::Pad, healthy: bool) {
    assert!(
        wait_for_property(pad, "is-healthy", Duration::from_millis(500), || pad
            .property::<bool>("is-healthy")
            == healthy),
        "Pad health did not change to {healthy} within 500ms"
    );
}

fn wait_eos(pipeline: &Pipeline) {
    // EOS may still be stuck behind clock entries that are already due.
    drain_clock(pipeline);

    pipeline
        .eos_rx
        .recv_timeout(WAIT_DEADLINE)
        .unwrap_or_else(|_| {
            panic!(
                "EOS did not arrive within {WAIT_DEADLINE:?}: clock at {}, \
             pending clock entries: {}, next entry at {:?}",
                pipeline.clock.time(),
                pipeline.clock.peek_id_count(),
                pipeline.clock.next_entry_time(),
            )
        });

    debug!(TEST_CAT, "Waited for EOS");
}

// Attached to an object as qdata, its Drop runs when the object is
// finalized and notifies through the channel.
struct DropNotify(mpsc::Sender<()>);

impl Drop for DropNotify {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

static DROP_NOTIFY_KEY: LazyLock<gst::glib::Quark> =
    LazyLock::new(|| gst::glib::Quark::from_str("fallbackswitch-test-drop-notify"));

fn stop_pipeline(pipeline: Pipeline) {
    pipeline.clock.set_time(gst::ClockTime::MAX);
    drain_clock(&pipeline);

    pipeline.pipeline.set_state(gst::State::Null).unwrap();

    let switch = pipeline.by_name("switch").unwrap();
    let (switch_tx, switch_rx) = mpsc::channel();
    // SAFETY: The qdata is never read back, so its type can never be mismatched.
    unsafe { switch.set_qdata(*DROP_NOTIFY_KEY, DropNotify(switch_tx)) };
    drop(switch);
    let (pipeline_tx, pipeline_rx) = mpsc::channel();
    unsafe { pipeline.set_qdata(*DROP_NOTIFY_KEY, DropNotify(pipeline_tx)) };

    drop(pipeline);

    switch_rx
        .recv_timeout(WAIT_DEADLINE)
        .unwrap_or_else(|_| panic!("The switch was not released within {WAIT_DEADLINE:?}"));
    pipeline_rx
        .recv_timeout(WAIT_DEADLINE)
        .unwrap_or_else(|_| panic!("The pipeline was not released within {WAIT_DEADLINE:?}"));
}
