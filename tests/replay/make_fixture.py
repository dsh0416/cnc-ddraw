"""Generate the synthetic DDRP v1 example. No game resources are used."""

import argparse
import struct
import sys
from array import array
from pathlib import Path


WIDTH, HEIGHT, FRAMES = 1024, 768, 64
PHASES = 2
BLT, FRAME = 1, 2


def rgb565(phase):
    pixels = array("H")
    for y in range(HEIGHT):
        green = (y // 12 + phase * 17) & 63
        pixels.extend(
            ((((x // 16 + phase * 11) & 31) << 11)
             | (green << 5)
             | (((x ^ y) // 24 + phase * 3) & 31))
            for x in range(WIDTH)
        )
    if sys.byteorder != "little":
        pixels.byteswap()
    return pixels.tobytes()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="path for the generated .ddrp file")
    destination = parser.parse_args().output
    destination.parent.mkdir(parents=True, exist_ok=True)
    with destination.open("wb") as output:
        output.write(struct.pack(
            "<4s6I", b"DDRP", 1, WIDTH, HEIGHT, PHASES, FRAMES, FRAMES * 2
        ))
        for phase in range(PHASES):
            output.write(rgb565(phase))
        for frame in range(FRAMES):
            output.write(struct.pack("<4I", BLT, frame % PHASES, FRAME, 0))
    print(f"{destination}: {destination.stat().st_size} bytes")


if __name__ == "__main__":
    main()
