//! The connection dialog's state and its validation (the drawing is in `ui.rs`).

use std::fmt;

use rmstsc_render::ScaleMode;
use rmstsc_session::Secret;

/// The session's resolution, chosen before connecting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayChoice {
    /// The monitor's resolution, in full screen.
    FullScreen,
    Fixed(u16, u16),
}

/// What the dialog's fields hold while it is open.
#[derive(Clone)]
pub struct ConnectionForm {
    /// "host" or "host:port".
    pub computer: String,
    /// "user", or "DOMAIN\user".
    pub user: String,
    pub password: String,
    pub remember: bool,
    pub display: DisplayChoice,
    pub scale: ScaleMode,
    /// Shown under the fields after a failed attempt.
    pub error: Option<String>,
}

impl Default for ConnectionForm {
    fn default() -> Self {
        Self {
            computer: String::new(),
            user: String::new(),
            password: String::new(),
            remember: false,
            display: DisplayChoice::Fixed(1280, 800),
            scale: ScaleMode::Native,
            error: None,
        }
    }
}

impl fmt::Debug for ConnectionForm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionForm")
            .field("computer", &self.computer)
            .field("user", &self.user)
            .field("password", &"***")
            .field("remember", &self.remember)
            .field("display", &self.display)
            .field("scale", &self.scale)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormError {
    MissingComputer,
    MissingUser,
    BadPort,
}

impl fmt::Display for FormError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            FormError::MissingComputer => "Enter the computer to connect to.",
            FormError::MissingUser => "Enter a user name.",
            FormError::BadPort => "The port after the colon must be a number from 1 to 65535.",
        })
    }
}

/// A validated request to connect.
#[derive(Debug)]
pub struct ConnectRequest {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub domain: Option<String>,
    pub password: Secret,
    pub remember: bool,
    pub display: DisplayChoice,
    pub scale: ScaleMode,
}

impl ConnectRequest {
    /// The same request again, password included, for a second attempt the user asked for (after
    /// accepting the server's certificate).
    pub fn duplicate(&self) -> Self {
        Self {
            host: self.host.clone(),
            port: self.port,
            user: self.user.clone(),
            domain: self.domain.clone(),
            password: Secret::new(self.password.expose().to_owned()),
            remember: self.remember,
            display: self.display,
            scale: self.scale,
        }
    }
}

/// "host" or "host:port" as host and port (3389 by default).
fn parse_computer(computer: &str) -> Result<(&str, u16), FormError> {
    let computer = computer.trim();
    if computer.is_empty() {
        return Err(FormError::MissingComputer);
    }
    let (host, port) = match computer.rsplit_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().ok().filter(|p| *p > 0).ok_or(FormError::BadPort)?),
        None => (computer, 3389),
    };
    if host.is_empty() {
        return Err(FormError::MissingComputer);
    }
    Ok((host, port))
}

impl ConnectionForm {
    /// The computer as typed so far, if it is one: host and port.
    pub fn endpoint(&self) -> Option<(String, u16)> {
        parse_computer(&self.computer).ok().map(|(host, port)| (host.to_owned(), port))
    }

    pub fn validate(&self) -> Result<ConnectRequest, FormError> {
        let (host, port) = parse_computer(&self.computer)?;
        let user = self.user.trim();
        let (domain, user) = match user.split_once('\\') {
            Some((domain, user)) => (Some(domain.to_owned()), user),
            None => (None, user),
        };
        if user.is_empty() {
            return Err(FormError::MissingUser);
        }
        Ok(ConnectRequest {
            host: host.to_owned(),
            port,
            user: user.to_owned(),
            domain,
            password: Secret::new(self.password.clone()),
            remember: self.remember,
            display: self.display,
            scale: self.scale,
        })
    }
}
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn filled() -> ConnectionForm {
        ConnectionForm {
            computer: "nuck10.lan".into(),
            user: "test".into(),
            password: "hunter2".into(),
            remember: true,
            ..ConnectionForm::default()
        }
    }

    #[test]
    fn dialog_state_debug_hides_password() {
        let form = filled();
        assert!(!format!("{form:?}").contains("hunter2"));
        let request = form.validate().unwrap();
        assert!(!format!("{request:?}").contains("hunter2"));
        assert_eq!(request.password.expose(), "hunter2");
    }

    #[test]
    fn dialog_rejects_empty_host_and_user() {
        let mut form = filled();
        form.computer = "  ".into();
        assert_eq!(form.validate().unwrap_err(), FormError::MissingComputer);
        let mut form = filled();
        form.user = String::new();
        assert_eq!(form.validate().unwrap_err(), FormError::MissingUser);
        let mut form = filled();
        form.computer = "host:notaport".into();
        assert_eq!(form.validate().unwrap_err(), FormError::BadPort);
    }

    #[test]
    fn computer_may_carry_a_port() {
        let mut form = filled();
        form.computer = "rdp.example.com:3390".into();
        let request = form.validate().unwrap();
        assert_eq!((request.host.as_str(), request.port), ("rdp.example.com", 3390));
        let request = filled().validate().unwrap();
        assert_eq!((request.host.as_str(), request.port), ("nuck10.lan", 3389));
    }

    #[test]
    fn the_dialog_knows_its_computer_while_it_is_typed() {
        let mut form = filled();
        assert_eq!(form.endpoint(), Some(("nuck10.lan".to_owned(), 3389)));
        form.computer = " rdp.example.com:3390 ".into();
        assert_eq!(form.endpoint(), Some(("rdp.example.com".to_owned(), 3390)));
        form.computer = "rdp.example.com:".into();
        assert_eq!(form.endpoint(), None);
        form.computer = String::new();
        assert_eq!(form.endpoint(), None);
    }

    #[test]
    fn a_request_can_be_repeated_with_the_same_password() {
        let request = filled().validate().unwrap();
        let again = request.duplicate();
        assert_eq!(again.password.expose(), "hunter2");
        assert_eq!((again.host.as_str(), again.port, again.user.as_str(), again.remember), ("nuck10.lan", 3389, "test", true));
        assert!(!format!("{again:?}").contains("hunter2"));
    }

    #[test]
    fn domain_user_is_split() {
        let mut form = filled();
        form.user = r"CORP\alice".into();
        let request = form.validate().unwrap();
        assert_eq!((request.domain.as_deref(), request.user.as_str()), (Some("CORP"), "alice"));
    }
}
