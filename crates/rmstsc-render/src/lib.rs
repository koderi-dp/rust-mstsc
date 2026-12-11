//! wgpu renderer for the remote desktop framebuffer: one texture, partial uploads of the changed
//! rectangle, and drawing scaled into a viewport. Portable: the same code runs on DirectX 12,
//! Vulkan and Metal through wgpu. [`compositor`] composes the desktop on the GPU from the graphics
//! pipeline's commands; `Renderer::show_texture` draws its output.

pub mod compositor;
mod device_loss;
mod renderer;
mod scale;

pub use device_loss::DeviceLoss;
pub use renderer::{DirtyRect, Renderer};
pub use scale::{Layout, ScaleMode, Viewport, layout};
