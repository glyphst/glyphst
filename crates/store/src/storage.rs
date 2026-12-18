use crate::storage_helpers::*;
use crate::*;

impl HistoryEntryPersistenceSnapshot {
    pub fn persist(self) -> Result<()> {
        let write_txn = self.database.begin_write()?;
        let is_current = self
            .latest_revisions
            .lock()
            .expect("history persistence revisions lock poisoned")
            .get(&self.entry.path)
            .is_some_and(|revision| *revision == self.revision);
        if !is_current {
            return Ok(());
        }
        {
            let mut table = write_txn.open_table(HISTORY_TABLE)?;
            let key = history_key(&self.entry.path);
            let encoded = encode(&StoredHistoryEntry::from(&self.entry))?;
            table.insert(key.as_slice(), encoded.as_slice())?;
        }
        write_txn.commit()?;
        Ok(())
    }
}

impl ReaderStore {
    pub fn memory() -> Self {
        Self {
            state: ReaderState::default(),
            database: None,
            data_root: None,
            ai_image_memory: HashMap::new(),
            startup_error: None,
            document_edit_histories: HashMap::new(),
            next_document_edit_sequence: 0,
            bookmarks_revision: 0,
            edit_recorder: None,
            history_entry_revisions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn load() -> Self {
        let path = store_path();
        match Self::open_current_with_root(path, store_root()) {
            Ok(store) => store,
            Err(error) => {
                eprintln!("failed to open reader store database: {error:#}");
                let mut store = Self::memory();
                store.startup_error = Some(format!("{error:#}"));
                store
            }
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn open_for_test(path: PathBuf) -> Result<Self> {
        let data_root = path.with_extension("store-data");
        Self::open_current_with_root(path, data_root)
    }

    pub(crate) fn open_current_with_root(path: PathBuf, data_root: PathBuf) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            create_private_directory(parent)?;
        }

        let (database, replaced) = open_replacing_old_format(&path)?;
        if let Some(aside) = replaced {
            eprintln!(
                "reader store used an older database format; kept it at {} and started a new store",
                aside.display()
            );
        }
        restrict_store_file(&path)?;
        ensure_current_tables(&database)?;
        ensure_store_directories(&data_root)?;
        let data_root = normalize_path(&data_root);
        let state = load_current_state(&database)?;

        let store = Self {
            state,
            database: Some(Arc::new(database)),
            data_root: Some(data_root),
            ai_image_memory: HashMap::new(),
            startup_error: None,
            document_edit_histories: HashMap::new(),
            next_document_edit_sequence: 0,
            bookmarks_revision: 0,
            edit_recorder: None,
            history_entry_revisions: Arc::new(Mutex::new(HashMap::new())),
        };
        if let Err(error) = store.prune_ai_session_rows() {
            eprintln!("failed to prune expired AI sessions: {error:#}");
        }
        Ok(store)
    }

    pub fn startup_error(&self) -> Option<&str> {
        self.startup_error.as_deref()
    }

    pub(crate) fn write_history(&self) -> Result<()> {
        self.write_history_entries(&self.state.history)
    }

    pub(crate) fn write_history_entries(&self, history: &[HistoryEntry]) -> Result<()> {
        let Some(database) = &self.database else {
            return Err(anyhow!("reader store database is unavailable"));
        };
        self.history_entry_revisions
            .lock()
            .expect("history persistence revisions lock poisoned")
            .clear();
        let valid_paths = history
            .iter()
            .map(|entry| history_key(&entry.path))
            .collect::<HashSet<_>>();
        let write_txn = database.begin_write()?;
        {
            let mut table = write_txn.open_table(HISTORY_TABLE)?;
            let mut existing_paths = Vec::new();
            for entry in table.iter()? {
                let (path, _) = entry?;
                existing_paths.push(path.value().to_vec());
            }
            for path in existing_paths {
                if !valid_paths.contains(&path) {
                    table.remove(path.as_slice())?;
                }
            }
            for entry in history {
                let key = history_key(&entry.path);
                let encoded = encode(&StoredHistoryEntry::from(entry))?;
                table.insert(key.as_slice(), encoded.as_slice())?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    pub(crate) fn write_bookmark(&self, bookmark: &Bookmark) -> Result<()> {
        let Some(database) = &self.database else {
            return Err(anyhow!("reader store database is unavailable"));
        };
        let write_txn = database.begin_write()?;
        {
            let mut table = write_txn.open_table(BOOKMARKS_TABLE)?;
            let encoded = encode(&StoredBookmark::from(bookmark))?;
            table.insert(bookmark.id, encoded.as_slice())?;
        }
        write_txn.commit()?;
        Ok(())
    }

    pub(crate) fn remove_bookmark_from_database(&self, id: u64) -> Result<()> {
        let Some(database) = &self.database else {
            return Err(anyhow!("reader store database is unavailable"));
        };
        let write_txn = database.begin_write()?;
        {
            let mut table = write_txn.open_table(BOOKMARKS_TABLE)?;
            table.remove(id)?;
        }
        write_txn.commit()?;
        Ok(())
    }

    pub(crate) fn write_highlight(&self, highlight: &Highlight) -> Result<()> {
        let Some(database) = &self.database else {
            return Err(anyhow!("reader store database is unavailable"));
        };
        let write_txn = database.begin_write()?;
        {
            let mut table = write_txn.open_table(HIGHLIGHTS_TABLE)?;
            let encoded = encode(&StoredHighlight::from(highlight))?;
            table.insert(highlight.id, encoded.as_slice())?;
        }
        write_txn.commit()?;
        Ok(())
    }

    pub(crate) fn remove_highlight_from_database(&self, id: u64) -> Result<()> {
        let Some(database) = &self.database else {
            return Err(anyhow!("reader store database is unavailable"));
        };
        let write_txn = database.begin_write()?;
        {
            let mut table = write_txn.open_table(HIGHLIGHTS_TABLE)?;
            table.remove(id)?;
        }
        write_txn.commit()?;
        Ok(())
    }

    pub(crate) fn write_note(&self, note: &Note) -> Result<()> {
        let Some(database) = &self.database else {
            return Err(anyhow!("reader store database is unavailable"));
        };
        let write_txn = database.begin_write()?;
        {
            let mut table = write_txn.open_table(NOTES_TABLE)?;
            let encoded = encode(&StoredNote::from(note))?;
            table.insert(note.id, encoded.as_slice())?;
        }
        write_txn.commit()?;
        Ok(())
    }

    pub(crate) fn remove_note_from_database(&self, id: u64) -> Result<()> {
        let Some(database) = &self.database else {
            return Err(anyhow!("reader store database is unavailable"));
        };
        let write_txn = database.begin_write()?;
        {
            let mut table = write_txn.open_table(NOTES_TABLE)?;
            table.remove(id)?;
        }
        write_txn.commit()?;
        Ok(())
    }

    pub(crate) fn write_ai_session_changes(
        &self,
        session: &AiSession,
        removed_ids: &[u64],
    ) -> Result<()> {
        let Some(database) = &self.database else {
            return Ok(());
        };
        let write_txn = database.begin_write()?;
        {
            let mut table = write_txn.open_table(AI_SESSIONS_TABLE)?;
            let encoded = encode(&StoredAiSession::from(session))?;
            table.insert(session.id, encoded.as_slice())?;
            for id in removed_ids {
                table.remove(*id)?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    fn prune_ai_session_rows(&self) -> Result<()> {
        let Some(database) = &self.database else {
            return Ok(());
        };
        let retained_ids = self
            .state
            .ai_sessions
            .iter()
            .map(|session| session.id)
            .collect::<HashSet<_>>();
        let write_txn = database.begin_write()?;
        {
            let mut table = write_txn.open_table(AI_SESSIONS_TABLE)?;
            let stale_ids = table
                .iter()?
                .filter_map(|entry| entry.ok().map(|(id, _)| id.value()))
                .filter(|id| !retained_ids.contains(id))
                .collect::<Vec<_>>();
            for id in stale_ids {
                table.remove(id)?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    pub(crate) fn write_document_preferences(
        &self,
        preferences: &DocumentPreferences,
    ) -> Result<()> {
        let Some(database) = &self.database else {
            return Err(anyhow!("reader store database is unavailable"));
        };
        let key = history_key(&preferences.path);
        let encoded = encode(&StoredDocumentPreferences::from(preferences))?;
        let write_txn = database.begin_write()?;
        {
            let mut table = write_txn.open_table(DOCUMENT_PREFERENCES_TABLE)?;
            table.insert(key.as_slice(), encoded.as_slice())?;
        }
        write_txn.commit()?;
        Ok(())
    }

    pub(crate) fn delete_document_preferences(&self, path: &Path) -> Result<()> {
        let Some(database) = &self.database else {
            return Err(anyhow!("reader store database is unavailable"));
        };
        let key = history_key(path);
        let write_txn = database.begin_write()?;
        {
            let mut table = write_txn.open_table(DOCUMENT_PREFERENCES_TABLE)?;
            table.remove(key.as_slice())?;
        }
        write_txn.commit()?;
        Ok(())
    }

    /// Keeps `path`'s OCR choice (`None` forgets it).
    pub(crate) fn write_document_ocr(&self, path: &Path, ocr: Option<&DocumentOcr>) -> Result<()> {
        let Some(database) = &self.database else {
            return Err(anyhow!("reader store database is unavailable"));
        };
        let key = history_key(path);
        let write_txn = database.begin_write()?;
        {
            let mut table = write_txn.open_table(DOCUMENT_OCR_TABLE)?;
            match ocr {
                Some(ocr) => {
                    let encoded = encode(&StoredDocumentOcr::from(ocr))?;
                    table.insert(key.as_slice(), encoded.as_slice())?;
                }
                None => {
                    table.remove(key.as_slice())?;
                }
            }
        }
        write_txn.commit()?;
        Ok(())
    }
}

/// Open a database, or replace one written in an older redb file format.
///
/// Glyphst carries no database migration, so an older redb file is renamed
/// aside (never deleted) and a fresh database is created in its place.
/// Returns the renamed file's path when that happened.
fn open_replacing_old_format(path: &Path) -> Result<(Database, Option<PathBuf>)> {
    let opened = if path.exists() {
        Database::open(path)
    } else {
        Database::create(path)
    };
    match opened {
        Ok(database) => Ok((database, None)),
        Err(redb::DatabaseError::UpgradeRequired(version)) => {
            let mut aside = path.with_extension(format!("redb{version}-format"));
            let mut suffix = 1;
            while aside.exists() {
                aside = path.with_extension(format!("redb{version}-format-{suffix}"));
                suffix += 1;
            }
            fs::rename(path, &aside).with_context(|| {
                format!(
                    "failed to move {} aside to {}",
                    path.display(),
                    aside.display()
                )
            })?;
            let database = Database::create(path)
                .with_context(|| format!("failed to create {}", path.display()))?;
            Ok((database, Some(aside)))
        }
        Err(error) => Err(error).with_context(|| format!("failed to open {}", path.display())),
    }
}
