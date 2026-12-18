# Architecture and dependency boundaries

## Ownership

| Owner | Responsibility |
| --- | --- |
| `reader` | The Reader (egui): tabs and split panes, home, GPU document view, page overview, text and region selection, find, links, annotations, EPUB reflow, translation, assistant and quick ask, commands and settings |
| `ui` | The glyph design system on egui: tokens, type, icons and one component per component of `design/reader/main.pen` |
| `settings` | Settings data, its KDL file and the keychain |
| `store` | Per-file reader state and persistence (`ReaderStore`, `ReaderState`, `StoreEdit`): recent history, reading positions, bookmarks, highlights, notes, per-document preferences, cached OCR, and saved AI sessions |
| `models` | Local models: the OCR catalog with each model's pinned files, size, license and note; what suits this machine (cores, memory, GPU); pinned, resumable downloads checked by SHA-256, engines unpacked into place, removal that keeps files other installed models share, and disk usage. `ocr` sets its models up through it |
| `ocr` | Local text recognition with the `models` catalog's models on ONNX Runtime 1.27 (`ort 2.0.0-rc.15`, loaded at run time; `ORT_DYLIB_PATH` names another runtime): PP-OCRv6 tiny, small or medium (`oar-ocr` 0.12 detection and recognition, with a finer second detection pass for dense small print) and Indra OCR (lines and layout blocks in reading order); on the CPU, or the GPU through the runtime's CUDA 12 build or CoreML. `pdf-translation-service` maps Indra's blocks, or groups PP-OCR's lines into paragraphs, and fuses them with the page's own text |
| `ai` | AI services: providers, the agent, ChatGPT Subscription sign-in |
| `agent-host` | External agents (Claude Code, Codex, Pi, ACP agents): their drivers, working folders with git checkpoints, and the MCP server that serves them the Reader's tools |
| Translation crates | Translation domain, PDF production, service orchestration |
| `pdf` | MuPDF integration: document opening, render sessions, display lists, vector capture |
| `pdf-gpu` | GPU vector page rendering from captured pages (wgpu 30) |
| `effects` | Shader effects (transitions, backgrounds, overlays) defined as data; wgpu only |
| `markdown` | The assistant's Markdown: blocks parsed once per text, galley paragraphs with real bold, wrapping tables, LaTeX formulas (RaTeX) and mermaid diagrams |
| `mermaid-render` | Mermaid diagrams to SVG (for `markdown`) |

Private modules split implementation without introducing additional state
owners. Each document tab owns its loader and indexer workers, their
requests and their cancellation (see [the document tab](crates/reader/src/document_tab.rs)).

MuPDF context clones share stylesheet settings across threads.
[Document opening](crates/pdf/src/document.rs) serializes configuration. PDF
opens preserve the user CSS allocation and enable document styles for rich-text
appearances, avoiding repeated writes when already enabled. EPUB stylesheet
and publisher-style settings still have process-wide ownership; concurrent
documents cannot rely on independent EPUB style policies.

## GPU vector rendering

