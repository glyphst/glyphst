//! Home (frame 04): the day and a greeting, the wordmark, the document to
//! continue, one row of recent documents as their first pages
//! (`crate::covers`), the recent documents table to filter and sort, and a
//! drop zone to open files.

use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
};

use chrono::{Local, TimeZone, Timelike};
use egui::{Align2, Rect, Sense, StrokeKind, pos2, vec2};
use glyphst_store::ReaderStore;
use glyphst_ui::{
    Tip, button::Button, cover::PageCover, key::Key, layout, meter::Meter, motif, pane,
    thumb::PageThumb,
};

use crate::{
    covers::Covers,
    icons,
    recent_view::{Mode, RecentAction, RecentView},
    theme::{self, Tokens},
};

/// A recent document's cover, and the room between covers.
pub const COVER_WIDTH: f32 = 148.0;
pub const COVER_GAP: f32 = 16.0;

pub enum HomeAction {
    Open(PathBuf),
    OpenDialog,
    /// Opens a document with the assistant beside it.
    AskAbout(PathBuf),
}

pub struct Home {
    recent: RecentView,
    /// The column's rect last frame (for tests of the layout).
    pub(crate) content: Rect,
}

impl Default for Home {
    fn default() -> Self {
        Self {
            recent: RecentView::new("home-recent"),
            content: Rect::NOTHING,
        }
    }
}

/// What home shows.
pub struct HomeContext<'a> {
    pub library: &'a ReaderStore,
    /// Page counts of documents opened before, by path.
    pub page_counts: &'a BTreeMap<String, usize>,
    pub picking: bool,
    /// The key of "open with system dialog", as preferences keep it.
    pub open_key: Option<String>,
    pub covers: &'a mut Covers,
}

/// A document as home and the launcher list it.
#[derive(Clone, Debug)]
pub struct Doc {
    pub path: PathBuf,
    pub title: String,
    pub kind: String,
    /// The page last read (from 1) and the page count, when known.
    page: usize,
    pages: Option<usize>,
    pub opened: Option<u64>,
}

impl Doc {
    /// The page last read, from 1.
    pub fn page(&self) -> usize {
        self.page
    }

    pub fn pages(&self) -> Option<usize> {
        self.pages
    }

    pub fn progress(&self) -> Option<f32> {
        let pages = self.pages.filter(|&pages| pages > 0)?;
        Some((self.page as f32 / pages as f32).clamp(0.0, 1.0))
    }

    pub fn progress_label(&self) -> String {
        match self.progress() {
            Some(progress) if progress >= 0.999 => "done".into(),
            Some(progress) => format!("{:.0}%", progress * 100.0),
            None if self.opened.is_none() => "new".into(),
            None => "—".into(),
        }
    }

    /// `pdf · 15p`.
    pub fn kind_line(&self) -> String {
        match self.pages {
            Some(pages) => format!("{} · {pages}p", self.kind),
            None => self.kind.clone(),
        }
    }
}

impl Home {
    pub fn ui(&mut self, ui: &mut egui::Ui, mut home: HomeContext<'_>) -> Option<HomeAction> {
        let tokens = Tokens::get(ui.ctx());
        let mut action = None;
        let full = ui.max_rect();
        ui.painter().rect_filled(full, 0, tokens.bg);
        let docs = documents(home.library, home.page_counts);
        egui::ScrollArea::vertical()
            .id_salt("home")
            .auto_shrink(false)
            .show(ui, |ui| {
                let (chosen, content) = layout::column(ui, layout::MAX_COLUMN, |ui, column| {
                    self.column(ui, &tokens, &mut home, &docs, column)
                });
                self.content = content;
                if chosen.is_some() {
                    action = chosen;
                }
            });
        drop_hint(ui, &tokens, full);
        action
    }

