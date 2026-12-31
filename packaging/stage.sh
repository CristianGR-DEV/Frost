#!/bin/sh
# Build a relocatable staging tree. Does not install into the host system.
set -eu
if [ "$#" -lt 1 ] || [ "$#" -gt 2 ]; then
    printf '%s\n' "Usage: $0 STAGING_DIRECTORY [FROST_RELEASE_BINARY]" >&2
    exit 2
fi
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
root=${1:?}
binary=${2:-"$here/../frost-ui/desktop/target/release/frost-desktop"}
[ -f "$binary" ] && [ -x "$binary" ] || { printf '%s\n' 'A compiled release binary is required.' >&2; exit 1; }
# New staging tree only: refuse an existing path, and never write globally.
if [ -e "$root" ] || [ -L "$root" ]; then
    printf '%s\n' 'Destination must be new.' >&2
    exit 1
fi
mkdir -- "$root"
root=$(CDPATH= cd -- "$root" && pwd)
install -Dm755 "$binary" "$root/usr/bin/frost-desktop"
install -Dm644 "$here/io.frost.Frost.desktop" "$root/usr/share/applications/io.frost.Frost.desktop"
install -Dm644 "$here/io.frost.Frost.svg" "$root/usr/share/icons/hicolor/scalable/apps/io.frost.Frost.svg"
# Retain the upstream MIT notices even when experimental kernels are gated.
install -Dm644 "$here/../frost-render/vulkan-scale/third_party/fsr1/NOTICE.txt" "$root/usr/share/licenses/frost-desktop/FSR1-NOTICE.txt"
install -Dm644 "$here/../frost-render/vulkan-scale/third_party/nis/NOTICE.txt" "$root/usr/share/licenses/frost-desktop/NIS-NOTICE.txt"
install -Dm644 "$here/FiraSans-OFL.txt" "$root/usr/share/licenses/frost-desktop/FiraSans-OFL.txt"
printf '%s\n' 'Frost staging tree assembled; the host system is unchanged.'
