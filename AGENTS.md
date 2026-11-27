# Bluebatt

See CLAUDE.md in this folder for the full project context. It applies equally to opencode and any other coding agent.

Short version: Windows system-tray app (Rust + Tauri v2) showing the battery level of paired Bluetooth devices. Written on Linux, built into a Windows installer by GitHub Actions, checked locally with `cargo check --target x86_64-pc-windows-msvc` from `src-tauri/`. Windows-only code goes behind `#[cfg(windows)]`.
