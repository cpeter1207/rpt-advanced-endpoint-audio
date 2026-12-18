use rptadv_endpoint_audio::{
    AudioSpan, LinkAudioQueue, MediaIsolation, PeakGuard,
    receive_status::ReceiveStatus,
    signed_pcm16,
    source_clock::SourceClock,
    status_meter::{Quality, SignalState, Span, SpeechCapture, Tap},
    webrtc_timing::{MediaAnchor, ReceiveGate, ReceiveLease, native_delta_ns},
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[test]
fn peak_protection_sanitizes_attacks_recovers_and_resets() {
    let mut guard = PeakGuard::new(100);
    let mut overload = [2.0, -2.0, f32::NAN, f32::INFINITY];
    guard.apply(&mut overload);
    assert_eq!(overload, [0.9, -0.9, 0.0, 0.0]);
    let mut quiet = [0.5; 8];
    guard.apply(&mut quiet);
    assert!(quiet[0] < 0.5);
    assert_eq!(quiet[7], 0.5);
    guard.apply(&mut overload);
    assert_eq!(overload, [0.9, -0.9, 0.0, 0.0]);

    guard.apply(&mut [10.0]);
    guard.reset();
    let mut clean = [0.5, -0.25];
    guard.apply(&mut clean);
    assert_eq!(clean, [0.5, -0.25]);
    assert_eq!(signed_pcm16(-3.0), i16::MIN);
    assert_eq!(signed_pcm16(3.0), i16::MAX);
    assert_eq!(signed_pcm16(0.25), 8192);
    assert_eq!(signed_pcm16(f32::NAN), 0);
}

#[test]
fn overlapping_isolation_claims_never_admit_old_queued_audio() {
    let isolation = Arc::new(MediaIsolation::default());
    let open = isolation.epoch();
    let first = isolation.hold().unwrap();
    let held = isolation.epoch();
    let second = isolation.hold().unwrap();
    assert_eq!(open & 1, 0);
    assert_eq!(held & 1, 1);
    assert_ne!(isolation.epoch(), held);
    drop(first);
    assert_eq!(isolation.epoch() & 1, 1);
    drop(second);
    let reopened = isolation.epoch();
    assert_eq!(reopened & 1, 0);
    assert_ne!(reopened, open);

    let (mut tx, mut rx) = LinkAudioQueue::new(8, 4).unwrap().into_endpoints();
    let old = AudioSpan {
        born_ns: Some(10_000),
        ..AudioSpan::default()
    };
    assert_eq!(tx.write_at_isolation_epoch(old, &[0.9, 0.9], open), 0);
    assert_eq!(tx.write_at_isolation_epoch(old, &[0.2, 0.3], reopened), 0);
    let mut output = [9.0; 4];
    assert_eq!(rx.read_at_isolation_epoch(&mut output, reopened), 2);
    assert_eq!(output, [0.2, 0.3, 0.0, 0.0]);
    assert_eq!(rx.shortfall_samples(), 2);

    assert_eq!(tx.write(old, &[0.1, 0.2]), 0);
    let (first, born) = rx.read_span_with_original_birth(&mut output[..1]).unwrap();
    assert_eq!((first.span.born_ns, born), (Some(10_000), Some(10_000)));
    let (second, born) = rx.read_span_with_original_birth(&mut output[..1]).unwrap();
    assert_eq!((second.span.born_ns, born), (Some(30_833), Some(10_000)));
    assert_eq!(tx.write(old, &[0.1; 9]), 1);
    assert_eq!(rx.dropped_samples(), 1);
}

#[test]
fn receive_edges_report_latest_state_and_visible_overflow_independently() {
    let status = ReceiveStatus::default();
    assert_eq!(status.key(), None);
    assert!(!status.pending());
    status.observe(1, true);
    status.observe(2, true);
    status.observe(3, false);
    assert!(status.pending());
    assert_eq!(status.next(), Some((1, true)));
    assert_eq!(status.next(), Some((3, false)));
    assert_eq!(status.next(), None);
    assert_eq!(status.key(), Some(false));
    assert!(!status.lost());
    status.discard();

    let status = ReceiveStatus::unkeyed();
    assert_eq!(status.key(), Some(false));
    for i in 0..65 {
        status.observe(i, i % 2 == 0);
    }
    assert_eq!(status.key(), Some(true));
    assert!(status.lost());
    assert!(!status.lost());
    assert_eq!(status.next(), Some((0, true)));
    status.observe(66, false);
    status.observe(67, true);
    status.discard();
    assert!(!status.pending());
    assert_eq!(status.next(), None);
    assert!(!status.lost());
    assert_eq!(status.key(), Some(true));
}

#[test]
fn public_source_clock_needs_real_progress_and_bounds_observed_birth() {
    let epoch = Instant::now();
    let clock = SourceClock::new(epoch);
    assert_eq!(clock.at_ns(epoch), 0);
    clock.restart();
    clock.observe();
    assert_eq!(clock.advance(960).born_ns, None);
    let earliest = clock.now_ns();
    clock.observe();
    let latest = clock.now_ns();
    let stamp = clock.advance(960);
    assert_eq!(stamp.sample, 960);
    assert!((earliest + 20_000_000..=latest + 20_000_000).contains(&stamp.born_ns.unwrap()));
}

#[test]
fn speech_capture_requires_full_prompt_and_clear_discards_old_energy() {
    let mut capture = SpeechCapture::default();
    let tone: Vec<_> = (0..4800)
        .map(|i| 0.25 * (std::f32::consts::TAU * (i % 48) as f32 / 48.0).sin())
        .collect();
    for _ in 0..27 {
        capture.observe(&tone);
    }
    assert!(capture.levels().is_none());
    capture.observe(&tone);
    let levels = capture.levels().unwrap();
    assert!((levels.peak_dbfs.unwrap() + 12.0412).abs() < 0.001);
    assert!((levels.rms_dbfs.unwrap() + 15.0515).abs() < 0.002);
    assert!(levels.lufs.is_some());
    capture.clear();
    assert!(capture.levels().is_none());
    for _ in 0..30 {
        capture.observe(&[0.0; 4800]);
    }
    let silent = capture.levels().unwrap();
    assert_eq!(
        (silent.peak_dbfs, silent.rms_dbfs, silent.lufs),
        (None, None, None)
    );
}

#[test]
fn meter_backpressure_is_counted_and_invalid_coordinates_retire_measurements() {
    let (mut tap, mut reader) = Tap::new();
    tap.invalidate(Quality::Unavailable);
    assert!(reader.latest().is_none());
    let span = |first_sample, end_ms| Span {
        graph_generation: 4,
        source_generation: 9,
        first_sample,
        end_ms,
    };
    tap.observe(span(0, 0), &[]);
    assert!(reader.latest().is_none());
    tap.observe_silence(span(0, 350), 7 * 2400);
    assert_eq!(reader.latest().unwrap().end_sample, 4 * 2400);
    tap.observe_silence(span(7 * 2400, 400), 2400);
    let latest = reader.latest().unwrap();
    assert_eq!(latest.dropped_snapshots, 3);
    assert_eq!(latest.end_sample, 8 * 2400);
    tap.observe_silence(span(u64::MAX, 401), 1);
    assert!(reader.current().is_none());
    let fault = reader.latest().unwrap();
    assert_eq!(fault.quality, Quality::Fault);
    assert_eq!(fault.end_sample, 8 * 2400);
    assert_eq!(fault.signal_state, SignalState::Unknown);
    assert_eq!(fault.quality.as_str(), "fault");
    assert_eq!(fault.signal_state.as_str(), "unknown");
    assert_eq!(
        [
            Quality::Warming,
            Quality::Valid,
            Quality::Fault,
            Quality::Unavailable
        ]
        .map(Quality::as_str),
        ["warming", "valid", "fault", "unavailable"],
    );
    assert_eq!(
        [
            SignalState::Unknown,
            SignalState::Present,
            SignalState::Silence
        ]
        .map(SignalState::as_str),
        ["unknown", "present", "silence"],
    );
}

#[test]
fn webrtc_rejects_wrong_scope_and_unrepresentable_time_without_mutation() {
    assert_eq!(native_delta_ns(0, 1), 20_833);
    assert_eq!(native_delta_ns(1, 0), -20_834);
    let anchor = MediaAnchor {
        source_generation: 2,
        media_epoch: 3,
        source_sample: 100,
        rtp_timestamp: 200,
    };
    assert_eq!(anchor.rtp_window(99, 3, 100..120), None);
    assert_eq!(anchor.possible_source_window(4, 200..220, 0), None);
    assert_eq!(anchor.possible_source_window(3, 200..220, 2), Some(98..122));
    let now = Instant::now();
    let lifetime = Duration::from_millis(100);
    let lease = |grant, media_epoch| ReceiveLease {
        grant,
        media_epoch,
        sequence: 1,
        samples: 98..122,
        expires_at: now + lifetime,
    };
    let mut gate = ReceiveGate::new_resumable(7, 3, lifetime, Duration::from_secs(1));
    assert!(!gate.update(now, lease(8, 3)));
    assert!(!gate.update(now, lease(7, 4)));
    let mut expired = lease(7, 3);
    expired.expires_at = now;
    assert!(!gate.update(now, expired));
    assert!(gate.silence_deadline().is_none());
    assert!(gate.update(now, lease(7, 3)));
    assert_eq!(gate.silence_deadline(), Some(now + Duration::from_secs(1)));

    let mut overflowing = ReceiveGate::new_resumable(7, 3, lifetime, Duration::MAX);
    assert!(!overflowing.update(now, lease(7, 3)));
    assert!(overflowing.silence_deadline().is_none());
    assert!(!overflowing.permits(now, Some(98..122)));
}
