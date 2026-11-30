//! State of the runtime, native messaging, identity and management APIs, kept apart from the older fields of the host.

use super::native::NativeState;

#[derive(Default)]
pub struct RtState {
    pub(crate) native: NativeState,
}
