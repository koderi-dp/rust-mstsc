//! wgpu renderer for the remote desktop framebuffer: one texture, partial uploads of the changed
//! rectangle, and drawing scaled into a viewport. Portable: the same code runs on DirectX 12,
//! Vulkan and Metal through wgpu.

mod renderer;
mod scale;

pub use renderer::{DirtyRect, Renderer};
pub use scale::{Layout, ScaleMode, Viewport, layout};
