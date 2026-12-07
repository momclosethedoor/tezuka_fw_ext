"""Verify the requested Nano factory bank and stage it in the image overlay."""

import base64
import gzip
import hashlib
import json
import os
from pathlib import Path
import re
import sys


def main(expected_digest, recipe_path, destination):
    if not re.fullmatch(r"[a-f0-9]{64}", expected_digest):
        raise ValueError("A valid seed SHA-256 is required")
    data = gzip.decompress(base64.b64decode(os.environ["ZEFIR_FASTLOCK_SEED_GZ_B64"], validate=True))
    if hashlib.sha256(data).hexdigest() != expected_digest:
        raise ValueError("The supplied fastlock seed SHA-256 does not match the requested calibration")
    envelope = json.loads(data)
    bank = envelope["bank"]
    serialized = json.dumps(bank, ensure_ascii=False, separators=(",", ":")).encode()
    if hashlib.sha256(serialized).hexdigest() != envelope["sha256"] or bank["format"] != 1:
        raise ValueError("Invalid fastlock bank checksum or format")
    if bank["conditions"]["radio"].get("board_id"):
        raise ValueError("Remove board identity from the seed before staging it")
    recipe = json.loads(recipe_path.read_bytes())
    rx = {tile["rx"] for tile in recipe["visits"]}
    tx = set(recipe["slots"])
    if {int(key) for key in bank["rx"]} != rx or {int(key) for key in bank["tx"]} != tx:
        raise ValueError("The bank must contain exactly the profiles used by the optimized map")
    (destination / "fastlock-seed.json").write_bytes(data)
    (destination / "fastlock-seed.sha256").write_text(f"{expected_digest}  fastlock-seed.json\n")
    print(f"Verified factory fastlock calibration: {len(rx)} RX, {len(tx)} TX, SHA-256 {expected_digest}")


if __name__ == "__main__":
    main(sys.argv[1], Path(sys.argv[2]), Path(sys.argv[3]))
