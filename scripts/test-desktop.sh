#!/usr/bin/env bash
# Isolate the display, bus, settings, accounts and input devices. A deliberately
# invalid trace path fails before opening any capture backend or signaling.
set -euo pipefail
if [[ ${1-} != --private-display ]]; then
    root=$(mktemp -d)
    trap 'rm -rf "$root"' EXIT
    bus=(dbus-run-session)
    if [[ -n ${WATERFALL_TEST_DBUS_CONFIG-} ]]; then
        bus+=("--config-file=$WATERFALL_TEST_DBUS_CONFIG")
    fi
    schemas=()
    if [[ -n ${WATERFALL_TEST_SCHEMA_DIR-} ]]; then
        schemas+=("GSETTINGS_SCHEMA_DIR=$WATERFALL_TEST_SCHEMA_DIR")
    fi
    isolated=(env -i "${schemas[@]}" HOME="$root" XDG_RUNTIME_DIR="$root" XDG_CONFIG_DIRS="$root/etc/xdg" PATH="${WATERFALL_TEST_PATH:-/usr/bin:/bin}" \
        FONTCONFIG_FILE="${WATERFALL_TEST_FONTCONFIG_FILE:-${FONTCONFIG_FILE:-/etc/fonts/fonts.conf}}" \
        WATERFALL_TEST_BINARY="${WATERFALL_TEST_BINARY:-target/debug/waterfall}" \
        GSK_RENDERER=cairo GDK_BACKEND=x11 GTK_A11Y=none \
        "${bus[@]}" -- xvfb-run -a)
    "${isolated[@]}" -s '-screen 0 1280x720x24 -nolisten tcp -extension XTEST' bash "$0" --private-display --no-input
    "${isolated[@]}" bash "$0" --private-display
    exit
