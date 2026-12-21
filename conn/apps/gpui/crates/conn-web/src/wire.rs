//! Conversions between `conn-web`'s view types and their `conn-web-proto` wire forms, for the
//! persistent CEF host and its clients. They need no CEF.

use crate::{CursorKind, HiddenMode, LoadError, ToolbarResponse};
use conn_web_proto::PageId;

impl From<conn_web_proto::HiddenMode> for HiddenMode {
    fn from(mode: conn_web_proto::HiddenMode) -> Self {
        match mode {
            conn_web_proto::HiddenMode::Suspend => Self::Suspend,
            conn_web_proto::HiddenMode::KeepRunning => Self::KeepRunning,
        }
    }
}

impl From<HiddenMode> for conn_web_proto::HiddenMode {
    fn from(mode: HiddenMode) -> Self {
        match mode {
            HiddenMode::Suspend => Self::Suspend,
            HiddenMode::KeepRunning => Self::KeepRunning,
        }
    }
}

impl From<CursorKind> for conn_web_proto::Cursor {
    fn from(kind: CursorKind) -> Self {
        match kind {
            CursorKind::Default => Self::Default,
            CursorKind::Pointer => Self::Pointer,
            CursorKind::Text => Self::Text,
            CursorKind::Crosshair => Self::Crosshair,
            CursorKind::Move => Self::Move,
            CursorKind::Wait => Self::Wait,
            CursorKind::NotAllowed => Self::NotAllowed,
            CursorKind::Grab => Self::Grab,
            CursorKind::Grabbing => Self::Grabbing,
            CursorKind::ResizeEW => Self::ResizeEw,
            CursorKind::ResizeNS => Self::ResizeNs,
            CursorKind::ResizeNESW => Self::ResizeNesw,
            CursorKind::ResizeNWSE => Self::ResizeNwse,
            CursorKind::ResizeCol => Self::ResizeCol,
            CursorKind::ResizeRow => Self::ResizeRow,
            CursorKind::VerticalText => Self::VerticalText,
            CursorKind::ContextMenu => Self::ContextMenu,
            CursorKind::Alias => Self::Alias,
            CursorKind::Copy => Self::Copy,
        }
    }
}

impl From<conn_web_proto::Cursor> for CursorKind {
    fn from(cursor: conn_web_proto::Cursor) -> Self {
        match cursor {
            conn_web_proto::Cursor::Default => Self::Default,
            conn_web_proto::Cursor::Pointer => Self::Pointer,
            conn_web_proto::Cursor::Text => Self::Text,
            conn_web_proto::Cursor::Crosshair => Self::Crosshair,
            conn_web_proto::Cursor::Move => Self::Move,
            conn_web_proto::Cursor::Wait => Self::Wait,
            conn_web_proto::Cursor::NotAllowed => Self::NotAllowed,
            conn_web_proto::Cursor::Grab => Self::Grab,
            conn_web_proto::Cursor::Grabbing => Self::Grabbing,
            conn_web_proto::Cursor::ResizeEw => Self::ResizeEW,
            conn_web_proto::Cursor::ResizeNs => Self::ResizeNS,
            conn_web_proto::Cursor::ResizeNesw => Self::ResizeNESW,
            conn_web_proto::Cursor::ResizeNwse => Self::ResizeNWSE,
            conn_web_proto::Cursor::ResizeCol => Self::ResizeCol,
            conn_web_proto::Cursor::ResizeRow => Self::ResizeRow,
            conn_web_proto::Cursor::VerticalText => Self::VerticalText,
            conn_web_proto::Cursor::ContextMenu => Self::ContextMenu,
            conn_web_proto::Cursor::Alias => Self::Alias,
            conn_web_proto::Cursor::Copy => Self::Copy,
        }
    }
}

impl ToolbarResponse {
    /// The wire form of this response of `page`: all five fields, headers absent included.
    #[must_use]
    pub fn into_wire(self, page: PageId) -> conn_web_proto::ToolbarResponse {
        conn_web_proto::ToolbarResponse {
            page,
            document: self.document,
            method: self.method,
            url: self.url,
            full: self.full,
            summary: self.summary,
        }
    }
}

impl LoadError {
    /// The wire form of this failure of a frame of `page`.
    #[must_use]
    pub fn to_wire(&self, page: PageId, main_frame: bool) -> conn_web_proto::LoadEvent {
        conn_web_proto::LoadEvent::Error {
            page,
            url: self.url.clone(),
            code: self.code,
            text: self.text.clone(),
            main_frame,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_modes_and_cursors_round_trip() {
        for mode in [HiddenMode::Suspend, HiddenMode::KeepRunning] {
            assert_eq!(
                HiddenMode::from(conn_web_proto::HiddenMode::from(mode)),
                mode
            );
        }
        assert_eq!(
            HiddenMode::from(conn_web_proto::HiddenMode::default()),
            HiddenMode::default()
        );
        for kind in [
            CursorKind::Default,
            CursorKind::Pointer,
            CursorKind::Text,
            CursorKind::Crosshair,
            CursorKind::Move,
            CursorKind::Wait,
            CursorKind::NotAllowed,
            CursorKind::Grab,
            CursorKind::Grabbing,
            CursorKind::ResizeEW,
            CursorKind::ResizeNS,
            CursorKind::ResizeNESW,
            CursorKind::ResizeNWSE,
            CursorKind::ResizeCol,
            CursorKind::ResizeRow,
            CursorKind::VerticalText,
            CursorKind::ContextMenu,
            CursorKind::Alias,
            CursorKind::Copy,
        ] {
            assert_eq!(CursorKind::from(conn_web_proto::Cursor::from(kind)), kind);
        }
    }

    #[test]
    fn the_wire_frame_rate_limit_is_the_views() {
        assert_eq!(
            i64::from(conn_web_proto::MAX_FRAME_RATE),
            i64::from(crate::MAX_FRAME_RATE)
        );
    }

    #[test]
    fn toolbar_responses_keep_absent_headers() {
        let wire = ToolbarResponse {
            document: true,
            method: "GET".into(),
            url: "https://app.test/".into(),
            full: None,
            summary: Some("s".into()),
        }
        .into_wire(PageId(7));
        assert_eq!(wire.page, PageId(7));
        assert!(wire.document && wire.full.is_none());
        assert_eq!(wire.summary.as_deref(), Some("s"));
    }
}
