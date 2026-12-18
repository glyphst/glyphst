use crate::edits::*;
use crate::*;

impl ReaderStore {
    pub fn bookmarks(&self) -> &[Bookmark] {
        &self.state.bookmarks
    }

    pub fn bookmarks_for(&self, path: &Path) -> Vec<Bookmark> {
        let path = normalize_path(path);
        self.state
            .bookmarks
            .iter()
            .filter(|bookmark| bookmark.path == path)
            .cloned()
            .collect()
    }

    pub fn add_bookmark(
        &mut self,
        path: &Path,
        title: Option<String>,
        position: DocumentPosition,
    ) -> Result<u64> {
        let mut bookmark = Bookmark {
            id: self.state.next_bookmark_id.max(1),
            path: normalize_path(path),
            title,
            position,
            created: current_timestamp(),
        };
        bookmark.normalize();
        self.replace_bookmark_snapshot(None, Some(&bookmark))?;
        self.record_document_edit(DocumentEdit::Bookmark {
            before: None,
            after: Some(bookmark.clone()),
        });
        Ok(bookmark.id)
    }

    pub fn update_bookmark_title(&mut self, id: u64, title: Option<String>) -> Result<bool> {
        let Some(before) = self
            .state
            .bookmarks
            .iter()
            .find(|bookmark| bookmark.id == id)
            .cloned()
        else {
            return Ok(false);
        };
        let mut after = before.clone();
        after.title = title;
        after.normalize();
        if after == before {
            return Ok(false);
        }

        self.replace_bookmark_snapshot(Some(&before), Some(&after))?;
        self.record_document_edit(DocumentEdit::Bookmark {
            before: Some(before),
            after: Some(after),
        });
        Ok(true)
    }

    pub fn remove_bookmark(&mut self, id: u64) -> Result<bool> {
        let Some(bookmark) = self
            .state
            .bookmarks
            .iter()
            .find(|bookmark| bookmark.id == id)
            .cloned()
        else {
            return Ok(false);
        };

        self.replace_bookmark_snapshot(Some(&bookmark), None)?;
        self.record_document_edit(DocumentEdit::Bookmark {
            before: Some(bookmark),
            after: None,
        });
        Ok(true)
    }

    pub(crate) fn replace_bookmark_snapshot(
        &mut self,
        expected: Option<&Bookmark>,
        target: Option<&Bookmark>,
    ) -> Result<()> {
        let id = validate_snapshot_replacement(
            &self.state.bookmarks,
            expected,
            target,
            |bookmark| bookmark.id,
            |bookmark| bookmark.path.as_path(),
            validate_bookmark_snapshot,
            "bookmark",
        )?;

        if let Some(bookmark) = target {
            self.write_bookmark(bookmark)?;
        } else {
            self.remove_bookmark_from_database(id)?;
        }
        self.state.apply_bookmark_snapshot(id, target.cloned());
        Ok(())
    }
}
