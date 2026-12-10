/// The user's accent colour and the two shades Fluent uses on filled controls: `light` in dark mode,
/// `dark` in light mode. RGB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccentColours {
    pub accent: [u8; 3],
    pub light: [u8; 3],
    pub dark: [u8; 3],
}
