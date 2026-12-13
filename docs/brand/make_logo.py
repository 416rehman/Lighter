"""Writes the Lighter logo files in docs/brand from the generated icon and the app's Inter font.

    python docs/brand/make_logo.py        (needs fontTools, Pillow and numpy)

Inputs: lighter-icon-64.svg and lighter-mark-light.svg, which `cargo test -p lighter-shell-win
--test brand` keeps equal to the mark in crates/lighter-shell-win/src/art.rs, and
assets/fonts/Inter-Variable.ttf. The wordmark is Inter 600 at optical size 32, the window
title's face (docs/DESIGN.md 1.2), outlined so the files need no font. Outputs:

    lighter-logo-dark.svg    icon + wordmark in canvas_base, for light backgrounds
    lighter-logo-light.svg   icon + wordmark in primary_ink, for dark backgrounds
    social-preview.png       1280 x 640, for the repository's social preview
"""

import re
from pathlib import Path

import numpy as np
from fontTools.pens.basePen import BasePen
from fontTools.pens.svgPathPen import SVGPathPen
from fontTools.pens.transformPen import TransformPen
from fontTools.ttLib import TTFont
from fontTools.varLib import instancer
from PIL import Image

BRAND = Path(__file__).resolve().parent
REPO = BRAND.parent.parent
CANVAS_BASE = "#141415"
PRIMARY_INK = "#f4f4f5"
MUTED_TEXT = (0x7E, 0x7E, 0x87)
WORD = "Lighter"


def load_font():
    font = TTFont(REPO / "assets/fonts/Inter-Variable.ttf")
    return instancer.instantiateVariableFont(font, {"wght": 600, "opsz": 32})


def pair_kerning(font, left, right):
    """The GPOS pair adjustment (x advance of the first glyph) for two glyph names."""
    gpos = font["GPOS"].table
    for lookup in gpos.LookupList.Lookup:
        subtables = lookup.SubTable
        if lookup.LookupType == 9:
            subtables = [s.ExtSubTable for s in subtables]
        for sub in subtables:
            if getattr(sub, "LookupType", 2) != 2 or left not in sub.Coverage.glyphs:
                continue
            if sub.Format == 1:
                pairs = sub.PairSet[sub.Coverage.glyphs.index(left)].PairValueRecord
                for record in pairs:
                    if record.SecondGlyph == right and record.Value1 is not None:
                        return getattr(record.Value1, "XAdvance", 0) or 0
            elif sub.Format == 2:
                c1 = sub.ClassDef1.classDefs.get(left, 0)
                c2 = sub.ClassDef2.classDefs.get(right, 0)
                value = sub.Class1Record[c1].Class2Record[c2].Value1
                if value is not None and getattr(value, "XAdvance", 0):
                    return value.XAdvance
    return 0


def shape(font, text):
    """Glyph names and pen positions (font units) for `text`: advances plus pair kerning."""
    cmap = font.getBestCmap()
    names = [cmap[ord(c)] for c in text]
    x, placed = 0, []
    for i, name in enumerate(names):
        placed.append((name, x))
        x += font["hmtx"][name][0]
        if i + 1 < len(names):
            x += pair_kerning(font, name, names[i + 1])
    return placed, x


def wordmark_path(font, size, origin_x, baseline):
    """SVG path data of the wordmark at `size` px with its pen origin at (origin_x, baseline)."""
    glyphs = font.getGlyphSet()
    scale = size / font["head"].unitsPerEm
    placed, advance = shape(font, WORD)
    data = []
    for name, x in placed:
        pen = SVGPathPen(glyphs, ntos=lambda v: f"{v:.2f}".rstrip("0").rstrip("."))
        glyphs[name].draw(TransformPen(pen, (scale, 0, 0, -scale, origin_x + x * scale, baseline)))
        data.append(pen.getCommands())
    return " ".join(data), advance * scale


def svg_body(path):
    """The drawing inside one of the generated SVG files, without the outer element and title."""
    text = path.read_text(encoding="utf-8")
    return "\n".join(
        line for line in text.splitlines() if not line.startswith(("<svg", "</svg", "  <title"))
    )


