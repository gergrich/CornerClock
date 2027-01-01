# CornerClock

A tiny Rust Windows app that puts a translucent clock pill in the bottom-right corner of every monitor (per-monitor DPI aware, click-through, tray menu, optional start with Windows, OLED pixel shift).

## History
- **v1 (Dec 26, 2026)** – original build; hid itself over fullscreen apps.
- **v2 (Dec 31, 2026)** – stays on top of fullscreen (borderless/windowed) apps by re-asserting topmost on window events plus a 2 s backstop.
- **v3 (Dec 31, 2026)** – event-driven: foreground / move-size-end / minimize-end hooks and the shell's ABN_FULLSCREENAPP notification, skips redundant z-order calls, minute-aligned clock timer. ~0 ms CPU per idle minute.
- **v4 (Dec 31, 2026)** – OLED-safe drift across ~40×24 px box, per-monitor; bright text ARGB(255,250,250,250) on a near-opaque pill ARGB(235,18,18,20) on all monitors.

Build: `cargo build --release --target x86_64-pc-windows-gnu` (or natively on Windows with `cargo build --release`).
