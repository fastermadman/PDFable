#!/usr/bin/env python3
"""#132: which colour figures differ between two outputs of `pdfable --mineru`, read from where the PDFs place them.
Usage: tests/figure-boxes.py [--sheet DIR] BASE.pdf NEW.pdf     (needs pdfplumber; --sheet also pdftocairo and Pillow)
Prints one line per changed figure (pt, x0 y0 x1 y1), joined figures, and LOST for a base figure with no counterpart in NEW.
Exit 1 if any is LOST. --sheet writes base | new side by side for every changed page."""
import subprocess, sys
import pdfplumber

args = sys.argv[1:]
sheet = args.pop(1) if args[0] == "--sheet" else None
base, new = args[-2:]


def figs(page):
    a = page.width * page.height
    r = [(i["x0"], i["top"], i["x1"], i["bottom"]) for i in page.images if i["srcsize"] and i["colorspace"] and i["bits"] == 8]
    return sorted(tuple(round(v, 1) for v in b) for b in r if (b[2] - b[0]) * (b[3] - b[1]) < 0.999 * a or len(r) > 1)


def inside(a, b):  # share of a covered by b
    i = max(0, min(a[2], b[2]) - max(a[0], b[0])) * max(0, min(a[3], b[3]) - max(a[1], b[1]))
    return i / max((a[2] - a[0]) * (a[3] - a[1]), 1e-6)


lost, total, changed = 0, [0, 0], []
with pdfplumber.open(base) as pb, pdfplumber.open(new) as pn:
    assert len(pb.pages) == len(pn.pages), "page counts differ"
    for n, (x, y) in enumerate(zip(pb.pages, pn.pages), 1):
        b, m = figs(x), figs(y)
        total[0] += len(b)
        total[1] += len(m)
        if b == m:
            continue
        changed.append(n)
        for f in b:
            if f in m:
                continue
            best = max(m, key=lambda g: inside(f, g) + inside(g, f), default=None)
            if best is None or inside(f, best) < 0.2:
                lost += 1
                print(f"p{n} LOST {f}")
            else:
                d = [round(w - v, 1) for v, w in zip(f, best)]
                share = sum(inside(g, best) > 0.9 for g in b)
                print(f"p{n} {f} -> {best} moved {d}{f' joined {share}' if share > 1 else ''}")
print(f"figures {total[0]} -> {total[1]}, changed pages {changed}, lost {lost}")
if sheet:
    import os
    from PIL import Image
    os.makedirs(sheet, exist_ok=True)
    for n in changed:
        ims = []
        for k, f in enumerate((base, new)):
            out = f"{sheet}/_{os.getpid()}_{k}"
            subprocess.run(["pdftocairo", "-png", "-r", "80", "-f", str(n), "-l", str(n), "-singlefile", f, out], check=True)
            ims.append(Image.open(out + ".png").convert("RGB"))
            os.remove(out + ".png")
        s = Image.new("RGB", (ims[0].width * 2 + 10, ims[0].height), "red")
        s.paste(ims[0], (0, 0))
        s.paste(ims[1], (ims[0].width + 10, 0))
        s.save(f"{sheet}/{os.path.basename(new)[:-4]}-p{n}.png")
sys.exit(lost > 0)
