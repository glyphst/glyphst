use crate::storage_helpers::*;
use crate::*;

fn position(page: usize) -> DocumentPosition {
    DocumentPosition::fixed(page as f32, page as f32 * 10.0, 1.25, page)
}

fn rect(page_idx: usize) -> HighlightRect {
    HighlightRect {
        page_idx,
        x0: 10.0,
        y0: 20.0,
        x1: 30.0,
        y1: 40.0,
    }
}

fn temp_store_path(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "glyphst-store-{name}-{}-{nanos}.redb",
        std::process::id()
    ))
}

fn cleanup(path: &Path) {
    let _ = fs::remove_file(path);
    let _ = fs::remove_dir_all(path.with_extension("store-data"));
}

#[test]
fn memory_store_replaces_history_without_persistence() {
    let mut store = ReaderStore::memory();
    let entry = HistoryEntry {
        path: PathBuf::from("/tmp/in-memory.pdf"),
        opened: 1,
        position: position(1),
    };
    store.replace_history_entries(vec![entry.clone()]).unwrap();
    assert_eq!(store.history_entries(), &[entry]);
    assert!(store.save().is_err());
}

#[test]
fn current_storage_uses_clean_json_tables() {
    let dir = temp_store_path("current-json").with_extension("dir");
    let database_path = dir.join("store.redb");
    let document_path = PathBuf::from("/tmp/current-json.pdf");
    {
        let mut store =
            ReaderStore::open_current_with_root(database_path.clone(), dir.clone()).unwrap();
        store
            .replace_history_entries(vec![HistoryEntry {
                path: document_path.clone(),
                opened: 42,
                position: position(7),
            }])
            .unwrap();
    }
    assert!(dir.join("ai-images").is_dir());
    assert!(dir.join(".staging").is_dir());
    assert!(!dir.join("files").exists());
    assert!(!dir.join(".deleting").exists());

    {
        let database = Database::open(&database_path).unwrap();
        let read_txn = database.begin_read().unwrap();
        let metadata = read_txn.open_table(METADATA_TABLE).unwrap();
        assert_eq!(
            metadata.get(SCHEMA_VERSION_KEY).unwrap().unwrap().value(),
            SCHEMA_VERSION
        );
        let history = read_txn.open_table(HISTORY_TABLE).unwrap();
        let encoded = history
            .get(history_key(&document_path).as_slice())
            .unwrap()
            .unwrap();
        assert_eq!(encoded.value().first(), Some(&b'{'));
    }

    let reopened = ReaderStore::open_current_with_root(database_path, dir.clone()).unwrap();
    assert_eq!(reopened.history_position(&document_path), Some(position(7)));
    drop(reopened);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn current_storage_leaves_legacy_library_untouched() {
    let dir = temp_store_path("legacy-library").with_extension("dir");
    let legacy_dir = dir.join("library-v2");
    fs::create_dir_all(&legacy_dir).unwrap();
    let legacy = legacy_dir.join("library.redb");
    let sentinel = b"legacy-library-v2-sentinel";
    fs::write(&legacy, sentinel).unwrap();

    let store = ReaderStore::open_current_with_root(dir.join("store.redb"), dir.clone()).unwrap();
    assert!(store.history_entries().is_empty());
    assert_eq!(fs::read(&legacy).unwrap(), sentinel);
    drop(store);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn current_storage_rejects_unsupported_schema_without_replacing_it() {
    let path = temp_store_path("unsupported-schema");
    let unsupported = SCHEMA_VERSION + 1;
    {
        let database = Database::create(&path).unwrap();
        let write = database.begin_write().unwrap();
        write
            .open_table(METADATA_TABLE)
            .unwrap()
            .insert(SCHEMA_VERSION_KEY, unsupported)
            .unwrap();
        write.commit().unwrap();
    }

    let error = ReaderStore::open_for_test(path.clone())
        .err()
        .expect("unsupported schema must fail to open");
    assert!(
        error
            .to_string()
            .contains("unsupported reader store schema version")
    );
    assert!(!path.with_extension("store-data").exists());
    let database = Database::open(&path).unwrap();
    let read = database.begin_read().unwrap();
    assert_eq!(
        read.open_table(METADATA_TABLE)
            .unwrap()
            .get(SCHEMA_VERSION_KEY)
            .unwrap()
            .unwrap()
            .value(),
        unsupported
    );
    cleanup(&path);
}

#[test]
fn history_is_deduplicated_sorted_and_capped() {
    let mut state = ReaderState::default();
    state.record_history_at(Path::new("/tmp/a.pdf"), position(1), 10);
    state.record_history_at(Path::new("/tmp/b.pdf"), position(2), 11);
    state.record_history_at(Path::new("/tmp/a.pdf"), position(3), 12);
    assert_eq!(state.history.len(), 2);
    assert_eq!(state.history[0].position.page, 3);

    for ix in 0..MAX_HISTORY_ENTRIES + 5 {
        state.record_history_at(
            Path::new(&format!("/tmp/cap-{ix}.pdf")),
            position(ix + 1),
            100 + ix as u64,
        );
    }
    assert_eq!(state.history.len(), MAX_HISTORY_ENTRIES);
    assert_eq!(
        state.history[0].opened,
        100 + (MAX_HISTORY_ENTRIES + 4) as u64
    );
}

#[test]
fn stale_background_history_writes_do_not_overwrite_newer_positions() {
    let path = temp_store_path("ordered-history");
    let doc = Path::new("/tmp/ordered-history.pdf");
    {
        let mut store = ReaderStore::open_for_test(path.clone()).unwrap();
        store.record_history(doc, position(1));
        let stale = store.history_entry_persistence_snapshot(doc).unwrap();
        store.record_history(doc, position(2));
        let current = store.history_entry_persistence_snapshot(doc).unwrap();
        current.persist().unwrap();
        stale.persist().unwrap();
    }
    let store = ReaderStore::open_for_test(path.clone()).unwrap();
    assert_eq!(store.history_position(doc).unwrap().page, 2);
    cleanup(&path);
}

#[test]
fn removes_missing_and_selected_history_entries_without_deleting_files() {
    let path = temp_store_path("remove-history");
    let existing = temp_store_path("existing").with_extension("pdf");
    let missing = temp_store_path("missing").with_extension("pdf");
    fs::write(&existing, b"%PDF-1.4\n").unwrap();
    {
        let mut store = ReaderStore::open_for_test(path.clone()).unwrap();
        store.record_history(&existing, position(1));
        store.record_history(&missing, position(2));
        assert!(store.remove_missing_history_entries().unwrap());
        assert_eq!(store.history_entries().len(), 1);
        assert!(!store.remove_missing_history_entries().unwrap());
        assert_eq!(
            store
                .remove_history_entries(std::slice::from_ref(&existing))
                .unwrap(),
            1
        );
        assert!(store.history_entries().is_empty());
        assert!(existing.is_file());
    }
    let _ = fs::remove_file(existing);
    cleanup(&path);
}

#[test]
fn persists_and_undoes_bookmarks_highlights_notes_and_preferences() {
    let path = temp_store_path("round-trip");
    let doc = Path::new("/tmp/a.pdf");
    {
        let mut store = ReaderStore::open_for_test(path.clone()).unwrap();
        let bm = store
            .add_bookmark(doc, Some("Intro".into()), position(1))
            .unwrap();
        assert!(
            store
                .update_bookmark_title(bm, Some("Ch 1".into()))
                .unwrap()
        );
        let hl = store
            .add_highlight(doc, HighlightColor::Yellow, vec![rect(0)], "quote", "n")
            .unwrap();
        assert!(
            store
                .set_highlight_color(hl.id, HighlightColor::Green)
                .unwrap()
        );
        let note = store
            .add_note(doc, HighlightColor::Blue, vec![rect(1)], "span", "body")
            .unwrap();
        assert!(
            store
                .update_note(note.id, "updated", HighlightColor::Pink)
                .unwrap()
        );
        assert!(
            store
                .set_document_rotation(doc, DocumentRotation::Degrees90)
                .unwrap()
        );
        assert!(
            store
                .set_document_page_layout(doc, DocumentPageLayout::TwoColumn)
                .unwrap()
        );
        store.set_document_target_language(doc, "ZH-Hans").unwrap();
        store
            .set_document_ocr(
                doc,
                Some(("local:pp-ocrv6-small".into(), Some("always".into()))),
            )
            .unwrap();

        assert!(store.can_undo_document(doc));
        assert!(store.undo_document(doc).unwrap());
        assert_eq!(store.document_rotation(doc), DocumentRotation::default());
        assert!(store.redo_document(doc).unwrap());
        assert_eq!(store.document_rotation(doc), DocumentRotation::Degrees90);
        assert_eq!(store.highlight_count(), 1);
        assert_eq!(store.note_count(), 1);
        assert_eq!(store.bookmarks().len(), 1);
    }

    let mut reopened = ReaderStore::open_for_test(path.clone()).unwrap();
    assert_eq!(
        reopened.bookmarks_for(doc)[0].title.as_deref(),
        Some("Ch 1")
    );
    assert_eq!(reopened.highlights_for(doc)[0].color, HighlightColor::Green);
    assert_eq!(reopened.notes_for(doc)[0].body, "updated");
    assert_eq!(reopened.document_rotation(doc), DocumentRotation::Degrees90);
    assert_eq!(
        reopened.document_page_layout(doc),
        DocumentPageLayout::TwoColumn
    );
    assert_eq!(
        reopened.document_target_language(doc).as_deref(),
        Some("zh-hans")
    );
    assert_eq!(
        reopened.document_ocr(doc).unwrap().engine,
        "local:pp-ocrv6-small"
    );
    reopened.set_document_ocr(doc, None).unwrap();
    assert!(reopened.document_ocr(doc).is_none());
    cleanup(&path);
}

#[test]
fn ai_sessions_and_images_round_trip_and_gc_on_delete() {
    let path = temp_store_path("ai-sessions");
    let png_bytes = b"\x89PNG\r\n\x1a\nfake-image-payload";
    let (session_id, image);
    {
        let mut store = ReaderStore::open_for_test(path.clone()).unwrap();
        image = store
            .install_ai_image(Some("page.png"), "image/png", 10, 10, png_bytes)
            .unwrap();
        assert_eq!(store.load_ai_image(&image).unwrap(), png_bytes);
        session_id = store.next_ai_session_id();
        store
            .save_ai_session(AiSession {
                id: session_id,
                title: "  ".into(),
                messages: vec![AiSessionMessage {
                    role: AiSessionRole::User,
                    content: "Explain [Selection, p. 2]".into(),
                    request_content: None,
                    references: vec![AiMentionReference::Selection],
                    occurrences: Vec::new(),
                    images: vec![image.clone()],
                    agent_parts: vec![AiSessionAgentPart::Reasoning("Checked p. 2".into())],
                    document_path: None,
                    document_label: None,
                    mentions: vec![AiSessionMention {
                        start: 8,
                        end: 25,
                        label: "Selection, p. 2".into(),
                        kind: "selection".into(),
                        text: Some("words".into()),
                    }],
                    sent_at: Some(1_760_000_000),
                    duration_ms: None,
                }],
                queued_messages: Vec::new(),
                created: 1,
                updated: 2,
                summary: None,
                agent: None,
            })
            .unwrap();
    }
    let mut reopened = ReaderStore::open_for_test(path.clone()).unwrap();
    let sessions = reopened.ai_sessions();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].title, "New Chat");
    assert_eq!(reopened.load_ai_image(&image).unwrap(), png_bytes);
    reopened.delete_ai_session(session_id).unwrap();
    assert!(reopened.ai_sessions().is_empty());
    assert!(reopened.load_ai_image(&image).is_err());
    cleanup(&path);
}

