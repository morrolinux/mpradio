#!/bin/sh
# Fake transmitter for QEMU: consume the WAV stream at about real time
# (44100 Hz * 4 bytes = 176400 B/s). Exit on EOF.
t0=$(cut -d' ' -f1 /proc/uptime)
sent=0
while :; do
	n=$(dd bs=44100 count=1 iflag=fullblock 2>/dev/null | wc -c)
	[ "$n" -eq 0 ] && exit 0
	sent=$((sent + n))
	# Sleep until wall time catches up with the audio consumed.
	now=$(cut -d' ' -f1 /proc/uptime)
	ahead=$(awk -v s=$sent -v t0=$t0 -v now=$now 'BEGIN { d = s / 176400 - (now - t0); if (d > 0) printf "%d", d * 1000000; else print 0 }')
	[ "$ahead" -gt 0 ] && usleep $ahead
done
