"""Draws Forge's mark (an orange ember with a white four-point spark) and writes packaging/forge.ico (PNG-in-ICO at
16..256 px) and packaging/forge-256.png. Standard library only: `python3 packaging/make_icon.py`."""
import math, os, struct, zlib

HERE = os.path.dirname(os.path.abspath(__file__))


def draw(n):
    px = bytearray(n * n * 4)
    c = (n - 1) / 2.0
    r = n * 0.46
    light = (255, 184, 120)
    deep = (232, 86, 46)
    hx, hy = c - r * 0.3, c - r * 0.35
    s = r * 0.62
    for y in range(n):
        for x in range(n):
            d = math.hypot(x - c, y - c)
            a = max(0.0, min(1.0, r - d + 0.5))  # anti-aliased disc edge
            if a <= 0:
                continue
            t = min(1.0, math.hypot(x - hx, y - hy) / (r * 1.25))
            col = [light[i] + (deep[i] - light[i]) * t for i in range(3)]
            # spark: vertical and horizontal diamonds
            dx, dy = abs(x - c), abs(y - c)
            v = dx / (s * 0.2) + dy / s
            h = dx / (s * 0.62) + dy / (s * 0.16)
            k = max(0.0, min(1.0, (1 - min(v, h)) * s * 0.35 + 0.5))
            col = [col[i] + (255 - col[i]) * k for i in range(3)]
            i = (y * n + x) * 4
            px[i:i + 4] = bytes([int(col[0]), int(col[1]), int(col[2]), int(a * 255)])
    return bytes(px)


def png(n, rgba):
    raw = b"".join(b"\x00" + rgba[y * n * 4:(y + 1) * n * 4] for y in range(n))

    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF)

    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", n, n, 8, 6, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b"")


def main():
    sizes = [16, 24, 32, 48, 64, 128, 256]
    images = [png(n, draw(n)) for n in sizes]
    header = struct.pack("<HHH", 0, 1, len(sizes))
    offset = 6 + 16 * len(sizes)
    entries = b""
    for n, data in zip(sizes, images):
        entries += struct.pack("<BBBBHHII", n % 256, n % 256, 0, 0, 1, 32, len(data), offset)
        offset += len(data)
    with open(os.path.join(HERE, "forge.ico"), "wb") as f:
        f.write(header + entries + b"".join(images))
    with open(os.path.join(HERE, "forge-256.png"), "wb") as f:
        f.write(images[-1])
    print("wrote forge.ico and forge-256.png")
    with open(os.path.join(HERE, "forge-64.rgba"), "wb") as f:
        f.write(draw(64))  # raw RGBA for the window icon (src/ui/mod.rs include_bytes)
    print("wrote forge-64.rgba")


if __name__ == "__main__":
    main()
