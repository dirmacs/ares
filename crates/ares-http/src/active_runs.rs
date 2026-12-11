use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};

const TERMINAL_RUN_RETENTION_SECONDS: i64 = 60;

/// A run with no update for this long is dropped even though it never
/// reported a final status. That happens when its task is cancelled before
/// it can call `finish` (for example, the caller hangs up mid-request).
/// Longer than any single model call, so a live run is never dropped early.
const ABANDONED_RUN_SECONDS: i64 = 3600;

/// Ceiling on tracked runs. Pruning by age keeps the map near the number of
/// runs started in the last minute; this bounds it even under a burst.
const MAX_TRACKED_RUNS: usize = 10_000;

/// What the cap trims the map down to, so eviction runs once per
/// `MAX_TRACKED_RUNS / 10` inserts rather than on every insert.
const TRIM_TO_RUNS: usize = MAX_TRACKED_RUNS / 10 * 9;

/// Snapshot of an active agent run for the live dashboard.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ActiveRun {
    pub run_id: String,
    pub tenant_id: String,
    pub agent_name: String,
    pub started_at: i64,
    pub status: String,
    pub current_step: i32,
    pub total_steps: i32,
    pub last_update: i64,
    pub tool_name: Option<String>,
    pub model: Option<String>,
    pub is_catchup: bool,
    pub request_source: Option<String>,
    pub pipeline_id: Option<String>,
    pub schedule_id: Option<String>,
    pub trigger_id: Option<String>,
}

/// Thread-safe registry of in-progress agent runs.
///
/// Finished runs stay listed for [`TERMINAL_RUN_RETENTION_SECONDS`] so the
/// live dashboard can show them, then leave. They used to leave only through
/// [`ActiveRuns::list`], which only the dashboard calls, so with no dashboard
/// open every run ever started stayed in the map for the life of the process
/// (about half a kilobyte each: hundreds of megabytes over a day of steady
/// traffic). Inserts now prune too, so the map stays bounded with or without
/// a reader.
pub struct ActiveRuns {
    runs: RwLock<HashMap<String, ActiveRun>>,
    /// Unix second of the last age-based prune on the insert path; inserts
    /// prune at most once a second.
    last_prune: AtomicI64,
}

impl ActiveRuns {
    pub fn new() -> Self {
        Self {
            runs: RwLock::new(HashMap::new()),
            last_prune: AtomicI64::new(0),
        }
    }

    pub fn start(&self, run: ActiveRun) {
        self.insert_at(run, chrono::Utc::now().timestamp());
    }

    pub fn start_with_catchup(&self, run: ActiveRun, is_catchup: bool) {
        let mut run = run;
        run.is_catchup = is_catchup;
        self.insert_at(run, chrono::Utc::now().timestamp());
    }

    /// Insert `run`, first pruning expired entries (once per second of `now`)
    /// and, at the cap, evicting the oldest.
    fn insert_at(&self, run: ActiveRun, now: i64) {
        let mut runs = self.runs.write();
        if self.last_prune.swap(now, Ordering::Relaxed) != now {
            prune_expired(&mut runs, now);
        }
        if runs.len() >= MAX_TRACKED_RUNS {
            prune_expired(&mut runs, now);
            evict_oldest(&mut runs, TRIM_TO_RUNS);
        }
        runs.insert(run.run_id.clone(), run);
    }

    pub fn update(&self, run_id: &str, status: &str, step: i32) {
        let mut runs = self.runs.write();
        if let Some(run) = runs.get_mut(run_id) {
            run.status = status.to_string();
            run.current_step = step;
            run.last_update = chrono::Utc::now().timestamp();
        }
    }

    pub fn update_tool(&self, run_id: &str, tool_name: Option<&str>) {
        let mut runs = self.runs.write();
        if let Some(run) = runs.get_mut(run_id) {
            run.tool_name = tool_name.map(|s| s.to_string());
            run.last_update = chrono::Utc::now().timestamp();
        }
    }

    pub fn update_model(&self, run_id: &str, model: Option<&str>) {
        let mut runs = self.runs.write();
        if let Some(run) = runs.get_mut(run_id) {
            run.model = model.map(|s| s.to_string());
            run.last_update = chrono::Utc::now().timestamp();
        }
    }

    pub fn finish(&self, run_id: &str, status: &str) {
        let mut runs = self.runs.write();
        if let Some(run) = runs.get_mut(run_id) {
            run.status = status.to_string();
            run.last_update = chrono::Utc::now().timestamp();
        }
    }

