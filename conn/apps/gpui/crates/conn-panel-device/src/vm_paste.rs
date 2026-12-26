//! Pastes on the Mac screen view, in step with the VM's clipboard writes.
//!
//! A paste sends the host clipboard as `set_clipboard`, then its V once the VM answers. The
//! VM holds one pasteboard and answers writes in order, with `clipboard_ack` or a terminal
//! error. So each answer belongs to the oldest write still out, and a paste's write goes out
//! only after the paste ahead of it pressed its V: a later write can never overtake an earlier
//! paste. A paste dropped meanwhile (timeout, focus loss, release, epoch change) keeps its
//! write's place, so that write's late answer is taken without pasting anything.
//!
//! GPUI-free and pure; the panel sends what it returns. The text is held only until its write
//! goes out.

use std::collections::VecDeque;

/// The VM's answer to a `set_clipboard` that it could not write.
pub(super) const CLIPBOARD_WRITE_ERRORS: [&str; 2] = ["clipboard_failed", "clipboard_too_large"];
/// The server's answer to a `get_clipboard` it turned away because too many still wait.
pub(super) const CLIPBOARD_READ_REFUSED: &str = "clipboard_busy";

/// How a paste's V goes out once its write is acknowledged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PasteKey {
    /// Today's path: one `key` tap with these modifiers.
    Tap { mods: u32 },
    /// Capture: the held-back physical V, as `raw_key`.
    Raw {
        /// The modifiers at the V press.
        mods: u32,
        /// The physical V went up meanwhile.
        released: bool,
    },
}

#[derive(Debug)]
struct Paste {
    id: u64,
    key: PasteKey,
    /// Not written yet: it waits for the paste ahead of it.
    text: Option<String>,
}

/// A write to send now.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Write {
    pub(super) id: u64,
    pub(super) text: String,
}

/// What an answer from the VM does.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Answer {
    /// The paste whose write it acknowledged: press its V now.
    pub(super) paste: Option<PasteKey>,
    /// The next paste's write, which may go out after that V.
    pub(super) write: Option<Write>,
}

/// The pastes waiting on this socket, and its writes not answered yet.
#[derive(Debug, Default)]
pub(super) struct PasteQueue {
    next_id: u64,
    /// Writes out on the socket, oldest first.
    writes: VecDeque<u64>,
    /// Pastes waiting, oldest first. Only the front one's write may be out.
    pastes: VecDeque<Paste>,
}

impl PasteQueue {
    /// Queues a paste of `text`; its write goes out now unless a paste waits ahead of it.
    pub(super) fn push(&mut self, text: String, key: PasteKey) -> (u64, Option<Write>) {
        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        let write_now = self.pastes.is_empty();
        self.pastes.push_back(Paste {
            id,
            key,
            text: (!write_now).then(|| text.clone()),
        });
        (id, write_now.then_some(Write { id, text }))
    }

    /// The write `id` went out on the socket.
    pub(super) fn written(&mut self, id: u64) {
        self.writes.push_back(id);
    }

    /// `clipboard_ack`: the oldest write is on the VM's pasteboard.
    pub(super) fn ack(&mut self) -> Answer {
        let Some(id) = self.writes.pop_front() else {
            return Answer::default();
        };
        if self
            .pastes
            .front()
            .is_some_and(|p| p.id == id && p.text.is_none())
        {
            let paste = self.pastes.pop_front().map(|p| p.key);
            return Answer {
                paste,
                write: self.next_write(),
            };
        }
        Answer::default()
    }

    /// A terminal write error: the oldest write failed, and so does its paste.
    pub(super) fn fail(&mut self) -> Option<Write> {
        let id = self.writes.pop_front()?;
        self.cancel(id)
    }

    /// Drops paste `id` (it timed out or its write could not be sent). Its write keeps its
    /// place; the next paste's write may go out.
    pub(super) fn cancel(&mut self, id: u64) -> Option<Write> {
        let at = self.pastes.iter().position(|p| p.id == id)?;
        self.pastes.remove(at);
        if at == 0 { self.next_write() } else { None }
    }

    /// Whether paste `id` still waits for its answer.
    pub(super) fn waiting(&self, id: u64) -> bool {
        self.pastes.iter().any(|p| p.id == id)
    }

