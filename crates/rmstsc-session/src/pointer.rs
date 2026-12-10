use std::sync::Arc;

/// A pointer (mouse cursor) shape sent by the server: RGBA pixels with premultiplied alpha, row by
/// row, and the hotspot (the pixel that points).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PointerShape {
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba: Arc<[u8]>,
}

/// What the server says about the pointer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PointerEvent {
    /// Use the system's default arrow.
    Default,
    /// Hide the pointer (for example while typing, or in a full-screen video).
    Hidden,
    /// The server moved the pointer to this desktop position.
    Position { x: u16, y: u16 },
    /// Use this shape.
    Shape(PointerShape),
}

impl PointerEvent {
    /// Shape changes must reach the window (a lost one leaves the wrong cursor showing); position
    /// updates may be dropped like frame notifications.
    pub(crate) fn is_droppable(&self) -> bool {
        matches!(self, PointerEvent::Position { .. })
    }
}
