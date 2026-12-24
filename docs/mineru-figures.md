# Colour figures on the 1-bit page (#114): measurements and decision

`pdfable --mineru layout.json copy.pdf out.pdf` draws MinerU's `image` and `chart` boxes in colour (150 dpi, JPEG q65,
3 pt padding) over the 1-bit page, from the colour copy (`--colour-copy`). Without `--mineru` the output is byte-identical
to main (`BASE_BIN=<main> tests/verify.sh`: all 10 real files identical, verify ok).

## Numbers (bytes; input stated per row, same input within a row)

| Input | Command | 1-bit | 1-bit + figures (+ text layer) | All colour (`MODE=images`) | Figures |
|---|---|---|---|---|---|
| Allan Poulsen, **split** colour copy (50 pp) | `--mineru layout.json copy.pdf` | 2 602 344 | 5 144 199 | 8 398 873 | 18, 2 123 706 B |
| Allan Poulsen original (25 spreads, no geometry flags) | `--mineru layout.json <original>` | 3 117 064 | 5 492 986 | 8 873 125 | 16, 2 142 756 B |
| Materialitet (11 pp, no geometry flags) | `--mineru layout.json copy.pdf` | 1 097 920 | 1 727 561 | 4 947 740 (from the earlier run; `MODE=images` writes nothing here: "Not smaller") | 5, 443 720 B |

Do not compare across rows: `--mineru` on the original and on the colour copy gives different 1-bit pages (the colour copy is
binarised again; on Allan Poulsen pages 22 and 23 grow from 164/187 KB to 557/670 KB), 5 492 986 vs 6 434 436 B.

Spread pictures (original pp. 5 and 7, split pages 9-10 and 13-14): both halves of both pictures are in colour, no cut
through the picture; a thin black strip from the 1-bit page remains under the picture box on p. 5 and a thin black sliver
at the right edge on p. 7 (outside the boxes, as in the 1-bit page). Examples: `docs/mineru-eksempler/` (not committed).

## Decision

`--mineru-figures auto|off`, default **auto**: with `--mineru layout.json` the figures are drawn in colour from the input (the
colour copy, or a colour scan with the 1-bit pages' geometry); `off` gives only the invisible text layer. Without `--mineru`
nothing changes (byte-identical to main). Since #126 a split run gets figures too (see below); before, it got none. Cost of auto: +98 % over 1-bit on the split Allan Poulsen (2 602 344 -> 5 144 199 B), +57 % on Materialitet, but
16-38 % of the scanned original and 39-65 % below all colour. `off` on the split copy: 3 015 449 B (1-bit + text layer).

Figures are 150 dpi against sources of 300 dpi (Allan Poulsen) and 200 dpi (Materialitet): never upscaled. MinerU's own
returned PDF (`*_origin.pdf`) is a copy of the upload, so it is no size reference.

## Line art stays 1-bit (#124)

A figure box with no real colour and no flat grey is not cut as a JPEG: the page's own 1-bit is already sharp there (sheet
music, buttons, line drawings, flowcharts). Test per box, on the page rendered at 100 dpi (`FIG_TEST_DPI`):

- colour share < 1 %: pixels with max-min of RGB > 40 (`FIG_COLOUR_MAX`);
- flat mid-tone share < 1.5 %: pixels with luminance 70-190 whose 3x3 neighbourhood varies by less than 30 levels
  (`FIG_FLAT_MAX`). Shares are of all pixels in the box.

