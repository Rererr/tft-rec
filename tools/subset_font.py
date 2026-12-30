"""プレイヤーのドット文字（SIL OFL 1.1）を、画面で使う文字だけに絞って woff2 にする。

使い方: python tools/subset_font.py <元のフォント> <出力 .woff2> [--plain-zero]
  通常の配置: DotGothic16 (https://github.com/fontworks-fonts/DotGothic16) の DotGothic16-Regular.ttf
              -> src/player/dot.woff2（許諾文は src/player/DotGothic16-OFL.txt）
  大きい配置: Ark Pixel Font 12px (https://github.com/TakWolf/ark-pixel-font/releases) の
              ark-pixel-12px-proportional-ja.otf.woff2 に --plain-zero を付ける -> src/player/ark.woff2
              （許諾文は src/player/ArkPixel-OFL.txt）
--plain-zero は「0」の字形を斜線の無い 5x9 の枠に差し替える。Ark Pixel の 0 は斜線入りで 8 と見間違えやすいため。
必要: fonttools と brotli。文字は src/player/ui.html に現れるものと ASCII 全体。
"""

import sys
from pathlib import Path

from fontTools import subset
from fontTools.pens.t2CharStringPen import T2CharStringPen

args = [a for a in sys.argv[1:] if not a.startswith("--")]
plain_zero = "--plain-zero" in sys.argv[1:]
if len(args) != 2:
    sys.exit(__doc__)
source, output = args

page = Path(__file__).resolve().parent.parent / "src" / "player" / "ui.html"
text = page.read_text(encoding="utf-8")
chars = sorted(set(text) | {chr(c) for c in range(0x20, 0x7F)})

options = subset.Options()
options.flavor = "woff2"
options.layout_features = []
options.name_IDs = [0, 1, 2, 3, 4, 5, 6, 13, 14]
options.notdef_outline = True
options.hinting = False

font = subset.load_font(source, options)
subsetter = subset.Subsetter(options)
subsetter.populate(text="".join(chars))
subsetter.subset(font)

if plain_zero:
    if "CFF " not in font:
        sys.exit("--plain-zero は CFF 形式（Ark Pixel の .otf）にだけ対応しています")
    glyph = font.getBestCmap()[ord("0")]
    char_strings = font["CFF "].cff.topDictIndex[0].CharStrings
    old = char_strings[glyph]
    # 1 ドット = 100 単位。外枠だけの 5 列 x 9 行（上下は 3 列、左右は 7 行）
    pen = T2CharStringPen(font["hmtx"][glyph][0], None)
    for x0, y0, x1, y1 in ((100, 800, 400, 900), (0, 100, 100, 800), (400, 100, 500, 800), (100, 0, 400, 100)):
        pen.moveTo((x0, y1))
        pen.lineTo((x1, y1))
        pen.lineTo((x1, y0))
        pen.lineTo((x0, y0))
        pen.closePath()
    char_strings[glyph] = pen.getCharString(private=old.private, globalSubrs=old.globalSubrs)

subset.save_font(font, output, options)
print(f"{len(chars)} 文字 -> {output}")