    /// Drops every paste (focus loss, release, an epoch change). Writes keep their places.
    pub(super) fn cancel_all(&mut self) {
        self.pastes.clear();
    }

    /// A new socket: nothing is out, nothing waits.
    pub(super) fn reset(&mut self) {
        self.pastes.clear();
        self.writes.clear();
    }

    /// The physical V of the newest held-back paste went up. False when none waits for it.
    pub(super) fn release_v(&mut self) -> bool {
        let Some(PasteKey::Raw { released, .. }) =
            self.pastes.iter_mut().rev().map(|p| &mut p.key).find(|k| {
                matches!(
                    k,
                    PasteKey::Raw {
                        released: false,
                        ..
                    }
                )
            })
        else {
            return false;
        };
        *released = true;
        true
    }

    /// The front paste's write, if it has not gone out.
    fn next_write(&mut self) -> Option<Write> {
        let front = self.pastes.front_mut()?;
        let text = front.text.take()?;
        Some(Write { id: front.id, text })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAP: PasteKey = PasteKey::Tap { mods: 8 };

    fn written(queue: &mut PasteQueue, write: Option<Write>) -> u64 {
        let write = write.expect("a write goes out");
        queue.written(write.id);
        write.id
    }

    #[test]
    fn vm_paste_a_later_write_waits_for_the_paste_ahead() {
        let mut q = PasteQueue::default();
        let (a, write) = q.push("A".into(), TAP);
        assert_eq!(
            write,
            Some(Write {
                id: a,
                text: "A".into()
            })
        );
        q.written(a);
        let (b, write) = q.push("B".into(), TAP);
        assert_eq!(write, None, "B waits for A's V");
        let answer = q.ack();
        assert_eq!(answer.paste, Some(TAP), "A pastes");
        assert_eq!(
            answer.write,
            Some(Write {
                id: b,
                text: "B".into()
            }),
            "then B is written"
        );
        q.written(b);
        assert_eq!(q.ack().paste, Some(TAP), "B pastes");
        assert_eq!(q.ack(), Answer::default(), "an answer with no write");
    }

    #[test]
    fn vm_paste_a_failed_write_retires_its_paste() {
        let mut q = PasteQueue::default();
        let (a, w) = q.push("A".into(), TAP);
        written(&mut q, w);
        assert_eq!(q.fail(), None);
        assert!(!q.waiting(a));
        let (b, w) = q.push("B".into(), TAP);
        assert_eq!(written(&mut q, w), b, "the retry is written at once");
        assert_eq!(q.ack().paste, Some(TAP), "the retry's own answer pastes it");
    }

    #[test]
    fn vm_paste_a_timed_out_write_keeps_its_place() {
        let mut q = PasteQueue::default();
        let (a, w) = q.push("A".into(), TAP);
        written(&mut q, w);
        let (b, w) = q.push("B".into(), TAP);
        assert_eq!(w, None);
        let w = q.cancel(a);
        assert_eq!(
            w.as_ref().map(|w| w.id),
            Some(b),
            "B is written after A timed out"
        );
        written(&mut q, w);
        assert_eq!(q.ack(), Answer::default(), "A's late answer pastes nothing");
        assert_eq!(q.ack().paste, Some(TAP), "B's answer pastes B");
    }

    #[test]
    fn vm_paste_dropped_pastes_keep_their_writes_places() {
        let mut q = PasteQueue::default();
        let (_, w) = q.push("A".into(), TAP);
        written(&mut q, w);
        q.cancel_all();
        let (_, w) = q.push("B".into(), TAP);
        written(&mut q, w);
        assert_eq!(q.ack(), Answer::default(), "the dropped paste's answer");
        assert_eq!(q.ack().paste, Some(TAP));
        q.reset();
        assert_eq!(q.ack(), Answer::default(), "a new socket owes nothing");
    }

    #[test]
    fn vm_paste_marks_the_newest_held_v_released() {
        let mut q = PasteQueue::default();
        let raw = PasteKey::Raw {
            mods: 8,
            released: false,
        };
        let (_, w) = q.push("A".into(), raw);
        written(&mut q, w);
        assert!(q.release_v());
        let _ = q.push("B".into(), raw);
        assert!(q.release_v());
        assert!(!q.release_v(), "both are up");
        assert_eq!(
            q.ack().paste,
            Some(PasteKey::Raw {
                mods: 8,
                released: true
            })
        );
    }
}
