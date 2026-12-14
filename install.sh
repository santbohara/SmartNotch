#!/bin/sh
# Build Notch Island and install it for the current user (no root needed).
#   ./install.sh              build, install, add to the application menu
#   ./install.sh --uninstall  remove it again (settings are kept)
# BIN_DIR and XDG_DATA_HOME change where things go.
set -eu

# The desktop portal (global shortcuts, paste) knows applications by this name.
APP_ID=org.notchisland.NotchIsland
BIN_DIR=${BIN_DIR:-$HOME/.local/bin}
DATA_DIR=${XDG_DATA_HOME:-$HOME/.local/share}
DESKTOP=$DATA_DIR/applications/$APP_ID.desktop
ICON=$DATA_DIR/icons/hicolor/scalable/apps/$APP_ID.svg
AUTOSTART=${XDG_CONFIG_HOME:-$HOME/.config}/autostart/notch-island.desktop

if [ "${1:-}" = "--uninstall" ]; then
    [ -x "$BIN_DIR/notch-island" ] && "$BIN_DIR/notch-island" --quit || true
    rm -f "$BIN_DIR/notch-island" "$DESKTOP" "$ICON" "$AUTOSTART"
    echo "Removed. Settings are still in ${XDG_CONFIG_HOME:-$HOME/.config}/NotchIsland."
    exit 0
fi

cd "$(dirname "$0")"
cargo build --release

[ -x "$BIN_DIR/notch-island" ] && "$BIN_DIR/notch-island" --quit || true
mkdir -p "$BIN_DIR" "$(dirname "$DESKTOP")" "$(dirname "$ICON")"
install -m 755 "${CARGO_TARGET_DIR:-target}/release/notch-island" "$BIN_DIR/notch-island"

cat > "$DESKTOP" <<EOF
[Desktop Entry]
Type=Application
Name=Notch Island
Comment=Dynamic island overlay
Exec="$BIN_DIR/notch-island"
Icon=$APP_ID
Categories=Utility;
StartupNotify=false
EOF

cat > "$ICON" <<EOF
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32">
  <rect x="2.5" y="9.5" width="27" height="13" rx="6.5" fill="#000" stroke="#fff" stroke-width="1.5"/>
  <circle cx="22.5" cy="16" r="2.4" fill="#7aa8ff"/>
</svg>
EOF

command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$(dirname "$DESKTOP")" || true

echo "Installed $BIN_DIR/notch-island. Start it from the application menu, or run it directly."
for tool in pactl fc-match xdg-open; do
    command -v "$tool" >/dev/null 2>&1 || echo "Note: '$tool' was not found; see the Linux requirements in README.md."
done