    pub fn remove(&self, run_id: &str) {
        let mut runs = self.runs.write();
        runs.remove(run_id);
    }

    pub fn list(&self) -> Vec<ActiveRun> {
        let now = chrono::Utc::now().timestamp();
        let mut runs = self.runs.write();
        prune_expired(&mut runs, now);
        let mut snapshots: Vec<ActiveRun> = runs.values().cloned().collect();
        snapshots.sort_by(|left, right| {
            right
                .started_at
                .cmp(&left.started_at)
                .then_with(|| left.agent_name.cmp(&right.agent_name))
                .then_with(|| left.run_id.cmp(&right.run_id))
        });
        snapshots
    }
}

fn is_terminal_status(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "error" | "cancelled")
}

/// Drop finished runs past their retention and runs abandoned without a
/// final status.
fn prune_expired(runs: &mut HashMap<String, ActiveRun>, now: i64) {
    runs.retain(|_, run| {
        let idle = now.saturating_sub(run.last_update);
        if is_terminal_status(&run.status) {
            idle <= TERMINAL_RUN_RETENTION_SECONDS
        } else {
            idle <= ABANDONED_RUN_SECONDS
        }
    });
}

/// Trim `runs` to `keep` entries: finished runs go first, then the least
/// recently updated.
fn evict_oldest(runs: &mut HashMap<String, ActiveRun>, keep: usize) {
    if runs.len() <= keep {
        return;
    }
    let mut order: Vec<(bool, i64, String)> = runs
        .values()
        .map(|run| {
            (
                !is_terminal_status(&run.status),
                run.last_update,
                run.run_id.clone(),
            )
        })
        .collect();
    order.sort_unstable();
    let excess = runs.len() - keep;
    for (_, _, run_id) in order.into_iter().take(excess) {
        runs.remove(&run_id);
    }
}

impl Default for ActiveRuns {
    fn default() -> Self {
        Self::new()
    }
}

impl cordis::Service for ActiveRuns {
    fn name(&self) -> &'static str {
        "active_runs"
    }
    fn init(&self, _ctx: &std::sync::Arc<cordis::Context>) -> cordis::ServiceInitFuture<'_> {
        Box::pin(async { Ok(None) })
    }
    fn check(&self) -> bool {
        true
    }
}

impl ares_agent::execution::RunTracker for ActiveRuns {
    fn start_run(&self, run_id: &str, tenant_id: &str, agent_name: &str, source: Option<&str>) {
        self.start(ActiveRun {
            run_id: run_id.to_string(),
            tenant_id: tenant_id.to_string(),
            agent_name: agent_name.to_string(),
            started_at: chrono::Utc::now().timestamp(),
            status: "running".to_string(),
            current_step: 0,
            total_steps: 0,
            last_update: chrono::Utc::now().timestamp(),
            tool_name: None,
            model: None,
            is_catchup: false,
            request_source: source.map(|s| s.to_string()),
            pipeline_id: None,
            schedule_id: None,
            trigger_id: None,
        });
    }

    fn update_run(&self, run_id: &str, status: &str, step: i32) {
        self.update(run_id, status, step);
    }

