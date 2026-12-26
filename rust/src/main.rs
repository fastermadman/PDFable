// PDFable Rust spike (#28 PDF I/O, #29 image ops): PDF in (embedded page image or render) -> rotate/crop/split/
// deskew -> 1-bit -> CCITT G4 PDF out. Same CLI as pdfable.sh (text mode):
//   pdfable [--rotate] [--crop] [--split auto|off|N%] [--deskew] [--colour-pages LIST|all|none] input.pdf [output.pdf] [threshold%=60] [dpi=300]
// MODE=images (as pdfable.sh) = --colour-pages all: every page colour JPEG, default output <input>.shrunk.pdf.
// PROGRESS_FILE=<path>: one line per finished page is appended (droplet). --page-count input.pdf prints the page count.
// --progress FILE|- (#141) writes progress and results as JSON lines (docs/progress.md, src/progress.rs).
// --text input.pdf (#134, experiment) prints Markdown from the PDF's own text layer, with ItsWiz's page markers; a report per page
// goes to stderr (src/text.rs).
// --classify input.pdf prints one letter per page, D (digital: visible text) or S (scan), for the caller to decide (#281).
// PDFABLE_TIMING=1 prints per-page geometry and stage times (ms) to stderr; PDFABLE_RENDER=1 always renders.
// A/B knobs for the pipeline-order questions of #29 (docs/rust-port.md section 2):
//   PDFABLE_ADPI=<dpi>      analysis (crop/gutter) resolution, default = dpi (150 flips crop decisions, section 2)
//   PDFABLE_SLOTFLAT=1      flatten each slot after crop/deskew like bash, instead of once on the full page
//   PDFABLE_DESKEW_FIRST=1  estimate the skew on the whole page and straighten it before measuring crop/gutter
//   PDFABLE_INKGUTTER=1     gutter profile from the 60 % ink map instead of the lenient grey level (threshold once)
//   PDFABLE_KEEP_D=<n>      (#55, #60) with --crop, each slot keeps the text block and the components near it (keep_box:
//                           "near" = n letter heights, default 4), is cropped to them and centred / top-aligned with
//                           the others on one canvas (compose; docs/rust-port.md section 8)
//   PDFABLE_WHITENED=1      (#63) with --crop, keep_box prints one TSV row per whitened component to stderr ("whitened" page slot
//                           x0 y0 x1 y1 pixels letters outside reason slot_h); tests/whitened.py filters it. Off: no change.
//                           (#84) plus one "reached" row per page number added from beyond the slot (page slot x0 y0 x1 y1
//                           pieces height_in_letters); (#87) one "line" row per clipped text line restored (page slot x0 y0 x1 y1
//                           class white_rows_in_letters cut), class = body | heading | headfoot.
//   PDFABLE_OSD=tesseract   orientation by Tesseract OSD (as bash) instead of the own detector (#30); --osd-eval prints its accuracy
//                           (EVAL_UPRIGHT=1: the input pages are upright, no Tesseract truth; #45)
// --detect-eval a.pdf [b.pdf ...] prints candidate picture/colour signals per page and tile as TSV (#43, docs/rust-port.md section 4).
#[macro_use]
mod progress;
mod text;
use hayro::hayro_interpret::font::Glyph;
use hayro::hayro_interpret::hayro_syntax::Pdf;
use hayro::hayro_interpret::hayro_syntax::page::Page;
use hayro::hayro_interpret::{
    BlendMode, ClipPath, Context, Device, GlyphDrawMode, Image, ImageData, InterpreterCache, InterpreterSettings,
    Paint, TransformExt, PathDrawMode, SoftMask, interpret_page,
};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{RenderCache, RenderSettings, render};
use kurbo::{Affine, BezPath, Rect};
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

// Tunables, same names and values as pdfable.sh (see there and docs/lessons.md for why).
const OSD_MIN_CONFIDENCE: f32 = 1.0;
// Own orientation detector (#30): downsample factors for the axis and direction stages, tile size at the axis
// stage's resolution, minimum confidence (below it the page is left as it is).
const OSD_KA: usize = 8;
const OSD_KD: usize = 4;
const OSD_TILE: usize = 48;
const OSD_OWN_MIN_CONFIDENCE: f32 = 0.25;
const OSD_FLIP_MIN_CONFIDENCE: f32 = 0.5; // #158: a 180° disagreement with the document needs at least this
// Darkness (0..1, flattened) above which a profile value is not text: text lines peak at ~0.2-0.3 (#45).
const OSD_DARK_MAX: f64 = 0.4;
const DOUBLE_AR_MIN: f64 = 1.15;
const GUTTER_INK_THRESH: f32 = 230.0;
const GUTTER_SEARCH_LO: f64 = 0.20;
const GUTTER_SEARCH_HI: f64 = 0.80;
const GUTTER_MIN_WIDTH_FRAC: f64 = 0.006;
const GUTTER_MAX_WIDTH_FRAC: f64 = 0.22;
const GUTTER_MIN_INK_FRAC: f64 = 0.03;
const GUTTER_EDGE_SHAVE: f64 = 0.03;
const GUTTER_MIN_INK_ROWS: u32 = 2;
const GUTTER_TRUST_FRAC: f64 = 0.08;
const GUTTER_VALLEY_RATIO: f64 = 0.5;
const SPLIT_SLIVER_FRAC: f64 = 0.5; // #88: a half the spread box reaches less than this share of the other half gets its own box (skewed p1 0.25, f7 p1 0.31; next 0.61)
const GRID_ROWS: usize = 48;
// Dark edge artefact (#53): after closing pinholes, a connected piece this tall (fraction of the slot height) and this
// narrow, in the outer zone (fraction of the width). Text never makes a component that tall.
const BAND_MIN_HEIGHT_FRAC: f64 = 0.6;
const BAND_MAX_WIDTH_FRAC: f64 = 0.3;
const BAND_ZONE_FRAC: f64 = 0.35;
const BAND_CLOSE: usize = 3; // px at the output dpi
// Broken scanner-edge line (#165): pieces each at least this tall (fraction of the height; no glyph is), this narrow and
// 4x taller than wide, chained when this close sideways and lengthwise; the chain must span BAND_MIN_HEIGHT_FRAC of the
// kept box,
// cover CHAIN_COVER_FRAC and have white paper CHAIN_GAP_FRAC wide on its inner side.
const CHAIN_PIECE_FRAC: f64 = 0.04;
const CHAIN_PIECE_WIDTH_FRAC: f64 = 0.04;
const CHAIN_DX_FRAC: f64 = 0.02;
const CHAIN_DY_FRAC: f64 = 0.25;
const CHAIN_COVER_FRAC: f64 = 0.35;
const CHAIN_GAP_FRAC: f64 = 0.02;
const CROP_MIN_DENSITY: f64 = 0.03;
const CROP_MAX_DENSITY: f64 = 0.55;
const CROP_MIN_RUN: f64 = 0.005;
const CROP_RUN_GAP: f64 = 0.003;
const CROP_NEAR_DENSITY: f64 = 0.004;
const CROP_NEAR_FRAC: f64 = 0.08;
const CROP_BAND_FRAC: f64 = 0.10;
const CROP_EDGE_FRAC: f64 = 0.015;
const CROP_PAD_FRAC: f64 = 0.012;
// #91: a first/last run the band rule would drop is kept when it reads as text: not tall, and little of its ink in long horizontal segments.
const BAND_TEXT_LONG: f64 = 0.15; // #91: max share of ink in long segments (text 0.00-0.09, real bands >= 0.29)
const BAND_TEXT_SEG_MM: f64 = 3.8; // #91: min length of a "long" horizontal ink segment
const BAND_TEXT_MAX_H_MM: f64 = 5.9; // #91: max height of the kept run
const KEEP_FRAME_FILL: f64 = 0.1; // keep_box: a piece with less ink than this share of its box is a frame/edge candidate
const KEEP_ZONE_D: f64 = 12.0; // keep_box: sideways reach on the header/footer line, in letter heights
const KEEP_HEAD_D: f64 = 24.0; // keep_box: sideways reach on the block's top/bottom kept line, in letter heights (f1 p3: 18)
const KEEP_EDGE_MAX: usize = 16; // keep_box: more big pieces than this touching a cut side switch the edge rule off (cover, #66)
const KEEP_RULE_FRAC: f64 = 0.25; // keep_box: a thin piece longer than this share of the slot height is a rule (f7 p4's bar is shorter)
const KEEP_REACH_FRAC: f64 = 0.02; // #84: ring outside a slot's cut sides searched for page numbers; R and TIGHT_RIM use the same measure, max(w, h), so the ring fits in the rim
const KEEP_REACH_ISO: f64 = 3.0; // #84: a reached page number stands this many letter heights clear of other ring letters (f1 p24's clipped head: 1.2-2.5)
const KEEP_REACH_H: (f64, f64) = (1.2, 1.8); // #84: its tallest digit, in letter heights (f1 digits 1.33-1.61; head letters <= 1.05, cartoon/margin pieces >= 1.93)
const KEEP_LINE_GAP: f64 = 1.0; // #87: clipped line pieces link across this sideways gap, in letter heights (word spaces 0.52-0.64; 0.3 and 0.6 dropped words)
const KEEP_LINE_MIN: usize = 3; // #87: a restored line has at least this many letter pieces ...
const KEEP_LINE_INK: f64 = 0.8; // #87: ... carrying this share of its ink (f1 p43's speckle: 44 %)
const KEEP_LINE_DIA: f64 = 0.5; // #87: a diacritic piece is at most this tall and within this distance of the line, in letter heights
const KEEP_LINE_CLASS: (f64, f64) = (1.25, 4.0); // #87: logged class by white rows to the block: body line < 1.25 l <= heading < 4 l <= head/footer
const TIGHT_RIM: f32 = 0.03; // --crop: white rim around a slot before its box is measured (> CROP_EDGE_FRAC)
const BLUR_SIGMA: f32 = 30.0; // px at the output dpi, like bash's -blur 0x30
const COVER_BLUR_SIGMA: f32 = 1000.0; // px, a cover slot's flatten (#71): wider than f5 p1's circles, so fills stay grey
const SKEW_MAX_DEG: f32 = 10.0;
const COPY_QUALITY: u8 = 90; // #82: the colour copy (temporary, for MinerU): output dpi, q90, no chroma subsampling
const JPEG_DPI: f32 = 150.0; // #76: colour pages are rendered at this dpi (q65, 4:2:0)

struct Gray {
    w: u32,
    h: u32,
    px: Vec<u8>,
}

/// Grey image, 0 = black .. 1 = white.
#[derive(Clone)]
struct Img {
    w: usize,
    h: usize,
    px: Vec<f32>,
}

#[derive(Clone, Copy, PartialEq)]
enum Split {
    Off,
    Auto,
    Fixed(f64),
}

struct Cfg {
    rotate: bool,
    crop: bool,
    deskew: bool,
    split: Split,
    thresh: f32,
    dpi: f32,
    adpi: f32,
    slot_flat: bool,
    deskew_first: bool,
    ink_gutter: bool,
    keep_d: f64, // PDFABLE_KEEP_D: keep_box's distance in median letter heights
    whitened: bool, // PDFABLE_WHITENED=1 (#63): keep_box lists what it whitens on stderr
    timing: bool,
    tess: bool, // PDFABLE_OSD=tesseract: the old detector
    colour: Vec<(usize, Option<usize>)>, // #76 --colour-pages: input page (0-based), slot (None = all slots)
    colour_all: bool, // --colour-pages all / MODE=images: every slot a JPEG page, and the "not smaller" gate applies
    copy: Option<String>, // #82 --colour-copy FILE: a second, colour PDF with exactly the 1-bit pages' geometry
    mineru: Vec<String>, // #113 --mineru layout.json (repeatable, in page order): MinerU's text as an invisible layer
    mineru_figs: bool, // #114 --mineru-figures auto|off: auto (default) also draws MinerU's figures in colour from the input
}

/// Pass A result for one page, in output-dpi pixels (after the quarter-turn `rot`, and after straightening by
/// `angle` when deskew-first).
#[derive(Default, Clone)]
struct Meta {
    rot: u32,
    conf: f32, // own detector's confidence; 1 when not measured (forced turn, vector, no --rotate) (#52, #158)
    angle: f32,
    w: i64,
    h: i64,
    trim: Option<[i64; 4]>, // x0 y0 x1 y1
    cand: bool,
    gutter: Option<(i64, i64)>, // x, width
    vector: bool, // born-digital page (#107): its turn is the PDF's own and it is no scan of a spread
}

/// The quarter turn most confident pages agree on; no pages or a tie for first place -> 0 (#52).
fn majority_turn(rots: impl Iterator<Item = u32>) -> u32 {
    let mut n = [0usize; 4];
    rots.for_each(|r| n[(r / 90 % 4) as usize] += 1);
    let max = *n.iter().max().unwrap();
    if max == 0 || n.iter().filter(|&&c| c == max).count() > 1 { 0 } else { n.iter().position(|&c| c == max).unwrap() as u32 * 90 }
}

/// #158: a page takes the document's majority turn `q` when the own detector is unsure (#52), or says exactly the opposite
/// (q + 180) with a confidence below OSD_FLIP_MIN_CONFIDENCE (Behrendt p. 25: sparse list page + dark book edge, 0.3).
fn follows_document(rot: u32, conf: f32, q: u32) -> bool {
    conf < OSD_OWN_MIN_CONFIDENCE || (rot == (q + 180) % 360 && conf < OSD_FLIP_MIN_CONFIDENCE)
}

/// What pass B cuts from a page: nothing (whole page), one box, or a split at gx.
#[derive(Clone, Copy)]
enum Plan {
    Whole,
    Box([i64; 4]),
    Split([i64; 4], [i64; 4]), // left and right half; left's x1 and right's x0 are the gutter
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let env = |k: &str| std::env::var_os(k).is_some();
    let mut cfg = Cfg {
        rotate: false,
        crop: false,
        deskew: false,
        split: Split::Off,
        thresh: 60.0,
        dpi: 300.0,
        adpi: std::env::var("PDFABLE_ADPI").ok().and_then(|s| s.parse().ok()).unwrap_or(f32::MAX),
        slot_flat: env("PDFABLE_SLOTFLAT"),
        deskew_first: env("PDFABLE_DESKEW_FIRST"),
        ink_gutter: env("PDFABLE_INKGUTTER"),
        whitened: std::env::var("PDFABLE_WHITENED").is_ok_and(|v| v == "1"),
        keep_d: std::env::var("PDFABLE_KEEP_D").ok().and_then(|s| s.parse().ok()).unwrap_or(4.0),
        timing: env("PDFABLE_TIMING"),
        tess: std::env::var("PDFABLE_OSD").as_deref() == Ok("tesseract"),
        colour: vec![],
        colour_all: false,
        copy: None,
        mineru: vec![],
        mineru_figs: true,
    };
    match std::env::var("MODE").as_deref() {
        Ok("images") => cfg.colour_all = true,
        Ok("text") | Err(_) => {}
        Ok(m) => die(&format!("MODE must be text or images, not {m}")),
    }
    let mut count = false;
    let mut classify = false;
    let mut text_md = false;
    let mut figures_dir: Option<String> = None; // #136: --text --figures DIR
    let mut pos = vec![];
    let mut eval = false;
    let mut detect = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--rotate" => cfg.rotate = true,
            "--osd-eval" => eval = true,
            "--detect-eval" => detect = true,
            "--crop" => cfg.crop = true,
            "--deskew" => cfg.deskew = true,
            "--split" => {
                cfg.split = match it.next().map(String::as_str) {
                    Some("auto") => Split::Auto,
                    Some("off") => Split::Off,
                    Some(s) if s.ends_with('%') => {
                        Split::Fixed(s.trim_end_matches('%').parse().unwrap_or_else(|_| die("bad --split")))
                    }
                    _ => die("--split auto|off|N%"),
                }
            }
            "--colour-pages" => match it.next().map(String::as_str) {
                Some("all") => (cfg.colour, cfg.colour_all) = (vec![], true),
                Some(l) => (cfg.colour, cfg.colour_all) = (parse_colour_pages(l), false),
                None => die("--colour-pages LIST|all|none"),
            },
            "--colour-copy" => cfg.copy = Some(it.next().cloned().unwrap_or_else(|| die("--colour-copy FILE"))),
            "--mineru" => cfg.mineru.push(it.next().cloned().unwrap_or_else(|| die("--mineru layout.json"))),
            "--mineru-figures" => cfg.mineru_figs = match it.next().map(String::as_str) {
                Some("auto") => true,
                Some("off") => false,
                _ => die("--mineru-figures auto|off"),
            },
            "--progress" => progress::open(it.next().map_or_else(|| die("--progress FILE|-"), String::as_str)).unwrap_or_else(|e| die(&e)),
            "--page-count" => count = true,
            "--classify" => classify = true,
            "--text" => text_md = true,
            "--figures" => figures_dir = Some(it.next().cloned().unwrap_or_else(|| die("--figures DIR"))),
            s if s.starts_with("--") => die(&format!("{s}: unknown option")),
            _ => pos.push(a.clone()),
        }
    }
    if detect {
        return detect_eval(&pos);
    }
    if cfg.copy.is_some() && (cfg.colour_all || !cfg.colour.is_empty()) {
        die("--colour-copy cannot be combined with --colour-pages or MODE=images");
    }
    let input = pos.first().unwrap_or_else(|| die("usage: pdfable [--rotate] [--crop] [--split auto|off|N%] [--deskew] [--colour-pages LIST|all|none] input.pdf [output.pdf] [threshold%] [dpi]"));
    let suffix = if cfg.colour_all { "shrunk" } else { "1bit" };
    let output = pos.get(1).cloned().unwrap_or_else(|| format!("{}.{suffix}.pdf", input.trim_end_matches(".pdf")));
    cfg.thresh = pos.get(2).map_or(60.0, |s| s.parse().unwrap_or_else(|_| die("bad threshold")));
    cfg.dpi = pos.get(3).map_or(300.0, |s| s.parse().unwrap_or_else(|_| die("bad dpi")));
    cfg.adpi = cfg.adpi.min(cfg.dpi);
    if &output == input {
        die("output must differ from input");
    }
    if cfg.rotate && cfg.tess && std::process::Command::new("tesseract").arg("--version").output().is_err() {
        eprintln!("PDFABLE_OSD=tesseract needs tesseract — proceeding without rotation");
        cfg.rotate = false;
    }

    if progress::on() && (count || classify || text_md || eval) {
        die("--progress only works when converting a PDF");
    }
    progress::input(input);
    let data = Arc::new(std::fs::read(input).unwrap_or_else(|e| die(&format!("{input}: {e}"))));
    let n = Pdf::new(data.clone()).unwrap_or_else(|e| die(&format!("{input}: {e:?}"))).pages().len();
    if count {
        return println!("{n}");
    }
    if classify {
        return println!("{}", par_pages(&data, n, |p, _| if page_is_digital(p) { 'D' } else { 'S' }).into_iter().collect::<String>());
    }
    if text_md {
        let want = figures_dir.is_some();
        let pages = par_pages(&data, n, |p, _| text::page_text(p, want));
        let stem = std::path::Path::new(input).file_stem().map_or("page".to_string(), |s| s.to_string_lossy().into_owned());
        let (md, reports) = text::to_markdown_named(&pages, &stem);
        if let Some(dir) = &figures_dir {
            std::fs::create_dir_all(dir).unwrap_or_else(|e| die(&format!("{dir}: {e}")));
            for (i, p) in pages.iter().enumerate() {
                for (k, f) in p.figs.iter().enumerate() {
                    let path = std::path::Path::new(dir).join(text::fig_name(&stem, i + 1, k + 1, f.ext));
                    std::fs::write(&path, &f.data).unwrap_or_else(|e| die(&format!("{}: {e}", path.display())));
                }
            }
        }
        // The figures column only appears with --figures, so callers that read the 8-column report keep working.
        eprintln!("page\tlabel\tkind\tglyphs\tunmapped\trotated\ttables\timage_share{}", if want { "\tfigures" } else { "" });
        for (i, r) in reports.iter().enumerate() {
            let kind = if r.digital { "digital" } else { "scan" };
            let extra = if want { format!("\t{}", r.figures) } else { String::new() };
            eprintln!("{}\t{}\t{kind}\t{}\t{}\t{}\t{}\t{:.2}{extra}", i + 1, r.label, r.chars, r.unmapped, r.rotated, r.tables, r.images);
        }
        return print!("{md}");
    }
    if eval {
        return osd_eval(&data, n);
    }
    if let Some(&(p, _)) = cfg.colour.iter().find(|c| c.0 >= n) {
        die(&format!("--colour-pages: page {} but the input has {n} pages", p + 1));
    }
    let t0 = Instant::now();
    progress::start(n);

    // Pass A: geometry per page. Only needed for crop/split, or to find the page skew first.
    let geometry = cfg.crop || cfg.split != Split::Off || cfg.rotate || (cfg.deskew && cfg.deskew_first);
    let metas: Vec<Meta> = if geometry { par_pages(&data, n, |p, i| measure(p, i, &cfg, None)) } else { vec![Meta::default(); n] };
    let mut metas = metas;
    // #52: pages the own detector is unsure of (conf < gate, left at 0) follow the document's majority quarter turn.
    // Born-digital pages (#107) vote 0: they are upright by definition, so they keep a mixed scan from flipping.
    if cfg.rotate && !cfg.tess {
        let q = majority_turn(metas.iter().filter(|m| m.conf >= OSD_OWN_MIN_CONFIDENCE).map(|m| m.rot));
        let low: Vec<usize> = (0..n).filter(|&i| follows_document(metas[i].rot, metas[i].conf, q)).collect();
        if !low.is_empty() {
            let redo = par_pages(&data, n, |p, i| if low.contains(&i) { Some(measure(p, i, &cfg, Some(q))) } else { None });
            for (m, r) in metas.iter_mut().zip(redo) {
                if let Some(r) = r {
                    *m = r;
                }
            }
        }
    }
    let t1 = Instant::now();

    // Between passes: document medians, per-page plan, one canvas size (same rules as pdfable.sh).
    let (plans, review) = plan(&metas, &cfg);
    let (mut tw, mut th) = (0, 0);
    for p in &plans {
        match *p {
            Plan::Box([x0, y0, x1, y1]) => (tw, th) = (tw.max(x1 - x0), th.max(y1 - y0)),
            Plan::Split(l, r) => (tw, th) = (tw.max(l[2] - l[0]).max(r[2] - r[0]), th.max(l[3] - l[1]).max(r[3] - r[1])),
            Plan::Whole => {}
        }
    }
    if cfg.timing {
        eprintln!("canvas {tw}x{th}");
    }

    // Pass B: cut, deskew, centre on the canvas, flatten + threshold, G4.
    // #76: which slots of which page are colour pages (the text pass still runs on them: the canvas comes from all slots)
    let want = |i: usize, slot: usize| cfg.colour_all || cfg.colour.iter().any(|&(p, s)| p == i && s.is_none_or(|s| s == slot));
    let nslots = |p: &Plan| if matches!(p, Plan::Split(..)) { 2 } else { 1 };
    let col: Vec<[bool; 2]> = (0..n).map(|i| [want(i, 0), nslots(&plans[i]) > 1 && want(i, 1)]).collect();
    for &(p, s) in &cfg.colour {
        if s.is_some_and(|s| s >= nslots(&plans[p])) {
            eprintln!("Warning: --colour-pages: page {} has no {} half (not split)", p + 1, if s == Some(0) { "left" } else { "right" });
        }
    }
    eprintln!("colour pages: {}", colour_list(&col, &plans));
    // PROGRESS_FILE (droplet): one line per finished page, as pdfable.sh writes it
    let progress = std::env::var_os("PROGRESS_FILE").map(|f| {
        std::sync::Mutex::new(std::fs::OpenOptions::new().append(true).create(true).open(f).unwrap_or_else(|e| die(&format!("PROGRESS_FILE: {e}"))))
    });
    // #126: MinerU's figure boxes per output page, read before pass B so only the slots that have figures get a colour
    // rendering. Output page = slot, so a split run works too; the layout must come from a run with the same flags.
    let fig_raw = if cfg.mineru.is_empty() || !cfg.mineru_figs { vec![] } else { mineru_fig_pages(&cfg.mineru) };
    let first: Vec<usize> = plans.iter().scan(0, |k, p| Some(std::mem::replace(k, *k + nslots(p)))).collect();
    let nout = plans.iter().map(nslots).sum::<usize>();
    let has_figs = |i: usize, slot: usize| fig_raw.len() == nout && slot < nslots(&plans[i]) && !col[i][slot] && !fig_raw[first[i] + slot].1.is_empty();
    let figc: Vec<[bool; 2]> = (0..n).map(|i| [has_figs(i, 0), has_figs(i, 1)]).collect();
    let done = par_pages(&data, n, |p, i| {
        let r = finish(p, i, &metas[i], plans[i], (tw, th), col[i], figc[i], &cfg);
        if let Some(f) = &progress {
            let _ = writeln!(f.lock().unwrap(), "{}", i + 1);
        }
        progress::page(i + 1);
        r
    })
    .into_iter()
    .flatten();
    let (mut slots, mut colour, mut copies, mut figcol) = (vec![], vec![], vec![], vec![]);
    for (s, c, k, f) in done {
        slots.push(s);
        colour.push(c);
        copies.push(k);
        figcol.push(f);
    }
    // #82: the colour copy is placed like compose places the 1-bit slots, so work out the canvas before compose consumes them
    let lay = cfg.crop.then(|| canvas(&slots));
    let anchors: Vec<[usize; 2]> = slots.iter().map(|s| s.3).collect();
    let copy_pages = cfg.copy.as_ref().map(|_| copies.into_iter().zip(&anchors).map(|(k, &a)| place_rgb(&k.unwrap(), a, lay, 1.0)).collect::<Vec<Rgb>>());
    // #126: the figure colour placed the same way, at its own dpi
    let fig_pages: Vec<Option<[Rgb; 2]>> =
        figcol.into_iter().zip(&anchors).map(|(f, &a)| f.map(|[hi, lo]| [place_rgb(&hi, a, lay, JPEG_DPI / cfg.dpi), place_rgb(&lo, a, lay, FIG_TEST_DPI / cfg.dpi)])).collect();
    let pages: Vec<(u32, u32, Vec<u8>)> =
        if cfg.crop { compose(slots, &colour.iter().map(Option::is_some).collect::<Vec<_>>()) } else { slots.into_iter().map(|(w, h, g, _)| (w, h, g)).collect() };
    let t2 = Instant::now();
    if cfg.timing {
        eprintln!("pass A {} ms, pass B {} ms", (t1 - t0).as_millis(), (t2 - t1).as_millis());
    }

    let slots: Vec<Slot> = pages
        .into_iter()
        .zip(colour)
        .map(|((w, h, g4), c)| match c {
            Some(rgb) => colour_slot(&rgb, (w, h), cfg.dpi),
            None => Slot::G4(w, h, g4),
        })
        .collect();
    if let (Some(path), Some(pages)) = (&cfg.copy, copy_pages) {
        // no "not smaller" gate: the copy is temporary input for MinerU. Same page size in pt as the 1-bit pages.
        // ponytail: pages are encoded one after the other; per-page threads if a book takes too long
        let jp: Vec<Slot> = pages
            .iter()
            .map(|g| Slot::Jpeg { w: g.w, h: g.h, data: encode_jpeg_with(g, COPY_QUALITY, jpeg_encoder::SamplingFactor::F_1_1), pt: (g.w as f32 * 72.0 / cfg.dpi, g.h as f32 * 72.0 / cfg.dpi) })
            .collect();
        let bytes = write_slots(&jp, cfg.dpi, &[], &[]);
        std::fs::write(path, &bytes).unwrap_or_else(|e| die(&format!("{path}: {e}")));
        say!("colour copy: {} B: {path}", bytes.len());
    }
    let texts = if cfg.mineru.is_empty() { vec![] } else { mineru_text(&cfg.mineru, &slots, cfg.dpi) };
    // #114/#126: MinerU's figures in colour over the 1-bit page, cut from PDFable's own colour rendering of the input with
    // the output pages' geometry (fig_pages), each box grown to the picture's edge first.
    // ponytail: pages one after the other; per-page threads if a book with many figures gets slow
    let figs: Vec<(Vec<Fig>, usize, usize)> = if fig_pages.iter().all(Option::is_none) {
        vec![]
    } else {
        // #132: where the input page itself places its pictures; only when the output page is the input page, uncut and unturned
        let placed: Vec<Vec<[f32; 4]>> = par_pages(&data, n, |p, i| {
            let same = figc[i][0] && !cfg.crop && !cfg.deskew && metas[i].rot == 0 && metas[i].angle == 0.0 && matches!(plans[i], Plan::Whole);
            let mut v = vec![if same { picture_rects(p) } else { vec![] }];
            v.resize(nslots(&plans[i]), vec![]);
            v
        })
        .into_iter()
        .flatten()
        .collect();
        let page = |((((sz, b, cap), s), g), im): (((FigPage, &Slot), &Option<[Rgb; 2]>), Vec<[f32; 4]>)| {
            let Some(g) = g else { return (vec![], 0, 0) };
            let pt = slot_pt(s, cfg.dpi);
            let caps: Vec<Caption> = cap.into_iter().filter_map(|(own, c)| fit_boxes(&sz, vec![c], pt, 0.0).pop().map(|c| (own, c))).collect();
            fig_jpegs(g, &fit_boxes(&sz, b, pt, FIG_PAD_PT), &caps, &im)
        };
        fig_raw.into_iter().zip(&slots).zip(&fig_pages).zip(placed).map(page).collect()
    };
    let (flat, grown): (usize, usize) = figs.iter().fold((0, 0), |(a, b), f| (a + f.1, b + f.2));
    let figs: Vec<Vec<Fig>> = figs.into_iter().map(|f| f.0).collect();
    if !figs.is_empty() {
        let (k, b) = figs.iter().flatten().fold((0, 0), |(k, b), f| (k + 1, b + f.data.len()));
        say!("--mineru: {k} figures in colour, {b} B, {grown} grown to the picture's edge; {flat} boxes without real colour kept as the page's 1-bit");
    }
    let pdf = write_slots(&slots, cfg.dpi, &texts, &figs);
    let (in_len, out_len) = (data.len(), pdf.len());
    if out_len >= in_len && cfg.colour.is_empty() && cfg.mineru.is_empty() {  // #76: colour pages were asked for, so a bigger file is expected
        say!("Not smaller ({in_len} B is already small) — no file written");
        progress::result(None, in_len, out_len, &[]);
        return;
    }
    std::fs::write(&output, pdf).unwrap_or_else(|e| die(&format!("{output}: {e}")));
    say!("{in_len} B -> {out_len} B: {output}");
    if !review.is_empty() {
        let l: Vec<String> = review.iter().map(|i| (i + 1).to_string()).collect();
        eprintln!("Warning: pages look like double pages but no confident gutter was found — left unsplit: {}", l.join(","));
        eprintln!("Check these by hand, or re-run with --split <N%> to force a gutter position.");
    }
    progress::result(Some(&output), in_len, out_len, &review.iter().map(|i| i + 1).collect::<Vec<_>>());
    if !review.is_empty() {
        std::process::exit(2);
    }
}

