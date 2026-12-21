//! macOS distributed notifications (`NSDistributedNotificationCenter`) behind a safe API, so
//! the Mac screen view can talk to other apps of the same user without `unsafe` of its own.
//!
//! Only flat `userInfo` dictionaries of string keys and integer or boolean values are
//! supported: [`post`] sends them, and [`observe`] hands every integer-valued entry of a
//! received notification to its callback. Off macOS both are no-ops: [`post`] sends nothing and
//! [`observe`] returns `None`.

use std::collections::BTreeMap;

/// A `userInfo` value [`post`] sends, as an `NSNumber`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserInfoValue {
    Bool(bool),
    Int(i64),
}

/// The integer entries of a received notification's `userInfo` (booleans read as `0` / `1`).
pub type UserInfo = BTreeMap<String, i64>;

/// Posts the distributed notification `name` with `user_info`, delivered immediately.
pub fn post(name: &str, user_info: &[(&str, UserInfoValue)]) {
    imp::post(name, user_info);
}

/// Calls `callback` for every distributed notification named `name`, on the main thread, until
/// the returned [`Observer`] is dropped. `None` off macOS.
pub fn observe<F>(name: &str, callback: F) -> Option<Observer>
where
    F: Fn(UserInfo) + Send + Sync + 'static,
{
    imp::observe(name, callback)
}

/// A registered [`observe`] callback; dropping it stops the callbacks.
pub struct Observer {
    #[cfg(target_os = "macos")]
    token:
        objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2::runtime::NSObjectProtocol>>,
}

impl std::fmt::Debug for Observer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Observer").finish_non_exhaustive()
    }
}

#[cfg(target_os = "macos")]
impl Drop for Observer {
    fn drop(&mut self) {
        imp::remove(self);
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ptr::NonNull;

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_foundation::{
        NSDictionary, NSDistributedNotificationCenter, NSNotification, NSNumber, NSString,
    };

    use super::{Observer, UserInfo, UserInfoValue};

    pub(super) fn post(name: &str, user_info: &[(&str, UserInfoValue)]) {
        let keys: Vec<Retained<NSString>> = user_info
            .iter()
            .map(|(k, _)| NSString::from_str(k))
            .collect();
        let values: Vec<Retained<NSNumber>> = user_info
            .iter()
            .map(|(_, v)| match *v {
                UserInfoValue::Bool(b) => NSNumber::new_bool(b),
                UserInfoValue::Int(i) => NSNumber::new_i64(i),
            })
            .collect();
        let key_refs: Vec<&NSString> = keys.iter().map(|k| &**k).collect();
        let value_refs: Vec<&AnyObject> = values.iter().map(|v| -> &AnyObject { v }).collect();
        let dict = NSDictionary::<NSString, AnyObject>::from_slices(&key_refs, &value_refs);
        // SAFETY: an `NSDictionary<NSString, AnyObject>` is an `NSDictionary`; the generic
        // parameters only exist on the Rust side, and `AnyObject` keys accept any object.
        let dict: Retained<NSDictionary> = unsafe { Retained::cast_unchecked(dict) };
        let name = NSString::from_str(name);
        let center = NSDistributedNotificationCenter::defaultCenter();
        // SAFETY: `userInfo` holds only `NSString` keys and `NSNumber` values, which are
        // property-list types as distributed notifications require.
        unsafe {
            center.postNotificationName_object_userInfo_deliverImmediately(
                &name,
                None,
                Some(&dict),
                true,
            );
        }
    }

    pub(super) fn observe<F>(name: &str, callback: F) -> Option<Observer>
    where
        F: Fn(UserInfo) + Send + Sync + 'static,
    {
        let block = RcBlock::new(move |notification: NonNull<NSNotification>| {
            // SAFETY: the center passes a valid notification for the duration of the call.
            let notification = unsafe { notification.as_ref() };
            callback(read_user_info(notification));
        });
        let name = NSString::from_str(name);
        let center = NSDistributedNotificationCenter::defaultCenter();
        // SAFETY: no `object` filter; no queue, so the block runs where the center delivers
        // distributed notifications (the main run loop); the block only captures a
        // `Send + Sync` callback, so it may be called from any thread.
        let token = unsafe {
            center.addObserverForName_object_queue_usingBlock(Some(&name), None, None, &block)
        };
        Some(Observer { token })
    }

    pub(super) fn remove(observer: &Observer) {
        let center = NSDistributedNotificationCenter::defaultCenter();
        let token: &AnyObject = observer.token.as_ref();
        // SAFETY: `token` is the observer object `addObserverForName:...` returned for this
        // center, as `removeObserver:` expects.
        unsafe { center.removeObserver(token) };
    }

    fn read_user_info(notification: &NSNotification) -> UserInfo {
        let mut out = UserInfo::new();
        let Some(dict) = notification.userInfo() else {
            return out;
        };
        let (keys, values) = dict.to_vecs();
        for (key, value) in keys.iter().zip(&values) {
            let (Some(key), Some(value)) = (
                key.downcast_ref::<NSString>(),
                value.downcast_ref::<NSNumber>(),
            ) else {
                continue;
            };
            out.insert(key.to_string(), value.as_i64());
        }
        out
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::{Observer, UserInfo, UserInfoValue};

    pub(super) fn post(_name: &str, _user_info: &[(&str, UserInfoValue)]) {}

    pub(super) fn observe<F>(_name: &str, _callback: F) -> Option<Observer>
    where
        F: Fn(UserInfo) + Send + Sync + 'static,
    {
        None
    }
}