#[test]
fn document_preference_writes_fail_when_database_is_unavailable() {
    let mut store = ReaderStore::memory();
    let doc = Path::new("/tmp/no-db.pdf");
    assert!(
        store
            .set_document_rotation(doc, DocumentRotation::Degrees90)
            .is_err()
    );
    assert!(store.set_document_target_language(doc, "en").is_err());
    assert!(
        store
            .set_document_ocr(doc, Some(("off".into(), None)))
            .is_err()
    );
}

#[cfg(unix)]
#[test]
fn non_utf8_paths_round_trip_without_colliding() {
    use std::os::unix::ffi::OsStringExt as _;

    let path = temp_store_path("non-utf8");
    let raw = PathBuf::from(std::ffi::OsString::from_vec(vec![
        b'/', b't', b'm', b'p', b'/', 0xff, b'.', b'p', b'd', b'f',
    ]));
    let replacement = PathBuf::from("/tmp/\u{fffd}.pdf");
    assert_ne!(history_key(&raw), history_key(&replacement));
    {
        let mut store = ReaderStore::open_for_test(path.clone()).unwrap();
        store.record_history(&raw, position(1));
        store.record_history(&replacement, position(2));
        store.save().unwrap();
    }
    let reopened = ReaderStore::open_for_test(path.clone()).unwrap();
    assert_eq!(reopened.history_entries().len(), 2);
    assert_eq!(reopened.history_position(&raw), Some(position(1)));
    assert_eq!(reopened.history_position(&replacement), Some(position(2)));
    cleanup(&path);
}

#[test]
fn an_older_redb_format_is_kept_aside_and_replaced() {
    let path = temp_store_path("older-redb-format");
    Database::create(&path).unwrap();
    let mut bytes = fs::read(&path).unwrap();
    bytes[64] = 2;
    bytes[64 + 128] = 2;
    fs::write(&path, &bytes).unwrap();

    let store = ReaderStore::open_for_test(path.clone()).unwrap();
    assert!(store.startup_error().is_none());
    let aside = path.with_extension("redb2-format");
    assert_eq!(fs::read(&aside).unwrap(), bytes);

    drop(store);
    assert!(Database::open(&path).is_ok());
    let _ = fs::remove_file(&aside);
    cleanup(&path);
}