    /// Home's sections in the column, `column` wide.
    fn column(
        &mut self,
        ui: &mut egui::Ui,
        tokens: &Tokens,
        home: &mut HomeContext<'_>,
        docs: &[Doc],
        column: f32,
    ) -> Option<HomeAction> {
        let mut action = None;
        ui.add_space(28.0);
        greeting(ui, tokens, docs);
        if let Some(error) = home.library.startup_error() {
            ui.add_space(16.0);
            notice(ui, tokens, error);
        }
        // The documents come most recently opened first.
        let continuing = docs
            .iter()
            .find(|doc| doc.opened.is_some() && doc.path.exists());
        if let Some(doc) = continuing {
            ui.add_space(24.0);
            let cover = home.covers.get(&doc.path);
            if let Some(chosen) = continue_card(ui, tokens, doc, cover, column) {
                action = Some(chosen);
            }
        }
        let recent: Vec<&Doc> = docs
            .iter()
            .filter(|doc| doc.opened.is_some())
            .filter(|doc| Some(&doc.path) != continuing.map(|doc| &doc.path))
            .collect();
        if !recent.is_empty() {
            ui.add_space(24.0);
            // One row: as many covers as the column holds.
            let shown = covers_in(column).min(recent.len());
            motif::rule_title(ui, "recent", Some(&format!("{shown} of {}", recent.len())));
            ui.add_space(8.0);
            if let Some(chosen) = cover_row(ui, home.covers, &recent[..shown], column) {
                action = Some(chosen);
            }
        }
        if docs.is_empty() {
            ui.add_space(48.0);
            empty(ui, tokens);
        } else {
            ui.add_space(28.0);
            if let Some(RecentAction::Open(path)) = self.recent.ui(ui, docs, column, Mode::Home) {
                action = Some(HomeAction::Open(path));
            }
        }
        ui.add_space(28.0);
        let (zone, _) = ui.allocate_exact_size(vec2(column, 180.0), Sense::hover());
        if drop_zone(
            ui,
            tokens,
            zone,
            home.picking,
            home.open_key.as_deref(),
            "home-open-row",
        ) {
            action = Some(HomeAction::OpenDialog);
        }
        ui.add_space(48.0);
        action
    }
}

/// A drop zone in `zone`: a dot field around an arrow, `drop pdf · epub ·
/// cbz · djvu` and `or [ open file ]` with its key. True when `open file`
/// is clicked.
pub fn drop_zone(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    zone: Rect,
    picking: bool,
    open_key: Option<&str>,
    id: &str,
) -> bool {
    let mut open = false;
    ui.painter().rect(
        zone,
        tokens.ctl_radius(),
        tokens.raised,
        tokens.edge(),
        StrokeKind::Inside,
    );
    let field = Rect::from_center_size(
        zone.center() - vec2(0.0, 36.0),
        vec2(zone.width() - 80.0, 60.0),
    );
    motif::dot_field(ui, field, 12.0, 0.9, |_, _| 0.0);
    let arrow = Rect::from_center_size(field.center(), vec2(26.0, 26.0));
    ui.painter().rect(
        arrow,
        tokens.ctl_radius(),
        tokens.raised,
        tokens.edge(),
        StrokeKind::Inside,
    );
    icons::paint(ui, arrow, "arrow-down", 14.0, tokens.muted);
    ui.painter().text(
        zone.center() + vec2(0.0, 18.0),
        Align2::CENTER_CENTER,
        "drop pdf · epub · cbz · djvu",
        theme::mono(11.0),
        tokens.text_2,
    );
    // Centred by the width it took last frame: the key differs by keymap.
    let width_id = egui::Id::unique(id);
    let width = ui
        .ctx()
        .data(|data| data.get_temp::<f32>(width_id))
        .unwrap_or(220.0);
    let row = Rect::from_center_size(zone.center() + vec2(0.0, 48.0), vec2(width, 24.0));
    let mut row_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(row)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    row_ui.spacing_mut().item_spacing.x = 8.0;
    row_ui.label(
        egui::RichText::new("or")
            .font(theme::mono(11.0))
            .color(tokens.faint),
    );
    if row_ui
        .add_enabled(!picking, Button::bracket("open file"))
        .clicked()
    {
        open = true;
    }
    if let Some(key) = open_key {
        row_ui.add(Key(&glyphst_ui::key::display(key)));
    }
    let taken = row_ui.min_rect().width();
    if (taken - width).abs() > 0.5 {
        ui.ctx().data_mut(|data| data.insert_temp(width_id, taken));
        ui.ctx().request_repaint();
    }
    open
}

