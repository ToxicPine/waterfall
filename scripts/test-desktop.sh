#!/usr/bin/env bash
# Isolate the display, bus, settings, accounts and input devices. A deliberately
# invalid trace path fails before opening any capture backend or signaling.
set -euo pipefail
if [[ ${1-} != --private-display ]]; then
    root=$(mktemp -d)
    trap 'rm -rf "${root}"' EXIT
    bus=(dbus-run-session)
    if [[ -n ${WATERFALL_TEST_DBUS_CONFIG-} ]]; then
        bus+=("--config-file=${WATERFALL_TEST_DBUS_CONFIG}")
    fi
    schemas=()
    if [[ -n ${WATERFALL_TEST_SCHEMA_DIR-} ]]; then
        schemas+=("GSETTINGS_SCHEMA_DIR=${WATERFALL_TEST_SCHEMA_DIR}")
    fi
    isolated=(env -i "${schemas[@]}" HOME="${root}" XDG_RUNTIME_DIR="${root}" XDG_CONFIG_DIRS="${root}/etc/xdg" PATH="${WATERFALL_TEST_PATH:-/usr/bin:/bin}" \
        FONTCONFIG_FILE="${WATERFALL_TEST_FONTCONFIG_FILE:-${FONTCONFIG_FILE:-/etc/fonts/fonts.conf}}" \
        WATERFALL_TEST_BINARY="${WATERFALL_TEST_BINARY:-target/debug/waterfall}" \
        WATERFALL_TEST_APPIMAGE="${WATERFALL_TEST_APPIMAGE:-0}" \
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
binary=${WATERFALL_TEST_BINARY}
# A missing action or a D-Bus error must never count as a disabled action.
expect_action() {
    local action=$1 expected=$2 attempts=${3:-1} state i
    for ((i = 0; i < attempts; i++)); do
        if state=$(gdbus call --session --dest "${id}" --object-path "/${id//.//}" \
            --method org.gtk.Actions.Describe "${action}"); then
            [[ ${state} == "((${expected},"* ]] && return 0
        fi
        sleep .1
    done
    printf 'Expected %s enabled=%s, got %s\n' "${action}" "${expected}" "${state}" >&2
    return 1
}
if [[ ${2-} == --no-input ]]; then
    # Simulate AppRun even for a native build. Environment variables alone
    # must never turn a package-managed installation into a self-updater.
    WATERFALL_APPIMAGE="${HOME}/waterfall" WATERFALL_APPDIR="${HOME}" WATERFALL_UPDATE_DIR="${HOME}" \
        WATERFALL_ACCESS_TOKEN=offline-test "${binary}" --trace /dev/null/invalid 2>"${HOME}/blocked.log" &
    pid=$!
    trap 'kill "${pid}" 2>/dev/null || true' EXIT
    gdbus wait --session --timeout 6 "${id}"
    expect_action settings true 60
    expect_action toggle false
    expect_action command false
    grep -q 'Desktop control unavailable' "${HOME}/blocked.log"
    # No tray host runs on this bus. The menu should still be available to
    # a host that starts later, even when desktop control is unavailable.
    tray="org.kde.StatusNotifierItem-${pid}-1"
    gdbus wait --session --timeout 6 "${tray}"
    tray_property() {
        gdbus call --session --dest "${tray}" --object-path /StatusNotifierItem \
            --method org.freedesktop.DBus.Properties.Get org.kde.StatusNotifierItem "$1"
    }
    icon=$(tray_property IconName)
    [[ ${icon} == "(<'${id}-symbolic'>,)" ]]
    theme=$(tray_property IconThemePath)
    menu=$(gdbus call --session --dest "${tray}" --object-path /MenuBar \
        --method com.canonical.dbusmenu.GetLayout -- 0 -1 "['label']")
    [[ ${menu} == *'Show Controls'*'Quit Waterfall'* ]]
    if [[ ${WATERFALL_TEST_APPIMAGE} == 1 ]]; then
        [[ ${theme} == "(<'${HOME}'>,)" ]]
        [[ ${menu} == *'Check for Updates'* ]]
    else
        # Cargo builds may have no installed icons. The Nix check runs the
        # packaged binary with a private HOME and no desktop icon cache.
        icons="${binary%/bin/*}/share/icons/hicolor/scalable/apps"
        if [[ -f ${icons}/${id}-symbolic.svg ]]; then
            [[ ${theme} == "(<'${icons}'>,)" ]]
        fi
        [[ ${menu} != *'Check for Updates'* ]]
    fi
    gapplication action "${id}" quit
    wait "${pid}"
    trap - EXIT
    exit
fi
openbox >"${HOME}/wm.log" 2>&1 &
wm=$!
# Observe what GNotification sends to the isolated bus without installing a shell.
stdbuf -oL dbus-monitor --session "interface='org.freedesktop.Notifications',member='Notify'" \
    "interface='org.gtk.Notifications',member='AddNotification'" >"${HOME}/notifications" &
monitor=$!
trap 'kill "${pid:-}" "${wm}" "${monitor}" 2>/dev/null || true' EXIT
expect_output() {
    local expected=$1 actual
    shift
    actual=$("$@")
    if [[ ${actual} != "${expected}" ]]; then
        printf 'Expected %s from %s, got %s\n' "${expected}" "$*" "${actual}" >&2
        return 1
    fi
}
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
    local before after
    before=$(edges "${pill}")
    xdotool mousemove --window "${pill}" "$1" 21 mousedown 1 sleep .1 \
        mousemove_relative 18 12 sleep .1 mousemove_relative 25 20 sleep .1 mouseup 1
    sleep .15
    after=$(edges "${pill}")
    [[ ${after} != "${before}" ]]
}
quit() {
    gapplication action "${id}" quit
    wait "${pid}"
    unset pid
}
# Exercise the real editor against the offline peer from test-orchestration.py.
if [[ ${2-} == --live-editor ]]; then
    unset WATERFALL_ACCESS_TOKEN
    mkdir -p "${HOME}/.codex"
    printf '%s\n' '{"tokens":{"access_token":"offline-test","account_id":"fake"}}' >"${HOME}/.codex/auth.json"
    chmod 600 "${HOME}/.codex/auth.json"
    "${binary}" --exact desktop::offline::desktop --ignored --nocapture 2>"${HOME}/log" &
    pid=$!
    pill=$(wait_window Waterfall)
    start_sharing() {
        expect_action toggle true 60
        gapplication action "${id}" toggle
        expect_action command true 60
    }
    start_sharing
    xdotool windowactivate --sync "${pill}"
    xdotool key ctrl+l
    editor=$(wait_window 'Waterfall Command')
    sleep .25
    expect_output "${editor}" xdotool getwindowfocus
    single=$(height "${editor}")
    geometry=$(xdotool getdisplaygeometry)
    read -r width height <<<"${geometry}"
    origin=$(edges "${editor}")
    [[ ${origin} == "$((width - 16)) $((height - 16))" ]]
    xdotool type 'private draft'
    xdotool key shift+Return
    sleep .25
    current_height=$(height "${editor}")
    ((current_height > single))
    expect_output "${origin}" edges "${editor}"
    for i in {1..20}; do
        xdotool type --delay 1 "Line ${i}"
        xdotool key shift+Return
    done
    sleep .35
    expect_output 240 height "${editor}"
    expect_output "${origin}" edges "${editor}"
    gapplication action "${id}" toggle
    sleep .5
    expect_action command false
    ! xdotool search --onlyvisible --name '^Waterfall Command$' || exit 1
    grep -q 'Sharing ended. Prompt not sent.' "${HOME}/notifications"
    grep -q 'Copy prompt' "${HOME}/notifications"
    key=$(grep -Eo '[[:xdigit:]]{8}(-[[:xdigit:]]{4}){3}-[[:xdigit:]]{12}' "${HOME}/notifications" | tail -1)
    gapplication action "${id}" copy-prompt "'${key}'"
    for _ in {1..30}; do
        copied=$(xclip -selection clipboard -o 2>/dev/null || true)
        [[ ${copied} == 'private draft'* ]] && break
        sleep .1
    done
    [[ ${copied} == $'private draft\nLine 1\n'* && ${copied} == *'Line 20' ]]
    ! grep -q 'private draft' "${HOME}/log" "${HOME}/notifications" || exit 1
    start_sharing
    gapplication action "${id}" command
    editor=$(wait_window 'Waterfall Command')
    sleep .25
    expect_output "${single}" height "${editor}"
    xdotool type 'new request'
    xdotool key Return
    sleep .35
    ! xdotool search --onlyvisible --name '^Waterfall Command$' || exit 1
    grep -q 'input received' "${HOME}/log"
    gapplication action "${id}" command
    editor=$(wait_window 'Waterfall Command')
    sleep .25
    expect_output "${single}" height "${editor}"
    expect_output "${origin}" edges "${editor}"
    # An ordinary dismissal keeps the draft. A switch to a different Codex account
    # closes the private window and clears the draft before it can be shown again.
    xdotool type 'first account only'
    xdotool key shift+Return
    sleep .3
    current_height=$(height "${editor}")
    ((current_height > single))
    xdotool key ctrl+w
    sleep .25
    gapplication action "${id}" command
    editor=$(wait_window 'Waterfall Command')
    sleep .25
    current_height=$(height "${editor}")
    ((current_height > single))
    printf '%s\n' '{"tokens":{"access_token":"offline-other","account_id":"other"}}' >"${HOME}/.codex/auth.json"
    # Account changes are detected by the read-only account monitor.
    for _ in {1..90}; do
        xdotool search --onlyvisible --name '^Waterfall Command$' >/dev/null || break
        sleep .2
    done
    ! xdotool search --onlyvisible --name '^Waterfall Command$' || exit 1
    # An identity change during sharing requires reauthentication. No
    # prompt recovery action may carry over to the next account.
    expect_action command false
    expect_action toggle false
    grep -q 'Sign-in expired' "${HOME}/notifications"
    expect_output 1 grep -c 'Sharing ended. Prompt not sent.' "${HOME}/notifications"
    ! grep -q 'first account only' "${HOME}/log" "${HOME}/notifications" || exit 1
    quit
    exit
