/// The operating system's user-interface font, so the window's dialog and bars look native.
#[derive(Clone, Debug)]
pub struct UiFont {
    pub name: String,
    pub bytes: Vec<u8>,
}