Both must hold, then the box is dropped. The first idea (near-binary > 90 %) lost a greyscale photo and kept 21 line-art boxes in
colour (#123, `docs/mineru-geometry.md` question 4). Margin is narrow: line art at most 0.009, greyscale photos at least 0.020,
measured at 100 dpi only. Re-run the measurement before moving a number. The test lives in `fig_is_line_art` (`fig_stats` gives
the two shares), so #126 can use the same function. The thresholds are constants, not options.

Colour limit 1 %, not 2 %: PDFable's own renderer (hayro) measures less colour than pdftoppm. On the 13 files 2 % dropped the
pale-blue vacuum cleaner on Uge 38 p19 (2.4 % in pdftoppm); 1 % keeps it and gives #123's 19 dropped for Uge 38. The price is one
extra box on Haase p2 (a black-and-white skull drawing with a thin blue line from the box above, 1-2 % in hayro) that becomes a
JPEG: +6 KB, nothing lost. Both boxes sit in the same 1-2 % band, so no limit in between separates them. Raising the limit
drops more boxes (3 % also dropped a coffee machine and keys on Uge 38 p19).

## MinerU reads the 1-bit output; PDFable cuts the colour itself (#126)

Two runs with the **same** flags on the original:

```
pdfable --rotate --crop --split auto --deskew original.pdf out.1bit.pdf                      # 1: upload this to MinerU
pdfable --rotate --crop --split auto --deskew --mineru layout.json original.pdf out.pdf      # 2: text layer + colour figures
```

Run 2 makes the same output pages as run 1, so MinerU's boxes (pt, top-left) fit them directly: no mapping (#121). The page
count and page size checks are against output pages, as for the text layer. A layout from other flags fails those checks
and gives neither text nor figures. Upload: Allan Poulsen 2 602 344 B instead of 48 860 813 B for the colour copy (#123).

- **Where the colour comes from:** pass B renders the input page in colour (`colour_planes`) and cuts, straightens and crops
  it exactly like the 1-bit slot, then `place_rgb` puts it where `compose` puts the slot. Same code as the #82 colour copy,
  scaled to the figure dpi: `JPEG_DPI` for the JPEG and `FIG_TEST_DPI` for the tests. Only slots whose output page has
  MinerU figures are rendered (the boxes are read before pass B). Rounding: at most one 150 dpi pixel (0.5 pt).
- **Growing the box:** on the 1-bit page MinerU can return a box smaller than the picture (Allan Poulsen p13 lost its red
  banner, p10 stopped 28 pt short, #123). Each side moves out by `FIG_GROW_STEP_PT` (2 pt) while more than `FIG_GROW_MIN`
  (10 %) of the strip just outside is colour or flat mid-tone (the two pixel tests of #124, `fig_counts`), at most
  `FIG_GROW_MAX` (100 %) of the box's size per side, never past the page. Paper and black-on-white text are neither, so a
  box beside a text column stays put. A side that reaches the limit with picture still beyond it ran into a
  coloured panel or page tint, not a picture's edge, and goes back to MinerU's edge (first measurement: Allan p37's orange
  panel was cut to an L with its text doubled at the JPEG's edge; Læremidler p1's small KLIM logo became a big pale-green
  field over a text line). The limit was 50 % first; that cut Gyldendal's subject tiles through their label, because
  MinerU boxes only the illustration and the tile's bottom lies 29-40 pt below a 46-69 pt box. A side that did not move
  keeps MinerU's padded edge. A side that grew more than 5 strips (10 pt) with a median picture share under 20 % went
  through haze or a tinted edge and goes back too. Measured on 176 grown sides (Allan with flags; JEPPE, Produktiv læring,
  Haase, Gyldendal, Kopierne, Fought, copy.pdf, Ingemann without): 124 good, 27 bad, 25 unsure by eye. The median rule
  stops 5 bad sides (JEPPE p2 left, p3 top, Haase p2's skull right, Ingemann p7 bottom, Kopierne p9 handle right) and no
  good one; no single share threshold separates the rest (the leading-strip rule at 20 % keeps 91 % of good growth and
  59 % of bad).
- **Result on the final rules** (main vs this route, contact sheets by eye): better on Allan p10, p13 (banner), p37 (orange
  panel whole), Gyldendal's tiles, Kopierne's spreads, Haase p2; worse on JEPPE p2/p3 (colour haze beside the photos),
  Kopierne p9 (a grey haze square round the door handle), Produktiv læring p2 and Fought's captions. No figure lost; no
  file grew more than 10 % over main (the largest relative growth is Gyldendal, 526 912 -> 578 559 B, +9.8 %).
- **Known limits of the growth:** tinted caption panels and pale-blue fields count as picture (shares 0.77-1.00, like real
  pictures), so Fought's captions (11 bottoms) and Produktiv læring p2's blue field over the caption and gutter are grown
  into; JEPPE p2 right / p3 left haze (median 0.38-0.41) and the Kopierne p9 handle (0.56/0.57) too. Paper share, edge
  density and luminance spread in the strip were tried as extra signals; good and bad sides overlap on all three.
  A grey scan strip that runs to the page edge is grown into
  (Læremidler p65). Very dark tiles (Gyldendal Historie/Madkundskab: max-min 9-17, luminance 52-74) are neither colour
  nor flat mid-tone and do not grow.
- **What stops or completes the growth (#132):** three rules, each for one cause found behind the "bad" sides above.
  1. *The page's own picture edge.* A box that grew, but overlaps a picture the input PDF places by IoU >= 0.85
     (`FIG_SAME_IOU`), takes that picture's edge. JEPPE p2/p3: the haze is a decorative image behind the photos. JEPPE
     0.95-0.98, every other judged box at most 0.22. Only when the output page is the input page (no turn, crop, split or
     deskew); boxes that did not grow are left alone.
  2. *Dark caption.* Growth into an `image_caption`/`chart_caption` with dark letters puts the whole box back to MinerU's:
     the letters are sharp in 1-bit. Not for footnotes: MinerU calls the labels inside Gyldendal's tiles and Kopierne p11's
     text `image_footnote`; stopping there would undo 10 good sides (8 + 2).
  3. *Light caption.* Letters at least 60 levels lighter than their ground (`FIG_LIGHT_TEXT`) are gone in 1-bit: Fought's
     captions are white on grey-mauve, and p6 and p16 have 0 % black pixels there. The "bad" growth was what kept them, so
     the box takes in the whole caption and boxes sharing one caption become one figure.
  Unchanged on purpose: Kopierne p9's handle (the grey is the drawing's own door, not haze), Haase p2's skull, Ingemann p7.
- **Result of #132** (27 MinerU files, main d8ce4c5 vs this, `tests/figure-boxes.py`): 22 files byte-identical, among
  them Gyldendal, Kopierne, Haase and both Allan layouts; no figure lost. Changed: JEPPE p2/p3 haze gone (1 237 465 ->
  1 222 583 B; the 1-bit page's black specks from the same background image now show), Produktiv læring p2 blue field gone
  (1 835 823 -> 1 827 662 B), Fought p6/p13/p20 one whole panel each (35 -> 31 figures, by joining; 3 440 874 -> 3 405 222 B),
  Læremidler p175 a diagram no longer grows over its neighbour (11 971 891 -> 11 943 775 B), Fælles mål p31 loses the grey
  ground behind the name over a portrait, the name stays in 1-bit (11 191 140 -> 11 190 450 B). Allan with the geometry flags:
  16 figures, none changed, measured on 2d26575 because its layout no longer fits main's page size since #152 (583x736 pt
  against 523x724), so a new MinerU run is needed to use it on main.
- **Line art:** `fig_is_line_art` on the grown box, cut from the `FIG_TEST_DPI` colour page. Without geometry flags that page
  is the same hayro render #124 measured (a zero-angle straighten is an exact shift); with `--deskew` it is bilinearly
  straightened, which the 13-file measurement above did not cover.
- `--colour-copy` is unchanged and still works as input (no flags, page i = page i), but is no longer needed.

