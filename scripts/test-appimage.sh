#!/usr/bin/env bash
# Run as an ordinary user outside the Nix sandbox. Exercise the real runtime
# and mount namespace without requiring FUSE, a display or a signed-in account.
set -euo pipefail
system="$(uname -m)-linux"
package=".#packages.${system}.appimage"
dir=${1:-result}
image="${dir}/$(nix eval --raw "${package}.name")"
(cd "${dir}" && sha256sum -c SHA256SUMS)
embedded=$("${image}" --appimage-updateinformation)
expected=$(nix eval --raw "${package}.updateInformation")
[[ ${embedded} == "${expected}" ]]
url=$(nix eval --raw "${package}.downloadUrl")
length=$(stat -c%s "${image}")
grep -aFxq "URL: ${url}" "${image}.zsync"
grep -aFxq "Length: ${length}" "${image}.zsync"

root=$(mktemp -d)
trap 'rm -rf "${root}"' EXIT
data="${root}/user data"
id=io.github.ToxicPine.Waterfall
env -i HOME="${root}" PATH="${PATH}" TMPDIR="${root}" XDG_DATA_HOME="${data}" \
    DBUS_SESSION_BUS_ADDRESS="unix:path=${root}/no-bus" \
    APPIMAGE_EXTRACT_AND_RUN=1 "${image}" --install
cmp "${image}" "${root}/.local/bin/waterfall"
grep -Fxq "Icon=${id}" "${data}/applications/${id}.desktop"
for icon in "256x256/apps/${id}.png" "scalable/apps/${id}.svg" "scalable/apps/${id}-symbolic.svg"; do
    cmp "packaging/share/icons/hicolor/${icon}" "${data}/icons/hicolor/${icon}"
done
grep -Fxq "Exec=\"${root}/.local/bin/waterfall\" --appimage-extract-and-run" "${data}/applications/${id}.desktop"
extension="${data}/gnome-shell/extensions/waterfall@toxicpine.github.io"
cmp contrib/gnome-extension/extension.js "${extension}/extension.js"
cmp contrib/gnome-extension/metadata.json "${extension}/metadata.json"
cmp LICENSE "${extension}/LICENSE"

# Updating an installed copy refreshes existing files without recreating an
# extension that the user removed.
refresh() {
    env -i HOME="${root}" PATH="${PATH}" TMPDIR="${root}" XDG_DATA_HOME="${data}" \
        APPIMAGE_EXTRACT_AND_RUN=1 "${root}/.local/bin/waterfall" --refresh
}
echo outdated > "${extension}/extension.js"
refresh
cmp contrib/gnome-extension/extension.js "${extension}/extension.js"
mv "${extension}" "${root}/removed"
refresh
test ! -e "${extension}"

# Exercise the handoff outside bubblewrap with tiny stand-ins for two images.
# The running program can stage a download, but only Restart & Update may
# replace the installed file. The new installer must also work without FUSE.
appdir="${root}/fake"
mkdir "${appdir}"
cat > "${appdir}/bwrap" <<'SH'
#!/bin/sh
set -eu
if [ "${REQUEST:?}" = manual ]; then
    cp "${HOME}/candidate" "${WATERFALL_UPDATE_DIR:?}/restart"
    # A separate install replaces the executable while Waterfall is running.
    mv "${HOME}/manual" "${APPIMAGE:?}"
else
    cp "${HOME}/candidate" "${WATERFALL_UPDATE_DIR:?}/${REQUEST:?}"
fi
SH
cat > "${root}/original" <<'SH'
#!/bin/sh
echo "old ${1:-launch}" >> "${HOME}/log"
SH
cat > "${root}/candidate" <<'SH'
#!/bin/sh
set -eu
test "${APPIMAGE_EXTRACT_AND_RUN:?}" = 1
echo "new ${1:-launch}" >> "${HOME}/log"
if [ "${1:-}" = --refresh ]; then exit "${INSTALL_STATUS:?}"; fi
SH
chmod +x "${appdir}/bwrap" "${root}/original" "${root}/candidate"
target="${root}/.local/bin/waterfall"
handoff() {
    cp "${root}/original" "${target}"
    : > "${root}/log"
    env -i HOME="${root}" PATH="${PATH}" XDG_DATA_HOME="${data}" APPDIR="${appdir}" \
        APPIMAGE="${target}" REQUEST="$1" INSTALL_STATUS="$2" sh nix/appimage/AppRun
    ! compgen -G "${target}.update.*" >/dev/null || return 1
}
handoff ready 0
cmp "${root}/original" "${target}"
test ! -s "${root}/log"
handoff restart 0
cmp "${root}/candidate" "${target}"
cmp "${root}/original" "${target}.previous"
diff -u <(printf '%s\n' 'new --refresh' 'new launch') "${root}/log"
handoff restart 1
cmp "${root}/original" "${target}"
diff -u <(printf '%s\n' 'new --refresh' 'old --refresh' 'old launch') "${root}/log"
printf 'manual install\n' > "${root}/manual"
handoff manual 0
grep -Fxq 'manual install' "${target}"
test ! -s "${root}/log"
