#!/bin/sh
# Runs after the target tree is assembled, before the squashfs is created.
set -e
TARGET_DIR="$1"
BOARD_DIR="$(dirname "$0")"
REPO_DIR="$(cd "${BOARD_DIR}/../../.." && pwd)"

# Writable mount points on the read-only root.
mkdir -p "${TARGET_DIR}/data" "${TARGET_DIR}/media/usb"

# /data: small ext4 partition, journaled data, short commit interval.
grep -q '^/dev/mmcblk0p3' "${TARGET_DIR}/etc/fstab" || \
	echo '/dev/mmcblk0p3	/data	ext4	rw,noatime,data=journal,commit=5,errors=remount-ro	0	0' \
		>> "${TARGET_DIR}/etc/fstab"

# BlueZ keeps pairing keys in /var/lib/bluetooth: persist them on /data.
rm -rf "${TARGET_DIR}/var/lib/bluetooth"
mkdir -p "${TARGET_DIR}/var/lib"
ln -snf /data/bluetooth "${TARGET_DIR}/var/lib/bluetooth"

# Other state that must survive reboots on a read-only root.
rm -rf "${TARGET_DIR}/var/lib/seedrng" "${TARGET_DIR}/etc/dropbear"
ln -snf /data/seedrng "${TARGET_DIR}/var/lib/seedrng"
ln -snf /data/dropbear "${TARGET_DIR}/etc/dropbear"

# mpradio starts from /etc/init.d/S02mpradio (early, supervised). Drop the
# inittab entry older images used, and services we do not need.
sed -i '/mpradio/d' "${TARGET_DIR}/etc/inittab"
rm -f "${TARGET_DIR}/etc/init.d/S50crond"

# The mpradio binary is built outside Buildroot (static musl, see Makefile).
BIN="${MPRADIO_BIN:-${REPO_DIR}/target/arm-unknown-linux-musleabihf/release/mpradio}"
if [ -x "${BIN}" ]; then
	install -D -m 0755 "${BIN}" "${TARGET_DIR}/usr/bin/mpradio"
else
	echo "WARNING: ${BIN} not found: image will not contain mpradio (run 'make arm')" >&2
fi

# Updates of mpradio alone check that the system under them is recent enough.
sed -n 's/^version = "\(.*\)"/\1/p' "${REPO_DIR}/Cargo.toml" > "${TARGET_DIR}/etc/mpradio-image"
