//! Real encoder output through the segmenter, validated by our own parser
//! and (when available) by ffprobe decoding every frame.

mod common;

use segcap_core::fmp4;
use segcap_core::journal::{Journal, JOURNAL_FILE_NAME};
use segcap_core::model::{
    SegmentState, SessionId, SessionMeta, SessionState, VideoCodec, HNS_PER_SEC,
};
use segcap_core::segmenter::{Segmenter, SegmenterConfig};
use segcap_core::sim::SimInput;

#[test]
fn segments_are_valid_complete_and_continuous() {
    let tmp = tempfile::tempdir().unwrap();
    let fx = common::fixtures(tmp.path());
    let input = SimInput::load(&fx.h264, Some(&fx.aac), fx.fps).unwrap();
    assert_eq!(
        (input.video.width, input.video.height),
        (fx.width, fx.height)
    );
    assert_eq!(input.video_frames() as u32, fx.frames);

    let journal = Journal::open(&tmp.path().join(JOURNAL_FILE_NAME)).unwrap();
    let id = SessionId::new();
    let dir = tmp.path().join("sessions").join(id.to_string());
    let target = 4 * HNS_PER_SEC;
    journal
        .create_session(
            &SessionMeta {
                session_id: id,
                started_at: "2026-01-01T00:00:00Z".into(),
                device_name: "test".into(),
                os_version: "test".into(),
                width: fx.width,
                height: fx.height,
                fps: fx.fps,
                video_codec: VideoCodec::H264,
                encoder_name: "x264".into(),
                hardware_encoder: false,
                audio: true,
                input_events: false,
                segment_target_hns: target,
            },
            &dir,
        )
        .unwrap();
    let mut seg = Segmenter::new(
        SegmenterConfig {
            session_id: id,
            dir,
            segment_target: target,
            video: input.video.clone(),
            audio: input.audio.clone(),
        },
        journal.clone(),
    )
    .unwrap();
    let mut sealed = Vec::new();
    for s in input.samples(u64::from(fx.frames)) {
        sealed.extend(seg.push(s).unwrap());
    }
    sealed.extend(seg.finish().unwrap());
    assert_eq!(
        journal.session(id).unwrap().unwrap().state,
        SessionState::Stopped
    );

    // 10 s at a 4 s target with 1 s GOPs: 4 s + 4 s + 2 s.
    let rows = journal.segments(id).unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        sealed.iter().map(|s| s.index).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );

    let use_ffprobe = common::have_tool("ffprobe");
    if !use_ffprobe {
        eprintln!("note: ffprobe not on PATH, skipping decoder validation");
    }
    let mut total_frames = 0u64;
    let mut prev_end: Option<(i64, f64)> = None; // (our HNS end, ffprobe seconds end)
    for row in &rows {
        assert_eq!(row.state, SegmentState::Sealed);
        let info = row.info.clone().unwrap();
        assert!(!info.recovered);
        let p = fmp4::probe(&row.path).unwrap();
        let file_len = std::fs::metadata(&row.path).unwrap().len();
        assert_eq!(
            p.complete_len, file_len,
            "segment {} has a torn tail",
            row.index
        );
        assert_eq!(info.size_bytes, file_len);
        assert_eq!(
            segcap_core::fsutil::sha256_file(&row.path).unwrap(),
            info.sha256
        );
        assert_eq!((p.width, p.height), (fx.width, fx.height));
        assert!(p.has_audio && p.audio_samples > 0);
        assert_eq!(p.fragments as usize, p.fragment_ranges.len());
        // The journal row comes from the same 90 kHz ticks as probe.
        assert_eq!(p.start_hns, info.start_hns);
        assert_eq!(p.duration_hns, info.duration_hns);
        // Fragments tile the file and the timeline.
        let mut off = p.init_len;
        for f in &p.fragment_ranges {
            assert_eq!(f.offset, off);
            off += f.len;
        }
        assert_eq!(off, p.complete_len);
        total_frames += u64::from(p.video_samples);

        // Continuity: segment N+1 starts exactly where N ended.
        if let Some((end, _)) = prev_end {
            assert_eq!(p.start_hns, end, "gap between segments");
        }
        let mut ff_end = f64::NAN;
        if use_ffprobe {
            let streams = common::ffprobe(&row.path);
            let v = streams
                .iter()
                .find(|s| s.codec_type == "video")
                .expect("video stream");
            let a = streams
                .iter()
                .find(|s| s.codec_type == "audio")
                .expect("audio stream");
            assert_eq!((v.width, v.height), (Some(fx.width), Some(fx.height)));
            assert_eq!(v.frames, u64::from(p.video_samples));
            assert!(a.frames > 0);
            if row.index == 0 {
                // The first AAC frame (t = 0, pushed before the first video
                // frame) is kept: audio starts with the video.
                assert!(
                    a.start_time.abs() < 1e-3,
                    "audio starts at {}",
                    a.start_time
                );
            }
            // ffmpeg reads the tfdt, so its start time is the session time.
            assert!((v.start_time - p.start_hns as f64 / 1e7).abs() < 1e-3);
            if let Some((_, prev)) = prev_end {
                assert!((v.start_time - prev).abs() <= 1.0 / f64::from(fx.fps) + 1e-6);
            }
            ff_end = v.start_time + v.frames as f64 / f64::from(fx.fps);
        }
        prev_end = Some((p.start_hns + p.duration_hns, ff_end));
    }
    assert_eq!(total_frames, u64::from(fx.frames));
}

#[test]
fn b_frame_input_is_rejected() {
    if !common::have_tool("ffmpeg") {
        eprintln!("note: ffmpeg not on PATH, skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let h264 = tmp.path().join("bframes.h264");
    let out = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .args(["testsrc2=size=160x90:rate=30", "-t", "2", "-c:v", "libx264"])
        .args(["-g", "30", "-bf", "2", "-f", "h264"])
        .arg(&h264)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = SimInput::load(&h264, None, 30).unwrap_err().to_string();
    assert!(err.contains("B-frames"), "{err}");
}
