#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

forbidden='^(tauri|tauri-runtime|tauri-runtime-wry|wry|webview2-com|egui_glow|glow)$'
packages="$(cargo tree --locked --target all --prefix none -e normal,build | awk '{print $1}')"
if grep -Ex "$forbidden" <<<"$packages"; then
    echo "A forbidden webview or OpenGL renderer dependency is active." >&2
    exit 1
fi

if [[ -f package.json || -d src-tauri ]]; then
    echo "A JavaScript or Tauri application runtime is present in the native repository." >&2
    exit 1
fi

if ! grep -Eq '^eframe = .*default-features = false.*"wgpu"' Cargo.toml; then
    echo "eframe must disable default features and explicitly enable wgpu." >&2
    exit 1
fi
if ! grep -Eq '^wgpu = .*default-features = false.*"dx12".*"metal".*"vulkan"' Cargo.toml; then
    echo "wgpu must disable default features and explicitly select DX12, Metal, and Vulkan." >&2
    exit 1
fi
if ! grep -Eq 'renderer:[[:space:]]*eframe::Renderer::Wgpu' src/main.rs; then
    echo "The app entry point must select the wgpu renderer." >&2
    exit 1
fi

echo "Native runtime audit passed: active Cargo dependencies exclude Tauri, webview, glow, and OpenGL renderer crates; the app selects wgpu with DX12, Metal, and Vulkan backends."