fi
"${binary}" --trace /dev/null/invalid 2>"${HOME}/login.log" &
pid=$!
pill=$(wait_window Waterfall)
sleep .6
width_signed_out=$(pill_width "${pill}")
height_signed_out=$(height "${pill}")
[[ ${width_signed_out} == 320 && ${height_signed_out} -lt 50 ]]
drag_pill 21 # grip
# Cancel the method chooser before it starts either authentication flow.
xdotool mousemove --window "${pill}" 160 21 click 1
sleep .45
focus=$(xdotool getwindowfocus)
[[ ${focus} != "${pill}" ]]
xdotool key Escape
sleep .45
expect_output "${pill}" xdotool getwindowfocus
# Only the sign-in action and window affordances are available.
xdotool mousemove --window "${pill}" "$((width_signed_out - 21))" 21 click 1
sleep .25
! xdotool search --onlyvisible --name '^Waterfall$' || exit 1
gapplication action "${id}" show
pill=$(wait_window Waterfall)
sleep .35
xdotool key ctrl+l ctrl+comma
sleep .25
! xdotool search --onlyvisible --name '^(Waterfall Command|Preferences)$' || exit 1
quit

# An unreadable provider is distinct from a lost login. Repair it without
# restarting, then wait for the read-only account check to re-enable controls.
mkdir -p "${HOME}/.codex"
printf '%s\n' '{broken' >"${HOME}/.codex/auth.json"
chmod 600 "${HOME}/.codex/auth.json"
"${binary}" --trace /dev/null/invalid 2>"${HOME}/log" &
pid=$!
pill=$(wait_window Waterfall)
for _ in {1..50}; do
    grep -q "Couldn’t check your account" "${HOME}/notifications" && break
    sleep .1