def lockup(font, ink):
    icon, gap, size = 64, 14, 40
    cap = font["OS/2"].sCapHeight * size / font["head"].unitsPerEm
    baseline = round(icon / 2 + cap / 2, 2)
    path, width = wordmark_path(font, size, icon + gap, baseline)
    total = round(icon + gap + width + 2)
    # The icon is drawn on a 64 grid, the lockup's height, so it goes in unscaled.
    inner = svg_body(BRAND / "lighter-icon-64.svg")
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{total}" height="{icon}" '
        f'viewBox="0 0 {total} {icon}">\n  <title>Lighter</title>\n'
        f"{inner}\n"
        f'  <path fill="{ink}" d="{path}"/>\n</svg>\n'
    )


class Polygons(BasePen):
    """Flattens glyph outlines into closed polygons (quadratic segments in 8 steps)."""

    def __init__(self, glyphs):
        super().__init__(glyphs)
        self.contours, self.current = [], []

    def _moveTo(self, p):
        self.current = [p]

    def _lineTo(self, p):
        self.current.append(p)

    def _qCurveToOne(self, p1, p2):
        p0 = self.current[-1]
        for i in range(1, 9):
            t = i / 8
            self.current.append(
                (
                    (1 - t) ** 2 * p0[0] + 2 * (1 - t) * t * p1[0] + t * t * p2[0],
                    (1 - t) ** 2 * p0[1] + 2 * (1 - t) * t * p1[1] + t * t * p2[1],
                )
            )

    def _curveToOne(self, p1, p2, p3):
        p0 = self.current[-1]
        for i in range(1, 13):
            t = i / 12
            a, b, c, d = (1 - t) ** 3, 3 * (1 - t) ** 2 * t, 3 * (1 - t) * t * t, t**3
            self.current.append(
                (
                    a * p0[0] + b * p1[0] + c * p2[0] + d * p3[0],
                    a * p0[1] + b * p1[1] + c * p2[1] + d * p3[1],
                )
            )

    def _closePath(self):
        if len(self.current) > 2:
            self.contours.append(self.current)
        self.current = []

    _endPath = _closePath


def fill_nonzero(coverage, contours, ss):
    """Adds the nonzero-winding fill of `contours` (pixel units) to `coverage` at `ss`x supersampling."""
    h, w = coverage.shape[0] * ss, coverage.shape[1] * ss
    edges = []
    for contour in contours:
        for (x0, y0), (x1, y1) in zip(contour, contour[1:] + contour[:1]):
            if y0 != y1:
                edges.append((x0 * ss, y0 * ss, x1 * ss, y1 * ss))
    mask = np.zeros((h, w), dtype=bool)
    for row in range(h):
        y = row + 0.5
        hits = []
        for x0, y0, x1, y1 in edges:
            if (y0 <= y < y1) or (y1 <= y < y0):
                hits.append((x0 + (y - y0) * (x1 - x0) / (y1 - y0), 1 if y1 > y0 else -1))
        hits.sort()
        winding = 0
        for i, (x, direction) in enumerate(hits):
            winding += direction
            if winding != 0 and i + 1 < len(hits):
                a, b = int(np.ceil(x - 0.5)), int(np.ceil(hits[i + 1][0] - 0.5))
                mask[row, max(a, 0) : min(b, w)] = True
    coverage += mask.reshape(coverage.shape[0], ss, coverage.shape[1], ss).mean(axis=(1, 3))


def text_coverage(font, text, size, shape_hw, origin_x, baseline):
    glyphs = font.getGlyphSet()
    scale = size / font["head"].unitsPerEm
    cmap = font.getBestCmap()
    names = [cmap[ord(c)] for c in text]
    x, contours = 0, []
    for i, name in enumerate(names):
        pen = Polygons(glyphs)
        glyphs[name].draw(TransformPen(pen, (scale, 0, 0, -scale, origin_x + x * scale, baseline)))
        contours += pen.contours
        x += font["hmtx"][name][0]
        if i + 1 < len(names):
            x += pair_kerning(font, name, names[i + 1])
    coverage = np.zeros(shape_hw, dtype=np.float32)
    fill_nonzero(coverage, contours, 4)
    return coverage, x * scale