/// The documents home lists, most recently opened first. The order is
/// fixed, so equal times never trade places between frames.
pub fn documents(library: &ReaderStore, page_counts: &BTreeMap<String, usize>) -> Vec<Doc> {
    let mut history: Vec<_> = library.history_entries().iter().collect();
    history.sort_by(|a, b| b.opened.cmp(&a.opened).then_with(|| a.path.cmp(&b.path)));
    let mut seen = HashSet::new();
    let mut docs = Vec::new();
    for entry in history {
        let path = entry.path.as_path();
        if seen.insert(path) {
            docs.push(Doc {
                path: path.to_path_buf(),
                title: title_of(path),
                kind: kind_of(path),
                page: entry.position.page.max(1),
                pages: page_counts.get(&path.display().to_string()).copied(),
                opened: Some(entry.opened),
            });
        }
    }
    docs
}

/// How many covers fit across `width`.
pub fn covers_in(width: f32) -> usize {
    (((width + COVER_GAP) / (COVER_WIDTH + COVER_GAP)).floor() as usize).max(1)
}

/// `docs` as one row of first-page covers filling `width`.
pub fn cover_row(
    ui: &mut egui::Ui,
    covers: &mut Covers,
    docs: &[&Doc],
    width: f32,
) -> Option<HomeAction> {
    let mut action = None;
    let count = covers_in(width).max(docs.len()) as f32;
    let cover_width = ((width - (count - 1.0) * COVER_GAP) / count).max(60.0);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = COVER_GAP;
        for doc in docs {
            let label = doc.progress_label();
            let kind = doc.kind_line();
            let response = PageCover::new(&doc.title, &kind)
                .progress(doc.progress(), &label)
                .page(covers.get(&doc.path))
                .width(cover_width)
                .show(ui)
                .tip(&doc.path.display().to_string());
            focus_for_pad(&response);
            if response.clicked() {
                action = Some(HomeAction::Open(doc.path.clone()));
            }
        }
    });
    action
}

/// `── wed 15 oct ── 09:42 ──` and the greeting, with the wordmark at the
/// right.
fn greeting(ui: &mut egui::Ui, tokens: &Tokens, docs: &[Doc]) {
    let now = Local::now();
    let date = now.format("%a %d %b").to_string().to_lowercase();
    let time = now.format("%H:%M").to_string();
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 76.0), Sense::hover());
    let top = Rect::from_min_size(rect.min, vec2(240.0, 18.0));
    motif::paint_rule_title(ui, top, &format!("{date}  ──  {time}"), None, true);
    let part = match now.hour() {
        5..=11 => "Good morning",
        12..=17 => "Good afternoon",
        _ => "Good evening",
    };
    let going = docs
        .iter()
        .filter(|doc| {
            doc.progress()
                .is_some_and(|progress| progress > 0.0 && progress < 0.999)
        })
        .count();
    let count = match going {
        0 => "Nothing is in progress.".to_owned(),
        1 => "One document is in progress.".to_owned(),
        n => format!("{} documents are in progress.", number_word(n)),
    };
    ui.painter().text(
        pos2(rect.left(), rect.top() + 46.0),
        Align2::LEFT_CENTER,
        format!("{part}. {count}"),
        theme::semibold(22.0),
        tokens.text,
    );
    // The wordmark: the name in bold mono over its offset shadow line.
    if rect.width() > 700.0 {
        let at = pos2(rect.right(), rect.top() + 44.0);
        let font = theme::mono_bold(44.0);
        ui.painter().text(
            at + vec2(3.0, 3.0),
            Align2::RIGHT_CENTER,
            "GLYPHST",
            font.clone(),
            tokens.rule_strong,
        );
        ui.painter()
            .text(at, Align2::RIGHT_CENTER, "GLYPHST", font, tokens.hover);
        let galley =
            ui.painter()
                .layout_no_wrap("GLYPHST".into(), theme::mono_bold(44.0), tokens.text);
        let text_rect = Align2::RIGHT_CENTER.anchor_size(at, galley.size());
        // Scan lines across it, as the design's banner has.
        let mut y = text_rect.top() + 6.0;
        while y < text_rect.bottom() - 4.0 {
            ui.painter().hline(
                text_rect.x_range(),
                y,
                egui::Stroke::new(1.0, Tokens::fade(tokens.bg, 0.5)),
            );
            y += 4.0;
        }
    }
}

