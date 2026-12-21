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
