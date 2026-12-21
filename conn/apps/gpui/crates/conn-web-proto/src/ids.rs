//! Durable identities shared by Commander and the host.

use serde::{Deserialize, Serialize};

macro_rules! id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub u64);
    };
}

id!(
    /// A browser page. It outlives Commander restarts: the host keeps the page and its id.
    PageId
);
id!(
    /// One committed document of a page. A navigation that commits a new document gets a new id,
    /// so a message aimed at an old document cannot reach its successor.
    DocumentId
);
id!(
    /// The term of a page's controller. The host raises it each time it grants control, and
    /// rejects mutating commands that carry an older epoch.
    ControllerEpoch
);
id!(
    /// The order of a controller's input events within one epoch.
    InputSeq
);
id!(
    /// Correlates a request with its reply.
    RequestId
);
id!(
    /// A JavaScript dialog awaiting the controller's answer.
    DialogId
);
id!(
    /// A file or folder picker awaiting the controller's answer.
    PickerId
);
id!(
    /// A right-click menu awaiting the controller's answer.
    MenuId
);