[Vector capture](crates/pdf/src/vector.rs) runs MuPDF over a page (or
replays a display list) through a native device and records fills, strokes,
and deduplicated glyph outlines (`VectorPage::glyphs`, captured once at
identity CTM and referenced with per-instance affine transforms). Rectangular
clips become scissors and other path clips become `ClipPush`/`ClipPop` items.
Shadings, images, soft masks, non-normal blend
groups, patterns and text or stroke clips stay ranges of display-list
operations that MuPDF rasterizes as ordered layers, so no page falls back as
a whole. The Reader captures straight from MuPDF's interpreter, handing out
the draws captured so far every 250 ms once a page has taken 300 ms; their
one-level previews draw, in order, until the page itself is written. The
page's display list (thumbnail, text, re-rasterized layers) is made after
the page is sent. A page with raster layers is captured again from its list,
because a list's replay culls operations (paths without points, contents of
clips with no area) and the layers' ranges are numbered by the list. A
captured page that took at least a second, with no raster layers, is kept
in the [page cache](crates/pdf/src/vector_cache.rs) (format version 3) under
the cache directory's `pages/` (2 GiB, least recently used first out), one file
per document page, checked against the document's and the Reader's size and
modification time, so reopening it skips MuPDF. [`pdf-gpu`](crates/pdf-gpu)
prepares each page once per level of detail and draws it with a camera
uniform (pan, zoom, quarter turns, and an optional minimum stroke width floor
in device pixels): fills are quads whose pixels integrate the path's coverage
from its edges (HEPR's analytic fills: banded when long, or backed by a
multi-level 2D cell index with right-of-column closures when denser than 32
edges per band), strokes use exact closed-form box-filtered pixel-area coverage
with independent start/end caps (retaining MuPDF's `< 0.1 px → 1.0 px` hairline
rule), and small upright glyphs on coarse levels (`max_scale <= 4.0`, at least
2× supersampled) sample a per-page mipmapped `R8Unorm` raster atlas padded on
8-texel tile boundaries (levels `0..=3`) using a 5-tap anisotropic
`textureSampleGrad` filter (`-1.25` mip bias), while rotated, giant, and
zoomed-in glyphs render as analytic coverage fills. Sparse multi-contour fills are split
into AA-disjoint groups when that shrinks total bounding-box area below 60%;
only paths that remain unsplit and sparse (or exceed the 64 MiB per-level
storage cap) fall back to `lyon` tessellation. Non-rectangular clips are
encoded as parent-linked analytic `ClipNode` chains (28-bit index packed into
`StrokeSegment::flags`, or `instance_index` for `layer` and `fill` draws) and
evaluated per pixel with an ANDed 4×4 sample mask so adjacent vector batches
merge without stencil push/pop; `ClipPush`/`ClipPop` stencil passes stay only
as a fallback when a clip exceeds the storage cap. Because coverage, strokes,
glyphs, and clips are all analytically antialiased, `SAMPLE_COUNT` is `1` (a
single-sampled color texture plus a single-sampled `Stencil8` attachment kept
for the translation sweep-in reveal bit `STENCIL_REVEAL_BIT` and fallback
stencil clips). Dense pages also get a mipmapped overview rendered from their
own vectors and drawn while it is at least as sharp as the screen. `pdf-gpu`
uses wgpu 30, egui's version.

