#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
#
# Builds and installs cosmic-ext-nightlight:
#   - the privileged helper -> /usr/local/bin/cosmic-ext-nightlight-helper
#   - the polkit rule        -> /etc/polkit-1/rules.d/
#   - (optionally) the GUI    -> /usr/local/bin/cosmic-ext-nightlight
#
# The helper is the only component that runs as root; the GUI and daemon
# run as your user and call the helper through pkexec.
#
# Usage:
#   ./scripts/install.sh           # build (release) then sudo-install
#   ./scripts/install.sh --gui     # also build + install the libcosmic GUI

set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

build_gui=0
[[ "${1:-}" == "--gui" ]] && build_gui=1

# A GUI from before 0.7.0, when it was named cosmic-nightlight. The old helper it
# calls is removed below, so it has to be replaced with the new one. A link by
# that name is the one this script makes, and means nothing old is there.
if [[ "$build_gui" -eq 0 && -f /usr/local/bin/cosmic-nightlight && ! -L /usr/local/bin/cosmic-nightlight ]]; then
    echo ">> Found the GUI from before 0.7.0, so updating it as well."
    build_gui=1
fi

# Stops what is still running a GUI binary this install replaced, so the new
# version takes over now instead of at the next login. The same as the
# packages do, with the paths of this script (see debian/postinst):
#   - Panel applets are stopped, and the panel brings them back within
#     milliseconds as the new version. One from before 0.7.0 comes back through
#     the cosmic-nightlight link.
#   - A settings window or daemon from before 0.7.0 is closed, as it reads the
#     settings under the old app ID and would put back the old tint. One that a
#     systemd unit runs is killed, so systemd starts it again on the new binary.
#   - Left alone: a "Run in Background" daemon (--managed), which hands over by
#     itself, and windows and daemons of 0.7.0 or later.
stop_replaced_processes() {
    local exe dir pid old
    for exe in /proc/[0-9]*/exe; do
        case "$(readlink "$exe" 2>/dev/null)" in
            "/usr/local/bin/cosmic-ext-nightlight (deleted)") old=false ;;
            "/usr/local/bin/cosmic-nightlight (deleted)") old=true ;;
            *) continue ;;
        esac
        dir=${exe%/exe}
        pid=${dir#/proc/}
        if grep -qxz -e --applet "$dir/cmdline" 2>/dev/null \
            || { [[ "$(tr -cd '\0' <"$dir/cmdline" 2>/dev/null | wc -c)" -eq 1 ]] \
                 && grep -qz '^COSMIC_PANEL_NAME=.' "$dir/environ" 2>/dev/null; }; then
            kill "$pid" 2>/dev/null || true
        elif [[ "$old" == true ]] && ! grep -qxz -e --managed "$dir/cmdline" 2>/dev/null; then
            if grep -qs '/cosmic-nightlight\.service$' "$dir/cgroup"; then
                kill -KILL "$pid" 2>/dev/null || true
            else
                kill "$pid" 2>/dev/null || true
            fi
        fi
    done
}

echo ">> Building nightlight-helper (release)..."
cargo build --release -p nightlight-helper

helper_bin="$repo_root/target/release/cosmic-ext-nightlight-helper"
[[ -x "$helper_bin" ]] || { echo "helper binary not found at $helper_bin" >&2; exit 1; }

if [[ "$build_gui" -eq 1 ]]; then
    echo ">> Building cosmic-ext-nightlight GUI (release)... (this pulls libcosmic and is slow)"
    cargo build --release -p cosmic-ext-nightlight
fi

echo ">> Installing (requires sudo)..."
# Before 0.7.0 these were named cosmic-nightlight. Take out an older install's
# copies, so its helper isn't left behind with a rule that still runs it as root.
# The old GUI is replaced by a link further down.
sudo rm -f /usr/local/bin/cosmic-nightlight-helper \
    /etc/polkit-1/rules.d/49-cosmic-nightlight.rules
sudo install -o root -g root -m 0755 "$helper_bin" /usr/local/bin/cosmic-ext-nightlight-helper
sudo install -o root -g root -m 0644 \
    "$repo_root/polkit/49-cosmic-ext-nightlight.rules" \
    /etc/polkit-1/rules.d/49-cosmic-ext-nightlight.rules

