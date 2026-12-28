#!/usr/bin/env python3
"""Sets EVE Crucible to full screen at a resolution, with the client CLOSED.

Edits the client's core_public__.dat settings (CCP's marshal format) in the Proton
prefix, changing only bytes of the same size. A copy of each file is kept as
core_public__.dat.before-resolution the first time.

Usage: set-resolution.py PREFIX [WIDTH HEIGHT]
       (no size: the resolution of this screen, from xrandr)
Exit code 3: the client has not saved its settings yet (start it once)."""
import glob, os, re, shutil, struct, subprocess, sys


def screen_size():
    try:
        out = subprocess.run(["xrandr", "--current"], capture_output=True, text=True, timeout=10).stdout
    except (OSError, subprocess.SubprocessError):
        return None
    primary = re.search(r" connected primary (\d+)x(\d+)\+", out)
    if primary:
        return int(primary.group(1)), int(primary.group(2))
    current = re.search(r"^\s+(\d+)x(\d+)\s+[\d.]+\*", out, re.M)
    return (int(current.group(1)), int(current.group(2))) if current else None


def main():
    if len(sys.argv) not in (2, 4):
        raise SystemExit(__doc__)
    prefix = sys.argv[1]
    size = (int(sys.argv[2]), int(sys.argv[3])) if len(sys.argv) == 4 else screen_size()
    if not size:
        raise SystemExit("Could not read this screen's resolution (xrandr). Give it: set-resolution.py PREFIX 1920 1080")
    w, h = size
    files = glob.glob(os.path.join(prefix, "pfx/drive_c/users/*/AppData/Local/CCP/EVE/*/settings/core_public__.dat"))
    if not files:
        print("The client has not saved its settings yet: start EVE once, close it, then run this again.")
        raise SystemExit(3)
    i16 = lambda v: b"\x05" + struct.pack("<H", v)
    for p in files:
        b = bytearray(open(p, "rb").read())

        def put(key, val):      # the value right before its key: int16 = 05 xx xx
            k = bytes([0x13, len(key)]) + key
            at = b.index(k)
            assert b[at - 3] == 0x05, key
            b[at - 3:at] = i16(val)

        def flag(key, on):      # 1f = True, 20 = False
            k = bytes([0x13, len(key)]) + key
            at = b.index(k)
            assert b[at - 1] in (0x1f, 0x20), key
            b[at - 1] = 0x1f if on else 0x20

        try:
            put(b"BackBufferWidth", w)
            put(b"BackBufferHeight", h)
            flag(b"Windowed", False)
            # FullScreenResolution = (w, h): 2c 05 ww ww 05 hh hh 13 14 'FullScreenResolution'
            k = b"\x13\x14FullScreenResolution"
            at = b.index(k)
            assert b[at - 7] == 0x2c and b[at - 6] == 0x05 and b[at - 3] == 0x05
            b[at - 6:at] = i16(w) + i16(h)
        except (ValueError, AssertionError):
            print(f"Skipped (unexpected layout): {p}")
            continue
        backup = p + ".before-resolution"
        if not os.path.exists(backup):
            shutil.copy2(p, backup)
        open(p, "wb").write(b)
        print(f"Full screen {w}x{h}: {p}")


if __name__ == "__main__":
    main()
