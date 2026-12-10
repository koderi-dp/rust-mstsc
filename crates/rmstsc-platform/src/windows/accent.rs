//! The Windows accent colour through WinRT's `UISettings` (a safe API; no `unsafe` here).

use windows::UI::ViewManagement::{UIColorType, UISettings};

use crate::accent::AccentColours;

pub fn read() -> Option<AccentColours> {
    let settings = UISettings::new().ok()?;
    let colour = |kind: UIColorType| -> Option<[u8; 3]> {
        let c = settings.GetColorValue(kind).ok()?;
        Some([c.R, c.G, c.B])
    };
    Some(AccentColours {
        accent: colour(UIColorType::Accent)?,
        light: colour(UIColorType::AccentLight2)?,
        dark: colour(UIColorType::AccentDark1)?,
    })
}
