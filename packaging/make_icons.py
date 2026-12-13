"""Writes the icons the macOS app and the Linux packages need, from the same drawing as the Windows icon
(packaging/make_icon.py): assets/icons/forge.icns and assets/icons/hicolor/<n>x<n>/forge.png.
Standard library only: `python3 packaging/make_icons.py`. The results are committed, so CI never runs this."""
import os, struct, sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from make_icon import draw, png  # noqa: E402

OUT = os.path.join(os.path.dirname(HERE), "assets", "icons")
HICOLOR = [16, 22, 24, 32, 48, 64, 128, 256, 512]
# PNG-compressed ICNS entries (macOS 10.7+): type, pixel size.
ICNS = [(b"icp4", 16), (b"icp5", 32), (b"icp6", 64), (b"ic07", 128), (b"ic08", 256), (b"ic09", 512), (b"ic10", 1024)]


def main():
    cache = {}

    def image(n):
        if n not in cache:
            cache[n] = png(n, draw(n))
        return cache[n]

    for n in HICOLOR:
        d = os.path.join(OUT, "hicolor", f"{n}x{n}")
        os.makedirs(d, exist_ok=True)
        with open(os.path.join(d, "forge.png"), "wb") as f:
            f.write(image(n))
    body = b"".join(kind + struct.pack(">I", 8 + len(image(n))) + image(n) for kind, n in ICNS)
    with open(os.path.join(OUT, "forge.icns"), "wb") as f:
        f.write(b"icns" + struct.pack(">I", 8 + len(body)) + body)
    print("wrote", OUT)


if __name__ == "__main__":
    main()
