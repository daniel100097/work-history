#!/bin/sh
# Installs work-history for the current user, and builds it first if there is no binary next to this script.
# Run it again to update.
set -eu
cd "$(dirname "$0")"

command -v tesseract >/dev/null || echo "Warning: tesseract is missing, screenshots will not be searchable"
case "${XDG_CURRENT_DESKTOP:-}" in *GNOME*)
    gst-inspect-1.0 --exists pipewiresrc && gst-inspect-1.0 --exists pngenc ||
        echo "Warning: GStreamer tools or plugins are missing, see README.md" ;;
esac

built=work-history
if [ ! -f "$built" ]; then
    cargo build --release --locked
    built=target/release/work-history
fi
bin="$HOME/.local/bin/work-history"
apps="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
units="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
install -Dm755 "$built" "$bin"
mkdir -p "$apps" "$units"

# KWin hands out screenshots only to a program whose .desktop file asks for that interface.
cat > "$apps/work-history.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Work History
Comment=Unlock the work history and let agents read it
Exec="$bin" open
Icon=document-open-recent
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
echo "Installed. Set your password at http://127.0.0.1:4774/"
