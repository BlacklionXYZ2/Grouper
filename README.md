# Grouper

A multi-device AI agent orchestrator and persistent workspace hub written in Rust, Swift, and TypeScript/Web.

## Downloads

Pre-built platform binaries and the iOS Xcode source bundle are available on the [Releases](https://github.com/BlacklionXYZ2/Grouper/releases) page:

- **Windows:** `Grouper-windows-x64.exe` / `Grouper-windows-x64-setup.exe`
- **macOS (Apple Silicon):** `Grouper-macOS-arm64.dmg`
- **iOS:** `Grouper-iOS-source-bundle.zip` (open on macOS with Xcode)

## Building from Source

### Rust Workspace & Hub / CLI

```sh
cargo build --workspace --release
```

### Windows Desktop App (Tauri)

```sh
cd apps/desktop/src-tauri
cargo build --release --locked
```

### Apple (macOS & iOS)

On macOS with Xcode, Rust, and [XcodeGen](https://github.com/yonaskolb/XcodeGen) installed:

```sh
bash scripts/build-apple.sh
cd apple/GrouperApp
xcodegen generate
open Grouper.xcodeproj
```

For self-hosting with your own Google OAuth clients, you can override the defaults via `GROUPER_GOOGLE_CLIENT_IDS`, `GROUPER_GOOGLE_WEB_CLIENT_ID`, and `GROUPER_GOOGLE_DESKTOP_CLIENT_ID` (or `apple/GrouperApp/{iOS,macOS}/Info.plist`).

## License

This project is licensed under the [MIT License](LICENSE).