    fn finish_run(&self, run_id: &str, status: &str) {
        self.finish(run_id, status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(id: &str, status: &str, last_update: i64) -> ActiveRun {
        ActiveRun {
            run_id: id.to_string(),
            tenant_id: "tenant-1".to_string(),
            agent_name: "agent-1".to_string(),
            started_at: last_update,
            status: status.to_string(),
            current_step: 0,
            total_steps: 1,
            last_update,
            tool_name: None,
            model: None,
            is_catchup: false,
            request_source: None,
            pipeline_id: None,
            schedule_id: None,
            trigger_id: None,
        }
    }

    #[test]
    fn active_runs_updates_and_lists_current_runs() {
        let registry = ActiveRuns::new();
        registry.start(run("run-1", "running", chrono::Utc::now().timestamp()));

        registry.update("run-1", "tool_call", 1);
        registry.update_tool("run-1", Some("calendar"));
        registry.update_model("run-1", Some("gpt-4o"));

        let runs = registry.list();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "tool_call");
        assert_eq!(runs[0].current_step, 1);
        assert_eq!(runs[0].tool_name.as_deref(), Some("calendar"));
        assert_eq!(runs[0].model.as_deref(), Some("gpt-4o"));
    }

    #[test]
    fn active_runs_prunes_old_terminal_runs() {
        let registry = ActiveRuns::new();
        let old = chrono::Utc::now().timestamp() - TERMINAL_RUN_RETENTION_SECONDS - 1;
        registry.start(run("run-1", "completed", old));
        registry.start(run("run-2", "running", old));

        let runs = registry.list();

        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].run_id, "run-2");
    }

    #[test]
    fn active_runs_list_is_deterministically_ordered() {
        let registry = ActiveRuns::new();
        // Recent timestamps: a running run idle for over an hour is pruned.
        let now = chrono::Utc::now().timestamp();
        registry.start(run("run-z", "running", now - 100));
        let mut same_time_a = run("run-b", "running", now - 50);
        same_time_a.agent_name = "beta".to_string();
        registry.start(same_time_a);
        let mut same_time_b = run("run-a", "running", now - 50);
        same_time_b.agent_name = "alpha".to_string();
        registry.start(same_time_b);

        let runs = registry.list();

        assert_eq!(
            runs.iter()
                .map(|run| run.run_id.as_str())
                .collect::<Vec<_>>(),
            vec!["run-a", "run-b", "run-z"]
        );
    }

    #[test]
    fn active_runs_preserves_catchup_flag() {
        let registry = ActiveRuns::new();
        registry.start_with_catchup(
            run("run-1", "running", chrono::Utc::now().timestamp()),
            true,
        );

        let runs = registry.list();

        assert_eq!(runs.len(), 1);
        assert!(runs[0].is_catchup);
    }

    fn tracked(registry: &ActiveRuns) -> usize {
        registry.runs.read().len()
    }

    #[test]
    fn finished_runs_leave_without_a_reader() {
        // Nobody calls `list()` here: the insert path alone must prune.
        let registry = ActiveRuns::new();
        let now = 1_000_000;
        registry.insert_at(run("old", "completed", now - 61), now - 1);
        registry.insert_at(run("new", "running", now), now);

        assert_eq!(tracked(&registry), 1);
        assert!(registry.runs.read().contains_key("new"));
    }

    #[test]
    fn abandoned_runs_leave_without_a_final_status() {
        let registry = ActiveRuns::new();
        let now = 1_000_000;
        registry.insert_at(run("cancelled-task", "running", now - 3601), now - 1);
        registry.insert_at(run("slow-but-live", "llm_call", now - 600), now - 1);
        registry.insert_at(run("new", "running", now), now);

        let mut ids: Vec<String> = registry.runs.read().keys().cloned().collect();
        ids.sort();
        assert_eq!(ids, vec!["new", "slow-but-live"]);
    }

    #[test]
    fn steady_load_without_a_reader_stays_bounded() {
        // Four simulated hours at 50 runs a second, each finishing in the
        // second it starts: 720,000 runs, as in a 4-hour soak at 50 req/s.
        // Before the fix every one of them stayed in the map.
        let registry = ActiveRuns::new();
        let start = 1_000_000;
        let mut peak = 0;
        for second in 0..4 * 3600 {
            let now = start + second;
            for i in 0..50 {
                registry.insert_at(run(&format!("run-{second}-{i}"), "completed", now), now);
            }
            peak = peak.max(tracked(&registry));
        }
        // Retention keeps about a minute of finished runs: 61 seconds of 50.
        let bound = (TERMINAL_RUN_RETENTION_SECONDS as usize + 1) * 50;
        assert!(peak <= bound, "peak {peak} > {bound}");
        assert!(tracked(&registry) <= bound);
    }

    #[test]
    fn a_burst_is_capped() {
        // All in one second, so age-based pruning removes nothing.
        let registry = ActiveRuns::new();
        let now = 1_000_000;
        for i in 0..(MAX_TRACKED_RUNS * 3) {
            registry.insert_at(run(&format!("run-{i}"), "running", now), now);
        }
        assert!(tracked(&registry) <= MAX_TRACKED_RUNS);
    }

    #[test]
    fn the_cap_evicts_finished_runs_before_live_ones() {
        let registry = ActiveRuns::new();
        let now = 1_000_000;
        for i in 0..MAX_TRACKED_RUNS - 1 {
            registry.insert_at(run(&format!("done-{i}"), "completed", now), now);
        }
        registry.insert_at(run("live", "running", now - 30), now);
        registry.insert_at(run("trigger", "running", now), now);

        let runs = registry.runs.read();
        assert!(runs.contains_key("live"));
        assert!(runs.contains_key("trigger"));
        assert!(runs.len() <= MAX_TRACKED_RUNS);
    }
}
