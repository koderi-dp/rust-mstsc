//! Embeds the application icon in the Windows executable (Explorer, taskbar, Alt+Tab). Other
//! systems take the icon from the window at run time (`icon.rs`).

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("assets/icon.ico");
        if let Err(e) = resource.compile() {
            // Without the Windows SDK's resource compiler the exe simply has no embedded icon.
            println!("cargo:warning=the application icon was not embedded: {e}");
        }
    }
}