/// The document to continue: its cover, title (two lines at most) and
/// place, and at the right edge `continue →` and `[ ask about it ]`.
fn continue_card(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    doc: &Doc,
    cover: Option<crate::covers::CoverTexture>,
    width: f32,
) -> Option<HomeAction> {
    const COVER: f32 = 96.0;
    const ACTIONS: f32 = 170.0;
    const GAP: f32 = 20.0;
    let mut action = None;
    pane::card(ui.ctx())
        .inner_margin(egui::Margin::same(16))
        .show(ui, |ui| {
            // The margins and the card's 1pt edge on each side.
            let inner = width - 34.0;
            ui.set_width(inner);
            let info = (inner - COVER - ACTIONS - 2.0 * GAP).max(120.0);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = GAP;
                let cover = PageThumb {
                    label: "",
                    current: false,
                    texture: cover.map(|(texture, _)| texture),
                    aspect: cover.map_or(96.0 / 124.0, |(_, aspect)| aspect.max(96.0 / 192.0)),
                    width: COVER,
                }
                .show(ui)
                .on_hover_cursor(egui::CursorIcon::PointingHand);
                if cover.clicked() {
                    action = Some(HomeAction::Open(doc.path.clone()));
                }
                ui.vertical(|ui| {
                    ui.set_width(info);
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new("continue reading")
                            .font(theme::mono(10.0))
                            .color(tokens.accent_text),
                    );
                    let mut title = egui::text::LayoutJob::simple(
                        doc.title.clone(),
                        theme::semibold(20.0),
                        tokens.text,
                        info,
                    );
                    title.wrap.max_rows = 2;
                    title.wrap.break_anywhere = false;
                    title.wrap.overflow_character = Some('…');
                    ui.label(title);
                    let mut meta = vec![doc.kind.clone()];
                    if let Some(pages) = doc.pages {
                        meta.push(format!("{pages} pages"));
                    }
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(meta.join(" · "))
                                .font(theme::mono(11.0))
                                .color(tokens.muted),
                        )
                        .truncate(),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 12.0;
                        if let Some(progress) = doc.progress() {
                            ui.add(Meter::new(progress).bar().width((info * 0.4).min(180.0)));
                        }
                        let place = match doc.pages {
                            Some(pages) => format!("p.{} / {pages}", doc.page),
                            None => format!("p.{}", doc.page),
                        };
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(place)
                                    .font(theme::mono(11.0))
                                    .color(tokens.muted),
                            )
                            .truncate(),
                        );
                    });
                });
                // The actions on the card's right edge.
                ui.vertical(|ui| {
                    ui.set_width(ACTIONS);
                    ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
                        ui.add_space(36.0);
                        ui.horizontal(|ui| {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let button = ui.add(
                                        Button::primary("continue").trailing_icon("arrow-right"),
                                    );
                                    focus_for_pad(&button);
                                    if button.clicked() {
                                        action = Some(HomeAction::Open(doc.path.clone()));
                                    }
                                    ui.add(Key("enter"));
                                },
                            );
                        });
                        if ui.add(Button::bracket_muted("ask about it")).clicked() {
                            action = Some(HomeAction::AskAbout(doc.path.clone()));
                        }
                    });
                });
            });
        });
    // Enter continues, while nothing has the keys.
    if ui.input(|i| i.key_pressed(egui::Key::Enter))
        && ui.ctx().memory(|memory| memory.focused().is_none())
    {
        action = Some(HomeAction::Open(doc.path.clone()));
    }
    action
}