fi
[[ ${DISPLAY-} == :* && ${XAUTHORITY-} == */xvfb-run.*/* ]] || {
    echo 'Refusing to send input outside the disposable X server' >&2
    exit 1
}
id=io.github.ToxicPine.Waterfall
binary=$WATERFALL_TEST_BINARY
enabled() {
    gdbus call --session --dest "$id" --object-path "/${id//.//}" \
        --method org.gtk.Actions.Describe "$1" | grep -q '((true,'
}
if [[ ${2-} == --no-input ]]; then
    WATERFALL_ACCESS_TOKEN=offline-test "$binary" --trace /dev/null/invalid 2>"$HOME/blocked.log" &
    pid=$!
    trap 'kill "$pid" 2>/dev/null || true' EXIT
    gdbus wait --session --timeout 6 "$id"
    for attempt in {1..60}; do
        enabled settings && break
        sleep .1
    done
    enabled settings
    ! enabled toggle || exit 1
    ! enabled command || exit 1
    grep -q 'Desktop control unavailable' "$HOME/blocked.log"
    gapplication action "$id" quit
    wait "$pid"
    trap - EXIT
    exit
fi
openbox >"$HOME/wm.log" 2>&1 &
wm=$!
# Observe what GNotification sends to the isolated bus without installing a shell.
stdbuf -oL dbus-monitor --session "interface='org.freedesktop.Notifications',member='Notify'" \
    "interface='org.gtk.Notifications',member='AddNotification'" >"$HOME/notifications" &
monitor=$!
trap 'kill "${pid:-}" "$wm" "$monitor" 2>/dev/null || true' EXIT
wait_window() {
    timeout 8 xdotool search --onlyvisible --sync --limit 1 --name "^$1$"
}
pill_width() {
    xdotool getwindowgeometry --shell "$1" | sed -n 's/^WIDTH=//p'
}
height() {
    xdotool getwindowgeometry --shell "$1" | sed -n 's/^HEIGHT=//p'
}
edges() {
    xdotool getwindowgeometry --shell "$1" | awk -F= '
        { geometry[$1] = $2 }
        END { print geometry["X"] + geometry["WIDTH"], geometry["Y"] + geometry["HEIGHT"] }
    '
}
drag_pill() {
    local before
    before=$(edges "$pill")
    xdotool mousemove --window "$pill" "$1" 21 mousedown 1 sleep .1 \
        mousemove_relative 18 12 sleep .1 mousemove_relative 25 20 sleep .1 mouseup 1
    sleep .15
    [[ $(edges "$pill") != "$before" ]]
}
quit() {
    gapplication action "$id" quit
    wait "$pid"
    unset pid
}
"$binary" --trace /dev/null/invalid 2>"$HOME/login.log" &
pid=$!
pill=$(wait_window Waterfall)
sleep .6
width_signed_out=$(pill_width "$pill")
height_signed_out=$(height "$pill")
[[ $width_signed_out == 320 && $height_signed_out -lt 50 ]]
drag_pill 21 # grip
# Cancel the method chooser before it starts either authentication flow.
xdotool mousemove --window "$pill" 160 21 click 1
sleep .45
[[ $(xdotool getwindowfocus) != "$pill" ]]
xdotool key Escape
sleep .45
[[ $(xdotool getwindowfocus) == "$pill" ]]
# Only the sign-in action and window affordances are available.
xdotool mousemove --window "$pill" "$((width_signed_out - 21))" 21 click 1
sleep .25
! xdotool search --onlyvisible --name '^Waterfall$' || exit 1
gapplication action "$id" show
pill=$(wait_window Waterfall)
sleep .35
xdotool key ctrl+l ctrl+comma
sleep .25
! xdotool search --onlyvisible --name '^(Waterfall Command|Preferences)$' || exit 1
quit

# An unreadable provider is distinct from a lost login. Repair it without
# restarting, then wait for the read-only account check to re-enable controls.
mkdir -p "$HOME/.codex"
printf '%s\n' '{broken' >"$HOME/.codex/auth.json"
chmod 600 "$HOME/.codex/auth.json"
"$binary" --trace /dev/null/invalid 2>"$HOME/log" &
pid=$!
pill=$(wait_window Waterfall)
for attempt in {1..50}; do
    grep -q 'Could not read your account' "$HOME/notifications" && break
    sleep .1
done
grep -q 'Could not read your account' "$HOME/notifications"
! grep -q 'Your sign-in is no longer valid' "$HOME/notifications" || exit 1
! enabled toggle || exit 1
printf '%s\n' '{"tokens":{"access_token":"offline-test","account_id":"fake"}}' >"$HOME/.codex/auth.json"
for attempt in {1..100}; do
    enabled toggle && break
    sleep .2
done
enabled toggle
! grep -q '"message":"starting"' "$HOME/log" || exit 1
sleep .3
[[ $(pill_width "$pill") == "$width_signed_out" ]]
[[ $(height "$pill") == "$height_signed_out" ]]
drag_pill 120 # status label
drag_pill 58  # empty space to its left
drag_pill 179 # empty space to its right
xdotool key ctrl+comma
settings=$(wait_window 'Preferences')
sleep .3
[[ $(xdotool getwindowfocus) == "$settings" ]]
xdotool key ctrl+w
sleep .3
! xdotool search --onlyvisible --name '^Preferences$' || exit 1
# Dismissing an AdwPreferencesDialog must release its standalone window.
# Present it again and close using the window manager this time.
gapplication action "$id" settings
settings=$(wait_window 'Preferences')
sleep .3
[[ $(xdotool getwindowfocus) == "$settings" ]]
xdotool key alt+F4
sleep .35
! xdotool search --onlyvisible --name '^Preferences$' || exit 1
xdotool windowactivate --sync "$pill"
xdotool key ctrl+l
editor=$(wait_window 'Waterfall Command')
sleep .25
[[ $(xdotool getwindowfocus) == "$editor" ]]
single=$(height "$editor")
read -r width height < <(xdotool getdisplaygeometry)
origin=$(edges "$editor")
[[ $origin == "$((width - 16)) $((height - 16))" ]]
xdotool type 'private draft'
xdotool key shift+Return
sleep .25
[[ $(height "$editor") -gt $single ]]
[[ $(edges "$editor") == "$origin" ]]
for i in {1..20}; do
    xdotool type --delay 1 "Line $i"
    xdotool key shift+Return
done
sleep .35
[[ $(height "$editor") == 240 ]]
[[ $(edges "$editor") == "$origin" ]]
xdotool key Return
sleep .5
! xdotool search --onlyvisible --name '^Waterfall Command$' || exit 1
[[ $(pill_width "$pill") == "$width_signed_out" ]]
[[ $(height "$pill") == "$height_signed_out" ]]
grep -q 'NotADirectory' "$HOME/log"
grep -q 'Session failed' "$HOME/notifications"
! grep -q 'private draft' "$HOME/log" "$HOME/notifications" || exit 1
xdotool key ctrl+l
editor=$(wait_window 'Waterfall Command')
sleep .25
[[ $(height "$editor") == 240 ]]
[[ $(edges "$editor") == "$origin" ]]
xdotool key ctrl+a BackSpace
sleep .35
[[ $(height "$editor") == "$single" ]]
[[ $(edges "$editor") == "$origin" ]]
# An ordinary dismissal keeps the draft. A switch to a different Codex account
# closes the private window and clears the draft before it can be shown again.
xdotool type 'first account only'
xdotool key shift+Return
sleep .3
[[ $(height "$editor") -gt $single ]]
xdotool key ctrl+w
sleep .25
gapplication action "$id" command
editor=$(wait_window 'Waterfall Command')
sleep .25
[[ $(height "$editor") -gt $single ]]
printf '%s\n' '{"tokens":{"access_token":"offline-other","account_id":"other"}}' >"$HOME/.codex/auth.json"
# Account changes are detected by the read-only account monitor.
for attempt in {1..90}; do
    xdotool search --onlyvisible --name '^Waterfall Command$' >/dev/null || break
    sleep .2
done
! xdotool search --onlyvisible --name '^Waterfall Command$' || exit 1
gapplication action "$id" command
editor=$(wait_window 'Waterfall Command')
sleep .25
[[ $(height "$editor") == "$single" ]]
! grep -q 'first account only' "$HOME/log" "$HOME/notifications" || exit 1
# Lose the bound identity and attempt to connect before the next periodic check.
xdotool key ctrl+w
sleep .25
rm "$HOME/.codex/auth.json"
gapplication action "$id" toggle
sleep .7
[[ $(pill_width "$pill") == "$width_signed_out" ]]
[[ $(height "$pill") == "$height_signed_out" ]]
drag_pill 21 # reauthentication grip
xdotool windowactivate --sync "$pill"
xdotool key ctrl+l ctrl+comma
sleep .25
! xdotool search --onlyvisible --name '^(Waterfall Command|Preferences)$' || exit 1
grep -q 'Your sign-in is no longer valid' "$HOME/notifications"
grep -q 'account access lost' "$HOME/log"
! grep -E 'CRITICAL|panicked' "$HOME/log" "$HOME/login.log" || exit 1
quit
# A partial personal configuration inherits the system's command corner.
mkdir -p "$XDG_CONFIG_DIRS/waterfall" "$HOME/.config/waterfall"
echo 'command_corner = "top-left"' >"$XDG_CONFIG_DIRS/waterfall/config.toml"
# An incomplete wake model must leave the regular manual controls available.
printf 'mic = false\nwake_word.enabled = true\n' >"$HOME/.config/waterfall/config.toml"
"$binary" --check-config "$XDG_CONFIG_DIRS/waterfall/config.toml"
WATERFALL_ACCESS_TOKEN=offline-test "$binary" 2>"$HOME/defaults.log" &
pid=$!
pill=$(wait_window Waterfall)
sleep .5
gapplication action "$id" command
editor=$(wait_window 'Waterfall Command')
sleep .35
xdotool getwindowgeometry --shell "$editor" | grep -q '^X=16$'
xdotool getwindowgeometry --shell "$editor" | grep -q '^Y=16$'
grep -q '"kind":"wake_assets"' "$HOME/defaults.log"
grep -q 'Wake detection unavailable' "$HOME/notifications"
quit
# An invalid configuration exits with a failure before any components start.
echo 'private_config_value=}}' >"$HOME/bad.toml"
result=0
timeout 6 "$binary" --config "$HOME/bad.toml" 2>"$HOME/startup.log" || result=$?
[[ $result == 1 ]]
grep -q 'Startup failed' "$HOME/notifications"
! grep -E 'CRITICAL|panicked|private_config_value' "$HOME/startup.log" "$HOME/notifications" || exit 1
# The environment validator reports the key once without printing its value.
result=0
WATERFALL_ACCESS_TOKEN=$'private_override\nvalue' timeout 6 "$binary" 2>"$HOME/environment.log" || result=$?
[[ $result == 1 ]]
[[ $(grep -c '"environment_key":"WATERFALL_ACCESS_TOKEN"' "$HOME/environment.log") == 1 ]]
! grep -E 'CRITICAL|panicked|private_override' "$HOME/environment.log" "$HOME/notifications" || exit 1
echo 'GTK desktop smoke test passed'
