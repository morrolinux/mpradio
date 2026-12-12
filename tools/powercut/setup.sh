#!/bin/sh
# Prepare a work dir for the power-cut tests from the built image.
# usage: tools/powercut/setup.sh WORKDIR
# Needs on the host: qemu-system-arm, ffmpeg, mtools, dosfstools, e2fsprogs, util-linux (sfdisk).
set -e
W=${1:?work dir}
HERE=$(cd "$(dirname "$0")" && pwd)
IMG=$(cd "$HERE/../.." && pwd)/.build/output/images
mkdir -p "$W/tracks"
cd "$W"

# 20 tagged 25 s tracks: short, so cuts often land on track changes.
for n in $(seq 1 20); do
	i=$(printf %02d "$n")
	[ -f "tracks/t$i.mp3" ] || ffmpeg -loglevel error -y -f lavfi -i "sine=frequency=$((200 + n * 37)):duration=25" \
		-ac 2 -ar 44100 -b:a 64k -metadata artist="Artist $i" -metadata title="Song $i" "tracks/t$i.mp3"
done

# Two sticks (superfloppy FAT32) differing only in the configuration.
mkstick() {
	rm -f "$1"
	truncate -s 64M "$1"
	mkfs.vfat -F 32 -n MUSIC "$1" >/dev/null
	mcopy -i "$1" tracks/*.mp3 ::/
	printf '[PIRATERADIO]\nfrequency=%s\n[RDS]\nstationName=%s\n' "$2" "$3" > cfg.tmp
	mcopy -i "$1" cfg.tmp ::/pirateradio.config
	rm cfg.tmp
}
mkstick stick.img 99.9 PLTEST
mkstick stickB.img 104.3 STICK-B

# SD image with the fake transmitter on /data (QEMU cannot run PiFmAdv's DMA).
cp "$IMG/zImage" "$IMG/bcm2708-rpi-b-plus.dtb" .
cp "$IMG/data.ext4" data.ext4
debugfs -w -R "write $HERE/pace.sh pace.sh" data.ext4 >/dev/null
debugfs -w -R "set_inode_field /pace.sh mode 0100755" data.ext4 >/dev/null
cp "$IMG/sdcard.img" base.img
truncate -s 512M base.img   # QEMU's SD wants a power of two
start=$(sfdisk -J base.img | python3 -c 'import json,sys; print(json.load(sys.stdin)["partitiontable"]["partitions"][2]["start"])')
dd if=data.ext4 of=base.img bs=512 seek="$start" conv=notrunc status=none
rm data.ext4
echo "ready: $W"