/// Run f on every page, one Pdf per thread (hayro's page/cache types are not Send), results in page order.
fn par_pages<T: Send>(data: &Arc<Vec<u8>>, n: usize, f: impl Fn(&Page, usize) -> T + Sync) -> Vec<T> {
    let next = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(n.max(1));
    let mut out: Vec<(usize, T)> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let pdf = Pdf::new(data.clone()).unwrap();
                    let mut done = vec![];
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= n {
                            break done;
                        }
                        done.push((i, f(&pdf.pages()[i], i)));
                    }
                })
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    out.sort_by_key(|p| p.0);
    out.into_iter().map(|p| p.1).collect()
}

/// The page at the output dpi, turned by its OSD quarter turn.
fn load(page: &Page, cfg: &Cfg, rot: u32) -> Img {
    let (g, _) = page_gray(page, cfg.dpi, true);
    rot90(&Img { w: g.w as usize, h: g.h as usize, px: g.px.iter().map(|&v| v as f32 / 255.0).collect() }, rot)
}

/// Pass A: rotation, skew (deskew-first only), text box and gutter of one page. Measured on a copy
/// downsampled to the analysis dpi, results scaled back to output pixels.
fn measure(page: &Page, i: usize, cfg: &Cfg, force_rot: Option<u32>) -> Meta {
    let t0 = Instant::now();
    let (g, kind) = page_gray(page, cfg.dpi, false);
    // #107: both detectors read how a scan looks. A page with visible vector text is upright by construction (the PDF's own
    // /Rotate is applied by the renderer) and a wide one is a table or a sheet, not two facing pages: neither is guessed.
    // A forced --split N% still applies.
    let vector = kind == "vector";
    let mut g = Img { w: g.w as usize, h: g.h as usize, px: g.px.iter().map(|&v| v as f32 / 255.0).collect() };
    let mut conf = 1.0;
    let rot = match (cfg.rotate && !vector, cfg.tess, force_rot) {
        (false, _, _) => 0,
        (_, _, Some(q)) => q,
        (true, true, _) => osd(&g),
        (true, false, _) => match osd_own(&g, OSD_KA, OSD_KD, OSD_TILE) {
            (q, c) if c >= OSD_OWN_MIN_CONFIDENCE => {
                conf = c; // #158: kept, so a weak half turn against the document can be told from a sure one
                q
            }
            (_, c) => {
                conf = c;
                0
            }
        },
    };
    g = rot90(&g, rot);
    let t1 = Instant::now();
    let k = (cfg.dpi / cfg.adpi).round().max(1.0) as usize;
    let a = downsample(&g, k);
    let mut flat = flatten(&a, BLUR_SIGMA / k as f32);
    let mut angle = 0.0;
    if cfg.deskew && cfg.deskew_first {
        angle = skew_angle(&flat.px.iter().map(|&v| v < 0.6).collect::<Vec<_>>(), flat.w, flat.h);
        flat = rotate(&flat, angle, flat.w, flat.h, 1.0);
    }
    let ink: Vec<bool> = flat.px.iter().map(|&v| v <= 0.6).collect();
    let (w, h) = (g.w as i64, g.h as i64);
    let kk = k as i64;
    let wide = w as f64 / h as f64 >= DOUBLE_AR_MIN;
    let mut m = Meta { rot, conf, angle, w, h, cand: wide && !(vector && cfg.split == Split::Auto), vector, ..Default::default() };
    let mut bx = (0, flat.w);
    let (fw, fh) = (flat.w, flat.h);
    if cfg.crop || cfg.split != Split::Off {
        let [x0, y0, x1, y1] = content_box(&ink, flat.w, flat.h, true, (cfg.dpi / k as f32) as f64 / 25.4);
        m.trim = Some([x0 as i64 * kk, y0 as i64 * kk, (x1 as i64 * kk).min(w), (y1 as i64 * kk).min(h)]);
        bx = (x0, x1);
    }
    if m.cand {
        m.gutter = match cfg.split {
            Split::Fixed(f) => Some(((w as f64 * f / 100.0) as i64, 0)),
            Split::Auto => {
                let prof = if cfg.ink_gutter {
                    Img { w: flat.w, h: flat.h, px: ink.iter().map(|&b| if b { 0.0 } else { 1.0 }).collect() }
                } else {
                    flat
                };
                gutter(&prof, bx).map(|(x, gw)| (x as i64 * kk, gw as i64 * kk))
            }
            Split::Off => None,
        };
        // #88: the spread box follows the fuller page, so a sparse facing page (skewed p1: a chapter end, 4 lines and "34")
        // is cut to a sliver of line ends. That half's own box, on its ink alone, widens the trim's outer x.
        // ponytail: x only, y stays the spread's (skewed p1's "34" fits); widen y too if a sliver page's lines fall outside it.
        // SPLIT_SLIVER_FRAC is a rule of thumb from two cases, like KEEP_EDGE_MAX.
        if let (Some((gx, _)), Some(t)) = (m.gutter, m.trim.as_mut()) {
            let (l, r) = (gx - t[0], t[2] - gx);
            let ga = (gx / kk) as usize;
            let half = |a: usize, b: usize| {
                let v: Vec<bool> = (0..fh).flat_map(|y| ink[y * fw + a..y * fw + b].iter().copied()).collect();
                let [x0, _, x1, _] = content_box(&v, b - a, fh, true, (cfg.dpi / k as f32) as f64 / 25.4);
                ((a + x0) as i64 * kk, ((a + x1) as i64 * kk).min(w))
            };
            if l > 0 && ga > 0 && (l as f64) < SPLIT_SLIVER_FRAC * r as f64 {
                t[0] = t[0].min(half(0, ga).0);
            }
            if r > 0 && ga < fw && (r as f64) < SPLIT_SLIVER_FRAC * l as f64 {
                t[2] = t[2].max(half(ga, fw).1);
            }
        }
    }
    if cfg.timing {
        eprintln!("A page {}: get+osd {} ms, analysis {} ms; rot {} angle {:.2} box {:?} double {} gutter {:?}",
            i + 1, (t1 - t0).as_millis(), t1.elapsed().as_millis(), m.rot, m.angle, m.trim, m.cand, m.gutter);
    }
    m
}

fn median(mut v: Vec<f64>) -> Option<f64> {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    (n > 0).then(|| if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 })
}

/// #148: a single page crops to its own box, but one much narrower than the median box (a near-empty page, one short column)
/// is no page box: it takes the median instead. ponytail: width only; 70 % set from Kirk p2/12/14 (4 %, 41 %), not tuned.
const OWN_BOX_MIN_FRAC: f64 = 0.7;
fn single_box(own: [i64; 4], med: [i64; 4]) -> [i64; 4] {
    if ((own[2] - own[0]) as f64) < OWN_BOX_MIN_FRAC * (med[2] - med[0]) as f64 { med } else { own }
}

/// #163: a box much smaller than the file's typical one (median per single page, left half, right half) has cut off
/// text or page numbers. It grows to the typical size, within its page or half; nothing is ever shrunk (#164).
const GROW_BOX_MIN_FRAC: f64 = 0.85;
fn grow(a0: i64, a1: i64, typical: f64, lim0: i64, lim1: i64) -> (i64, i64) {
    if (a1 - a0) as f64 >= GROW_BOX_MIN_FRAC * typical {
        return (a0, a1);
    }
    let (lim0, lim1) = (lim0.min(a0), lim1.max(a1));
    let g = (typical - (a1 - a0) as f64) as i64;
    let lo = (a0 - g / 2).max(lim0);
    let hi = (a1 + g - (a0 - lo)).min(lim1);
    ((lo - (typical - (hi - lo) as f64).max(0.0) as i64).max(lim0), hi)
}
fn grow_small_boxes(plans: &mut [Plan], metas: &[Meta]) {
    // (group, box, its x limits, page height)
    let mut boxes: Vec<(usize, &mut [i64; 4], (i64, i64), i64)> = vec![];
    for (p, m) in plans.iter_mut().zip(metas) {
        match p {
            Plan::Box(b) => boxes.push((0, b, (0, m.w), m.h)),
            Plan::Split(l, r) => {
                let gx = r[0];
                boxes.push((1, l, (0, gx), m.h));
                boxes.push((2, r, (gx, m.w), m.h));
            }
            Plan::Whole => {}
        }
    }
    let typical = [0, 1, 2].map(|g| {
        [0, 1].map(|d| median(boxes.iter().filter(|b| b.0 == g).map(|b| (b.1[d + 2] - b.1[d]) as f64).collect()).unwrap_or(0.0))
    });
    for (g, b, (x0, x1), h) in boxes {
        (b[0], b[2]) = grow(b[0], b[2], typical[g][0], x0, x1);
        (b[1], b[3]) = grow(b[1], b[3], typical[g][1], 0, h);
    }
}

/// Port of the bash between-passes step: median single-page box, median gutter position, per-page plan.
/// Returns the plans and the pages that look double but got no trusted gutter.
fn plan(metas: &[Meta], cfg: &Cfg) -> (Vec<Plan>, Vec<usize>) {
    let singles: Vec<[i64; 4]> = metas.iter().filter(|m| !m.cand).filter_map(|m| m.trim).collect();
    let single = (cfg.crop && !singles.is_empty()).then(|| {
        // bash: integer median per edge
        let med = |k: usize| median(singles.iter().map(|b| b[k] as f64).collect()).unwrap().trunc() as i64;
        [med(0), med(1), med(2), med(3)]
    });
    let wide = |m: &Meta| m.gutter.is_some_and(|(_, gw)| gw as f64 > GUTTER_TRUST_FRAC * m.w as f64);
    // ponytail: real median; bash's median() truncates the fraction to int, so with an even count it gives 0 there
    let gfrac = if cfg.split == Split::Auto {
        median(metas.iter().filter(|m| m.cand && m.gutter.is_some() && !wide(m)).map(|m| m.gutter.unwrap().0 as f64 / m.w as f64).collect())
    } else {
        None
    };
    let mut review = vec![];
    let mut plans: Vec<Plan> = metas
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let Some(t) = m.trim else { return Plan::Whole };
            if cfg.split != Split::Off && m.cand {
                let gx = match (m.gutter, gfrac) {
                    (Some((x, _)), _) if gfrac.is_none() || !wide(m) => Some(x),
                    (_, Some(f)) if cfg.split == Split::Auto => Some((f * m.w as f64) as i64),
                    _ => None,
                };
                if let Some(gx) = gx {
                    let [mut x0, y0, mut x1, y1] = t;
                    // a blank facing page: mirror the other half's width instead of collapsing it
                    if x0 >= gx {
                        x0 = (gx - (x1 - gx)).max(0);
                    }
                    if x1 <= gx {
                        x1 = (gx + (gx - x0)).min(m.w);
                    }
                    return Plan::Split([x0, y0, gx, y1], [gx, y0, x1, y1]);
                }
                review.push(i);
            }
            match (cfg.crop, single) {
                (true, Some(s)) => Plan::Box(single_box(t, s)),
                (true, None) => Plan::Box(t),
                _ => Plan::Whole,
            }
        })
        .collect();
    if cfg.crop {
        grow_small_boxes(&mut plans, metas);
    }
    (plans, review)
}

/// One slot out of pass B: the 1-bit slot (w, h, packed bits or G4, compose anchor), its #76 colour page, its #82 colour
/// copy, and its #126 figure colour at [JPEG_DPI, FIG_TEST_DPI].
type FinishedSlot = ((u32, u32, Vec<u8>, [usize; 2]), Option<Rgb>, Option<Rgb>, Option<[Rgb; 2]>);

/// Pass B: one or two finished slots (w, h, G4) for a page.
/// With --crop: instead of G4, the slot's ink box packed 1 bit/px plus the text block's anchor in it (centre x, top y).
/// `figc[slot]`: the slot's output page has MinerU figures (#126), so it also returns its colour at JPEG_DPI and
/// FIG_TEST_DPI, cut, straightened and cropped like the grey slot.
fn finish(page: &Page, i: usize, m: &Meta, plan: Plan, (tw, th): (i64, i64), col: [bool; 2], figc: [bool; 2], cfg: &Cfg) -> Vec<FinishedSlot> {
    let t0 = Instant::now();
    let mut src = load(page, cfg, m.rot);
    let t1 = Instant::now();
    // A colour slot without --crop or --deskew only needs its size from the grey page: no flatten, threshold or G4.
    let nslot = if matches!(plan, Plan::Split(..)) { 2 } else { 1 };
    let grey_only_size = !cfg.crop && !cfg.deskew;
    let need_flat = !grey_only_size || col[..nslot].contains(&false);
    if !cfg.slot_flat && need_flat {
        src = flatten(&src, BLUR_SIGMA);
    }
    if m.angle != 0.0 {
        src = rotate(&src, m.angle, src.w, src.h, 1.0);
    }
    let (w, h) = (src.w as i64, src.h as i64);
    let boxes = match plan {
        Plan::Whole => vec![[0, 0, w, h]],
        Plan::Box(b) => vec![b],
        Plan::Split(l, r) => vec![l, r],
    };
    // #76: the colour slots are the whole slot (page or half up to the gutter), same rotation, split and deskew, no box
    let whole = match plan {
        Plan::Split(_, r) => vec![[0, 0, r[0], h], [r[0], 0, w, h]],
        _ => vec![[0, 0, w, h]],
    };
    let planes = col.iter().any(|&c| c).then(|| colour_planes(page, m, JPEG_DPI));
    // #82: the colour copy: the same page at the output dpi, cut, straightened and cropped exactly like the grey slot
    let cplanes = cfg.copy.is_some().then(|| colour_planes(page, m, cfg.dpi));
    // #126: the same for MinerU's figures, at the two dpi they are cut and tested at (only pages that have figures)
    let fplanes = figc.contains(&true).then(|| [JPEG_DPI, FIG_TEST_DPI].map(|d| (d / cfg.dpi, colour_planes(page, m, d))));
    let tight = cfg.crop;
    let extent = tw > 0 && !matches!(plan, Plan::Whole);
    let mut angles = vec![];
    let out = boxes
        .iter()
        .enumerate()
        .map(|(slot, &b)| {
            let s = crop(&src, b);
            // Skew per slot: on the ink of the flattened slot (bash: raw grey < 40 %).
            let angle = if cfg.deskew {
                let ink: Vec<bool> = if cfg.slot_flat { s.px.iter().map(|&v| v < 0.4).collect() } else { s.px.iter().map(|&v| v < 0.6).collect() };
                skew_angle(&ink, s.w, s.h)
            } else {
                0.0
            };
            angles.push(angle);
            let colour = planes.as_ref().filter(|_| col[slot]).map(|p| colour_cut(p, whole[slot], angle, cfg));
            let (cw, ch) = if tight {
                // own size, enlarged so no corner is cut, plus a white rim so content_box's edge rules never bite
                let (sn, cs) = angle.to_radians().abs().sin_cos();
                let (w, h) = (s.w as f32, s.h as f32);
                let rim = 2.0 * TIGHT_RIM * w.max(h);
                ((w * cs + h * sn + rim).ceil() as usize, (h * cs + w * sn + rim).ceil() as usize)
            } else if extent {
                (tw as usize, th as usize)
            } else {
                (s.w, s.h)
            };
            // planes at `k` x the output dpi: cut by b, straightened onto the cw x ch canvas, kept box bx (all scaled by k)
            let cut = |p: &[Img; 3], k: f32, bx: [usize; 4]| {
                let sc = |v: usize| (v as f32 * k).round() as usize;
                let (rw, rh) = (sc(cw), sc(ch));
                let r = p.each_ref().map(|p| rotate(&crop(p, b.map(|v| (v as f32 * k).round() as i64)), angle, rw, rh, 1.0));
                let (x0, y0) = (sc(bx[0]).min(rw), sc(bx[1]).min(rh));
                let (w, h) = (sc(bx[2]).min(rw) - x0, sc(bx[3]).min(rh) - y0);
                let px = (0..w * h).map(|j| (y0 + j / w) * rw + x0 + j % w).flat_map(|i| [0, 1, 2].map(|c| (r[c].px[i] * 255.0).round().clamp(0.0, 255.0) as u8)).collect();
                Rgb { w: w as u32, h: h as u32, px }
            };
            let extra = |bx: [usize; 4]| {
                let fig = fplanes.as_ref().filter(|_| figc[slot]).map(|f| f.each_ref().map(|(k, p)| cut(p, *k, bx)));
                (cplanes.as_ref().map(|p| cut(p, 1.0, bx)), fig)
            };
            if grey_only_size && col[slot] {
                return ((cw as u32, ch as u32, vec![], [0, 0]), colour, None, None);
            }
            let mut c = rotate(&s, angle, cw, ch, 1.0);
            if cfg.slot_flat {
                c = flatten(&c, BLUR_SIGMA);
            }
            let mut bits = hyst(&c, cfg.thresh);
            clear_edge_bands(&mut bits, c.w, c.h);
            if tight {
                // What to keep, per component (section 8): the text block, and whatever lies near it; not what
                // touches the slot's border or is a thin tall rule, unless it reaches the block's core (a full-bleed
                // picture). Kept ink is cropped, centred and top-aligned by compose.
                let a = content_box(&bits, c.w, c.h, false, 0.0);
                let (sn, cs) = angle.to_radians().sin_cos();
                let (ox, oy) = ((c.w as i64 - s.w as i64) / 2, (c.h as i64 - s.h as i64) / 2);
                let (gcx, gcy) = (s.w as f32 / 2.0, s.h as f32 / 2.0);
                let (ccx, ccy) = (ox as f32 + gcx, oy as f32 + gcy);
                // same mapping as rotate(): output pixel -> source slot pixel, then "within 2 px of a side that is a cut"
                // (a side where the pre-crop box reached the page edge is not one: content may run off the page, f5 p1)
                let cut = [b[0] > 0, b[1] > 0, b[2] < w, b[3] < h];
                let near_edge = |x: usize, y: usize| {
                    let (u, v) = (x as f32 + 0.5 - ccx, y as f32 + 0.5 - ccy);
                    let (sx, sy) = (gcx + u * cs - v * sn - 0.5, gcy + u * sn + v * cs - 0.5);
                    (cut[0] && sx < 2.0) || (cut[1] && sy < 2.0) || (cut[2] && sx > s.w as f32 - 3.0) || (cut[3] && sy > s.h as f32 - 3.0)
                };
                let log = cfg.whitened.then_some((i + 1, slot + 1));
                let ([mut x0, mut y0, mut x1, mut y1], cover, (kl, kk, ktop, kbot)) = keep_box(&mut bits, c.w, c.h, a, &near_edge, cfg.keep_d, log);
                if cover {
                    // A cover (#71): the flatten turns a fill wider than BLUR_SIGMA white, and light text on it with it (f5 p1's
                    // circles). Threshold the unflattened slot again, flattened only against light falloff, and keep from that.
                    // ponytail: re-decodes the page for the (rare) cover slot instead of holding an unflattened copy of every page
                    let mut r = load(page, cfg, m.rot);
                    if m.angle != 0.0 {
                        r = rotate(&r, m.angle, r.w, r.h, 1.0);
                    }
                    let rc = flatten(&rotate(&crop(&r, b), angle, cw, ch, 1.0), COVER_BLUR_SIGMA);
                    bits = hyst(&rc, cfg.thresh);
                    clear_edge_bands(&mut bits, rc.w, rc.h);
                    let a = content_box(&bits, rc.w, rc.h, false, 0.0);
                    [x0, y0, x1, y1] = keep_box(&mut bits, rc.w, rc.h, a, &near_edge, cfg.keep_d, log).0;
                }
                if !cover && cut.contains(&true) {
                    // #84: a page number the plan box clipped (f1 p18, p24, p50). The slot grown by R on its cut sides (not the
                    // gutter: the facing page's head), same skew, canvas grown by R each side, so main canvas pixel (x, y) is ring
                    // pixel (x + R, y + R). Main's kept ink stays as it is; reach only adds whole pieces.
                    let tr = Instant::now();
                    let r = (KEEP_REACH_FRAC * s.w.max(s.h) as f64) as usize;
                    let split = matches!(plan, Plan::Split(..));
                    let grow = [cut[0] && !(split && slot == 1), cut[1], cut[2] && !(split && slot == 0), cut[3]];
                    let (pw, ph) = (s.w + 2 * r, s.h + 2 * r);
                    let mut p = Img { w: pw, h: ph, px: vec![1.0; pw * ph] };
                    for y in 0..ph {
                        let sy = b[1] + y as i64 - r as i64;
                        if sy < 0 || sy >= h || (sy < b[1] && !grow[1]) || (sy >= b[3] && !grow[3]) {
                            continue;
                        }
                        for x in 0..pw {
                            let sx = b[0] + x as i64 - r as i64;
                            if sx >= 0 && sx < w && (sx >= b[0] || grow[0]) && (sx < b[2] || grow[2]) {
                                p.px[y * pw + x] = src.px[sy as usize * src.w + sx as usize];
                            }
                        }
                    }
                    let mut rc = rotate(&p, angle, cw + 2 * r, ch + 2 * r, 1.0);
                    if cfg.slot_flat {
                        rc = flatten(&rc, BLUR_SIGMA);
                    }
                    let mut rb = hyst(&rc, cfg.thresh);
                    clear_edge_bands(&mut rb, rc.w, rc.h);
                    let ms = tr.elapsed().as_millis();
                    if cfg.timing {
                        eprintln!("R page {} slot {}: ring {} ms, R {} px, grow {:?}", i + 1, slot + 1, ms, r, grow);
                    }
                    if let Some(e) = reach(&rb, rc.w, rc.h, r, s.w, s.h, (ccx, ccy), (gcx, gcy), (sn, cs), grow, cut, a, (kl, kk, ktop, kbot), &mut bits, c.w, c.h, log) {
                        let (px, py) = ((CROP_PAD_FRAC * c.w as f64) as i64, (CROP_PAD_FRAC * c.h as f64) as i64);
                        x0 = x0.min((e[0] - px).max(0) as usize);
                        y0 = y0.min((e[1] - py).max(0) as usize);
                        x1 = x1.max((e[2] + px).min(c.w as i64) as usize);
                        y1 = y1.max((e[3] + py).min(c.h as i64) as usize);
                    }
                }
                clear_broken_lines(&mut bits, c.w, c.h, y1 - y0);
                let (w, h) = (x1 - x0, y1 - y0);
                let mut packed = vec![0u8; w.div_ceil(8) * h];
                for y in 0..h {
                    for x in 0..w {
                        if bits[(y0 + y) * c.w + x0 + x] {
                            packed[y * w.div_ceil(8) + x / 8] |= 0x80 >> (x % 8);
                        }
                    }
                }
                let (copy, fig) = extra([x0, y0, x1, y1]);
                return ((w as u32, h as u32, packed, [w / 2, 0]), colour, copy, fig);
            }
            let (copy, fig) = extra([0, 0, c.w, c.h]);
            ((c.w as u32, c.h as u32, encode_g4(&bits, c.w as u32), [0, 0]), colour, copy, fig)
        })
        .collect();
    if cfg.timing {
        eprintln!("B page {}: get {} ms, rest {} ms, deskew {:?}", i + 1, (t1 - t0).as_millis(), t1.elapsed().as_millis(), angles);
    }
    out
}

/// --colour-pages LIST (#76): `12` = both halves of input page 12, `12a`/`12b` = left/right, comma separated; `none` = no colour pages.
fn parse_colour_pages(list: &str) -> Vec<(usize, Option<usize>)> {
    if list == "none" {
        return vec![];
    }
    list.split(',')
        .map(|t| {
            let (num, half) = match t.strip_suffix('a') {
                Some(n) => (n, Some(0)),
                None => t.strip_suffix('b').map_or((t, None), |n| (n, Some(1))),
            };
            match num.parse::<usize>() {
                Ok(p) if p >= 1 => (p - 1, half),
                _ => die(&format!("--colour-pages: bad entry '{t}' (use 12, 12a, 12b or none)")),
            }
        })
        .collect()
}

/// The list actually used, in the --colour-pages syntax, to copy and correct.
fn colour_list(col: &[[bool; 2]], plans: &[Plan]) -> String {
    let l: Vec<String> = col
        .iter()
        .enumerate()
        .filter_map(|(i, c)| match *c {
            [true, true] => Some(format!("{}", i + 1)),
            [true, false] if !matches!(plans[i], Plan::Split(..)) => Some(format!("{}", i + 1)),
            [true, false] => Some(format!("{}a", i + 1)),
            [false, true] => Some(format!("{}b", i + 1)),
            _ => None,
        })
        .collect();
    if l.is_empty() { "none".into() } else { l.join(",") }
}

