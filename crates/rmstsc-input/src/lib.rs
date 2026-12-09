//! Translates winit keyboard and mouse events into RDP input. Pure: no window and no OS calls, so
//! every mapping is unit-tested on every platform.

mod keymap;
mod translate;

pub use keymap::scancode;
pub use translate::{Events, InputTranslator, LockKeys, Viewport};
