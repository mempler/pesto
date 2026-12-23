//! One update per successful type query. Count expression lookups locally,
//! including nested specializations, to avoid an atomic operation per node.
use std::time::Duration;

use parking_lot::Mutex;

#[derive(Default)]
pub(super) struct QueryStats {
    pub(super) expr_hits: u64,
    pub(super) expr_misses: u64,
    pub(super) file_hits: u64,
    pub(super) file_misses: u64,
    pub(super) export_hits: u64,
    pub(super) export_misses: u64,
    pub(super) budget_fallbacks: u64,
}

#[derive(Default)]
struct Totals {
    queries: u64,
    interactive_queries: u64,
    interactive_wait: Duration,
    interactive_max_wait: Duration,
    wait: Duration,
    max_wait: Duration,
    stats: QueryStats,
}

#[derive(Default)]
pub(super) struct Counters(Mutex<Totals>);

impl Counters {
    pub(super) fn record_query(&self, wait: Duration, query: QueryStats, interactive: bool) {
        let mut totals = self.0.lock();
        totals.queries += 1;
        if interactive {
            totals.interactive_queries += 1;
            totals.interactive_wait += wait;
            totals.interactive_max_wait = totals.interactive_max_wait.max(wait);
        }
        totals.wait += wait;
        totals.max_wait = totals.max_wait.max(wait);
        let stats = &mut totals.stats;
        stats.expr_hits += query.expr_hits;
        stats.expr_misses += query.expr_misses;
        stats.file_hits += query.file_hits;
        stats.file_misses += query.file_misses;
        stats.export_hits += query.export_hits;
        stats.export_misses += query.export_misses;
        stats.budget_fallbacks += query.budget_fallbacks;
    }

    pub(super) fn summary(&self) -> String {
        let totals = self.0.lock();
        let stats = &totals.stats;
        format!(
            "queries={} lock_wait_us={} max_wait_us={} expr_hits={} expr_misses={} file_hits={} file_misses={} export_hits={} export_misses={} budget_fallbacks={} interactive_queries={} interactive_wait_us={} interactive_max_wait_us={}",
            totals.queries,
            totals.wait.as_micros(),
            totals.max_wait.as_micros(),
            stats.expr_hits,
            stats.expr_misses,
            stats.file_hits,
            stats.file_misses,
            stats.export_hits,
            stats.export_misses,
            stats.budget_fallbacks,
            totals.interactive_queries,
            totals.interactive_wait.as_micros(),
            totals.interactive_max_wait.as_micros(),
        )
    }
}
