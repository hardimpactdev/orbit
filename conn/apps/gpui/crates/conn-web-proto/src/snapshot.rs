//! Immutable page snapshots.

use crate::ids::{ControllerEpoch, DocumentId, PageId};
use serde::{Deserialize, Serialize};

/// The whole observable state of a page at one revision. The host sends a fresh snapshot on every
/// change and never patches an old one, so a peer that misses messages recovers from the next.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageSnapshot {
    /// The page.
    pub page: PageId,
    /// Raised by one on every change of the page.
    pub revision: u64,
    /// Raised by one on every committed navigation and every main-frame load failure, whether
    /// or not anyone is attached. A peer that reattaches to a page compares it, with
    /// [`document`](Self::document), against what it recorded to tell whether the page still
    /// shows the document it knew.
    #[serde(default)]
    pub nav_seq: u64,
    /// The committed document, once one has committed.
    pub document: Option<DocumentId>,
    /// The committed URL.
    pub url: String,
    /// The committed document's serialized origin.
    pub origin: Option<String>,
    /// The document title.
    pub title: String,
    /// Load progress.
    pub loading: LoadingState,
    /// Whether history can go back.
    pub can_go_back: bool,
    /// Whether history can go forward.
    pub can_go_forward: bool,
    /// The current controller's epoch, if the page has a controller.
    pub controller_epoch: Option<ControllerEpoch>,
    /// The frame ring the page paints into, once it has one.
    pub frame: Option<FrameGeometry>,
    /// Whether DevTools are open for the page.
    pub devtools_open: bool,
    /// The page's DevTools companion page, while DevTools are open.
    pub devtools: Option<PageId>,
    /// For a DevTools companion page: the page it inspects. Its controller is always that page's.
    pub devtools_parent: Option<PageId>,
    /// Whether the committed document holds a host credential lock: from the moment a locking
    /// `FillCredential` is accepted until a new top-level document commits. While it is set the
    /// host refuses scripts, DevTools, CDP (but for a few `Page` methods) and raw console output
    /// for the page.
    #[serde(default)]
    pub credential_locked: bool,
}

/// Load progress of a page.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LoadingState {
    /// Nothing is loading.
    Idle,
    /// A load is in progress.
    Loading {
        /// Progress in `0.0..=1.0`.
        progress: f32,
    },
    /// The last load failed.
    Failed {
        /// Chromium's net error code.
        error_code: i32,
    },
}

/// The geometry of a page's current frame ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameGeometry {
    /// The ring's generation; a resize allocates a new ring with a higher one.
    pub generation: u64,
    /// Frame width in device pixels.
    pub width: u32,
    /// Frame height in device pixels.
    pub height: u32,
    /// Device scale factor times 1000 (2000 on Retina).
    pub scale_milli: u32,
}