/// The page as three colour planes at JPEG_DPI, turned and straightened like `load` plus the pass-A angle in `finish`.
fn colour_planes(page: &Page, m: &Meta, dpi: f32) -> [Img; 3] {
    let g = page_rgb(page, dpi);
    let (w, h) = (g.w as usize, g.h as usize);
    [0, 1, 2].map(|c| {
        let p = rot90(&Img { w, h, px: g.px.iter().skip(c).step_by(3).map(|&v| v as f32 / 255.0).collect() }, m.rot);
        if m.angle != 0.0 { rotate(&p, m.angle, p.w, p.h, 1.0) } else { p }
    })
}

/// One whole slot (`b`: output-dpi pixels of the turned page) as RGB at JPEG_DPI, deskewed by the slot's angle on a canvas
/// big enough that no corner is cut (as in the text slot), white fill.
fn colour_cut(planes: &[Img; 3], b: [i64; 4], angle: f32, cfg: &Cfg) -> Rgb {
    let k = JPEG_DPI / cfg.dpi;
    let crops = planes.each_ref().map(|p| crop(p, b.map(|v| (v as f32 * k).round() as i64)));
    let (sn, cs) = angle.to_radians().abs().sin_cos();
    let (w, h) = (crops[0].w as f32, crops[0].h as f32);
    let (cw, ch) = ((w * cs + h * sn).ceil() as usize, (h * cs + w * sn).ceil() as usize);
    let r = crops.map(|c| rotate(&c, angle, cw, ch, 1.0));
    let px = (0..cw * ch).flat_map(|i| [0, 1, 2].map(|c| (r[c].px[i] * 255.0).round().clamp(0.0, 255.0) as u8)).collect();
    Rgb { w: cw as u32, h: ch as u32, px }
}

/// A colour page for a cut slot: the slot placed centred on white, no resampling, on a canvas with the text canvas' aspect
/// ratio and at least its size at JPEG_DPI, and `pt` = the text canvas (cw x ch px at `dpi`), so the page size is the same
/// as the G4 pages'. A slot bigger than the canvas is shown smaller on the page, with its JPEG_DPI pixels intact.
fn colour_slot(g: &Rgb, (cw, ch): (u32, u32), dpi: f32) -> Slot {
    let (k, ar) = (JPEG_DPI / dpi, cw as f32 / ch as f32);
    let jw = (cw as f32 * k).max(g.w as f32).max(g.h as f32 * ar).ceil() as u32;
    let jh = (jw as f32 / ar).ceil() as u32;
    let (ox, oy) = ((jw - g.w) / 2, (jh - g.h.min(jh)) / 2);
    let mut px = vec![255u8; (jw * jh * 3) as usize];
    for y in 0..g.h.min(jh) {
        let (s, d) = ((y * g.w * 3) as usize, (((y + oy) * jw + ox) * 3) as usize);
        px[d..d + g.w as usize * 3].copy_from_slice(&g.px[s..s + g.w as usize * 3]);
    }
    let pt = (cw as f32 * 72.0 / dpi, ch as f32 * 72.0 / dpi);
    jpeg_slot(&Rgb { w: jw, h: jh, px }, pt)
}

/// --crop (#55): which ink of a deskewed slot to keep, as connected components. Seeds: components that
/// meet the text block `a` ([x0,y0,x1,y1)). Then, repeatedly, any component within `dmul` median letter heights of
/// the kept box joins it (margin labels, a title running past the block, letter by letter), or at any distance when
/// it is straight above/below it and more than a speck (page numbers, running heads: often > 8 % below the block), or
/// when it is a letter above/below the text block within KEEP_ZONE_D letters sideways (a page number beside the head).
/// Never kept: big sparse pieces reaching out of the block (book edges, frames); pieces bigger than 3 letters within
/// 2 px of a cut side of the slot (`near_edge`), or thin and longer than KEEP_RULE_FRAC of it, unless they reach the
/// middle half of the block, or unless more than KEEP_EDGE_MAX big pieces touch a cut side (a cover: the edge rule is off,
/// #66; the threshold is a rule of thumb measured on f1-f7).
/// Everything not kept is whitened; returns the kept box, padded like content_box, and whether the slot is a cover (edge rule off).
// ponytail: distance to the kept box, not to each component: a big picture's box can pull in scraps beside it
fn keep_box(bits: &mut [bool], w: usize, h: usize, a: [usize; 4], near_edge: &dyn Fn(usize, usize) -> bool, dmul: f64, log: Option<(usize, usize)>) -> ([usize; 4], bool, (f64, [usize; 4], usize, usize)) {
    let (lab, comps) = components(bits, w, h);
    let n = comps.len();
    let mut bb = vec![[usize::MAX, usize::MAX, 0, 0]; n]; // x0 y0 x1 y1, exclusive
    let mut edge = vec![false; n];
    for y in 0..h {
        for x in 0..w {
            if bits[y * w + x] {
                let l = lab[y * w + x] as usize;
                let b = &mut bb[l];
                *b = [b[0].min(x), b[1].min(y), b[2].max(x + 1), b[3].max(y + 1)];
                if !edge[l] && near_edge(x, y) {
                    edge[l] = true;
                }
            }
        }
    }
    let gap = |a0: usize, a1: usize, b0: usize, b1: usize| if a1 <= b0 { b0 - a1 } else if b1 <= a0 { a0 - b1 } else { 0 };
    let meets = |b: &[usize; 4], r: &[usize; 4]| b[0] < r[2] && r[0] < b[2] && b[1] < r[3] && r[1] < b[3];
    let (qw, qh) = ((a[2] - a[0]) / 4, (a[3] - a[1]) / 4);
    let core = [a[0] + qw, a[1] + qh, a[2] - qw, a[3] - qh];
    let mut hs: Vec<usize> = (0..n).filter(|&i| comps[i].0 >= 20 && meets(&bb[i], &a)).map(|i| bb[i][3] - bb[i][1]).collect();
    hs.sort_unstable();
    let l = hs.get(hs.len() / 2).copied().unwrap_or(h / 100).max(1) as f64;
    let d = (dmul * l) as usize;
    // a book edge is a few long pieces; many big pieces touching a cut side are content running off it (a cover, f5 p1)
    // ponytail: a count, measured 26 on f5 p1 and at most 12 elsewhere on f1-f7; a cover with fewer stays whitened
    let big_edge = (0..n).filter(|&i| edge[i] && (bb[i][2] - bb[i][0]).max(bb[i][3] - bb[i][1]) as f64 > 3.0 * l).count();
    let runs_off = big_edge > KEEP_EDGE_MAX;
    let (ex0, ey0, ex1, ey1) = (a[0].saturating_sub(d), a[1].saturating_sub(d), a[2] + d, a[3] + d);
    let reason = |i: usize| -> Option<&'static str> {
        let b = &bb[i];
        let (bw, bh) = (b[2] - b[0], b[3] - b[1]);
        if comps[i].0 == 0 {
            return None;
        }
        let frame = (comps[i].0 as f64) < KEEP_FRAME_FILL * (bw * bh) as f64 && (bw * bh) as f64 > 100.0 * l * l
            && !(b[0] >= ex0 && b[1] >= ey0 && b[2] <= ex1 && b[3] <= ey1);
        let rule = bh as f64 > KEEP_RULE_FRAC * h as f64 && bw * 8 < bh;
        let big = bw.max(bh) as f64 > 3.0 * l;
        if frame { Some("frame") } else if meets(b, &core) { Some("not joined") } else if edge[i] && big && !runs_off { Some("edge+big") } else if rule { Some("rule") } else { Some("not joined") }
    };
    let live: Vec<bool> = (0..n)
        .map(|i| {
            let b = &bb[i];
            let (bw, bh) = (b[2] - b[0], b[3] - b[1]);
            // a big, sparse piece reaching out of the block is a book edge or frame (f7 p3's L), a table stays inside
            let frame = (comps[i].0 as f64) < KEEP_FRAME_FILL * (bw * bh) as f64 && (bw * bh) as f64 > 100.0 * l * l
                && !(b[0] >= ex0 && b[1] >= ey0 && b[2] <= ex1 && b[3] <= ey1);
            let rule = bh as f64 > KEEP_RULE_FRAC * h as f64 && bw * 8 < bh;
            // at a cut side only big pieces are junk: a page number can sit right on the pre-crop's edge (f1 p3, flerspaltet p9)
            let big = bw.max(bh) as f64 > 3.0 * l;
            comps[i].0 > 0 && !frame && (meets(b, &core) || !((edge[i] && big && !runs_off) || rule))
        })
        .collect();
    let mut kept = vec![false; n];
    let mut k = [usize::MAX, usize::MAX, 0, 0];
    let add = |i: usize, kept: &mut Vec<bool>, k: &mut [usize; 4]| {
        kept[i] = true;
        let b = &bb[i];
        *k = [k[0].min(b[0]), k[1].min(b[1]), k[2].max(b[2]), k[3].max(b[3])];
    };
    for i in 0..n {
        if live[i] && meets(&bb[i], &a) {
            add(i, &mut kept, &mut k);
        }
    }
    if k[2] == 0 {
        return (a, runs_off, (l, a, a[1], a[3])); // nothing in the block (blank slot): keep the block's box, whiten nothing
    }
    // pass 0 grows the kept box; pass 1 adds head-line letters once and does not iterate, or a rule beside a page number
    // would be pulled in by the enlarged box (f1 p5)
    for head_pass in [false, true] {
    loop {
        let mut grew = false;
        // top and bottom of the kept text lines: a dash or speck above the head must not move the head line
        let kl = (0..n).filter(|&j| kept[j] && (bb[j][3] - bb[j][1]) as f64 >= l / 2.0);
        let (top, bot) = kl.fold((usize::MAX, 0), |(t, u), j| (t.min(bb[j][1]), u.max(bb[j][3])));
        for i in 0..n {
            let b = bb[i];
            let (gx, gy) = (gap(b[0], b[2], k[0], k[2]), gap(b[1], b[3], k[1], k[3]));
            // above/below the kept box and within its columns (page number, running head, footnote): any distance
            // if it is more than a speck; beside it (where rules and edges are): only near. In the header/footer
            // zone (above or below the text block) a letter may also sit further out sideways: a page number beside
            // the head (f1 p3) or centred under a one-column last page (flerspaltet p9: 62 px beside, 886 px below).
            let letter = comps[i].0 as f64 >= l * l / 8.0 && ((b[2] - b[0]).max(b[3] - b[1]) as f64) <= 3.0 * l;
            let zone = b[3] <= a[1] || b[1] >= a[3];
            // the block's top/bottom kept line (the running head): a letter on it may sit KEEP_HEAD_D letters out sideways
            // (f1 p3 "14"), unless it is one of a dotted rule: >= 3 other narrow pieces in its columns (rule segments too) spread over KEEP_RULE_FRAC of h
            let headline = head_pass && letter && (b[3] - b[1]) as f64 >= l / 2.0 && gx as f64 <= KEEP_HEAD_D * l && ((b[1] as f64) < top as f64 + 1.5 * l || b[3] as f64 > bot as f64 - 1.5 * l)
                && {
                    let st: Vec<usize> = (0..n).filter(|&j| j != i && bb[j][0] < b[2] && b[0] < bb[j][2]
                        && comps[j].0 as f64 >= l * l / 8.0 && (bb[j][2] - bb[j][0]) as f64 <= 3.0 * l).collect();
                    let (lo, hi) = st.iter().fold((b[1], b[3]), |(lo, hi), &j| (lo.min(bb[j][1]), hi.max(bb[j][3])));
                    st.len() < 3 || (hi - lo) as f64 <= KEEP_RULE_FRAC * h as f64
                };
            if live[i] && !kept[i]
                && if head_pass { headline } else { (gx == 0 && comps[i].0 as f64 >= l * l / 8.0) || (gx <= d && gy <= d) || (zone && letter && gx as f64 <= KEEP_ZONE_D * l) }
            {
                add(i, &mut kept, &mut k);
                grew = true;
            }
        }
        if !grew || head_pass {
            break;
        }
    }
    }
    if let Some((page, slot)) = log {
        // TSV: page slot x0 y0 x1 y1 pixels letters(=longer side / l) outside(1 = not inside the text block) reason
        for i in (0..n).filter(|&i| !kept[i]) {
            if let Some(r) = reason(i) {
                let b = bb[i];
                let out = !(b[0] >= a[0] && b[1] >= a[1] && b[2] <= a[2] && b[3] <= a[3]);
                eprintln!("whitened\t{page}\t{slot}\t{}\t{}\t{}\t{}\t{}\t{:.2}\t{}\t{r}\t{h}", b[0], b[1], b[2], b[3], comps[i].0, (b[2] - b[0]).max(b[3] - b[1]) as f64 / l, out as u8);
            }
        }
    }
    for i in 0..w * h {
        if bits[i] && !kept[lab[i] as usize] {
            bits[i] = false;
        }
    }
    let (px, py) = ((CROP_PAD_FRAC * w as f64) as usize, (CROP_PAD_FRAC * h as f64) as usize);
    let kl = (0..n).filter(|&j| kept[j] && (bb[j][3] - bb[j][1]) as f64 >= l / 2.0);
    let (top, bot) = kl.fold((usize::MAX, 0), |(t, u), j| (t.min(bb[j][1]), u.max(bb[j][3])));
    ([k[0].saturating_sub(px), k[1].saturating_sub(py), (k[2] + px).min(w), (k[3] + py).min(h)], runs_off, (l, k, top, bot))
}

/// #84: page numbers beyond the plan box. `rb` is the slot's ink thresholded again on a canvas grown by r each side, over the
/// slot grown by r on its cut sides. Candidates: components with a pixel outside the slot, letter-sized, not within 2 px of a cut
/// side of the grown box, on the header/footer line (keep_box's headline or zone test; beside the kept box also its dotted-rule guard). They form
/// clusters (same line, gaps <= 0.3 letters); a cluster is added when it looks like one page number: at most 4 pieces, one of
/// them anchored in ink main kept, KEEP_REACH_ISO letters clear of other candidates (a clipped running head is a row of them),
/// tallest piece within KEEP_REACH_H, at least half a letter wide (not an edge sliver). Added pixels are set in `bits` (main
/// canvas); returns the added box in main canvas coordinates.
// ponytail: measured on f1-f7 + tests/real (6 clusters, all page numbers); a number with no digit reaching into the slot is not found
#[allow(clippy::too_many_arguments)]
fn reach(rb: &[bool], rw: usize, rh: usize, r: usize, sw: usize, sh: usize, (ccx, ccy): (f32, f32), (gcx, gcy): (f32, f32), (sn, cs): (f32, f32),
    grow: [bool; 4], cut: [bool; 4], a: [usize; 4], (l, k, top, bot): (f64, [usize; 4], usize, usize), bits: &mut [bool], mw: usize, mh: usize,
    log: Option<(usize, usize)>) -> Option<[i64; 4]> {
    let (lab, comps) = components(rb, rw, rh);
    let n = comps.len();
    let mut bb = vec![[i64::MAX, i64::MAX, i64::MIN, i64::MIN]; n]; // main canvas coords
    let (mut out, mut edge, mut seed) = (vec![false; n], vec![false; n], vec![false; n]);
    let rf = r as f32;
    let lim = |g: bool| if g { rf } else { 0.0 };
    for y in 0..rh {
        for x in 0..rw {
            if !rb[y * rw + x] {
                continue;
            }
            let i = lab[y * rw + x] as usize;
            let (mx, my) = (x as i64 - r as i64, y as i64 - r as i64);
            let b = &mut bb[i];
            *b = [b[0].min(mx), b[1].min(my), b[2].max(mx + 1), b[3].max(my + 1)];
            // same mapping as near_edge in finish: canvas pixel -> source slot pixel
            let (u, v) = (mx as f32 + 0.5 - ccx, my as f32 + 0.5 - ccy);
            let (sx, sy) = (gcx + u * cs - v * sn - 0.5, gcy + u * sn + v * cs - 0.5);
            if sx < -0.5 || sy < -0.5 || sx > sw as f32 - 0.5 || sy > sh as f32 - 0.5 {
                out[i] = true;
            } else if mx >= 0 && my >= 0 && (mx as usize) < mw && (my as usize) < mh && bits[my as usize * mw + mx as usize] {
                seed[i] = true;
            }
            if (cut[0] && sx < 2.0 - lim(grow[0])) || (cut[1] && sy < 2.0 - lim(grow[1]))
                || (cut[2] && sx > sw as f32 - 3.0 + lim(grow[2])) || (cut[3] && sy > sh as f32 - 3.0 + lim(grow[3])) {
                edge[i] = true;
            }
        }
    }
    let gap = |a0: i64, a1: i64, b0: i64, b1: i64| if a1 <= b0 { b0 - a1 } else if b1 <= a0 { a0 - b1 } else { 0 };
    let (k, a) = (k.map(|v| v as i64), a.map(|v| v as i64));
    let small = |j: usize| comps[j].0 as f64 >= l * l / 8.0 && (bb[j][2] - bb[j][0]) as f64 <= 3.0 * l;
    // ring letters on the header/footer line; a candidate is one that is also not part of a dotted rule
    let online: Vec<usize> = (0..n)
        .filter(|&i| {
            let b = bb[i];
            let bh = b[3] - b[1];
            let letter = comps[i].0 as f64 >= l * l / 8.0 && ((b[2] - b[0]).max(bh) as f64) <= 3.0 * l;
            let gx = gap(b[0], b[2], k[0], k[2]);
            let headline = bh as f64 >= l / 2.0 && gx as f64 <= KEEP_HEAD_D * l && ((b[1] as f64) < top as f64 + 1.5 * l || b[3] as f64 > bot as f64 - 1.5 * l);
            let zone = (b[3] <= a[1] || b[1] >= a[3]) && gx as f64 <= KEEP_ZONE_D * l;
            comps[i].0 > 0 && out[i] && !edge[i] && letter && (headline || zone)
        })
        .collect();
    let cand: Vec<usize> = online
        .iter()
        .copied()
        .filter(|&i| {
            let b = bb[i];
            // beside the kept box, not one of a dotted rule (as in keep_box); above/below it its columns hold the text
            gap(b[0], b[2], k[0], k[2]) == 0 || {
                let st: Vec<usize> = (0..n).filter(|&j| j != i && comps[j].0 > 0 && bb[j][0] < b[2] && b[0] < bb[j][2] && small(j)).collect();
                let (lo, hi) = st.iter().fold((b[1], b[3]), |(lo, hi), &j| (lo.min(bb[j][1]), hi.max(bb[j][3])));
                st.len() < 3 || (hi - lo) as f64 <= KEEP_RULE_FRAC * mh as f64
            }
        })
        .collect();
    // clusters: same line (half the smaller height overlaps), gap <= 0.3 letters
    let mut root: Vec<usize> = (0..cand.len()).collect();
    fn find(p: &mut [usize], mut i: usize) -> usize {
        while p[i] != i {
            i = p[i];
        }
        i
    }
    for p in 0..cand.len() {
        for q in p + 1..cand.len() {
            let (s, t) = (bb[cand[p]], bb[cand[q]]);
            if gap(s[0], s[2], t[0], t[2]) as f64 <= 0.3 * l && (s[3].min(t[3]) - s[1].max(t[1])) * 2 >= (s[3] - s[1]).min(t[3] - t[1]) {
                let (rp, rq) = (find(&mut root, p), find(&mut root, q));
                root[rp] = rq;
            }
        }
    }
    let mut added: Option<[i64; 4]> = None;
    for c in 0..cand.len() {
        if find(&mut root, c) != c {
            continue;
        }
        let m: Vec<usize> = (0..cand.len()).filter(|&p| find(&mut root, p) == c).map(|p| cand[p]).collect();
        let e = m.iter().fold([i64::MAX, i64::MAX, i64::MIN, i64::MIN], |e, &i| [e[0].min(bb[i][0]), e[1].min(bb[i][1]), e[2].max(bb[i][2]), e[3].max(bb[i][3])]);
        let tall = m.iter().map(|&i| bb[i][3] - bb[i][1]).max().unwrap() as f64 / l;
        let iso = online.iter().filter(|j| !m.contains(j)).map(|&j| m.iter().map(|&i| gap(bb[i][0], bb[i][2], bb[j][0], bb[j][2]).max(gap(bb[i][1], bb[i][3], bb[j][1], bb[j][3]))).min().unwrap()).min();
        if m.len() > 4 || !m.iter().any(|&i| seed[i]) || iso.is_some_and(|d| (d as f64) < KEEP_REACH_ISO * l)
            || tall < KEEP_REACH_H.0 || tall > KEEP_REACH_H.1 || ((e[2] - e[0]) as f64) < 0.5 * l {
            continue;
        }
        if let Some((page, slot)) = log {
            eprintln!("reached\t{page}\t{slot}\t{}\t{}\t{}\t{}\t{}\t{tall:.2}", e[0], e[1], e[2], e[3], m.len());
        }
        added = Some(added.map_or(e, |f| [f[0].min(e[0]), f[1].min(e[1]), f[2].max(e[2]), f[3].max(e[3])]));
        for y in 0..rh {
            for x in 0..rw {
                let (mx, my) = (x as i64 - r as i64, y as i64 - r as i64);
                if rb[y * rw + x] && m.contains(&(lab[y * rw + x] as usize)) && mx >= 0 && my >= 0 && (mx as usize) < mw && (my as usize) < mh {
                    bits[my as usize * mw + mx as usize] = true;
                }
            }
        }
    }
    // #87: clipped text lines. Pool: ring pieces out of the slot, not at the grown box's cut, at most 3 letters big; two are
    // linked when they share rows and stand <= KEEP_LINE_GAP letters apart sideways. A linked component counts when it holds a
    // seed (a candidate anchored in ink main kept); seeded components whose row bands overlap by half the smaller height are one
    // text line (f1 p24's clipped ascenders join only through letters main kept). A line is added when >= KEEP_LINE_MIN letter
    // pieces carry >= KEEP_LINE_INK of its ink (not speckle). Then small pieces over/under it (i dots, the ring of a) join.
    let pool: Vec<usize> = (0..n).filter(|&i| comps[i].0 > 0 && out[i] && !edge[i] && ((bb[i][2] - bb[i][0]).max(bb[i][3] - bb[i][1]) as f64) <= 3.0 * l).collect();
    let mut grp: Vec<usize> = (0..n).collect();
    for (x, &p) in pool.iter().enumerate() {
        for &q in &pool[x + 1..] {
            let (s, t) = (bb[p], bb[q]);
            if gap(s[0], s[2], t[0], t[2]) as f64 <= KEEP_LINE_GAP * l && s[3].min(t[3]) > s[1].max(t[1]) {
                let (rp, rq) = (find(&mut grp, p), find(&mut grp, q));
                grp[rp] = rq;
            }
        }
    }
    let seeded: Vec<usize> = cand.iter().copied().filter(|&i| seed[i] && pool.contains(&i)).map(|i| find(&mut grp, i)).collect();
    let root: Vec<usize> = (0..n).map(|i| find(&mut grp, i)).collect();
    let mut grp: Vec<usize> = (0..n).map(|i| if pool.contains(&i) && seeded.contains(&root[i]) { root[i] } else { usize::MAX }).collect();
    let mut band: Vec<(usize, i64, i64)> = vec![]; // (component, top row, bottom row)
    for &i in pool.iter().filter(|&&i| grp[i] != usize::MAX) {
        match band.iter_mut().find(|b| b.0 == grp[i]) {
            Some(b) => { b.1 = b.1.min(bb[i][1]); b.2 = b.2.max(bb[i][3]); }
            None => band.push((grp[i], bb[i][1], bb[i][3])),
        }
    }
    let mut lp: Vec<usize> = (0..band.len()).collect();
    for x in 0..band.len() {
        for y in x + 1..band.len() {
            let (s, t) = (band[x], band[y]);
            if (s.2.min(t.2) - s.1.max(t.1)) * 2 >= (s.2 - s.1).min(t.2 - t.1) {
                let (rx, ry) = (find(&mut lp, x), find(&mut lp, y));
                lp[rx] = ry;
            }
        }
    }
    for g in grp.iter_mut() {
        if let Some(x) = band.iter().position(|b| b.0 == *g) {
            *g = band[find(&mut lp, x)].0;
        }
    }
    let mut on = vec![false; n];
    let mut lines: Vec<usize> = pool.iter().map(|&i| grp[i]).filter(|&g| g != usize::MAX).collect();
    lines.sort();
    lines.dedup();
    for line in lines {
        let m: Vec<usize> = pool.iter().copied().filter(|&i| grp[i] == line).collect();
        let letters: Vec<usize> = m.iter().copied().filter(|&i| comps[i].0 as f64 >= l * l / 8.0 && (bb[i][3] - bb[i][1]) as f64 >= l / 2.0).collect();
        let ink = |v: &[usize]| v.iter().map(|&i| comps[i].0 as f64).sum::<f64>();
        if letters.len() < KEEP_LINE_MIN || ink(&letters) < KEEP_LINE_INK * ink(&m) {
            continue;
        }
        for &i in &m {
            on[i] = true;
        }
        if let Some((page, slot)) = log {
            // class: white rows between the line and the next kept ink towards the block, after its own kept ink
            let e = m.iter().fold([i64::MAX, i64::MAX, i64::MIN, i64::MIN], |e, &i| [e[0].min(bb[i][0]), e[1].min(bb[i][1]), e[2].max(bb[i][2]), e[3].max(bb[i][3])]);
            let down = (e[1] + e[3]) / 2 < (k[1] + k[3]) / 2;
            let row = |y: i64| y >= 0 && (y as usize) < mh && (0..mw).any(|x| bits[y as usize * mw + x]);
            let mut y = if down { e[3] } else { e[1] - 1 };
            while row(y) {
                y += if down { 1 } else { -1 };
            }
            let y0 = y;
            while y >= 0 && (y as usize) < mh && !row(y) {
                y += if down { 1 } else { -1 };
            }
            let white = (y - y0).abs() as f64 / l;
            let class = if white < KEEP_LINE_CLASS.0 { "body" } else if white < KEEP_LINE_CLASS.1 { "heading" } else { "headfoot" };
            // an edge piece on the line within the sideways gap: the line runs past the ring
            let cut = (0..n).any(|j| comps[j].0 > 0 && out[j] && edge[j] && bb[j][3].min(e[3]) > bb[j][1].max(e[1]) && gap(bb[j][0], bb[j][2], e[0], e[2]) as f64 <= KEEP_LINE_GAP * l);
            eprintln!("line\t{page}\t{slot}\t{}\t{}\t{}\t{}\t{class}\t{white:.2}\t{}", e[0], e[1], e[2], e[3], if cut { "cut" } else { "" });
        }
    }
    let dia: Vec<usize> = pool.iter().copied().filter(|&p| !on[p] && ((bb[p][3] - bb[p][1]) as f64) <= KEEP_LINE_DIA * l
        && pool.iter().any(|&q| on[q] && bb[p][0] < bb[q][2] && bb[q][0] < bb[p][2] && gap(bb[p][1], bb[p][3], bb[q][1], bb[q][3]) as f64 <= KEEP_LINE_DIA * l)).collect();
    for p in dia {
        on[p] = true;
    }
    for y in 0..rh {
        for x in 0..rw {
            let (mx, my) = (x as i64 - r as i64, y as i64 - r as i64);
            if rb[y * rw + x] && on[lab[y * rw + x] as usize] && mx >= 0 && my >= 0 && (mx as usize) < mw && (my as usize) < mh {
                bits[my as usize * mw + mx as usize] = true;
                let e = [mx, my, mx + 1, my + 1];
                added = Some(added.map_or(e, |f| [f[0].min(e[0]), f[1].min(e[1]), f[2].max(e[2]), f[3].max(e[3])]));
            }
        }
    }
    added
}

