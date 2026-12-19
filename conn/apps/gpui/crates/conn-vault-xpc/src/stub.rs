//! Every platform other than macOS: Vault's Connected Apps service does not exist here.

use std::future::{Ready, ready};

use crate::{Error, Target};

pub(crate) type Exchange = Ready<Result<Vec<u8>, Error>>;

pub(crate) fn start(_payload: &[u8], _target: &Target) -> Exchange {
    ready(Err(Error::Unavailable))
}

pub(crate) fn trusts_development_vault() -> bool {
    false
}