done
grep -q "Couldn’t check your account" "${HOME}/notifications"
! grep -q 'Sign-in expired' "${HOME}/notifications" || exit 1
expect_action toggle false
printf '%s\n' '{"tokens":{"access_token":"offline-test","account_id":"fake"}}' >"${HOME}/.codex/auth.json"
expect_action toggle true 200
! grep -q '"message":"starting"' "${HOME}/log" || exit 1
sleep .3
expect_output "${width_signed_out}" pill_width "${pill}"
expect_output "${height_signed_out}" height "${pill}"
drag_pill 120 # status label
drag_pill 58  # empty space to its left
drag_pill 179 # empty space to its right
xdotool key ctrl+comma
settings=$(wait_window 'Preferences')
sleep .3
expect_output "${settings}" xdotool getwindowfocus
# A standalone Preferences window needs its own identity when the controls are hidden.
xprop -id "${settings}" _GTK_APPLICATION_ID | grep -Fq "\"${id}\""
xdotool key ctrl+w
sleep .3
! xdotool search --onlyvisible --name '^Preferences$' || exit 1
# Dismissing an AdwPreferencesDialog must release its standalone window.
# Present it again and close using the window manager this time.
gapplication action "${id}" settings
settings=$(wait_window 'Preferences')
sleep .3
expect_output "${settings}" xdotool getwindowfocus
xdotool key alt+F4
sleep .35
! xdotool search --onlyvisible --name '^Preferences$' || exit 1
xdotool windowactivate --sync "${pill}"
xdotool key ctrl+l
sleep .25
expect_action command false
! xdotool search --onlyvisible --name '^Waterfall Command$' || exit 1
gapplication action "${id}" toggle
sleep .7
grep -q 'NotADirectory' "${HOME}/log"
grep -q 'Session failed' "${HOME}/notifications"
expect_action command false
# Lose the bound identity and attempt to connect before the next periodic check.
rm "${HOME}/.codex/auth.json"
gapplication action "${id}" toggle
sleep .7
expect_output "${width_signed_out}" pill_width "${pill}"
expect_output "${height_signed_out}" height "${pill}"
drag_pill 21 # reauthentication grip
xdotool windowactivate --sync "${pill}"
xdotool key ctrl+l ctrl+comma
sleep .25
! xdotool search --onlyvisible --name '^(Waterfall Command|Preferences)$' || exit 1
grep -q 'Sign-in expired' "${HOME}/notifications"
grep -q 'account access lost' "${HOME}/log"
! grep -E 'CRITICAL|panicked' "${HOME}/log" "${HOME}/login.log" || exit 1
quit
# A partial personal configuration inherits the system's command corner.
[[ ${XDG_CONFIG_DIRS:?} == "${HOME}/etc/xdg" ]]
mkdir -p "${XDG_CONFIG_DIRS}/waterfall" "${HOME}/.config/waterfall"
echo 'command_corner = "top-left"' >"${XDG_CONFIG_DIRS}/waterfall/config.toml"
# An incomplete wake model must leave the regular manual controls available.
printf 'mic = false\nwake_word.enabled = true\n' >"${HOME}/.config/waterfall/config.toml"
"${binary}" --check-config "${XDG_CONFIG_DIRS}/waterfall/config.toml"
WATERFALL_ACCESS_TOKEN=offline-test "${binary}" 2>"${HOME}/defaults.log" &
pid=$!
pill=$(wait_window Waterfall)
sleep .5
expect_action command false
gdbus call --session --dest "${id}" --object-path "/${id//.//}" \
    --method org.gtk.Actions.Describe corner | grep -q 'top-left'
grep -q '"kind":"wake_assets"' "${HOME}/defaults.log"
grep -q 'Wake detection unavailable' "${HOME}/notifications"
quit
# An invalid configuration exits with a failure before any components start.
echo 'private_config_value=}}' >"${HOME}/bad.toml"
result=0
timeout 6 "${binary}" --config "${HOME}/bad.toml" 2>"${HOME}/startup.log" || result=$?
[[ ${result} == 1 ]]
grep -q 'Startup failed' "${HOME}/notifications"
! grep -E 'CRITICAL|panicked|private_config_value' "${HOME}/startup.log" "${HOME}/notifications" || exit 1
# The environment validator reports the key once without printing its value.
result=0
WATERFALL_ACCESS_TOKEN=$'private_override\nvalue' timeout 6 "${binary}" 2>"${HOME}/environment.log" || result=$?
[[ ${result} == 1 ]]
expect_output 1 grep -c '"environment_key":"WATERFALL_ACCESS_TOKEN"' "${HOME}/environment.log"
! grep -E 'CRITICAL|panicked|private_override' "${HOME}/environment.log" "${HOME}/notifications" || exit 1
echo 'GTK desktop smoke test passed'
