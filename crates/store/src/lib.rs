//! Persistent per-file reader state backed by `data_dir()/store.redb`.
//!
//! Stores recent reading history, reading positions, bookmarks, highlights,
//! notes, per-document reading preferences, per-document OCR overrides, and
//! saved AI chat sessions (with content-addressed image attachments under
//! `data_dir()/ai-images/`).

use std::{
    collections::{HashMap, HashSet, VecDeque},
    error::Error,
    fmt, fs,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, anyhow};
pub use glyphst_core::{
    DocumentFormat, DocumentId, DocumentPageLayout, DocumentRotation, EpubReaderPreferences,
    HighlightColor, RegionImageReference, SemanticTextAnchor,
};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

mod agent_edits;
mod ai_sessions;
mod annotations;
mod bookmarks;
mod edits;
mod history;
mod model;
mod preferences;
mod storage;
mod storage_helpers;

#[cfg(test)]
mod tests;

pub use agent_edits::{StoreEdit, is_edit_conflict};

const MAX_HISTORY_ENTRIES: usize = 100;
const MAX_DOCUMENT_EDIT_HISTORY_ENTRIES: usize = 100;
const MAX_DOCUMENT_EDIT_HISTORIES: usize = 32;
const MAX_AI_SESSIONS: usize = 200;

const SCHEMA_VERSION: u64 = 1;
const SCHEMA_VERSION_KEY: &str = "schema_version";

const METADATA_TABLE: TableDefinition<&str, u64> = TableDefinition::new("metadata");
const HISTORY_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("history");
const BOOKMARKS_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("bookmarks");
const HIGHLIGHTS_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("highlights");
const NOTES_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("notes");
const DOCUMENT_PREFERENCES_TABLE: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("document_preferences");
const DOCUMENT_OCR_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("document_ocr");
const AI_SESSIONS_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("ai_sessions");

/// Lossless JSON encoding of an OS path (preserving non-UTF-8 Unix bytes and
/// unpaired Windows UTF-16 code units).
#[derive(Clone, Debug, Serialize, Deserialize)]
enum StoredPath {
    Unix(Vec<u8>),
    Windows(Vec<u16>),
}

