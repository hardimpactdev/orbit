//! Decoded frames and the single-frame slot between a decode thread and the UI.

use std::sync::Mutex;

/// A decoded video frame in premultiplied 32-bit BGRA pixel order, rows tightly packed, ready
/// for `gpui_kit::RenderImage`.
#[derive(Debug)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// The newest decoded frame. Storing replaces a frame the UI has not taken, so a slow UI drops
/// stale frames instead of queueing them.
#[derive(Debug, Default)]
pub struct DecodedFrameSlot {
    latest: Mutex<Option<DecodedFrame>>,
}

impl DecodedFrameSlot {
    /// Puts `frame` in the slot, dropping any frame still there.
    pub fn store(&self, frame: DecodedFrame) {
        if let Ok(mut guard) = self.latest.lock() {
            *guard = Some(frame);
        }
    }

    /// Takes the newest frame, leaving the slot empty.
    pub fn take(&self) -> Option<DecodedFrame> {
        self.latest.lock().ok().and_then(|mut guard| guard.take())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoded_frame_slot_drops_stale_frames() {
        let slot = DecodedFrameSlot::default();
        slot.store(DecodedFrame {
            width: 10,
            height: 20,
            bgra: vec![1; 10 * 20 * 4],
        });
        slot.store(DecodedFrame {
            width: 30,
            height: 40,
            bgra: vec![2; 30 * 40 * 4],
        });
        let Some(latest) = slot.take() else {
            panic!("slot must return latest frame");
        };
        assert_eq!(
            (latest.width, latest.height),
            (30, 40),
            "slot must overwrite stale frame with newest"
        );
        assert!(
            slot.take().is_none(),
            "second take without new frame must be empty"
        );
    }
}
