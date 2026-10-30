#!/usr/bin/env bash
set -euo pipefail

if [[ "$(uname -s)" != Darwin ]]; then
    printf '%s\n' 'Run this script on macOS with Rust and Xcode Command Line Tools installed.' >&2
    exit 1
fi

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"
requested="${1:-$(rustc -vV | sed -n 's/^host: //p')}"
case "$requested" in
    aarch64-apple-darwin|x86_64-apple-darwin) targets=("$requested") ;;
    universal) targets=(aarch64-apple-darwin x86_64-apple-darwin) ;;
    *) printf 'Unsupported target: %s\n' "$requested" >&2; exit 2 ;;
esac
if (( $# > 1 )); then
    printf '%s\n' 'Usage: build-macos.sh [aarch64-apple-darwin|x86_64-apple-darwin|universal]' >&2
    exit 2
fi
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-11.0}"
for target in "${targets[@]}"; do
    cargo build --locked --release --bin exeditor --target "$target"
done

# Cargo metadata respects CARGO_TARGET_DIR and .cargo/config.toml.
metadata="$(cargo metadata --locked --no-deps --format-version 1)"
target_dir="$(printf '%s' "$metadata" | plutil -extract target_directory raw -o - -)"
version="$(sed -nE 's/^version[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/p' Cargo.toml | head -n 1)"
[[ -n "$version" ]] || { printf '%s\n' 'Cannot determine package version.' >&2; exit 1; }
mkdir -p dist/macos
staging="$(mktemp -d "$repo_root/dist/macos/.exeditor-package.XXXXXX")"
trap 'rm -rf -- "$staging"' EXIT
app="$staging/ExEditor.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
if [[ "$requested" == universal ]]; then
    lipo -create "$target_dir/aarch64-apple-darwin/release/exeditor" \
        "$target_dir/x86_64-apple-darwin/release/exeditor" -output "$app/Contents/MacOS/exeditor"
else
    cp "$target_dir/$requested/release/exeditor" "$app/Contents/MacOS/exeditor"
fi
chmod +x "$app/Contents/MacOS/exeditor"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
    <key>CFBundleName</key><string>ExEditor</string>
    <key>CFBundleDisplayName</key><string>ExEditor</string>
    <key>CFBundleIdentifier</key><string>org.exeditor.desktop</string>
    <key>CFBundleExecutable</key><string>exeditor</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>LSMinimumSystemVersion</key><string>$MACOSX_DEPLOYMENT_TARGET</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSPrincipalClass</key><string>NSApplication</string>
</dict></plist>
PLIST
printf 'APPL????' > "$app/Contents/PkgInfo"
cp README.md LICENSE "$app/Contents/Resources/"
plutil -lint "$app/Contents/Info.plist"
# Ad-hoc signing is local integrity metadata; this is not Developer ID signing
# or Apple notarization. It is useful for locally built Apple Silicon bundles.
codesign --force --deep --sign - "$app"
rm -rf -- "$repo_root/dist/macos/ExEditor.app"
mv "$app" "$repo_root/dist/macos/ExEditor.app"
archive="$repo_root/dist/ExEditor-$version-$requested.zip"
rm -f -- "$archive"
ditto -c -k --sequesterRsrc --keepParent "$repo_root/dist/macos/ExEditor.app" "$archive"
printf 'Application: %s\nArchive: %s\n' "$repo_root/dist/macos/ExEditor.app" "$archive"
