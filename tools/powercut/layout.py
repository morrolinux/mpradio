"""Offset and length of the /data partition (the 3rd) of an SD image."""

import json
import subprocess


def data_partition(img):
    t = json.loads(subprocess.run(["sfdisk", "-J", img], capture_output=True, check=True, text=True).stdout)
    p = t["partitiontable"]["partitions"][2]
    return p["start"] * 512, p["size"] * 512
