# rgpui-windows 1.8.1 local patch

Source: crates.io rgpui-windows 1.8.1, checksum b62abcc2ce9cfdfc70a80429e9e238371a2fbe36b7b9038d5a3ac522f27246f4; upstream https://github.com/launcher-rs/rgpui, Apache-2.0. Upstream license is retained.

Only three source files differ:
- events.rs: relay the standard TaskbarCreated message from top-level app windows to rgpui's existing message-only platform window.
- platform.rs: dispatch the relayed message to the existing tray state.
- tray.rs: restore the existing notification icon with its HWND, ID, callback, current HICON, and tooltip; fallback to modify if repeated notification. Remember successful registration only.

Remove the Cargo.toml patch when upstream fixes TaskbarCreated handling. No system-wide Cargo registry changes.