Images and image masks become textures at their own resolution. In the
[Reader](crates/reader), `egui_wgpu` paint callbacks draw a document (following
photocraft's `gpu_canvas`): `prepare` renders paper and resident pages into a
single-sampled `OffscreenTarget`, and a content effect composites the pages,
or a transition from a snapshot of the previous view (another tab, the page
before a turn, a closed tab's last image, kept a few frames, or nothing
coming from Home), over the background effect. A switch while another runs
snapshots what is on screen by drawing the running transition once more
into the new view's snapshot; going back to the book being left plays it
backwards (the live view as `from`, the snapshot as `to`). Transitions get
an origin (the click or switcher card that caused them) and a seed. While
a switch runs between books with different backgrounds, the backdrop draws
both live into two images and blends them with the same transition. Raster layers are
re-rasterized for the view once it is still. Each page is scissored to its
page box, as MuPDF clips to its pixmap. Pages load on a worker thread per
document (which also builds image mip chains) and stay within a GPU byte
budget. A loaded page, and a raster layer re-rasterized for the view, is
written to the GPU at most 4 MiB per frame through one reused
`StagingBelt`: the coarsest level, the images and the raster layers come
first, so a page draws coarse once they are written and sharpens as finer
levels arrive (an older version of it stays drawn until the new one is
complete); overviews are built one tile per frame. The device uses 8-32 MiB memory blocks instead of wgpu's 128-256 MiB:
the first submission into a new block waits while the driver prepares it.

## Reader boundaries

The Reader follows the patterns of artcraft's egui apps (pdfcraft's home,
pickers, last session and theme; craft-ui tabs and docking; filmcraft's
data-defined effects). It keeps the settings file, the provider keys in the
system credential store (through the `settings` crate's `keychain` feature),
and the redb reader store (`store.redb`), which one process holds at a time (a
second Reader opens documents without persisting history). The settings file
holds only the provider sections (AI, translation, OCR) and the window's
transparency. Keys the file held stay in it and other keys go to the keychain.
Scripted runs and fake providers keep settings and keys in memory. Its own
preferences (theme and the rest of Settings › Appearance, the book-switch
and page-turn transitions, the switcher's layout, background, smooth
scrolling, minimum stroke width and reduce motion, keyboard shortcuts, last
session with its panes, page counts for home) live in eframe storage under the
config directory (`glyphst/reader-egui/app.ron`); scripted runs (`--bench`,
`--screenshot…`) save nothing and leave the store unwritten.

Effects are WGSL files with `// @effect` manifests ([effects](crates/effects)).
The registry keeps the built-ins and the user's effects (from
`<config>/glyphst/effects`) in two layers: a user effect may replace a
built-in by id, and the user layer is reloaded whole when the folder's
files change (checked once a second while the window has focus). Three
kinds are chosen in the Reader: the background behind the whole stage
(the focused book's; `image: true` backgrounds draw the wallpaper, read
and mipmapped on a worker thread), the book switch's transition (the
incoming book's; `random` picks another each switch, `transition.rs` plans
it: a manifest's `random:` parameters vary unless the user set them, and
reduce motion makes every transition a 150 ms crossfade), the page turn's
transition and the page tint, an overlay that each view draws from its pages
into a tinted image before the content effect, so tints survive
transitions and splits. Defaults are set in Settings (the background in
Appearance as a theme colour, a colour, the wallpaper with its dim, blur
and parallax, or an effect; a page tint per light and dark theme, also in
Appearance; transitions and the switcher's layout in Effects), with
parameters per effect (a
`colour` parameter is sRGB packed in a float; `themed` tints get the
theme's text and pane colours from the app); a book's own choices (the Effects drawer) live in
the Reader's preferences by document path, not in the reader store. Preview cards are paint callbacks
drawing each effect over two sample pages (or the wallpaper).

The look is the glyph design in `design/reader/main.pen` (monospace chrome, prose
in Inter, hairline panes, one accent, radius 0/2/4 and no shadows; see
[design/reader/README.md](../design/reader/README.md)). Its tokens, type, icons and
components live in [`ui`](crates/ui) (`glyphst-ui`), one module per pen
component (buttons, keys, chips, toggles, sliders, meters, fields,
segmented choices, tooltips and toasts, tabs, the rail, pane headers, the
status bar, list and tree rows, menus, covers, chat pieces, page
thumbnails, settings rows) plus the glyph motifs (rule titles, tree
branches, meter glyphs, corner ticks, dot fields). Components read
`Tokens::get` only; screens pick no colours, radii or fonts of their own.
`theme::apply` takes an `Appearance` (theme, palette, opacity, density, ui
scale, ornaments, fonts). The palette is an accent swatch or a scheme
generated (`scheme.rs`, with `material-colors`) from the background's
colour, the wallpaper's (found by the wallpaper worker) or a custom one:
Material You palettes drawn at each design token's tone, so contrast
stays the design's. `fonts::install` puts the chosen chrome and
prose families (bundled JetBrains Mono and Inter, or installed ones found
through fontconfig) ahead of a CJK face of the same weight and egui's
faces: a downloaded Noto Sans CJK pack's Regular (SC first), or Bold in the
semibold and bold families (`glyphst_core::paths::fonts_dir`), else an
installed CJK family with variable faces set to `wght` 400/700;
with ornaments off the motifs draw plain labels. `--gallery` draws every
component (frame 01) for comparing with the design. The fonts and Lucide
icons ship in `crates/ui/assets` with their licences. The System theme
follows the desktop: winit reports no theme on Linux, so
`desktop_theme.rs` polls the XDG portal's `color-scheme` (after pdfcraft);
without an answer System is light.
The window is always created transparent-capable and drawn opaque until
transparency is on (off by default). Then the base layer and the docked
panes take the window's opacity; everything raised over them (popovers,
menus, dialogs, fields) and the pages stay opaque. Blur behind the window
is the compositor's, asked for through `ext-background-effect-v1` on
winit's Wayland connection (`window_blur.rs`, for its two FFI calls, is one
of the workspace's two allowances of `unsafe`; the other is the macOS open-file
delegate setup in `crates/reader/src/macos_open.rs`).
The layout is a docked shell (`shell.rs`, plain geometry): a 36pt tab bar,
a 24pt status bar, and between them a 40pt icon rail, the sidebar, the
reading column (a 28pt breadcrumb over the pages) and the assistant, side
by side and split by hairlines; below 900pt the sidebar and the assistant
float over the pages. The background effect fills the reading column only.
The status bar carries the reading controls and a progress meter to scrub;
the page being read gets corner ticks and a meta line, and each pane a
column of page ticks at its right edge.
Split panes (`panes.rs`) divide the reading column with craft-ui's
docking model, one document per pane, each with its own header: its tree has tab ids as panels and
one panel per group, and the last session keeps it, with the tabs that
are not documents (keys, new tabs) and which was shown (`LastSession.pages`). Back and
forward (`nav.rs`) go through one history for the whole app, in the
order things happened: a place left (a tab, home) is
noted when the place shown changes, and a jump inside a document is a
step of that document's own back and forward (`DocumentTab` keeps those
places); a closed tab's steps reopen its file. The overview and
presenting keep their own back. A jump marks where it landed
(`DocumentTab.beacon`) for a ring that closes on it. The focused pane's tab
is the active tab, so commands, the status bar and the sidebar follow it; keys
and the gamepad reach only it, and pressing in another pane focuses that
one. Each tab has its own GPU view (target, transition snapshot, prepared
effects), kept for a few seconds after it was last drawn, and a document
shows in one pane at most, so a page's camera uniform serves one view per
frame. A fixed-layout document's pages can be turned and shown as a
two-page spread (`document.rs` lays out rows of turned page boxes and
converts between page and document coordinates); the camera turns them,
so nothing reloads, and the store's document preferences keep both. A
document reloads in place (same tab, same position) on the Reload command
or when its file changed while the window was in the background.