/// --crop (#55): packed 1-bit ink boxes with their text-block anchor -> one canvas; every anchor lands on the
/// same centre x and top y, the canvas is just big enough for all of them plus a margin, then G4. Pure bit placement.
// ponytail: one slot with ink far from its text block (an edge band that was not whitened) widens every page
/// The shared canvas of `compose`: (half width, rows above the anchor, side margin, top margin, canvas w, canvas h).
fn canvas(slots: &[(u32, u32, Vec<u8>, [usize; 2])]) -> (usize, usize, usize, usize, usize, usize) {
    let ext = |f: &dyn Fn(usize, usize, [usize; 2]) -> usize| slots.iter().map(|s| f(s.0 as usize, s.1 as usize, s.3)).max().unwrap_or(0);
    let half = ext(&|w, _, a| a[0].max(w - a[0]));
    let (top, bot) = (ext(&|_, _, a| a[1]), ext(&|_, h, a| h - a[1]));
    let (mx, my) = ((CROP_PAD_FRAC * 2.0 * half as f64) as usize, (CROP_PAD_FRAC * (top + bot) as f64) as usize);
    (half, top, mx, my, 2 * half + 2 * mx, top + bot + 2 * my)
}

/// #82: a colour slot on white at the offset `compose` gives the 1-bit slot with anchor `a`; `lay` None = no --crop, the slot is the page.
/// #126: `g` at `k` x the output dpi, offset and canvas scaled by k (k = 1: exact), rounding overhang clipped.
fn place_rgb(g: &Rgb, a: [usize; 2], lay: Option<(usize, usize, usize, usize, usize, usize)>, k: f32) -> Rgb {
    let Some((half, top, mx, my, cw, ch)) = lay else { return Rgb { w: g.w, h: g.h, px: g.px.clone() } };
    let sc = |v: usize| (v as f32 * k).round() as usize;
    let (ox, oy, cw, ch) = (sc(mx + half - a[0]), sc(my + top - a[1]), sc(cw), sc(ch));
    let (w, h) = ((g.w as usize).min(cw.saturating_sub(ox)), (g.h as usize).min(ch.saturating_sub(oy)));
    let mut px = vec![255u8; cw * ch * 3];
    for y in 0..h {
        let (s, d) = (y * g.w as usize * 3, ((oy + y) * cw + ox) * 3);
        px[d..d + w * 3].copy_from_slice(&g.px[s..s + w * 3]);
    }
    Rgb { w: cw as u32, h: ch as u32, px }
}

/// `colour[i]`: slot i becomes a JPEG page, so only its canvas size is needed (no G4).
fn compose(slots: Vec<(u32, u32, Vec<u8>, [usize; 2])>, colour: &[bool]) -> Vec<(u32, u32, Vec<u8>)> {
    let (half, top, mx, my, cw, ch) = canvas(&slots);
    let place = |(i, (w, h, p, a)): (usize, &(u32, u32, Vec<u8>, [usize; 2]))| {
        if colour[i] {
            return (cw as u32, ch as u32, vec![]);
        }
        let (w, h) = (*w as usize, *h as usize);
        let (ox, oy, stride) = (mx + half - a[0], my + top - a[1], w.div_ceil(8));
        let mut bits = vec![false; cw * ch];
        for y in 0..h {
            for x in 0..w {
                bits[(oy + y) * cw + ox + x] = p[y * stride + x / 8] & (0x80 >> (x % 8)) != 0;
            }
        }
        (cw as u32, ch as u32, encode_g4(&bits, cw as u32))
    };
    let k = slots.len().div_ceil(std::thread::available_parallelism().map_or(4, |n| n.get()));
    std::thread::scope(|s| {
        let hs: Vec<_> = slots
            .chunks(k.max(1))
            .enumerate()
            .map(|(j, c)| s.spawn(move || c.iter().enumerate().map(|(i, x)| place((j * k.max(1) + i, x))).collect::<Vec<_>>()))
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    })
}

fn die(msg: &str) -> ! {
    eprintln!("{msg}");
    progress::error(msg);
    std::process::exit(1)
}

/// The page as 8-bit gray at `dpi`, pixel size rounded up like pdftoppm. A page that is nothing
/// but one raster image filling the page at (nearly) this resolution is decoded directly;
/// anything else is rendered. The second value is the source: "image" (decoded directly), "vector" (rendered, with visible
/// text: a born-digital page, #107) or "render" (rendered, anything else, e.g. a scan with an OCR layer).
fn page_gray(page: &Page, dpi: f32, smooth: bool) -> (Gray, &'static str) {
    let (pw, ph) = page.render_dimensions();
    let s = dpi / 72.0;
    let (w, h) = ((pw * s).ceil() as u32, (ph * s).ceil() as u32);
    let init = Affine::scale_non_uniform(w as f64 / pw as f64, h as f64 / ph as f64) * page.initial_transform(true).to_kurbo();

    let settings = InterpreterSettings::default();
    let mut probe = Probe { w, h, smooth, other: false, text: false, images: 0, got: None };
    let ic = InterpreterCache::new();
    let mut ctx = Context::new(init, Rect::new(0.0, 0.0, w as f64, h as f64), &ic, page.xref(), settings.clone());
    interpret_page(page, &mut ctx, &mut probe);
    if let (false, 1, Some(g), None) = (probe.other, probe.images, probe.got, std::env::var_os("PDFABLE_RENDER")) {
        return (g, "image");
    }

    let rs = RenderSettings { x_scale: s, y_scale: s, width: Some(w as u16), height: Some(h as u16), bg_color: WHITE };
    let pix = render(page, &RenderCache::new(), &settings, &rs);
    // Background is opaque white, so premultiplied == straight RGB. Rec.601 luma like poppler's -gray.
    let px = pix.data().iter().map(|p| ((p.r as u32 * 299 + p.g as u32 * 587 + p.b as u32 * 114 + 500) / 1000) as u8).collect();
    (Gray { w, h, px }, if probe.text { "vector" } else { "render" })
}

/// An 8-bit RGB raster, 3 bytes per pixel.
// ponytail: Always rendered, no Probe shortcut: a source JPEG would be re-encoded anyway.
struct Rgb {
    w: u32,
    h: u32,
    px: Vec<u8>,
}

/// The page rendered as RGB at `dpi`, same pixel size as `page_gray`. On demand: the text path never calls it.
fn page_rgb(page: &Page, dpi: f32) -> Rgb {
    let (pw, ph) = page.render_dimensions();
    let s = dpi / 72.0;
    let (w, h) = ((pw * s).ceil() as u32, (ph * s).ceil() as u32);
    let rs = RenderSettings { x_scale: s, y_scale: s, width: Some(w as u16), height: Some(h as u16), bg_color: WHITE };
    let pix = render(page, &RenderCache::new(), &InterpreterSettings::default(), &rs);
    // Opaque white background, so premultiplied == straight RGB.
    Rgb { w, h, px: pix.data().iter().flat_map(|p| [p.r, p.g, p.b]).collect() }
}

/// Device that only checks whether the page is exactly one unrotated raster image covering the
/// page within 1 % of the target size, and decodes it if so.
struct Probe {
    w: u32,
    h: u32,
    smooth: bool,
    other: bool,
    text: bool, // visible text was drawn: the page is born digital, not a scan (invisible OCR text does not count)
    images: u32,
    got: Option<Gray>,
}

