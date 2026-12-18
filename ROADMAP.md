# Next work

A short ordered shortlist for tasks without a more specific user direction.
Select one bounded step, verify its current premise, and finish its acceptance
checks. Update affected entries when evidence changes; remove completed work
rather than appending a progress history. Evidence below was reviewed on
2026-12-18; each entry identifies its relevant
checkpoint or evidence.

Use [architecture](ARCHITECTURE.md) for boundaries and
[verification](README.md#verification) for commands.

## 1. Reader: the next milestone

**Owner:** `reader`.

**Current evidence:** The [Reader](crates/reader) runs on egui with the GPU
vector renderer; it replaced the GPUI Reader (removed with the GPUI crates
and the abandoned Files app in M5). It has:
- **M1-M4:** a recent-documents home, [craft-ui](https://github.com/storytold/craft-libs)
  tabs, the GPU document view, presentation mode (fullscreen, a tool ring,
  ink, the laser and a clock), reading positions, text
  selection, find, links with history, bookmarks/highlights/notes, a
  sidebar, EPUB reflow, selection and whole-document translation, an
  assistant (streaming answers, document tools, sessions in the store), a
  command registry and palette, configurable shortcuts and a settings
  window; [effects](crates/effects) for transitions and backgrounds.
- **Styling:** the glyph design (`design/reader/main.pen`) on the `ui` crate's
  components: mono chrome, hairline panes docked beside the pages, a
  status bar in place of the dock and progress line, rule titles and tree
  branches, first-page covers, new tabs with a launcher, and appearance
  settings (accent, fonts, ui scale, density, ornaments).
- **M5:** page uploads spread across frames; split panes (a tab dragged
  onto a pane's edge, or Split right/down, opens beside it; each pane has a
  title chip, the focused one an outline, dividers resize them, and the
  last session keeps them); two-page spreads, rotation (both kept per
  document) and reloading changed files; ChatGPT Subscription sign-in, the
  AI providers' order and AI and OCR connection tests.
- **M6:** the effects manager: Settings › Effects with live preview cards
  for backgrounds, transitions and page tints, parameter sliders, an image
  wallpaper (now one Wallpaper background with dim, blur and parallax,
  set in Appearance) and the effects
  folder (open it, write a commented starter effect, see load errors);
  user effects reload when their files change; the Effects drawer gives a
  book its own background, transition and tint; page tints Sepia, Night
  and Paper grain.
- **M7:** dense pages show their coarsest level while the rest uploads
  (Lower Level after 49 ms rather than 1.6 s); the page overview (Ctrl+G,
  a zoomable grid with sharp renders of large cells); zen mode (Z);
  region selection (S: copy or save a page area as an image, copy or
  translate its text, or ask about it); quick ask (Tab, one question
  without the chat's history, continued in the assistant if wanted);
  half-page scrolling (Shift+Page Down/Up) and working arrow keys; a tab
  context menu; thumbnails turned with their pages. As in the GPUI Reader,
  the sidebar outline follows the section being read (scrolling it away
  pauses following; the locate button resumes it), its entries collapse
  and their parents stick at the top, and the thumbnails follow the page.
- **Focused reader & navigation:** back and forward across tabs, home, and
  jumps in documents from `←` `→` in the title bar, keys and the mouse's side
  buttons; a ring marks where a jump lands; open tabs return after a restart.
  The Zotero-style library (`metadata`, `vault`, `search`, `embed`, `sync`,
  `zotero-import`, `library`) and reading activity views were removed in favor
  of a flat `glyphst-store` (`store.redb`) keeping per-file state and history.
- **Before M7:** selections run across pages (a drag follows the pointer
  onto other pages, Shift+click extends; copy, highlights, notes,
  translation and the assistant get all of it); typing Chinese or
  Japanese in the command palette no longer resets the input method's
  composition.

Measured on a 120 Hz display (Intel Arc): `--bench` zooms Murietta_Level1,
Lower Level, War and Peace and the 15-page image-heavy brochure 1x-64x-1x,
scrolls War and Peace (1,259 pages) and the brochure, and searches each
whole document (48,603 matches for "the" in War and Peace) with no frame
over 25 ms (worst 21 ms, p95 8.5-9 ms), also with War and Peace as a
spread or turned, with the Night tint, and with the Soft wallpaper and
Sepia; split side by side with Murietta, one search frame took
25.0 ms in one of three runs. Uploads go through a
reused staging belt, 4 MiB per frame, and GPU memory comes in 8-32 MiB
blocks. With a fake document translation running alongside, 12 brochure
pages swap in with 0-1 scroll frames over 25 ms. The pdf.js corpus tier: 97
of 100 files render, 1 differs from MuPDF by more than 1%; turned 90
degrees, 20 of them differ from MuPDF as little as upright.

Known gaps:
- A very dense page is slow to finish loading the first time: Lower
  Level (7.6M strokes) shows previews of what MuPDF has interpreted from
  about 0.5 s, but the page itself is drawn after about 11 s. MuPDF's run
  over the page dominates (in a profile, reading and lexing the 51 MB
  content stream 41%, inflate 15%), then preparing levels (1.3 s).
  Reopened, it comes from the page cache: drawn after about 3.3 s
  (decoding 0.6 s, preparing levels 1.4 s); caching the prepared levels
  too (579 MiB for Lower Level) would cut that further. Measure on the
  performance cores (`taskset -c 0-11`): a loader thread on a low-power
  core takes twice as long.
- Presenting a spread shows one page at a time.
  Presenting's ink lives while its tab is open (never saved), and it has
  no spotlight, zoom to a region or presenter view on a second screen.
- A relayout of a large EPUB blocks the window while MuPDF lays it out.
- Translation sessions are not restored from the cache on reopening;
  cached units come back at once, but OCR'd pages are recognised again
  until the whole document is (`document.v1.json` and the per-page OCR
  results are written only then). A session following the reader keeps
  its window when Reduce motion is on, but its reveal is a fade.
- Side by side has no text selection on the translation face, and its
  export keeps no links or outline. A typeset translation that cannot fit
  its block even at its minimum size and leading overflows downward (a
  heading's last line can touch the paragraph below).
- Blocks stream in only from AI providers; DeepL, Google and Microsoft
  answer a page's batch at once, and so does the fake provider, so the
  screens never show a page's blocks landing one by one. Fonts Typst carries
  over from the source can map glyphs to code points that aren't text (an
  Office export's CambriaMath); their characters are left out of the
  translated page's text. Clearing a document forgets cached text only for
  the provider in use (other providers' entries stay until their keys are
  rebuilt with their settings).
- Local OCR: PP-OCRv6 finds lines; Indra adds layout blocks and tables;
  PaddleOCR-VL 1.5 (Candle, CPU only) adds formulas but is experimental: on
  a paper's first page it took 95 s and found 10 regions, missing the right
  column. The models ran by hand on this Linux machine only (the same page:
  tiny 0.7 s, small 2.0 s, medium 10.2 s, Indra 0.4 s, CPU). The GPU paths (ONNX Runtime's
  CUDA 12 build, CoreML) are built but untested: no NVIDIA card or Mac
  here; Windows has no GPU path without NVIDIA (DirectML stops at ONNX
  Runtime 1.24). The downloaded runtime needs libstdc++ where it is not on
  the library path (NixOS without nix-ld). The OCR path has no end-to-end
  test against a fake provider, and the in-session retries of a busy OCR
  service show no countdown in the page list.
- A region is one page's; the overview selects no pages for it.
  The change log of agents' edits lives while the app runs (saved chats
  keep their trace, not their undo list), and picture pasting needs
  `wl-paste` (Wayland) or `xclip` (X11).
- Assistant panel: chips of a reopened chat carry what was kept when sent (a
  selection's text, a page's label), not the live pages; streamed text
  appears without a fade, and the empty state's composer does not glide to
  the bottom on the first message; the fake provider streams no reasoning,
  so `--ai-fake` runs show no thoughts (`--assistant-demo` does).
- External agents: only Codex's sandbox keeps writes in the document's
  working folder (Claude Code's and Pi's shells, and ACP agents, are not
  confined); ACP agents are configured in `config.kdl` only, with no
  settings page; each turn starts the agent's CLI anew (no steering of a
  running turn); the agent's model is its own (no picker).
- Dropped with the GPUI Reader: multiple windows and tearing tabs off,
  synchronized panes, the publisher-styles toggle, and translated (i18n)
  interface text.
- M7's pointer work (dragging regions, the overview's clicks and
  Ctrl+wheel, the tab menu, typing into quick ask with an input method)
  is checked by screenshots and unit tests, not yet by hand.
- No automated run writes the real keychain or signs in to ChatGPT: the
  user's checks that a key set in the Reader is found again after a
  restart, and of a ChatGPT Subscription sign-in, are pending. Editing an
  effect file while the Reader runs (the reload) is also checked by hand.
- The wallpaper is written to the GPU in one go when chosen (a 4K image
  can cost a frame then), and Solid colour's preview card shows its
  manifest colour rather than the theme's.
- Packages (`script/bundle`): the macOS app is signed ad hoc, not with a
  Developer ID or notarized (that needs an Apple Developer account, and an
  entitlement that lets the hardened runtime load the downloaded ONNX
  Runtime); the Windows installer and executable are
  unsigned. On Windows every document opened from Explorer starts
  a Reader of its own (no single instance there). The DMG has no
  background or icon layout. Opening documents from Finder (the
  application delegate in `macos_open.rs`) and the installer's Open With
  and uninstall are checked by building them, not yet by hand on a Mac or
  a Windows machine.

**Next step:** the user picks the next milestone. Candidates from the gaps
above: restoring translation sessions from the cache, EPUB background relayout,
and a dense page's first load (MuPDF's interpretation dominates; only a faster
content-stream reader would cut it).

