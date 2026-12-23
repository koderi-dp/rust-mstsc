//! The last computer connected to, which the dialog starts with when the command line names none
//! (a program opened from the Dock has no command line). Never the password: that is the credential
//! store's. A small text file, `key=value` per line; anything unreadable in it counts as absent.

use std::path::{Path, PathBuf};

use rmstsc_render::ScaleMode;

use crate::dialog::{ConnectRequest, ConnectionForm, DisplayChoice};

pub struct Recent(Option<PathBuf>);

impl Recent {
    /// In the program's settings directory; remembers nothing where there is none.
    pub fn of_user() -> Self {
        Self(rmstsc_platform::settings_dir().map(|dir| dir.join("last-connection")))
    }

    pub fn store(&self, request: &ConnectRequest) {
        let Some(path) = &self.0 else { return };
        if let Err(error) = write(path, &encode(request)) {
            tracing::warn!(%error, "cannot remember the computer for the next start");
        }
    }

    /// The scaling was changed during the session; the rest stays as it was stored.
    pub fn store_scale(&self, scale: ScaleMode) {
        let Some((path, text)) = self.0.as_ref().and_then(|path| Some((path, std::fs::read_to_string(path).ok()?))) else { return };
        if let Err(error) = write(path, &with_scale(&text, scale)) {
            tracing::warn!(%error, "cannot remember the scaling for the next start");
        }
    }

    pub fn fill(&self, form: &mut ConnectionForm) {
        if let Some(text) = self.0.as_ref().and_then(|path| std::fs::read_to_string(path).ok()) {
            decode(&text, form);
        }
    }
}

fn write(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, text)
}

fn scale_name(scale: ScaleMode) -> &'static str {
    match scale {
        ScaleMode::Native => "native",
        ScaleMode::Fit => "fit",
        ScaleMode::Stretch => "stretch",
    }
}

fn with_scale(text: &str, scale: ScaleMode) -> String {
    let others = text.lines().filter(|line| !line.starts_with("scale=")).map(|line| format!("{line}\n"));
    others.chain([format!("scale={}\n", scale_name(scale))]).collect()
}

fn encode(request: &ConnectRequest) -> String {
    let computer = if request.port == 3389 { request.host.clone() } else { format!("{}:{}", request.host, request.port) };
    let user = request.domain.as_ref().map_or_else(|| request.user.clone(), |domain| format!("{domain}\\{}", request.user));
    let display = match request.display {
        DisplayChoice::FullScreen => "fullscreen".to_owned(),
        DisplayChoice::Fixed(width, height) => format!("{width}x{height}"),
    };
    [("computer", computer), ("user", user), ("display", display), ("scale", scale_name(request.scale).to_owned())]
        .iter()
        .filter(|(_, value)| !value.contains(char::is_control))
        .map(|(key, value)| format!("{key}={value}\n"))
        .collect()
}

fn decode(text: &str, form: &mut ConnectionForm) {
    for (key, value) in text.lines().filter_map(|line| line.split_once('=')) {
        match key {
            "computer" => form.computer = value.to_owned(),
            "user" => form.user = value.to_owned(),
            "display" if value == "fullscreen" => form.display = DisplayChoice::FullScreen,
            "display" => {
                let size = value.split_once('x').and_then(|(w, h)| Some((w.parse::<u16>().ok()?, h.parse::<u16>().ok()?)));
                if let Some((width, height)) = size.filter(|(w, h)| (200..=8192).contains(w) && (200..=8192).contains(h)) {
                    form.display = DisplayChoice::Fixed(width, height);
                }
            }
            "scale" => {
                let known = [ScaleMode::Native, ScaleMode::Fit, ScaleMode::Stretch].into_iter().find(|scale| scale_name(*scale) == value);
                form.scale = known.unwrap_or(form.scale);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn form(computer: &str, user: &str, display: DisplayChoice) -> ConnectionForm {
        ConnectionForm { computer: computer.into(), user: user.into(), password: "hunter2".into(), display, ..ConnectionForm::default() }
    }

    #[test]
    fn the_dialog_starts_with_the_last_computer_but_not_its_password() {
        for (computer, user, display) in
            [("pc.lan", "me", DisplayChoice::Fixed(2560, 1600)), ("pc.lan:3390", r"CORP\me=x", DisplayChoice::FullScreen)]
        {
            let text = encode(&form(computer, user, display).validate().unwrap());
            assert!(!text.contains("hunter2"));
            let mut next = ConnectionForm::default();
            decode(&text, &mut next);
            assert_eq!((next.computer.as_str(), next.user.as_str(), next.display), (computer, user, display));
        }
    }

    #[test]
    fn the_scaling_is_kept_also_when_changed_during_the_session() {
        for scale in [ScaleMode::Native, ScaleMode::Fit, ScaleMode::Stretch] {
            let mut first = form("pc.lan:3390", "me", DisplayChoice::FullScreen);
            first.scale = scale;
            let text = encode(&first.validate().unwrap());
            let mut next = ConnectionForm::default();
            decode(&text, &mut next);
            assert_eq!(next.scale, scale);
            for changed in [ScaleMode::Fit, ScaleMode::Native] {
                let text = with_scale(&text, changed);
                assert_eq!(text.matches("scale=").count(), 1);
                decode(&text, &mut next);
                assert_eq!((next.scale, next.computer.as_str(), next.display), (changed, "pc.lan:3390", DisplayChoice::FullScreen));
            }
        }
    }

    #[test]
    fn a_damaged_file_leaves_the_defaults() {
        let mut next = ConnectionForm::default();
        decode("nonsense\ndisplay=0x0\ndisplay=ax9\nscale=huge\nother=1\n", &mut next);
        assert_eq!((next.computer.as_str(), next.display), ("", ConnectionForm::default().display));
    }
}
