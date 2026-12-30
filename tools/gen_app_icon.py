"""exe とタスクトレイのアイコン（.ico）を、ドット絵の格子から作る。

使い方: python tools/gen_app_icon.py [確認用の一覧 .png]
出力: assets/app.ico, tray-waiting.ico, tray-recording.ico, tray-error.ico （Pillow が要る）

絵柄は、盤面のマスの六角形と録画の丸。16・20・24・32 マスの 4 種類を持ち、ほかの大きさは整数倍だけで作る（にじませない）。
"""

import io
import struct
import sys
from pathlib import Path

from PIL import Image

INK = "#0E0D12"
# 六角形の枠（明・中・暗）、中の地、印（明・中・暗）。色は ui.html の :root と同じ
GOLD = ("#F3DDA6", "#D8B36A", "#8A6A34")
CORAL = ("#F6A9B0", "#E0697A", "#8C3A4A")
MUTE = ("#CFC9D4", "#A29CA8", "#625D6B")
PANEL = "#282630"
STATES = {
    "app": (GOLD, PANEL, CORAL, "dot"),
    "tray-waiting": (MUTE, PANEL, MUTE, "dot"),
    "tray-recording": (GOLD, PANEL, CORAL, "dot"),
    "tray-error": (GOLD, "#D8B36A", (INK, INK, INK), "bang"),
}

# 六角形の左上 1/4 の行ごとの幅（中心から左へのマス数）。上下左右に対称
HALF = {
    16: [2, 4, 6, 7, 7, 7, 7],
    20: [2, 4, 6, 8, 9, 9, 9, 9, 9],
    24: [2, 4, 6, 8, 10, 11, 11, 11, 11, 11, 11],
    32: [2, 4, 6, 8, 10, 12, 14] + [15] * 8,
}
# 丸の左上 1/4 の行ごとの幅
DOT = {16: [2, 3, 3], 20: [2, 3, 4, 4], 24: [3, 4, 5, 5, 5], 32: [3, 5, 6, 7, 7, 7, 7]}
# 「!」の [縦棒の幅の半分, 縦棒の開始行, 終了行, 点の開始行, 終了行]（中心からの行）
BANG = {16: (1, -4, 1, 2, 4), 20: (1, -5, 1, 3, 5), 24: (2, -6, 1, 3, 6), 32: (2, -9, 2, 5, 9)}
RING = {16: 2, 20: 2, 24: 3, 32: 4}


def rgb(color):
    return tuple(int(color[i : i + 2], 16) for i in (1, 3, 5)) + (255,)


def disc(half, n):
    """上下左右に対称な形のマスの集合。half は上端から中心までの行ごとの幅。"""
    c = n // 2
    cells = set()
    for i, w in enumerate(half):
        for y in (c - len(half) + i, c + len(half) - 1 - i):
            cells |= {(x, y) for x in range(c - w, c + w)}
    return cells


def shrink(cells, times):
    for _ in range(times):
        cells = {
            (x, y)
            for x, y in cells
            if all((x + dx, y + dy) in cells for dx, dy in ((1, 0), (-1, 0), (0, 1), (0, -1)))
        }
    return cells


def shade(cells, tones, n):
    """左上の縁を明るく、右下の縁を暗く塗る。"""
    out = {}
    for x, y in cells:
        light = (x, y - 1) not in cells or (x - 1, y) not in cells
        dark = (x, y + 1) not in cells or (x + 1, y) not in cells
        side = x + y - (n - 1)
        tone = 0 if light and side < 0 else 2 if dark and side > 0 else 1
        out[x, y] = tones[tone]
    return out


def draw(n, ring_tones, panel, mark_tones, mark):
    image = Image.new("RGBA", (n, n))
    hexagon = disc(HALF[n], n)
    pixels = {}
    # 明るい背景でも形が分かるよう、外側に墨の縁を 1 マス足す
    for x, y in hexagon:
        for dx, dy in ((1, 0), (-1, 0), (0, 1), (0, -1)):
            pixels[x + dx, y + dy] = INK
    pixels |= shade(hexagon, ring_tones, n)
    pixels |= dict.fromkeys(shrink(hexagon, RING[n]), panel)
    c = n // 2
    if mark == "dot":
        pixels |= shade(disc(DOT[n], n), mark_tones, n)
    else:
        half, top, bottom, dot_top, dot_bottom = BANG[n]
        rows = [*range(c + top, c + bottom), *range(c + dot_top, c + dot_bottom)]
        pixels |= {(x, y): mark_tones[1] for y in rows for x in range(c - half, c + half)}
    for (x, y), color in pixels.items():
        if 0 <= x < n and 0 <= y < n:
            image.putpixel((x, y), rgb(color))
    return image


def sizes(state):
    base = {n: draw(n, *STATES[state]) for n in HALF}
    plan = {16: 16, 20: 20, 24: 24, 32: 32, 40: 20, 48: 24, 64: 32, 256: 32}
    return {size: base[n].resize((size, size), Image.NEAREST) for size, n in plan.items()}


def write_ico(path, images):
    header = struct.pack("<HHH", 0, 1, len(images))
    offset = 6 + 16 * len(images)
    entries, blobs = b"", b""
    for size, image in images.items():
        buffer = io.BytesIO()
        image.save(buffer, "PNG")
        blob = buffer.getvalue()
        entries += struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(blob), offset + len(blobs))
        blobs += blob
    path.write_bytes(header + entries + blobs)


if __name__ == "__main__":
    assets = Path(__file__).resolve().parent.parent / "assets"
    assets.mkdir(exist_ok=True)
    made = {state: sizes(state) for state in STATES}
    for state, images in made.items():
        write_ico(assets / f"{state}.ico", images)
    if len(sys.argv) > 1:
        sheet = Image.new("RGB", (900, 620), "#202020")
        sheet.paste("#F0F0F0", (0, 310, 900, 620))
        for band, top in enumerate((0, 310)):
            for row, images in enumerate(made.values()):
                x = 10
                for size in (16, 20, 24, 32, 48):
                    sheet.paste(images[size], (x, top + 10 + row * 75), images[size])
                    x += size + 14
                for n in HALF:
                    big = images[n].resize((n * 3, n * 3), Image.NEAREST)
                    sheet.paste(big, (x + 40, top + 2 + row * 75), big)
                    x += n * 3 + 12
            sheet.paste(made["app"][256], (620, top + 27), made["app"][256])
        sheet.save(sys.argv[1])