def text_width(font, text, size):
    """Advance width of `text` at `size` px, pair kerning included."""
    cmap = font.getBestCmap()
    names = [cmap[ord(c)] for c in text]
    total = sum(font["hmtx"][n][0] for n in names)
    total += sum(pair_kerning(font, a, b) for a, b in zip(names, names[1:]))
    return total * size / font["head"].unitsPerEm


def disc_coverage(shape_hw, cx, cy, r, ss=8):
    """Area coverage of a disc, `ss` x `ss` samples per pixel."""
    h, w = shape_hw
    cov = np.zeros(shape_hw, dtype=np.float32)
    x0, x1 = max(int(cx - r) - 1, 0), min(int(cx + r) + 2, w)
    y0, y1 = max(int(cy - r) - 1, 0), min(int(cy + r) + 2, h)
    offsets = (np.arange(ss) + 0.5) / ss
    ys = (np.arange(y0, y1)[:, None] + offsets[None, :]).reshape(-1)
    xs = (np.arange(x0, x1)[:, None] + offsets[None, :]).reshape(-1)
    inside = ((xs[None, :] - cx) ** 2 + (ys[:, None] - cy) ** 2) <= r * r
    cov[y0:y1, x0:x1] = inside.reshape(y1 - y0, ss, x1 - x0, ss).mean(axis=(1, 3))
    return cov


def social_preview(font):
    w, h = 1280, 640
    base = np.array([0x14, 0x14, 0x15], dtype=np.float32)
    ink = np.array([0xF4, 0xF4, 0xF5], dtype=np.float32)
    image = np.tile(base, (h, w, 1))

    def paint(coverage, colour, alpha=1.0):
        a = np.clip(coverage, 0, 1)[..., None] * alpha
        image[:] = image * (1 - a) + np.asarray(colour, dtype=np.float32) * a

    # The idle dot field (DESIGN 3.1), quietest around the type so the words stay clean.
    pitch, radius = 20, 1.1
    field = np.zeros((h, w), dtype=np.float32)
    dot = disc_coverage((8, 8), 4, 4, radius)
    for y in range(pitch // 2, h, pitch):
        for x in range(pitch // 2, w, pitch):
            d = np.hypot((x - w / 2) / (w * 0.32), (y - h / 2) / (h * 0.30))
            energy = np.clip((d - 0.55) / 0.6, 0, 1) * np.clip((1.9 - d) / 0.6, 0.35, 1)
            field[y - 4 : y + 4, x - 4 : x + 4] += dot * energy
    paint(field, ink, 0.16)

    # The bare mark, then the wordmark and the line under it.
    mark = re.findall(r'cx="([\d.]+)" cy="([\d.]+)" r="([\d.]+)"', (BRAND / "lighter-mark-light.svg").read_text())
    extent = 112
    s = extent / 64
    top = 128
    for cx, cy, r in mark:
        paint(disc_coverage((h, w), w / 2 - extent / 2 + float(cx) * s, top + float(cy) * s, float(r) * s), ink)
    size = 104
    width = text_width(font, WORD, size)
    words, _ = text_coverage(font, WORD, size, (h, w), (w - width) / 2, 392)
    paint(words, ink)
    regular = instancer.instantiateVariableFont(TTFont(REPO / "assets/fonts/Inter-Variable.ttf"), {"wght": 400, "opsz": 32})
    line = "Make files lighter, on your own machine."
    lw = text_width(regular, line, 30)
    tag, _ = text_coverage(regular, line, 30, (h, w), (w - lw) / 2, 470)
    paint(tag, MUTED_TEXT)
    Image.fromarray(np.round(image).astype(np.uint8), "RGB").save(BRAND / "social-preview.png", optimize=True)


def main():
    font = load_font()
    (BRAND / "lighter-logo-dark.svg").write_text(lockup(font, CANVAS_BASE), encoding="utf-8", newline="\n")
    (BRAND / "lighter-logo-light.svg").write_text(lockup(font, PRIMARY_INK), encoding="utf-8", newline="\n")
    social_preview(font)


if __name__ == "__main__":
    main()
