//! Views, noted in memory and flushed in batches: the read path never writes (ADR 0002, 0003).

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

use crate::port::RepoError;
use crate::port::clock::Clock;
use crate::port::demand::DemandRecorder;
use crate::port::search_repo::{SearchId, SearchRepository};

/// The [`DemandRecorder`]: remembers which searches were viewed since the last flush.
#[derive(Default)]
pub struct DemandCounter {
    pending: Mutex<HashSet<SearchId>>,
}

impl DemandCounter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, HashSet<SearchId>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The searches viewed since the last call. Give them back with [`Self::restore`] if
    /// writing them failed.
    pub fn take(&self) -> Vec<SearchId> {
        std::mem::take(&mut *self.pending()).into_iter().collect()
    }

    pub fn restore(&self, views: &[SearchId]) {
        self.pending().extend(views);
    }
}

impl DemandRecorder for DemandCounter {
    fn record_view(&self, search: SearchId) {
        self.pending().insert(search);
    }
}

/// Writes the counter's views to the repository.
pub struct DemandFlush {
    counter: Arc<DemandCounter>,
    searches: Arc<dyn SearchRepository>,
    clock: Arc<dyn Clock>,
}

impl DemandFlush {
    #[must_use]
    pub fn new(
        counter: Arc<DemandCounter>,
        searches: Arc<dyn SearchRepository>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            counter,
            searches,
            clock,
        }
    }

    /// # Errors
    ///
    /// The repository's error; what failed stays to be written next time.
    pub async fn flush(&self) -> Result<(), RepoError> {
        let now = self.clock.now();
        let views = self.counter.take();
        if views.is_empty() {
            return Ok(());
        }
        let result = self.searches.record_views(&views, now).await;
        if result.is_err() {
            self.counter.restore(&views);
        }
        result
    }
}
