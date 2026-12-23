use std::time::Duration;
use std::time::Instant;

use crossbeam_channel::Receiver;
use pesto_common::FileId;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;

use crate::document::DocumentStamp;

/// Owned by the event loop. There is one timer and at most one running
/// diagnostic job. Only the newest generation's open files need checking.
pub(crate) struct AnalysisDebouncer {
    delay: Duration,
    due: Option<Instant>,
    pending: Vec<FileId>,
    active: bool,
    needs_selection: bool,
    published: FxHashMap<FileId, DocumentStamp>,
    pub(crate) registry_revision: u64,
}

impl AnalysisDebouncer {
    pub(crate) fn new(delay: Duration) -> Self {
        Self {
            delay,
            due: None,
            pending: Vec::new(),
            active: false,
            needs_selection: false,
            published: FxHashMap::default(),
            registry_revision: 0,
        }
    }

    pub(crate) fn schedule(&mut self, open_files: Vec<FileId>, immediate: bool, now: Instant) {
        // process_changes supplies the full set of open FileIds once per
        // generation, so replacing it also drops files that closed meanwhile.
        self.pending = open_files;
        self.needs_selection = !self.published.is_empty();
        self.due = if immediate {
            None
        } else {
            now.checked_add(self.delay)
        };
    }

    pub(crate) fn published(&mut self, document: DocumentStamp) {
        self.published.insert(document.file_id, document);
    }

    pub(crate) fn invalidate(&mut self, file: FileId) {
        self.published.remove(&file);
    }

    // Only skip a check if this exact editor session and version reached
    // the client. A native job or lint result in flight is still owed.
    pub(crate) fn next_job(
        &mut self,
        now: Instant,
        stamp: impl Fn(FileId) -> Option<DocumentStamp>,
    ) -> Option<(Option<DocumentStamp>, Vec<FileId>)> {
        if self.active || self.due.is_some_and(|due| now < due) {
            return None;
        }
        let mut candidates = Vec::new();
        if self.needs_selection {
            self.needs_selection = false;
            self.published
                .retain(|id, previous| stamp(*id) == Some(*previous));
            candidates.extend(
                self.pending
                    .iter()
                    .copied()
                    .filter(|id| self.published.contains_key(id)),
            );
        }
        // Check a new editor version immediately, then select the remaining
        // readers on the same worker. A disk-only edit may have no open
        // buffer of its own. In that case select before popping any reader.
        if !candidates.is_empty()
            && self
                .pending
                .last()
                .is_some_and(|id| self.published.contains_key(id))
        {
            self.active = true;
            return Some((None, candidates));
        }
        while let Some(file) = self.next(now) {
            if let Some(document) = stamp(file) {
                return Some((Some(document), candidates));
            }
            self.completed();
        }
        None
    }

    pub(crate) fn skip_unchanged(&mut self, unchanged: &FxHashSet<FileId>) {
        // Registry changes can add work without advancing the generation.
        self.pending
            .retain(|id| !self.published.contains_key(id) || !unchanged.contains(id));
    }

    /// Metadata enriches MODULE diagnostics without changing any source text.
    /// Keep other files already queued and reject older module results at publish.
    pub(crate) fn registry_changed(&mut self, modules: impl Iterator<Item = FileId>) {
        self.registry_revision += 1;
        for file in modules {
            self.invalidate(file);
            if !self.pending.contains(&file) {
                self.pending.push(file);
            }
            self.due = None;
        }
    }

    pub(crate) fn timer(&self) -> Receiver<Instant> {
        if !self.active
            && !self.pending.is_empty()
            && let Some(due) = self.due
        {
            return crossbeam_channel::at(due);
        }
        crossbeam_channel::never()
    }

    pub(crate) fn next(&mut self, now: Instant) -> Option<FileId> {
        if self.active || self.due.is_some_and(|due| now < due) {
            return None;
        }
        self.due = None;
        let file = self.pending.pop()?;
        self.invalidate(file);
        self.active = true;
        Some(file)
    }

    pub(crate) fn completed(&mut self) {
        self.active = false;
    }

    #[cfg(test)]
    pub(crate) fn idle(&self) -> bool {
        !self.active && self.pending.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_generations_and_retains_only_current_documents() {
        let delay = Duration::from_secs(1);
        let mut jobs = AnalysisDebouncer::new(delay);
        let start = Instant::now();
        jobs.schedule(vec![FileId(0)], true, start);
        assert_eq!(jobs.next(start), Some(FileId(0)));
        for _ in 0..100 {
            jobs.schedule(vec![FileId(0), FileId(1)], false, start);
        }
        let edit = start + delay;
        assert_eq!(jobs.next(edit), None, "first job still running");
        jobs.schedule(vec![FileId(1)], false, edit);
        jobs.completed();
        assert_eq!(jobs.next(edit), None, "new generation is still debouncing");
        assert_eq!(jobs.next(edit + delay), Some(FileId(1)));
        jobs.completed();
        assert_eq!(jobs.next(edit + delay), None);
    }
}
