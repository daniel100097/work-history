#!/bin/sh
# Installs work-history for the current user, and builds it first if there is no binary next to this script.
# Run it again to update. An update from within the program runs it too.
set -eu
cd "$(dirname "$0")"

built=work-history
if [ ! -f "$built" ]; then
    cargo build --release --locked
    built=target/release/work-history
fi
bin="$HOME/.local/bin/work-history"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
apps="$data/applications"
units="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
# Renamed into place, so that a full disk does not leave half a program
install -Dm755 "$built" "$bin.new"
mv "$bin.new" "$bin"
install -Dm644 assets/logo.svg "$data/icons/hicolor/scalable/apps/work-history.svg"
mkdir -p "$apps" "$units"

# KWin hands out screenshots only to a program whose .desktop file asks for that interface.
cat > "$apps/work-history.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Work History
Comment=Unlock the work history and let agents read it
Exec="$bin" open
Icon=work-history
Categories=Utility;
X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2
EOF

cat > "$units/work-history.service" <<'EOF'
[Unit]
Description=Work history recorder
PartOf=graphical-session.target
After=graphical-session.target

[Service]
ExecStart=%h/.local/bin/work-history
Restart=on-failure
RestartSec=5
Nice=10
# A core dump would contain the key
LimitCORE=0

[Install]
WantedBy=graphical-session.target
EOF

systemctl --user daemon-reload
systemctl --user enable work-history
systemctl --user restart work-history
echo "Installed. Work History opens and asks for a password."
