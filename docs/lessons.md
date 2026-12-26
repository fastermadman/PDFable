# What we tried, what works, what doesn't

Living log of the `--rotate/--crop/--split/--deskew` pipeline in `pdfable.sh`. It records
**measured** results only; anything guessed is marked *(unverified)*. Real scans are copyrighted and
stay in the git-ignored `tests/real/`; findings about them are written down here instead.

Reference scans (local only) and the results `tests/real.sh` expects:

| File | What it is | Expected |
|---|---|---|
| `skewed` | skewed double pages, 23 pp, 16 MB (the "Otzen" scan in #3) | 23 → 46 pp, ~5 min |
| `sidste side helt til margin` | borders, blank facing page, 8 pp, 4.8 MB (the "Lundager" scan in #3) | 8 → 16 pp |
| `flerspaltet på nær første side` | multi-column article, must never be split | 9 → 9 pp |
| `ryg-side` | one spread, text right up to the spine, page numbers 26/27 | 1 → 2 pp |
| `ren-side`, `ren pdf` | clean, should be (nearly) a no-op | `ren pdf`: not smaller, no file written, counts as ok |

(The Otzen/Lundager ↔ file-name mapping is inferred from page counts and sizes in #3.)

## Status at a glance

| Area | State |
|---|---|
| Rotate (Tesseract OSD), split, deskew | Works on the real scans: skewed 23 → 46 pp, sidste side 8 → 16 pp, no false splits; multi-column and clean files behave (#3) |
| Crop: text block, no scanner borders, uniform page size | Works (#7) |
| Page numbers survive crop | Works on all six real scans (#19/#21) |
| Thin stray stripes no longer widen the crop | Works on `skewed` (#23/#24) |
| Newer ImageMagick | Works since #22 (before: silently wrong) |
| Wide dark bands / striped edge (`sidste side …`) | Works (#23): bands gone on the contact sheet, page numbers kept |
| Thin strokes lose ink at the hard 60 % threshold | Works (#20): hysteresis, 60 % + weak pixels up to 75 % next to a seed < 45 % |
| Orientation without Tesseract (Rust spike) | Works on the local suite: 186/188 turned pages, output identical to Tesseract, 11x faster per page; only Latin text and synthetic 90/180 tested (#30); **turns 12 of 77 upright photographed/colour pages** (#43, fix in #45) |
| Mixed output (colour only where needed) | Decided in #38: whole colour pages chosen by page list; automatic region detection not worth it on this material (docs/rust-port.md section 5) |
| Speed | **Slow**: ~5 min for 23 pp on an M-series Mac (#8/#9, the reason for the Rust port) |

## Problems, causes, fixes

### 1. `-trim` keeps dark scanner borders (#7)
Symptom: crop kept the black border. Cause: `-trim` treats any non-background pixel as content.
Fix: threshold to an ink map, take per-row/column ink density; rows/columns that are nearly empty
(< `CROP_MIN_DENSITY` 3 %) or near-solid (> `CROP_MAX_DENSITY` 55 %) don't count; ignore the outer
1.5 %. **Works.** Side effect by design: every page is centred on one canvas the size of the largest
text block, so a single bad page can enlarge all pages.

### 2. Gutter found on only 1 of 8 spreads (#7)
Causes, both measured on `sidste side …`: (a) a dark border along the top made every column count
as ink, so no gap was found; (b) a blank facing page was read as a ~15 % wide "gutter" and skewed the
document-median fallback. Fixes: shave the top/bottom 3 % before profiling; a gutter wider than
`GUTTER_TRUST_FRAC` (8 %) is a blank page, not a spine. **Works.**

### 3. Text touching the spine: no ink-free gap (#3/#17)
Fallback: deepest dip of the smoothed column-ink profile, accepted only if below
`GUTTER_VALLEY_RATIO` (0.5) of the density on both sides, and only reached when the strict search
finds nothing. Measured: `ryg-side` (text to the spine) went from "looks double, no confident gutter, left
unsplit" to 1 → 2 pages, cut checked visually; the other real scans are unaffected (#3, closing comment).
Ideas not yet tried for this case are in "Ideas from #8" below.

### 4. Page numbers cut off (#19/#21)
Cause: a page-number line is a few digits, density far below the 3 % speck filter, so the crop ended
above it (same risk for running heads, footnote markers). Fix: keep the speck filter for finding the
block, then extend the box to rows/columns with density ≥ `CROP_NEAR_DENSITY` (0.4 %) within
`CROP_NEAR_FRAC` (8 % of the page) of it. Verified by eye on `ryg-side` (26, 27), `ren-side` (427) and on
`skewed`/`sidste side …` against the old code side by side (numbers missing before, present after).
The two constants come from the issue's suggestion and these scans, not from a corpus.
**Known risk:** a stripe within 8 % of the text is also admitted by this extension.

### 5. Different results in different ImageMagick versions (#22)
Found by CI (7.1.2-31, Linux) versus the Mac (7.1.2-24): `-compose Divide_Dst` gave the *blurred*
image instead of original ÷ blur, so thin ink vanished before thresholding. Measured on CI:
pixel 0.15 → 0.91 with `Divide_Dst`, 0.16 with `Divide_Src`. Fix: probe once at start which of the two
gives 0.25 / 0.5 = 0.5. Dense blocks still looked fine on the broken version, which is why the
big-block smoke test never noticed. **Lesson:** an image-op pipeline can be silently wrong on another
library version; the Rust port should not depend on a library's compose semantics (see below).

### 6. Thin dark stripe drags the crop to the page edge (#23/#24)
Cause (measured on `skewed` page 60 of the output): one column at x=59 with 5 % density (above the
speck filter) made the box start at x=10 although the text starts at x=593, so the scanner-edge bar
stayed in the output. Fix: content must be a *run* at least `CROP_MIN_RUN` (0.5 % of the page) wide,
merging gaps up to `CROP_RUN_GAP` (0.3 %); thinner runs are ignored, fall back to the old behaviour
if no run is wide enough. **Works** on `skewed` (bars on output pages 21/27 gone).
**Not fixed:** `sidste side …` still has dark bands at the top of a few pages and a striped left edge;
these are wide, so the run rule does not touch them (open in #23).

### 6b. Wide dark bands (#23)
Rule: a wide run lying entirely within the outer `CROP_BAND_FRAC` (10 %) of the page and cut off from the next run
by a gap is a scanner band and is dropped; sparse-ink extension and padding may not grow back into it. Columns are
now profiled *inside the row range* (rows first, densities scaled by ht/H so `CROP_MAX_DENSITY` keeps its meaning),
otherwise the band's columns widened the box. Lessons: (1) the flatten (divide by blur) removes the *interior* of a
big dark band, only a fringe survives as ink, so "starts at the edge" tests fail: test that the run lies *inside* the
edge zone; (2) the near-extension and the pad silently re-admitted the band, both needed a limit; (3) shell state does
not persist between tool calls, export the tunables when testing `content_box` by hand.
Effect on `sidste side …`: canvas 485x591 -> 389x581 pt (bands no longer enlarge it), page numbers kept. Also
changed sizes slightly on `skewed`, `ryg-side`, `flerspaltet`, `ren-side` (checked by eye, page numbers present).
**Known risk:** a running head lying alone in the top 10 % behind a gap is dropped like a band.

### 6c. Thin strokes: hysteresis instead of a higher threshold (#20)
A/B on `skewed` p5 (300 dpi, after flatten): black fraction / G4 size at 60 % 7.1 % / 89.4 kB, 70 % 7.9 %, 75 % 8.3 % /
89.7 kB; `-level`/sigmoidal ≈ 60 %; `-lat` 8.9 % / 91.5 kB (+2 %, noisier); render 600 dpi → 300 → t60 6.9 %. On a clean
page 60/70/75 look the same; on thin scans 75 closes broken serifs and dots best.
A higher *global* threshold fails the facts, because the scanner-edge fringe sits near 60-65 % grey: at 70 the `dark-band`
synth case and `skewed` p1 get ink at the box edge, at 65 `sidste side …` p11/12 get a dark line along the bottom.
Plain hysteresis with seeds at 60 % also failed: the fringe has a few pixels just under 60 that act as seeds.
**What works:** ink = darker than 60 % (unchanged) **plus** pixels up to `WEAK_THRESH` (75 %) that lie within
`HYST_RADIUS` (2 px) of a *seed* darker than `SEED_THRESH` (45 %). Black fraction on `skewed` p5 8.2 %, size 89.3 kB (no
growth); synth all PASS, `skewed`/`ryg-side`/`ren-side`/`flerspaltet` facts unchanged; `sidste side …` p9 (top, 40→18 ‰) and
p11 (left/right edge) get faint dotted marks in the margin, viewed and judged harmless: text is clearly better, no bands.
Facts of `sidste side …` re-recorded. Env `WEAK_THRESH`/`HYST_RADIUS`/`SEED_THRESH` tune it; `WEAK_THRESH<=THRESH` turns it off.
Port note: implement as a per-pixel rule (dark < 0.60, or dark < 0.75 and a pixel < 0.45 within 2 px), not via a morphology call.

### 7. A yardstick that says more than "ok" (#27)
`tests/measure.sh file.pdf` prints per output page: size in pt, the ink bounding box in per-mille of the
page, and whether there is ink in the bottom 12 % (footer/page number). Two consumers:
- `tests/real.sh` compares that against `tests/real/<name>.facts` (git-ignored): size exact, box ±20 ‰
  (`FACT_TOL`), footer flag equal, page count equal. `--record` writes them (do it only after looking at
  `out/`), `ONLY=<name>` runs one scan, `BIN=<script>` runs another implementation. A changed fact fails:
  flipping the footer flag of `ryg-side` page 1 gave `FAIL facts differ: page 1: footer ink 1 (expected 0)`.
- `tests/synth.sh` builds fixtures from rectangles/speckle (no fonts), runs `BIN` (default `pdfable.sh`),
  measures, prints one row per case: PASS / FAIL / KNOWN-FAIL / XPASS (XPASS fails the run so a fixed
  defect gets moved out of the known list). It runs in CI after `smoke.sh`.

Measured (each case shown to fail on pre-fix code, same fixtures):

| Case | Pre-fix code | Result there | Current `main` |
|---|---|---|---|
| `pagenumber` (#19) | `7fa02c2` | FAIL (Mac and CI) | PASS |
| `stripe` (#23) | `0d2b7a7` | FAIL (Mac and CI) | PASS |
| `flatten` (#22) | `7fa02c2`, ImageMagick 7.1.2-31 (CI) | FAIL, output page blank | PASS |
| `flatten` (#22) | `7fa02c2`, ImageMagick 7.1.2-24 (Mac) | passes (the bug does not exist there) | PASS |
| `dark-band` (#23) | any before the fix | KNOWN-FAIL: ink box touches the top edge | PASS |

Durations: `synth.sh` ~84 s on CI (ubuntu; `smoke.sh` 54 s there), ~81 s on the Mac (`smoke.sh` 46 s). The
real-scan run took 4 min 49 s on the Mac when compared against the facts (`skewed` 151 s; all six pass, so the facts are reproducible), 10.5 min the first time while other jobs ran.
The real scans' recorded facts confirm the known defect: `sidste side …` pages 7, 8, 11 and 12 have an ink box
touching the top edge (11 also full width) (the dark bands, #23), and page 1 is blank (the blank facing page).
Pitfalls found: the pre-fix `7fa02c2` on ImageMagick -31 also "passes" `stripe`/`dark-band` because its
flatten is broken (blank page), so read a pre-fix row only for the case it is meant to prove; `-format '%w %h'`
without `\n` makes `read` fail under `set -e`; `magick … -format %@` warns on an all-white page.

### 8. Porting the crop/gutter rules to Rust (#29)
Details and numbers: `docs/rust-port.md` section 2. What generalises:
- The rules have **cliffs**: densities come in 1/255 steps and are compared with 0.004 and 0.03, plus the 8 % near-window,
  the 10 % band zone and "widest ink-free run". A blur that is 1–9 % off at a dark edge, or another renderer's
  anti-aliasing, tips them: 70–90 px crop edges, a lost page number, a gutter 100+ px away. A re-implementation must
  match the Gaussian closely *including the edge semantics* (repeat the edge pixel), not only on average.
- The bash `median()` truncates the gutter fraction to 0 for an even count, so `skewed` was output at the spread width
  (#40). `skewed.facts` recorded it; nobody noticed because every page was still "ok" and looked centred.
- Analysis at 150/100 dpi breaks the rules above (page numbers lost on `ryg-side`) and buys nothing once the blur is fast.
- A dithered 1-bit page must be smoothed when it is resampled (as poppler does), but only for the output image: measured on
  the smoothed copy, `sidste` p4 lost its page numbers to the band rule.
- Deskew first does not work for books: on `skewed` 11 of 23 spreads have halves skewed > 0.5° apart, mostly opposite.

### 9. Orientation without Tesseract (#30)
Details and numbers: `docs/rust-port.md` section 3. What generalises:
- Axis (portrait/landscape text) from row vs column profile sharpness only works at **coarse resolution** (1/8 of 300 dpi):
  at 100 dpi glyph stems make columns look as "sharp" as lines. Tile size must match the line pitch at that resolution.
- Compare rows and columns on equal-sized tiles; strips or whole-page profiles are biased by noise (short strips) or smeared by skew (spreads).
- Direction: "baselines are crisper than x-height tops" worked on scans and was inverted on rendered vector text, so it measured
  the scanner, not the letters. Ascender vs descender ink per line worked on all five documents. A signal that works on one kind
  of source only is a coincidence until a second kind confirms it.
- A test set made by rotating pages with `rot90` and Tesseract-as-truth overstates accuracy (no real 90/180 scans, and Tesseract scores 100 % by construction).

### 10. Measuring for mixed output (#43)
Details and numbers: `docs/rust-port.md` section 4 (seven new scans with photos, diagrams, coloured text; findings in words and numbers only). What generalises:
- **A detector validated on five documents fails on new material.** The own orientation detector (#30, 186/188 on the old suite) turned 12 of 77 upright pages
  (photographed books with dark surrounds, picture and colour pages); Tesseract turned none. Its output also changed the split count on two files. Re-measure a heuristic on every new kind of source before it is
  a baseline for something else.
- **Split a signal by source before believing its separation.** Chroma is exactly 0 on 1-bit and grey pages (25 of 77 here), so "text-only pages" from those files make any colour signal look perfect;
  component statistics change with the page encoding (JPEG noise makes tiny components). Report the RGB-only numbers next to the pooled ones. The scanner surround (dark table, a lamp glow) is not content and
  lands in the "rest" class unless the eval works inside the crop box.
- **Labels of soft classes need a written convention.** `diagram` vs `picture` (comic, map, engraving) and `coloured-text` (a typographic style on every page vs a coloured box) are judgement calls; flag them at
  labelling time (19 of 77 pages) instead of hiding them, and drop tiles that straddle a box edge instead of guessing their class.
- **Do not compare a viewer's render with the source when measuring codec loss.** Page geometry and resampling swamped it (17–30 dB for a lossless PNG); use the same viewer's render of the lossless variant as reference. And set the image
  size explicitly when embedding (`img2pdf --imgsize 300dpi`): otherwise each format gets a different page size.
- **ImageMagick 7.1.2 `compare -metric SSIM` prints 598…2300, not an SSIM;** the parenthesised value is (1 − SSIM)/2 (checked against an own implementation). Check a metric on a known pair before tabulating it.
- **`MODE=images` can be bigger than the input** (a scan that is already a moderate JPEG: 1.47×); bash then reports "Not smaller" and writes nothing, so a baseline needs a scratch copy without that test to get the number.
- `magick montage -label` gives nothing without a default font in this environment; pass `-font <file>`. Headless Chrome cannot screenshot a PDF here.

### 11. Deciding on mixed output (#38)
Details and numbers: `docs/rust-port.md` section 5. What generalises:
- **A good AUC is not a usable operating point.** Tile colour separates pictures from text at AUC 0.97, yet every cut that keeps
  all pictures flags half the text tiles, and every cut with few false alarms loses a third of the pictures. When one error kind is
  expensive, score the cut you would ship (recall-first, held-out file) and count the damage in the unit that matters (regions lost,
  bytes added), not the AUC.
- **Tile recall is the wrong target when labels are boxes.** A box around a diagram or cover contains white paper; forcing 99 % of its
  tiles to be caught drags the cut down to paper level. Grouping flagged tiles into bounding boxes fills such holes; score region coverage.
- **Price the perfect detector before building a detector.** Region layers with *perfect* regions were only 5 % smaller than whole
  colour pages with *perfect* page choice on this material; that made the region detector (and MRC) not worth building, whatever its accuracy.
- **Re-check the baseline a new mode is compared against.** The images baseline carried the bash median bug (#40) on two of seven
  files (spread-wide canvas; the output was 8 % and 16 % too large). A known bug in the reference tool quietly flatters whatever is compared with it.
- **The pipeline's own geometry can cut the thing a new mode is meant to keep:** the pass-A crop box drops 17–45 % of 8 of 46
  picture/cover/diagram regions. Check the interaction before tuning the new feature.
- Unicode file names from macOS are NFD; a TSV written by Rust or typed by hand may be NFC. Normalise before joining on names.

### 12. Photographed spreads on a dark table (#46)
Details: `docs/rust-port.md` section 6. Flattening turns a dark table white, so the gap between the book edge and the
page becomes an ink-free run next to the page. Relative to the whole photo, that gap can lie inside the gutter's 20–80 %
window and win. Fix: take the window from the text box's columns, but keep widths relative to the page (a box-relative
width limit turned a blank facing page into a bad valley cut). One wrong trusted gutter also became the document median
for every other spread, so a single bad page can split a whole document wrong. Per-column numbers on one failing page
found the cause at once. The #45 idea ("darker than text is not text") did not apply, because the table is no longer dark after flattening.

## Things that did not work or were misleading

- `real.sh` says "ok" while the output is wrong. It only checks that a file is written, all pages have
  one size and the page count. Whether the numbers/text survive must be **looked at**: contact sheet
  (`pdftoppm -r 30` + `magick montage`), or old-vs-new side by side on the same input page.
- A page run alone can behave differently from the same page in a full run: the document-median gutter
  fallback, the median single-page crop box and the uniform canvas only exist in a full run. The
  `skewed` bar on output page 27 did not reproduce on a single page; a 5-page run around it did.
- Pure-black test pixels + newer ImageMagick: use dark gray in synthetic fixtures. (This was a wrong
  first guess for #22 and did not fix it; the real cause is the compose swap above. The gray is kept
  because it is closer to real ink.)
- CI has no fonts: `magick … -annotate` fails there. Draw rectangles instead.
- Comparing two 1-bit PDFs via `pdftoppm -mono` reports 0.5–2.4 % differing pixels even when the embedded
  bitmaps are identical. Compare `pdfimages` output instead (#28).
- A 1-bit (CCITT) scan page that is a few px off the target size looks different after poppler's downsampling
  (dither smeared to grey) than when mapped 1:1 (dither kept). Same text, +28 % G4 size on the two such pages
  in `sidste side …` (docs/rust-port.md, #28). Solved in #29 (see 8).
- `pdfinfo` `Page size: W x H pts`: awk fields are `$3` = width, `$5` = height (twice wrong in smoke tests).
- A regression test must be shown to **fail without the fix**; two of ours passed vacuously first.
- Don't run `real.sh` and `smoke.sh` at once, and don't `git stash` the script while a run uses it.

## Open defects and decisions

- **Canvas = largest text block.** One stray mark can enlarge every page. Idea: a percentile instead of
  the max, with clipping guarded so text is never cut (#3 handover). Any widening of the crop (as in #19)
  must keep this in mind.
- **Small black marks / a thin vertical bar** on some `skewed` pages (#3): the thin bar is addressed by #24;
  small isolated marks were not re-checked separately.
- **Fixtures.** Three archive.org candidates (`sim_solicitors-journal_1866-09-08_10`,
  `sim_unitarian-register…_1842-10-01_21_40`, `pappenheimersnov00asht_1`) were checked by cover thumbnail
  and are single portrait pages, not spreads: useless for split tests. Still needed: real *spread*
  scans with clear rights (`licenseurl`/CC0/public domain); 2–4 page excerpts could then live in the repo.
- **A real scan is in git history.** `tests/real/lundager.pdf` was committed by accident in #11 and removed
  in #12, but stays in history. The repo is public; decision so far: accepted. `tests/real/` is git-ignored.
- **Synthetic fixture suite.** An old deleted branch (`claude/practical-heisenberg-o8cfcu`, last commit
  `b3bd6ac`, reachable by SHA only for a while) had `tests/generate_fixtures.py` + runner. Too heavy for
  the bash CI (#11, #14) but a good parity suite for the port: run bash and Rust on the same generated
  fixtures and compare (#9).
- **Original design choices (#1).** Order matters: rotate → crop → split → deskew → flatten/threshold. The
  first idea (crop symmetric around the gutter, then cut at 50 %) was replaced by cropping to the real
  content bounds and splitting at the detected gutter (#2). Multi-column pages are never split by default.
  `--ocr` (hidden text layer) is out on purpose: it does not help the markdown-extraction pipeline, only
  reading the PDF itself.
- **One median box for all single pages cut text off (#148).** Pass A's box is only a pre-crop: text it cuts is gone for good
  (deskew and `keep_box` come after). Pages scanned alternately left/right on the glass (Behrendt) lost a quarter of each line
  (3911 of 4640 words). `plan()` now crops each single page to its own box, unless that is narrower than 70 % of the median
  box (a near-empty page, Kirk p2/12/14): then the median. Behrendt 4582 words; no file has more pages with lost text.
  Cost: bigger pages and files (Behrendt +19 %, Ubbesen +11.8 %). ScanTailor, unpaper and Leptonica also pick a box per page.
- **Horizontal scanner-edge stripes (#153).** With a box per page the stripe along the bottom or top stays (Behrendt: the book's own
  bottom edge as a dotted black stripe, p3, 7, 10, 19, 23) and the widest page sets the file's page size. `clear_edge_bands` now also runs
  on the transposed ink map: a thin piece over 60 % of the extent in the outer 35 % is whitened, but in the horizontal case only when
  (almost) no other ink lies beyond it. The zone cannot be narrow: the book edge sits far inside the scan frame. The first version
  without the "nothing beyond" rule erased the music staves on Stemmen sang p11 (a staff is a thin piece as long as the text block).
  Numbers in the PR. A ruled table with nothing below it would still lose its last rule (not seen).

- **Broken margin lines (#165).** The thin scanner-edge line is often many pieces, each under the 60 % span. `clear_broken_lines`
  chains thin vertical pieces and runs last, on the kept ink: run before `keep_box`, removing the line shrank the text block and a
  chapter number in the margin was dropped. Vertical only: turned a quarter, words chain into "lines" and text was erased.
  White paper is required on the inner side (a picture's dark border). Still left: lines whose chained pieces span too little.

## Ideas to test (from #8, unverified: from web search/descriptions, not source-read)

1. **Spine-shadow signal.** Scan Tailor Advanced reportedly combines text evidence with a separate
   spine-darkness search; we only use ink columns of a background-flattened page, and flattening divides
   the shadow away. A per-column mean grey level *before* flattening is a cheap second signal
   (relevant for `ryg-side`).
2. **Order of operations.** OCRmyPDF: rotate → remove background → deskew → clean. We find the gutter
   before deskew, so a skewed spine smears the column profile. Test: deskew (or estimate the angle) first.
   **Tested in #29 (Rust): no gain**, halves of a spread are skewed differently; see 8 above.
3. **Binarise first?** Hypothesis: smaller/faster to profile, but thresholding may erase the shadow or turn
   it into a solid band that reads as ink. Measure the shadow on grey first, then A/B.
4. **Rust candidates to spike:** `lopdf` (read/write, no render), `hayro` (pure-Rust render),
   `pdfium-render` (needs Pdfium), `ocr`/`ocrcer` crates (claim deskew, Sauvola, auto-rotate, columns).
   No Rust project found doing spread + border + spine in one tool.
5. **Reading list (prior art is GPL: learn the ideas, do not copy code unless our licence allows):**
   Scan Tailor Advanced (`filters/page_split/PageLayoutEstimator.cpp`, spine-darkness search, content-box
   finder), unpaper (border/black-edge detection, deskew), OCRmyPDF (step order).
6. #19 (page numbers), #20 (thresholding) and #23 (dark edges) should be regression cases for the port.

## Working tips

- `shellcheck` is not installed locally (`brew install shellcheck`); CI runs it.
- macOS `sed -i` needs a backup argument; use python for scripted edits.
- `tests/real.sh` takes ~8–10 min in total (`skewed` is the slow one).

## Not tried yet

- #20: contrast stretch / adaptive threshold / render-high-then-downsample before binarising.
- `--columns` (multi-column reading order) and `--ocr` (hidden text layer): deferred on purpose.
- A corpus beyond six scans; all constants are tuned on these.

## Notes for the Rust port (#8/#9)

- Golden fixtures: the six local scans (`.facts` files) plus `tests/synth.sh`; plug the binary in with `BIN=`. Compare page counts, page size and
  the *per-axis content boxes*, not just "no crash".
- Re-implement the flatten (divide by a blurred copy) explicitly; do not inherit a library's compose enum.
- Port the density/run/near-extension logic as written above; the constants are the tuning state.
- Speed target: the bash version needs ~5 min for 23 pp at 300 dpi.

### Could the Rust CLI also run on Windows?
Very likely yes, with caveats; none of this has been spiked yet *(unverified)*:
- Rust itself, and pure-Rust crates for imaging/PDF writing/CCITT (`image`, `imageproc`, `lopdf`/`pdf-writer`,
  `fax`), build on Windows unchanged. This is the biggest gain over the bash script, which needs
  bash, ImageMagick, poppler and BSD-vs-GNU tool behaviour.
- Rendering pages that are not a single embedded image needs pdfium (`pdfium-render`) or `hayro`; pdfium
  means shipping `pdfium.dll` next to the exe.
- `--rotate` uses Tesseract OSD; on Windows Tesseract is a separate install, so keep it optional (as on
  macOS) or replace it with an own orientation heuristic (done in the spike, #30).
- The droplet (`PDFable.app`, AppleScript) is macOS only. Windows needs its own front end: drag-and-drop
  onto the `.exe`, a shortcut, or a small GUI.
- CI: add a `windows-latest` job running `smoke` for the Rust binary; keep bash-specific tests out of it.