impl StoredPath {
    fn from_path(path: &Path) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            Self::Unix(path.as_os_str().as_bytes().to_vec())
        }

        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt as _;
            Self::Windows(path.as_os_str().encode_wide().collect())
        }
    }

    fn into_path(self) -> Result<PathBuf> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt as _;
            match self {
                Self::Unix(bytes) => Ok(PathBuf::from(std::ffi::OsString::from_vec(bytes))),
                Self::Windows(_) => Err(anyhow!("Windows path found in a Unix reader database")),
            }
        }

        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt as _;
            match self {
                Self::Unix(_) => Err(anyhow!("Unix path found in a Windows reader database")),
                Self::Windows(units) => Ok(PathBuf::from(std::ffi::OsString::from_wide(&units))),
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredHistoryEntry {
    path: StoredPath,
    opened: u64,
    position: DocumentPosition,
}

impl From<&HistoryEntry> for StoredHistoryEntry {
    fn from(entry: &HistoryEntry) -> Self {
        Self {
            path: StoredPath::from_path(&entry.path),
            opened: entry.opened,
            position: entry.position.clone(),
        }
    }
}

impl StoredHistoryEntry {
    fn into_domain(self) -> Result<HistoryEntry> {
        Ok(HistoryEntry {
            path: self.path.into_path()?,
            opened: self.opened,
            position: self.position,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredBookmark {
    id: u64,
    path: StoredPath,
    title: Option<String>,
    position: DocumentPosition,
    created: u64,
}

impl From<&Bookmark> for StoredBookmark {
    fn from(bookmark: &Bookmark) -> Self {
        Self {
            id: bookmark.id,
            path: StoredPath::from_path(&bookmark.path),
            title: bookmark.title.clone(),
            position: bookmark.position.clone(),
            created: bookmark.created,
        }
    }
}

impl StoredBookmark {
    fn into_domain(self) -> Result<Bookmark> {
        Ok(Bookmark {
            id: self.id,
            path: self.path.into_path()?,
            title: self.title.filter(|title| !title.trim().is_empty()),
            position: self.position,
            created: self.created,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredHighlight {
    id: u64,
    path: StoredPath,
    color: HighlightColor,
    rects: Vec<HighlightRect>,
    semantic_range: Option<SemanticTextRange>,
    text: String,
    note: String,
    created: u64,
}

impl From<&Highlight> for StoredHighlight {
    fn from(highlight: &Highlight) -> Self {
        Self {
            id: highlight.id,
            path: StoredPath::from_path(&highlight.path),
            color: highlight.color,
            rects: highlight.rects.clone(),
            semantic_range: highlight.semantic_range.clone(),
            text: highlight.text.clone(),
            note: highlight.note.clone(),
            created: highlight.created,
        }
    }
}

impl StoredHighlight {
    fn into_domain(self) -> Result<Highlight> {
        Ok(Highlight {
            id: self.id,
            path: self.path.into_path()?,
            color: self.color,
            rects: self.rects,
            semantic_range: self.semantic_range,
            text: self.text,
            note: self.note,
            created: self.created,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredNote {
    id: u64,
    path: StoredPath,
    color: HighlightColor,
    rects: Vec<HighlightRect>,
    semantic_range: Option<SemanticTextRange>,
    text: String,
    body: String,
    created: u64,
}

impl From<&Note> for StoredNote {
    fn from(note: &Note) -> Self {
        Self {
            id: note.id,
            path: StoredPath::from_path(&note.path),
            color: note.color,
            rects: note.rects.clone(),
            semantic_range: note.semantic_range.clone(),
            text: note.text.clone(),
            body: note.body.clone(),
            created: note.created,
        }
    }
}

impl StoredNote {
    fn into_domain(self) -> Result<Note> {
        Ok(Note {
            id: self.id,
            path: self.path.into_path()?,
            color: self.color,
            rects: self.rects,
            semantic_range: self.semantic_range,
            text: self.text,
            body: self.body,
            created: self.created,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredDocumentPreferences {
    path: StoredPath,
    target_language: String,
    epub: Option<EpubReaderPreferences>,
    rotation: DocumentRotation,
    page_layout: DocumentPageLayout,
}

impl From<&DocumentPreferences> for StoredDocumentPreferences {
    fn from(preferences: &DocumentPreferences) -> Self {
        Self {
            path: StoredPath::from_path(&preferences.path),
            target_language: preferences.target_language.clone(),
            epub: preferences.epub,
            rotation: preferences.rotation,
            page_layout: preferences.page_layout,
        }
    }
}

impl StoredDocumentPreferences {
    fn into_domain(self) -> Result<DocumentPreferences> {
        Ok(DocumentPreferences {
            path: self.path.into_path()?,
            target_language: self.target_language,
            epub: self.epub,
            rotation: self.rotation,
            page_layout: self.page_layout,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredDocumentOcr {
    path: StoredPath,
    engine: String,
    mode: Option<String>,
}

impl From<&DocumentOcr> for StoredDocumentOcr {
    fn from(ocr: &DocumentOcr) -> Self {
        Self {
            path: StoredPath::from_path(&ocr.path),
            engine: ocr.engine.clone(),
            mode: ocr.mode.clone(),
        }
    }
}

impl StoredDocumentOcr {
    fn into_domain(self) -> Result<DocumentOcr> {
        Ok(DocumentOcr {
            path: self.path.into_path()?,
            engine: self.engine,
            mode: self.mode,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredAiSessionMessage {
    role: AiSessionRole,
    content: String,
    request_content: Option<String>,
    references: Vec<AiMentionReference>,
    occurrences: Vec<AiMentionOccurrence>,
    images: Vec<AiSessionImage>,
    agent_parts: Vec<AiSessionAgentPart>,
    document_path: Option<StoredPath>,
    document_label: Option<String>,
    mentions: Vec<AiSessionMention>,
    sent_at: Option<u64>,
    duration_ms: Option<u64>,
}

impl From<&AiSessionMessage> for StoredAiSessionMessage {
    fn from(message: &AiSessionMessage) -> Self {
        Self {
            role: message.role,
            content: message.content.clone(),
            request_content: message.request_content.clone(),
            references: message.references.clone(),
            occurrences: message.occurrences.clone(),
            images: message.images.clone(),
            agent_parts: message.agent_parts.clone(),
            document_path: message.document_path.as_deref().map(StoredPath::from_path),
            document_label: message.document_label.clone(),
            mentions: message.mentions.clone(),
            sent_at: message.sent_at,
            duration_ms: message.duration_ms,
        }
    }
}

impl StoredAiSessionMessage {
    fn into_domain(self) -> Result<AiSessionMessage> {
        Ok(AiSessionMessage {
            role: self.role,
            content: self.content,
            request_content: self.request_content,
            references: self.references,
            occurrences: self.occurrences,
            images: self.images,
            agent_parts: self.agent_parts,
            document_path: self.document_path.map(StoredPath::into_path).transpose()?,
            document_label: self.document_label,
            mentions: self.mentions,
            sent_at: self.sent_at,
            duration_ms: self.duration_ms,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredAiSession {
    id: u64,
    title: String,
    messages: Vec<StoredAiSessionMessage>,
    queued_messages: Vec<StoredAiSessionMessage>,
    created: u64,
    updated: u64,
    summary: Option<AiSessionSummary>,
    agent: Option<AiSessionAgent>,
}

impl From<&AiSession> for StoredAiSession {
    fn from(session: &AiSession) -> Self {
        Self {
            id: session.id,
            title: session.title.clone(),
            messages: session
                .messages
                .iter()
                .map(StoredAiSessionMessage::from)
                .collect(),
            queued_messages: session
                .queued_messages
                .iter()
                .map(StoredAiSessionMessage::from)
                .collect(),
            created: session.created,
            updated: session.updated,
            summary: session.summary.clone(),
            agent: session.agent.clone(),
        }
    }
}

impl StoredAiSession {
    fn into_domain(self) -> Result<AiSession> {
        Ok(AiSession {
            id: self.id,
            title: self.title,
            messages: self
                .messages
                .into_iter()
                .map(StoredAiSessionMessage::into_domain)
                .collect::<Result<_>>()?,
            queued_messages: self
                .queued_messages
                .into_iter()
                .map(StoredAiSessionMessage::into_domain)
                .collect::<Result<_>>()?,
            created: self.created,
            updated: self.updated,
            summary: self.summary,
            agent: self.agent,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DocumentPosition {
    pub scroll_x_doc: f32,
    pub scroll_y_doc: f32,
    pub zoom: f32,
    pub page: usize,
    pub semantic: Option<ReflowPosition>,
}

impl DocumentPosition {
    pub fn fixed(scroll_x_doc: f32, scroll_y_doc: f32, zoom: f32, page: usize) -> Self {
        Self {
            scroll_x_doc,
            scroll_y_doc,
            zoom,
            page,
            semantic: None,
        }
    }

    pub fn reflow(
        anchor: SemanticTextAnchor,
        viewport_fraction: f32,
        progress: f32,
        zoom: f32,
        generated_page: usize,
    ) -> Self {
        Self {
            scroll_x_doc: 0.0,
            scroll_y_doc: 0.0,
            zoom,
            page: generated_page,
            semantic: Some(ReflowPosition {
                anchor,
                viewport_fraction: finite_fraction(viewport_fraction),
                progress: finite_fraction(progress),
            }),
        }
    }

    pub fn is_reflow(&self) -> bool {
        self.semantic.is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReflowPosition {
    pub anchor: SemanticTextAnchor,
    pub viewport_fraction: f32,
    pub progress: f32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticTextRange {
    pub start: SemanticTextAnchor,
    pub end: SemanticTextAnchor,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub path: PathBuf,
    pub opened: u64,
    pub position: DocumentPosition,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Bookmark {
    pub id: u64,
    pub path: PathBuf,
    pub title: Option<String>,
    pub position: DocumentPosition,
    pub created: u64,
}

impl Bookmark {
    fn normalize(&mut self) {
        self.title = self
            .title
            .take()
            .map(|title| title.trim().to_string())
            .filter(|title| !title.is_empty());
    }

    fn is_valid(&self) -> bool {
        !self.path.as_os_str().is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct HighlightRect {
    pub page_idx: usize,
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl HighlightRect {
    pub fn contains(&self, page_idx: usize, x: f32, y: f32) -> bool {
        self.page_idx == page_idx && x >= self.x0 && x <= self.x1 && y >= self.y0 && y <= self.y1
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Highlight {
    pub id: u64,
    pub path: PathBuf,
    pub color: HighlightColor,
    pub rects: Vec<HighlightRect>,
    pub semantic_range: Option<SemanticTextRange>,
    pub text: String,
    pub note: String,
    pub created: u64,
}

impl Highlight {
    fn normalize(&mut self) {
        self.text = self.text.trim().to_string();
        self.note = self.note.trim().to_string();
    }

    fn is_valid(&self) -> bool {
        !self.path.as_os_str().is_empty()
            && (!self.rects.is_empty()
                || self
                    .semantic_range
                    .as_ref()
                    .is_some_and(valid_semantic_range))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Note {
    pub id: u64,
    pub path: PathBuf,
    pub color: HighlightColor,
    pub rects: Vec<HighlightRect>,
    pub semantic_range: Option<SemanticTextRange>,
    pub text: String,
    pub body: String,
    pub created: u64,
}

impl Note {
    fn normalize(&mut self) {
        self.text = self.text.trim().to_string();
        self.body = self.body.trim().to_string();
    }

    fn is_valid(&self) -> bool {
        !self.path.as_os_str().is_empty()
            && (!self.rects.is_empty()
                || self
                    .semantic_range
                    .as_ref()
                    .is_some_and(valid_semantic_range))
            && !self.body.is_empty()
    }
}

struct AnnotationGeometry {
    rects: Vec<HighlightRect>,
    semantic_range: Option<SemanticTextRange>,
}

impl AnnotationGeometry {
    fn fixed(rects: Vec<HighlightRect>) -> Self {
        Self {
            rects,
            semantic_range: None,
        }
    }

    fn reflow(rects: Vec<HighlightRect>, semantic_range: SemanticTextRange) -> Self {
        Self {
            rects,
            semantic_range: Some(semantic_range),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AiSessionRole {
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum AiMentionReference {
    Selection,
    DocumentText,
    Page { page: usize },
    PageImage { page: usize },
    DocumentImage,
    RegionImage { reference: RegionImageReference },
    SelectedPagesText { pages: Vec<usize> },
    SelectedPagesImage { pages: Vec<usize> },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AiMentionOccurrence {
    pub start: usize,
    pub end: usize,
    pub reference: AiMentionReference,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AiSessionMessage {
    pub role: AiSessionRole,
    pub content: String,
    pub request_content: Option<String>,
    pub references: Vec<AiMentionReference>,
    pub occurrences: Vec<AiMentionOccurrence>,
    pub images: Vec<AiSessionImage>,
    pub agent_parts: Vec<AiSessionAgentPart>,
    /// Normalized internal source used to resolve document-scoped mentions.
    /// It is never included in prompts or tool output.
    pub document_path: Option<PathBuf>,
    pub document_label: Option<String>,
    /// The chips of a user message, at their `[label]` in `content`.
    pub mentions: Vec<AiSessionMention>,
    /// When a user message was sent, in seconds since the epoch.
    pub sent_at: Option<u64>,
    /// How long an answer took.
    pub duration_ms: Option<u64>,
}

/// A chip in a sent message: an `@` mention or a picture.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiSessionMention {
    /// The bytes of the message's content its `[label]` takes.
    pub start: usize,
    pub end: usize,
    pub label: String,
    /// What it was: `pages`, `page_images`, `document`, `section`,
    /// `selection`, `annotation`, or `image`.
    pub kind: String,
    /// The text it attached when that was copied (a selection or an
    /// annotation), for its preview.
    pub text: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiSessionImage {
    /// Lowercase SHA-256 digest used as the managed asset key.
    pub asset_id: String,
    pub name: Option<String>,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
    pub byte_len: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AiSessionToolStatus {
    Pending,
    Running,
    Completed,
    Error,
    Canceled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AiSessionToolResultPart {
    Text(String),
    Image(AiSessionImage),
}

/// Provider-neutral continuation state and visible tool trace for an assistant
/// message. Provider-owned reasoning is stored opaquely and never rendered as
/// assistant prose.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum AiSessionAgentPart {
    AssistantText(String),
    ToolCall {
        id: String,
        name: String,
        arguments: String,
        status: AiSessionToolStatus,
    },
    ToolResult {
        call_id: String,
        tool_name: String,
        content: Vec<AiSessionToolResultPart>,
        is_error: bool,
    },
    OpaqueReasoning {
        api_style: String,
        value: String,
    },
    /// A readable summary of the model's reasoning, shown and never sent.
    Reasoning(String),
}

/// What replaced the start of a long conversation for the model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AiSessionSummary {
    pub text: String,
    /// The messages before this index are summarized and no longer sent.
    pub until: usize,
}

/// The external agent a conversation runs on, and its own session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AiSessionAgent {
    /// The agent's id, such as `claude-code`.
    pub agent: String,
    /// The agent's session to resume.
    pub session: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AiSession {
    pub id: u64,
    pub title: String,
    pub messages: Vec<AiSessionMessage>,
    pub queued_messages: Vec<AiSessionMessage>,
    pub created: u64,
    pub updated: u64,
    pub summary: Option<AiSessionSummary>,
    /// `None` for the built-in assistant.
    pub agent: Option<AiSessionAgent>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DocumentPreferences {
    pub path: PathBuf,
    pub target_language: String,
    pub epub: Option<EpubReaderPreferences>,
    pub rotation: DocumentRotation,
    pub page_layout: DocumentPageLayout,
}

impl DocumentPreferences {
    fn is_empty(&self) -> bool {
        self.target_language.is_empty()
            && self.epub.is_none()
            && self.rotation == DocumentRotation::default()
            && self.page_layout == DocumentPageLayout::default()
    }
}

/// How one document's pages are recognised, instead of the settings':
/// `engine` is `local:<model>`, `paddle`, `unlimited` or `off`; `mode`
/// (`auto`, `always`) when it differs from the settings'.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentOcr {
    pub path: PathBuf,
    pub engine: String,
    pub mode: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReaderState {
    pub history: Vec<HistoryEntry>,
    pub bookmarks: Vec<Bookmark>,
    pub highlights: Vec<Highlight>,
    pub notes: Vec<Note>,
    pub ai_sessions: Vec<AiSession>,
    pub document_preferences: Vec<DocumentPreferences>,
    pub document_ocr: Vec<DocumentOcr>,
    next_bookmark_id: u64,
    next_highlight_id: u64,
    next_note_id: u64,
    next_ai_session_id: u64,
}

pub struct ReaderStore {
    state: ReaderState,
    database: Option<Arc<Database>>,
    data_root: Option<PathBuf>,
    ai_image_memory: HashMap<String, Vec<u8>>,
    startup_error: Option<String>,
    document_edit_histories: HashMap<PathBuf, DocumentEditHistory>,
    next_document_edit_sequence: u64,
    bookmarks_revision: u64,
    /// Collects the edits made inside [`ReaderStore::record_edits`].
    edit_recorder: Option<Vec<StoreEdit>>,
    history_entry_revisions: Arc<Mutex<HashMap<PathBuf, u64>>>,
}

pub struct HistoryEntryPersistenceSnapshot {
    database: Arc<Database>,
    entry: HistoryEntry,
    latest_revisions: Arc<Mutex<HashMap<PathBuf, u64>>>,
    revision: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
enum DocumentEdit {
    Bookmark {
        before: Option<Bookmark>,
        after: Option<Bookmark>,
    },
    Highlight {
        before: Option<Highlight>,
        after: Option<Highlight>,
    },
    HighlightColor {
        before: Highlight,
        after: HighlightColor,
    },
    Note {
        before: Option<Note>,
        after: Option<Note>,
    },
    NoteUpdate {
        before: Note,
        after_body: String,
        after_color: HighlightColor,
    },
    Rotation {
        path: PathBuf,
        before: DocumentRotation,
        after: DocumentRotation,
    },
}

impl DocumentEdit {
    fn path(&self) -> &Path {
        match self {
            Self::Bookmark { before, after } => before
                .as_ref()
                .or(after.as_ref())
                .map(|bookmark| bookmark.path.as_path())
                .expect("bookmark edit must contain a snapshot"),
            Self::Highlight { before, after } => before
                .as_ref()
                .or(after.as_ref())
                .map(|highlight| highlight.path.as_path())
                .expect("highlight edit must contain a snapshot"),
            Self::HighlightColor { before, .. } => &before.path,
            Self::Note { before, after } => before
                .as_ref()
                .or(after.as_ref())
                .map(|note| note.path.as_path())
                .expect("note edit must contain a snapshot"),
            Self::NoteUpdate { before, .. } => &before.path,
            Self::Rotation { path, .. } => path,
        }
    }

    fn is_bookmark(&self) -> bool {
        matches!(self, Self::Bookmark { .. })
    }

    fn bump_revision(&self, revision: &mut DocumentEditRevision) {
        match self {
            Self::Bookmark { .. } => {}
            Self::Highlight { .. }
            | Self::HighlightColor { .. }
            | Self::Note { .. }
            | Self::NoteUpdate { .. } => {
                revision.annotations = revision.annotations.wrapping_add(1);
            }
            Self::Rotation { .. } => {
                revision.rotation = revision.rotation.wrapping_add(1);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DocumentEditRevision {
    pub annotations: u64,
    pub rotation: u64,
}

#[derive(Default)]
struct DocumentEditHistory {
    undo: VecDeque<DocumentEdit>,
    redo: Vec<DocumentEdit>,
    revision: DocumentEditRevision,
    last_used: u64,
}

#[derive(Clone, Copy)]
enum DocumentEditDirection {
    Undo,
    Redo,
}

#[derive(Debug)]
struct DocumentEditConflict(&'static str);

impl fmt::Display for DocumentEditConflict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} changed outside undo history", self.0)
    }
}

impl Error for DocumentEditConflict {}

/// `path` absolute with its links resolved. A path that doesn't exist yet
/// resolves through its deepest existing folder, so it names the same place
/// once created (macOS's temporary folder, for one, is a link).
pub fn normalize_path(path: &Path) -> PathBuf {
    if let Ok(path) = fs::canonicalize(path) {
        return path;
    }
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    absolute
        .ancestors()
        .skip(1)
        .find_map(|ancestor| {
            let rest = absolute.strip_prefix(ancestor).ok()?;
            Some(fs::canonicalize(ancestor).ok()?.join(rest))
        })
        .unwrap_or(absolute)
}

fn finite_fraction(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

fn valid_semantic_range(range: &SemanticTextRange) -> bool {
    !range.start.quote.is_empty()
        && !range.end.quote.is_empty()
        && range.start.logical_offset <= range.end.logical_offset
}

pub fn current_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}