The book switcher (`switcher/` for its state and layouts, `app/switcher.rs`
on screen) keeps the open books in the order they were last read, settled
once a frame unless it is peeking. Ctrl+Tab held opens it on the previous
book and each move activates that book as a peek (its transition faster,
no card or order update); letting go of the modifier, read each frame from
egui's input since the keymap sees only presses, keeps it; a tap shorter
than 180 ms shows nothing. While it is open it takes Tab, the arrows, Enter
and Escape before the keymap, and the pad presses keys. Cards are each
book's last view drawn smaller (the hidden `shrink` effect) when the book is
left, else its cover.

Gamepads (`pad/`) are read on a thread that owns gilrs, blocks on pad
events and wakes the app, so a press on an idle window lands at once. Before
each frame (`raw_input_hook`) the events are routed: while a shortcut is
recorded nothing gets them; with settings or the palette in front, and on
views without a document, the pad presses keys (d-pad and stick as arrows
that repeat, A Enter, B Escape, bumpers Tab), so every list and button works
as from the keyboard; on a document the left stick scrolls, the triggers
zoom and the buttons run commands through `pad_keys.rs` (taps, holds and
`select+` chords, each command's defaults in `commands.rs`, the user's in the
prefs), with B fixed as Escape. The right stick opens a ring of
commands (`app/ring.rs`, presenting's tools while presenting) and letting
it go picks; a toast's action takes X. Prompts (`prompts.rs`, glyphst-ui's
`prompt`) show pad glyphs or key caps after whichever was used last; a pad
connecting asks whether to switch to gamepad mode. Gamepad mode
(`couch/`, `app/couch.rs`) replaces the docked shell, fullscreen: a home
of the recent books, the page alone with its page ticks and a hint bar
shown on demand (a book opening, the ring or a sheet, the right stick's
click, a button that does nothing; never page turns or scrolling), and
contents, go-to-page and menu sheets that take the keys the pad presses.
It has its own pad defaults and text size (a zoom over the design's
sizes). Pads aren't Wayland input, so evdev hands them to every app
whatever has focus: the Reader takes them only while its window is
focused, and lets go of held buttons and the ring when it loses focus. Scripted runs never read real pads: `--pad-demo` plays a
scripted pad once the pages are drawn, `--gamepad-mode` and
`--fixed-clock` set gamepad mode up for screenshots.

