#!/bin/sh
# Builds the TG Drive overlay plugin and installs it for Dolphin (asks for your password once).
# Needs: sudo pacman -S cmake extra-cmake-modules kio
set -e
here=$(cd "$(dirname "$0")" && pwd)
build="${XDG_CACHE_HOME:-$HOME/.cache}/tg-drive/plugin-build"
cmake -S "$here" -B "$build" -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=/usr >/dev/null
cmake --build "$build"
sudo cmake --install "$build"
echo "Installed. Close all Dolphin windows (dolphin --quit isn't enough if it runs as a daemon: killall dolphin) and open it again."