**Done when:** the chosen milestone works with tests, `check.sh quick`
passes, and the bench still shows no frames over 25 ms.

## 2. pdf-gpu: follow HEPR's renderer

**Owner:** `pdf-gpu`.

**Current evidence:** Highly-Efficient-PDF-Renderer (reviewed at v0.2.6,
`64bda9e`) is the model for `pdf-gpu`'s zoom. Ported so far: margin selection,
thumbnails drawn from GPU pages, analytic fill coverage (banded, plus a
multi-level 2D cell index with right-of-column closures for fills denser than
32 edges per band), fills/strokes/glyphs in one ordered stream and pipeline,
exact box-filtered pixel-area stroke AA with optional minimum stroke width
floor, sparse multi-contour fill splitting, deduplicated glyph outlines and a
per-page mipmapped `R8Unorm` glyph raster atlas for small upright glyphs,
per-pixel 4×4 antialiased analytic clip chains, and single-sampled rendering
(`SAMPLE_COUNT = 1`).

Still to consider:
- Large unsplit sparse fills (e.g. hollow vector diagrams that fail the 60%
  area split threshold) still fall back to `lyon` tessellation and are
  1×-sampled after dropping MSAA; routing them through cell-indexed quads or
  per-edge AA would smooth their edges.
- Reordering paints that commute (`vectorPageDrawScheduler.ts`), reusable
  stencil patterns (`b6a755c`), and checking whether quadratic segments improve
  exact-zoom curved paths over flattened lines.