if [[ "$build_gui" -eq 1 ]]; then
    sudo install -o root -g root -m 0755 \
        "$repo_root/target/release/cosmic-ext-nightlight" /usr/local/bin/cosmic-ext-nightlight
    # The GUI's name before 0.7.0, which an older autostart entry, a keyboard
    # shortcut or a running 0.6 applet may still call. Replaces the old binary.
    sudo ln -sfn cosmic-ext-nightlight /usr/local/bin/cosmic-nightlight
    sudo install -o root -g root -m 0644 \
        "$repo_root/data/io.github.cosmic_ext_nightlight.desktop" \
        /usr/share/applications/io.github.cosmic_ext_nightlight.desktop
    # The applet's entry under its pre-0.7.0 ID, which a panel set up before
    # the upgrade still starts it by. See the comment in the file.
    sudo install -o root -g root -m 0644 \
        "$repo_root/data/io.github.cosmic_nightlight.desktop" \
        /usr/share/applications/io.github.cosmic_nightlight.desktop
    # The settings entry had another name before 0.7.0. Left behind, the
    # launcher would show Night Light twice.
    sudo rm -f /usr/share/applications/io.github.cosmic_nightlight.settings.desktop \
        /usr/share/metainfo/io.github.cosmic_nightlight.metainfo.xml \
        /usr/share/icons/hicolor/scalable/apps/io.github.cosmic_nightlight.svg \
        /usr/share/icons/hicolor/128x128/apps/io.github.cosmic_nightlight.png
    sudo install -o root -g root -m 0644 \
        "$repo_root/data/io.github.cosmic_ext_nightlight.Settings.desktop" \
        /usr/share/applications/io.github.cosmic_ext_nightlight.Settings.desktop
    sudo install -d /usr/share/metainfo
    sudo install -o root -g root -m 0644 \
        "$repo_root/data/io.github.cosmic_ext_nightlight.metainfo.xml" \
        /usr/share/metainfo/io.github.cosmic_ext_nightlight.metainfo.xml
    sudo install -D -o root -g root -m 0644 \
        "$repo_root/data/icons/hicolor/scalable/apps/io.github.cosmic_ext_nightlight.svg" \
        /usr/share/icons/hicolor/scalable/apps/io.github.cosmic_ext_nightlight.svg
    sudo install -D -o root -g root -m 0644 \
        "$repo_root/data/icons/hicolor/128x128/apps/io.github.cosmic_ext_nightlight.png" \
        /usr/share/icons/hicolor/128x128/apps/io.github.cosmic_ext_nightlight.png
    sudo update-desktop-database /usr/share/applications 2>/dev/null || true
    # Refresh the theme cache so the desktop entries resolve Icon= right away
    # rather than after the next login.
    sudo gtk-update-icon-cache -f -t /usr/share/icons/hicolor 2>/dev/null || true

    # Last, once the link and the desktop entries are there for the panel to
    # start the applet again by.
    stop_replaced_processes
fi

echo
echo "Installed:"
echo "  /usr/local/bin/cosmic-ext-nightlight-helper"
echo "  /etc/polkit-1/rules.d/49-cosmic-ext-nightlight.rules"
if [[ "$build_gui" -eq 1 ]]; then
    echo "  /usr/local/bin/cosmic-ext-nightlight"
    echo "  /usr/local/bin/cosmic-nightlight -> cosmic-ext-nightlight"
    echo "  /usr/share/applications/io.github.cosmic_ext_nightlight.desktop"
    echo "  /usr/share/applications/io.github.cosmic_nightlight.desktop"
    echo "  /usr/share/applications/io.github.cosmic_ext_nightlight.Settings.desktop"
    echo "  /usr/share/metainfo/io.github.cosmic_ext_nightlight.metainfo.xml"
    echo "  /usr/share/icons/hicolor/scalable/apps/io.github.cosmic_ext_nightlight.svg"
    echo "  /usr/share/icons/hicolor/128x128/apps/io.github.cosmic_ext_nightlight.png"
    echo
    echo 'Add "Night Light" to your panel via COSMIC Settings > Panel/Dock > Applets.'
    echo 'Open "Night Light Settings" from the launcher to change the schedule.'
fi
echo
echo "Test it (warms the screen):"
echo "  pkexec /usr/local/bin/cosmic-ext-nightlight-helper --temp 3500"
echo "Reset:"
echo "  pkexec /usr/local/bin/cosmic-ext-nightlight-helper --off"
echo
echo "If the polkit rule isn't picked up: sudo systemctl restart polkit"
