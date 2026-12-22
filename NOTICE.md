# Reference code

`src/session_store.rs`, `src/crypto.rs`, `src/ssh_config.rs`, and the profile argument parsing rules in `src/profiles.rs` were adapted from the original xxterm repository at commit `746efca9d54f2893f367696a2a682f18a4f7e601`. The xxterm source, including the adapted xxterm code, is distributed under the [MIT License](LICENSE). The separately licensed components below retain their own notices.

`src/color_schemes.json` contains color scheme names and values extracted from the same reference revision.

`assets/icon.png` is copied from the reference repository's `src-tauri/icons/32x32.png`.

`assets/fonts/SymbolsNerdFontMono-Regular.ttf` is from Nerd Fonts Symbols Only v3.5.1 and is bundled as the final terminal glyph fallback. It is licensed under MIT; the upstream `LICENSE` and `README` (including the symbol-source/license table) are included beside the font. Upstream project: https://github.com/ryanoasis/nerd-fonts/releases/tag/v3.5.1.

`vendor/alacritty_terminal` is a local copy of alacritty_terminal 0.26.0, licensed under Apache-2.0; its `LICENSE-APACHE` is included. Its terminal character-width logic has been changed to match the reference. `vendor/alacritty_terminal/src/unicode_v6.rs` is derived from xterm.js 6.0.0's UnicodeV6 provider; the xterm.js MIT license and copyright notices are included as `vendor/alacritty_terminal/LICENSE-XTERM-MIT`.

`vendor/vte` is a local copy of vte 0.15.0, licensed under MIT or Apache-2.0, with both license texts included. Its ANSI handler dispatch has been extended for DEC private device-status requests and mouse modes. The vendored terminal engine also has local compatibility changes for cursor reports, horizontal tabs, alternate-screen modes, mouse modes and immediate focus-report requests.

`vendor/egui-winit` is a local copy of egui-winit 0.33.3, licensed under MIT or Apache-2.0, with both license texts included. Its event adapter records the originating key and modifiers for clipboard shortcuts so the terminal can distinguish them while normal egui widgets continue to receive copy and cut events.

`tests/oracle` uses the separately installed, test-only `@xterm/headless` 6.0.0 package. It is not a runtime dependency or part of release artifacts.

The vendored epaint 0.33.3 renderer is available under MIT or Apache-2.0. The local patch adds OpenType weight selection and adjustable bold glyph coverage for terminal fonts.