impl<'a> Device<'a> for Probe {
    fn set_soft_mask(&mut self, m: Option<SoftMask<'a>>) {
        self.other |= m.is_some();
    }
    fn set_blend_mode(&mut self, _: BlendMode) {}
    fn draw_path(&mut self, _: &BezPath, _: Affine, _: &Paint<'a>, _: &PathDrawMode) {
        self.other = true;
    }
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode) {}
    fn draw_glyph(&mut self, _: &Glyph<'a>, _: Affine, _: Affine, _: &Paint<'a>, m: &GlyphDrawMode) {
        // ponytail: invisible OCR text (Tr 3) on a scan still counts as "other"; allow it when a real OCR'd scan needs it
        self.text |= !matches!(m, GlyphDrawMode::Invisible);
        self.other = true;
    }
    fn draw_image(&mut self, image: Image<'a, '_>, t: Affine) {
        self.images += 1;
        let Image::Raster(r) = image else { return self.other = true };
        // t maps image pixels (y down) to device pixels: must be axis-aligned (any quarter turn or
        // flip), scale ~1, and cover the whole page.
        let [a, b, c, d, _, _] = t.as_coeffs();
        let (iw, ih) = (r.width() as f64, r.height() as f64);
        let one = |x: f64| (x.abs() - 1.0).abs() <= 0.01;
        let aligned = (b.abs() < 1e-6 && c.abs() < 1e-6 && one(a) && one(d))
            || (a.abs() < 1e-6 && d.abs() < 1e-6 && one(b) && one(c));
        let bb = t.transform_rect_bbox(kurbo::Rect::new(0.0, 0.0, iw, ih));
        let tol = 0.01 * self.w.max(self.h) as f64;
        let covers = bb.x0.abs() <= tol && bb.y0.abs() <= tol
            && (bb.x1 - self.w as f64).abs() <= tol && (bb.y1 - self.h as f64).abs() <= tol;
        let fits = aligned && covers;
        if !fits || self.images > 1 {
            return;
        }
        r.with_rgba(
            |img, alpha| {
                if alpha.is_some() {
                    return;
                }
                let (w, h) = (img.width(), img.height());
                if (w, h) != (r.width(), r.height()) {
                    return; // decoder corrected the size: let the renderer handle it
                }
                let px = match img {
                    ImageData::Luma(l) => l.data,
                    ImageData::Rgb(c) => c.data.chunks_exact(3)
                        .map(|p| ((p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114 + 500) / 1000) as u8)
                        .collect(),
                };
                let binary = px.iter().all(|&v| v == 0 || v == 255);
                let mut g = to_page(&Gray { w, h, px }, t, self.w, self.h);
                // A 1-bit scan a few px off the page size: poppler resamples it with interpolation, which turns a
                // dithered scanner band into grey that the flatten removes; 1:1 it survived as dots (#28, #29).
                // Output image only: measured on the smoothed copy, sidste side p4 lost its page numbers (band rule).
                if self.smooth && binary && (w, h) != (self.w, self.h) && (h, w) != (self.w, self.h) {
                    let f: Vec<f32> = g.px.iter().map(|&v| v as f32).collect();
                    g.px = gauss_exact(&f, g.w as usize, g.h as usize, 0.8).iter().map(|&v| v.round() as u8).collect();
                }
                self.got = Some(g);
            },
            None,
        );
    }
    fn pop_clip_path(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

// #281: a page is digital when it draws visible text and is not a scan with a stamp on it. Invisible OCR text (Tr 3) does not
// count, so a scan with a (poor) OCR layer stays a scan. Visible text on a page-sized image counts only from DIGITAL_MIN_GLYPHS
// glyphs up (a page number or stamp on a scan is a few glyphs; a text page is hundreds).
// ponytail: a digital slide with a full-page background image and a short title is called a scan (it then takes the scan path as
// before); lower the number or measure the image's share of the page differently if that shows up. Glyphs hidden by a clip or
// drawn in white are not told apart from visible ones.
const DIGITAL_MIN_GLYPHS: u32 = 30;
const SCAN_IMAGE_SHARE: f64 = 0.9;

/// Device that counts visible glyphs and notes whether one image covers (nearly) the whole page, without decoding any image.
struct Classify {
    w: f64,
    h: f64,
    glyphs: u32,
    big_image: bool,
}

impl<'a> Device<'a> for Classify {
    fn set_soft_mask(&mut self, _: Option<SoftMask<'a>>) {}
    fn set_blend_mode(&mut self, _: BlendMode) {}
    fn draw_path(&mut self, _: &BezPath, _: Affine, _: &Paint<'a>, _: &PathDrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode) {}
    fn draw_glyph(&mut self, _: &Glyph<'a>, _: Affine, _: Affine, _: &Paint<'a>, m: &GlyphDrawMode) {
        self.glyphs += !matches!(m, GlyphDrawMode::Invisible) as u32;
    }
    fn draw_image(&mut self, image: Image<'a, '_>, t: Affine) {
        let bb = t.transform_rect_bbox(kurbo::Rect::new(0.0, 0.0, image.width() as f64, image.height() as f64));
        let (dx, dy) = ((bb.x1.min(self.w) - bb.x0.max(0.0)).max(0.0), (bb.y1.min(self.h) - bb.y0.max(0.0)).max(0.0));
        self.big_image |= dx * dy >= SCAN_IMAGE_SHARE * self.w * self.h;
    }
    fn pop_clip_path(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

fn page_is_digital(page: &Page) -> bool {
    let (w, h) = page.render_dimensions();
    let mut probe = Classify { w: w as f64, h: h as f64, glyphs: 0, big_image: false };
    let ic = InterpreterCache::new();
    let mut ctx = Context::new(page.initial_transform(true).to_kurbo(), Rect::new(0.0, 0.0, w as f64, h as f64), &ic, page.xref(), InterpreterSettings::default());
    interpret_page(page, &mut ctx, &mut probe);
    probe.glyphs >= DIGITAL_MIN_GLYPHS || (probe.glyphs > 0 && !probe.big_image)
}

/// Nearest-neighbour map of the image onto the w x h page through t (image px -> page px).
/// For the transforms Probe accepts this is a pure rotation/flip, plus dropping or doubling at
/// most 1 % of rows/columns when the image is not exactly at the target size.
fn to_page(g: &Gray, t: Affine, w: u32, h: u32) -> Gray {
    let inv = t.inverse();
    let mut px = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            let p = inv * kurbo::Point::new(x as f64 + 0.5, y as f64 + 0.5);
            let (u, v) = ((p.x.floor() as i64).clamp(0, g.w as i64 - 1), (p.y.floor() as i64).clamp(0, g.h as i64 - 1));
            px.push(g.px[v as usize * g.w as usize + u as usize]);
        }
    }
    Gray { w, h, px }
}

/// Divide by a blurred copy (background flattening), explicitly: no library compose semantics (#22).
fn flatten(g: &Img, sigma: f32) -> Img {
    let blur = gauss(&g.px, g.w, g.h, sigma);
    let px = g.px.iter().zip(&blur).map(|(s, b)| if *b <= 0.0 { 1.0 } else { (s / b).min(1.0) }).collect();
    Img { w: g.w, h: g.h, px }
}

/// 1 = ink. The #20 hysteresis rule on a flattened image: ink if < thresh, or < 75 % with a pixel < 45 %
/// within radius 2.
fn hyst(flat: &Img, thresh: f32) -> Vec<bool> {
    let (w, h) = (flat.w, flat.h);
    let (t, weak, seed) = (thresh / 100.0, 0.75f32.max(thresh / 100.0), 0.45);
    let seeds: Vec<bool> = flat.px.iter().map(|&v| v < seed).collect();
    let r = 2isize;
    let mut out = vec![false; w * h];
    for y in 0..h {
        for x in 0..w {
            let v = flat.px[y * w + x];
            out[y * w + x] = v < t
                || (v < weak
                    && (-r..=r).any(|dy| (-r..=r).any(|dx| {
                        let (yy, xx) = (y as isize + dy, x as isize + dx);
                        dx * dx + dy * dy <= r * r + 1 // ImageMagick Disk:2 includes the (±1,±2) pixels
                            && yy >= 0 && xx >= 0 && (yy as usize) < h && (xx as usize) < w
                            && seeds[yy as usize * w + xx as usize]
                    })));
        }
    }
    out
}

/// Area-average downsample by an integer factor (edge remainder dropped).
fn downsample(g: &Img, k: usize) -> Img {
    if k == 1 {
        return g.clone();
    }
    let (w, h) = (g.w / k, g.h / k);
    let mut px = vec![0.0; w * h];
    for y in 0..h * k {
        for x in 0..w * k {
            px[(y / k) * w + x / k] += g.px[y * g.w + x];
        }
    }
    let n = (k * k) as f32;
    px.iter_mut().for_each(|v| *v /= n);
    Img { w, h, px }
}

/// Quarter turn clockwise, `deg` in 0/90/180/270 (ImageMagick -rotate).
fn rot90(g: &Img, deg: u32) -> Img {
    let (w, h) = (g.w, g.h);
    match deg {
        90 => Img { w: h, h: w, px: (0..w * h).map(|i| { let (x, y) = (i % h, i / h); g.px[(h - 1 - x) * w + y] }).collect() },
        180 => Img { w, h, px: g.px.iter().rev().copied().collect() },
        270 => Img { w: h, h: w, px: (0..w * h).map(|i| { let (x, y) = (i % h, i / h); g.px[x * w + (w - 1 - y)] }).collect() },
        _ => g.clone(),
    }
}

/// Rotate g by `deg` (positive = the content turns counter-clockwise, undoing a clockwise skew of that angle)
/// about its centre and place it centred on a cw x ch canvas of `fill`, bilinear. deg 0 = exact integer shift.
fn rotate(g: &Img, deg: f32, cw: usize, ch: usize, fill: f32) -> Img {
    let (ox, oy) = ((cw as i64 - g.w as i64) / 2, (ch as i64 - g.h as i64) / 2);
    let mut px = vec![fill; cw * ch];
    if deg.abs() < 0.01 {
        for y in 0..g.h as i64 {
            let yy = y + oy;
            if yy < 0 || yy >= ch as i64 {
                continue;
            }
            for x in 0..g.w as i64 {
                let xx = x + ox;
                if xx >= 0 && xx < cw as i64 {
                    px[yy as usize * cw + xx as usize] = g.px[y as usize * g.w + x as usize];
                }
            }
        }
        return Img { w: cw, h: ch, px };
    }
    let (s, c) = deg.to_radians().sin_cos();
    let (gcx, gcy) = (g.w as f32 / 2.0, g.h as f32 / 2.0);
    let (ccx, ccy) = (ox as f32 + gcx, oy as f32 + gcy);
    let at = |x: i64, y: i64| if x < 0 || y < 0 || x >= g.w as i64 || y >= g.h as i64 { fill } else { g.px[y as usize * g.w + x as usize] };
    for y in 0..ch {
        for x in 0..cw {
            let (u, v) = (x as f32 + 0.5 - ccx, y as f32 + 0.5 - ccy);
            let (sx, sy) = (gcx + u * c - v * s - 0.5, gcy + u * s + v * c - 0.5);
            let (x0, y0) = (sx.floor(), sy.floor());
            let (fx, fy) = (sx - x0, sy - y0);
            let (x0, y0) = (x0 as i64, y0 as i64);
            px[y * cw + x] = (at(x0, y0) * (1.0 - fx) + at(x0 + 1, y0) * fx) * (1.0 - fy)
                + (at(x0, y0 + 1) * (1.0 - fx) + at(x0 + 1, y0 + 1) * fx) * fy;
        }
    }
    Img { w: cw, h: ch, px }
}

/// The ink with pinholes closed, its connected pieces and each piece's box [x0, x1, y0, y1].
#[allow(clippy::type_complexity)]
fn closed_pieces(bits: &[bool], w: usize, h: usize) -> (Vec<bool>, Vec<u32>, Vec<(u32, f64, f64)>, Vec<[usize; 4]>) {
    let r = BAND_CLOSE;
    // close pinholes: dilate by r, sideways then down
    let mut d = vec![false; w * h];
    for y in 0..h {
        for x in 0..w {
            d[y * w + x] = bits[y * w + x.saturating_sub(r)..(x + r + 1).min(w) + y * w].contains(&true);
        }
    }
    let mut c = vec![false; w * h];
    for y in 0..h {
        for x in 0..w {
            c[y * w + x] = (y.saturating_sub(r)..(y + r + 1).min(h)).any(|k| d[k * w + x]);
        }
    }
    let (lab, comps) = components(&c, w, h);
    // bounding box per root: x0, x1, y0, y1
    let mut bb = vec![[usize::MAX, 0, usize::MAX, 0]; comps.len()];
    for y in 0..h {
        for x in 0..w {
            if c[y * w + x] {
                let b = &mut bb[lab[y * w + x] as usize];
                *b = [b[0].min(x), b[1].max(x), b[2].min(y), b[3].max(y)];
            }
        }
    }
    (c, lab, comps, bb)
}

/// #165: the same line in short pieces, none long enough for the rule below. Chain thin pieces that follow each other in an
/// outer zone and whiten a chain that spans the page, has (almost) no ink outside it and white paper inside it. Runs last,
/// on the kept ink, so what keep_box keeps and the page size do not change. Vertical only: turned a quarter, words and text
/// lines are thin pieces too.
fn clear_broken_lines(bits: &mut [bool], w: usize, h: usize, kept_h: usize) {
    let (c, lab, comps, bb) = closed_pieces(bits, w, h);
    let (wf, hf) = (w as f64, h as f64);
    let apart = |a0: usize, a1: usize, b0: usize, b1: usize| b0.saturating_sub(a1).max(a0.saturating_sub(b1)) as f64;
    let mut hit = vec![false; comps.len()];
    for right in [false, true] {
        let cand: Vec<usize> = (0..bb.len())
            .filter(|&i| {
                let b = bb[i];
                comps[i].0 > 0 && {
                    let (bw, bh) = ((b[1] - b[0] + 1) as f64, (b[3] - b[2] + 1) as f64);
                    bh >= CHAIN_PIECE_FRAC * hf && bh >= 4.0 * bw && bw < CHAIN_PIECE_WIDTH_FRAC * wf
                        && if right { b[0] as f64 > (1.0 - BAND_ZONE_FRAC) * wf } else { (b[1] as f64) < BAND_ZONE_FRAC * wf }
                }
            })
            .collect();
        let mut seen = vec![false; cand.len()];
        for s in 0..cand.len() {
            if seen[s] {
                continue;
            }
            seen[s] = true;
            let mut chain = vec![cand[s]];
            let mut k = 0;
            while k < chain.len() {
                let a = bb[chain[k]];
                for (t, &j) in cand.iter().enumerate() {
                    let b = bb[j];
                    if !seen[t] && apart(a[0], a[1], b[0], b[1]) <= CHAIN_DX_FRAC * wf && apart(a[2], a[3], b[2], b[3]) <= CHAIN_DY_FRAC * hf {
                        seen[t] = true;
                        chain.push(j);
                    }
                }
                k += 1;
            }
            let mut rows = vec![false; h];
            chain.iter().for_each(|&j| rows[bb[j][2]..=bb[j][3]].fill(true));
            let top = chain.iter().map(|&j| bb[j][2]).min().unwrap_or(0);
            let bottom = chain.iter().map(|&j| bb[j][3]).max().unwrap_or(0);
            // against the kept box, not the slot: the slot has blank paper below a short page
            let kh = kept_h as f64;
            if ((bottom - top + 1) as f64) < BAND_MIN_HEIGHT_FRAC * kh || (rows.iter().filter(|&&r| r).count() as f64) < CHAIN_COVER_FRAC * kh {
                continue;
            }
            // ink of anything else past the chain's outer side (its own short dashes lie within), or close on its inner side
            // (a picture's dark border), means it is not a line in the margin
            let outer = if right { chain.iter().map(|&j| bb[j][1]).max() } else { chain.iter().map(|&j| bb[j][0]).min() }.unwrap_or(0);
            let ink: usize = chain.iter().map(|&j| comps[j].0 as usize).sum();
            let other = |x: usize, y: usize| bits[y * w + x] && c[y * w + x] && !cand.contains(&(lab[y * w + x] as usize));
            let beyond = (0..w * h).filter(|&i| if right { i % w > outer } else { i % w < outer }).filter(|&i| other(i % w, i / w)).count();
            let gap = (CHAIN_GAP_FRAC * wf) as usize;
            let inside: usize = chain
                .iter()
                .map(|&j| {
                    let b = bb[j];
                    let xs = if right { b[0].saturating_sub(gap)..b[0] } else { b[1] + 1..(b[1] + 1 + gap).min(w) };
                    (b[2]..=b[3]).map(|y| xs.clone().filter(|&x| other(x, y)).count()).sum::<usize>()
                })
                .sum();
            if (beyond + inside) * 20 <= ink {
                chain.iter().for_each(|&j| hit[j] = true);
            }
        }
    }
    for i in 0..w * h {
        if bits[i] && c[i] && hit[lab[i] as usize] {
            bits[i] = false;
        }
    }
}

/// A spine shadow, book edge or the rules next to it (#53) is one connected piece running most of the slot height,
/// often slanted or bowed; text never is. Whiten such pieces in the outer zone of the slot.
// ponytail: whitens the piece only; a crop or an alignment step (#55) would also move the text
fn clear_vertical_bands(bits: &mut [bool], w: usize, h: usize, lone: bool) {
    let (c, lab, comps, bb) = closed_pieces(bits, w, h);
    let (wf, hf) = (w as f64, h as f64);
    let hit: Vec<bool> = bb
        .iter()
        .zip(&comps)
        .map(|(b, k)| {
            k.0 > 0 && (b[3] - b[2] + 1) as f64 >= BAND_MIN_HEIGHT_FRAC * hf && ((b[1] - b[0] + 1) as f64) < BAND_MAX_WIDTH_FRAC * wf
                && ((b[1] as f64) < BAND_ZONE_FRAC * wf || (b[0] as f64) > (1.0 - BAND_ZONE_FRAC) * wf)
        })
        .collect();
    // lone (#153): a stripe has no text outside it (a music staff or a rule inside the page has); ink of other pieces on the
    // outer side must stay under 5 % of the stripe's own ink
    let mut hit = hit;
    if lone {
        let mut beyond = vec![0usize; comps.len()];
        for y in 0..h {
            for x in 0..w {
                let i = y * w + x;
                if bits[i] && c[i] && !hit[lab[i] as usize] {
                    for (j, b) in bb.iter().enumerate().filter(|(j, _)| hit[*j]) {
                        if (x < b[0] && (b[1] as f64) < BAND_ZONE_FRAC * wf) || (x > b[1] && (b[0] as f64) > (1.0 - BAND_ZONE_FRAC) * wf) {
                            beyond[j] += 1;
                        }
                    }
                }
            }
        }
        // three or more such pieces side by side are the lines of a music staff, not a stripe
        let mid: Vec<usize> = (0..hit.len()).filter(|&j| hit[j]).collect();
        let staff = |j: usize| mid.iter().filter(|&&k| (bb[k][0] + bb[k][1]).abs_diff(bb[j][0] + bb[j][1]) as f64 <= 0.16 * wf).count() >= 3;
        for j in 0..hit.len() {
            hit[j] = hit[j] && beyond[j] * 20 <= comps[j].0 as usize && !staff(j);
        }
    }
    for i in 0..w * h {
        if bits[i] && c[i] && hit[lab[i] as usize] {
            bits[i] = false;
        }
    }
}

/// Scanner-edge stripes (#153): the vertical rule above, and the same rule turned a quarter: a thin piece running most of the
/// slot width in the top or bottom zone (Behrendt p10) is whitened. Done on the transposed map, so one rule serves both.
fn clear_edge_bands(bits: &mut [bool], w: usize, h: usize) {
    clear_vertical_bands(bits, w, h, false);
    let mut t: Vec<bool> = (0..w * h).map(|i| bits[(i % h) * w + i / h]).collect();
    clear_vertical_bands(&mut t, h, w, true);
    for i in 0..w * h {
        bits[(i % h) * w + i / h] = t[i];
    }
}

/// Sub-image [x0,x1) x [y0,y1), clamped to the image.
fn crop(g: &Img, [x0, y0, x1, y1]: [i64; 4]) -> Img {
    let cl = |v: i64, m: usize| v.clamp(0, m as i64) as usize;
    let (x0, x1, y0, y1) = (cl(x0, g.w), cl(x1, g.w), cl(y0, g.h), cl(y1, g.h));
    let (w, h) = (x1.saturating_sub(x0), y1.saturating_sub(y0));
    Img { w, h, px: (y0..y0 + h).flat_map(|y| g.px[y * g.w + x0..y * g.w + x0 + w].iter().copied()).collect() }
}

/// Skew of the text lines in degrees (positive = lines fall to the right), projection-profile method
/// (Postl): the angle whose row projection of the ink is sharpest (largest sum of squared differences between
/// neighbouring rows; plain squared counts plateau over ~0.1° for thick lines).
/// Coarse 0.25° steps over ±SKEW_MAX_DEG, then 0.025° around the best.
// ponytail: O(ink pixels x angles), ~80+20 angles; subsample the ink if big pages at high dpi get slow
fn skew_angle(ink: &[bool], w: usize, h: usize) -> f32 {
    let cx = w as f32 / 2.0;
    let pts: Vec<(f32, f32)> = (0..w * h).filter(|&i| ink[i]).map(|i| ((i % w) as f32 - cx, (i / w) as f32)).collect();
    if pts.len() < 100 {
        return 0.0;
    }
    let off = (cx * SKEW_MAX_DEG.to_radians().tan()).ceil() + 1.0;
    let mut bins = vec![0u32; h + 2 * off as usize + 2];
    let mut score = |deg: f32| {
        let t = deg.to_radians().tan();
        bins.iter_mut().for_each(|b| *b = 0);
        for &(x, y) in &pts {
            bins[(y - x * t + off) as usize] += 1;
        }
        bins.windows(2).map(|p| (p[1] as f64 - p[0] as f64).powi(2)).sum::<f64>()
    };
    // Middle of the best plateau: near the true angle the bins only change once a line end moves a whole pixel.
    let best = |score: &mut dyn FnMut(f32) -> f64, lo: f32, step: f32, n: i32| {
        let s: Vec<(f32, f64)> = (0..=n).map(|k| lo + k as f32 * step).map(|a| (a, score(a))).collect();
        let m = s.iter().map(|p| p.1).fold(f64::MIN, f64::max);
        let top: Vec<f32> = s.iter().filter(|p| p.1 == m).map(|p| p.0).collect();
        (top[0] + top[top.len() - 1]) / 2.0
    };
    let a = best(&mut score, -SKEW_MAX_DEG, 0.25, (2.0 * SKEW_MAX_DEG / 0.25) as i32);
    best(&mut score, a - 0.25, 0.025, 20)
}

/// Quantise a mean to 8 bit like ImageMagick's `-depth 8` does before the awk sees it.
fn q8(v: f64) -> f64 {
    (v * 255.0).round() / 255.0
}

/// Text-block bounds [x0, y0, x1, y1) of an ink map: rows first, then columns inside the row range
/// (port of pdfable.sh content_box, see docs/lessons.md 1, 4, 6, 6b).
fn content_box(ink: &[bool], w: usize, h: usize, band: bool, px_per_mm: f64) -> [usize; 4] {
    let rows: Vec<f64> = (0..h).map(|y| q8(ink[y * w..(y + 1) * w].iter().filter(|&&b| b).count() as f64 / w as f64)).collect();
    let (max_h, seg) = ((BAND_TEXT_MAX_H_MM * px_per_mm).round() as i64, (BAND_TEXT_SEG_MM * px_per_mm).round() as usize);
    // #91: rows s0..=e1 look like text: short, and little of the ink in long horizontal segments
    let text = |s0: i64, e1: i64| {
        if e1 - s0 + 1 > max_h {
            return false;
        }
        let (mut ink_px, mut long_px) = (0usize, 0usize);
        for y in s0 as usize..=e1 as usize {
            let mut run = 0;
            for x in 0..=w {
                if x < w && ink[y * w + x] {
                    run += 1;
                    ink_px += 1;
                } else if run > 0 {
                    if run >= seg {
                        long_px += run;
                    }
                    run = 0;
                }
            }
        }
        ink_px > 0 && (long_px as f64) <= BAND_TEXT_LONG * ink_px as f64
    };
    let (y0, ht) = axis_box(&rows, band, &text);
    let sc = ht as f64 / h as f64;
    let mut cnt = vec![0usize; w];
    for y in y0..y0 + ht {
        for x in 0..w {
            cnt[x] += ink[y * w + x] as usize;
        }
    }
    let cols: Vec<f64> = cnt.iter().map(|&c| q8(c as f64 / ht as f64) * sc).collect();
    let (x0, wd) = axis_box(&cols, band, &|_, _| false);
    [x0, y0, x0 + wd, y0 + ht]
}

/// One axis of content_box: (first, length). Literal port of the awk, including its integer truncations.
fn axis_box(dens: &[f64], band_rule: bool, text: &dyn Fn(i64, i64) -> bool) -> (usize, usize) {
    let n = dens.len() as i64;
    let nf = n as f64;
    let ok = |i: i64, lo: f64| i >= 0 && i < n && dens[i as usize] >= lo && dens[i as usize] <= CROP_MAX_DENSITY;
    let gap = (CROP_RUN_GAP * nf) as i64;
    let minrun = (CROP_MIN_RUN * nf) as i64;
    let e0 = (CROP_EDGE_FRAC * nf) as i64;
    let fin = (nf - 1.0 - CROP_EDGE_FRAC * nf) as i64 + 1;
    let (mut rs, mut re) = (-1i64, 0i64);
    let mut all: Option<(i64, i64)> = None;
    let mut runs: Vec<(i64, i64)> = vec![];
    for i in e0..=fin {
        if i < fin && ok(i, CROP_MIN_DENSITY) {
            if rs < 0 {
                rs = i;
            }
            re = i;
            continue;
        }
        if rs >= 0 && (i - re > gap || i == fin) {
            all = Some((all.map_or(rs, |a| a.0), re));
            if re - rs + 1 >= minrun {
                runs.push((rs, re));
            }
            rs = -1;
        }
    }
    let band = (CROP_BAND_FRAC * nf) as i64;
    let (mut lo_lim, mut hi_lim) = (e0, n - 1 - e0);
    if band_rule && runs.len() >= 2 && runs[0].1 <= band {
        if runs[0].0 > e0 && text(runs[0].0, runs[0].1) {
            lo_lim = lo_lim.max(runs[0].0 - (CROP_PAD_FRAC * nf) as i64);
        } else {
            lo_lim = runs[0].1 + 1;
            runs.remove(0);
        }
    }
    if band_rule && runs.len() >= 2 && runs.last().unwrap().0 >= n - 1 - band {
        let r = *runs.last().unwrap();
        if r.1 < n - 1 - e0 && text(r.0, r.1) {
            hi_lim = hi_lim.min(r.1 + (CROP_PAD_FRAC * nf) as i64);
        } else {
            hi_lim = r.0 - 1;
            runs.pop();
        }
    }
    let block = if runs.is_empty() { all } else { Some((runs[0].0, runs.last().unwrap().1)) };
    let (mut first, mut last) = match block {
        None => (0, n - 1),
        Some((f0, l0)) => {
            let (mut f, mut l) = (f0, l0);
            let near = CROP_NEAR_FRAC * nf;
            let mut i = f0 - 1;
            while i as f64 >= f0 as f64 - near && i >= lo_lim {
                if ok(i, CROP_NEAR_DENSITY) {
                    f = i;
                }
                i -= 1;
            }
            let mut i = l0 + 1;
            while i as f64 <= l0 as f64 + near && i <= hi_lim {
                if ok(i, CROP_NEAR_DENSITY) {
                    l = i;
                }
                i += 1;
            }
            (f, l)
        }
    };
    first = ((first as f64 - CROP_PAD_FRAC * nf).trunc() as i64).max(0);
    last = ((last as f64 + CROP_PAD_FRAC * nf).trunc() as i64).min(n - 1);
    if lo_lim > e0 && first < lo_lim {
        first = lo_lim;
    }
    if hi_lim < n - 1 - e0 && last > hi_lim {
        last = hi_lim;
    }
    (first as usize, (last - first + 1) as usize)
}

/// Gutter of a double page from a flattened image: Some((x, width)) or None. Port of bash ink_profile + its awk:
/// column profile over GRID_ROWS bands (top/bottom shaved), widest ink-free run in the centre window, else the
/// deepest valley of the smoothed ink count. The centre window is 20-80 % of the text box's columns x0..x1, not of
/// the whole photo: flattening turns a dark table white, and the gap between its edge and the page was the widest
/// ink-free run in the photo's centre window (f6, #46). Widths stay fractions of the page (a box-relative width limit
/// turned a blank facing page on f3 p2 into a valley cut).
fn gutter(flat: &Img, (x0, x1): (usize, usize)) -> Option<(usize, usize)> {
    let (w, h) = (flat.w, flat.h);
    let shave = (h as f64 * GUTTER_EDGE_SHAVE) as usize;
    let hh = h - 2 * shave;
    // Area average per band. Bash uses -resize (Lanczos); a Lanczos port matched it better per pixel but picked a
    // gutter 243 px off on skewed p21 (two near-equal ink-free runs), the area average stays within 5 px (#29).
    let mut cnt = vec![0u32; w];
    for b in 0..GRID_ROWS {
        let (r0, r1) = (shave + b * hh / GRID_ROWS, shave + (b + 1) * hh / GRID_ROWS);
        for x in 0..w {
            let s: f32 = (r0..r1).map(|y| flat.px[y * w + x]).sum();
            if ((s / (r1 - r0) as f32) * 255.0).round() < GUTTER_INK_THRESH {
                cnt[x] += 1;
            }
        }
    }
    let ink: Vec<bool> = cnt.iter().map(|&c| c >= GUTTER_MIN_INK_ROWS).collect();
    let wf = w as f64;
    let bw = (x1 - x0) as f64;
    let (lo, hi) = ((x0 as f64 + bw * GUTTER_SEARCH_LO) / wf, (x0 as f64 + bw * GUTTER_SEARCH_HI) / wf);

    let valley = || {
        let sw = ((wf * 0.003) as i64).max(1);
        let sm: Vec<f64> = (0..w as i64)
            .map(|x| {
                let r = (x - sw).max(0)..=(x + sw).min(w as i64 - 1);
                let n = r.clone().count() as f64;
                r.map(|k| cnt[k as usize] as f64).sum::<f64>() / n
            })
            .collect();
        let (mut best, mut bx) = (1e9, -1i64);
        for x in (wf * lo) as i64..=(wf * hi) as i64 {
            if sm[x as usize] < best {
                (best, bx) = (sm[x as usize], x);
            }
        }
        let (a1, a2) = ((wf * 0.03) as i64, (wf * 0.15) as i64);
        let side = |r: std::ops::RangeInclusive<i64>| {
            let v: Vec<f64> = r.filter(|&k| k >= 0 && k < w as i64).map(|k| sm[k as usize]).collect();
            (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64)
        };
        let (Some(lb), Some(rb)) = (side(bx - a2..=bx - a1), side(bx + a1..=bx + a2)) else { return None };
        let r = GUTTER_VALLEY_RATIO;
        (bx >= 0 && best <= r * lb && best <= r * rb && lb > 0.0 && rb > 0.0).then_some((bx as usize, 0))
    };

    let (mut bestlen, mut best) = (-1i64, None);
    let mut start: Option<usize> = None;
    for x in 0..=w {
        if x < w && !ink[x] {
            start.get_or_insert(x);
        } else if let Some(rs) = start.take() {
            let re = x - 1;
            let mid = (rs + re) as f64 / 2.0 / wf;
            if mid >= lo && mid <= hi && (re - rs) as i64 > bestlen {
                (bestlen, best) = ((re - rs) as i64, Some((rs, re)));
            }
        }
    }
    let Some((bs, be)) = best else { return valley() };
    let (gx, gw) = ((bs + be) / 2, be - bs);
    let half = w / 2;
    let li = ink[..half].iter().filter(|&&b| b).count() as f64 / half as f64;
    let ri = ink[half..].iter().filter(|&&b| b).count() as f64 / (w - half) as f64;
    let (gf, gwf) = (gx as f64 / wf, gw as f64 / wf);
    let ok = gf >= lo && gf <= hi && gwf >= GUTTER_MIN_WIDTH_FRAC && gwf <= GUTTER_MAX_WIDTH_FRAC
        && li >= GUTTER_MIN_INK_FRAC && ri >= GUTTER_MIN_INK_FRAC;
    if ok { Some((gx, gw)) } else { valley() }
}

/// Tesseract OSD quarter turn (0/90/180/270), like bash rotate_page. Only with PDFABLE_OSD=tesseract; `osd_own` is the default (#30).
fn osd(g: &Img) -> u32 {
    let path = std::env::temp_dir().join(format!("pdfable-osd-{}-{:p}.pgm", std::process::id(), g));
    let mut f = format!("P5 {} {} 255\n", g.w, g.h).into_bytes();
    f.extend(g.px.iter().map(|&v| (v * 255.0).round() as u8));
    if std::fs::write(&path, f).is_err() {
        return 0;
    }
    let out = std::process::Command::new("tesseract").arg(&path).args(["stdout", "--psm", "0"]).output();
    let _ = std::fs::remove_file(&path);
    let Ok(out) = out else { return 0 };
    let s = String::from_utf8_lossy(&out.stdout);
    let field = |k: &str| s.lines().find_map(|l| l.strip_prefix(k)).map(|v| v.trim().to_string());
    let deg: u32 = field("Rotate:").and_then(|v| v.parse().ok()).unwrap_or(0);
    let conf: f32 = field("Orientation confidence:").and_then(|v| v.parse().ok()).unwrap_or(0.0);
    if deg != 0 && conf >= OSD_MIN_CONFIDENCE { deg } else { 0 }
}

/// Orientation without Tesseract (#30): (quarter turn like `osd`, confidence). Two stages on flattened darkness maps:
/// the axis from the sharpness of row vs column profiles (coarse, `ka`), then the direction along that axis (`kd`).
fn osd_own(g: &Img, ka: usize, kd: usize, tile: usize) -> (u32, f32) {
    let (q, ratio, asym) = osd_parts(g, ka, kd, tile);
    (q, ratio * asym.abs())
}

/// `osd_own` before the confidence is formed: (quarter turn, axis ratio, direction score). `--osd-eval` prints both.
fn osd_parts(g: &Img, ka: usize, kd: usize, tile: usize) -> (u32, f32, f32) {
    let dark = |k: usize| {
        let f = flatten(&downsample(g, k), BLUR_SIGMA / k as f32);
        Img { w: f.w, h: f.h, px: f.px.iter().map(|&v| 1.0 - v).collect() }
    };
    let a = dark(ka);
    // Tiles with a row or column darker than text lines get (pictures, dark table or book edge in a photo, #45) are
    // left out: their edges would outweigh the text.
    let dense = |p: &[f64]| p.iter().any(|&v| v > OSD_DARK_MAX);
    let (pr, pc): (Vec<_>, Vec<_>) =
        profiles(&a, true, tile).into_iter().zip(profiles(&a, false, tile)).filter(|(r, c)| !dense(r) && !dense(c)).unzip();
    if pr.is_empty() {
        return (0, 0.0, 0.0); // nothing text-like (full-bleed picture): no evidence, and 0/0 would make the ratio NaN -> 1e3
    }
    let (sr, sc) = (sharp(&pr), sharp(&pc));
    let rows = sr >= sc;
    let d = dark(kd);
    let d = if rows { d } else { rot90(&d, 90) };
    let asym = direction(&profiles(&d, true, tile * ka / kd));
    let q = match (rows, asym < 0.0) { (true, false) => 0, (true, true) => 180, (false, false) => 90, (false, true) => 270 };
    (q, (if rows { sr / sc } else { sc / sr }).min(1e3) as f32, asym as f32)
}

/// Ink per row (rows = true) or per column of every `l` x `l` tile inside the page's central 90 % (scanner borders
/// out). Tiles, not whole-page profiles: skew smears a page-wide profile, and rows and columns get equal sample counts
/// so neither is favoured by noise.
fn profiles(g: &Img, rows: bool, l: usize) -> Vec<Vec<f64>> {
    let (x0, y0) = (g.w / 20, g.h / 20);
    let mut out = vec![];
    for ty in (y0..g.h - y0).step_by(l).filter(|t| t + l <= g.h - y0) {
        for tx in (x0..g.w - x0).step_by(l).filter(|t| t + l <= g.w - x0) {
            out.push((0..l).map(|i| (0..l).map(|j| {
                let (x, y) = if rows { (tx + j, ty + i) } else { (tx + i, ty + j) };
                g.px[y * g.w + x] as f64
            }).sum::<f64>() / l as f64).collect());
        }
    }
    out
}

/// Sum of squared steps of the profiles, relative to their energy: high for sharp text lines, low for smooth ones.
fn sharp(ps: &[Vec<f64>]) -> f64 {
    let d: f64 = ps.iter().flat_map(|p| p.windows(2)).map(|w| (w[1] - w[0]).powi(2)).sum();
    d / ps.iter().flatten().map(|v| v * v).sum::<f64>().max(1e-12)
}

/// > 0 for upright Latin text (rows top to bottom): per text line (between local minima of the smoothed profile),
/// the ink above the x-height band (ascenders, capitals) outweighs the ink below the baseline (descenders).
/// "Lines" peaking above OSD_DARK_MAX are dark edges, not text: a book edge at the bottom of a photo reads as one
/// huge descender and turned whole documents by 180° (#45).
/// Tried first and dropped: steps down in density outweigh steps up (docs/rust-port.md section 3).
fn direction(ps: &[Vec<f64>]) -> f64 {
    let (mut above, mut below) = (0.0, 0.0);
    for p in ps {
        let sm: Vec<f64> = (0..p.len()).map(|i| p[i.saturating_sub(1)..(i + 2).min(p.len())].iter().sum::<f64>() / 3.0).collect();
        let mut a = 0;
        while a + 1 < sm.len() {
            let mut b = a + 1;
            while b + 1 < sm.len() && !(sm[b] <= sm[b - 1] && sm[b] < sm[b + 1] && b - a >= 3) {
                b += 1;
            }
            let m = sm[a..=b].iter().cloned().fold(0.0, f64::max);
            if m > 0.02 && m <= OSD_DARK_MAX {
                let hi: Vec<usize> = (a..=b).filter(|&i| sm[i] >= 0.5 * m).collect();
                above += p[a..hi[0]].iter().sum::<f64>();
                below += p[hi[hi.len() - 1] + 1..=b].iter().sum::<f64>();
            }
            a = b;
        }
    }
    (above - below) / (above + below).max(1e-12)
}

/// #30 measurement: every page, upright (by Tesseract) and turned 0/90/180/270, own detector vs the truth.
fn osd_eval(data: &Arc<Vec<u8>>, n: usize) {
    let ev = |k: &str, d: usize| std::env::var(k).ok().and_then(|s| s.parse().ok()).unwrap_or(d);
    let (ka, kd, tile) = (ev("PDFABLE_OSDKA", OSD_KA), ev("PDFABLE_OSDKD", OSD_KD), ev("PDFABLE_OSDTILE", OSD_TILE));
    let tess = std::env::var_os("EVAL_TESS").is_some();
    let upright = std::env::var_os("EVAL_UPRIGHT").is_some(); // pages known to be upright (#45): no Tesseract truth
    let rows = par_pages(data, n, |p, i| {
        let (g, _) = page_gray(p, 300.0, false);
        let g = Img { w: g.w as usize, h: g.h as usize, px: g.px.iter().map(|&v| v as f32 / 255.0).collect() };
        let up = if upright { g } else { rot90(&g, osd(&g)) };
        (0..4).map(|q| {
            let r = q * 90;
            let x = rot90(&up, r);
            let t0 = Instant::now();
            let (d, ratio, asym) = osd_parts(&x, ka, kd, tile);
            let c = ratio * asym.abs();
            let own_ms = t0.elapsed().as_millis();
            let (t, tms) = if tess { let t0 = Instant::now(); (osd(&x) as i64, t0.elapsed().as_millis()) } else { (-1, 0) };
            let l = format!(
                "page {} turn {r} expect {} own {d} conf {c:.2} ratio {ratio:.2} asym {asym:.3} own_ms {own_ms} tess {t} tess_ms {tms}",
                i + 1,
                (360 - r) % 360
            );
            (l, d, c)
        }).collect::<Vec<_>>()
    });
    // #52: document = all pages turned the same way; a page under the gate takes the majority of the confident ones.
    for q in 0..4 {
        let vote = majority_turn(rows.iter().map(|r| &r[q]).filter(|x| x.2 >= OSD_OWN_MIN_CONFIDENCE).map(|x| x.1));
        for r in &rows {
            let (l, d, c) = &r[q];
            println!("{l} final {}", if *c >= OSD_OWN_MIN_CONFIDENCE { *d } else { vote });
        }
    }
}

/// #43 measurement, no rules: candidate picture-vs-text signals for every page and every DET_TILE square of it, one
/// TSV line each, for any number of PDFs. The page is always rendered (colour is needed); the ink map is the
/// flatten + hysteresis map of the output path. Join with the labels outside (docs/rust-port.md section 4).
const DET_TILE: usize = 320;
const DET_SIGNALS: [&str; 11] =
    ["hasler", "nongrey20", "nongrey60", "lum_std", "midtone", "entropy", "ink", "cc_per_mpx", "cc_med_area", "cc_big_frac", "edge"];

fn detect_eval(files: &[String]) {
    println!("#file\tpage\tscope\tx0\ty0\tx1\ty1\tW\tH\t{}", DET_SIGNALS.join("\t"));
    for f in files {
        let data = Arc::new(std::fs::read(f).unwrap_or_else(|e| die(&format!("{f}: {e}"))));
        let n = Pdf::new(data.clone()).unwrap_or_else(|e| die(&format!("{f}: {e:?}"))).pages().len();
        let name = std::path::Path::new(f).file_name().map_or(f.clone(), |s| s.to_string_lossy().into_owned());
        for l in par_pages(&data, n, detect_page).into_iter().flatten() {
            println!("{name}\t{l}");
        }
    }
}

fn detect_page(page: &Page, i: usize) -> Vec<String> {
    let (pw, ph) = page.render_dimensions();
    let s = 300.0f32 / 72.0;
    let (w, h) = ((pw * s).ceil() as usize, (ph * s).ceil() as usize);
    let rs = RenderSettings { x_scale: s, y_scale: s, width: Some(w as u16), height: Some(h as u16), bg_color: WHITE };
    let pix = render(page, &RenderCache::new(), &InterpreterSettings::default(), &rs);
    let rgb: Vec<[u8; 3]> = pix.data().iter().map(|p| [p.r, p.g, p.b]).collect();
    let lum: Vec<f32> = rgb.iter().map(|p| (p[0] as f32 * 0.299 + p[1] as f32 * 0.587 + p[2] as f32 * 0.114) / 255.0).collect();
    let img = Img { w, h, px: lum };
    let ink = hyst(&flatten(&img, BLUR_SIGMA), 60.0);
    let (lab, comps) = components(&ink, w, h);
    let lum = &img.px;

    let sig = |x0: usize, y0: usize, x1: usize, y1: usize| -> String {
        let (mut n, mut rg, mut rg2, mut yb, mut yb2, mut ng20, mut ng60) = (0f64, 0f64, 0f64, 0f64, 0f64, 0f64, 0f64);
        let (mut l1, mut l2, mut mid, mut edge, mut inks, mut big) = (0f64, 0f64, 0f64, 0f64, 0f64, 0f64);
        let mut hist = [0f64; 64];
        for y in y0..y1 {
            for x in x0..x1 {
                let k = y * w + x;
                let [r, g, b] = rgb[k].map(|v| v as f64);
                let (d1, d2) = (r - g, 0.5 * (r + g) - b);
                let c = r.max(g).max(b) - r.min(g).min(b);
                n += 1.0;
                (rg, rg2, yb, yb2) = (rg + d1, rg2 + d1 * d1, yb + d2, yb2 + d2 * d2);
                ng20 += (c >= 20.0) as u8 as f64;
                ng60 += (c >= 60.0) as u8 as f64;
                let l = lum[k] as f64;
                (l1, l2) = (l1 + l, l2 + l * l);
                mid += (0.2..=0.8).contains(&l) as u8 as f64;
                hist[((l * 64.0) as usize).min(63)] += 1.0;
                if ink[k] {
                    inks += 1.0;
                    big += (comps[lab[k] as usize].0 >= 2000) as u8 as f64;
                }
                if x > 0 && y > 0 && x + 1 < w && y + 1 < h {
                    let (gx, gy) = ((lum[k + 1] - lum[k - 1]) as f64, (lum[k + w] - lum[k - w]) as f64);
                    edge += (gx * gx + gy * gy > 0.04) as u8 as f64;
                }
            }
        }
        let (mrg, myb) = (rg / n, yb / n);
        let hasler = ((rg2 / n - mrg * mrg).max(0.0) + (yb2 / n - myb * myb).max(0.0)).sqrt() + 0.3 * (mrg * mrg + myb * myb).sqrt();
        let entropy: f64 = hist.iter().filter(|&&c| c > 0.0).map(|&c| -(c / n) * (c / n).log2()).sum();
        let mut areas: Vec<u32> = comps
            .iter()
            .filter(|c| c.0 > 0 && (c.1 / c.0 as f64) >= x0 as f64 && (c.1 / c.0 as f64) < x1 as f64 && (c.2 / c.0 as f64) >= y0 as f64 && (c.2 / c.0 as f64) < y1 as f64)
            .map(|c| c.0)
            .collect();
        areas.sort_unstable();
        let med = areas.get(areas.len() / 2).copied().unwrap_or(0);
        let v = [
            hasler, ng20 / n, ng60 / n, (l2 / n - (l1 / n).powi(2)).max(0.0).sqrt(), mid / n, entropy, inks / n,
            areas.len() as f64 / (n / 1e6), med as f64, big / inks.max(1.0), edge / n,
        ];
        format!("{x0}\t{y0}\t{x1}\t{y1}\t{w}\t{h}\t{}", v.iter().map(|x| format!("{x:.4}")).collect::<Vec<_>>().join("\t"))
    };

    let mut out = vec![format!("{}\tpage\t{}", i + 1, sig(0, 0, w, h))];
    for y in (0..h).step_by(DET_TILE) {
        for x in (0..w).step_by(DET_TILE) {
            let (x1, y1) = ((x + DET_TILE).min(w), (y + DET_TILE).min(h));
            if x1 - x >= DET_TILE / 2 && y1 - y >= DET_TILE / 2 {
                out.push(format!("{}\ttile\t{}", i + 1, sig(x, y, x1, y1)));
            }
        }
    }
    out
}

/// 8-connected components of `ink`: the root label of every ink pixel, and per root (area, sum x, sum y); area 0 = not a root.
fn components(ink: &[bool], w: usize, h: usize) -> (Vec<u32>, Vec<(u32, f64, f64)>) {
    fn find(p: &mut [u32], mut a: u32) -> u32 {
        while p[a as usize] != a {
            p[a as usize] = p[p[a as usize] as usize];
            a = p[a as usize];
        }
        a
    }
    let mut lab = vec![0u32; w * h];
    let mut parent: Vec<u32> = vec![];
    for y in 0..h {
        for x in 0..w {
            if !ink[y * w + x] {
                continue;
            }
            let mut near = [u32::MAX; 4];
            // Indices are built for all four neighbours before the bounds flag says which are valid: wrap on purpose, the flag guards the use.
            let up = y.wrapping_sub(1).wrapping_mul(w);
            let nb = [(x > 0, (y * w).wrapping_add(x.wrapping_sub(1))), (x > 0 && y > 0, up.wrapping_add(x.wrapping_sub(1))), (y > 0, up.wrapping_add(x)), (y > 0 && x + 1 < w, up.wrapping_add(x + 1))];
            for (j, (ok, k)) in nb.iter().enumerate() {
                if *ok && ink[*k] {
                    near[j] = find(&mut parent, lab[*k]);
                }
            }
            let m = near.iter().copied().min().unwrap();
            let l = if m == u32::MAX {
                parent.push(parent.len() as u32);
                parent.len() as u32 - 1
            } else {
                for &o in near.iter().filter(|&&o| o != u32::MAX) {
                    parent[o as usize] = m;
                }
                m
            };
            lab[y * w + x] = l;
        }
    }
    let mut comps = vec![(0u32, 0f64, 0f64); parent.len()];
    for y in 0..h {
        for x in 0..w {
            if ink[y * w + x] {
                let r = find(&mut parent, lab[y * w + x]);
                lab[y * w + x] = r;
                let c = &mut comps[r as usize];
                *c = (c.0 + 1, c.1 + x as f64, c.2 + y as f64);
            }
        }
    }
    (lab, comps)
}

/// Gaussian blur, edges clamped. A sigma-30 blur is smooth, so it is computed on a copy downsampled by k (area
/// average), with an exact kernel there, and upsampled bilinearly; sigma is reduced by the variance the box and
/// the tent add. Close to the exact full-size Gaussian (test `blur_matches_exact`) at a fraction of its work.
/// The earlier 3x box blur was off by up to 9 % at a dark page edge, which flipped crop decisions (#29).
fn gauss(src: &[f32], w: usize, h: usize, sigma: f32) -> Vec<f32> {
    let k = ((sigma / 8.0) as usize).max(1);
    if k == 1 {
        return gauss_exact(src, w, h, sigma);
    }
    // Low-res grid with a 4-sigma border of replicated edge pixels, so the clamp means the same as at full size
    // (a scan's edge band has a steep gradient in its outer rows; repeating a block average there was off by 1 %).
    let p = (4.0 * sigma / k as f32).ceil() as usize;
    let (lw, lh) = (w.div_ceil(k) + 2 * p, h.div_ceil(k) + 2 * p);
    let at = |x: usize, y: usize| src[(y.saturating_sub(p * k)).min(h - 1) * w + (x.saturating_sub(p * k)).min(w - 1)];
    let mut low = vec![0.0f32; lw * lh];
    for y in 0..lh * k {
        for x in 0..lw * k {
            low[(y / k) * lw + x / k] += at(x, y);
        }
    }
    let kf = k as f32;
    low.iter_mut().for_each(|v| *v /= kf * kf);
    let s = (sigma * sigma - kf * kf / 12.0 - kf * kf / 6.0).sqrt() / kf;
    let low = gauss_exact(&low, lw, lh, s);
    // bilinear; low-res pixel j has its centre at (j - p + 0.5) * k - 0.5
    let coord = |x: usize| {
        let u = (x as f32 + 0.5) / kf - 0.5 + p as f32;
        let j = u as usize;
        (j, j + 1, u - j as f32)
    };
    let xs: Vec<_> = (0..w).map(coord).collect();
    let mut out = vec![0.0; w * h];
    for y in 0..h {
        let (j0, j1, fy) = coord(y);
        let (r0, r1) = (&low[j0 * lw..(j0 + 1) * lw], &low[j1 * lw..(j1 + 1) * lw]);
        for (x, &(i0, i1, fx)) in xs.iter().enumerate() {
            let a = r0[i0] + (r0[i1] - r0[i0]) * fx;
            let b = r1[i0] + (r1[i1] - r1[i0]) * fx;
            out[y * w + x] = a + (b - a) * fy;
        }
    }
    out
}

/// Exact separable Gaussian, radius 4 sigma, edges clamped.
fn gauss_exact(src: &[f32], w: usize, h: usize, sigma: f32) -> Vec<f32> {
    let r = (4.0 * sigma).ceil() as isize;
    let k: Vec<f32> = (-r..=r).map(|i| (-(i * i) as f32 / (2.0 * sigma * sigma)).exp()).collect();
    let norm: f32 = k.iter().sum();
    let k: Vec<f32> = k.iter().map(|v| v / norm).collect();
    let pass = |src: &[f32], n: usize, m: usize, step: usize, lstep: usize| {
        let mut dst = vec![0.0; src.len()];
        for l in 0..m {
            for i in 0..n as isize {
                let mut acc = 0.0;
                for (j, kv) in k.iter().enumerate() {
                    let t = (i + j as isize - r).clamp(0, n as isize - 1) as usize;
                    acc += kv * src[l * lstep + t * step];
                }
                dst[l * lstep + i as usize * step] = acc;
            }
        }
        dst
    };
    let a = pass(src, w, h, 1, w);
    pass(&a, h, w, w, 1)
}

fn encode_g4(bits: &[bool], w: u32) -> Vec<u8> {
    let mut enc = fax::encoder::Encoder::new(fax::VecWriter::new());
    for row in bits.chunks_exact(w as usize) {
        enc.encode_line(row.iter().map(|&b| if b { fax::Color::Black } else { fax::Color::White }), w).unwrap();
    }
    enc.finish().unwrap().finish()
}

/// A finished output page. G4: 1-bit, page size in pt = px*72/dpi. Jpeg: the MediaBox is given (`pt`), so a 150-dpi
/// colour page can sit on the 300-dpi text canvas' page size.
enum Slot {
    G4(u32, u32, Vec<u8>),
    Jpeg { w: u32, h: u32, data: Vec<u8>, pt: (f32, f32) },
}

/// RGB -> baseline JPEG, 4:2:0, quality `q` (the encoder's default tables are the IJG ones).
fn encode_jpeg(g: &Rgb, q: u8) -> Vec<u8> {
    encode_jpeg_with(g, q, jpeg_encoder::SamplingFactor::F_2_2)
}

fn encode_jpeg_with(g: &Rgb, q: u8, sampling: jpeg_encoder::SamplingFactor) -> Vec<u8> {
    let mut out = Vec::new();
    let mut enc = jpeg_encoder::Encoder::new(&mut out, q);
    enc.set_sampling_factor(sampling);
    enc.encode(&g.px, g.w as u16, g.h as u16, jpeg_encoder::ColorType::Rgb).unwrap();
    out
}

/// A colour page (q65) for a finished RGB slot, on a page of `pt` points.
// #76: crop, split and deskew are done on bits in Pass B today; the RGB slot must have them applied before it gets here.
fn jpeg_slot(g: &Rgb, pt: (f32, f32)) -> Slot {
    Slot::Jpeg { w: g.w, h: g.h, data: encode_jpeg(g, 65), pt }
}

#[cfg(test)]
fn write_pdf(pages: &[(u32, u32, Vec<u8>)], dpi: f32) -> Vec<u8> {
    let slots: Vec<Slot> = pages.iter().map(|(w, h, g4)| Slot::G4(*w, *h, g4.clone())).collect();
    write_slots(&slots, dpi, &[], &[])
}

/// #113: one line of MinerU text and its box in the page's own points (origin top-left).
struct TextLine {
    s: Vec<u8>, // WinAnsi bytes
    b: [f32; 4], // x0 y0 x1 y1
}

/// WinAnsi byte of a char, None when the font has none (ponytail: no embedded font + ToUnicode for the rest).
fn winansi(c: char) -> Option<u8> {
    Some(match c {
        ' '..='~' | '\u{a0}'..='\u{ff}' => c as u8,
        '\u{2018}' => 0x91, '\u{2019}' => 0x92, '\u{201c}' => 0x93, '\u{201d}' => 0x94,
        '\u{2022}' => 0x95, '\u{2013}' => 0x96, '\u{2014}' => 0x97, '\u{2026}' => 0x85, '\u{20ac}' => 0x80,
        _ => return None,
    })
}

enum J {
    Num(f64),
    Str(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
    Other,
}

impl J {
    fn get(&self, k: &str) -> Option<&J> {
        if let J::Obj(o) = self { o.iter().find(|(n, _)| n == k).map(|(_, v)| v) } else { None }
    }
    fn arr(&self, k: &str) -> &[J] {
        if let Some(J::Arr(a)) = self.get(k) { a } else { &[] }
    }
    fn str(&self, k: &str) -> &str {
        if let Some(J::Str(s)) = self.get(k) { s } else { "" }
    }
    fn nums(&self, k: &str) -> Option<Vec<f32>> {
        let a: Vec<f32> = self.arr(k).iter().filter_map(|v| if let J::Num(n) = v { Some(*n as f32) } else { None }).collect();
        (a.len() == 2 || a.len() == 4).then_some(a)
    }
}

/// Minimal JSON reader for layout.json (no serde in the tree); None on malformed input.
fn json(s: &[u8]) -> Option<J> {
    fn ws(s: &[u8], i: &mut usize) {
        while s.get(*i).is_some_and(|c| c.is_ascii_whitespace()) {
            *i += 1;
        }
    }
    fn hex4(s: &[u8], i: &mut usize) -> Option<u32> {
        let v = u32::from_str_radix(std::str::from_utf8(s.get(*i..*i + 4)?).ok()?, 16).ok()?;
        *i += 4;
        Some(v)
    }
    fn string(s: &[u8], i: &mut usize) -> Option<String> {
        *i += 1;
        let mut out = vec![];
        loop {
            let c = *s.get(*i)?;
            *i += 1;
            match c {
                b'"' => return String::from_utf8(out).ok(),
                b'\\' => {
                    let e = *s.get(*i)?;
                    *i += 1;
                    let ch = match e {
                        b'n' => '\n', b't' => '\t', b'r' => '\r', b'b' => '\u{8}', b'f' => '\u{c}',
                        b'u' => {
                            let mut u = hex4(s, i)?;
                            if (0xd800..0xdc00).contains(&u) && s.get(*i..*i + 2) == Some(b"\\u") {
                                *i += 2;
                                u = 0x10000 + ((u - 0xd800) << 10) + (hex4(s, i)?.wrapping_sub(0xdc00) & 0x3ff);
                            }
                            char::from_u32(u).unwrap_or('\u{fffd}')
                        }
                        c => c as char,
                    };
                    out.extend(ch.to_string().as_bytes());
                }
                c => out.push(c),
            }
        }
    }
    fn val(s: &[u8], i: &mut usize) -> Option<J> {
        ws(s, i);
        match *s.get(*i)? {
            b'"' => string(s, i).map(J::Str),
            b'[' | b'{' => {
                let obj = s[*i] == b'{';
                *i += 1;
                let (mut a, mut o) = (vec![], vec![]);
                loop {
                    ws(s, i);
                    match *s.get(*i)? {
                        b']' | b'}' => break *i += 1,
                        b',' => *i += 1,
                        _ if obj => {
                            let k = string(s, i)?;
                            ws(s, i);
                            (*s.get(*i)? == b':').then_some(())?;
                            *i += 1;
                            o.push((k, val(s, i)?));
                        }
                        _ => a.push(val(s, i)?),
                    }
                }
                Some(if obj { J::Obj(o) } else { J::Arr(a) })
            }
            _ => {
                let j = *i;
                while s.get(*i).is_some_and(|c| !b",]} \n\r\t".contains(c)) {
                    *i += 1;
                }
                Some(std::str::from_utf8(&s[j..*i]).ok()?.parse().map_or(J::Other, J::Num))
            }
        }
    }
    let mut i = 0;
    val(s, &mut i)
}

/// MinerU's "line" is a whole paragraph in some backends (hybrid on a scan). Cut a box that is too tall for one line into rows
/// at spaces: k rows where k rows of n/k chars at 0.5 em fit the box, ie k = sqrt(0.5 n h / w). A true single line gives 1.
fn rows(s: Vec<u8>, b: [f32; 4]) -> Vec<TextLine> {
    let (n, w, h) = (s.len() as f32, (b[2] - b[0]).max(1.0), (b[3] - b[1]).max(1.0));
    let k = ((0.5 * n * h / w).sqrt().round() as usize).clamp(1, s.len().max(1));
    let (per, rh) = (n / k as f32, h / k as f32);
    let (mut out, mut i) = (vec![], 0);
    for r in 0..k {
        let end = if r + 1 == k { s.len() } else { // break at the space nearest the even split
            let t = ((r + 1) as f32 * per) as usize;
            (1..s.len()).filter(|&j| s[j] == b' ').min_by_key(|&j| j.abs_diff(t)).filter(|&j| j > i).unwrap_or(t.max(i + 1).min(s.len()))
        };
        let row: Vec<u8> = s[i..end].iter().copied().collect::<Vec<_>>();
        let row = row.trim_ascii().to_vec();
        if !row.is_empty() {
            let x1 = if r + 1 == k { b[0] + w * (row.len() as f32 / per).min(1.0) } else { b[2] };
            out.push(TextLine { s: row, b: [b[0], b[1] + r as f32 * rh, x1, b[1] + (r + 1) as f32 * rh] });
        }
        i = end;
    }
    out
}

/// Every line under a block (nested `blocks` occur in image and table blocks); text spans only, so table HTML and equations are skipped.
fn block_lines(b: &J, out: &mut Vec<TextLine>, skipped: &mut usize) {
    for l in b.arr("lines") {
        let txt: String = l.arr("spans").iter().filter(|s| s.str("type") == "text").map(|s| s.str("content")).collect();
        let Some(bb) = l.nums("bbox").filter(|b| b.len() == 4) else { continue };
        let s: Vec<u8> = txt.trim().chars().filter_map(|c| winansi(c).or_else(|| { *skipped += 1; None })).collect();
        out.extend(rows(s, [bb[0], bb[1], bb[2], bb[3]]));
    }
    b.arr("blocks").iter().for_each(|c| block_lines(c, out, skipped));
}

/// The invisible text per output page, from layout.json files given in page order. Page count mismatch: no layer at all;
/// page size mismatch (> 2 pt): no layer on that page. Both warn on stderr.
fn mineru_text(files: &[String], slots: &[Slot], dpi: f32) -> Vec<Vec<TextLine>> {
    let (mut pages, mut skipped) = (vec![], 0);
    for f in files {
        let d = std::fs::read(f).unwrap_or_else(|e| die(&format!("{f}: {e}")));
        let j = json(&d).unwrap_or_else(|| die(&format!("{f}: not valid JSON")));
        for p in j.arr("pdf_info") {
            let mut v = vec![];
            for k in ["para_blocks", "discarded_blocks"] {
                p.arr(k).iter().for_each(|b| block_lines(b, &mut v, &mut skipped));
            }
            pages.push((p.nums("page_size").unwrap_or_default(), v));
        }
    }
    if skipped > 0 {
        eprintln!("--mineru: {skipped} characters outside WinAnsi skipped");
    }
    if pages.len() != slots.len() {
        eprintln!("Warning: --mineru: layout.json has {} pages but the output has {}: no text layer (use the same flags as the run MinerU read)", pages.len(), slots.len());
        return vec![];
    }
    pages
        .into_iter()
        .zip(slots)
        .enumerate()
        .map(|(i, ((sz, mut lines), slot))| {
            let (pw, ph) = slot_pt(slot, dpi);
            if sz.len() != 2 || (sz[0] - pw).abs() > 2.0 || (sz[1] - ph).abs() > 2.0 {
                eprintln!("Warning: --mineru: page {} is {:?} pt in layout.json but {:.0}x{:.0} in the output: no text on it", i + 1, sz, pw, ph);
                return vec![];
            }
            let (sx, sy) = (pw / sz[0], ph / sz[1]);
            lines.iter_mut().for_each(|l| l.b = [l.b[0] * sx, l.b[1] * sy, l.b[2] * sx, l.b[3] * sy]);
            lines
        })
        .collect()
}

const FIG_PAD_PT: f32 = 3.0; // #114: around MinerU's figure box, whose edge can sit on the photo and leave a 1-bit rim

/// #114: one figure cut from the input page: its box in pt (top-left origin, on whole pixels of the cut) and the JPEG.
struct Fig {
    b: [f32; 4],
    w: u32,
    h: u32,
    data: Vec<u8>,
}

/// #132: a figure's caption or footnote box; true = MinerU calls it `image_caption`/`chart_caption`, false = a footnote.
type Caption = (bool, [f32; 4]);
/// (page_size, figure body boxes, captions and footnotes of figures), in MinerU's pt.
type FigPage = (Vec<f32>, Vec<[f32; 4]>, Vec<Caption>);

/// #114: MinerU's pages in order as (page_size, figure boxes in MinerU's pt); fit_boxes puts them on the output pages.
/// Only `image`/`chart` bodies: captions and footnotes are text, tables read better in 1-bit. Page count or size mismatch:
/// no figures (mineru_text warns about the same files).
fn mineru_fig_pages(files: &[String]) -> Vec<FigPage> {
    let mut pages = vec![];
    for f in files {
        let j = json(&std::fs::read(f).unwrap_or_else(|e| die(&format!("{f}: {e}")))).unwrap_or_else(|| die(&format!("{f}: not valid JSON")));
        pages.extend(j.arr("pdf_info").iter().map(fig_boxes));
    }
    pages
}

/// One `pdf_info` page.
fn fig_boxes(p: &J) -> FigPage {
    let (mut boxes, mut caps) = (vec![], vec![]);
    for b in p.arr("para_blocks").iter().filter(|b| matches!(b.str("type"), "image" | "chart")).flat_map(|b| b.arr("blocks")) {
        let Some(&[x0, y0, x1, y1]) = b.nums("bbox").as_deref() else { continue };
        match b.str("type").rsplit('_').next() {
            Some("body") => boxes.push([x0, y0, x1, y1]),
            Some(k @ ("caption" | "footnote")) => caps.push((k == "caption", [x0, y0, x1, y1])),
            _ => {}
        }
    }
    (p.nums("page_size").unwrap_or_default(), boxes, caps)
}

/// MinerU pt -> output pt, padded by `p` and clamped to the page; none when the page sizes differ by more than 2 pt (like mineru_text).
fn fit_boxes(sz: &[f32], b: Vec<[f32; 4]>, (pw, ph): (f32, f32), p: f32) -> Vec<[f32; 4]> {
    if sz.len() != 2 || (sz[0] - pw).abs() > 2.0 || (sz[1] - ph).abs() > 2.0 {
        return vec![];
    }
    let (sx, sy) = (pw / sz[0], ph / sz[1]);
    b.iter().map(|b| [(b[0] * sx - p).max(0.0), (b[1] * sy - p).max(0.0), (b[2] * sx + p).min(pw), (b[3] * sy + p).min(ph)]).filter(|b| b[2] > b[0] && b[3] > b[1]).collect()
}

// #124: a figure box with no real colour and no flat grey is line art (staves, buttons, drawings): the page's 1-bit
// is already sharp there, a JPEG only costs bytes. Measured at 100 dpi on 343 boxes (docs/mineru-figures.md).
const FIG_TEST_DPI: f32 = 100.0;
const FIG_COLOUR_MAX: f32 = 0.01; // share of pixels with max-min of RGB > 40
const FIG_FLAT_MAX: f32 = 0.015; // share of pixels in 70..=190 luminance whose 3x3 neighbourhood varies < 30 levels
// ponytail: narrow margin (line art max 0.009, greyscale photo min 0.020) and only 100 dpi; re-run docs/mineru-figures.md's
// measurement before moving either number, or before changing FIG_TEST_DPI.

/// #124: (share of coloured pixels, share of flat mid-tone pixels) of an RGB box, both of all pixels in the box.
/// The 1-pixel border has no full 3x3 neighbourhood and counts as not flat.
fn fig_stats(g: &Rgb) -> (f32, f32) {
    let (w, h) = (g.w as usize, g.h as usize);
    if w == 0 || h == 0 {
        return (0.0, 0.0);
    }
    let (colour, flat, _) = fig_counts(g, &lum(g), [0, 0, w, h]);
    let n = (w * h) as f32;
    (colour as f32 / n, flat as f32 / n)
}

fn lum(g: &Rgb) -> Vec<i32> {
    g.px.chunks_exact(3).map(|p| (299 * p[0] as i32 + 587 * p[1] as i32 + 114 * p[2] as i32) / 1000).collect()
}

/// #124/#126: (coloured, flat mid-tone, either) pixels in region `r` = [x0, y0, x1, y1) of g, with g's `lum`; the
/// 3x3 neighbourhood is taken from all of g, and g's own 1-pixel border is never flat.
fn fig_counts(g: &Rgb, lum: &[i32], [x0, y0, x1, y1]: [usize; 4]) -> (usize, usize, usize) {
    let (w, h) = (g.w as usize, g.h as usize);
    let (mut colour, mut flat, mut either) = (0, 0, 0);
    for y in y0..y1 {
        for x in x0..x1 {
            let p = &g.px[(y * w + x) * 3..(y * w + x) * 3 + 3];
            let c = p.iter().max().unwrap() - p.iter().min().unwrap() > 40;
            let f = x > 0 && y > 0 && x + 1 < w && y + 1 < h && (70..=190).contains(&lum[y * w + x]) && {
                let n = (y - 1..=y + 1).flat_map(|yy| (x - 1..=x + 1).map(move |xx| lum[yy * w + xx]));
                let (lo, hi) = n.fold((i32::MAX, i32::MIN), |(lo, hi), v| (lo.min(v), hi.max(v)));
                hi - lo < 30
            };
            (colour, flat, either) = (colour + c as usize, flat + f as usize, either + (c || f) as usize);
        }
    }
    (colour, flat, either)
}

/// #124: true when the box is line art: keep the page's 1-bit instead of a JPEG. Reused by #126.
fn fig_is_line_art(g: &Rgb) -> bool {
    let (c, f) = fig_stats(g);
    c < FIG_COLOUR_MAX && f < FIG_FLAT_MAX
}

// #126: on the 1-bit page MinerU can return a box smaller than the picture (Allan Poulsen p13 lost its red banner, p10
// stopped 28 pt short of the right edge, #123). Grow each side while the strip just outside it is picture: colour or flat
// grey (fig_counts), which paper and black-on-white text are not.
const FIG_GROW_STEP_PT: f32 = 2.0; // strip width per step
const FIG_GROW_MIN: f32 = 0.10; // share of picture pixels in the strip that moves the side out
const FIG_GROW_MAX: f32 = 1.0; // a side moves at most this share of the box's size; still picture there = background, undone
// ponytail: rules of thumb set on Allan Poulsen p10/p13 and checked on 30 MinerU files. A side that reaches FIG_GROW_MAX
// with picture still beyond it ran into a coloured panel or page tint, not a picture's edge (Allan p37's orange panel,
// 186 pt past a 150 pt limit; Læremidler p1's pale-green cover round a logo), so that side keeps MinerU's edge. 0.5 was too
// short for Gyldendal's tiles: MinerU boxes only the illustration, the tile's own bottom is 29-40 pt below a 46-69 pt box.
// Measure on more files before moving them.
const FIG_GROW_SPARSE_STEPS: usize = 5; // a side grown further than this many strips (10 pt) ...
const FIG_GROW_SPARSE_MEDIAN: f32 = 0.20; // ... through strips with a median picture share below this went into haze
// ponytail: from 176 grown sides on 9 files (docs/mineru-figures.md): catches 5 of 27 bad sides (JEPPE p2/p3 haze, Haase p2,
// Ingemann p7, Kopierne p9) and no good one. Tinted caption panels and pale-blue fields (Fought, Produktiv læring p2) share
// 0.77-1.00 like real pictures and still grow: they need another signal (text ink in the strip, paper colour).

/// #126: box `b` ([x0, y0, x1, y1) px of g) grown side by side while the strip outside is picture; `step` px per move.
/// A side that hits the FIG_GROW_MAX limit inside the page with picture beyond it, or that grew more than
/// FIG_GROW_SPARSE_STEPS strips with a median share under FIG_GROW_SPARSE_MEDIAN, goes back to b's edge.
fn grow_box(g: &Rgb, lum: &[i32], b: [usize; 4], step: usize) -> [usize; 4] {
    let (w, h) = (g.w as usize, g.h as usize);
    let (mx, my) = (((b[2] - b[0]) as f32 * FIG_GROW_MAX) as usize, ((b[3] - b[1]) as f32 * FIG_GROW_MAX) as usize);
    let lim = [b[0].saturating_sub(mx), b[1].saturating_sub(my), (b[2] + mx).min(w), (b[3] + my).min(h)];
    let share = |r: [usize; 4]| {
        let n = (r[2] - r[0]) * (r[3] - r[1]);
        if n == 0 { 0.0 } else { fig_counts(g, lum, r).2 as f32 / n as f32 }
    };
    let picture = |r: [usize; 4]| share(r) > FIG_GROW_MIN;
    // e = [x0, y0, x1, y1]; side k's strip one step out, and how far it may go
    let strip = |e: [usize; 4], k: usize| match k {
        0 => [e[0].saturating_sub(step).max(lim[0]), e[1], e[0], e[3]],
        1 => [e[0], e[1].saturating_sub(step).max(lim[1]), e[2], e[1]],
        2 => [e[2], e[1], (e[2] + step).min(lim[2]), e[3]],
        _ => [e[0], e[3], e[2], (e[3] + step).min(lim[3])],
    };
    let mut e = b;
    let mut shares: [Vec<f32>; 4] = Default::default();
    loop {
        let mut grew = false;
        for k in [0, 2, 1, 3] {
            let r = strip(e, k);
            let (moved, sh) = (if k % 2 == 0 { r[2] > r[0] } else { r[3] > r[1] }, share(r));
            if moved && sh > FIG_GROW_MIN {
                e[k] = r[k];
                shares[k].push(sh);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    for k in 0..4 {
        // unbounded: at the limit, not at the page edge, and the next strip out is still picture
        let at_limit = e[k] == lim[k] && if k < 2 { lim[k] > 0 } else { lim[k] < [w, h][k - 2] };
        let beyond = match k {
            0 => [lim[0].saturating_sub(step), e[1], lim[0], e[3]],
            1 => [e[0], lim[1].saturating_sub(step), e[2], lim[1]],
            2 => [lim[2], e[1], (lim[2] + step).min(w), e[3]],
            _ => [e[0], lim[3], e[2], (lim[3] + step).min(h)],
        };
        // sparse: a long way grown through strips that are mostly not picture (haze, a tinted edge)
        let mut v = shares[k].clone();
        v.sort_by(f32::total_cmp);
        let sparse = v.len() > FIG_GROW_SPARSE_STEPS && v[v.len() / 2] < FIG_GROW_SPARSE_MEDIAN;
        if (at_limit && picture(beyond)) || sparse {
            e[k] = b[k];
        }
    }
    e
}

// #132: what stops or completes the growth. Measured on 164 of #126's judged sides (docs/mineru-figures.md).
const FIG_SAME_IOU: f32 = 0.85; // MinerU's box is this placed picture (JEPPE 0.95-0.98, every other judged box at most 0.22)
const FIG_LIGHT_TEXT: i32 = 60; // caption letters this much lighter than their ground are gone in 1-bit (Fought 75-87; a photo's noise 18-21)

/// Shared area of two boxes over the area of both.
fn iou(a: [f32; 4], b: [f32; 4]) -> f32 {
    let area = |r: [f32; 4]| (r[2] - r[0]).max(0.0) * (r[3] - r[1]).max(0.0);
    let i = area([a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]);
    i / (area(a) + area(b) - i).max(f32::MIN_POSITIVE)
}

fn union(a: [usize; 4], b: [usize; 4]) -> [usize; 4] {
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

/// #132: is the text in box `c` lighter than its ground? 1-bit whitens a mid-tone ground, and white letters with it.
fn light_text(lum: &[i32], w: usize, c: [usize; 4]) -> bool {
    let mut v: Vec<i32> = (c[1]..c[3]).flat_map(|y| lum[y * w + c[0]..y * w + c[2]].iter().copied()).collect();
    if v.is_empty() {
        return false;
    }
    v.sort_unstable();
    let at = |q: usize| v[(v.len() - 1) * q / 100];
    at(98) - at(50) >= FIG_LIGHT_TEXT && at(98) - at(50) > at(50) - at(2)
}

/// #132: `figs` = (MinerU's box, grown box) in px. A side that grew into a caption grew through the panel both stand on.
/// Dark letters read well in 1-bit: the box goes back to MinerU's (image_caption only: MinerU calls the labels inside
/// Gyldendal's tiles and Kopierne p11's text footnotes, and those tiles are the picture). Light letters only exist in the
/// colour cut: the box takes in the whole caption, and boxes sharing it become one, so no white gap cuts the text.
fn settle_captions(lum: &[i32], w: usize, figs: &mut Vec<([usize; 4], [usize; 4])>, caps: &[(bool, [usize; 4])]) {
    let hit = |a: [usize; 4], c: [usize; 4]| a[2].min(c[2]) > a[0].max(c[0]) + 2 && a[3].min(c[3]) > a[1].max(c[1]) + 2;
    for &(own, c) in caps {
        let grew_in = |f: &([usize; 4], [usize; 4])| hit(f.1, c) && !hit(f.0, c);
        if light_text(lum, w, c) {
            let on: Vec<usize> = (0..figs.len()).filter(|&i| grew_in(&figs[i])).collect();
            let Some(&first) = on.first() else { continue };
            figs[first] = on.iter().fold((figs[first].0, c), |m, &i| (union(m.0, figs[i].0), union(m.1, figs[i].1)));
            for &i in on[1..].iter().rev() {
                figs.remove(i);
            }
        } else if own {
            figs.iter_mut().filter(|f| grew_in(f)).for_each(|f| f.1 = f.0);
        }
    }
}

/// #132: the pictures the page itself places, in pt from its top left; not a scan's page-sized image.
struct Placed {
    w: f64,
    h: f64,
    rects: Vec<[f32; 4]>,
}

impl<'a> Device<'a> for Placed {
    fn set_soft_mask(&mut self, _: Option<SoftMask<'a>>) {}
    fn set_blend_mode(&mut self, _: BlendMode) {}
    fn draw_path(&mut self, _: &BezPath, _: Affine, _: &Paint<'a>, _: &PathDrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode) {}
    fn draw_glyph(&mut self, _: &Glyph<'a>, _: Affine, _: Affine, _: &Paint<'a>, _: &GlyphDrawMode) {}
    fn draw_image(&mut self, image: Image<'a, '_>, t: Affine) {
        let bb = t.transform_rect_bbox(kurbo::Rect::new(0.0, 0.0, image.width() as f64, image.height() as f64));
        let r = [bb.x0.max(0.0), bb.y0.max(0.0), bb.x1.min(self.w), bb.y1.min(self.h)];
        if r[2] > r[0] && r[3] > r[1] && (r[2] - r[0]) * (r[3] - r[1]) < SCAN_IMAGE_SHARE * self.w * self.h {
            self.rects.push(r.map(|v| v as f32));
        }
    }
    fn pop_clip_path(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

// ponytail: a clip that hides part of a picture is not read; such a picture rarely matches MinerU's box and then just grows as before
fn picture_rects(page: &Page) -> Vec<[f32; 4]> {
    let (w, h) = page.render_dimensions();
    let mut dev = Placed { w: w as f64, h: h as f64, rects: vec![] };
    let ic = InterpreterCache::new();
    let mut ctx = Context::new(page.initial_transform(true).to_kurbo(), Rect::new(0.0, 0.0, w as f64, h as f64), &ic, page.xref(), InterpreterSettings::default());
    interpret_page(page, &mut ctx, &mut dev);
    dev.rects
}

/// #114: the boxes (output pt) cut from the output page's colour `[at JPEG_DPI, at FIG_TEST_DPI]` (#126), as q65 4:2:0
/// JPEGs like #76's colour pages. #126: each box grown to the picture's edge on the FIG_TEST_DPI page first.
/// #132: a box that grew but is one of the page's own `placed` pictures takes that picture's edge instead; `caps`: settle_captions.
/// #124: boxes that are line art without colour are left out. Returns (figures, boxes left out, boxes grown).
fn fig_jpegs([g, t]: &[Rgb; 2], boxes: &[[f32; 4]], caps: &[Caption], placed: &[[f32; 4]]) -> (Vec<Fig>, usize, usize) {
    let (s, ts) = (JPEG_DPI / 72.0, FIG_TEST_DPI / 72.0);
    let px = |v: f32, k: f32, max: u32, f: fn(f32) -> f32| (f(v * k).max(0.0) as usize).min(max as usize);
    let tl = lum(t);
    let (mut figs, mut dropped, mut grown) = (vec![], 0, 0);
    let to_t = |b: [f32; 4]| [px(b[0], ts, t.w, f32::floor), px(b[1], ts, t.h, f32::floor), px(b[2], ts, t.w, f32::ceil), px(b[3], ts, t.h, f32::ceil)];
    let (mut own, mut grow) = (vec![], vec![]);
    for &b in boxes {
        let bare = [b[0] + FIG_PAD_PT, b[1] + FIG_PAD_PT, b[2] - FIG_PAD_PT, b[3] - FIG_PAD_PT];
        let tb = to_t(b);
        if tb[2] <= tb[0] || tb[3] <= tb[1] {
            continue;
        }
        let gb = grow_box(t, &tl, tb, (FIG_GROW_STEP_PT * ts).ceil() as usize);
        // only a box that grew needs the page's own word for where the picture ends
        let best = placed.iter().filter(|_| gb != tb).map(|&p| (iou(bare, p), p)).max_by(|a, b| a.0.total_cmp(&b.0));
        match best {
            Some((o, p)) if o >= FIG_SAME_IOU => own.push((p, to_t(p), to_t(p))),
            _ => grow.push((tb, gb)),
        }
    }
    let caps: Vec<(bool, [usize; 4])> = caps.iter().map(|&(k, c)| (k, to_t(c))).collect();
    settle_captions(&tl, t.w as usize, &mut grow, &caps);
    // a side that did not move keeps MinerU's (padded) edge in pt, not the test page's pixel
    let edge = |tb: [usize; 4], k: usize| boxes.iter().find(|&&b| to_t(b)[k] == tb[k]).map_or(tb[k] as f32 / ts, |b| b[k]);
    let all = own.into_iter().chain(grow.into_iter().map(|(tb, gb)| ([0, 1, 2, 3].map(|k| edge(tb, k)), tb, gb)));
    for (b, tb, gb) in all {
        grown += (gb != tb) as usize;
        let tw = t.w as usize;
        let cut: Vec<u8> = (gb[1]..gb[3]).flat_map(|y| t.px[(y * tw + gb[0]) * 3..(y * tw + gb[2]) * 3].iter().copied()).collect();
        if fig_is_line_art(&Rgb { w: (gb[2] - gb[0]) as u32, h: (gb[3] - gb[1]) as u32, px: cut }) {
            dropped += 1;
            continue;
        }
        // the grown box only where it grew, so an ungrown side keeps MinerU's (padded) edge to the JPEG_DPI pixel
        let e = [if gb[0] < tb[0] { gb[0] as f32 / ts } else { b[0] }, if gb[1] < tb[1] { gb[1] as f32 / ts } else { b[1] }, if gb[2] > tb[2] { gb[2] as f32 / ts } else { b[2] }, if gb[3] > tb[3] { gb[3] as f32 / ts } else { b[3] }];
        let (x0, y0, x1, y1) = (px(e[0], s, g.w, f32::floor), px(e[1], s, g.h, f32::floor), px(e[2], s, g.w, f32::ceil), px(e[3], s, g.h, f32::ceil));
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        let (w, h, gw) = ((x1 - x0) as u32, (y1 - y0) as u32, g.w as usize);
        let cut: Vec<u8> = (y0..y1).flat_map(|y| g.px[(y * gw + x0) * 3..(y * gw + x1) * 3].iter().copied()).collect();
        figs.push(Fig { b: [x0 as f32 / s, y0 as f32 / s, x1 as f32 / s, y1 as f32 / s], w, h, data: encode_jpeg(&Rgb { w, h, px: cut }, 65) });
    }
    (figs, dropped, grown)
}

fn slot_pt(slot: &Slot, dpi: f32) -> (f32, f32) {
    match slot {
        Slot::G4(w, h, _) => (*w as f32 * 72.0 / dpi, *h as f32 * 72.0 / dpi),
        Slot::Jpeg { pt, .. } => *pt,
    }
}

/// `figs[k]`: #114 colour figures drawn over page k's image, each its own JPEG XObject (Im1, Im2, ...).
fn write_slots(pages: &[Slot], dpi: f32, texts: &[Vec<TextLine>], figs: &[Vec<Fig>]) -> Vec<u8> {
    use pdf_writer::{Content, Filter, Name, Pdf, Rect, Ref, Str};
    let mut pdf = Pdf::new();
    let font = Ref::new(3 + 3 * pages.len() as i32);
    let (catalog, tree) = (Ref::new(1), Ref::new(2));
    let ids = |k: usize| (Ref::new(3 + 3 * k as i32), Ref::new(4 + 3 * k as i32), Ref::new(5 + 3 * k as i32));
    pdf.catalog(catalog).pages(tree);
    pdf.pages(tree).kids((0..pages.len()).map(|k| ids(k).0)).count(pages.len() as i32);
    let mut next = font.get() + 1; // #114: figure XObjects after the font
    for (k, slot) in pages.iter().enumerate() {
        let (page_id, img_id, content_id) = ids(k);
        let (pw, ph) = slot_pt(slot, dpi);
        let lines = texts.get(k).map_or(&[][..], |t| t.as_slice());
        let fs = figs.get(k).map_or(&[][..], |f| f.as_slice());
        let fig_ids: Vec<Ref> = fs.iter().map(|_| (Ref::new(next), next += 1).0).collect();
        let mut page = pdf.page(page_id);
        page.parent(tree).media_box(Rect::new(0.0, 0.0, pw, ph)).contents(content_id);
        let mut res = page.resources();
        let mut xo = res.x_objects();
        xo.pair(Name(b"Im0"), img_id);
        for (j, id) in fig_ids.iter().enumerate() {
            xo.pair(Name(format!("Im{}", j + 1).as_bytes()), *id);
        }
        drop(xo);
        if !lines.is_empty() {
            res.fonts().pair(Name(b"F0"), font);
        }
        drop(res);
        drop(page);
        match slot {
            Slot::G4(w, h, g4) => {
                let mut img = pdf.image_xobject(img_id, g4);
                img.filter(Filter::CcittFaxDecode);
                img.width(*w as i32).height(*h as i32).bits_per_component(1);
                img.color_space().device_gray();
                img.decode_parms().pair(Name(b"K"), -1).pair(Name(b"Columns"), *w as i32).pair(Name(b"Rows"), *h as i32);
            }
            Slot::Jpeg { w, h, data, .. } => {
                let mut img = pdf.image_xobject(img_id, data);
                img.filter(Filter::DctDecode);
                img.width(*w as i32).height(*h as i32).bits_per_component(8);
                img.color_space().device_rgb();
            }
        }
        let mut c = Content::new();
        c.save_state().transform([pw, 0.0, 0.0, ph, 0.0, 0.0]).x_object(Name(b"Im0")).restore_state();
        for (j, (f, id)) in fs.iter().zip(&fig_ids).enumerate() {
            let mut img = pdf.image_xobject(*id, &f.data);
            img.filter(Filter::DctDecode);
            img.width(f.w as i32).height(f.h as i32).bits_per_component(8);
            img.color_space().device_rgb();
            drop(img);
            let [x0, y0, x1, y1] = f.b;
            c.save_state().transform([x1 - x0, 0.0, 0.0, y1 - y0, x0, ph - y1]).x_object(Name(format!("Im{}", j + 1).as_bytes())).restore_state();
        }
        // #113: Courier (all glyphs 0.6 em) so Tz makes the string span the box exactly; ascent .629 / descent .157 so the
        // selection highlight is the box. Tr 3 = invisible.
        for l in lines {
            let (w, h) = (l.b[2] - l.b[0], l.b[3] - l.b[1]);
            let fs = h / 0.786;
            c.begin_text().set_font(Name(b"F0"), fs).set_text_rendering_mode(pdf_writer::types::TextRenderingMode::Invisible);
            c.set_horizontal_scaling(w / (0.6 * fs * l.s.len() as f32) * 100.0);
            c.set_text_matrix([1.0, 0.0, 0.0, 1.0, l.b[0], ph - l.b[3] + 0.157 * fs]).show(Str(&l.s)).end_text();
        }
        pdf.stream(content_id, &c.finish());
    }
    if texts.iter().any(|t| !t.is_empty()) {
        pdf.type1_font(font).base_font(Name(b"Courier")).encoding_predefined(Name(b"WinAnsiEncoding"));
    }
    pdf.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grow_small_box() {
        assert_eq!(grow(100, 990, 1000.0, 0, 2000), (100, 990)); // 89 %: left alone
        assert_eq!(grow(0, 1500, 1000.0, 0, 2000), (0, 1500)); // larger: never shrunk
        assert_eq!(grow(400, 800, 1000.0, 0, 2000), (100, 1100)); // grows around itself
        assert_eq!(grow(1500, 1900, 1000.0, 0, 2000), (1000, 2000)); // the page edge pushes it the other way
        assert_eq!(grow(100, 300, 1000.0, 0, 600), (0, 600)); // no more than the page
    }

    // Round trip through the whole I/O layer: bitmap -> G4 -> PDF -> hayro -> extraction path -> same bitmap,
    // at the right page size. Covers encoder polarity, DecodeParms, MediaBox/dpi and the Probe fit check.
    // #113: layout.json shape (nested blocks, equations skipped, escapes) and a paragraph-sized box cut into rows.
    #[test]
    fn mineru_lines() {
        let j = json(br#"{"a":[{"lines":[{"bbox":[0,0,100,10],"spans":[{"type":"text","content":"p\u00e5 \"1\""},{"type":"inline_equation","content":"x^2"}]}],"blocks":[{"lines":[{"bbox":[0,20,50,30],"spans":[{"type":"text","content":"\u2019x"}]}]}]}]}"#).unwrap();
        let (mut v, mut sk) = (vec![], 0);
        block_lines(&j.arr("a")[0], &mut v, &mut sk);
        assert_eq!((v.len(), sk), (2, 0));
        assert_eq!((v[0].s.as_slice(), v[1].s.as_slice()), (&b"p\xe5 \"1\""[..], &b"\x92x"[..]));
        let r = rows(b"aaaa bbbb cccc dddd eeee ffff gggg hhhh".to_vec(), [0.0, 0.0, 30.0, 40.0]);
        assert!(r.len() > 1 && r.iter().all(|l| l.b[3] <= 40.01 && !l.s.is_empty()));
    }

    // #114: only image/chart bodies (not captions, not tables); padded, clamped to the page; a size mismatch gives none.
    #[test]
    fn mineru_fig_boxes() {
        let j = json(br#"{"page_size":[100,200],"para_blocks":[{"type":"image","blocks":[{"type":"image_body","bbox":[1,10,50,60]},{"type":"image_caption","bbox":[1,62,50,70]}]},{"type":"table","blocks":[{"type":"table_body","bbox":[0,100,90,150]}]},{"type":"text","bbox":[0,0,9,9]}]}"#).unwrap();
        let (sz, b, caps) = fig_boxes(&j);
        assert_eq!((&b, caps), (&vec![[1.0, 10.0, 50.0, 60.0]], vec![(true, [1.0, 62.0, 50.0, 70.0])]));
        let p = FIG_PAD_PT;
        assert_eq!(fit_boxes(&sz, b.clone(), (100.0, 200.0), p), vec![[0.0, 10.0 - p, 50.0 + p, 60.0 + p]]);
        assert!(fit_boxes(&sz, b, (200.0, 100.0), p).is_empty());
    }

    // #124: black-and-white line art is dropped; a flat grey area or real colour is kept.
    #[test]
    fn fig_line_art_test() {
        let rgb = |f: &dyn Fn(u32, u32) -> [u8; 3]| Rgb { w: 40, h: 40, px: (0..40u32).flat_map(|y| (0..40u32).flat_map(move |x| f(x, y))).collect::<Vec<_>>() };
        let lines = rgb(&|x, _| if x % 8 == 0 { [0; 3] } else { [255; 3] });
        let flat_grey = rgb(&|_, _| [128; 3]);
        let red = rgb(&|x, _| if x < 4 { [220, 20, 20] } else { [255; 3] });
        assert!(fig_is_line_art(&lines) && !fig_is_line_art(&flat_grey) && !fig_is_line_art(&red));
    }

    // #126: a box missing the red banner above its picture grows over the banner and stops at the paper; a box beside a
    // column of black-on-white text does not grow into it.
    #[test]
    fn fig_box_grows_to_picture_edge() {
        let (w, h) = (120u32, 120u32);
        let g = Rgb {
            w,
            h,
            px: (0..h).flat_map(|y| (0..w).flat_map(move |x| match (x, y) {
                (20..60, 10..30) => [210, 30, 30],                                 // banner
                (20..60, 30..90) => [90 + (x % 7) as u8 * 20, 120, 60],           // picture
                (70..110, _) if y % 6 < 2 && x % 3 != 0 => [0, 0, 0],             // text column
                _ => [255, 255, 255],
            })).collect(),
        };
        let l = lum(&g);
        // stops at the paper above the banner, within one step (and never moves into the text column on the right)
        let b = grow_box(&g, &l, [20, 30, 60, 90], 3);
        assert!(b[0] == 20 && (8..=10).contains(&b[1]) && b[2] == 60 && b[3] == 90, "{b:?}");
        // 15 px tall -> at most 15 up, and the picture goes on past that: background, the side stays at MinerU's edge
        assert_eq!(grow_box(&g, &l, [20, 75, 60, 90], 3)[1], 75);
        // a box short of the picture's right edge grows to it (within one step), and stops before the text
        let b = grow_box(&g, &l, [20, 30, 50, 90], 3);
        assert!((60..=62).contains(&b[2]), "{b:?}");
    }

    // #126: a side that runs a long way through sparse colour (haze, a tinted edge) goes back to MinerU's edge; a short
    // run through the same haze stays.
    #[test]
    fn fig_box_does_not_grow_into_haze() {
        let (w, h) = (140u32, 80u32);
        let g = Rgb {
            w,
            h,
            px: (0..h).flat_map(|y| (0..w).flat_map(move |x| match (x, y) {
                (20..60, 20..60) => [90 + (x % 7) as u8 * 20, 120, 60],       // picture
                (60..100, 20..60) if (x + y) % 7 == 0 => [40, 90, 220],     // haze: 1 pixel in 7 coloured
                _ => [255, 255, 255],
            })).collect(),
        };
        let l = lum(&g);
        assert_eq!(grow_box(&g, &l, [20, 20, 60, 60], 3)[2], 60);
    }

    // #132: growth into a caption. Dark letters: back to MinerU's box, but only for a caption, not a footnote. Light
    // letters: two boxes sharing the caption become one that holds all of it.
    #[test]
    fn fig_box_and_captions() {
        let (w, cap) = (100usize, [10, 60, 90, 70]);
        let page = |ground: i32, ink: i32| (0..w * w).map(|i| if (60..70).contains(&(i / w)) && i % 5 == 0 { ink } else { ground }).collect::<Vec<i32>>();
        let two = vec![([10, 10, 40, 50], [10, 10, 40, 75]), ([60, 10, 90, 50], [60, 10, 90, 75])];
        let run = |l: Vec<i32>, own| {
            let mut f = two.clone();
            settle_captions(&l, w, &mut f, &[(own, cap)]);
            f
        };
        assert!(run(page(200, 20), true).iter().all(|f| f.0 == f.1));
        assert_eq!(run(page(200, 20), false), two);
        assert_eq!(run(page(160, 240), false), vec![([10, 10, 90, 50], [10, 10, 90, 75])]);
    }

    // #132: a box that is the page's own picture ends at that picture, though haze goes on beyond it.
    #[test]
    fn fig_box_takes_placed_picture() {
        let page = |dpi: f32| {
            let n = (100.0 * dpi / 72.0) as u32;
            Rgb { w: n, h: n, px: (0..n * n).flat_map(|i| if i % n > n / 5 { [200, 40, (i % 7) as u8 * 20] } else { [255; 3] }).collect() }
        };
        let g = [page(JPEG_DPI), page(FIG_TEST_DPI)];
        let b = |placed: &[[f32; 4]]| fig_jpegs(&g, &[[27.0, 27.0, 73.0, 73.0]], &[], placed).0[0].b;
        assert!(b(&[[30.0, 30.0, 70.0, 70.0]]).iter().zip([30.0, 30.0, 70.0, 70.0]).all(|(a, b)| (a - b).abs() < 0.5));
        assert!(b(&[[0.0, 0.0, 70.0, 70.0]])[2] > 73.0); // another picture: grows as before
    }

    #[test]
    fn g4_pdf_roundtrip() {
        let (w, h, dpi) = (301u32, 207u32, 150.0);
        let bits: Vec<bool> = (0..w * h).map(|i| (i % w) * (i / w) % 7 == 0 || (i % w + 2 * (i / w)) % 13 < 3).collect();
        let pdf = write_pdf(&[(w, h, encode_g4(&bits, w))], dpi);
        let doc = Pdf::new(Arc::new(pdf)).unwrap();
        let page = &doc.pages()[0];
        let (pw, ph) = page.render_dimensions();
        assert!((pw - w as f32 * 72.0 / dpi).abs() < 0.01 && (ph - h as f32 * 72.0 / dpi).abs() < 0.01);
        let (g, src) = page_gray(page, dpi, true);
        assert_eq!((src, g.w, g.h), ("image", w, h));
        assert!(g.px.iter().zip(&bits).all(|(&p, &b)| (p < 128) == b));
    }

    fn test_cfg(rotate: bool, split: Split, dpi: f32) -> Cfg {
        Cfg {
            rotate, crop: true, deskew: false, split, thresh: 60.0, dpi, adpi: f32::MAX, slot_flat: false, deskew_first: false,
            ink_gutter: false, keep_d: 4.0, whitened: false, timing: false, tess: false, colour: vec![], colour_all: false, copy: None, mineru: vec![], mineru_figs: true,
        }
    }

    /// One landscape A4 page of Helvetica text in two columns with a narrow gap: the shape of a spread, but born digital.
    fn vector_two_column_pdf() -> Vec<u8> {
        use pdf_writer::{Content, Name, Pdf, Rect, Ref, Str};
        let mut pdf = Pdf::new();
        pdf.catalog(Ref::new(1)).pages(Ref::new(2));
        pdf.pages(Ref::new(2)).kids([Ref::new(3)]).count(1);
        let mut page = pdf.page(Ref::new(3));
        page.parent(Ref::new(2)).media_box(Rect::new(0.0, 0.0, 842.0, 595.0)).contents(Ref::new(5));
        page.resources().fonts().pair(Name(b"F1"), Ref::new(4));
        drop(page);
        pdf.type1_font(Ref::new(4)).base_font(Name(b"Helvetica"));
        let mut c = Content::new();
        c.begin_text().set_font(Name(b"F1"), 10.0);
        for x in [60.0f32, 440.0] {
            for line in 0..40 {
                c.set_text_matrix([1.0, 0.0, 0.0, 1.0, x, 540.0 - 12.0 * line as f32]);
                c.show(Str(b"The quick brown fox jumps over the lazy dog and runs on and on for a while"));
            }
        }
        c.end_text();
        pdf.stream(Ref::new(5), &c.finish());
        pdf.finish()
    }

    // #107: a born-digital landscape page with two text columns is not a spread, and its turn is not guessed. The same
    // shape as a bitmap (a scan) still is: candidate and a gutter. A forced --split N% still applies to the digital page.
    #[test]
    fn born_digital_page_is_not_turned_or_split() {
        let dpi = 100.0;
        let doc = Pdf::new(Arc::new(vector_two_column_pdf())).unwrap();
        let (_, kind) = page_gray(&doc.pages()[0], dpi, false);
        assert_eq!(kind, "vector");
        let m = measure(&doc.pages()[0], 0, &test_cfg(true, Split::Auto, dpi), None);
        assert!(m.vector && !m.cand && m.gutter.is_none() && m.rot == 0 && m.conf == 1.0, "digital: cand {} gutter {:?}", m.cand, m.gutter);
        let m = measure(&doc.pages()[0], 0, &test_cfg(false, Split::Fixed(50.0), dpi), None);
        assert!(m.cand && m.gutter.is_some(), "a forced split still applies");

        let (w, h) = (1170u32, 827u32); // 842 x 595 pt at 100 dpi
        let bits: Vec<bool> = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                let text = (84..560).contains(&x) || (610..1100).contains(&x);
                text && (60..770).contains(&y) && ((x * y) % 7 == 0 || (x + 2 * y) % 13 < 3)
            })
            .collect();
        let scan = Pdf::new(Arc::new(write_pdf(&[(w, h, encode_g4(&bits, w))], dpi))).unwrap();
        let m = measure(&scan.pages()[0], 0, &test_cfg(false, Split::Auto, dpi), None);
        assert!(!m.vector && m.cand && m.gutter.is_some(), "scan: cand {} gutter {:?}", m.cand, m.gutter);
    }

    // #107: a scan with an OCR text layer (invisible text) is still a scan: it must not be taken for a born-digital page.
    #[test]
    fn ocr_layer_on_a_scan_is_not_vector() {
        use pdf_writer::types::TextRenderingMode;
        use pdf_writer::{Content, Name, Pdf as Writer, Rect, Ref, Str};
        let mut pdf = Writer::new();
        pdf.catalog(Ref::new(1)).pages(Ref::new(2));
        pdf.pages(Ref::new(2)).kids([Ref::new(3)]).count(1);
        let mut page = pdf.page(Ref::new(3));
        page.parent(Ref::new(2)).media_box(Rect::new(0.0, 0.0, 200.0, 100.0)).contents(Ref::new(6));
        page.resources().x_objects().pair(Name(b"Im0"), Ref::new(5));
        page.resources().fonts().pair(Name(b"F1"), Ref::new(4));
        drop(page);
        pdf.type1_font(Ref::new(4)).base_font(Name(b"Helvetica"));
        let gray = vec![200u8; 200 * 100];
        let mut img = pdf.image_xobject(Ref::new(5), &gray);
        img.width(200).height(100).bits_per_component(8);
        img.color_space().device_gray();
        drop(img);
        let mut c = Content::new();
        c.save_state().transform([200.0, 0.0, 0.0, 100.0, 0.0, 0.0]).x_object(Name(b"Im0")).restore_state();
        c.begin_text().set_font(Name(b"F1"), 10.0).set_text_rendering_mode(TextRenderingMode::Invisible);
        c.set_text_matrix([1.0, 0.0, 0.0, 1.0, 20.0, 50.0]).show(Str(b"hidden ocr text")).end_text();
        pdf.stream(Ref::new(6), &c.finish());
        let doc = Pdf::new(Arc::new(pdf.finish())).unwrap();
        assert_eq!(page_gray(&doc.pages()[0], 72.0, false).1, "render");
    }

    /// A 200 x 100 pt page with a page-sized image, optionally `text` shown on it (visible or invisible).
    fn scan_with_text(text: &[u8], invisible: bool) -> Vec<u8> {
        use pdf_writer::types::TextRenderingMode;
        use pdf_writer::{Content, Name, Pdf as Writer, Rect, Ref, Str};
        let mut pdf = Writer::new();
        pdf.catalog(Ref::new(1)).pages(Ref::new(2));
        pdf.pages(Ref::new(2)).kids([Ref::new(3)]).count(1);
        let mut page = pdf.page(Ref::new(3));
        page.parent(Ref::new(2)).media_box(Rect::new(0.0, 0.0, 200.0, 100.0)).contents(Ref::new(6));
        let mut res = page.resources();
        res.x_objects().pair(Name(b"Im0"), Ref::new(5));
        res.fonts().pair(Name(b"F1"), Ref::new(4));
        drop(res);
        drop(page);
        pdf.type1_font(Ref::new(4)).base_font(Name(b"Helvetica"));
        let gray = vec![200u8; 200 * 100];
        let mut img = pdf.image_xobject(Ref::new(5), &gray);
        img.width(200).height(100).bits_per_component(8);
        img.color_space().device_gray();
        drop(img);
        let mut c = Content::new();
        c.save_state().transform([200.0, 0.0, 0.0, 100.0, 0.0, 0.0]).x_object(Name(b"Im0")).restore_state();
        c.begin_text().set_font(Name(b"F1"), 6.0);
        if invisible {
            c.set_text_rendering_mode(TextRenderingMode::Invisible);
        }
        c.set_text_matrix([1.0, 0.0, 0.0, 1.0, 5.0, 50.0]).show(Str(text)).end_text();
        pdf.stream(Ref::new(6), &c.finish());
        pdf.finish()
    }

    // #281: visible text makes a page digital; a page-sized image with only invisible OCR text or a stamp is a scan.
    #[test]
    fn classify_digital_and_scan_pages() {
        let digital = |bytes: Vec<u8>| page_is_digital(&Pdf::new(Arc::new(bytes)).unwrap().pages()[0]);
        assert!(digital(vector_two_column_pdf()), "a text page");
        let words = b"The quick brown fox jumps over the lazy dog";
        assert!(!digital(scan_with_text(words, true)), "invisible OCR text on a scan");
        assert!(!digital(scan_with_text(b"12", false)), "a page number on a scan");
        assert!(digital(scan_with_text(words, false)), "a page of visible text over a full-page image");
    }

    // #82: the colour copy lands where compose puts the 1-bit slot: anchor on the same centre x and top y.
    #[test]
    fn colour_copy_placement() {
        let slots = vec![(10u32, 6u32, vec![], [5usize, 2usize]), (20, 8, vec![], [12, 3])];
        let lay = canvas(&slots);
        let (half, top, mx, my, cw, ch) = lay;
        let g = Rgb { w: 10, h: 6, px: vec![0; 10 * 6 * 3] };
        let p = place_rgb(&g, [5, 2], Some(lay), 1.0);
        assert_eq!((p.w as usize, p.h as usize), (cw, ch));
        let (x, y) = (mx + half - 5, my + top - 2);
        assert_eq!(p.px[(y * cw + x) * 3], 0);
        assert_eq!(p.px[(y * cw + x - 1) * 3], 255);
    }

    // #76: the list syntax, the list printed back, and a colour page that keeps the text canvas' page size and aspect.
    #[test]
    fn colour_pages_list_and_slot() {
        assert_eq!(parse_colour_pages("12,3a,4b"), vec![(11, None), (2, Some(0)), (3, Some(1))]);
        assert!(parse_colour_pages("none").is_empty());
        let plans = [Plan::Whole, Plan::Split([0, 0, 1, 2], [1, 0, 2, 2]), Plan::Split([0, 0, 1, 2], [1, 0, 2, 2])];
        assert_eq!(colour_list(&[[true, false], [true, false], [true, true]], &plans), "1,2a,3");
        assert_eq!(colour_list(&[[false; 2]; 3], &plans), "none");
        // slot bigger than the canvas (at JPEG_DPI): pixels kept, page size = canvas
        let g = Rgb { w: 600, h: 500, px: vec![10; 600 * 500 * 3] };
        let Slot::Jpeg { w, h, pt, .. } = colour_slot(&g, (800, 1000), 300.0) else { panic!() };
        assert!(w >= 600 && h >= 500 && (w as f32 / h as f32 - 0.8).abs() < 0.01);
        assert_eq!(pt, (800.0 * 72.0 / 300.0, 1000.0 * 72.0 / 300.0));
    }

    // One PDF, G4 + JPEG + G4 pages, one page size: hayro decodes all three, G4 stays exact, the JPEG page is the source
    // within a loose PSNR (proves decoding, colour order and placement, not codec quality).
    #[test]
    fn mixed_pdf_roundtrip() {
        let (w, h, dpi) = (400u32, 300u32, 300.0f32);
        let bits: Vec<bool> = (0..w * h).map(|i| (i % w) * (i / w) % 7 == 0 || (i % w + 2 * (i / w)) % 13 < 3).collect();
        let (jw, jh) = (w / 2, h / 2); // 150 dpi on the 300-dpi canvas' page size
        let px: Vec<u8> = (0..jw * jh)
            .flat_map(|i| {
                let (x, y) = (i % jw, i / jw);
                [(x * 255 / jw) as u8, (y * 255 / jh) as u8, if x < jw / 2 { 40 } else { 220 }]
            })
            .collect();
        let rgb = Rgb { w: jw, h: jh, px };
        let pt = (w as f32 * 72.0 / dpi, h as f32 * 72.0 / dpi);
        let g4 = || Slot::G4(w, h, encode_g4(&bits, w));
        let pdf = write_slots(&[g4(), jpeg_slot(&rgb, pt), g4()], dpi, &[], &[]);
        if let Some(f) = std::env::var_os("MIXED_OUT") {
            std::fs::write(f, &pdf).unwrap(); // for pdfimages -list / a visual check
        }
        let doc = Pdf::new(Arc::new(pdf)).unwrap();
        let pages = doc.pages();
        assert_eq!(pages.len(), 3);
        for p in pages.iter() {
            let (pw, ph) = p.render_dimensions();
            assert!((pw - pt.0).abs() < 0.01 && (ph - pt.1).abs() < 0.01);
        }
        let (g, src) = page_gray(&pages[0], dpi, true);
        assert_eq!(src, "image");
        assert!(g.px.iter().zip(&bits).all(|(&p, &b)| (p < 128) == b));
        let out = page_rgb(&pages[1], 150.0);
        assert_eq!((out.w, out.h), (jw, jh));
        let mse = out.px.iter().zip(&rgb.px).map(|(&a, &b)| (a as f64 - b as f64).powi(2)).sum::<f64>() / rgb.px.len() as f64;
        let psnr = 10.0 * (255.0f64 * 255.0 / mse.max(1e-9)).log10();
        assert!(psnr >= 30.0, "psnr {psnr}");
    }

    // #75: encode time of one 150-dpi A4 page (1240x1754), 3 runs. cargo test --release -- --ignored --nocapture jpeg_encode_time
    #[test]
    #[ignore]
    fn jpeg_encode_time() {
        let (w, h) = (1240u32, 1754u32);
        let px: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let (x, y) = (i % w, i / w);
                let t = if (x / 9 + y / 14) % 5 == 0 { 30 } else { 235 }; // text-like edges on a tint
                [t, (x * 255 / w) as u8 / 2 + t / 2, (y * 255 / h) as u8 / 2 + t / 2]
            })
            .collect();
        let rgb = Rgb { w, h, px };
        for run in 1..=3 {
            let t = Instant::now();
            let n = encode_jpeg(&rgb, 65).len();
            eprintln!("run {run}: {} ms, {n} B", t.elapsed().as_millis());
        }
    }

    // Same on a real page: REAL_PDF=<file> REAL_PAGE=<0-based> cargo test --release -- --ignored --nocapture jpeg_encode_time_real
    // Times the render to RGB (page_rgb) and the encode separately.
    #[test]
    #[ignore]
    fn jpeg_encode_time_real() {
        let f = std::env::var("REAL_PDF").expect("REAL_PDF");
        let k: usize = std::env::var("REAL_PAGE").ok().and_then(|s| s.parse().ok()).unwrap_or(0);
        let doc = Pdf::new(Arc::new(std::fs::read(f).unwrap())).unwrap();
        for run in 1..=3 {
            let t = Instant::now();
            let rgb = page_rgb(&doc.pages()[k], 150.0);
            let render_ms = t.elapsed().as_millis();
            let t = Instant::now();
            let n = encode_jpeg(&rgb, 65).len();
            eprintln!("run {run}: {}x{} render {render_ms} ms, encode {} ms, {n} B", rgb.w, rgb.h, t.elapsed().as_millis());
        }
    }

    // A slanted, dithered dark band at the slot edge is whitened (#53), no single column of it reaches half the height;
    // a text-like left margin (short stems) and text are kept.
    #[test]
    fn edge_band_cleared_text_kept() {
        let (w, h) = (400usize, 480usize);
        let mut bits = vec![false; w * h];
        for y in 0..h {
            let x0 = 20 + y / 24; // slants 20 px over the height
            for x in x0..x0 + 12 {
                bits[y * w + x] = (x + y) % 5 != 0; // dithered
            }
            if y % 20 < 8 {
                for x in 100..108 {
                    bits[y * w + x] = true; // margin stems
                }
                for x in 150..300 {
                    bits[y * w + x] = y % 3 == 0;
                }
            }
        }
        let before = bits.clone();
        clear_edge_bands(&mut bits, w, h);
        assert!((0..h).all(|y| (0..60).all(|x| !bits[y * w + x])));
        assert!((0..h).all(|y| (60..w).all(|x| bits[y * w + x] == before[y * w + x])));
    }

    // A dotted, slightly slanted scanner stripe along the bottom (#153) is whitened; text lines, which do not run across
    // the slot, and a rule in the middle are kept.
    // #165: a margin line in pieces goes; the same pieces stay with ink outside them or right beside them (a picture's border)
    #[test]
    fn broken_margin_line_cleared_only_when_alone() {
        let (w, h) = (1000, 2000);
        let fill = |bits: &mut Vec<bool>, x0: usize, x1: usize, y0: usize, y1: usize| (y0..y1).for_each(|y| bits[y * w + x0..y * w + x1].fill(true));
        let mut page = vec![false; w * h];
        fill(&mut page, 200, 700, 300, 1700); // text block
        for k in 0..4 {
            fill(&mut page, 900, 910, 100 + k * 450, 400 + k * 450); // 4 pieces of 15 %
        }
        let run = |mut bits: Vec<bool>| {
            clear_broken_lines(&mut bits, w, h, 1800);
            (bits[200 * w + 905], bits[1000 * w + 400])
        };
        assert_eq!(run(page.clone()), (false, true));
        let mut outside = page.clone();
        fill(&mut outside, 950, 990, 100, 1700);
        assert_eq!(run(outside), (true, true));
        let mut beside = page.clone();
        fill(&mut beside, 700, 892, 100, 1800);
        assert_eq!(run(beside), (true, true));
    }

    #[test]
    fn horizontal_edge_stripe_cleared_text_kept() {
        let (w, h) = (480usize, 400usize);
        let mut bits = vec![false; w * h];
        for x in 0..w {
            let y0 = 330 + x / 120; // slants 4 px over the width
            for y in y0..y0 + 5 {
                bits[y * w + x] = (x + y) % 7 != 0; // dotted
            }
        }
        for y in (40..260).step_by(20) {
            for x in (60..400).step_by(20) {
                for k in 0..10 {
                    bits[y * w + x + k] = true; // words with gaps wider than the pinhole close
                    bits[(y + 1) * w + x + k] = true;
                }
            }
        }
        let before = bits.clone();
        clear_edge_bands(&mut bits, w, h);
        assert!((310..h).all(|y| (0..w).all(|x| !bits[y * w + x])));
        assert!((0..300).all(|y| (0..w).all(|x| bits[y * w + x] == before[y * w + x])));
        // the same piece with text below it (a staff above a footer) is content, not a stripe
        let mut inside = before.clone();
        for x in (60..400).step_by(20) {
            for k in 0..10 {
                inside[380 * w + x + k] = true;
                inside[381 * w + x + k] = true;
            }
        }
        let kept = inside.clone();
        clear_edge_bands(&mut inside, w, h);
        assert!(inside == kept);
        // five staff lines at the bottom with nothing below them stay
        let mut staff = before.clone();
        for y in (0..w * h).step_by(w).filter(|&y| y >= 330 * w) {
            staff[y..y + w].fill(false);
        }
        for k in 0..5 {
            staff[(340 + k * 14) * w..(340 + k * 14) * w + w].fill(true);
        }
        let kept = staff.clone();
        clear_edge_bands(&mut staff, w, h);
        assert!(staff == kept);
    }

    // Text-like lines skewed by +2° (falling to the right): skew_angle finds it, and rotate by that angle
    // makes the lines horizontal again. Fails with the rotation sign flipped.
    #[test]
    fn skew_found_and_undone() {
        let (w, h) = (600usize, 400usize);
        let t = 2f32.to_radians().tan();
        let px: Vec<f32> = (0..w * h)
            .map(|i| {
                // 4x4 supersampled, so the lines are anti-aliased like a real scan
                let ink = (0..16).filter(|k| {
                    let (x, y) = ((i % w) as f32 + (k % 4) as f32 / 4.0, (i / w) as f32 + (k / 4) as f32 / 4.0);
                    let yy = y - (x - 300.0) * t;
                    x > 50.0 && x < 550.0 && yy > 50.0 && yy < 350.0 && yy % 20.0 < 3.0
                });
                1.0 - ink.count() as f32 / 16.0
            })
            .collect();
        let g = Img { w, h, px };
        let ink = |g: &Img| g.px.iter().map(|&v| v < 0.5).collect::<Vec<_>>();
        let a = skew_angle(&ink(&g), w, h);
        assert!((a - 2.0).abs() <= 0.05, "{a}");
        let r = rotate(&g, a, w, h, 1.0);
        let b = skew_angle(&ink(&r), w, h);
        assert!(b.abs() <= 0.05, "{b}");
        assert_eq!(rot90(&rot90(&g, 90), 270).px, g.px);
        assert_eq!(rot90(&rot90(&g, 90), 90).px, rot90(&g, 180).px);
    }

    // Lines of "letters" (x-height bar, 30 % with an ascender above, 8 % with a descender below), turned by each quarter:
    // osd_own must undo the turn. Fails with the direction sign flipped.
    #[test]
    fn weak_half_turn_follows_document() {
        assert!(follows_document(180, 0.34, 0));
        assert!(!follows_document(180, 0.9, 0));
        assert!(!follows_document(90, 0.34, 0));
        assert!(follows_document(0, 0.1, 180)); // under the gate (#52)
        assert!(!follows_document(180, 0.34, 180));
    }

    #[test]
    fn orientation_found_for_all_turns() {
        let (w, h) = (1200usize, 1600usize);
        let mut px = vec![1.0f32; w * h];
        let mut r = 12345u32;
        let mut rnd = || { r = r.wrapping_mul(1103515245).wrapping_add(12345); (r >> 16) % 100 };
        for line in 0..28 {
            let base = 120 + line * 50;
            let mut x0 = 100;
            while x0 < 1080 {
                let bw = 6 + rnd() as usize % 9;
                let (asc, desc) = (rnd() < 30, rnd() < 8);
                let (top, bot) = (base - 20 - if asc { 14 } else { 0 }, base + if desc { 14 } else { 0 });
                for y in top..bot {
                    for x in (x0..x0 + 2).chain(x0 + bw - 2..x0 + bw) {
                        px[y * w + x] = 0.0; // two stems per letter: solid blocks are darker than text (OSD_DARK_MAX)
                    }
                }
                x0 += bw + 3 + rnd() as usize % 7;
            }
        }
        let g = Img { w, h, px };
        for q in [0, 90, 180, 270] {
            let (d, c) = osd_own(&rot90(&g, q), OSD_KA, OSD_KD, OSD_TILE);
            assert_eq!(d, (360 - q) % 360, "turn {q}");
            assert!(c >= OSD_OWN_MIN_CONFIDENCE, "confidence {c}");
        }
    }

    // One tile profile from a photographed page (#45, f7): an upright text line with a small ascender excess, then a
    // dark book edge (fast rise to 0.7, long fade). The edge is not a text line and must not outvote it.
    #[test]
    fn direction_ignores_dark_edge() {
        let mut p = vec![0.0; 96];
        p[10..14].copy_from_slice(&[0.06, 0.09, 0.12, 0.15]); // ascenders
        p[14..22].fill(0.25); // x-height band
        p[22..25].fill(0.05); // descenders
        for i in 60..96 {
            p[i] = if i < 66 { 0.12 * (i - 59) as f64 } else { 0.7 - 0.02 * (i - 66) as f64 };
        }
        assert!(direction(&[p]) > 0.0);
    }

    // A photographed spread (#46): table flattened white, book edge, a margin gap at 22 % of the photo, text, a
    // spine with a little shadow (ink in a few bands, so no ink-free run), text. The whole-photo search took the gap.
    #[test]
    fn gutter_ignores_table_gap() {
        let (w, h) = (1000usize, 600usize);
        let px: Vec<f32> = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                let text = (240..560).contains(&x) || (600..950).contains(&x);
                let dark = (190..200).contains(&x) || (text && (y / 6) % 2 == 0) || ((560..600).contains(&x) && (100..130).contains(&y));
                if dark { 0.0 } else { 1.0 }
            })
            .collect();
        let flat = Img { w, h, px };
        assert!(gutter(&flat, (0, w)).is_some_and(|(x, _)| x < 250), "the setup must reproduce the old failure");
        let g = gutter(&flat, (190, 950));
        assert!(g.is_some_and(|(x, _)| (560..600).contains(&x)), "{g:?}");
    }

    // The fast blur equals the exact Gaussian within 0.1 % of the range, also at a dark edge band and the corners.
    #[test]
    fn blur_matches_exact() {
        let (w, h) = (400usize, 300usize);
        let px: Vec<f32> = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                if y < 12 { 0.1 } else if (x * 7 + y * 13) % 11 < 3 { 0.2 } else { 0.95 }
            })
            .collect();
        let (a, b) = (gauss(&px, w, h, 30.0), gauss_exact(&px, w, h, 30.0));
        let (i, d) = a.iter().zip(&b).map(|(x, y)| (x - y).abs()).enumerate().fold((0, 0.0), |m, v| if v.1 > m.1 { v } else { m });
        assert!(d < 0.001, "{d} at {},{}: {} vs {}", i % w, i / w, a[i], b[i]);
    }

    // content_box on a page with a wide band in the top 10 % cut off by a gap, a text block and a sparse
    // page number below it: the band is dropped, the page number kept (lessons.md 4, 6b).
    #[test]
    fn crop_drops_band_keeps_page_number() {
        let (w, h) = (1000usize, 1400usize);
        let ink: Vec<bool> = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                (y > 30 && y < 100 && x < 600) // band
                    || (y >= 200 && y < 1100 && x >= 150 && x < 850 && (x + y) % 5 == 0) // text block
                    || (y >= 1180 && y < 1200 && x >= 490 && x < 510) // page number
            })
            .collect();
        let [x0, y0, x1, y1] = content_box(&ink, w, h, true, 300.0 / 25.4);
        assert!(y0 > 100 && y0 < 200, "{y0}");
        assert!(y1 > 1200, "{y1}");
        assert!(x0 < 150 && x1 > 850);
    }

    // #91: a text line near the top is kept by the band rule, a dark bar there is still dropped
    #[test]
    fn band_rule_keeps_text_line_drops_bar() {
        let (w, h) = (1000usize, 1400usize);
        let page = |top: &dyn Fn(usize, usize) -> bool| -> usize {
            let ink: Vec<bool> = (0..w * h)
                .map(|i| {
                    let (x, y) = (i % w, i / w);
                    top(x, y) || (y >= 300 && y < 1100 && x >= 150 && x < 850 && (x + y) % 5 == 0)
                })
                .collect();
            content_box(&ink, w, h, true, 300.0 / 25.4)[1]
        };
        // 20 px line of 10 px letters with 6 px gaps, at 3 % from the top
        let line = page(&|x, y| y >= 42 && y < 62 && x >= 150 && x < 850 && x % 16 < 10);
        let bar = page(&|x, y| y >= 42 && y < 62 && x >= 150 && x < 850);
        assert!(line < 42, "{line}");
        assert!(bar > 200, "{bar}");
    }

    #[test]
    fn single_box_own_unless_narrow() {
        let med = [100, 0, 1100, 1500];
        assert_eq!(single_box([300, 10, 1100, 1400], med), [300, 10, 1100, 1400]); // 800 px >= 70 % of 1000: own
        assert_eq!(single_box([300, 10, 900, 1400], med), med); // 600 px < 70 %: median
    }

    // keep_box (#55, #60) on a synthetic page: 10x14 letters in 13 lines make the text block. Returns the bits and its box.
    fn text_page() -> (Vec<bool>, usize, usize, [usize; 4]) {
        let (w, h) = (600usize, 800usize);
        let mut bits = vec![false; w * h];
        for line in 0..13 {
            for k in 0..18 {
                for y in 0..14 {
                    for x in 0..10 {
                        bits[(100 + line * 30 + y) * w + 200 + k * 16 + x] = true;
                    }
                }
            }
        }
        let a = content_box(&bits, w, h, false, 0.0);
        (bits, w, h, a)
    }

    fn letter(bits: &mut [bool], w: usize, x: usize, y: usize) {
        for yy in y..y + 14 {
            for xx in x..x + 10 {
                bits[yy * w + xx] = true;
            }
        }
    }

    // A page number far below a pre-cropped block is kept, and so is one on the cut edge.
    #[test]
    fn keep_box_keeps_page_numbers() {
        let (mut bits, w, h, a) = text_page();
        letter(&mut bits, w, 340, 640); // 140 px below the block, in its columns
        letter(&mut bits, w, 340, 786); // on the cut bottom edge
        let (k, _, _) = keep_box(&mut bits, w, h, a, &|_, y| y >= h - 3, 4.0, None);
        assert!(bits[645 * w + 345] && bits[790 * w + 345]);
        assert!(k[3] >= 800);
    }

    // A thin full-height rule at the edge is dropped, and the box does not stretch to it.
    #[test]
    fn keep_box_drops_edge_rule() {
        let (mut bits, w, h, a) = text_page();
        for y in 0..h {
            bits[y * w + 2] = true;
            bits[y * w + 3] = true;
        }
        let (k, _, _) = keep_box(&mut bits, w, h, a, &|x, _| x < 3, 4.0, None);
        assert!(!bits[400 * w + 2] && k[0] > 100);
    }

    // #71: white text on a grey fill wider than BLUR_SIGMA (f5 p1's circles). The normal flatten whitens fill and text alike;
    // the cover flatten keeps the fill as ink and the text white.
    #[test]
    fn cover_flatten_keeps_fill_around_white_text() {
        let (w, h) = (1000usize, 1000usize);
        let px = (0..w * h).map(|i| {
            let (x, y) = (i % w, i / w);
            let fill = (300..700).contains(&x) && (300..700).contains(&y);
            let text = (480..520).contains(&x) && (480..520).contains(&y);
            if fill && !text { 0.43 } else { 1.0 }
        });
        let g = Img { w, h, px: px.collect() };
        let normal = hyst(&flatten(&g, BLUR_SIGMA), 60.0);
        assert!(!normal[400 * w + 400]);
        let cover = hyst(&flatten(&g, COVER_BLUR_SIGMA), 60.0);
        assert!(cover[400 * w + 400] && !cover[500 * w + 500]);
    }

    // A page number beside the running head is kept (#60) unless a dotted rule stands right there.
    #[test]
    fn keep_box_head_number_not_dotted_rule() {
        let (mut bits, w, h, a) = text_page();
        letter(&mut bits, w, 20, 100); // on the first line, 180 px out
        let (k, _, _) = keep_box(&mut bits, w, h, a, &|_, _| false, 4.0, None);
        assert!(bits[105 * w + 25] && k[0] <= 20);
        let (mut bits, w, h, a) = text_page();
        for y in (100..700).step_by(30) {
            letter(&mut bits, w, 20, y); // the same letter, further out than the footer zone reaches, but one of a dotted column
        }
        keep_box(&mut bits, w, h, a, &|_, _| false, 4.0, None);
        assert!(!bits[105 * w + 25]);
    }

    // #84/#87: a page number the slot's top cut clipped is completed from the ring; so is a clipped line beside an anchored
    // letter (a running head: >= 3 letter pieces); an anchored letter among specks is not.
    #[test]
    fn reach_completes_page_number_and_line_not_specks() {
        // main canvas 600x800 holds a 560x760 slot at (20, 20), no skew; ring r = 10
        let (sw, sh, r) = (560usize, 760usize, 10usize);
        let run = |ring: &dyn Fn(&mut [bool], usize)| {
            let (mut bits, w, h, a) = text_page();
            let mut rb = vec![false; (w + 2 * r) * (h + 2 * r)];
            for y in 0..h {
                for x in 0..w {
                    rb[(y + r) * (w + 2 * r) + x + r] = bits[y * w + x];
                }
            }
            ring(&mut rb, w + 2 * r);
            for y in 0..h {
                for x in 0..w {
                    // the main canvas only sees the slot
                    bits[y * w + x] = rb[(y + r) * (w + 2 * r) + x + r] && (20..580).contains(&x) && (20..780).contains(&y);
                }
            }
            let near = |_: usize, y: usize| y < 22;
            let (_, _, kept) = keep_box(&mut bits, w, h, a, &near, 4.0, None);
            let e = reach(&rb, w + 2 * r, h + 2 * r, r, sw, sh, (300.0, 400.0), (280.0, 400.0 - 20.0), (0.0, 1.0), [false, true, false, false],
                [false, true, false, false], a, kept, &mut bits, w, h, None);
            (bits, w, e)
        };
        // two digits 20 px tall (1.4 letters) at y 14..34 in main coords: the top 6 rows lie above the slot
        let digits = |rb: &mut [bool], rw: usize| {
            for x0 in [470usize, 482] {
                for y in 14..34 {
                    for x in x0..x0 + 10 {
                        rb[(y + r) * rw + x + r] = true;
                    }
                }
            }
        };
        let (bits, w, e) = run(&digits);
        assert!(e.is_some() && bits[15 * w + 475] && bits[15 * w + 487]);
        // a clipped head: eight 14 px letters, 6 px apart; the part in the slot is kept, the 6 rows above it come back
        let head = |rb: &mut [bool], rw: usize| {
            for k in 0..8 {
                for y in 14..28 {
                    for x in 300 + k * 16..310 + k * 16 {
                        rb[(y + r) * rw + x + r] = true;
                    }
                }
            }
        };
        let (bits, w, e) = run(&head);
        assert!(e.is_some() && bits[15 * w + 305] && bits[15 * w + 305 + 7 * 16]);
        // the same first letter among six 3 px specks: one letter piece, no line
        let specks = |rb: &mut [bool], rw: usize| {
            for y in 14..28 {
                for x in 300..310 {
                    rb[(y + r) * rw + x + r] = true;
                }
            }
            for k in 1..7 {
                for y in 14..17 {
                    for x in 300 + k * 16..303 + k * 16 {
                        rb[(y + r) * rw + x + r] = true;
                    }
                }
            }
        };
        let (bits, w, e) = run(&specks);
        assert!(e.is_none() && !bits[15 * w + 305] && !bits[15 * w + 305 + 16]);
    }

    // After compose, ink that filled two differently wide slots edge to edge has the same margin on both sides.
    #[test]
    fn compose_equal_margins() {
        let slot = |w: usize, h: usize| (w as u32, h as u32, vec![0xFFu8; w.div_ceil(8) * h], [w / 2, 0]);
        let pages = compose(vec![slot(96, 40), slot(160, 56)], &[false, false]);
        let pdf = write_pdf(&pages, 150.0);
        let doc = Pdf::new(Arc::new(pdf)).unwrap();
        for page in doc.pages().iter() {
            let (g, _) = page_gray(page, 150.0, true);
            let (gw, gh) = (g.w as usize, g.h as usize);
            let cols: Vec<usize> = (0..gw).filter(|&x| (0..gh).any(|y| g.px[y * gw + x] < 128)).collect();
            assert_eq!(cols[0], gw - 1 - cols[cols.len() - 1]);
        }
    }
}
