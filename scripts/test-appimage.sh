#!/usr/bin/env bash
# Run as an ordinary user outside the Nix sandbox. Exercise the real runtime
# and mount namespace without requiring FUSE, a display or a signed-in account.
set -euo pipefail
system="$(uname -m)-linux"
package=".#packages.$system.appimage"
dir=${1:-result}
image="$dir/$(nix eval --raw "$package.name")"
(cd "$dir" && sha256sum -c SHA256SUMS)
test "$("$image" --appimage-updateinformation)" = "$(nix eval --raw "$package.updateInformation")"
grep -aFxq "URL: $(nix eval --raw "$package.downloadUrl")" "$image.zsync"
grep -aFxq "Length: $(stat -c%s "$image")" "$image.zsync"

root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
data="$root/user data"
id=io.github.ToxicPine.Waterfall
env -i HOME="$root" PATH="$PATH" TMPDIR="$root" XDG_DATA_HOME="$data" \
    DBUS_SESSION_BUS_ADDRESS="unix:path=$root/no-bus" \
    APPIMAGE_EXTRACT_AND_RUN=1 "$image" --install
cmp "$image" "$root/.local/bin/waterfall"
grep -Fxq "Icon=$id" "$data/applications/$id.desktop"
for icon in "256x256/apps/$id.png" "scalable/apps/$id.svg" "scalable/apps/$id-symbolic.svg"; do
    cmp "packaging/share/icons/hicolor/$icon" "$data/icons/hicolor/$icon"
done
grep -Fxq "Exec=\"$root/.local/bin/waterfall\" --appimage-extract-and-run" "$data/applications/$id.desktop"
extension="$data/gnome-shell/extensions/waterfall@toxicpine.github.io"
cmp contrib/gnome-extension/extension.js "$extension/extension.js"
cmp contrib/gnome-extension/metadata.json "$extension/metadata.json"
cmp LICENSE "$extension/LICENSE"
