#!/bin/bash
# build-flash-images.sh — Build the GPIB-Server release images.
#
# Output (flash_images/, <ver> = version in Cargo.toml):
#   flash_gpib-server_v<ver>.bin       merged full-flash image, write at offset 0x0
#   app_gpib-server_v<ver>.bin         app-only image for OTA (`ssh ... update`)
#   SHA256SUMS_gpib-server_v<ver>.txt  checksums of both images
#
# cfg.toml is compiled into the firmware, so the release is built with
# cfg.toml.example instead of the local cfg.toml, which holds credentials.
# The local cfg.toml is put back when the script exits.
set -eo pipefail

PROJECT_DIR="$(cd "$(dirname "$0")" && pwd)"
OUTPUT_DIR="$PROJECT_DIR/flash_images"
NAME="gpib-server"
CHIP="esp32s3"

CFG="$PROJECT_DIR/cfg.toml"
CFG_RELEASE="$PROJECT_DIR/cfg.toml.example"
CFG_BACKUP="$PROJECT_DIR/cfg.toml.release-backup"

die() { echo "ERROR: $*" >&2; exit 1; }

cd "$PROJECT_DIR"

VERSION="$(sed -n '/^\[package\]/,/^\[dep/s/^version *= *"\(.*\)".*/\1/p' Cargo.toml)"
[[ -n "$VERSION" ]] || die "version not found in Cargo.toml"
[[ -f "$CFG_RELEASE" ]] || die "$CFG_RELEASE not found"
[[ ! -e "$CFG_BACKUP" ]] || die "$CFG_BACKUP is left over from an interrupted run.
Check it, move it back to cfg.toml, then run this script again."

FLASH_IMAGE="flash_${NAME}_v${VERSION}.bin"
APP_IMAGE="app_${NAME}_v${VERSION}.bin"
CHECKSUMS="SHA256SUMS_${NAME}_v${VERSION}.txt"

# Source ESP toolchain environment
source "$HOME/export-esp.sh"

if [[ -n "$(git status --porcelain --untracked-files=no 2>/dev/null)" ]]; then
    echo "WARNING: uncommitted changes in the working tree:"
    git status --short --untracked-files=no
fi

restore_cfg() {
    if [[ -e "$CFG_BACKUP" ]]; then
        mv -f "$CFG_BACKUP" "$CFG"
        # New mtime, so that the next cargo build picks up the local settings again
        touch "$CFG"
    else
        rm -f "$CFG"
    fi
}

mkdir -p "$OUTPUT_DIR"
rm -f "$OUTPUT_DIR/$FLASH_IMAGE" "$OUTPUT_DIR/$APP_IMAGE" "$OUTPUT_DIR/$CHECKSUMS"

if [[ -e "$CFG" ]]; then
    mv "$CFG" "$CFG_BACKUP"
fi
trap restore_cfg EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP
cp "$CFG_RELEASE" "$CFG"
touch "$CFG"

echo "========================================"
echo " Building: $NAME v$VERSION (release)"
echo "========================================"
cargo build --release

# Full image: bootloader + partition table + app
cargo espflash save-image --release --chip "$CHIP" --merge "$OUTPUT_DIR/$FLASH_IMAGE"

# App-only image (no bootloader/partition table). Do NOT use the merged image
# for OTA: it would corrupt the OTA partition.
cargo espflash save-image --release --chip "$CHIP" "$OUTPUT_DIR/$APP_IMAGE"

(cd "$OUTPUT_DIR" && sha256sum "$FLASH_IMAGE" "$APP_IMAGE" > "$CHECKSUMS")

echo "========================================"
echo " Release images complete: $NAME v$VERSION"
echo " Output: $OUTPUT_DIR/"
(cd "$OUTPUT_DIR" && ls -lh "$FLASH_IMAGE" "$APP_IMAGE" "$CHECKSUMS")
echo ""
echo " Flash: espflash write-bin 0x0 flash_images/$FLASH_IMAGE"
echo " OTA:   cat flash_images/$APP_IMAGE | ssh <user>@<ip> update"
echo "========================================"
