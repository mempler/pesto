use std::time::Duration;
use std::time::Instant;

use crossbeam_channel::Receiver;
use pesto_common::FileId;

/// Owned by the event loop. There is one timer and at most one running
/// diagnostic job. Only the newest generation's open files need checking.
pub(crate) struct AnalysisDebouncer {
    delay: Duration,
    due: Option<Instant>,
    pending: Vec<FileId>,
    active: bool,
    pub(crate) registry_revision: u64,
}

impl AnalysisDebouncer {
    pub(crate) fn new(delay: Duration) -> Self {
        Self {
            delay,
            due: None,
            pending: Vec::new(),
            active: false,
            registry_revision: 0,
        }
    }

    pub(crate) fn schedule(&mut self, open_files: Vec<FileId>, immediate: bool, now: Instant) {
        // process_changes supplies the full set of open FileIds once per
        // generation, so replacing it also drops files that closed meanwhile.
        self.pending = open_files;
        self.due = if immediate {
            None
        } else {
            now.checked_add(self.delay)
        };
    }

    /// Metadata enriches MODULE diagnostics without changing any source text.
    /// Keep other files already queued and reject older module results at publish.
    pub(crate) fn registry_changed(&mut self, modules: impl Iterator<Item = FileId>) {
        self.registry_revision += 1;
        for file in modules {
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
        self.active = true;
        Some(file)
    }

    pub(crate) fn completed(&mut self) {
        self.active = false;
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
