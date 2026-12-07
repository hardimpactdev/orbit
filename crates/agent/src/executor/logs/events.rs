//! The `log.lines` and `log.ended` events of one live stream, each a JSON message on the stream's NATS subject
//! (`<prefix>.logs.<node>.<stream>`).
//!
//! Ported from the old Orbit agent's `apps/agent/src/logs/events.rs` (ADR 0153), which sent `client-log` and
//! `client-log-end` frames on a Reverb channel. Frames keep Reverb's 10,000-byte cap, so the Gateway can relay each one
//! to a viewer as it is.
use super::limits::{TRUNCATED, floor_char_boundary};
use serde::Serialize;
use serde_json::{Value, json};

pub const LOG_EVENT: &str = "log.lines";
pub const LOG_END_EVENT: &str = "log.ended";
/// The most bytes one serialized frame takes (Reverb's request cap, as in Orbit).
pub const FRAME_LIMIT: usize = 10_000;

/// One event of a stream, as the agent publishes it: `{"event": ..., "data": {...}}`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Frame {
    pub event: String,
    pub data: Value,
}

fn frame(event: &str, data: Value) -> Frame {
    Frame {
        event: event.into(),
        data,
    }
}

/// The bytes one character takes inside a JSON string, as serde_json writes it.
fn escaped_char_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{08}' | '\u{0c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}
/// The bytes a line takes as a JSON string, with its quotes.
pub fn json_string_len(line: &str) -> usize {
    2 + line.chars().map(escaped_char_len).sum::<usize>()
}

/// Cuts a line so that it takes at most `budget` bytes as a JSON string, ending with `[truncated]`.
fn cut_to_json_budget(line: &str, budget: usize) -> String {
    let room = budget.saturating_sub(2 + TRUNCATED.len());
    let mut used = 0;
    let mut end = 0;
    for (index, c) in line.char_indices() {
        let size = escaped_char_len(c);
        if used + size > room {
            break;
        }
        used += size;
        end = index + c.len_utf8();
    }
    format!("{}{TRUNCATED}", &line[..floor_char_boundary(line, end)])
}

/// The frame size of an event with no lines and the largest counters, so real frames never exceed it.
fn frame_overhead(stream: &str) -> Result<usize, serde_json::Error> {
    let probe = frame(
        LOG_EVENT,
        json!({"stream": stream, "sequence": u64::MAX, "lines": [], "dropped": u64::MAX, "skipped": u64::MAX, "first_done": true}),
    );
    Ok(serde_json::to_vec(&probe)?.len())
}

/// Splits one batch into `client-log` events whose frames stay within the Pusher limit. `dropped` and
/// `skipped` go in the first event. A line that cannot fit even alone is cut further. With `first_done`, the
/// last event of the batch says that the stream's first lines are complete, also when the batch is empty.
pub fn log_frames(
    stream: &str,
    sequence: &mut u64,
    lines: Vec<String>,
    dropped: u64,
    skipped: u64,
    first_done: bool,
) -> Result<Vec<Frame>, serde_json::Error> {
    let overhead = frame_overhead(stream)?;
    let budget = FRAME_LIMIT.saturating_sub(overhead);
    let mut parts: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut size = 0;
    for line in lines {
        let mut line = line;
        let mut len = json_string_len(&line);
        if len > budget {
            line = cut_to_json_budget(&line, budget);
            len = json_string_len(&line);
        }
        let comma = usize::from(!current.is_empty());
        if !current.is_empty() && size + comma + len > budget {
            parts.push(std::mem::take(&mut current));
            size = 0;
        }
        size += usize::from(!current.is_empty()) + len;
        current.push(line);
    }
    if !current.is_empty() || parts.is_empty() {
        parts.push(current);
    }
    let mut frames = Vec::with_capacity(parts.len());
    let last = parts.len() - 1;
    for (index, lines) in parts.into_iter().enumerate() {
        *sequence += 1;
        let (dropped, skipped) = if index == 0 {
            (dropped, skipped)
        } else {
            (0, 0)
        };
        let mut data = json!({"stream": stream, "sequence": *sequence, "lines": lines, "dropped": dropped, "skipped": skipped});
        if first_done && index == last {
            data["first_done"] = json!(true);
        }
        let event = frame(LOG_EVENT, data);
        debug_assert!(serde_json::to_vec(&event)?.len() <= FRAME_LIMIT);
        frames.push(event);
    }
    Ok(frames)
}