Every user action is a command in a registry (after pdfcraft's): an id,
a label, default keys and when it can run. Keys, the command palette
(Ctrl+K), menus and buttons all run commands through one dispatcher. Default
keys come from a keymap preset: Standard, or Vim (hjkl, `gg`/`G`, `Ctrl+W`
pane chords, `/` `n` `N`, `:` for the palette). A binding is a sequence of up
to three shortcuts (`G G`, `Ctrl+W V`), and no binding may start another, so
sequences need no timeout. In the Vim preset a count typed first repeats a
move, or names the page for `G`/`gg`. The user's shortcuts replace a
command's default keys in either preset and are kept by command id in the
Reader's preferences. They are edited in the Keyboard shortcuts tab
(`keymap_page.rs`), one of the non-document tabs that sit in the tab
strip after the documents alongside new tabs (`launcher.rs`, frame 04b, which
embeds the recent-documents table from `recent_view.rs`, shared with home):
while one shows, no document is active, as on home (the `g` mark). These
views lay their content out in `glyphst_ui::layout::column`, the centred
column of the design's layout rules.

Translation runs the domain services on worker threads: a selection becomes a
card, and a PDF becomes a translation session whose pages (one-page PDFs
typeset by Typst, in a worker process of the reader's executable) are drawn
in place of the originals as they arrive. Each page has a source version
(original, or a preview revision); the loader and indexer load and read the
version shown, and a page's GPU drawing is replaced only when the new version
is ready, so the original stays visible meanwhile. Selection, copy and search
use the translated text; hovering a translated block shows the original.
An AI provider's reply streams: each unit is taken as soon as its JSON
entry closes, and its page previews again. A unit that breaks its page's
typesetting or final check keeps its original (the page fails only when its
original can't be rebuilt). Clearing a document removes its runs (found by
the source's SHA-256) and their cached text, and keeps what OCR read.

The assistant runs the `ai` crate's agent on a worker thread with the main
model from the settings. The system prompt stays the same for a whole
conversation (so providers cache it and accept replayed reasoning); each user
message ends with a `<reader_state>` block for the document, page, section
and selection at that time. Tools come from a
[registry](crates/ai/src/tools.rs) in which each tool reads, navigates or
mutates; consecutive reads run in parallel. Reading tools
([`ai_tools`](crates/reader/src/ai_tools.rs)) open documents themselves with
MuPDF, by opaque ids (`doc_<tab id>`) the app keeps current. Tools that need
the app ([`ai_bridge`](crates/reader/src/ai_bridge.rs)) send a call that
`ReaderApp::logic` answers before the next frame (also while the window is
hidden). Mutating tools record their store edits as before/after snapshots
([`ReaderStore::record_edits`](crates/store/src/agent_edits.rs)) in
a [change log](crates/reader/src/ai_changes.rs): changes apply at once, and the
user reviews them, undoes or redoes each, or undoes all; an edit the user
changed since is left and reported. "Restore to here" on a user message
rewinds the chat to it and undoes that conversation's changes from then on.
Conversations are the store's AI sessions, saved with their whole trace
(reasoning, tool calls and results, images in the store's AI image directory,
and providers' reasoning state), so a reopened chat continues as it was.
When a turn used 80% of the model's context window, the next one first
replaces the conversation with the model's summary (`AiSession.summary`), so
no earlier reasoning is replayed; a model names each chat after its first
answer. The panel ([`ai/header.rs`](crates/reader/src/ai/header.rs),
[`ai/thread.rs`](crates/reader/src/ai/thread.rs),
[`ai/composer.rs`](crates/reader/src/ai/composer.rs)) follows Zed's agent
panel for the composer and Lody's and Zeron's threads: user messages are
bubbles with copy, edit (in place; sending restarts from there) and restore
on hover; an answer's reasoning and tool calls form a timeline of
present-tense steps while it runs, folded into "Worked for 12s · searched 2×,
read 3 pages" once done. Messages written while an answer runs wait in a
queue. Mentions and pictures are chips in the composer's text
([`ai_editor`](crates/reader/src/ai_editor.rs)): runs of non-breaking text
coloured by a layouter, with plates painted under them and icons over their
leading room; an edit that touches a chip removes all of it, and the caret
steps over it. The `@` menu ([`ai_menu`](crates/reader/src/ai_menu.rs),
entries from [`ai_mentions`](crates/reader/src/ai_mentions.rs)) offers pages
as text or images, the selection, documents, outline sections, and annotations,
grouped, with mode words (`@section`, `@note`, `@doc`), `/` commands and the
`+` actions (a picture file, a region). Beside
the menu, and on hovering a chip, a card previews what the chip attaches
([`ai_preview`](crates/reader/src/ai_preview.rs)): text cut at 4,000
characters, or page renders, read on worker threads and cached. What can
change in the reader is copied when mentioned, and pages are read on the
worker when the message is sent, into a `<context>` block; saved chats keep
the chips (`AiSessionMessage.mentions`), the time of each message and how
long each answer took. Pasted (`wl-paste`/`xclip`) and dropped pictures
become image chips. Answers, previews and quick ask draw Markdown with
`glyphst_markdown::show`: a text is parsed once (by hash) into blocks, each
paragraph is one wrapped galley (bold in the semibold family, links
clickable), table columns share the width down to their widest word,
dollars that read as prices or shell variables stay text (ported from
Zeron), formulas are RaTeX textures over placeholder glyphs, and closed
mermaid fences render on a worker thread with resvg. `--assistant-demo
STATE` shows the panel in a canned state (empty, menu, hover, running,
done, edit, error, history, markdown) for screenshots. External agents reach the same tools through an
[MCP server](crates/agent-host/src/mcp.rs) (streamable HTTP on 127.0.0.1,
plain JSON responses), started when first needed. Each agent session has its
own bearer token, which selects its tools and the origin and conversation its
changes are logged under; requests with a non-local `Origin` are refused.
`glyphst-reader --mcp-stdio` relays stdio JSON-RPC lines to it for agents
that only start MCP servers as commands. The `assistant.mcp_config` command
copies a config for an agent the user starts by hand. The assistant can also
run a chat on an external coding agent found on the machine
([`agent-host`](crates/agent-host/src/external.rs)): each turn starts the
agent's CLI in the document's working folder (under the data dir, a git
repository), resumes the agent's own session (saved with the chat), and gives
it a fresh MCP token for that turn. Claude Code runs over stream-json and
answers its permission requests itself: everything is allowed except file
writes outside the working folder. Codex runs over `codex app-server` with a
`workspace-write` sandbox on that folder and no approvals. Pi runs over
`pi --mode rpc` with a per-run extension that registers the MCP server and
blocks its `write` and `edit` tools outside the folder. Agents configured as
`acp_agent` nodes in the settings' `ai` section run over the Agent Client
Protocol (MCP over HTTP when they support it, otherwise the stdio relay);
their permission requests get "allow once". The folder is
checkpointed (a commit object kept by a `refs/glyphst/` ref, built with a
temporary index) before and after each turn, so the files a turn changed are
one entry in the change log that "Undo" and "Restore to here" put back.
Processes run in their own process group and are stopped with SIGTERM, then
SIGKILL, through `kill`. Shell tools of Claude Code and Pi, and every tool of
an ACP agent, can still write outside the folder; only Codex's sandbox
enforces it.
ChatGPT Subscription sign-in waits for the browser's callback, exchanges
the code and saves the credentials (in the keychain item the GPUI Reader
used, so its sign-in carries over) on worker threads, and the app repaints
when the state changes. Connection tests (AI, OCR) run on
threads, and a result for settings that changed meanwhile shows as stale.

A page still loading after 150 ms, with no thumbnail to show and at least
120 points a side on screen, gets the loading animation
([`generation.rs`](crates/reader/src/generation.rs), a port of
transitions.dev's UI generation): a dotted wireframe of the page's
structure, traced from a `PageSketch` the loader sends right after
capturing the page (before the thumbnail and tessellation), holds until
the page can be drawn and then reveals it behind a scan line. It is egui
shapes over the GPU view, so it never delays a page; with Reduce motion
the page fades in instead.

Motion that follows a target uses one exponential smoother,
[`glyphst_ui::motion`](crates/ui/src/motion.rs): each frame closes
`1 − e^(−rate·dt)` of the gap, so it doesn't depend on the frame rate and
stays smooth when the target moves. The view's zoom and its glides (key
steps and jumps; smooth scrolling setting) use `approach`; panels and bars
sliding, the palette and scrims, list highlights, toasts and control fills
keep a value per egui id with `smooth`, `smooth_bool`, `color` and
`scroll_glide`. Direct input (drag, trackpad) never lags. Reduce motion,
and the screenshot harness, make these values jump to their targets.
A page view draws into a window-sized target and shows its top-left
part; effects read that part (`EffectInputs::extent`, applied by the
prelude's `fx_sample_from`/`fx_sample_to`). So a pane changing size (a
panel sliding, a split dragged) never makes a new target, which costs a
frame; `--bench` slides the sidebar and counts them, and
`--screenshot-slide` captures a slide midway.

Page text comes from MuPDF structured text ([`pdf::text`](crates/pdf/src/text.rs))
with whitespace kept and ligatures expanded, so glyph offsets in reflowed
positions and highlight anchors saved by the GPUI Reader still resolve.
Text follows each loaded page; a second worker per document reads
the remaining pages' text for search and reflowed documents, and sidebar
thumbnails. Selections, search matches and highlights are egui shapes over
the GPU view. A selection is a run from one glyph to another, across
pages (the pages between whole), or a column on one page; the text of its
pages is kept, and read when missing, while it lasts. Text fields take
the keyboard focus once rather than every frame: egui's request_focus
also interrupts an input method's composition. Positions store pages from 1, as the store does. Fixed-layout
highlights and notes keep page rectangles; reflowed ones keep a semantic range
and are found again after a relayout. EPUBs are laid out for the view's width
(capped by the document's reading preferences) and shown at actual size.

## Reader persistence

[Reader storage](crates/store/src/storage.rs) (`glyphst-store`, `redb` 5) has
one current-format initialization path for production and tests.
`ReaderStore::open_for_test` supplies a test root; it does not select another
schema or run legacy migrations. Unsupported schema metadata is rejected without
modification. Table names, serialization keys, schema metadata, and on-disk
layout are compatibility contracts.

Under the application data directory, the store keeps `store.redb`,
`ai-images/`, and `.staging/` (no managed document vault or search index).
Pre-existing `library-v2/` and `search-v1/` directories from earlier builds are
left untouched on disk; Glyphst carries no database migrations.

Schema version 1 defines eight tables in `store.redb`:
`metadata`, `history`, `bookmarks`, `highlights`, `notes`,
`document_preferences`, `document_ocr`, and `ai_sessions`.
First-page covers are rendered by MuPDF on a worker thread and kept as JPEGs in
the cache directory's `covers/` (`reader/src/covers.rs`).

When `redb` reports a file from an older file format (`UpgradeRequired`), the
store and the translation cache rename it aside as
`<name>.redb<version>-format` (never deleting it) and start a fresh database.

## Dependency maintenance

[Cargo.toml](Cargo.toml) and [Cargo.lock](Cargo.lock) pin crates.io
versions and Git revisions (merman for Mermaid). `mupdf` and `mupdf-sys`
are patched to an upstream [mupdf-rs](https://github.com/messense/mupdf-rs)
`main` revision: its MSVC ARM64 and static-CRT builds (#277), which the
Windows releases need, are not in a release yet; the patch goes once one has
them. [Cargo.toml](Cargo.toml) also sets
`[profile.dev.package.mupdf-sys] opt-level = 2` so `dev` and `test` builds
compile bundled MuPDF with `build=release` (`-O2 -DNDEBUG`), avoiding an
upstream `assert(z != 0)` abort in `stext-device.c` when `/ActualText` is a
strict prefix of a span's `ToUnicode` expansion (emitted by Typst 0.15.1 CJK
PDFs) and keeping interactive `cargo run` fast.
Cargo and Nix use [rust-toolchain.toml](rust-toolchain.toml) (Rust 1.100.1).
egui, eframe and egui_extras move together (0.38.1; and resvg 0.50 in `markdown`
stays matched to egui_extras), and `pdf-gpu` uses egui's wgpu 30. The craft-ui
parts the Reader uses are a copy in
`crates/ui/src/craft/` (from craft-libs at a recorded revision, MIT), so
they follow egui upgrades here instead of waiting on craft-libs. Exact renderer/compiler/math pins and major
library upgrades require compatibility work.

The workspace's `../references/` holds read-only clones of upstream projects
(Highly-Efficient-PDF-Renderer, lucide, retain-pdf, typst, sioyek, zathura,
niri); they are not maintained forks, submodules or build inputs. To refresh
one, run `git -C ../references/<name> pull`. Preserve copied-source
and theme provenance independently of renames.

## Dependency audit

[The audit policy](.cargo/audit.toml) records the two reviewed `quick-xml`
exceptions `RUSTSEC-2026-0194` and `RUSTSEC-2026-0195`. As of 2026-12-18,
`quick-xml 0.38.4` remains reachable only through `citationberg 0.7.0 ->
hayagriva 0.10.1 -> typst-library 0.15.1` (Typst 0.15.1 is still the latest
release). This is runtime CSL parsing; the Typst file loader limits
project/package access but does not generally bound XML CPU or allocation work.

A configured audit pass does not mean the dependency graph is warning-free.
Exception removal and remaining warning paths are tracked in
[ROADMAP](ROADMAP.md#3-dependency-audit-follow-up); refresh the advisory
database before treating old results as current security evidence.