- Prepared-level disk caching remains intentionally deferred (only captured
  `VectorPage` v3 files are cached).

**Next step:** keep tracking HEPR releases and verify against the full 100-file
pdf.js corpus when available; investigate sparse-fill AA only if a real
document shows visible aliasing or exceeds the 1% corpus diff threshold.

**Done when:** changes keep corpus diff budgets clean and improve or preserve
`zoom_bench` GPU frame time across CAD drawings and text papers.

## 3. Dependency audit follow-up

**Owner:** Workspace dependency maintenance.

**Current evidence:** [.cargo/audit.toml](.cargo/audit.toml) and the
[architecture rationale](ARCHITECTURE.md#dependency-audit) retain two
`quick-xml` exceptions (`RUSTSEC-2026-0194`, `-0195`). `quick-xml 0.38.4` is
still reachable only through Typst 0.15.1, the latest release. The three
earlier `zip` 8.6.0 exceptions (`RUSTSEC-2026-0367`, `-0368`, `-0369`) were
removed after upgrading `oar-ocr` to 0.12.0 (`zip` 9). `zbus` 6.7.0 is used by
`reader` (matching `oo7` 0.7), while `zbus` 5 remains transitively via
`accesskit_unix`.

**Next step:** Refresh advisories and identify the currently reachable dependency
paths. When the pinned Typst chain supports a fixed `quick-xml` version (at least
0.41 for the reviewed advisories), make the smallest compatible update and
remove the corresponding exceptions. Handle remaining warnings by owner/path.

**Done when:** An audit without the removed exceptions confirms the fix, locked
workspace checks pass, and any remaining warnings retain accurate dispositions.
Do not add ignores merely to obtain a clean summary.

## 4. Layout analysis on MuPDF text

**Owner:** `pdf` (with `pdf-translation` as a user).

**Current evidence:** Translation keeps MuPDF's block order as-is
(`pdf-translation/src/native/extraction.rs` sets `reading_order` from the block
index; `pdf/src/text.rs` flattens lines), so two-column papers can interleave.
Running heads, footers and page numbers are classed by fixed page fractions
(`native.rs` `classify_native_role`). Firecrawl's
[pdf-inspector](https://github.com/firecrawl/pdf-inspector) (MIT) solves
these on positioned text: column gutters from an occupancy histogram with
relative valleys, XY-cut and Y-bands (`src/extractor/layout.rs`),
newspaper-or-tabular order, header/footer removal by repetition across
pages (`src/markdown/furniture.rs`), document-wide heading tiers
(`src/markdown/heading.rs`) and tables from drawn rectangles and lines
(`src/tables/`).

**Next step:** Port column detection and header/footer stripping onto
MuPDF lines in `crates/pdf`, used by the translation extractor's reading
order; then heading tiers when the outline is missing.

**Done when:** Two-column samples translate in column order and `corpus` and
translation tests still pass.
