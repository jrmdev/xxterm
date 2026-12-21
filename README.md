# xxterm

xxterm is a native, GPU-accelerated terminal and SSH client written in Rust. It runs without a webview or JavaScript runtime.

## Download

Get a ZIP from [GitHub Releases](https://github.com/jrmdev/xxterm/releases/latest) for Windows x64, macOS Apple Silicon, or Linux x64. Extract it and run `xxterm.exe` on Windows or `xxterm` on macOS or Linux. On Unix, use `chmod +x xxterm` if your extractor did not preserve executable permissions. A driver that supports DirectX 12, Metal, or Vulkan is required.

- Use **+** on the tab bar to open a local shell. Right-click it to choose or edit a profile.
- Add an SSH host using **+** beside **Sessions**, or right-click that button to import OpenSSH configuration. Verify the displayed host fingerprint against a trusted source before saving it.
- Use **SFTP** to manage files over an active SSH connection. To configure port forwarding, right-click a saved session and select **Port Forwards**.
- At startup xxterm checks GitHub for a newer stable release and verifies the downloaded ZIP against its published SHA-256 digest. If an update is ready, **Update** appears in the expanded sidebar. Installing it requires a writable app folder and closes active sessions and transfers.

## Data and migration

Before upgrading from xxterm 1.x, back up your data. On first launch, 2.x can import a snapshot of the old database into `~/.config/xxterm-native/xxterm.db`. It leaves the original database unchanged; the two are not synchronized. Set `XXTERM_NATIVE_HOME` to a new directory to try 2.x separately. Use **Settings** to set a master password for saved passwords and key passphrases.

## Build

Install stable Rust. Windows builds need the MSVC toolchain and Windows SDK; macOS builds need the Xcode Command Line Tools. On Linux, install the X11 and Wayland development packages listed in the [build workflow](.github/workflows/release-build.yml).

```sh
cargo build --release --locked --bin xxterm
cargo test --locked --lib --bin xxterm
```

xxterm is [MIT licensed](LICENSE). Bundled components are covered by their [third-party notices](NOTICE.md). Report issues at [GitHub Issues](https://github.com/jrmdev/xxterm/issues).
