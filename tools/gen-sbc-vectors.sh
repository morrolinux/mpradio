#!/usr/bin/env bash
# Regenerate SBC test vectors with the reference libsbc tools (sbcenc/sbcdec).
# Run inside the dev container: tools/dev.sh tools/gen-sbc-vectors.sh
set -euo pipefail
OUT=crates/sbc/tests/data
TMP=$(mktemp -d); trap 'rm -rf "$TMP"' EXIT
mkdir -p "$OUT"

# name rate channels sbcenc-options
CONFIGS=(
  "joint_44k_8sb_16blk_bp53 44100 2 -s 8 -B 16 -b 53 -j"
  "stereo_48k_8sb_16blk_bp35_snr 48000 2 -s 8 -B 16 -b 35 -S"
  "dual_44k_4sb_8blk_bp20 44100 2 -s 4 -B 8 -b 20 -d"
  "mono_32k_8sb_12blk_bp30 32000 1 -s 8 -B 12 -b 30"
  "mono_16k_4sb_4blk_bp10_snr 16000 1 -s 4 -B 4 -b 10 -S"
  "joint_44k_4sb_16blk_bp32 44100 2 -s 4 -B 16 -b 32 -j"
)

for cfg in "${CONFIGS[@]}"; do
  set -- $cfg
  name=$1 rate=$2 ch=$3; shift 3
  python3 -I - "$TMP/$name.au" "$rate" "$ch" <<'PY'
import math, random, struct, sys
path, rate, ch = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
random.seed(1)
n = rate // 5  # 200 ms
data = bytearray()
for i in range(n):
    t = i / rate
    sweep = math.sin(2 * math.pi * (100 * t + 0.5 * (rate / 2.5) * t * t / 0.2))
    l = 0.35 * sweep + 0.15 * math.sin(2 * math.pi * 1000 * t) + 0.05 * (random.random() * 2 - 1)
    r = 0.30 * math.sin(2 * math.pi * 3000 * t) + 0.2 * sweep + 0.05 * (random.random() * 2 - 1)
    for v in ([l] if ch == 1 else [l, r]):
        data += struct.pack('>h', int(v * 32767))
with open(path, 'wb') as f:
    f.write(struct.pack('>4sIIIII', b'.snd', 24, len(data), 3, rate, ch) + data)
PY
  sbcenc "$@" "$TMP/$name.au" > "$OUT/$name.sbc"
  sbcdec -f "$TMP/$name.dec.au" "$OUT/$name.sbc"
  python3 -I - "$TMP/$name.dec.au" "$OUT/$name.s16le" <<'PY'
import struct, sys
d = open(sys.argv[1], 'rb').read()
off = struct.unpack('>I', d[4:8])[0]
pcm = d[off:]
open(sys.argv[2], 'wb').write(b''.join(struct.pack('<h', v) for (v,) in struct.iter_unpack('>h', pcm[:len(pcm)//2*2])))
PY
  echo "$name: $(stat -c %s "$OUT/$name.sbc") bytes sbc"
done
