//! Keeping deep requests off the stack.

use std::future::Future;
use std::pin::Pin;

/// The future `make` builds, on the heap. A debug build gives every future
/// an async fn awaits its own slot in that fn's poll frame, taken branch or
/// not, so a fn awaiting many large ones costs hundreds of KB each time it
/// is on the stack. `Box::pin(f())` in place still builds the future in the
/// caller's frame first; here it is built in this one, which has returned
/// by the time the future runs.
#[inline(never)]
pub fn on_heap<F: Future>(make: impl FnOnce() -> F) -> Pin<Box<F>> {
    Box::pin(make())
}