/// The pad moves egui's focus with its arrows, which needs something
/// focused first: home's first control takes it once the pad is used.
fn focus_for_pad(response: &egui::Response) {
    let ctx = &response.ctx;
    if glyphst_ui::pad_glyph::input(ctx) == glyphst_ui::pad_glyph::InputDevice::Pad
        && ctx.memory(|memory| memory.focused().is_none())
    {
        response.request_focus();
        // The press that called for it mustn't also move it on.
        ctx.memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
    }
}

fn notice(ui: &mut egui::Ui, tokens: &Tokens, error: &str) {
    egui::Frame::new()
        .fill(tokens.err_soft)
        .stroke(egui::Stroke::new(1.0, Tokens::fade(tokens.err, 0.45)))
        .corner_radius(tokens.ctl_radius())
        .inner_margin(12)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new("reading history is unavailable")
                    .font(theme::mono(12.0))
                    .color(tokens.err),
            );
            ui.label(
                egui::RichText::new(format!(
                    "Reading positions are not remembered this session. \
                     Another Glyphst Reader may be running and holding it.\n{error}"
                ))
                .font(theme::regular(13.0))
                .color(tokens.text),
            );
        });
}

fn empty(ui: &mut egui::Ui, tokens: &Tokens) {
    ui.vertical_centered(|ui| {
        let (rect, _) = ui.allocate_exact_size(vec2(60.0, 50.0), Sense::hover());
        motif::dot_mark(ui, rect.center(), 7.0);
        ui.add_space(8.0);
        ui.label(
            egui::RichText::new("no documents yet")
                .font(theme::mono(12.0))
                .color(tokens.text_2),
        );
        ui.label(
            egui::RichText::new("drop one anywhere, or open one with ctrl o")
                .font(theme::mono(11.0))
                .color(tokens.faint),
        );
    });
}

/// While files are dragged over the window: a dotted accent outline.
fn drop_hint(ui: &egui::Ui, tokens: &Tokens, rect: Rect) {
    if ui.ctx().input(|i| i.raw.hovered_files.is_empty()) {
        return;
    }
    let area = rect.shrink(12.0);
    let painter = ui.ctx().layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        egui::Id::unique("drop-hint"),
    ));
    painter.rect_filled(area, 0, Tokens::fade(tokens.accent_soft, 0.85));
    for (from, to) in [
        (area.left_top(), area.right_top()),
        (area.right_top(), area.right_bottom()),
        (area.right_bottom(), area.left_bottom()),
        (area.left_bottom(), area.left_top()),
    ] {
        painter.add(egui::Shape::dotted_line(
            &[from, to],
            tokens.accent,
            6.0,
            1.2,
        ));
    }
    painter.text(
        area.center(),
        Align2::CENTER_CENTER,
        "drop to open",
        theme::mono(16.0),
        tokens.accent_text,
    );
}

