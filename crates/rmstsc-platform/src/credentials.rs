use zeroize::Zeroizing;

/// Which stored password: one per host, port and user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialKey {
    pub host: String,
    pub port: u16,
    pub user: String,
}

impl CredentialKey {
    /// The name the password is stored under ("rmstsc:host:port"); the user is stored alongside.
    pub fn service(&self) -> String {
        format!("rmstsc:{}:{}", self.host, self.port)
    }
}

/// Saved passwords ("Remember password"). Implementations never log or print passwords.
pub trait CredentialStore: Send + Sync {
    /// Whether passwords can be stored here; the dialog hides "Remember password" if not.
    fn is_available(&self) -> bool;
    /// The stored password, if any. The returned memory is zeroed on drop.
    fn load(&self, key: &CredentialKey) -> anyhow::Result<Option<Zeroizing<String>>>;
    fn store(&self, key: &CredentialKey, password: &str) -> anyhow::Result<()>;
    /// Removes the stored password; nothing stored is not an error.
    fn forget(&self, key: &CredentialKey) -> anyhow::Result<()>;
}
