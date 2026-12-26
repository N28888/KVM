#!/bin/sh
# Builds dist/KVM.app and packs it into dist/KVM.dmg with a designed installer window.
# Finder arranges the window, so macOS may ask once to let the terminal control Finder.
set -eu
cd "$(dirname "$0")/.."
if [ -e /Volumes/KVM ]; then
  echo "error: eject /Volumes/KVM first" >&2
  exit 1
fi
./scripts/bundle-mac.sh
tmp=$(mktemp -d)
vol=
trap '[ -z "$vol" ] || hdiutil detach -quiet -force "$vol" || true; rm -rf "$tmp"' EXIT

mkdir -p "$tmp/root/.background"
cp -R dist/KVM.app "$tmp/root/"
ln -s /Applications "$tmp/root/Applications"
swift scripts/dmg-background.swift "$tmp/1.png" 1
swift scripts/dmg-background.swift "$tmp/2.png" 2
tiffutil -cathidpicheck "$tmp/1.png" "$tmp/2.png" -out "$tmp/root/.background/bg.tiff" 2>/dev/null

hdiutil create -quiet -volname KVM -srcfolder "$tmp/root" -fs HFS+ -format UDRW -size 40m "$tmp/rw.dmg"
hdiutil attach -quiet -readwrite -noautoopen -mountpoint /Volumes/KVM "$tmp/rw.dmg"
vol=/Volumes/KVM
osascript <<'A'
with timeout of 40 seconds
  tell application "Finder" to tell disk "KVM"
    open
    set w to container window
    set current view of w to icon view
    set toolbar visible of w to false
    set statusbar visible of w to false
    -- 660x400 of content below a 28 pt title bar.
    set bounds of w to {200, 140, 860, 568}
    set o to icon view options of w
    set arrangement of o to not arranged
    set icon size of o to 112
    set text size of o to 13
    set background picture of o to file ".background:bg.tiff"
    set position of item "KVM.app" to {160, 188}
    set position of item "Applications" to {500, 188}
    update without registering applications
    delay 2
    close
  end tell
end timeout
A
# Only now: the icon does not survive the steps above.
cp assets/kvm.icns "$vol/.VolumeIcon.icns"
SetFile -a C "$vol"
sync
[ -f "$vol/.DS_Store" ]
hdiutil detach -quiet "$vol" || { sleep 2; hdiutil detach -quiet "$vol"; }
vol=
hdiutil convert -quiet "$tmp/rw.dmg" -format UDZO -imagekey zlib-level=9 -ov -o dist/KVM.dmg
echo dist/KVM.dmg