/// `pdf`, `epub`… from the file's extension.
pub fn kind_of(path: &Path) -> String {
    path.extension()
        .map(|extension| extension.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// The file name without its extension, as a title.
fn title_of(path: &Path) -> String {
    path.file_stem()
        .or_else(|| path.file_name())
        .map(|name| name.to_string_lossy().replace(['_', '-'], " "))
        .unwrap_or_else(|| path.display().to_string())
}

/// When a document was opened: `today`, `yesterday`, `mon`, `oct 02`.
pub(crate) fn day(at: u64, now: u64) -> String {
    let (Some(then), Some(today)) = (
        Local.timestamp_opt(at as i64, 0).single(),
        Local.timestamp_opt(now as i64, 0).single(),
    ) else {
        return String::new();
    };
    match (today.date_naive() - then.date_naive()).num_days() {
        0 => "today".into(),
        1 => "yesterday".into(),
        2..=6 => then.format("%a").to_string().to_lowercase(),
        _ => then.format("%b %d").to_string().to_lowercase(),
    }
}

/// `Three`, `12`.
fn number_word(n: usize) -> String {
    const WORDS: [&str; 10] = [
        "Zero", "One", "Two", "Three", "Four", "Five", "Six", "Seven", "Eight", "Nine",
    ];
    WORDS
        .get(n)
        .map_or_else(|| n.to_string(), |word| (*word).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_and_kinds_come_from_the_file_name() {
        assert_eq!(
            title_of(Path::new("/books/zero2prod_20240903.pdf")),
            "zero2prod 20240903"
        );
        assert_eq!(kind_of(Path::new("/books/a.EPUB")), "epub");
    }

    #[test]
    fn progress_reads_from_the_page_and_count() {
        let doc = |page, pages, opened| Doc {
            path: PathBuf::from("/a.pdf"),
            title: "a".into(),
            kind: "pdf".into(),
            page,
            pages,
            opened,
        };
        assert_eq!(doc(4, Some(15), Some(1)).progress_label(), "27%");
        assert_eq!(doc(15, Some(15), Some(1)).progress_label(), "done");
        assert_eq!(doc(1, None, None).progress_label(), "new");
        assert_eq!(doc(1, None, Some(1)).progress_label(), "—");
        assert_eq!(doc(4, Some(15), Some(1)).kind_line(), "pdf · 15p");
    }

    #[test]
    fn documents_keep_one_order_when_times_tie() {
        use glyphst_store::{DocumentPosition, HistoryEntry};
        let mut library = ReaderStore::memory();
        let entry = |path: &str, opened| HistoryEntry {
            path: PathBuf::from(path),
            opened,
            position: DocumentPosition::fixed(0.0, 0.0, 1.0, 1),
        };
        library
            .replace_history_entries(vec![
                entry("/c.pdf", 5),
                entry("/b.pdf", 9),
                entry("/a.pdf", 5),
            ])
            .unwrap();
        let paths = |library: &ReaderStore| -> Vec<PathBuf> {
            documents(library, &BTreeMap::new())
                .into_iter()
                .map(|doc| doc.path)
                .collect()
        };
        let first = paths(&library);
        assert_eq!(first, ["/b.pdf", "/a.pdf", "/c.pdf"].map(PathBuf::from));
        for _ in 0..20 {
            assert_eq!(paths(&library), first);
        }
    }

    /// A document with a very long name keeps home in its column: the
    /// title wraps and ends in `…` instead of widening the sections.
    #[test]
    fn a_long_title_keeps_home_in_its_column() {
        use glyphst_store::{DocumentPosition, HistoryEntry};
        let dir = std::env::temp_dir().join(format!("glyphst-home-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let name = format!(
            "{} Just for Fun the Story of an Accidental Revolutionary.pdf",
            "Linus Torvalds David Diamond ".repeat(6)
        );
        let path = dir.join(name);
        std::fs::write(&path, b"").unwrap();
        let mut library = ReaderStore::memory();
        library
            .replace_history_entries(vec![HistoryEntry {
                path: path.clone(),
                opened: 5,
                position: DocumentPosition::fixed(0.0, 0.0, 1.0, 3),
            }])
            .unwrap();
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::fonts::embedded());
        theme::apply(&ctx, &theme::Appearance::default());
        let mut covers = Covers::new(&ctx);
        let mut home = Home::default();
        for width in [1440.0, 900.0] {
            for _ in 0..3 {
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(width, 900.0))),
                    ..Default::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    home.ui(
                        ui,
                        HomeContext {
                            library: &library,
                            page_counts: &BTreeMap::new(),
                            picking: false,
                            open_key: None,
                            covers: &mut covers,
                        },
                    );
                });
                output.textures_delta.clear();
            }
            let column = layout::column_width(width, layout::MAX_COLUMN);
            assert!(
                home.content.width() <= column + 0.5,
                "at {width}: {} wide in a {column} column",
                home.content.width()
            );
            assert!(home.content.right() <= width, "at {width}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn number_words_spell_out_small_counts() {
        assert_eq!(number_word(3), "Three");
        assert_eq!(number_word(12), "12");
    }
}
