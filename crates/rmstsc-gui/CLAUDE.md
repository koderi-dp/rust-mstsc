# rmstsc-gui: easy to get wrong

Loaded in addition to the root `CLAUDE.md` when working in this crate.

- The window must not register for raw keyboard input: `rmstsc-gui` calls
  `listen_device_events(DeviceEvents::Never)`. With winit's default, Windows
  does not call the system-key hook reliably while our window is in front.
