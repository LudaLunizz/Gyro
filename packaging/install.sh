#!/bin/bash
# Copyright © 2026 LudaLunizz
# SPDX-License-Identifier: GPL-3.0-only

# Installs Gyro for this user from a release build: app, menu entry, icon, the 3D file types
# shared-mime-info lacks, and the file-manager thumbnailer. Run from the repo: packaging/install.sh
# The thumbnailer needs the binary in /usr/local/bin (its sandbox sees only /usr); the script
# prints the one root command for that and does not run it.
set -euo pipefail
cd "$(dirname "$0")/.."
bin=target/release/gyro
[ -x "$bin" ] || { echo "build first: cargo build --release" >&2; exit 1; }
share=${XDG_DATA_HOME:-$HOME/.local/share}
install -Dm755 "$bin" "$HOME/.local/bin/gyro"
# the menu entry names the binary by full path: a session PATH may lack ~/.local/bin; quoted, as
# the desktop entry spec wants for a path with spaces
mkdir -p "$share/applications"
sed "s|^Exec=gyro |Exec=\"$HOME/.local/bin/gyro\" |" packaging/gyro.desktop > "$share/applications/gyro.desktop"
install -Dm644 packaging/gyro.svg "$share/icons/hicolor/scalable/apps/gyro.svg"
install -Dm644 packaging/gyro-mime.xml "$share/mime/packages/gyro.xml"
install -Dm644 packaging/gyro.thumbnailer "$share/thumbnailers/gyro.thumbnailer"
update-mime-database "$share/mime"
update-desktop-database "$share/applications" 2>/dev/null || true
gtk-update-icon-cache -q -t "$share/icons/hicolor" 2>/dev/null || true
if ! cmp -s "$bin" /usr/local/bin/gyro; then
  echo "Thumbnails need this once per new build (asks for your password):"
  echo "  pkexec install -m 755 \"$PWD/$bin\" /usr/local/bin/gyro"
fi
