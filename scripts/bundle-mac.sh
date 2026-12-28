#!/bin/sh
# Builds dist/KVM.app, signed so macOS keeps the Accessibility permission across rebuilds.
# SIGN_ID picks the identity; the default is the first code-signing identity in the keychain.
set -eu
cd "$(dirname "$0")/.."
cargo build --release
app=dist/KVM.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp assets/kvm.icns "$app/Contents/Resources/kvm.icns"
cp target/release/kvm "$app/Contents/MacOS/kvm"
cat > "$app/Contents/Info.plist" <<'P'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>local.kvm.switch</string>
<key>CFBundleName</key><string>KVM</string>
<key>CFBundleExecutable</key><string>kvm</string>
<key>CFBundleIconFile</key><string>kvm</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>0.3.3</string>
<key>LSMinimumSystemVersion</key><string>13.0</string>
<key>NSLocalNetworkUsageDescription</key><string>用来让 Windows 电脑找到这台 Mac 并互相控制。</string>
<key>LSUIElement</key><true/>
<key>NSHighResolutionCapable</key><true/>
</dict></plist>
P
id="${SIGN_ID:-$(security find-identity -v -p codesigning | awk 'NR==1 && $2 ~ /^[0-9A-F]+$/ {print $2}')}"
if [ -z "$id" ]; then
  echo "warning: no signing identity, using ad-hoc: re-grant Accessibility after every rebuild" >&2
  id=-
fi
codesign --force --sign "$id" "$app"
echo "$app"
