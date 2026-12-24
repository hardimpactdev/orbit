//! The viewer queue on its own: keyframe-on-backpressure.

use super::*;

#[tokio::test(flavor = "current_thread")]
async fn a_full_queue_drops_deltas_until_the_next_keyframe() {
    let queue = ClientQueue::default();
    let frame = |tag: ScreenTag| Bytes::from(vec![tag.byte(); 16]);
    assert_eq!(
        queue.push_video(ScreenTag::AvcConfig, frame(ScreenTag::AvcConfig)),
        Pushed::Queued
    );
    assert_eq!(
        queue.push_video(ScreenTag::KeyFrame, frame(ScreenTag::KeyFrame)),
        Pushed::Queued
    );
    for _ in 2..MAX_QUEUED_VIDEO_FRAMES {
        assert_eq!(
            queue.push_video(ScreenTag::DeltaFrame, frame(ScreenTag::DeltaFrame)),
            Pushed::Queued
        );
    }
    assert_eq!(
        queue.push_video(ScreenTag::DeltaFrame, frame(ScreenTag::DeltaFrame)),
        Pushed::NeedKeyframe,
        "the first drop asks for a keyframe"
    );
    // Draining makes room, but deltas stay useless until a keyframe.
    for _ in 0..MAX_QUEUED_VIDEO_FRAMES {
        queue.next().await.unwrap();
    }
    assert_eq!(
        queue.push_video(ScreenTag::DeltaFrame, frame(ScreenTag::DeltaFrame)),
        Pushed::Dropped,
        "later deltas drop without asking again"
    );
    queue.push_text("{}".into());
    assert_eq!(
        queue.push_video(ScreenTag::KeyFrame, frame(ScreenTag::KeyFrame)),
        Pushed::Queued
    );
    assert_eq!(
        queue.push_video(ScreenTag::DeltaFrame, frame(ScreenTag::DeltaFrame)),
        Pushed::Queued
    );
    assert_eq!(
        queue.next().await.unwrap(),
        Outbound::Text("{}".into()),
        "control keeps its place"
    );
    assert!(matches!(
        queue.next().await.unwrap(),
        Outbound::Video {
            tag: ScreenTag::KeyFrame,
            ..
        }
    ));
    // A viewer that never reads its control messages is closed.
    for _ in 0..=MAX_QUEUED_CONTROL {
        queue.push_text("{}".into());
    }
    assert_eq!(queue.next().await, Err((CLOSE_TOO_SLOW, "client too slow")));
}

#[tokio::test(flavor = "current_thread")]
async fn a_full_queue_keeps_the_newest_decoder_record_ahead_of_the_recovery_keyframe() {
    let queue = ClientQueue::default();
    let frame = |tag: ScreenTag| Bytes::from(vec![tag.byte(); 16]);
    queue.push_video(ScreenTag::AvcConfig, Bytes::from_static(b"\x01new"));
    queue.push_video(ScreenTag::KeyFrame, frame(ScreenTag::KeyFrame));
    while queue.push_video(ScreenTag::DeltaFrame, frame(ScreenTag::DeltaFrame)) == Pushed::Queued {}
    // The recovery keyframe finds the queue full: stale video goes, the record it needs stays.
    assert_eq!(
        queue.push_video(ScreenTag::KeyFrame, Bytes::from_static(b"\x02idr")),
        Pushed::Queued
    );
    assert_eq!(
        queue.next().await.unwrap(),
        Outbound::Video {
            tag: ScreenTag::AvcConfig,
            frame: Bytes::from_static(b"\x01new")
        },
        "the decoder record survives the purge"
    );
    assert_eq!(
        queue.next().await.unwrap(),
        Outbound::Video {
            tag: ScreenTag::KeyFrame,
            frame: Bytes::from_static(b"\x02idr")
        },
        "then the keyframe it configures"
    );
    let state = lock(&queue.state);
    assert_eq!(
        (state.video_frames, state.video_bytes),
        (0, 0),
        "counts follow"
    );
}

/// A lost keyframe request is asked again each second, three times, then gives up so the
/// viewer reconnects. A keyframe ends the recovery; with none outstanding nothing is sent.
#[tokio::test(flavor = "current_thread")]
async fn unanswered_keyframe_requests_retry_three_times_then_give_up() {
    let (to_helper, mut helper) = mpsc::channel(16);
    let mut link = Link {
        generation: 1,
        to_helper,
        viewer: Viewer {
            id: 1,
            queue: Arc::default(),
        },
        hello: None,
        config: None,
        avc_config: None,
        clipboard_requests: VecDeque::new(),
        keyframe_asked: None,
        keyframe_retries: 0,
        paused: false,
        broken: false,
        task: None,
    };
    let mut sent = || {
        let mut count = 0;
        while helper.try_recv().is_ok() {
            count += 1;
        }
        count
    };
    let elapse = |link: &mut Link| {
        link.keyframe_asked = link.keyframe_asked.map(|at| at - KEYFRAME_REQUEST_HOLD);
    };
    assert!(link.retry_keyframe(), "an idle stream has nothing to retry");
    assert_eq!(sent(), 0, "and sends nothing");

    link.request_keyframe();
    assert_eq!(sent(), 1, "the first request");
    assert!(link.retry_keyframe());
    assert_eq!(sent(), 0, "held for a second");
    for retry in 1..=KEYFRAME_RETRIES {
        elapse(&mut link);
        assert!(link.retry_keyframe(), "retry {retry}");
        assert_eq!(sent(), 1);
    }
    elapse(&mut link);
    assert!(!link.retry_keyframe(), "every retry went unanswered");
    assert_eq!(sent(), 0);
    // Neither a viewer's request nor a full queue renews a spent wait.
    let spent = link.keyframe_asked;
    link.request_keyframe();
    assert_eq!(sent(), 0);
    assert_eq!(link.keyframe_asked, spent);
    assert_eq!(link.keyframe_retries, KEYFRAME_RETRIES);
    assert!(!link.retry_keyframe());

    // A keyframe answers: the next loss starts a fresh count.
    link.keyframe_asked = None;
    link.keyframe_retries = 0;
    link.request_keyframe();
    elapse(&mut link);
    assert!(link.retry_keyframe());
    assert_eq!(link.keyframe_retries, 1);
}