pub fn log_end_frame(stream: &str, reason: &str) -> Frame {
    frame(LOG_END_EVENT, json!({"stream": stream, "reason": reason}))
}

#[cfg(test)]
mod tests {
    use super::super::limits::{MAX_LINE_BYTES, cut_line};
    use super::*;

    fn stream() -> String {
        "0123456789abcdef0123456789abcdef".into()
    }

    #[test]
    fn json_length_matches_serde() {
        for line in ["plain", "quote\" back\\ tab\t", "\u{1}\u{1f}\u{7f}é🙂", ""] {
            assert_eq!(
                json_string_len(line),
                serde_json::to_string(line).unwrap().len()
            );
        }
    }

    #[test]
    fn one_event_with_every_field() {
        let mut sequence = 0;
        let frames = log_frames(
            &stream(),
            &mut sequence,
            vec!["a".into(), "b".into()],
            3,
            4,
            false,
        )
        .unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].event, "log.lines");
        assert_eq!(
            frames[0].data,
            json!({"stream": stream(), "sequence": 1, "lines": ["a", "b"], "dropped": 3, "skipped": 4})
        );
        assert_eq!(sequence, 1);
    }

    #[test]
    fn large_batches_split_into_frames_within_the_limit() {
        let mut sequence = 7;
        let lines: Vec<String> = (0..600)
            .map(|i| format!("{i} {}", "\"\u{1}é".repeat(i % 50)))
            .chain(std::iter::once("x".repeat(8192)))
            .chain(std::iter::once("\u{1}".repeat(8000)))
            .collect();
        let frames = log_frames(&stream(), &mut sequence, lines.clone(), 9, 10, false).unwrap();
        assert!(frames.len() > 5);
        let mut seen = Vec::new();
        for (index, frame) in frames.iter().enumerate() {
            assert!(serde_json::to_vec(frame).unwrap().len() <= FRAME_LIMIT);
            assert_eq!(frame.data["sequence"], 8 + index as u64);
            let expected = if index == 0 { (9, 10) } else { (0, 0) };
            assert_eq!(frame.data["dropped"], expected.0);
            assert_eq!(frame.data["skipped"], expected.1);
            for line in frame.data["lines"].as_array().unwrap() {
                seen.push(line.as_str().unwrap().to_owned());
            }
        }
        assert_eq!(seen.len(), lines.len());
        assert_eq!(&seen[..601], &lines[..601]);
        assert!(seen[601].ends_with("[truncated]"));
        assert!(seen[601].len() < 8000);
    }

    /// A line of close to 8 KiB of non-ASCII text keeps every character: the frame carries it as UTF-8.
    #[test]
    fn a_line_of_close_to_8_kib_of_non_ascii_text_stays_whole() {
        for character in ["é", "日", "😀"] {
            let line = format!("text {}", character.repeat(8187 / character.len()));
            assert!(line.len() > 8180);
            assert_eq!(cut_line(&line, MAX_LINE_BYTES), line);
            let mut sequence = 0;
            let frames =
                log_frames(&stream(), &mut sequence, vec![line.clone()], 0, 0, false).unwrap();
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].data["lines"], json!([line]));
            assert!(serde_json::to_vec(&frames[0]).unwrap().len() <= FRAME_LIMIT);
        }
    }

    #[test]
    fn end_event_names_the_stream_and_reason() {
        let end = log_end_frame(&stream(), "source_unavailable");
        assert_eq!(end.event, "log.ended");
        assert_eq!(
            end.data,
            json!({"stream": stream(), "reason": "source_unavailable"})
        );
    }

    #[test]
    fn only_the_last_event_of_the_first_batch_says_it_is_done() {
        let mut sequence = 0;
        let big = "x".repeat(40 * 1024);
        let frames = log_frames(
            &stream(),
            &mut sequence,
            vec![big.clone(), big.clone(), big],
            0,
            0,
            true,
        )
        .unwrap();
        assert!(frames.len() > 1);
        let done: Vec<bool> = frames
            .iter()
            .map(|f| f.data["first_done"] == true)
            .collect();
        assert_eq!(done.iter().filter(|d| **d).count(), 1);
        assert!(done.last().copied().unwrap());
    }

    #[test]
    fn an_empty_first_batch_is_one_event_that_says_it_is_done() {
        let mut sequence = 0;
        let frames = log_frames(&stream(), &mut sequence, vec![], 0, 0, true).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].data["lines"], serde_json::json!([]));
        assert_eq!(frames[0].data["first_done"], true);
    }
}
