use crate::*;

pub(crate) fn create_private_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};

        let already_exists = path.exists();
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(path)
            .with_context(|| format!("failed to create {}", path.display()))?;
        if !already_exists {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))
                .with_context(|| format!("failed to restrict {}", path.display()))?;
        }
    }

    #[cfg(not(unix))]
    {
        fs::create_dir_all(path).with_context(|| format!("failed to create {}", path.display()))?;
    }

    Ok(())
}

pub(crate) fn restrict_store_file(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to restrict {}", path.display()))?;
    }

    #[cfg(not(unix))]
    {
        let _ = path;
    }

    Ok(())
}

pub(crate) fn store_root() -> PathBuf {
    glyphst_core::paths::data_dir()
}

pub(crate) fn store_path() -> PathBuf {
    store_root().join("store.redb")
}

pub(crate) fn ensure_store_directories(root: &Path) -> Result<()> {
    create_private_directory(root)?;
    create_private_directory(&root.join("ai-images"))?;
    create_private_directory(&root.join(".staging"))?;
    Ok(())
}

pub(crate) fn ensure_current_tables(database: &Database) -> Result<()> {
    let write_txn = database.begin_write()?;
    {
        let mut metadata = write_txn.open_table(METADATA_TABLE)?;
        let stored_version = metadata
            .get(SCHEMA_VERSION_KEY)?
            .map(|version| version.value());
        match stored_version {
            Some(version) if version != SCHEMA_VERSION => {
                return Err(anyhow!(
                    "unsupported reader store schema version: expected {SCHEMA_VERSION}, found {version}"
                ));
            }
            Some(_) => {}
            None => {
                metadata.insert(SCHEMA_VERSION_KEY, SCHEMA_VERSION)?;
            }
        }
    }
    write_txn.open_table(HISTORY_TABLE)?;
    write_txn.open_table(BOOKMARKS_TABLE)?;
    write_txn.open_table(HIGHLIGHTS_TABLE)?;
    write_txn.open_table(NOTES_TABLE)?;
    write_txn.open_table(DOCUMENT_PREFERENCES_TABLE)?;
    write_txn.open_table(DOCUMENT_OCR_TABLE)?;
    write_txn.open_table(AI_SESSIONS_TABLE)?;
    write_txn.commit()?;
    Ok(())
}

pub(crate) fn load_current_state(database: &Database) -> Result<ReaderState> {
    let mut state = ReaderState::default();
    let read_txn = database.begin_read()?;
    {
        let table = read_txn.open_table(HISTORY_TABLE)?;
        for entry in table.iter()? {
            let (_, value) = entry?;
            match decode::<StoredHistoryEntry>(value.value())
                .and_then(StoredHistoryEntry::into_domain)
            {
                Ok(mut entry) => {
                    entry.path = normalize_path(&entry.path);
                    state.history.push(entry);
                }
                Err(error) => eprintln!("failed to decode document history entry: {error:#}"),
            }
        }
    }
    {
        let table = read_txn.open_table(BOOKMARKS_TABLE)?;
        for entry in table.iter()? {
            let (_, value) = entry?;
            match decode::<StoredBookmark>(value.value()).and_then(StoredBookmark::into_domain) {
                Ok(mut entry) => {
                    entry.path = normalize_path(&entry.path);
                    state.bookmarks.push(entry);
                }
                Err(error) => eprintln!("failed to decode document bookmark: {error:#}"),
            }
        }
    }
    {
        let table = read_txn.open_table(HIGHLIGHTS_TABLE)?;
        for entry in table.iter()? {
            let (_, value) = entry?;
            match decode::<StoredHighlight>(value.value()).and_then(StoredHighlight::into_domain) {
                Ok(mut entry) => {
                    entry.path = normalize_path(&entry.path);
                    state.highlights.push(entry);
                }
                Err(error) => eprintln!("failed to decode document highlight: {error:#}"),
            }
        }
    }
    {
        let table = read_txn.open_table(NOTES_TABLE)?;
        for entry in table.iter()? {
            let (_, value) = entry?;
            match decode::<StoredNote>(value.value()).and_then(StoredNote::into_domain) {
                Ok(mut entry) => {
                    entry.path = normalize_path(&entry.path);
                    state.notes.push(entry);
                }
                Err(error) => eprintln!("failed to decode document note: {error:#}"),
            }
        }
    }
    {
        let table = read_txn.open_table(DOCUMENT_PREFERENCES_TABLE)?;
        for entry in table.iter()? {
            let (_, value) = entry?;
            match decode::<StoredDocumentPreferences>(value.value())
                .and_then(StoredDocumentPreferences::into_domain)
            {
                Ok(mut preferences) => {
                    preferences.path = normalize_path(&preferences.path);
                    state.document_preferences.push(preferences);
                }
                Err(error) => eprintln!("failed to decode document preferences: {error:#}"),
            }
        }
    }
    {
        let table = read_txn.open_table(DOCUMENT_OCR_TABLE)?;
        for entry in table.iter()? {
            let (_, value) = entry?;
            match decode::<StoredDocumentOcr>(value.value())
                .and_then(StoredDocumentOcr::into_domain)
            {
                Ok(mut ocr) => {
                    ocr.path = normalize_path(&ocr.path);
                    state.document_ocr.push(ocr);
                }
                Err(error) => eprintln!("failed to decode document OCR choice: {error:#}"),
            }
        }
        state.document_ocr.sort_by(|a, b| a.path.cmp(&b.path));
    }
    {
        let table = read_txn.open_table(AI_SESSIONS_TABLE)?;
        for entry in table.iter()? {
            let (_, value) = entry?;
            match decode::<StoredAiSession>(value.value()).and_then(StoredAiSession::into_domain) {
                Ok(session) => state.ai_sessions.push(session),
                Err(error) => eprintln!("failed to decode AI session: {error:#}"),
            }
        }
    }
    drop(read_txn);
    state.sanitize();
    Ok(state)
}

pub(crate) fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    serde_json::to_vec(value).context("failed to encode store value as JSON")
}

pub(crate) fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).context("failed to decode store JSON value")
}

pub(crate) fn history_key(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;

        let mut key = Vec::with_capacity(path.as_os_str().as_bytes().len() + 1);
        key.push(0);
        key.extend_from_slice(path.as_os_str().as_bytes());
        key
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;

        let units = path.as_os_str().encode_wide().collect::<Vec<_>>();
        let mut key = Vec::with_capacity(units.len() * 2 + 1);
        key.push(1);
        for unit in units {
            key.extend_from_slice(&unit.to_le_bytes());
        }
        key
    }
}
