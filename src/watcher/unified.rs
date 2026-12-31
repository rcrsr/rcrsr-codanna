//! Unified file watcher that routes events to pluggable handlers.

use std::collections::{BTreeSet, HashSet};
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use notify::{Event, EventKind, RecursiveMode, Watcher};
use tokio::sync::{RwLock, mpsc};
use tokio::task::JoinHandle;
use tokio::time::Duration;
use tokio_util::sync::CancellationToken;

use crate::documents::DocumentStore;
use crate::documents::config::ChunkingConfig;
use crate::error::IndexError;
use crate::indexing::ReindexOutcome;
use crate::indexing::facade::IndexFacade;
use crate::mcp::notifications::{FileChangeEvent, NotificationBroadcaster};
use crate::storage::generation::GenerationId;
use crate::storage::generation::markers::Complete;

use super::debouncer::Debouncer;
use super::error::WatchError;
use super::handler::{WatchAction, WatchHandler};
use super::path_registry::PathRegistry;

/// Unified file watcher with pluggable handlers.
///
/// Provides a single `notify::RecommendedWatcher` that routes file events
/// to appropriate handlers based on path matching.
pub struct UnifiedWatcher {
    /// Registered handlers.
    handlers: Vec<Box<dyn WatchHandler>>,
    /// Path registry for tracking and directory computation.
    registry: PathRegistry,
    /// Shared debouncer for all file events.
    debouncer: Debouncer,
    /// Debouncer for created-directory discovery scopes, kept as a second,
    /// separate `Debouncer` instance rather than sharing `debouncer`: the
    /// file debouncer carries paths destined for re-index, while a
    /// directory path recorded here means "extend the watch set and walk
    /// for catch-up files" -- a different action on the other side of the
    /// queue, even though both share the same record/take_ready mechanics.
    dir_debouncer: Debouncer,
    /// Channel for receiving file events.
    event_rx: mpsc::UnboundedReceiver<notify::Result<Event>>,
    /// The underlying file watcher.
    _watcher: Box<dyn Watcher + Send + Sync>,
    /// Notification broadcaster for MCP integration.
    broadcaster: Arc<NotificationBroadcaster>,
    /// Shared facade for executing code actions.
    facade: Arc<RwLock<IndexFacade>>,
    /// Document store for executing document actions (optional).
    document_store: Option<Arc<RwLock<DocumentStore>>>,
    /// Chunking config for document re-indexing.
    chunking_config: ChunkingConfig,
    /// Workspace root for path resolution.
    workspace_root: PathBuf,
    /// Whether the index is potentially stale due to a backend overflow/rescan
    /// or watch error (i.e. we may have missed filesystem events).
    stale: bool,
    /// When the staleness window started (or was last extended by a new signal).
    stale_since: Option<Instant>,
    /// When [`Self::mark_stale`] last ran for the current stale episode.
    /// Unlike `stale_since`, ordinary events never advance it, so it says
    /// whether a completed catch-up walk may have missed changes.
    last_overflow_at: Option<Instant>,
    /// Whether to actively refresh the index when an overflow/rescan is detected.
    refresh_on_overflow: bool,
    /// Whether to arm a one-time catch-up reindex at watcher startup, to
    /// re-converge with changes made while no watcher process was running.
    /// Independent of `refresh_on_overflow`: the two flags name two
    /// distinct triggers for the same catch-up machinery, not one trigger
    /// gated by two conditions.
    startup_catch_up: bool,
    /// Quiet window duration used both for debouncing individual file events
    /// and for deciding when a stale/overflow episode has settled enough to
    /// fire a catch-up reindex.
    debounce_window: Duration,
    /// In-flight catch-up reindex task, if one is currently running. Guards
    /// against a second overflow signal firing a duplicate full reindex
    /// while one is already in progress, and lets the run loop keep
    /// draining `event_rx`/`broadcast_rx` while the reindex runs.
    catch_up_task: Option<JoinHandle<Result<ReindexOutcome, WatchError>>>,
    /// When the in-flight catch-up task (if any) was spawned. Used on
    /// success to detect whether a newer overflow/rescan signal arrived
    /// *after* this task's walk began (in which case that signal's changes
    /// may not be reflected in the completed walk, so staleness must stay
    /// armed rather than being cleared out from under it).
    catch_up_started_at: Option<Instant>,
    /// When the most recent catch-up reindex (success or failure) completed,
    /// used to enforce `CATCH_UP_COOLDOWN` independent of `debounce_window`.
    last_catch_up_completed: Option<Instant>,
    /// Consecutive catch-up failures for the current stale episode, used to
    /// bound retries so a permanent failure does not hot-loop forever.
    catch_up_attempts: u32,
    /// Consecutive contention rejections (`IndexError::ReindexInProgress`),
    /// tracked separately from `catch_up_attempts` since contention is not a
    /// genuine failure and must never consume a bounded attempt. Reset on
    /// any successful catch-up or genuine failure, so it measures a
    /// continuous contention streak rather than a lifetime total; used to
    /// escalate logging if the gate holder appears wedged (see
    /// `CONSECUTIVE_CONTENTION_WARN_THRESHOLD`).
    consecutive_contention: u32,
    /// When the last contention WARN was emitted in the current contention
    /// streak, if any. `None` means no WARN has been emitted yet in this
    /// streak, so the first past-threshold contention rejection still WARNs
    /// immediately. Reset alongside `consecutive_contention` (see
    /// [`UnifiedWatcher::reset_contention_streak`]).
    contention_warn_last_at: Option<Instant>,
    /// Quiet interval that must elapse before the next contention WARN may
    /// be emitted, widening geometrically after each WARN (see
    /// [`widen_contention_warn_interval`]) and starting at
    /// `CONTENTION_WARN_BASE_INTERVAL`.
    contention_warn_interval: Duration,
    /// Registered watch roots from handlers; scopes created-directory
    /// handling and stays watched even when a root holds no indexed
    /// file directly.
    handler_roots: Vec<PathBuf>,
    /// Roots whose owning handler is covered by the batch incremental
    /// lane. Removal waves batch-sync these so the shared discovery can
    /// pair renames (remove + create of identical content).
    batch_sync_roots: Vec<PathBuf>,
    /// Test-only counter of `discoverable_entries_for` invocations from the
    /// created-directory drain path, so tests can assert the number of
    /// walks a burst produces directly instead of only inferring "one walk"
    /// from its side effects (which a per-scope-walk regression could still
    /// satisfy).
    #[cfg(test)]
    walk_count: Arc<std::sync::atomic::AtomicUsize>,
    /// Cooperative shutdown signal, polled only in the same `select!` as the
    /// event/tick/broadcast sources inside `watch()`'s own loop -- i.e.
    /// strictly *between* iterations, never while a `spawn_blocking` call
    /// spawned by the previous iteration's handler (e.g.
    /// `process_removal_wave`, `execute_action`) is still being awaited.
    /// Those handler calls run to completion sequentially, outside the
    /// `select!`, before control returns to the top of the loop where this
    /// token is polled again. This is what lets a caller `.await` the
    /// `JoinHandle` for `watch()` and be sure no facade write guard held
    /// inside `spawn_blocking` is still in flight once it resolves -- unlike
    /// wrapping the whole `watch()` future in an *external* `select!` against
    /// cancellation, which can drop `watch()` (and abandon a nested
    /// `spawn_blocking` mid-write on its own OS thread) at an arbitrary await
    /// point deep inside a handler.
    ///
    /// Defaults to a fresh, unlinked token (see [`UnifiedWatcherBuilder`])
    /// when the caller does not wire one in, so `watch()` simply never
    /// observes a cancellation and runs until an internal error -- unchanged
    /// behavior for existing callers (including tests) that predate this
    /// field.
    cancellation_token: CancellationToken,
    /// Bounded, per-file record of executed reindex/remove actions,
    /// replayed against a newly swapped-in generation when its build began
    /// before the action landed (decision 6b) -- otherwise a hot-reload
    /// swap that races an in-flight watcher edit would silently drop the
    /// edit from the generation now being served. Capped at
    /// [`REPLAY_JOURNAL_CAP`]; see [`Self::record_replay`].
    journal: Vec<ReplayEntry>,
    /// The generation this watcher last replayed against / is currently
    /// serving, used by [`Self::replay_journal_for_new_generation`] to
    /// detect a redundant re-announcement of the same generation (double-
    /// fire safety) and to avoid replaying twice against one swap. Set once
    /// at `watch()` startup to the facade's generation at that time, so
    /// journal entries recorded before the first swap key against the
    /// correct baseline.
    served_generation: Option<GenerationId>,
    /// Set when a push to `journal` would exceed [`REPLAY_JOURNAL_CAP`]:
    /// the journal was cleared and full catch-up was armed via
    /// `mark_stale()` as the fallback for the current episode, since a
    /// capped-and-cleared journal can no longer support a complete
    /// selective replay. Consumed (reset to `false`) by the next
    /// [`Self::replay_journal_for_new_generation`] call.
    journal_overflowed: bool,
    /// Set while journal entries are re-applied; see
    /// [`Self::note_unlanded_change`].
    replaying: bool,
    /// Watch topology. FSEvents stops delivering once one stream holds
    /// more than 4,096 paths, so on macOS roots register recursively and
    /// the directories under them do not register natively. Every other
    /// backend registers one non-recursive watch per directory.
    recursive_roots: bool,
    /// Roots registered recursively. Survives `PathRegistry::rebuild`, so
    /// an index reload never registers a root twice.
    native_roots: Vec<PathBuf>,
    /// Recursive topology only: every directory offered for registration,
    /// natively registered or covered by a root. It stands in for the
    /// per-directory watch set when gating events, so it is not cleared
    /// on index reload; vanished directories are pruned from it. Ordered
    /// so a prefix lookup is a range query, not a scan.
    admitted_dirs: BTreeSet<PathBuf>,
    /// Nearest surviving ancestors of pruned directories. They admit a
    /// direct-child directory event and nothing else, so a recreated
    /// directory reaches discovery.
    recreation_ancestors: HashSet<PathBuf>,
}

impl UnifiedWatcher {
    /// Create a builder for configuring the watcher.
    pub fn builder() -> UnifiedWatcherBuilder {
        UnifiedWatcherBuilder::new()
    }

    /// Start watching for file changes.
    ///
    /// This is the main event loop that:
    /// 1. Receives file events from notify
    /// 2. Debounces modification events
    /// 3. Routes events to matching handlers
    /// 4. Executes returned actions
    /// 5. Broadcasts notifications
    pub async fn watch(mut self) -> Result<(), WatchError> {
        // Initialize all handlers
        for handler in &self.handlers {
            if let Err(e) = handler.refresh_paths().await {
                tracing::warn!(
                    "[watcher] failed to initialize {} handler: {e}",
                    handler.name()
                );
            }
        }

        // Baseline the replay journal against the generation this watcher
        // starts out serving, so journal entries recorded before the first
        // swap-in key against the correct generation in
        // `replay_journal_for_new_generation`.
        self.served_generation = Some(self.facade.read().await.generation_id().clone());

        // Collect all paths from handlers and register them
        let mut all_paths = Vec::new();
        for handler in &self.handlers {
            all_paths.extend(handler.tracked_paths().await);
        }

        let new_dirs = self.registry.add_paths(all_paths);
        let total_paths = self.registry.path_count();
        let total_dirs = self.registry.dir_count();

        if total_paths == 0 {
            tracing::warn!("[watcher] no files to watch - index some files first");
        } else {
            crate::log_event!(
                "watcher",
                "monitoring",
                "{total_paths} files in {total_dirs} directories"
            );
        }

        self.register_watch_set(&new_dirs).await;

        // Subscribe to broadcaster for IndexReloaded events
        let mut broadcast_rx = self.broadcaster.subscribe();

        crate::log_event!("watcher", "started");

        // Arm a catch-up reindex now, after handler roots are registered but
        // before the event loop begins, so `stale_since` measures quiet time
        self.arm_startup_catch_up();

        // The drain fires on a fixed cadence, never deferred by event
        // pressure: a per-iteration sleep resets on every received
        // event, so any sustained stream with sub-interval arrivals
        // starves the drain -- and with it every debounced reindex,
        // removal wave, and notification -- for as long as the stream
        // lasts. The debouncer's own per-path quiet windows decide
        // what each tick actually drains.
        let mut drain = tokio::time::interval(Duration::from_millis(100));
        drain.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                // Cooperative shutdown: polled only here, at the top of each
                // loop iteration, alongside the other event sources -- never
                // while a previous iteration's handler call is still awaiting
                // a `spawn_blocking` closure that may hold the facade's write
                // guard (those calls run to completion, sequentially, in the
                // arm bodies below, outside this `select!`). This is what
                // lets a caller `.await` the `watch()` task's `JoinHandle`
                // after cancelling the token and be sure no such closure is
                // still running; any in-flight catch-up reindex task is
                // aborted (not joined) below instead.
                _ = self.cancellation_token.cancelled() => {
                    // A catch-up reindex may be mid-flight (spawned via
                    // `tokio::spawn` in `maybe_start_catch_up`, detached from
                    // this `select!`). This arm used to await
                    // `join_catch_up_task` here so shutdown never returned
                    // while a catch-up build was still running. It now
                    // `abort()`s the task instead, and does not await the
                    // aborted handle, so shutdown latency is no longer
                    // hostage to however long the in-flight reindex takes.
                    // This is safe because of staged generations (already
                    // shipped, see `src/storage/generation/`): a full
                    // reindex builds into its own `gen/<id>/` directory and
                    // only becomes the served generation via
                    // `IndexPersistence::publish`/`IndexFacade::swap_in`.
                    // Aborting mid-build only orphans a half-built
                    // generation -- reaped by GC on the next start -- and
                    // never touches the live, already-published generation
                    // this process is currently serving.
                    if let Some(handle) = self.catch_up_task.take() {
                        crate::log_event!(
                            "watcher",
                            "stopping",
                            "aborting in-flight catch-up reindex on shutdown"
                        );
                        handle.abort();
                        self.catch_up_started_at.take();
                    }
                    crate::log_event!("watcher", "stopped", "cancellation requested");
                    return Ok(());
                }

                // Handle incoming file events
                Some(res) = self.event_rx.recv() => {
                    match res {
                        Ok(event) => {
                            self.handle_event(event).await;
                        }
                        Err(e) => {
                            tracing::error!("[watcher] file watch error: {e}");
                            // A backend error means we may have missed events -
                            // the index may be stale until a rescan/reindex resolves it.
                            if self.refresh_on_overflow {
                                self.mark_stale();
                            }
                        }
                    }
                }

                // Process debounced changes
                _ = drain.tick() => {
                    // Coalesced created-directory walks run first: this only
                    // orders the two `take_ready()` calls within the same
                    // tick (files recorded here still wait a full debounce
                    // window regardless of order, since `record()` stamps
                    // `Instant::now()` after this call already started). The
                    // ordering matters for `maybe_start_catch_up()` below,
                    // which must see any scope still debouncing in either
                    // debouncer before deciding whether to fire.
                    self.process_pending_created_dirs().await;

                    if self.debouncer.has_pending_removals() {
                        // A removal may be one side of a rename. Hold the
                        // whole burst until every side is stable, then hand
                        // remove + create to the shared batch lane in one
                        // wave so discovery can pair them. Bounded by
                        // `max_hold` so a sustained stream of unrelated
                        // modifications cannot starve a removal that has
                        // been ready to drain since its own window closed.
                        let max_hold = self.debounce_window * MAX_REMOVAL_BURST_HOLD_WINDOWS;
                        if let Some((removed, modified)) =
                            self.debouncer.take_settled_burst(max_hold)
                        {
                            self.process_removal_wave(removed, modified).await;
                        }
                    } else {
                        let ready = self.debouncer.take_ready();
                        let (vanished, alive): (Vec<PathBuf>, Vec<PathBuf>) =
                            ready.into_iter().partition(|path| !path.exists());
                        if vanished.is_empty() {
                            for path in alive {
                                self.process_modification(&path).await;
                            }
                        } else {
                            // rename-as-modify (macOS): vanished paths are
                            // removal observations, and the survivors of the
                            // same batch must ride the same wave -- indexing
                            // a rename's create side per-file here would
                            // leave discovery nothing to pair.
                            for path in vanished {
                                self.debouncer.record_removal(path);
                            }
                            for path in alive {
                                self.debouncer.record(path);
                            }
                        }
                    }

                    // Complete any in-flight catch-up reindex before
                    // considering whether to start a new one, so the loop
                    // never has more than one catch-up reindex running at a
                    // time.
                    self.poll_catch_up_task().await;
                    self.maybe_start_catch_up();
                }

                // Handle broadcast notifications
                Ok(event) = broadcast_rx.recv() => {
                    if matches!(event, FileChangeEvent::IndexReloaded) {
                        self.handle_index_reloaded().await;
                    }
                }
            }
        }
    }

    /// Register the watch set in the order the topology needs: recursive
    /// roots first, so a new root covers its directories before they are
    /// offered; per-directory keeps directories first.
    async fn register_watch_set(&mut self, dirs: &[PathBuf]) {
        if self.recursive_roots {
            self.register_handler_roots().await;
            self.watch_directories(dirs);
        } else {
            self.watch_directories(dirs);
            self.register_handler_roots().await;
        }
    }

    fn normalized(&self, dirs: &[PathBuf]) -> Vec<PathBuf> {
        let mut watch_paths: Vec<_> = dirs
            .iter()
            .map(|dir| {
                if dir.is_absolute() {
                    dir.clone()
                } else {
                    self.workspace_root.join(dir)
                }
            })
            .collect();
        watch_paths.sort();
        watch_paths.dedup();
        watch_paths
    }

    fn watch_directories(&mut self, dirs: &[PathBuf]) -> Vec<PathBuf> {
        let mut watch_paths = self.normalized(dirs);
        if self.recursive_roots {
            self.admitted_dirs.extend(watch_paths.iter().cloned());
            watch_paths.retain(|path| !self.native_roots.iter().any(|r| path.starts_with(r)));
        }
        self.register_native(watch_paths, RecursiveMode::NonRecursive)
    }

    fn watch_roots(&mut self, roots: &[PathBuf]) -> Vec<PathBuf> {
        if !self.recursive_roots {
            return self.watch_directories(roots);
        }
        let mut new_roots: Vec<PathBuf> = Vec::new();
        for root in self.normalized(roots) {
            self.admitted_dirs.insert(root.clone());
            let covered = self
                .native_roots
                .iter()
                .chain(&new_roots)
                .any(|r| root.starts_with(r));
            if !covered {
                new_roots.push(root);
            }
        }
        let failed = self.register_native(new_roots.clone(), RecursiveMode::Recursive);
        self.native_roots
            .extend(new_roots.into_iter().filter(|r| !failed.contains(r)));
        failed
    }

    fn register_native(&mut self, watch_paths: Vec<PathBuf>, mode: RecursiveMode) -> Vec<PathBuf> {
        if watch_paths.is_empty() {
            return Vec::new();
        }

        let mut failed = Vec::new();
        let mut paths = self._watcher.paths_mut();
        for path in &watch_paths {
            match paths.add(path, mode) {
                Ok(()) => {
                    crate::debug_event!(
                        "watcher",
                        "watching",
                        "{}",
                        crate::parsing::paths::render_absolute_path(path).display()
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        "[watcher] failed to watch {}: {e}",
                        crate::parsing::paths::render_absolute_path(path).display()
                    );
                    failed.push(path.clone());
                }
            }
        }
        if let Err(e) = paths.commit() {
            tracing::warn!("[watcher] failed to commit watch registrations: {e}");
            return watch_paths;
        }
        failed
    }

    /// Whether a per-directory watch set would have delivered `path`: an
    /// admitted directory, one of its direct children, or a vanished
    /// ancestor of one (a directory removal observation). A recursive
    /// root also reports ignored subtrees; the code handler refuses those
    /// files only after a whole-root discovery walk per path, so they are
    /// dropped here first. Under a remembered ancestor of a vanished
    /// directory only a directory is admitted: its files stay out, since
    /// ignore rules may have changed along with the removal.
    fn admits(&self, path: &Path) -> bool {
        let parent = path.parent();
        self.admitted_dirs.contains(path)
            || parent.is_some_and(|parent| self.admitted_dirs.contains(parent))
            || (self.admitted_under(path).next().is_some() && !path.exists())
            || (parent.is_some_and(|parent| self.recreation_ancestors.contains(parent))
                && path.is_dir())
    }

    fn admitted_under<'a>(&'a self, path: &'a Path) -> impl Iterator<Item = &'a PathBuf> {
        self.admitted_dirs
            .range::<Path, _>((Bound::Included(path), Bound::Unbounded))
            .take_while(move |dir| dir.starts_with(path))
    }

    /// Mark the index as potentially stale and (re)start the quiet-window clock.
    ///
    /// While stale, every subsequent observed watcher signal (Ok or Err) bumps
    /// `stale_since` so the quiet window measures quiet-since-last-signal.
    fn mark_stale(&mut self) {
        let now = Instant::now();
        self.stale = true;
        self.stale_since = Some(now);
        self.last_overflow_at = Some(now);
    }

    /// While already stale, restart the quiet-window clock without touching the
    /// `stale` flag. Called for every observed watcher signal so the window
    /// measures quiet-since-last-signal and catch-up only fires once activity
    /// truly settles. A no-op when not stale.
    fn bump_stale_clock(&mut self) {
        if self.stale {
            self.stale_since = Some(Instant::now());
        }
    }

    /// Arm a one-time catch-up reindex at watcher startup, if enabled.
    ///
    /// Files may have changed while the watcher was not running (process
    /// restart, machine sleep, etc.), so the index can be stale the moment
    /// the event loop begins even before any filesystem event is observed.
    /// Marking staleness up front reuses the exact same debounce/cooldown/
    /// bounded-retry machinery that already handles the overflow case (see
    /// `mark_stale` above and the overflow signal handling in `watch()`):
    /// there is no separate "startup catch-up" code path, only a different
    /// trigger for the same one.
    ///
    /// Gated solely by `startup_catch_up`, which defaults to `false`. This
    /// is a distinct, independent trigger from `refresh_on_overflow`: the
    /// two keys each name a different condition ("watcher just started" vs.
    /// "backend reported overflow/rescan") that can arm the same underlying
    /// machinery, not one trigger gated by both flags conjunctively. Startup
    /// catch-up is opt-in because arming it means an incremental catch-up
    /// reindex (hardlink-clone of the current generation, then a hash-skip
    /// walk that only re-parses/re-embeds changed or vanished files) on
    /// every process start, not just on detected staleness.
    fn arm_startup_catch_up(&mut self) {
        if self.startup_catch_up {
            crate::log_event!(
                "watcher",
                "startup catch-up",
                "arming a catch-up reindex to re-converge with changes made while the watcher was down"
            );
            self.mark_stale();
        }
    }

    /// If a catch-up reindex task is in flight and has finished, take its
    /// result and update staleness state accordingly via
    /// [`Self::handle_catch_up_success`] / [`Self::handle_catch_up_failure`].
    async fn poll_catch_up_task(&mut self) {
        let is_finished = match &self.catch_up_task {
            Some(handle) => handle.is_finished(),
            None => return,
        };
        if !is_finished {
            return;
        }

        // Safe: `catch_up_task` was `Some` and finished above.
        let handle = self.catch_up_task.take().expect("checked Some above");
        let started_at = self.catch_up_started_at.take().unwrap_or_else(Instant::now);
        self.join_catch_up_task(handle, started_at).await;
    }

    /// Await an in-flight catch-up reindex task to completion (regardless of
    /// whether it has already finished) and update staleness state via
    /// [`Self::handle_catch_up_success`] / [`Self::handle_catch_up_failure`].
    ///
    /// Shared by [`Self::poll_catch_up_task`] (opportunistic, only once
    /// `is_finished()` is true) and the `watch()` cancellation arm, which
    /// must block on completion rather than merely polling: returning from
    /// `watch()` while this task is still mid-flight would drop its
    /// `JoinHandle` without aborting the spawned future, leaving a detached
    /// `reindex_locked` walk free to keep mutating the on-disk index after
    /// the caller believes the watcher has stopped.
    async fn join_catch_up_task(
        &mut self,
        handle: JoinHandle<Result<ReindexOutcome, WatchError>>,
        started_at: Instant,
    ) {
        let join_result = handle.await;
        self.last_catch_up_completed = Some(Instant::now());

        match join_result {
            Ok(Ok(outcome)) => self.handle_catch_up_success(outcome, started_at),
            Ok(Err(e)) => self.handle_catch_up_failure(CatchUpFailure::Watch(e)),
            Err(join_err) => self.handle_catch_up_failure(CatchUpFailure::JoinFailed(format!(
                "catch-up reindex task did not complete cleanly: {join_err}"
            ))),
        }
    }

    /// Reset the contention-streak triple to its start-of-streak state.
    ///
    /// `consecutive_contention`, `contention_warn_last_at` and
    /// `contention_warn_interval` move as one unit: they are all scoped to a
    /// single *continuous* streak of reindex-gate contention rejections, and
    /// must be reset together whenever that streak ends, whether because a
    /// catch-up reindex finally succeeded or because it failed for a genuine
    /// (non-contention) reason. Resetting only `consecutive_contention` while
    /// leaving `contention_warn_last_at`/`contention_warn_interval` behind
    /// would let a brand-new streak inherit a stale WARN timestamp and a
    /// widened interval from the *previous* streak, suppressing or
    /// mis-timing the next escalation. Deliberately does not touch
    /// `catch_up_attempts`: that counter has different lifecycle rules (it is
    /// bounded by `MAX_CATCH_UP_ATTEMPTS` and cleared on give-up, not on
    /// every contention-streak boundary).
    fn reset_contention_streak(&mut self) {
        self.consecutive_contention = 0;
        self.contention_warn_last_at = None;
        self.contention_warn_interval = CONTENTION_WARN_BASE_INTERVAL;
    }

    /// Handle a successfully completed catch-up reindex.
    ///
    /// Logs the outcome and broadcasts `IndexReloaded` unconditionally, but
    /// only clears the stale episode if no newer overflow/rescan signal
    /// arrived *after* `started_at` (i.e. after this task's walk began). A
    /// signal that arrived mid-walk may not be reflected in `outcome`, so
    /// staleness must stay armed for `maybe_start_catch_up` to re-fire once
    /// the (already-elapsed, per `last_catch_up_completed`) cooldown allows.
    fn handle_catch_up_success(&mut self, outcome: ReindexOutcome, started_at: Instant) {
        crate::log_event!(
            "watcher",
            "catch-up reindex complete",
            "{} files reindexed, {} symbols",
            outcome.reindexed,
            outcome.symbol_count
        );
        if outcome.files_failed > 0 || outcome.paths_failed > 0 {
            tracing::warn!(
                "[watcher] catch-up reindex had failures: {} file(s), {} path(s) failed; see earlier log lines",
                outcome.files_failed,
                outcome.paths_failed
            );
        }
        self.broadcaster.send(FileChangeEvent::IndexReloaded);
        self.catch_up_attempts = 0;
        self.reset_contention_streak();

        if should_clear_stale_after_success(self.last_overflow_at, started_at) {
            self.stale = false;
            self.stale_since = None;
            self.last_overflow_at = None;
        } else {
            crate::log_event!(
                "watcher",
                "catch-up reindex",
                "a newer overflow/rescan signal arrived during the walk; index remains stale for a re-fire"
            );
        }
    }

    /// Handle a failed (or non-cleanly-joined) catch-up reindex attempt.
    ///
    /// A contention rejection (another full reindex, e.g. an MCP
    /// `reindex(force: true)`, is already holding the facade's reindex gate)
    /// is not a genuine failure: the work is already being done elsewhere,
    /// so this does not consume an attempt or abandon the stale episode.
    /// `stale`/`stale_since` are left exactly as they are so
    /// `should_start_catch_up` re-fires after `CATCH_UP_COOLDOWN` once the
    /// other reindex releases the gate.
    ///
    /// A genuine failure re-arms the quiet window for a retry, unless the
    /// bounded attempt count has been exhausted, in which case staleness
    /// tracking is cleared to avoid an infinite hot-loop on a permanent
    /// failure.
    ///
    /// A long streak of *consecutive* contention rejections (tracked
    /// separately from `catch_up_attempts`, which contention never
    /// consumes) escalates to `tracing::warn!` once past
    /// `CONSECUTIVE_CONTENTION_WARN_THRESHOLD`: normal reindex handoffs are
    /// brief, so a sustained streak likely means the gate holder is wedged
    /// and no signal above debug level would otherwise surface that.
    ///
    /// Once past the threshold, re-emission of that WARN is rate-limited by
    /// [`should_log_contention_warning`] rather than firing on every
    /// past-threshold rejection: the interval starts at
    /// `CONTENTION_WARN_BASE_INTERVAL` and widens geometrically (see
    /// [`widen_contention_warn_interval`]) each time a WARN actually fires,
    /// capped at [`contention_warn_backoff_cap`]. Past-threshold rejections
    /// that are suppressed by the rate limit still fall through to
    /// `crate::debug_event!` so nothing goes silent at any log level.
    fn handle_catch_up_failure(&mut self, failure: CatchUpFailure) {
        if failure.is_contention() {
            self.consecutive_contention += 1;

            let since_last_warn = self.contention_warn_last_at.map(|t| t.elapsed());
            if should_log_contention_warning(
                self.consecutive_contention,
                CONSECUTIVE_CONTENTION_WARN_THRESHOLD,
                since_last_warn,
                self.contention_warn_interval,
            ) {
                // Widen only when this streak has already consumed an
                // interval (i.e. a previous WARN was emitted); the first
                // past-threshold WARN fires immediately without widening, so
                // the schedule is base, 2x, 4x, cap, cap... (10m, 20m, 40m,
                // 60m, 60m...) rather than skipping straight to 2x base.
                //
                // The cadence named in the WARN below must be the interval
                // that will actually gate the *next* report, not the one
                // that gated this one, so compute it up front and use it in
                // the message before performing the real state mutation.
                let next_report_interval = if self.contention_warn_last_at.is_some() {
                    widen_contention_warn_interval(
                        self.contention_warn_interval,
                        CONTENTION_WARN_BASE_INTERVAL,
                    )
                } else {
                    self.contention_warn_interval
                };

                tracing::warn!(
                    "[watcher] catch-up reindex has been rejected by reindex-gate contention {} times in a row; \
                     another reindex may be wedged. A restart may be needed if this persists; \
                     next report in at most {} minute(s) while this persists.",
                    self.consecutive_contention,
                    next_report_interval.as_secs().div_ceil(60)
                );

                self.contention_warn_interval = next_report_interval;
                self.contention_warn_last_at = Some(Instant::now());
            } else {
                crate::debug_event!(
                    "watcher",
                    "catch-up reindex deferred",
                    "another full reindex is already in progress; will retry after cooldown"
                );
            }
            return;
        }

        self.reset_contention_streak();
        self.catch_up_attempts += 1;

        if self.catch_up_attempts >= MAX_CATCH_UP_ATTEMPTS {
            tracing::error!(
                "[watcher] catch-up reindex failed after {} attempts, giving up for this episode: {failure}. A manual force-reindex may be needed.",
                self.catch_up_attempts
            );
            self.stale = false;
            self.stale_since = None;
            self.last_overflow_at = None;
            self.catch_up_attempts = 0;
        } else {
            tracing::error!(
                "[watcher] catch-up reindex failed (attempt {}/{MAX_CATCH_UP_ATTEMPTS}): {failure}. A manual force-reindex may be needed if this persists.",
                self.catch_up_attempts
            );
            self.stale = true;
            self.stale_since = Some(Instant::now());
        }
    }

    /// Start a catch-up reindex task if warranted by
    /// [`should_start_catch_up`] (no in-flight task, stale + quiet window
    /// elapsed + no pending debounce work + cooldown elapsed).
    ///
    /// Fires the reindex via `tokio::spawn` (rather than awaiting inline) so
    /// the run loop keeps draining `event_rx`/`broadcast_rx` while the
    /// (potentially multi-second, full-workspace) reindex runs.
    fn maybe_start_catch_up(&mut self) {
        let Some(since) = self.stale_since else {
            return;
        };

        if !should_start_catch_up(
            self.catch_up_task.is_some(),
            self.stale,
            self.debouncer.has_pending() || self.dir_debouncer.has_pending(),
            since.elapsed(),
            self.debounce_window,
            self.last_catch_up_completed.map(|t| t.elapsed()),
            CATCH_UP_COOLDOWN,
        ) {
            return;
        }

        crate::log_event!(
            "watcher",
            "catch-up reindex",
            "quiet window elapsed after overflow/rescan; reindexing"
        );

        let facade = Arc::clone(&self.facade);
        let cancellation_token = self.cancellation_token.clone();
        self.catch_up_started_at = Some(Instant::now());
        self.catch_up_task = Some(tokio::spawn(async move {
            // `None` is passed deliberately here, not because broadcaster
            // wiring is missing: `handle_catch_up_success` already emits the
            // `IndexReloaded` notification and owns the stale/attempts
            // bookkeeping as one unit once this task completes. Threading
            // `self.broadcaster` into `reindex_locked` too would broadcast
            // twice for the same completion, for no user-visible benefit.
            // The cancellation token is the watcher's own shutdown token,
            // reused (not a new one) so this catch-up reindex's phase-3
            // checkpoint observes the same shutdown signal the watcher
            // itself shuts down on.
            crate::indexing::reindex_locked(
                &facade,
                None,
                false,
                None,
                Some(cancellation_token),
                None,
            )
            .await
            .map_err(|source| WatchError::CatchUpReindexFailed { source })
        }));
    }

    /// Handle an incoming file event.
    async fn handle_event(&mut self, event: Event) {
        // notify 8.2.0 signals backend overflow/rescan (e.g. inotify IN_Q_OVERFLOW)
        // via a backend-agnostic flag rather than a path-bearing event kind.
        // inotify's rescan carries no paths, so the loop below would silently
        // drop it without this check. FSEvents' rescan names the directory
        // whose events were dropped; under recursive roots that may be one
        // outside the watch set (`target`, index storage), where nothing
        // indexed was lost; the loop below has discovery look for new files
        // there. The settings directory is admitted only so its
        // tracked file is seen, so it does not count by itself; admitted
        // directories below it do.
        if event.need_rescan()
            && self.refresh_on_overflow
            && (event.paths.is_empty()
                || !self.recursive_roots
                || event.paths.iter().any(|path| {
                    let settings_dir = std::ffi::OsStr::new(crate::init::local_dir_name());
                    self.admitted_under(path)
                        .any(|dir| dir.file_name() != Some(settings_dir))
                }))
        {
            crate::log_event!(
                "watcher",
                "overflow/rescan",
                "backend reported a rescan condition; index may be stale until refreshed"
            );
            self.mark_stale();
        }

        // Access events observe state; they never change it. inotify
        // emits Access(Open) for every directory read -- including the
        // watcher's OWN catch-up walks -- so routing them into the
        // directory branch below livelocks: walk emits Open, Open
        // triggers walk. FSEvents emits no Access events, which is why
        // only Linux exhibits it. The file-level kind match already
        // discards Access; state-bearing kinds are untouched.
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }

        // Bind `kind` before the loop below moves `event.paths` out of
        // `event`; `EventKind` is `Copy`, so this avoids reading `event.kind`
        // across the partial move and makes the per-path composition below
        // explicit rather than relying on field-by-field partial-move rules.
        let kind = event.kind;
        let discover_rescanned = event.need_rescan() && self.refresh_on_overflow;

        for path in event.paths {
            crate::trace_event!(
                "watcher",
                "event",
                "{:?} {}",
                kind,
                crate::parsing::paths::render_absolute_path(&path).display()
            );
            if self.recursive_roots {
                if !self.admits(&path) {
                    // The events that would have admitted this directory may
                    // be the ones that were dropped. Discovery applies the
                    // ignore rules, so an excluded directory adds nothing.
                    let settings_dir = std::ffi::OsStr::new(crate::init::local_dir_name());
                    if discover_rescanned
                        && path.is_dir()
                        && self.handler_roots.iter().any(|r| {
                            path.strip_prefix(r).is_ok_and(|relative| {
                                !relative.iter().any(|component| component == settings_dir)
                            })
                        })
                    {
                        self.dir_debouncer.record(path);
                        continue;
                    }
                    crate::trace_event!(
                        "watcher",
                        "gated",
                        "{}",
                        crate::parsing::paths::render_absolute_path(&path).display()
                    );
                    continue;
                }
                // FSEvents watches by path: a directory recreated here
                // would keep its old admission, ignore rules notwithstanding.
                // The nearest surviving ancestor is remembered so the
                // recreation is recognized; discovery then decides what is
                // admitted again.
                if !path.exists() {
                    let vanished: Vec<PathBuf> = self.admitted_under(&path).cloned().collect();
                    for dir in &vanished {
                        self.admitted_dirs.remove(dir);
                    }
                    if !vanished.is_empty()
                        && let Some(ancestor) = path.ancestors().skip(1).find(|a| a.exists())
                        && !self.admitted_dirs.contains(ancestor)
                    {
                        self.recreation_ancestors.insert(ancestor.to_path_buf());
                    }
                }
            }

            // A directory never matches a file handler (extension gate); it is
            // the watcher's own concern. Disk truth decides, not event kind --
            // a dir rename's to-side arrives as Modify(Name), never Create.
            // The handler-root prefix gate keeps out-of-root paths out of the
            // coalescing map; the walk itself runs later, batched, in
            // `process_pending_created_dirs`.
            if path.is_dir() {
                if self.handler_roots.iter().any(|r| path.starts_with(r)) {
                    self.dir_debouncer.record(path);
                }
                continue;
            }

            // A vanished path that prefixes watched directories is a
            // directory removal observation (dir-rename from-side or true
            // dir delete). It arrives as Modify(Name) or a stale Create
            // with NO per-file events following; one removal observation
            // stands in for the subtree and the wave's batch sync
            // re-derives the owning root.
            if !path.exists()
                && self
                    .registry
                    .watch_dirs()
                    .iter()
                    .any(|dir| dir.starts_with(&path))
            {
                self.debouncer.record_removal(path);
                continue;
            }

            // Check if any handler cares about this path
            let matched = self.handlers.iter().any(|h| h.matches(&path));
            if !matched {
                crate::trace_event!(
                    "watcher",
                    "unmatched",
                    "{:?} {}",
                    kind,
                    crate::parsing::paths::render_absolute_path(&path).display()
                );
                continue;
            }

            match kind {
                EventKind::Create(_) | EventKind::Modify(_) => {
                    // Debounce creations and modifications alike; the
                    // exists() re-check in process_modification handles
                    // paths that vanish before the debounce fires.
                    self.debouncer.record(path);
                }
                EventKind::Remove(_) => {
                    // Deferred, not immediate: a rename arrives as
                    // remove(old) + create(new), and only a batch holding
                    // both sides lets the shared discovery pair them.
                    // Genuine deletions pay one debounce window before
                    // cleanup.
                    self.debouncer.record_removal(path);
                }
                _ => {}
            }
        }

        // Any observed signal received while stale restarts the quiet window,
        // so a rescan followed by ongoing activity settles into a single
        // catch-up reindex rather than firing mid-burst. Note: when this
        // event itself triggered `mark_stale()` above, `stale_since` was
        // already just set to `now`; this call re-sets it to a
        // (negligibly later) `now` again. Harmless, and simpler than
        // threading a "did mark_stale fire this call" flag through.
        self.bump_stale_clock();
    }

    /// Drain every created-directory scope that has settled (been quiet for
    /// the debounce window), and for each owning indexed root run exactly
    /// one filesystem walk covering all of that root's settled scopes at
    /// once -- rather than one full-root walk per created directory. This
    /// is why the walk is deferred out of `handle_event` and into the
    /// select-loop timeout tick: the burst has to settle first so
    /// `dir_debouncer` has coalesced the whole batch before the walk runs.
    ///
    /// Watches every traversable directory of each new subtree (ignore
    /// chains anchored at the root prune ignored trees), then routes the
    /// files already inside through the normal debounce -> eligibility ->
    /// reindex path.
    async fn process_pending_created_dirs(&mut self) {
        let ready = self.dir_debouncer.take_ready();
        if ready.is_empty() {
            return;
        }

        // Resolve each ready path's owning root under one short read lock --
        // `discoverable_scope_root` is a settings lookup plus a single
        // `canonicalize()`, not a directory walk. The actual walk(s) run
        // below, off the lock and on blocking-pool threads, so a large or
        // bursty newly-materialized subtree cannot stall the tokio worker
        // driving the watch loop.
        let (scopes_by_root, settings, index_root) = {
            let facade = self.facade.read().await;
            let settings = Arc::clone(facade.settings());
            let mut scopes_by_root: std::collections::HashMap<PathBuf, Vec<PathBuf>> =
                std::collections::HashMap::new();
            for path in &ready {
                if let Some((scope, root)) = facade.discoverable_scope_root(path) {
                    scopes_by_root.entry(root).or_default().push(scope);
                }
            }
            let index_root = facade.index_layout().root().to_path_buf();
            (scopes_by_root, settings, index_root)
        };
        let index_root = index_root.canonicalize().unwrap_or(index_root);

        // Spawn every root's walk before awaiting any of them, so the total
        // stall on this select-loop tick is bounded by the slowest single
        // root's walk rather than the sum of all roots' walks. Pruning and
        // dedup of each root's scope list also move inside the blocking
        // closure here, so the (O(n^2) worst case) pruning pass runs off
        // the tokio worker driving the watch loop too, not just the walk.
        let mut tasks = Vec::with_capacity(scopes_by_root.len());
        for (root, scopes) in scopes_by_root {
            let settings = Arc::clone(&settings);
            let root_owned = root.clone();
            let scopes_for_walk = scopes.clone();
            let index_root = index_root.clone();
            #[cfg(test)]
            let walk_count = Arc::clone(&self.walk_count);
            let handle = tokio::task::spawn_blocking(move || {
                let mut scopes = prune_nested_scopes(&scopes_for_walk);
                // `prune_nested_scopes` deliberately keeps ancestor/descendant
                // duplicates (see its doc comment), but exact duplicates can
                // still arrive here after canonicalization; dedup them so
                // `discoverable_entries_for`'s per-path `any(starts_with)`
                // filter doesn't redundantly re-check the same scope.
                scopes.sort();
                scopes.dedup();
                #[cfg(test)]
                walk_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                IndexFacade::discoverable_entries_for(&settings, &root_owned, &scopes).map(
                    |(mut dirs, mut files)| {
                        // Index storage is never watched content, ignore rules
                        // or not. An index root that is the walked root or an
                        // ancestor of it would drop the whole tree, so only
                        // then is it kept. One outside the walked root is still
                        // reachable through a followed link, which only the
                        // canonical path reveals.
                        if !root_owned.starts_with(&index_root) {
                            let follow_links = settings.indexing.follow_links;
                            let resolves_inside = |path: &Path| {
                                path.canonicalize()
                                    .is_ok_and(|canonical| canonical.starts_with(&index_root))
                            };
                            dirs.retain(|dir| {
                                !dir.starts_with(&index_root)
                                    && !(follow_links && resolves_inside(dir))
                            });
                            // Files share their directory's answer unless they
                            // are links themselves, so each directory is
                            // resolved once rather than once per file.
                            let mut parents: std::collections::HashMap<PathBuf, bool> =
                                std::collections::HashMap::new();
                            files.retain(|file| {
                                if file.starts_with(&index_root) {
                                    return false;
                                }
                                if !follow_links {
                                    return true;
                                }
                                let Some(parent) = file.parent().filter(|_| !file.is_symlink())
                                else {
                                    return !resolves_inside(file);
                                };
                                let inside = match parents.get(parent) {
                                    Some(inside) => *inside,
                                    None => {
                                        let inside = resolves_inside(parent);
                                        parents.insert(parent.to_path_buf(), inside);
                                        inside
                                    }
                                };
                                !inside
                            });
                        }
                        (dirs, files)
                    },
                )
            });
            tasks.push((root, scopes, handle));
        }

        for (root, scopes, handle) in tasks {
            let walk_result = handle.await;

            let (dirs, files) = match walk_result {
                Ok(Ok(entries)) => entries,
                Ok(Err(e)) => {
                    tracing::warn!(
                        "[watcher] failed to discover entries under {}: {e}",
                        root.display()
                    );
                    // `take_ready()` above already removed these scopes from
                    // `dir_debouncer`, so without this they would be dropped
                    // permanently on a transient failure (e.g. a permission
                    // race during a large extract). Re-record them so the
                    // next settled tick retries the whole batch. This is not
                    // attempt-bounded: a permanently-failing scope retries
                    // indefinitely, but only once per debounce window (the
                    // record/take_ready cadence), not in a tight loop.
                    for scope in scopes {
                        self.dir_debouncer.record(scope);
                    }
                    continue;
                }
                Err(e) => {
                    tracing::warn!(
                        "[watcher] discovery task for {} panicked: {e}",
                        root.display()
                    );
                    for scope in scopes {
                        self.dir_debouncer.record(scope);
                    }
                    continue;
                }
            };

            // A pruned directory keeps its registry entry, so a recreated one
            // is offered again on admission, not on registry novelty.
            let new_dirs: Vec<_> = dirs
                .into_iter()
                .filter(|dir| {
                    self.registry.add_watch_dir(dir.clone())
                        || (self.recursive_roots && !self.admitted_dirs.contains(dir))
                })
                .collect();
            self.watch_directories(&new_dirs);
            if !files.is_empty() {
                crate::log_event!(
                    "watcher",
                    "created dirs",
                    "{} ({} files to catch up)",
                    root.display(),
                    files.len()
                );
            }
            for file in files {
                self.debouncer.record(file);
            }
        }
    }

    /// Register handler watch roots: watched directly so directory
    /// creation at the top of a root is visible even when the root
    /// holds no indexed file itself.
    async fn register_handler_roots(&mut self) {
        let mut roots = Vec::new();
        let mut sync_roots = Vec::new();
        for handler in &self.handlers {
            let handler_roots = handler.watch_roots().await;
            if handler.covered_by_batch_sync() {
                sync_roots.extend(handler_roots.iter().cloned());
            }
            roots.extend(handler_roots);
        }
        // Recursive roots are offered every time: `native_roots` decides
        // what registers, not registry membership, which a root that is
        // also a tracked-file parent already holds.
        let new_roots: Vec<_> = roots
            .iter()
            .filter(|root| self.registry.add_watch_dir((*root).clone()) || self.recursive_roots)
            .cloned()
            .collect();
        self.watch_roots(&new_roots);
        self.handler_roots = roots;
        self.batch_sync_roots = sync_roots;
    }

    /// Process a debounced file modification.
    ///
    /// Iterates handlers by index rather than `for handler in &self.handlers`:
    /// `execute_action` now needs `&mut self` (to journal replay entries at
    /// its success points), and holding an iterator borrow of
    /// `self.handlers` across that call would conflict with it. Indexing
    /// keeps each handler borrow scoped to a single statement instead.
    async fn process_modification(&mut self, path: &Path) {
        // Vanished since the drain: the removal lane owns it -- the
        // caller recorded a removal observation, or the Remove event is
        // in flight.
        if !path.exists() {
            return;
        }

        for i in 0..self.handlers.len() {
            if !self.handlers[i].matches(path) {
                continue;
            }

            let handler_name = self.handlers[i].name().to_string();
            crate::log_event!(
                handler_name,
                "modified",
                "{}",
                crate::parsing::paths::render_absolute_path(path).display()
            );

            match self.handlers[i].on_modify(path).await {
                Ok(action) => {
                    if let Err(e) = self.execute_action(action, &handler_name).await {
                        tracing::error!("[{handler_name}] action error: {e}");
                    }
                }
                Err(e) => {
                    tracing::error!("[{handler_name}] handler error: {e}");
                    self.note_unlanded_change();
                }
            }
        }
    }

    /// Run the incremental batch lane over `roots` and return how many of
    /// them synced. Failures are logged here.
    async fn batch_sync(&self, roots: &[PathBuf]) -> usize {
        let mut synced = 0;
        // Off-reactor via spawn_blocking; guard still held during sync.
        // Resolution defers across the covered roots so a burst whose
        // importing and imported files land in different roots binds
        // its cross-root edges regardless of loop order.
        let facade = Arc::clone(&self.facade);
        let roots_owned = roots.to_vec();
        let (results, resolve_result) = tokio::task::spawn_blocking(move || {
            let mut indexer = facade.blocking_write();
            let mut pending = crate::indexing::pipeline::PendingResolution::default();
            let mut results = Vec::with_capacity(roots_owned.len());
            for root in &roots_owned {
                crate::log_event!(
                    "watcher",
                    "batch sync",
                    "{}",
                    crate::parsing::paths::render_absolute_path(root).display()
                );
                results.push(indexer.index_directory_deferred(root, false, &mut pending));
            }
            let resolve_result = indexer.resolve_deferred(&pending);
            (results, resolve_result)
        })
        .await
        .expect("index_directory spawn_blocking task must not panic");

        for result in results {
            match result {
                Ok(stats) => {
                    synced += 1;
                    crate::log_event!(
                        "watcher",
                        "batch synced",
                        "{} indexed, {} removed",
                        stats.files_indexed,
                        stats.files_removed
                    );
                }
                Err(e) if is_writer_lock_contention(&e) => {
                    tracing::info!(
                        "[watcher] batch sync skipped: another serve process holds the index writer; hot-reload converges"
                    );
                }
                Err(e) => {
                    tracing::error!("[watcher] batch sync failed: {e}");
                }
            }
        }

        match resolve_result {
            Ok(()) => {}
            // Contention first: a `WriterUnavailable` carrying the
            // lockfile text is the benign multi-serve case, not a
            // failed writer start.
            Err(e) if is_writer_lock_contention(&e) => {
                tracing::info!(
                    "[watcher] batch sync resolution skipped: another serve process holds the index writer; hot-reload converges"
                );
            }
            Err(e) if e.is_writer_unavailable() => {
                tracing::error!(
                    "[watcher] batch sync resolution failed: index writer could not start: {e}; run 'codanna index --force' to re-derive edges under {}",
                    render_roots(roots)
                );
            }
            Err(e) => {
                tracing::error!("[watcher] batch sync resolution failed: {e}");
            }
        }

        synced
    }

    /// Keep the index stale when a change could not be applied while a
    /// catch-up is in flight. Such a change is not journaled, and the walk
    /// may already have passed the file, so only another run picks it up.
    /// The same holds for an entry that fails while the journal is replayed.
    fn note_unlanded_change(&mut self) {
        if self.catch_up_task.is_some() || self.replaying {
            self.mark_stale();
        }
    }

    /// Process one settled burst that contains removal observations.
    ///
    /// Roots owned by a batch-sync-covered handler run the shared batch
    /// incremental lane: its discovery re-derives new/modified/deleted
    /// from disk-vs-index truth and pairs renames -- the one boundary
    /// all incremental entry points share. Paths outside every synced
    /// root keep per-file semantics.
    async fn process_removal_wave(&mut self, removed: Vec<PathBuf>, modified: Vec<PathBuf>) {
        let mut roots: Vec<PathBuf> = Vec::new();
        for path in removed.iter().chain(modified.iter()) {
            if let Some(root) = self
                .batch_sync_roots
                .iter()
                .find(|root| path.starts_with(root))
                && !roots.contains(root)
            {
                roots.push(root.clone());
            }
        }

        let synced = if roots.is_empty() {
            0
        } else {
            self.batch_sync(&roots).await
        };
        if synced < roots.len() {
            self.note_unlanded_change();
        }

        if synced > 0 {
            // The batch sync drives these paths directly (index_directory_deferred),
            // never through `execute_action`'s per-file ReindexCode/RemoveCode
            // arms, so their journal entries must be recorded here -- the
            // only point that observes the batch outcome for these paths at
            // all. `created` is unknown for a batch-synced path (discovery
            // does not distinguish create from modify), so it is recorded
            // `false`; on replay this only affects which notification kind
            // (`FileCreated` vs. `FileReindexed`) is re-broadcast, not
            // whether the symbol data itself is replayed.
            for path in &removed {
                if roots.iter().any(|root| path.starts_with(root)) {
                    self.record_replay(path.clone(), ReplayKind::Remove, false);
                }
            }
            for path in &modified {
                // Only files the batch lane indexes: a vanished one is a
                // removal, and other handlers' files are not code.
                let indexed = path.exists()
                    && self
                        .handlers
                        .iter()
                        .any(|h| h.covered_by_batch_sync() && h.matches(path));
                if indexed && roots.iter().any(|root| path.starts_with(root)) {
                    self.record_replay(path.clone(), ReplayKind::Reindex, false);
                }
            }

            // Handler caches and subscribers refresh through the same
            // event hot-reload uses; the sync may have relocated paths.
            self.broadcaster.send(FileChangeEvent::IndexReloaded);
        }

        // Per-file semantics for everything the batch sync does not
        // subsume: paths outside every synced root, and handlers not
        // covered by the batch lane even under one (document files can
        // live inside a code root).
        for path in &removed {
            let covered = roots.iter().any(|root| path.starts_with(root));
            self.process_wave_residual(path, covered, true).await;
        }
        for path in &modified {
            let covered = roots.iter().any(|root| path.starts_with(root));
            if !path.exists() {
                continue;
            }
            self.process_wave_residual(path, covered, false).await;
        }
    }

    /// Route one wave path through every handler the batch sync did not
    /// subsume.
    ///
    /// Iterates handlers by index for the same reason as
    /// [`Self::process_modification`]: `execute_action` now takes `&mut
    /// self`, which cannot be called while an iterator over `&self.handlers`
    /// is still borrowed.
    async fn process_wave_residual(&mut self, path: &Path, batch_covered: bool, is_removal: bool) {
        for i in 0..self.handlers.len() {
            if !self.handlers[i].matches(path) {
                continue;
            }
            if batch_covered && self.handlers[i].covered_by_batch_sync() {
                continue;
            }

            let handler_name = self.handlers[i].name().to_string();
            let (verb, result) = if is_removal {
                ("deleted", self.handlers[i].on_delete(path).await)
            } else {
                ("modified", self.handlers[i].on_modify(path).await)
            };
            crate::log_event!(
                handler_name,
                verb,
                "{}",
                crate::parsing::paths::render_absolute_path(path).display()
            );

            match result {
                Ok(action) => {
                    if let Err(e) = self.execute_action(action, &handler_name).await {
                        tracing::error!("[{handler_name}] action error: {e}");
                    }
                }
                Err(e) => {
                    tracing::error!("[{handler_name}] handler error: {e}");
                    self.note_unlanded_change();
                }
            }
        }
    }

    /// Execute an action returned by a handler.
    ///
    /// Takes `&mut self` (rather than `&self`, as before the replay
    /// journal): the `ReindexCode`/`RemoveCode` arms record a
    /// [`ReplayEntry`] into `self.journal` at their success points via
    /// [`Self::record_replay`], reused as-is for both live dispatch and
    /// journal replay (see [`Self::replay_journal_for_new_generation`]) so
    /// the `spawn_blocking` body driving the actual index mutation is never
    /// duplicated.
    async fn execute_action(
        &mut self,
        action: WatchAction,
        handler_name: &str,
    ) -> Result<(), WatchError> {
        match action {
            WatchAction::ReindexCode { path, created } => {
                // `index_file` can commit a batch, which blocks the exclusive
                // writer lock across Tantivy's `wait_merging_threads()` --
                // potentially a long wait. Run it off the tokio worker so a
                // slow merge cannot stall the whole watch loop (matches the
                // pattern used for batch sync above).
                //
                // The closure returns a `ReindexActionOutcome` rather than
                // logging/broadcasting/journaling inline: those need
                // `&mut self` (journaling does), which cannot cross into a
                // `'static` `spawn_blocking` closure. The match on the
                // returned outcome below is this arm's single success
                // point, and is what `record_replay` is called from.
                let facade = Arc::clone(&self.facade);
                let outcome = tokio::task::spawn_blocking(move || {
                    let mut indexer = facade.blocking_write();
                    match indexer.index_file(&path) {
                        Ok(result) => {
                            use crate::IndexingResult;
                            match result {
                                IndexingResult::Indexed(_) => {
                                    ReindexActionOutcome::Indexed { path }
                                }
                                IndexingResult::Cached(_) => ReindexActionOutcome::Cached { path },
                            }
                        }
                        Err(e) if is_writer_lock_contention(&e) => ReindexActionOutcome::Contention,
                        Err(e) => ReindexActionOutcome::Failed(e),
                    }
                })
                .await
                .expect("index_file spawn_blocking task must not panic");

                match outcome {
                    ReindexActionOutcome::Indexed { path } => {
                        crate::log_event!(handler_name, "reindexed");
                        // A first-time file grew the resource list; the
                        // lanes map FileCreated to list_changed and
                        // FileReindexed to a URI-filtered update.
                        let event = if created {
                            FileChangeEvent::FileCreated { path: path.clone() }
                        } else {
                            FileChangeEvent::FileReindexed { path: path.clone() }
                        };
                        self.broadcaster.send(event);
                        self.record_replay(path, ReplayKind::Reindex, created);
                    }
                    ReindexActionOutcome::Cached { path } => {
                        crate::debug_event!(handler_name, "unchanged (hash match)");
                        // An in-flight walk may have read a content that has
                        // since been reverted to what is indexed here.
                        if self.catch_up_task.is_some() {
                            self.record_replay(path, ReplayKind::Reindex, false);
                        }
                    }
                    ReindexActionOutcome::Contention => {
                        tracing::info!(
                            "[{handler_name}] reindex skipped: another serve process holds the index writer; hot-reload converges"
                        );
                        self.note_unlanded_change();
                    }
                    ReindexActionOutcome::Failed(e) => {
                        tracing::error!("[{handler_name}] reindex failed: {e}");
                        // A file that cannot be indexed fails in the walk
                        // too, so another run would not help it.
                        if e.is_writer_unavailable() {
                            self.note_unlanded_change();
                        }
                    }
                }
            }

            WatchAction::RemoveCode { path } => {
                // Same rationale as `ReindexCode`: `remove_file` commits a
                // batch and can block on merge threads while holding the
                // exclusive writer lock. Also same reason for returning the
                // plain `Result` across the `spawn_blocking` boundary rather
                // than broadcasting/journaling inline: journaling needs
                // `&mut self`.
                let facade = Arc::clone(&self.facade);
                let path_for_remove = path.clone();
                let outcome = tokio::task::spawn_blocking(move || {
                    let mut indexer = facade.blocking_write();
                    indexer.remove_indexed_file(&path_for_remove)
                })
                .await
                .expect("remove_file spawn_blocking task must not panic");

                match outcome {
                    Ok(()) => {
                        crate::log_event!(handler_name, "removed");
                        self.broadcaster
                            .send(FileChangeEvent::FileDeleted { path: path.clone() });
                        self.record_replay(path, ReplayKind::Remove, false);
                    }
                    Err(e) if is_writer_lock_contention(&e) => {
                        tracing::info!(
                            "[{handler_name}] remove skipped: another serve process holds the index writer; hot-reload converges"
                        );
                        self.note_unlanded_change();
                    }
                    Err(e) => {
                        tracing::error!("[{handler_name}] failed to remove: {e}");
                        self.note_unlanded_change();
                    }
                }
            }

            WatchAction::ReindexDocument { path } => {
                if let Some(ref store) = self.document_store {
                    let mut store = store.write().await;
                    match store.reindex_file(&path, &self.chunking_config) {
                        Ok(Some(chunks)) => {
                            crate::log_event!(handler_name, "reindexed", "{chunks} chunks");
                            self.broadcaster
                                .send(FileChangeEvent::FileReindexed { path: path.clone() });
                        }
                        Ok(None) => {
                            crate::debug_event!(handler_name, "not in index, skipped");
                        }
                        Err(e) => {
                            tracing::error!("[{handler_name}] reindex failed: {e}");
                        }
                    }
                }
            }

            WatchAction::RemoveDocument { path } => {
                if let Some(ref store) = self.document_store {
                    let mut store = store.write().await;
                    match store.remove_file(&path) {
                        Ok(true) => {
                            crate::log_event!(handler_name, "removed");
                            self.broadcaster
                                .send(FileChangeEvent::FileDeleted { path: path.clone() });
                        }
                        Ok(false) => {
                            crate::debug_event!(handler_name, "was not in index");
                        }
                        Err(e) => {
                            tracing::error!("[{handler_name}] failed to remove: {e}");
                        }
                    }
                }
            }

            WatchAction::ReloadConfig { added, removed } => {
                if added.is_empty() && removed.is_empty() {
                    return Ok(());
                }
                // Repair a missing or damaged `current` first: that can wait
                // for another process's GC or publish, which must not happen
                // while the facade lock is held.
                let index_path = self.facade.read().await.settings().index_path.clone();
                let probe = crate::IndexPersistence::new(index_path.clone());
                if let Err(e) = tokio::task::spawn_blocking(move || probe.exists()).await {
                    tracing::warn!("[{handler_name}] index check failed: {e}");
                }
                let mut indexer = self.facade.write().await;
                let persistence = crate::IndexPersistence::new(index_path);
                if !added.is_empty() {
                    crate::log_event!("config", "adding directories", "{}", added.len());
                    for path in &added {
                        tracing::info!(
                            "  + {}",
                            crate::parsing::paths::render_absolute_path(path).display()
                        );
                    }

                    // Resolution defers across the added dirs so one new
                    // root's imports into another bind regardless of order.
                    let mut pending = crate::indexing::pipeline::PendingResolution::default();
                    for path in &added {
                        crate::log_event!(
                            "config",
                            "indexing",
                            "{}",
                            crate::parsing::paths::render_absolute_path(path).display()
                        );
                        match indexer.index_directory_deferred(path, false, &mut pending) {
                            Ok(stats) => {
                                tracing::info!(
                                    "  indexed {} files, {} symbols",
                                    stats.files_indexed,
                                    stats.symbols_found
                                );
                            }
                            Err(e) => {
                                tracing::error!("  failed: {e}");
                            }
                        }
                    }
                    match indexer.resolve_deferred(&pending) {
                        Ok(()) => {}
                        Err(e) if e.is_writer_unavailable() => {
                            tracing::error!(
                                "  resolution failed: index writer could not start: {e}; run 'codanna index --force' to re-derive edges under {}",
                                render_roots(&added)
                            );
                        }
                        Err(e) => {
                            tracing::error!("  resolution failed: {e}");
                        }
                    }
                    // The next command's startup sync reads the roots
                    // from the metadata; a root missing there is indexed
                    // again. The deferred index above already persisted
                    // the semantic snapshot.
                    match persistence.save_metadata_current_checked(&indexer) {
                        Ok(()) => {}
                        Err(IndexError::GenerationSuperseded { expected, actual }) => {
                            // Another process published a new generation;
                            // the roots were not written into the stale one.
                            // The reload below binds to the new `current`
                            // and the next startup sync re-adds the roots.
                            tracing::warn!(
                                "  index generation {expected} was superseded by {actual}; added roots are watched but not indexed. Run 'codanna index' or restart serve to index them"
                            );
                        }
                        Err(e) => {
                            tracing::warn!("  failed to save index metadata: {e}");
                        }
                    }
                }

                if !removed.is_empty() {
                    crate::log_event!("config", "removed directories", "{}", removed.len());
                    for path in &removed {
                        tracing::info!(
                            "  - {}",
                            crate::parsing::paths::render_absolute_path(path).display()
                        );
                    }
                    tracing::info!("Run 'codanna clean' to remove symbols from these directories");
                }

                // The facade's settings are fixed at construction, and
                // every consumer of indexed_paths_cache (eligibility
                // roots, discoverable_*, the strip base) reads the
                // reloaded list only through a facade built over merged
                // settings. Loaded under the guard, like hot-reload, so
                // no commit through the old facade is missing from it.
                let mut merged = indexer.settings().as_ref().clone();
                for path in &added {
                    if let Err(e) = merged.add_indexed_path(path.clone()) {
                        tracing::warn!("  settings merge: {e}");
                    }
                }
                for path in &removed {
                    if let Err(e) = merged.remove_indexed_path(path) {
                        tracing::warn!("  settings merge: {e}");
                    }
                }
                match persistence.load_facade_without_recovery(Arc::new(merged)) {
                    // Through `swap_in_locked` so the reindex gate carries
                    // over and semantic search re-attaches; no broadcast
                    // here, the arm sends `IndexReloaded` once below.
                    Ok(facade) => IndexFacade::swap_in_locked(&mut indexer, facade, None),
                    Err(e) => {
                        tracing::error!(
                            "  failed to rebuild the index over the reloaded settings; keeping the previous roots: {e}"
                        );
                    }
                }

                self.broadcaster.send(FileChangeEvent::IndexReloaded);
            }

            WatchAction::None => {
                crate::debug_event!(handler_name, "no action needed");
            }
        }

        Ok(())
    }

    /// Record one journaled per-file effect after it has actually landed
    /// (a `ReindexCode`/`RemoveCode` success), so
    /// [`Self::replay_journal_for_new_generation`] can re-apply it against
    /// a newly swapped-in generation if the swap raced ahead of this
    /// action (decision 6b).
    ///
    /// Bounded at [`REPLAY_JOURNAL_CAP`]: a push that would exceed the cap
    /// does not grow the journal. Instead it clears the journal, sets
    /// `journal_overflowed`, and calls `mark_stale()` to re-arm full
    /// catch-up as the fallback -- a capped-and-cleared journal can no
    /// longer support a complete selective replay, so the entry that would
    /// have overflowed it is dropped rather than recorded.
    fn record_replay(&mut self, path: PathBuf, kind: ReplayKind, created: bool) {
        if self.journal.len() >= REPLAY_JOURNAL_CAP {
            self.journal.clear();
            self.journal_overflowed = true;
            self.mark_stale();
            return;
        }
        self.journal.push(ReplayEntry {
            path,
            at: SystemTime::now(),
            kind,
            created,
        });
    }

    /// Replay journaled per-file actions against the generation this
    /// watcher's facade now serves, called at the top of
    /// [`Self::handle_index_reloaded`] before the existing handler-refresh
    /// body (design D1: replay is watcher-private state driven from here,
    /// not from `swap_in`).
    ///
    /// A hot-reload swap-in can race an in-flight watcher edit: the
    /// incoming generation's build may have started before that edit's
    /// `execute_action` call recorded its journal entry, in which case the
    /// edit is not reflected in the generation now live and must be
    /// re-applied. Re-dispatches through [`Self::execute_action`] (never
    /// duplicating its `spawn_blocking` body) for every journal entry whose
    /// timestamp is strictly after the incoming generation's `COMPLETE`
    /// `started_at`.
    async fn replay_journal_for_new_generation(&mut self) {
        let new_gen = self.facade.read().await.generation_id().clone();

        if Some(&new_gen) == self.served_generation.as_ref() {
            // Redundant re-announcement of the generation already served
            // (double-fire safety): nothing raced this swap, and replaying
            // again here could double-apply already-applied entries.
            return;
        }

        if self.journal_overflowed {
            // The journal was cleared and `mark_stale()` already armed a
            // full catch-up reindex as the fallback for this episode; a
            // selective replay against a partial/cleared journal cannot be
            // complete, so skip it and let catch-up re-converge instead.
            self.journal_overflowed = false;
            self.journal.clear();
            self.served_generation = Some(new_gen);
            return;
        }

        let marker_path = {
            let facade = self.facade.read().await;
            facade.index_layout().complete_marker(&new_gen)
        };
        let started_at_millis = match Complete::read(&marker_path) {
            Ok(complete) => complete.started_at,
            Err(e) => {
                // No reliable cut point to replay against without a
                // readable COMPLETE marker; skip the selective replay and
                // fall back to full catch-up so staleness is still
                // resolved rather than silently dropping the journal.
                tracing::error!(
                    "[watcher] failed to read COMPLETE marker for generation {new_gen}: {e}; \
                     arming full catch-up instead of a selective journal replay"
                );
                self.mark_stale();
                self.served_generation = Some(new_gen);
                self.journal.clear();
                return;
            }
        };
        let generation_started_at = UNIX_EPOCH + Duration::from_millis(started_at_millis);

        // Snapshot-and-drain rather than iterating `&self.journal` in place:
        // `execute_action` needs `&mut self` (it may itself journal a fresh
        // entry for the replayed action), which would conflict with an
        // outstanding immutable borrow of `self.journal`.
        let mut entries = std::mem::take(&mut self.journal);
        entries.retain(|entry| needs_replay(entry.at, generation_started_at));

        // A removal wave journals the observed paths: absolute, and possibly
        // directories, so they do not name stored rows. Re-derive their roots
        // from disk instead, as the wave itself did.
        let mut removal_roots: Vec<PathBuf> = Vec::new();
        entries.retain(|entry| {
            if !matches!(entry.kind, ReplayKind::Remove) {
                return true;
            }
            let Some(root) = self
                .batch_sync_roots
                .iter()
                .find(|root| entry.path.starts_with(root))
            else {
                return true;
            };
            if !removal_roots.contains(root) {
                removal_roots.push(root.clone());
            }
            false
        });
        if !removal_roots.is_empty() {
            let synced = self.batch_sync(&removal_roots).await;
            if synced < removal_roots.len() {
                self.mark_stale();
            }
            if synced > 0 {
                self.broadcaster.send(FileChangeEvent::IndexReloaded);
            }
        }

        self.replaying = true;
        for entry in entries {
            let Some(action) = self.replay_action(entry).await else {
                continue;
            };
            if let Err(e) = self.execute_action(action, "watcher-replay").await {
                tracing::error!("[watcher] replay action failed: {e}");
            }
        }
        self.replaying = false;

        self.served_generation = Some(new_gen);
        self.journal.clear();
    }

    /// The action that re-applies `entry`. Replay bypasses the handlers, so
    /// a reindex whose path has since become a symlink the index walk would
    /// refuse turns into a removal. `None` drops the entry when the symlink
    /// rules cannot be evaluated.
    async fn replay_action(&self, entry: ReplayEntry) -> Option<WatchAction> {
        let ReplayEntry {
            path,
            kind,
            created,
            ..
        } = entry;
        if matches!(kind, ReplayKind::Remove) {
            return Some(WatchAction::RemoveCode { path });
        }
        let admitted = {
            let facade = self.facade.read().await;
            match facade.settings().workspace_root.as_deref() {
                Some(root) => facade.admits_watched_path(&root.join(&path)),
                // A bare file name has an empty parent; make it absolute so
                // there is a directory to contain it.
                None => std::path::absolute(&path)
                    .map_err(|source| IndexError::FileRead {
                        path: path.clone(),
                        source,
                    })
                    .and_then(|absolute| facade.admits_watched_path(&absolute)),
            }
        };
        match admitted {
            Ok(true) => Some(WatchAction::ReindexCode { path, created }),
            Ok(false) => Some(WatchAction::RemoveCode { path }),
            Err(e) => {
                tracing::error!("[watcher] replay of {} skipped: {e}", path.display());
                None
            }
        }
    }

    /// Handle IndexReloaded notification - refresh all handlers.
    async fn handle_index_reloaded(&mut self) {
        self.replay_journal_for_new_generation().await;

        crate::log_event!("watcher", "index reloaded, refreshing");

        for handler in &self.handlers {
            if let Err(e) = handler.refresh_paths().await {
                tracing::warn!(
                    "[watcher] failed to refresh {} handler: {e}",
                    handler.name()
                );
            }
        }

        // Rebuild path registry
        let mut all_paths = Vec::new();
        for handler in &self.handlers {
            all_paths.extend(handler.tracked_paths().await);
        }

        let old_dirs: HashSet<PathBuf> = self.registry.watch_dirs().clone();
        self.registry.rebuild(all_paths);

        // Collect new directories before mutably borrowing self
        let dirs_to_watch: Vec<PathBuf> = self
            .registry
            .watch_dirs()
            .difference(&old_dirs)
            .cloned()
            .collect();

        // Config reload can add or drop roots; re-register them.
        self.register_watch_set(&dirs_to_watch).await;

        crate::log_event!(
            "watcher",
            "watching",
            "{} files in {} directories",
            self.registry.path_count(),
            self.registry.dir_count()
        );
    }
}

/// Classifies why a catch-up reindex attempt did not produce a successful
/// outcome, so [`UnifiedWatcher::handle_catch_up_failure`] can distinguish a
/// benign contention rejection (another full reindex already holds the
/// facade's reindex gate) from a genuine failure without string-matching
/// the error message.
enum CatchUpFailure {
    /// The spawned task returned a typed [`WatchError`].
    Watch(WatchError),
    /// The spawned task itself did not join cleanly (e.g. it panicked).
    JoinFailed(String),
}

impl CatchUpFailure {
    /// True when this failure is a reindex-gate contention rejection
    /// (`IndexError::ReindexInProgress`, as wrapped by
    /// `WatchError::CatchUpReindexFailed`) rather than a genuine failure.
    fn is_contention(&self) -> bool {
        matches!(
            self,
            CatchUpFailure::Watch(WatchError::CatchUpReindexFailed {
                source: IndexError::ReindexInProgress
            })
        )
    }
}

impl std::fmt::Display for CatchUpFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CatchUpFailure::Watch(e) => write!(f, "{e}"),
            CatchUpFailure::JoinFailed(reason) => write!(f, "{reason}"),
        }
    }
}

/// Pure decision predicate for firing a catch-up reindex after an
/// overflow/rescan signal.
///
/// Fires exactly when the index is marked stale, there is no pending
/// (still-debouncing) file activity, and the quiet window has elapsed since
/// the last staleness signal. Callers are responsible for clearing `stale`
/// after a `true` result so the predicate does not re-fire on subsequent
/// ticks for the same episode.
fn should_catch_up(stale: bool, has_pending: bool, elapsed: Duration, window: Duration) -> bool {
    stale && !has_pending && elapsed >= window
}

/// Drops any scope that is a descendant of another scope in the same list,
/// so a wide burst of created-directory scopes (e.g. nested `a/b/c/d`)
/// shrinks to its minimal covering set before being handed to the
/// `any(starts_with)` filter in [`IndexFacade::discoverable_entries_for`] --
/// fewer scopes means a cheaper filter pass over the same single walk.
///
/// A path always `starts_with` itself, so the comparison excludes a scope
/// from being considered its own ancestor (otherwise every scope would
/// "contain" itself and the whole list would collapse to nothing).
/// Duplicate entries are preserved as ties (neither is a strict descendant
/// of the other via index-inequality), so they survive rather than
/// annihilating each other.
fn prune_nested_scopes(scopes: &[PathBuf]) -> Vec<PathBuf> {
    scopes
        .iter()
        .enumerate()
        .filter(|(i, scope)| {
            !scopes
                .iter()
                .enumerate()
                .any(|(j, other)| j != *i && scope.starts_with(other) && **scope != *other)
        })
        .map(|(_, scope)| scope.clone())
        .collect()
}

/// Minimum time between successive catch-up reindex completions, enforced
/// independent of `debounce_window` so sustained bursty git activity
/// (rebase/checkout) can't retrigger a full clear+rebuild on every quiet gap
/// just over the (much shorter) per-file debounce window.
const CATCH_UP_COOLDOWN: Duration = Duration::from_secs(5);

/// Bound on consecutive catch-up reindex failures for a single stale
/// episode before staleness tracking is cleared, to avoid hot-looping
/// forever on a permanent failure.
const MAX_CATCH_UP_ATTEMPTS: u32 = 5;

/// Factor applied to `debounce_window` to bound how long a removal-burst
/// hold (see the `has_pending_removals()` drain arm) may wait for every
/// side of a rename to settle before being force-drained. Must exceed any
/// real rename's remove->create gap (which is sub-window, so a genuine
/// pairing is never force-split) while still bounding worst-case
/// starvation of an unrelated, long-settled removal to N debounce windows.
const MAX_REMOVAL_BURST_HOLD_WINDOWS: u32 = 20;

/// Threshold of *consecutive* reindex-gate contention rejections (each
/// re-fired after `CATCH_UP_COOLDOWN`) past which `handle_catch_up_failure`
/// escalates from `debug_event!` to `tracing::warn!`. 12 is roughly one
/// minute at the 5s cooldown, far beyond any legitimate reindex handoff.
///
/// Crossing the threshold does not WARN on every single rejection
/// thereafter: re-emission is rate-limited by
/// [`should_log_contention_warning`] against `contention_warn_interval`
/// (starting at `CONTENTION_WARN_BASE_INTERVAL` and widening after each
/// WARN, see [`widen_contention_warn_interval`]), so a wedged gate holder
/// pages at a decreasing cadence instead of flooding the log once past
/// threshold.
const CONSECUTIVE_CONTENTION_WARN_THRESHOLD: u32 = 12;

/// Base quiet interval that must elapse between consecutive contention WARN
/// log lines once a streak has passed
/// `CONSECUTIVE_CONTENTION_WARN_THRESHOLD`, before backoff (see
/// [`widen_contention_warn_interval`]) widens it further.
///
/// The most likely root cause of a sustained contention streak is a wedged
/// reindex phase-2 walk, which is *already* reported at `tracing::error!` by
/// `spawn_reindex_phase2_watchdog` (src/indexing/facade.rs:1940) on a
/// 10m/20m/40m/hourly schedule. Using the same 600s base for this WARN keeps
/// the two signals proportionate -- roughly two log lines an hour at steady
/// state -- instead of stacking a faster WARN cadence on top of an
/// already-visible ERROR for the same underlying wedge.
const CONTENTION_WARN_BASE_INTERVAL: Duration = Duration::from_secs(600);

/// The interval between contention WARN log lines widens by this factor
/// after each WARN (10m -> 20m -> 40m -> ...), capped by
/// [`contention_warn_backoff_cap`], mirroring
/// `REINDEX_WATCHDOG_BACKOFF_MULTIPLIER` (src/indexing/facade.rs:1893) for
/// the same reason: a sustained wedge should page loudly at first, then
/// settle to a low, non-flooding cadence.
const CONTENTION_WARN_BACKOFF_MULTIPLIER: u32 = 2;

/// Pure decision predicate combining [`should_catch_up`] with the
/// in-flight-task guard and the distinct catch-up cooldown, used by
/// `maybe_start_catch_up`.
fn should_start_catch_up(
    catch_up_in_flight: bool,
    stale: bool,
    has_pending: bool,
    stale_elapsed: Duration,
    debounce_window: Duration,
    last_completed_elapsed: Option<Duration>,
    cooldown: Duration,
) -> bool {
    if catch_up_in_flight {
        // A catch-up reindex is already running; don't double-fire.
        return false;
    }

    if !should_catch_up(stale, has_pending, stale_elapsed, debounce_window) {
        return false;
    }

    if let Some(elapsed) = last_completed_elapsed
        && elapsed < cooldown
    {
        // Throttle successive catch-up episodes independent of the
        // per-file debounce window, so sustained bursty activity (e.g.
        // rebase/checkout) doesn't trigger a brand-new full clear+rebuild
        // on every quiet gap.
        return false;
    }

    true
}

/// Caps the widening contention-WARN interval at 6x `base`. Expressed
/// relative to `base` rather than a minute literal so the unit tests can
/// drive the same logic with a millisecond base; at the sole production
/// base of 600s (`CONTENTION_WARN_BASE_INTERVAL`) this yields a 10m -> 20m
/// -> 40m -> hourly-thereafter schedule.
///
/// This deliberately mirrors `watchdog_backoff_cap`
/// (src/indexing/facade.rs:1900), the phase-2 reindex watchdog's identical
/// cap formula, so the two independent backoff schedules stay proportionate
/// without coupling `watcher/` to `indexing/` for a two-line formula (see
/// §CDNA.1: extraction is disproportionate at just two call sites).
fn contention_warn_backoff_cap(base: Duration) -> Duration {
    base.saturating_mul(6)
}

/// Widens the contention-WARN interval by `CONTENTION_WARN_BACKOFF_MULTIPLIER`
/// after each WARN, capped at [`contention_warn_backoff_cap`] relative to
/// `base`. A fixed point at the cap: `widen(cap, base) == cap`. Never resets
/// on its own -- only a fresh contention streak resets the interval back to
/// `base`.
///
/// For any non-zero `base`, this never returns zero (the cap is
/// `base.saturating_mul(6)`, also non-zero, and `min` of two non-zero
/// durations is non-zero). It *can* return zero if `base` itself is zero
/// (`contention_warn_backoff_cap(0) == 0`, so `min(current * 2, 0) == 0`).
/// The sole production caller always passes `CONTENTION_WARN_BASE_INTERVAL`
/// (600s), a fixed non-zero constant, so a zero `base` is unreachable in
/// practice; this is documented rather than enforced with a newtype or
/// constructor validation, since introducing either for a two-line helper
/// with one production call site would be disproportionate.
fn widen_contention_warn_interval(current: Duration, base: Duration) -> Duration {
    std::cmp::min(
        current.saturating_mul(CONTENTION_WARN_BACKOFF_MULTIPLIER),
        contention_warn_backoff_cap(base),
    )
}

/// Pure decision predicate for whether a contention rejection should log a
/// `tracing::warn!` line now.
///
/// Fires exactly when the consecutive-contention `streak` has passed
/// `threshold` (the same strict `>` gate `handle_catch_up_failure` already
/// applies) *and* either no WARN has been emitted yet in this streak
/// (`since_last_warn` is `None`, so the first past-threshold rejection still
/// WARNs immediately, as today) or at least `interval` has elapsed since the
/// last WARN (`>=`, matching the `elapsed >= window` convention already used
/// by [`should_catch_up`]).
fn should_log_contention_warning(
    streak: u32,
    threshold: u32,
    since_last_warn: Option<Duration>,
    interval: Duration,
) -> bool {
    streak > threshold && since_last_warn.is_none_or(|since| since >= interval)
}

/// Pure decision predicate for whether a successfully completed catch-up
/// reindex may clear staleness tracking.
///
/// Returns `false` (staleness must remain armed) when `last_overflow_at` is
/// strictly newer than `started_at`, meaning an overflow/rescan signal
/// arrived *after* the completed walk began and so may not be reflected in
/// its results.
fn should_clear_stale_after_success(
    last_overflow_at: Option<Instant>,
    started_at: Instant,
) -> bool {
    match last_overflow_at {
        Some(at) => at <= started_at,
        None => true,
    }
}

/// Builder for constructing a UnifiedWatcher.
pub struct UnifiedWatcherBuilder {
    handlers: Vec<Box<dyn WatchHandler>>,
    broadcaster: Option<Arc<NotificationBroadcaster>>,
    facade: Option<Arc<RwLock<IndexFacade>>>,
    document_store: Option<Arc<RwLock<DocumentStore>>>,
    chunking_config: ChunkingConfig,
    workspace_root: Option<PathBuf>,
    debounce_ms: u64,
    refresh_on_overflow: bool,
    startup_catch_up: bool,
    cancellation_token: CancellationToken,
}

impl UnifiedWatcherBuilder {
    /// Create a new builder with defaults.
    pub fn new() -> Self {
        Self {
            handlers: Vec::new(),
            broadcaster: None,
            facade: None,
            document_store: None,
            chunking_config: ChunkingConfig::default(),
            workspace_root: None,
            debounce_ms: 500,
            // Mirrors `FileWatchConfig::refresh_on_overflow`'s `default_true()`
            // (config/mod.rs), so a builder-constructed watcher without an
            // explicit `.refresh_on_overflow(...)` call behaves the same as
            // one built from default config.
            refresh_on_overflow: true,
            // Mirrors `FileWatchConfig::startup_catch_up`'s default of
            // `false`, so a builder-constructed watcher without an explicit
            // `.startup_catch_up(...)` call behaves the same as one built
            // from default config: startup catch-up is opt-in.
            startup_catch_up: false,
            // Unlinked by default: nothing holds a clone to cancel it, so
            // `watch()` never observes cancellation unless the caller wires
            // one in via `.cancellation_token(...)`.
            cancellation_token: CancellationToken::new(),
        }
    }

    /// Add a handler.
    pub fn handler(mut self, handler: impl WatchHandler + 'static) -> Self {
        self.handlers.push(Box::new(handler));
        self
    }

    /// Set the notification broadcaster.
    pub fn broadcaster(mut self, broadcaster: Arc<NotificationBroadcaster>) -> Self {
        self.broadcaster = Some(broadcaster);
        self
    }

    /// Set the facade (renamed from indexer).
    pub fn indexer(mut self, facade: Arc<RwLock<IndexFacade>>) -> Self {
        self.facade = Some(facade);
        self
    }

    /// Set the document store.
    pub fn document_store(mut self, store: Arc<RwLock<DocumentStore>>) -> Self {
        self.document_store = Some(store);
        self
    }

    /// Set the chunking config for documents.
    pub fn chunking_config(mut self, config: ChunkingConfig) -> Self {
        self.chunking_config = config;
        self
    }

    /// Set the workspace root.
    pub fn workspace_root(mut self, path: PathBuf) -> Self {
        self.workspace_root = Some(path);
        self
    }

    /// Set the debounce duration in milliseconds.
    pub fn debounce_ms(mut self, ms: u64) -> Self {
        self.debounce_ms = ms;
        self
    }

    /// Set whether to actively refresh the index when a backend
    /// overflow/rescan condition is detected.
    pub fn refresh_on_overflow(mut self, refresh: bool) -> Self {
        self.refresh_on_overflow = refresh;
        self
    }

    /// Set whether to arm a one-time catch-up reindex at watcher startup,
    /// to re-converge with changes made while no watcher process was
    /// running.
    pub fn startup_catch_up(mut self, enabled: bool) -> Self {
        self.startup_catch_up = enabled;
        self
    }

    /// Wire in a cooperative shutdown token: `watch()` returns cleanly (never
    /// mid-handler) once this token is cancelled. The token is polled only
    /// inside `watch()`'s own `select!`, strictly between loop iterations,
    /// never while a previous iteration's handler call is still awaiting a
    /// `spawn_blocking` closure that may hold the facade's write guard. Any
    /// in-flight catch-up reindex task is `abort()`ed (not joined) on
    /// cancellation, so `watch()` returns promptly without waiting on it --
    /// safe because staged generations mean an aborted build only orphans a
    /// half-built generation, reaped by GC on the next start, while the live
    /// served generation is untouched. This is what lets a caller `.await`
    /// the `watch()` task's `JoinHandle` after cancelling the token and be
    /// sure no `spawn_blocking` write-guard closure is still running --
    /// unlike wrapping `watch()` in an *external* `select!` against
    /// cancellation, which can drop `watch()` (and abandon a nested
    /// `spawn_blocking` mid-write on its own OS thread) at an arbitrary await
    /// point deep inside a handler.
    pub fn cancellation_token(mut self, token: CancellationToken) -> Self {
        self.cancellation_token = token;
        self
    }

    /// Build the UnifiedWatcher.
    pub fn build(self) -> Result<UnifiedWatcher, WatchError> {
        let broadcaster = self.broadcaster.ok_or_else(|| WatchError::InitFailed {
            reason: "Broadcaster is required".to_string(),
        })?;

        let facade = self.facade.ok_or_else(|| WatchError::InitFailed {
            reason: "Facade is required".to_string(),
        })?;

        let workspace_root = self
            .workspace_root
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        // Create channel for events
        let (tx, rx) = mpsc::unbounded_channel();

        // Create the notify watcher
        let watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            deliver_event(&tx, res);
        })?;

        Ok(UnifiedWatcher {
            handlers: self.handlers,
            registry: PathRegistry::new(),
            debouncer: Debouncer::new(self.debounce_ms),
            dir_debouncer: Debouncer::new(self.debounce_ms),
            event_rx: rx,
            _watcher: Box::new(watcher),
            broadcaster,
            facade,
            document_store: self.document_store,
            chunking_config: self.chunking_config,
            workspace_root,
            stale: false,
            stale_since: None,
            last_overflow_at: None,
            refresh_on_overflow: self.refresh_on_overflow,
            startup_catch_up: self.startup_catch_up,
            debounce_window: Duration::from_millis(self.debounce_ms),
            catch_up_task: None,
            catch_up_started_at: None,
            last_catch_up_completed: None,
            catch_up_attempts: 0,
            consecutive_contention: 0,
            contention_warn_last_at: None,
            contention_warn_interval: CONTENTION_WARN_BASE_INTERVAL,
            handler_roots: Vec::new(),
            batch_sync_roots: Vec::new(),
            #[cfg(test)]
            walk_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            cancellation_token: self.cancellation_token,
            journal: Vec::new(),
            served_generation: None,
            journal_overflowed: false,
            replaying: false,
            recursive_roots: cfg!(target_os = "macos"),
            native_roots: Vec::new(),
            admitted_dirs: BTreeSet::new(),
            recreation_ancestors: HashSet::new(),
        })
    }
}

impl Default for UnifiedWatcherBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Hands a notify event to the consumer from notify's callback thread.
/// The send must never park: registering a watch on FSEvents stops the
/// stream and spins until this callback returns, and the task doing the
/// registration is the channel's only drainer.
pub(crate) fn deliver_event(
    tx: &mpsc::UnboundedSender<notify::Result<Event>>,
    res: notify::Result<Event>,
) {
    // A closed receiver means the watcher task is gone; nothing is left
    // to deliver to.
    let _ = tx.send(res);
}

/// Another serve process holds the Tantivy index writer for this
/// workspace: its watcher indexes the change and this process
/// converges via hot-reload. Tantivy surfaces the contention as a
/// lockfile-acquire failure in the storage error chain; that text is
/// the only marker crossing the boxed layers.
fn is_writer_lock_contention(e: &crate::IndexError) -> bool {
    e.to_string().contains("Failed to acquire Lockfile")
}

/// One executed per-file watcher action, recorded by
/// [`UnifiedWatcher::record_replay`] so [`UnifiedWatcher::
/// replay_journal_for_new_generation`] can re-apply it against a newly
/// swapped-in generation whose build started before the action landed
/// (decision 6b).
#[derive(Debug, Clone)]
struct ReplayEntry {
    /// The path passed to the original `ReindexCode`/`RemoveCode`
    /// action, reused verbatim when reconstructing the action for replay.
    path: PathBuf,
    /// When this action was recorded (i.e. when it actually landed), used
    /// to decide whether it postdates the replayed-against generation's
    /// `COMPLETE.started_at`.
    at: SystemTime,
    kind: ReplayKind,
    /// Preserved from the original `ReindexCode { created, .. }` so replay
    /// re-emits the correct `FileCreated`/`FileReindexed` notification.
    /// Unused (always `false`) for `ReplayKind::Remove` entries.
    created: bool,
}

/// Which per-file action a [`ReplayEntry`] records.
#[derive(Debug, Clone)]
enum ReplayKind {
    /// Reconstructs to `WatchAction::ReindexCode`.
    Reindex,
    /// Reconstructs to `WatchAction::RemoveCode`.
    Remove,
}

/// Upper bound on [`UnifiedWatcher`]'s replay journal
/// (`UnifiedWatcher::journal`). A push that would exceed this clears the
/// journal and falls back to full catch-up instead of growing it
/// unboundedly across a very long uninterrupted watch session -- see
/// [`UnifiedWatcher::record_replay`].
const REPLAY_JOURNAL_CAP: usize = 10_000;

/// Outcome of the `spawn_blocking` body inside `execute_action`'s
/// `ReindexCode` arm, returned across the blocking-thread boundary so the
/// async continuation (which needs `&mut self` to broadcast and to journal
/// via `record_replay`) can act on it at a single point without duplicating
/// the `spawn_blocking` body itself.
enum ReindexActionOutcome {
    /// `index_file` produced a new/changed index entry.
    Indexed { path: PathBuf },
    /// `index_file` found the file unchanged (hash match).
    Cached { path: PathBuf },
    /// Another serve process holds the writer lock; hot-reload converges.
    Contention,
    /// A genuine indexing failure.
    Failed(crate::error::IndexError),
}

/// Pure decision predicate: whether a journal entry recorded at `entry_at`
/// postdates `generation_started_at` and therefore may not be reflected in
/// that generation's build, and so must be replayed against it.
///
/// Strict `>`: an entry recorded at exactly the generation's `started_at`
/// is treated as already covered by that build rather than replayed, since
/// `started_at` is itself the build's own cut point (a walk that began at
/// `started_at` is, by definition, not older than an action landing at
/// that same instant).
fn needs_replay(entry_at: SystemTime, generation_started_at: SystemTime) -> bool {
    entry_at > generation_started_at
}

fn render_roots(roots: &[PathBuf]) -> String {
    roots
        .iter()
        .map(|root| {
            crate::parsing::paths::render_absolute_path(root)
                .display()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::Flag;

    /// A real kernel IN_Q_OVERFLOW (or platform-equivalent rescan condition) is
    /// not unit-testable without a live filesystem watcher, so we synthesize
    /// the `notify::Event` directly with the rescan flag set and empty paths -
    /// this mirrors exactly what a backend-driven overflow event looks like.
    fn rescan_event() -> Event {
        Event::new(EventKind::Other).set_flag(Flag::Rescan)
    }

    #[test]
    fn rescan_event_reports_need_rescan_with_empty_paths() {
        let event = rescan_event();

        assert!(event.need_rescan());
        assert!(
            event.paths.is_empty(),
            "a rescan/overflow event carries no paths"
        );
    }

    // -- needs_replay -------------------------------------------

    #[test]
    fn needs_replay_when_entry_postdates_generation_start() {
        let start = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let entry_at = start + Duration::from_secs(1);
        assert!(needs_replay(entry_at, start));
    }

    #[test]
    fn needs_replay_false_when_entry_predates_generation_start() {
        let start = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let entry_at = start - Duration::from_secs(1);
        assert!(!needs_replay(entry_at, start));
    }

    /// An entry recorded at exactly `started_at` is treated as already
    /// covered by that build, not replayed -- the strict `>` boundary
    /// documented on `needs_replay`.
    #[test]
    fn needs_replay_false_at_exact_boundary() {
        let start = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        assert!(!needs_replay(start, start));
    }

    // -- record_replay / REPLAY_JOURNAL_CAP ------------------------------

    #[test]
    fn record_replay_appends_entries_preserving_created_flag() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);

        watcher.record_replay(PathBuf::from("a.rs"), ReplayKind::Reindex, true);
        watcher.record_replay(PathBuf::from("b.rs"), ReplayKind::Remove, false);

        assert_eq!(watcher.journal.len(), 2);
        assert_eq!(watcher.journal[0].path, PathBuf::from("a.rs"));
        assert!(watcher.journal[0].created);
        assert!(matches!(watcher.journal[0].kind, ReplayKind::Reindex));
        assert_eq!(watcher.journal[1].path, PathBuf::from("b.rs"));
        assert!(matches!(watcher.journal[1].kind, ReplayKind::Remove));
        assert!(!watcher.journal_overflowed);
    }

    /// A push that would exceed `REPLAY_JOURNAL_CAP` must not grow the
    /// journal: it clears it, sets `journal_overflowed`, and arms full
    /// catch-up via `mark_stale()` instead.
    #[test]
    fn record_replay_at_cap_clears_journal_and_arms_full_catch_up() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);

        // Fill the journal to exactly the cap via direct field access, so
        // this test exercises only the boundary push rather than paying
        // for `REPLAY_JOURNAL_CAP` real `record_replay` calls.
        watcher.journal = (0..REPLAY_JOURNAL_CAP)
            .map(|i| ReplayEntry {
                path: PathBuf::from(format!("f{i}.rs")),
                at: SystemTime::now(),
                kind: ReplayKind::Reindex,
                created: false,
            })
            .collect();
        assert!(!watcher.stale);

        watcher.record_replay(PathBuf::from("overflow.rs"), ReplayKind::Reindex, false);

        assert!(
            watcher.journal.is_empty(),
            "an at-cap push must clear the journal rather than grow it"
        );
        assert!(watcher.journal_overflowed);
        assert!(
            watcher.stale,
            "an at-cap push must arm full catch-up via mark_stale()"
        );
    }

    /// Build a minimal real `UnifiedWatcher` against a temp-dir-backed index
    /// using caller-supplied `Settings` (e.g. `indexing.ignore_patterns`), so
    /// `handle_event`/`process_pending_created_dirs` can be exercised
    /// directly instead of re-simulating their branching logic.
    /// `debounce_ms(0)` so `debouncer.take_ready()`/`dir_debouncer.take_ready()`
    /// return everything recorded without waiting out a real debounce window.
    fn test_watcher_with_settings(
        tempdir: &tempfile::TempDir,
        mut settings: crate::config::Settings,
    ) -> UnifiedWatcher {
        use crate::indexing::facade::IndexFacade;

        settings.index_path = tempdir.path().to_path_buf();
        settings.workspace_root = None;
        if settings.indexed_paths_cache.is_empty() {
            let root = tempdir
                .path()
                .canonicalize()
                .unwrap_or_else(|_| tempdir.path().to_path_buf());
            settings.indexed_paths_cache = vec![root];
        }
        let facade = IndexFacade::new(std::sync::Arc::new(settings))
            .expect("facade construction against a fresh temp dir must succeed");

        UnifiedWatcher::builder()
            .broadcaster(Arc::new(NotificationBroadcaster::new(16)))
            .indexer(Arc::new(RwLock::new(facade)))
            .workspace_root(tempdir.path().to_path_buf())
            .debounce_ms(0)
            .build()
            .expect("builder has all required fields")
    }

    /// Build a minimal real `UnifiedWatcher` against a temp-dir-backed index,
    /// so `handle_event` can be exercised directly instead of re-simulating
    /// its branching logic.
    fn test_watcher(tempdir: &tempfile::TempDir) -> UnifiedWatcher {
        use crate::config::Settings;

        test_watcher_with_settings(tempdir, Settings::default())
    }

    /// A directory created inside a registered handler root must be
    /// discovered and watched, and any files already inside it must be
    /// routed through the normal debounce path - exercised via
    /// `handle_event` followed by a `process_pending_created_dirs` drain
    /// (not `handle_event` alone), so the wiring from the event loop through
    /// the coalesced walk into the feature is itself under test.
    #[tokio::test]
    async fn created_directory_registers_watch_and_records_files() {
        use crate::config::Settings;
        use notify::event::CreateKind;

        let tempdir = tempfile::tempdir().unwrap();
        let root = tempdir.path().canonicalize().unwrap();
        let mut watcher = test_watcher_with_settings(&tempdir, Settings::default());
        watcher.handler_roots = vec![root.clone()];

        let newdir = root.join("newdir");
        std::fs::create_dir_all(&newdir).unwrap();
        std::fs::write(newdir.join("a.rs"), "fn a() {}").unwrap();

        let dirs_before = watcher.registry.dir_count();

        let mut event = Event::new(EventKind::Create(CreateKind::Folder));
        event.paths.push(newdir.clone());
        watcher.handle_event(event).await;

        // `handle_event` only records the scope into `dir_debouncer` now; the
        // walk that discovers `a.rs` and registers `newdir` for watching does
        // not run until the coalescing drain below.
        assert_eq!(
            watcher.registry.dir_count(),
            dirs_before,
            "handle_event must not walk synchronously; the walk is deferred to process_pending_created_dirs"
        );

        watcher.process_pending_created_dirs().await;

        assert!(
            watcher.registry.dir_count() > dirs_before,
            "the new directory must be registered for watching"
        );

        let ready = watcher.debouncer.take_ready();
        assert!(
            ready.iter().any(|p| p.ends_with("a.rs")),
            "the file already inside the created directory must be debounced for catch-up: {ready:?}"
        );
    }

    /// A subtree excluded by `ignore_patterns` must not be walked or watched
    /// when a directory is created under a registered handler root - checked
    /// at the watcher altitude (the live consumer of `discoverable_*`), not
    /// just at the facade.
    ///
    /// The drain (`process_pending_created_dirs`) is required here, not
    /// optional: without it, `dir_debouncer` still holds the scope and
    /// nothing has been walked yet, so both assertions below would be
    /// trivially true against an empty result regardless of whether ignore
    /// filtering works at all. `sibling.rs` (created alongside the ignored
    /// subtree, outside it) is the positive control proving the walk did
    /// run and did find real files - without it, an implementation that
    /// walked nothing at all would also pass.
    #[tokio::test]
    async fn created_directory_skips_ignored_subtree() {
        use crate::config::Settings;
        use notify::event::CreateKind;

        let tempdir = tempfile::tempdir().unwrap();
        let root = tempdir.path().canonicalize().unwrap();

        let mut settings = Settings {
            index_path: tempdir.path().to_path_buf(),
            workspace_root: None,
            ..Default::default()
        };
        settings.indexing.ignore_patterns = vec!["ignored/".into()];
        settings.indexed_paths_cache = vec![root.clone()];
        let mut watcher = test_watcher_with_settings(&tempdir, settings);
        watcher.handler_roots = vec![root.clone()];

        let newdir = root.join("newdir");
        let ignored_dir = newdir.join("ignored");
        std::fs::create_dir_all(&ignored_dir).unwrap();
        std::fs::write(ignored_dir.join("b.rs"), "fn b() {}").unwrap();
        std::fs::write(newdir.join("sibling.rs"), "fn sibling() {}").unwrap();

        let mut event = Event::new(EventKind::Create(CreateKind::Folder));
        event.paths.push(newdir.clone());
        watcher.handle_event(event).await;

        watcher.process_pending_created_dirs().await;

        let ready = watcher.debouncer.take_ready();
        assert!(
            ready.iter().any(|p| p.ends_with("sibling.rs")),
            "a file outside the ignored subtree must still be debounced (positive \
             control proving the walk actually ran): {ready:?}"
        );
        assert!(
            !ready.iter().any(|p| p.ends_with("b.rs")),
            "a file under an ignored subtree must not be debounced: {ready:?}"
        );
        assert!(
            !watcher.registry.watch_dirs().contains(&ignored_dir),
            "an ignored subtree must not be watch-registered"
        );
    }

    /// A directory event outside every registered handler root must be
    /// ignored entirely, preserving the upstream early-return guard.
    ///
    /// The handler-roots gate now runs at record time (inside `handle_event`,
    /// before anything is coalesced into `dir_debouncer`), not at walk time -
    /// so this asserts `dir_debouncer.has_pending()` is false straight after
    /// `handle_event`, before any drain. That is the one assertion that would
    /// catch a regression where the gate got moved/dropped and the path
    /// silently slipped into `dir_debouncer` anyway, only to be filtered out
    /// later by coincidence (e.g. `discoverable_scope_root` returning `None`
    /// for a path outside `indexed_paths_cache`) rather than by the gate
    /// actually working. The drain is still run afterward so the
    /// post-drain assertions exercise the same real path production code
    /// takes, rather than only inspecting pre-drain state.
    #[tokio::test]
    async fn created_directory_outside_handler_roots_is_ignored() {
        use notify::event::CreateKind;

        let tempdir = tempfile::tempdir().unwrap();
        let root = tempdir.path().canonicalize().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.handler_roots = Vec::new();

        let newdir = root.join("newdir");
        std::fs::create_dir_all(&newdir).unwrap();
        std::fs::write(newdir.join("a.rs"), "fn a() {}").unwrap();

        let dirs_before = watcher.registry.dir_count();

        let mut event = Event::new(EventKind::Create(CreateKind::Folder));
        event.paths.push(newdir.clone());
        watcher.handle_event(event).await;

        assert!(
            !watcher.dir_debouncer.has_pending(),
            "a path outside every handler root must never enter dir_debouncer at all"
        );

        watcher.process_pending_created_dirs().await;

        assert_eq!(
            watcher.registry.dir_count(),
            dirs_before,
            "no directory outside handler_roots may be registered for watching"
        );
        assert!(
            watcher.debouncer.take_ready().is_empty(),
            "no file outside handler_roots may be debounced"
        );
    }

    // -- prune_nested_scopes -------------------------------------------
    //
    // These target the degenerate cases a naive "is `a` a prefix of `b`"
    // implementation gets wrong: self-elimination via `starts_with` always
    // being true for a path against itself, string-prefix vs. component-wise
    // containment, duplicate survival, and order-independence of the result.

    /// A path always `starts_with` itself; the function must special-case
    /// that away, or every single-element (and every otherwise-unrelated)
    /// list would collapse to nothing.
    #[test]
    fn prune_nested_scopes_self_starts_with_is_not_self_elimination() {
        let scopes = vec![PathBuf::from("/a")];
        assert_eq!(prune_nested_scopes(&scopes), vec![PathBuf::from("/a")]);
    }

    /// Duplicate scopes are ties, not ancestor/descendant pairs (neither
    /// occurrence is a *strict* descendant of the other), so both must
    /// survive rather than annihilating each other.
    #[test]
    fn prune_nested_scopes_preserves_duplicates() {
        let scopes = vec![PathBuf::from("/a"), PathBuf::from("/a")];
        assert_eq!(prune_nested_scopes(&scopes), scopes);
    }

    /// `/ab` is not a descendant of `/a` despite sharing a string prefix -
    /// containment must be component-wise (`Path::starts_with`), not a raw
    /// string `starts_with`. Both must be kept.
    #[test]
    fn prune_nested_scopes_keeps_component_wise_siblings_not_string_prefix() {
        let scopes = vec![PathBuf::from("/a"), PathBuf::from("/ab")];
        let mut pruned = prune_nested_scopes(&scopes);
        pruned.sort();
        assert_eq!(pruned, vec![PathBuf::from("/a"), PathBuf::from("/ab")]);
    }

    /// A genuine ancestor/descendant pair prunes to the ancestor regardless
    /// of which order the two scopes were recorded in.
    #[test]
    fn prune_nested_scopes_prunes_descendant_regardless_of_input_order() {
        let child_first = vec![PathBuf::from("/a/b"), PathBuf::from("/a")];
        let parent_first = vec![PathBuf::from("/a"), PathBuf::from("/a/b")];

        assert_eq!(prune_nested_scopes(&child_first), vec![PathBuf::from("/a")]);
        assert_eq!(
            prune_nested_scopes(&parent_first),
            vec![PathBuf::from("/a")]
        );
    }

    #[test]
    fn prune_nested_scopes_empty_input_returns_empty() {
        assert!(prune_nested_scopes(&[]).is_empty());
    }

    /// A three-level chain collapses to just its root ancestor, in any
    /// recording order - the case the issue names explicitly (`a/b/c/d`
    /// recorded as separate events).
    #[test]
    fn prune_nested_scopes_collapses_three_level_chain() {
        let root_to_leaf = vec![
            PathBuf::from("/a"),
            PathBuf::from("/a/b"),
            PathBuf::from("/a/b/c"),
        ];
        let leaf_to_root = vec![
            PathBuf::from("/a/b/c"),
            PathBuf::from("/a/b"),
            PathBuf::from("/a"),
        ];

        assert_eq!(
            prune_nested_scopes(&root_to_leaf),
            vec![PathBuf::from("/a")]
        );
        assert_eq!(
            prune_nested_scopes(&leaf_to_root),
            vec![PathBuf::from("/a")]
        );
    }

    // -- coalescing behavior --------------------------------------------
    //
    // These are the point of the change: a burst of created-directory events
    // must settle into ONE walk per owning root, not one walk per event.
    // `UnifiedWatcher::walk_count` (a `#[cfg(test)]`-only counter incremented
    // once per `discoverable_entries_for` call on the drain path) makes that
    // walk count directly assertable, rather than only inferring "one walk"
    // from side effects a per-scope-walk regression could still satisfy.
    // Each test also proves the *batching* itself: nothing is walked until
    // the drain runs (via `process_pending_created_dirs`, called exactly
    // once), and that single drain call is sufficient to discover every
    // sibling/descendant and every file inside them.

    /// The dominant case: several sibling directories created under one
    /// root in a single burst, each holding a file. A nesting-only fix
    /// (one that only collapsed ancestor/descendant chains) would still
    /// walk once per sibling here, since none is nested inside another -
    /// this is the case that specifically requires grouping-by-root, not
    /// just `prune_nested_scopes`.
    #[tokio::test]
    async fn created_directory_burst_of_siblings_coalesces_into_one_drain() {
        use crate::config::Settings;
        use notify::event::CreateKind;

        let tempdir = tempfile::tempdir().unwrap();
        let root = tempdir.path().canonicalize().unwrap();
        let mut watcher = test_watcher_with_settings(&tempdir, Settings::default());
        watcher.handler_roots = vec![root.clone()];

        let mut siblings = Vec::new();
        for i in 0..5 {
            let dir = root.join(format!("sibling{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("f.rs"), "fn f() {}").unwrap();
            siblings.push(dir);
        }

        let dirs_before = watcher.registry.dir_count();

        for dir in &siblings {
            let mut event = Event::new(EventKind::Create(CreateKind::Folder));
            event.paths.push(dir.clone());
            watcher.handle_event(event).await;
        }

        // Nothing has been walked yet: five events recorded, zero walks run.
        assert_eq!(
            watcher.registry.dir_count(),
            dirs_before,
            "handle_event must only coalesce into dir_debouncer, never walk synchronously"
        );

        watcher.process_pending_created_dirs().await;

        assert_eq!(
            watcher.walk_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "five sibling scopes under one root must produce exactly one walk"
        );
        for dir in &siblings {
            assert!(
                watcher.registry.watch_dirs().contains(dir),
                "sibling directory {dir:?} must be watched after a single drain"
            );
        }
        let ready = watcher.debouncer.take_ready();
        for dir in &siblings {
            assert!(
                ready
                    .iter()
                    .any(|p| p.starts_with(dir) && p.ends_with("f.rs")),
                "file inside sibling {dir:?} must be debounced after a single drain: {ready:?}"
            );
        }
    }

    /// The case the issue names explicitly: a nested chain `a/b/c/d`
    /// recorded as four separate created-directory events (as a recursive
    /// mkdir -p or an extraction would generate). After one drain, the
    /// whole chain must be watched and every file throughout it picked up -
    /// this is what `prune_nested_scopes` collapsing the chain to its root
    /// is for, exercised here at the watcher altitude rather than as a bare
    /// unit test of the pruning function alone.
    #[tokio::test]
    async fn created_directory_nested_chain_coalesces_into_one_drain() {
        use crate::config::Settings;
        use notify::event::CreateKind;

        let tempdir = tempfile::tempdir().unwrap();
        let root = tempdir.path().canonicalize().unwrap();
        let mut watcher = test_watcher_with_settings(&tempdir, Settings::default());
        watcher.handler_roots = vec![root.clone()];

        let a = root.join("a");
        let b = a.join("b");
        let c = b.join("c");
        let d = c.join("d");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(a.join("fa.rs"), "fn fa() {}").unwrap();
        std::fs::write(b.join("fb.rs"), "fn fb() {}").unwrap();
        std::fs::write(c.join("fc.rs"), "fn fc() {}").unwrap();
        std::fs::write(d.join("fd.rs"), "fn fd() {}").unwrap();

        let dirs_before = watcher.registry.dir_count();

        for dir in [&a, &b, &c, &d] {
            let mut event = Event::new(EventKind::Create(CreateKind::Folder));
            event.paths.push(dir.clone());
            watcher.handle_event(event).await;
        }

        assert_eq!(
            watcher.registry.dir_count(),
            dirs_before,
            "handle_event must only coalesce into dir_debouncer, never walk synchronously"
        );

        watcher.process_pending_created_dirs().await;

        assert_eq!(
            watcher.walk_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a nested chain under one root must collapse to exactly one walk"
        );
        for dir in [&a, &b, &c, &d] {
            assert!(
                watcher.registry.watch_dirs().contains(dir),
                "{dir:?} must be watched after a single drain of the whole chain"
            );
        }
        let ready = watcher.debouncer.take_ready();
        for name in ["fa.rs", "fb.rs", "fc.rs", "fd.rs"] {
            assert!(
                ready.iter().any(|p| p.ends_with(name)),
                "{name} must be debounced after a single drain: {ready:?}"
            );
        }
    }

    /// A burst that spans multiple scopes but all resolving to the same
    /// owning indexed root must still group into a single walk for that
    /// root - checked here via two disjoint (non-nested, non-sibling-named)
    /// subtrees under the same root, so `scopes_by_root` grouping is
    /// exercised independent of `prune_nested_scopes`.
    #[tokio::test]
    async fn created_directory_burst_spanning_same_root_groups_into_one_walk() {
        use crate::config::Settings;
        use notify::event::CreateKind;

        let tempdir = tempfile::tempdir().unwrap();
        let root = tempdir.path().canonicalize().unwrap();
        let mut watcher = test_watcher_with_settings(&tempdir, Settings::default());
        watcher.handler_roots = vec![root.clone()];

        let left = root.join("left/deep/path");
        let right = root.join("right/other/path");
        std::fs::create_dir_all(&left).unwrap();
        std::fs::create_dir_all(&right).unwrap();
        std::fs::write(left.join("left.rs"), "fn left() {}").unwrap();
        std::fs::write(right.join("right.rs"), "fn right() {}").unwrap();

        for dir in [&left, &right] {
            let mut event = Event::new(EventKind::Create(CreateKind::Folder));
            event.paths.push(dir.clone());
            watcher.handle_event(event).await;
        }

        watcher.process_pending_created_dirs().await;

        assert_eq!(
            watcher.walk_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "two disjoint scopes under the same root must group into one walk"
        );
        let ready = watcher.debouncer.take_ready();
        assert!(
            ready.iter().any(|p| p.ends_with("left.rs")),
            "file under the first scope must be debounced: {ready:?}"
        );
        assert!(
            ready.iter().any(|p| p.ends_with("right.rs")),
            "file under the second scope must be debounced: {ready:?}"
        );
    }

    #[tokio::test]
    async fn rescan_with_refresh_on_overflow_marks_stale() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.refresh_on_overflow = true;

        assert!(!watcher.stale);
        assert!(watcher.stale_since.is_none());

        let event = rescan_event();
        assert!(event.paths.is_empty());
        watcher.handle_event(event).await;

        assert!(watcher.stale, "rescan event must flip stale to true");
        assert!(
            watcher.stale_since.is_some(),
            "rescan event must record stale_since"
        );
    }

    #[tokio::test]
    async fn rescan_without_refresh_on_overflow_leaves_stale_unset() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.refresh_on_overflow = false;

        let event = rescan_event();
        watcher.handle_event(event).await;

        assert!(
            !watcher.stale,
            "stale must stay false when refresh_on_overflow is disabled"
        );
        assert!(watcher.stale_since.is_none());
    }

    // -- catch-up re-arming under recursive watch roots -------------------

    /// A watcher with the recursive topology forced on, so these cases run on
    /// every platform. Only the root and `src` are admitted: `.codanna` and
    /// `target` sit under the root but are not part of the watch set.
    fn recursive_watcher(tempdir: &tempfile::TempDir) -> (UnifiedWatcher, PathBuf) {
        let root = tempdir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".codanna/index/gen")).unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();

        let mut watcher = test_watcher(tempdir);
        watcher.refresh_on_overflow = true;
        watcher.recursive_roots = true;
        watcher.admitted_dirs.insert(root.clone());
        watcher.admitted_dirs.insert(root.join("src"));
        (watcher, root)
    }

    fn modify_event(path: PathBuf) -> Event {
        Event::new(EventKind::Modify(notify::event::ModifyKind::Any)).add_path(path)
    }

    /// Arm a stale episode, deliver `event` while a catch-up walk is in
    /// flight, then complete that walk.
    async fn finish_catch_up_after(watcher: &mut UnifiedWatcher, event: Event) {
        watcher.mark_stale();
        let started_at = Instant::now();
        tokio::time::sleep(Duration::from_millis(5)).await;
        watcher.handle_event(event).await;
        watcher.handle_catch_up_success(dummy_outcome(), started_at);
    }

    #[tokio::test]
    async fn test_catch_up_clears_stale_after_its_own_index_writes() {
        let tempdir = tempfile::tempdir().unwrap();
        let (mut watcher, root) = recursive_watcher(&tempdir);

        let own_write = modify_event(root.join(".codanna/index/gen/x"));
        finish_catch_up_after(&mut watcher, own_write).await;

        assert!(!watcher.stale, "a catch-up must not re-arm itself");
    }

    #[tokio::test]
    async fn test_catch_up_clears_stale_after_an_ordinary_source_edit() {
        let tempdir = tempfile::tempdir().unwrap();
        let (mut watcher, root) = recursive_watcher(&tempdir);

        let edit = modify_event(root.join("src/a.rs"));
        std::fs::write(root.join("src/a.rs"), "fn a() {}").unwrap();
        finish_catch_up_after(&mut watcher, edit).await;

        assert!(!watcher.stale, "an ordinary edit is not an overflow");
    }

    #[tokio::test]
    async fn test_catch_up_stays_stale_after_a_rescan_during_the_walk() {
        let tempdir = tempfile::tempdir().unwrap();
        let (mut watcher, _root) = recursive_watcher(&tempdir);

        finish_catch_up_after(&mut watcher, rescan_event()).await;

        assert!(watcher.stale, "a real overflow mid-walk needs another run");
    }

    #[tokio::test]
    async fn test_rescan_outside_the_watch_set_does_not_mark_stale() {
        let tempdir = tempfile::tempdir().unwrap();
        let (mut watcher, root) = recursive_watcher(&tempdir);

        for relative in [".codanna", ".codanna/index/gen", "target"] {
            watcher
                .handle_event(rescan_event().add_path(root.join(relative)))
                .await;

            assert!(!watcher.stale, "rescan of {relative} must be ignored");
        }
    }

    #[tokio::test]
    async fn test_rescan_of_an_unadmitted_source_directory_is_discovered() {
        let tempdir = tempfile::tempdir().unwrap();
        let (mut watcher, root) = recursive_watcher(&tempdir);
        watcher.handler_roots = vec![root.clone()];
        std::fs::create_dir_all(root.join("lib/deep")).unwrap();
        std::fs::write(root.join("lib/deep/a.rs"), "fn a() {}").unwrap();

        watcher
            .handle_event(rescan_event().add_path(root.join("lib/deep")))
            .await;
        watcher.process_pending_created_dirs().await;

        assert!(watcher.admitted_dirs.contains(&root.join("lib/deep")));
        assert!(watcher.debouncer.has_pending(), "its file must be queued");
    }

    #[tokio::test]
    async fn test_unlanded_change_keeps_the_index_stale_only_during_a_catch_up() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);

        watcher.note_unlanded_change();
        assert!(!watcher.stale);

        watcher.catch_up_task = Some(tokio::spawn(async { Ok(dummy_outcome()) }));
        watcher.note_unlanded_change();
        assert!(watcher.stale);
    }

    #[tokio::test]
    async fn test_rescan_covering_admitted_directories_marks_stale() {
        let tempdir = tempfile::tempdir().unwrap();
        let (mut watcher, root) = recursive_watcher(&tempdir);
        let ancestor = root.parent().unwrap().to_path_buf();

        for path in [root.clone(), ancestor, root.join("src")] {
            watcher.stale = false;

            watcher
                .handle_event(rescan_event().add_path(path.clone()))
                .await;

            assert!(watcher.stale, "rescan of {} must count", path.display());
        }
    }

    #[tokio::test]
    async fn test_path_bearing_rescan_marks_stale_without_recursive_roots() {
        let tempdir = tempfile::TempDir::new().unwrap();
        let (mut watcher, root) = recursive_watcher(&tempdir);
        watcher.recursive_roots = false;

        watcher
            .handle_event(rescan_event().add_path(root.join("target")))
            .await;

        assert!(
            watcher.stale,
            "per-directory watching only reports watched paths, so any rescan counts"
        );
    }

    #[tokio::test]
    async fn test_rescan_of_the_settings_directory_does_not_mark_stale() {
        let tempdir = tempfile::TempDir::new().unwrap();
        let (mut watcher, root) = recursive_watcher(&tempdir);
        let settings_dir = root.join(crate::init::local_dir_name());
        std::fs::create_dir_all(settings_dir.join("below")).unwrap();
        watcher.admitted_dirs.insert(settings_dir.clone());

        watcher
            .handle_event(rescan_event().add_path(settings_dir.clone()))
            .await;

        assert!(
            !watcher.stale,
            "the settings directory alone holds no indexed content"
        );

        watcher.admitted_dirs.insert(settings_dir.join("below"));
        watcher
            .handle_event(rescan_event().add_path(settings_dir))
            .await;

        assert!(watcher.stale, "an admitted directory below it still counts");
    }

    /// `arm_startup_catch_up` takes `&mut self`, so unlike `watch()` (which
    /// consumes `self`) it is directly callable from the module's own tests
    /// -- the same direct-state shape already used by
    /// `rescan_with_refresh_on_overflow_marks_stale` /
    /// `rescan_without_refresh_on_overflow_leaves_stale_unset` above. This
    /// covers only "does arming mark stale", not "is arming wired into
    /// `watch()`"; that second property is covered by the e2e positive
    /// `startup_catch_up_indexes_files_added_while_watcher_was_down` below.
    #[tokio::test]
    async fn arm_startup_catch_up_marks_stale_when_enabled() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.startup_catch_up = true;

        assert!(!watcher.stale);
        assert!(watcher.stale_since.is_none());

        watcher.arm_startup_catch_up();

        assert!(watcher.stale, "startup_catch_up=true must mark stale");
        assert!(
            watcher.stale_since.is_some(),
            "startup_catch_up=true must record stale_since"
        );
    }

    /// `refresh_on_overflow` is deliberately set to `true` here (the
    /// OR-gate trap): `startup_catch_up` and `refresh_on_overflow` are two
    /// independent triggers for the same machinery, so a stray
    /// `self.refresh_on_overflow || self.startup_catch_up` (or any other
    /// accidental OR) in `arm_startup_catch_up` would arm here even though
    /// `startup_catch_up` itself is `false`.
    #[tokio::test]
    async fn arm_startup_catch_up_is_noop_when_disabled() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.startup_catch_up = false;
        watcher.refresh_on_overflow = true;

        watcher.arm_startup_catch_up();

        assert!(
            !watcher.stale,
            "startup_catch_up=false must not mark stale even with refresh_on_overflow=true; \
             an OR-gate on `refresh_on_overflow` would arm here."
        );
        assert!(
            watcher.stale_since.is_none(),
            "startup_catch_up=false must not record stale_since even with refresh_on_overflow=true; \
             an OR-gate on `refresh_on_overflow` would arm here."
        );
    }

    #[test]
    fn builder_defaults_startup_catch_up_off() {
        let tempdir = tempfile::tempdir().unwrap();
        let watcher = test_watcher(&tempdir);

        assert!(
            !watcher.startup_catch_up,
            "startup_catch_up must default to false without an explicit \
             `.startup_catch_up(true)` builder call"
        );
    }

    #[tokio::test]
    async fn ordinary_event_while_stale_bumps_stale_clock() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.refresh_on_overflow = true;

        // Enter the stale episode via a rescan/overflow signal.
        watcher.handle_event(rescan_event()).await;
        let first = watcher.stale_since.expect("rescan must set stale_since");

        // A later ordinary (non-rescan) signal must restart the quiet-window
        // clock so catch-up does not fire while activity is still arriving.
        tokio::time::sleep(Duration::from_millis(5)).await;
        let mut modify = Event::new(EventKind::Modify(notify::event::ModifyKind::Any));
        modify.paths.push(tempdir.path().join("some_file.rs"));
        watcher.handle_event(modify).await;

        let second = watcher.stale_since.expect("must still be stale");
        assert!(
            second > first,
            "an ordinary signal received while stale must advance stale_since"
        );
        assert!(watcher.stale, "an ordinary signal must not clear stale");
    }

    #[tokio::test]
    async fn ordinary_event_while_not_stale_does_not_set_stale() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.refresh_on_overflow = true;

        let mut modify = Event::new(EventKind::Modify(notify::event::ModifyKind::Any));
        modify.paths.push(tempdir.path().join("some_file.rs"));
        watcher.handle_event(modify).await;

        assert!(
            !watcher.stale && watcher.stale_since.is_none(),
            "a non-rescan signal must not start a stale episode"
        );
    }

    #[test]
    fn should_catch_up_fires_once_when_stale_unpending_and_window_elapsed() {
        let window = Duration::from_millis(500);

        assert!(
            should_catch_up(true, false, Duration::from_millis(600), window),
            "stale + no pending + elapsed >= window must fire"
        );

        // Caller clears `stale` after firing; a second call with stale=false
        // must not fire again for the same episode.
        assert!(
            !should_catch_up(false, false, Duration::from_millis(600), window),
            "cleared stale must not re-fire"
        );
    }

    #[test]
    fn should_catch_up_does_not_fire_while_debouncer_has_pending() {
        let window = Duration::from_millis(500);

        assert!(!should_catch_up(
            true,
            true,
            Duration::from_millis(600),
            window
        ));
    }

    #[test]
    fn should_catch_up_does_not_fire_before_window_elapses() {
        let window = Duration::from_millis(500);

        assert!(!should_catch_up(
            true,
            false,
            Duration::from_millis(100),
            window
        ));
    }

    #[test]
    fn should_catch_up_does_not_refire_on_repeated_ticks_after_one_fire() {
        let window = Duration::from_millis(500);

        // First tick: fires.
        assert!(should_catch_up(
            true,
            false,
            Duration::from_millis(500),
            window
        ));

        // Caller clears stale/stale_since on fire. Subsequent ticks, even
        // with a large elapsed value (as if stale_since were never reset),
        // must not re-fire once stale is false.
        for elapsed_ms in [500, 1000, 5000] {
            assert!(!should_catch_up(
                false,
                false,
                Duration::from_millis(elapsed_ms),
                window
            ));
        }
    }

    // ── should_start_catch_up: in-flight guard + cooldown ──────────────────

    #[test]
    fn should_start_catch_up_refuses_double_spawn_while_in_flight() {
        let window = Duration::from_millis(500);

        assert!(
            !should_start_catch_up(
                true, // catch-up already in flight
                true,
                false,
                Duration::from_millis(600),
                window,
                None,
                CATCH_UP_COOLDOWN,
            ),
            "must not start a second catch-up while one is already running"
        );
    }

    #[test]
    fn should_start_catch_up_suppresses_immediate_refire_within_cooldown() {
        let window = Duration::from_millis(500);

        assert!(
            !should_start_catch_up(
                false,
                true,
                false,
                Duration::from_millis(600),
                window,
                Some(Duration::from_millis(100)), // just completed, well under cooldown
                CATCH_UP_COOLDOWN,
            ),
            "a completion inside the cooldown window must suppress an immediate re-fire"
        );
    }

    #[test]
    fn should_start_catch_up_fires_after_cooldown_elapses() {
        let window = Duration::from_millis(500);

        assert!(should_start_catch_up(
            false,
            true,
            false,
            Duration::from_millis(600),
            window,
            Some(CATCH_UP_COOLDOWN + Duration::from_millis(1)),
            CATCH_UP_COOLDOWN,
        ));
    }

    #[test]
    fn should_start_catch_up_fires_when_never_completed_before() {
        let window = Duration::from_millis(500);

        assert!(should_start_catch_up(
            false,
            true,
            false,
            Duration::from_millis(600),
            window,
            None, // no prior catch-up completion recorded
            CATCH_UP_COOLDOWN,
        ));
    }

    /// `maybe_start_catch_up` is production's only caller of
    /// `should_start_catch_up`, and composes the `has_pending` argument from
    /// *both* debouncers (`self.debouncer.has_pending() ||
    /// self.dir_debouncer.has_pending()`). The pure `should_start_catch_up_*`
    /// tests above exercise the predicate with `has_pending` passed in
    /// directly, so they cannot catch a regression that drops the
    /// `dir_debouncer` half of that composition. This exercises the
    /// composition itself: a created-directory scope is still debouncing
    /// (recorded, not yet drained) while the plain file `debouncer` is
    /// empty, staleness is armed and past the quiet window, yet
    /// `maybe_start_catch_up` must not spawn a catch-up task.
    #[tokio::test]
    async fn maybe_start_catch_up_defers_while_dir_debouncer_has_pending() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);

        watcher
            .dir_debouncer
            .record(tempdir.path().join("still-settling"));
        assert!(!watcher.debouncer.has_pending());
        assert!(watcher.dir_debouncer.has_pending());

        watcher.stale = true;
        watcher.stale_since =
            Some(Instant::now() - watcher.debounce_window - Duration::from_millis(50));

        watcher.maybe_start_catch_up();

        assert!(
            watcher.catch_up_task.is_none(),
            "a created-directory scope still debouncing must defer catch-up, \
             the same race `self.dir_debouncer.has_pending()` exists to prevent"
        );
    }

    // ── should_clear_stale_after_success: the overflow-during-walk race ────

    #[test]
    fn should_clear_stale_after_success_when_no_stale_since_recorded() {
        let started_at = Instant::now();
        assert!(should_clear_stale_after_success(None, started_at));
    }

    #[test]
    fn should_clear_stale_after_success_when_signal_predates_task_start() {
        let started_at = Instant::now();
        let earlier = started_at - Duration::from_millis(10);
        assert!(should_clear_stale_after_success(Some(earlier), started_at));
    }

    #[test]
    fn should_not_clear_stale_after_success_when_signal_arrived_during_walk() {
        // Reproduces the race: overflow #2 arrives (bumping `stale_since`)
        // while a catch-up task spawned for overflow #1 is still running.
        // The completed walk (started before #2 arrived) must not be
        // allowed to clear staleness out from under the newer signal.
        let started_at = Instant::now();
        let later = started_at + Duration::from_millis(10);
        assert!(!should_clear_stale_after_success(Some(later), started_at));
    }

    // ── contention-WARN backoff: contention_warn_backoff_cap /
    //    widen_contention_warn_interval / should_log_contention_warning ────

    #[test]
    fn contention_warn_backoff_cap_is_six_times_base() {
        let base = Duration::from_millis(10);
        assert_eq!(contention_warn_backoff_cap(base), Duration::from_millis(60));
    }

    #[test]
    fn widen_contention_warn_interval_doubles_then_caps() {
        let base = Duration::from_millis(10);
        let cap = contention_warn_backoff_cap(base);

        let widened_once = widen_contention_warn_interval(base, base);
        assert_eq!(widened_once, Duration::from_millis(20), "base -> 2x base");

        let widened_twice = widen_contention_warn_interval(widened_once, base);
        assert_eq!(widened_twice, Duration::from_millis(40), "2x -> 4x base");

        let widened_thrice = widen_contention_warn_interval(widened_twice, base);
        assert_eq!(
            widened_thrice, cap,
            "4x -> 8x base would exceed the cap, so it clamps to the cap"
        );

        let widened_again = widen_contention_warn_interval(widened_thrice, base);
        assert_eq!(
            widened_again, cap,
            "widening a value already at the cap must stay fixed at the cap, \
             never growing unbounded and never resetting on its own"
        );
    }

    #[test]
    fn should_log_contention_warning_respects_existing_threshold_semantics() {
        let threshold = CONSECUTIVE_CONTENTION_WARN_THRESHOLD;
        let interval = CONTENTION_WARN_BASE_INTERVAL;

        assert!(
            !should_log_contention_warning(threshold, threshold, None, interval),
            "streak == threshold must not fire, matching the existing strict `>` gate"
        );
        assert!(
            should_log_contention_warning(threshold + 1, threshold, None, interval),
            "the first rejection past threshold must WARN immediately, as today, \
             even with no prior WARN recorded in this streak"
        );
    }

    #[test]
    fn should_log_contention_warning_suppresses_inside_interval() {
        let threshold = CONSECUTIVE_CONTENTION_WARN_THRESHOLD;
        let interval = CONTENTION_WARN_BASE_INTERVAL;
        let since_last_warn = interval - Duration::from_millis(1);

        assert!(!should_log_contention_warning(
            threshold + 1,
            threshold,
            Some(since_last_warn),
            interval,
        ));
    }

    #[test]
    fn should_log_contention_warning_fires_at_interval_boundary() {
        let threshold = CONSECUTIVE_CONTENTION_WARN_THRESHOLD;
        let interval = CONTENTION_WARN_BASE_INTERVAL;

        assert!(should_log_contention_warning(
            threshold + 1,
            threshold,
            Some(interval),
            interval,
        ));
    }

    // ── handle_catch_up_success / handle_catch_up_failure state machine ────

    fn dummy_outcome() -> ReindexOutcome {
        ReindexOutcome {
            reindexed: 1,
            symbol_count: 1,
            indexed_dirs: Vec::new(),
            files_failed: 0,
            paths_failed: 0,
        }
    }

    #[tokio::test]
    async fn handle_catch_up_success_clears_stale_when_no_newer_signal() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);

        let started_at = Instant::now();
        watcher.stale = true;
        watcher.stale_since = Some(started_at);
        watcher.catch_up_attempts = 3;

        watcher.handle_catch_up_success(dummy_outcome(), started_at);

        assert!(
            !watcher.stale,
            "success with no newer signal must clear stale"
        );
        assert!(watcher.stale_since.is_none());
        assert_eq!(watcher.catch_up_attempts, 0);
    }

    #[tokio::test]
    async fn handle_catch_up_success_keeps_stale_when_newer_signal_arrived_mid_walk() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);

        let started_at = Instant::now();
        // Simulate overflow #2 bumping stale_since after the task started.
        let newer_signal = started_at + Duration::from_millis(10);
        watcher.stale = true;
        watcher.stale_since = Some(newer_signal);
        watcher.last_overflow_at = Some(newer_signal);

        watcher.handle_catch_up_success(dummy_outcome(), started_at);

        assert!(
            watcher.stale,
            "a signal that arrived during the walk must keep the index marked stale"
        );
        assert_eq!(
            watcher.stale_since,
            Some(newer_signal),
            "the newer stale_since must be preserved so the quiet window re-measures from it"
        );
    }

    #[tokio::test]
    async fn test_handle_catch_up_success_clears_stale_when_only_stale_since_is_newer() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);

        let started_at = Instant::now();
        watcher.stale = true;
        watcher.stale_since = Some(started_at + Duration::from_millis(10));
        watcher.last_overflow_at = Some(started_at);

        watcher.handle_catch_up_success(dummy_outcome(), started_at);

        assert!(
            !watcher.stale,
            "an ordinary signal during the walk must not keep the index stale"
        );
        assert!(watcher.stale_since.is_none());
        assert!(watcher.last_overflow_at.is_none());
    }

    #[tokio::test]
    async fn handle_catch_up_failure_rearms_stale_below_max_attempts() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.catch_up_attempts = MAX_CATCH_UP_ATTEMPTS - 2;
        watcher.stale = false;
        watcher.stale_since = None;

        watcher.handle_catch_up_failure(CatchUpFailure::JoinFailed("boom".to_string()));

        assert_eq!(watcher.catch_up_attempts, MAX_CATCH_UP_ATTEMPTS - 1);
        assert!(watcher.stale, "a failure must re-arm staleness for a retry");
        assert!(watcher.stale_since.is_some());
    }

    #[tokio::test]
    async fn handle_catch_up_failure_gives_up_at_max_attempts() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.catch_up_attempts = MAX_CATCH_UP_ATTEMPTS - 1;
        watcher.stale = true;
        watcher.stale_since = Some(Instant::now());

        watcher.handle_catch_up_failure(CatchUpFailure::JoinFailed("boom".to_string()));

        assert_eq!(
            watcher.catch_up_attempts, 0,
            "attempt counter resets once the episode is abandoned"
        );
        assert!(
            !watcher.stale,
            "staleness tracking is cleared once attempts are exhausted, to avoid hot-looping forever"
        );
        assert!(watcher.stale_since.is_none());
    }

    /// A contention rejection (`ReindexInProgress`, wrapped by
    /// `WatchError::CatchUpReindexFailed`) must not consume an attempt or
    /// touch staleness tracking - another reindex is already doing the work.
    #[tokio::test]
    async fn handle_catch_up_failure_ignores_contention_rejection() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.catch_up_attempts = 2;
        watcher.stale = true;
        let stale_since = Instant::now();
        watcher.stale_since = Some(stale_since);

        watcher.handle_catch_up_failure(CatchUpFailure::Watch(WatchError::CatchUpReindexFailed {
            source: IndexError::ReindexInProgress,
        }));

        assert_eq!(
            watcher.catch_up_attempts, 2,
            "a contention rejection must not consume an attempt"
        );
        assert!(
            watcher.stale,
            "a contention rejection must leave staleness armed"
        );
        assert_eq!(
            watcher.stale_since,
            Some(stale_since),
            "a contention rejection must not touch stale_since"
        );
    }

    /// A genuine failure (not a contention rejection) must still increment
    /// the attempt counter, even when carried as a typed `WatchError`.
    #[tokio::test]
    async fn handle_catch_up_failure_increments_on_genuine_watch_error() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.catch_up_attempts = 0;
        watcher.stale = false;
        watcher.stale_since = None;

        watcher.handle_catch_up_failure(CatchUpFailure::Watch(WatchError::EventError {
            details: "boom".to_string(),
        }));

        assert_eq!(
            watcher.catch_up_attempts, 1,
            "a genuine failure must still increment the attempt counter"
        );
        assert!(watcher.stale, "a genuine failure must re-arm staleness");
        assert!(watcher.stale_since.is_some());
    }

    /// A contention rejection repeated more than `MAX_CATCH_UP_ATTEMPTS`
    /// times must never abandon the stale episode, since it never
    /// increments `catch_up_attempts` in the first place.
    #[tokio::test]
    async fn handle_catch_up_failure_repeated_contention_never_abandons_episode() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.catch_up_attempts = 0;
        watcher.stale = true;
        let stale_since = Instant::now();
        watcher.stale_since = Some(stale_since);

        for _ in 0..(MAX_CATCH_UP_ATTEMPTS + 1) {
            watcher.handle_catch_up_failure(CatchUpFailure::Watch(
                WatchError::CatchUpReindexFailed {
                    source: IndexError::ReindexInProgress,
                },
            ));
        }

        assert_eq!(
            watcher.catch_up_attempts, 0,
            "repeated contention rejections must never consume attempts"
        );
        assert!(
            watcher.stale,
            "repeated contention rejections must never abandon the episode"
        );
        assert_eq!(watcher.stale_since, Some(stale_since));
    }

    /// `consecutive_contention` must track contention rejections
    /// independent of `catch_up_attempts`, incrementing on every contention
    /// rejection regardless of the escalation threshold.
    #[tokio::test]
    async fn handle_catch_up_failure_contention_increments_consecutive_counter() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.consecutive_contention = 0;
        watcher.stale = true;
        watcher.stale_since = Some(Instant::now());

        watcher.handle_catch_up_failure(CatchUpFailure::Watch(WatchError::CatchUpReindexFailed {
            source: IndexError::ReindexInProgress,
        }));

        assert_eq!(watcher.consecutive_contention, 1);
    }

    /// A genuine failure resets the consecutive contention streak, so an
    /// isolated contention rejection followed by a real failure does not
    /// carry stale contention count forward into a later streak.
    #[tokio::test]
    async fn handle_catch_up_failure_genuine_failure_resets_consecutive_contention() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.consecutive_contention = 5;
        watcher.stale = true;
        watcher.stale_since = Some(Instant::now());

        watcher.handle_catch_up_failure(CatchUpFailure::JoinFailed("boom".to_string()));

        assert_eq!(
            watcher.consecutive_contention, 0,
            "a genuine failure must reset the consecutive contention streak"
        );
    }

    /// A successful catch-up resets the consecutive contention streak, so a
    /// contention streak that resolves once the other reindex releases the
    /// gate does not carry over into a later, unrelated streak.
    #[tokio::test]
    async fn handle_catch_up_success_resets_consecutive_contention() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.consecutive_contention = 7;
        watcher.stale = true;
        watcher.stale_since = Some(Instant::now());

        let outcome = ReindexOutcome {
            reindexed: 1,
            symbol_count: 1,
            indexed_dirs: Vec::new(),
            files_failed: 0,
            paths_failed: 0,
        };
        watcher.handle_catch_up_success(outcome, Instant::now());

        assert_eq!(
            watcher.consecutive_contention, 0,
            "a successful catch-up must reset the consecutive contention streak"
        );
    }

    /// Below the escalation threshold, contention must never itself abandon
    /// the episode or consume a bounded attempt (repeat of the existing
    /// deliberate behavior, now with the consecutive-contention counter also
    /// under test at the boundary).
    #[tokio::test]
    async fn handle_catch_up_failure_contention_at_threshold_stays_deferred() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.consecutive_contention = CONSECUTIVE_CONTENTION_WARN_THRESHOLD - 1;
        watcher.stale = true;
        watcher.stale_since = Some(Instant::now());

        watcher.handle_catch_up_failure(CatchUpFailure::Watch(WatchError::CatchUpReindexFailed {
            source: IndexError::ReindexInProgress,
        }));

        assert_eq!(
            watcher.consecutive_contention,
            CONSECUTIVE_CONTENTION_WARN_THRESHOLD
        );
        assert_eq!(watcher.catch_up_attempts, 0);
        assert!(watcher.stale);
    }

    /// Once consecutive contention exceeds the threshold, the counter keeps
    /// incrementing and staleness/attempt bookkeeping must remain untouched
    /// (the escalation is a logging change only, not a behavior change).
    #[tokio::test]
    async fn handle_catch_up_failure_contention_past_threshold_keeps_incrementing() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.consecutive_contention = CONSECUTIVE_CONTENTION_WARN_THRESHOLD;
        watcher.stale = true;
        watcher.stale_since = Some(Instant::now());

        watcher.handle_catch_up_failure(CatchUpFailure::Watch(WatchError::CatchUpReindexFailed {
            source: IndexError::ReindexInProgress,
        }));

        assert_eq!(
            watcher.consecutive_contention,
            CONSECUTIVE_CONTENTION_WARN_THRESHOLD + 1
        );
        assert_eq!(watcher.catch_up_attempts, 0);
        assert!(watcher.stale);
    }

    // ── contention-WARN backoff state machine (contention_warn_last_at /
    //    contention_warn_interval), including a log-capture provenance
    //    test that the WARN cadence genuinely changes emitted output and
    //    not merely internal state ─────────────────────────────────────

    /// The very first past-threshold contention rejection in a streak must
    /// stamp `contention_warn_last_at` and increment the streak, but must
    /// not widen `contention_warn_interval` -- widening only applies once a
    /// previous WARN has already consumed an interval (see
    /// `handle_catch_up_failure`'s "base, 2x, 4x, cap, cap..." schedule).
    #[tokio::test]
    async fn contention_first_warn_past_threshold_stamps_without_widening() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.consecutive_contention = CONSECUTIVE_CONTENTION_WARN_THRESHOLD;
        watcher.contention_warn_last_at = None;
        watcher.contention_warn_interval = CONTENTION_WARN_BASE_INTERVAL;
        watcher.stale = true;
        let stale_since = Instant::now();
        watcher.stale_since = Some(stale_since);

        watcher.handle_catch_up_failure(CatchUpFailure::Watch(WatchError::CatchUpReindexFailed {
            source: IndexError::ReindexInProgress,
        }));

        assert_eq!(
            watcher.consecutive_contention,
            CONSECUTIVE_CONTENTION_WARN_THRESHOLD + 1
        );
        assert!(
            watcher.contention_warn_last_at.is_some(),
            "the first past-threshold rejection must stamp the WARN timestamp"
        );
        assert_eq!(
            watcher.contention_warn_interval, CONTENTION_WARN_BASE_INTERVAL,
            "the first WARN must not widen the interval it just consumed"
        );
        assert_eq!(watcher.catch_up_attempts, 0);
        assert_eq!(watcher.stale_since, Some(stale_since));
    }

    /// A contention rejection arriving before `contention_warn_interval` has
    /// elapsed since the last WARN must neither restamp
    /// `contention_warn_last_at` nor widen `contention_warn_interval`, even
    /// though the streak itself keeps incrementing.
    #[tokio::test]
    async fn contention_inside_interval_neither_restamps_nor_widens() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.consecutive_contention = CONSECUTIVE_CONTENTION_WARN_THRESHOLD + 1;
        let last_warn = Instant::now();
        watcher.contention_warn_last_at = Some(last_warn);
        watcher.contention_warn_interval = CONTENTION_WARN_BASE_INTERVAL;

        watcher.handle_catch_up_failure(CatchUpFailure::Watch(WatchError::CatchUpReindexFailed {
            source: IndexError::ReindexInProgress,
        }));

        assert_eq!(
            watcher.consecutive_contention,
            CONSECUTIVE_CONTENTION_WARN_THRESHOLD + 2,
            "the streak counter must keep incrementing even while suppressed"
        );
        assert_eq!(
            watcher.contention_warn_last_at,
            Some(last_warn),
            "a suppressed rejection must not restamp the WARN timestamp"
        );
        assert_eq!(
            watcher.contention_warn_interval, CONTENTION_WARN_BASE_INTERVAL,
            "a suppressed rejection must not widen the interval"
        );
    }

    /// Once `contention_warn_interval` has fully elapsed since the last
    /// WARN, the next contention rejection must restamp
    /// `contention_warn_last_at` and widen `contention_warn_interval` to 2x
    /// its previous value.
    #[tokio::test]
    async fn contention_after_interval_elapses_restamps_and_widens() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.consecutive_contention = CONSECUTIVE_CONTENTION_WARN_THRESHOLD + 1;
        watcher.contention_warn_interval = CONTENTION_WARN_BASE_INTERVAL;
        let stale_last_warn =
            Instant::now() - watcher.contention_warn_interval - Duration::from_millis(50);
        watcher.contention_warn_last_at = Some(stale_last_warn);

        watcher.handle_catch_up_failure(CatchUpFailure::Watch(WatchError::CatchUpReindexFailed {
            source: IndexError::ReindexInProgress,
        }));

        assert!(
            watcher
                .contention_warn_last_at
                .is_some_and(|t| t > stale_last_warn),
            "an elapsed interval must advance the WARN timestamp"
        );
        assert_eq!(
            watcher.contention_warn_interval,
            CONTENTION_WARN_BASE_INTERVAL * CONTENTION_WARN_BACKOFF_MULTIPLIER,
            "an elapsed interval must widen to 2x the previous interval"
        );
    }

    /// Once `contention_warn_interval` has widened to
    /// `contention_warn_backoff_cap`, further elapsed-interval rejections
    /// must keep restamping the WARN timestamp (the signal never stops)
    /// while leaving the interval capped rather than doubling past it.
    #[tokio::test]
    async fn contention_warn_interval_stays_capped_and_never_stops() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.consecutive_contention = CONSECUTIVE_CONTENTION_WARN_THRESHOLD + 1;
        let cap = contention_warn_backoff_cap(CONTENTION_WARN_BASE_INTERVAL);
        watcher.contention_warn_interval = cap;
        let stale_last_warn = Instant::now() - cap - Duration::from_millis(50);
        watcher.contention_warn_last_at = Some(stale_last_warn);

        watcher.handle_catch_up_failure(CatchUpFailure::Watch(WatchError::CatchUpReindexFailed {
            source: IndexError::ReindexInProgress,
        }));

        assert_eq!(
            watcher.contention_warn_interval, cap,
            "the interval must stay capped rather than doubling past it"
        );
        assert!(
            watcher
                .contention_warn_last_at
                .is_some_and(|t| t > stale_last_warn),
            "a capped interval must still restamp on every elapsed WARN -- the signal must never stop"
        );
    }

    /// A genuine (non-contention) failure must reset the full
    /// contention-warn backoff triple, not just the streak counter --
    /// otherwise a brand-new streak would inherit a widened interval and a
    /// stale timestamp from the *previous* streak, suppressing its first
    /// WARN for up to an hour.
    #[tokio::test]
    async fn genuine_failure_resets_contention_warn_backoff() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.consecutive_contention = 20;
        watcher.contention_warn_last_at = Some(Instant::now());
        watcher.contention_warn_interval =
            contention_warn_backoff_cap(CONTENTION_WARN_BASE_INTERVAL);

        watcher.handle_catch_up_failure(CatchUpFailure::JoinFailed("boom".to_string()));

        assert_eq!(watcher.consecutive_contention, 0);
        assert!(
            watcher.contention_warn_last_at.is_none(),
            "a genuine failure must clear the WARN timestamp, not just the streak"
        );
        assert_eq!(
            watcher.contention_warn_interval, CONTENTION_WARN_BASE_INTERVAL,
            "a genuine failure must reset the interval back to base, not just the streak"
        );
    }

    /// A successful catch-up must reset the full contention-warn backoff
    /// triple identically to a genuine failure -- the same partial-fix
    /// hazard applies: resetting only the streak would suppress the next
    /// streak's first WARN for up to an hour.
    #[tokio::test]
    async fn success_resets_contention_warn_backoff() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.consecutive_contention = 20;
        watcher.contention_warn_last_at = Some(Instant::now());
        watcher.contention_warn_interval =
            contention_warn_backoff_cap(CONTENTION_WARN_BASE_INTERVAL);

        watcher.handle_catch_up_success(dummy_outcome(), Instant::now());

        assert_eq!(watcher.consecutive_contention, 0);
        assert!(
            watcher.contention_warn_last_at.is_none(),
            "success must clear the WARN timestamp, not just the streak"
        );
        assert_eq!(
            watcher.contention_warn_interval, CONTENTION_WARN_BASE_INTERVAL,
            "success must reset the interval back to base, not just the streak"
        );
    }

    /// Minimal `MakeWriter` that clones the shared buffer handle on every
    /// write-site lookup, so a single `Arc<Mutex<Vec<u8>>>` captures every
    /// line a scoped `tracing::subscriber::with_default` subscriber emits
    /// during a test -- state-only assertions above cannot distinguish a
    /// correct gated-WARN implementation from one that gates only the
    /// *stamp* while still calling `tracing::warn!` unconditionally; only
    /// capturing real output falsifies that shadow-run outcome.
    struct VecWriter(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for VecWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[derive(Clone)]
    struct SharedVecMakeWriter(Arc<std::sync::Mutex<Vec<u8>>>);

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for SharedVecMakeWriter {
        type Writer = VecWriter;

        fn make_writer(&'a self) -> Self::Writer {
            VecWriter(Arc::clone(&self.0))
        }
    }

    /// Proof for issue #47: a sustained contention streak emits exactly one
    /// WARN per rate-limit interval, not one per rejection (which would
    /// flood the log) and not zero after the first (which would silently
    /// go dark, reintroducing the #46 blind spot). `handle_catch_up_failure`
    /// is synchronous, so a current-thread `#[tokio::test]` keeps the
    /// scoped subscriber installed via `tracing::subscriber::with_default`
    /// live across the whole drive loop below.
    ///
    /// Phase 1 drives 20 consecutive contention rejections with no
    /// back-dating: the 13th (first past `CONSECUTIVE_CONTENTION_WARN_THRESHOLD`
    /// = 12) rejection must WARN, and none of the remaining 7 may, since
    /// `CONTENTION_WARN_BASE_INTERVAL` (10 minutes) cannot have elapsed in
    /// real wall-clock time within a unit test.
    ///
    /// Phase 2 back-dates `contention_warn_last_at` past the (still-base)
    /// interval and drives one further rejection: this must produce a
    /// SECOND WARN line, proving the cadence resumes rather than
    /// permanently capping at one line and going silent again.
    #[tokio::test]
    async fn sustained_contention_emits_exactly_one_warn_per_interval() {
        let tempdir = tempfile::tempdir().unwrap();
        let mut watcher = test_watcher(&tempdir);
        watcher.consecutive_contention = 0;
        watcher.contention_warn_last_at = None;
        watcher.contention_warn_interval = CONTENTION_WARN_BASE_INTERVAL;

        let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(SharedVecMakeWriter(Arc::clone(&buf)))
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .without_time()
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            for _ in 0..20 {
                watcher.handle_catch_up_failure(CatchUpFailure::Watch(
                    WatchError::CatchUpReindexFailed {
                        source: IndexError::ReindexInProgress,
                    },
                ));
            }
        });

        let captured = String::from_utf8(buf.lock().unwrap().clone())
            .expect("tracing-subscriber's fmt output must be valid UTF-8");
        let warn_lines: Vec<&str> = captured.lines().filter(|l| l.contains("WARN")).collect();

        assert_eq!(
            warn_lines.len(),
            1,
            "exactly one WARN must be emitted across 20 rejections inside a single \
             un-elapsed interval, got: {captured:?}"
        );
        assert!(
            warn_lines[0].contains("wedged"),
            "the WARN must keep naming the recovery guidance, got: {}",
            warn_lines[0]
        );

        // Phase 2: force the interval to have elapsed and prove the signal
        // resumes rather than going permanently silent after the first line.
        watcher.contention_warn_last_at =
            Some(Instant::now() - watcher.contention_warn_interval - Duration::from_millis(50));

        tracing::subscriber::with_default(subscriber_from(&buf), || {
            watcher.handle_catch_up_failure(CatchUpFailure::Watch(
                WatchError::CatchUpReindexFailed {
                    source: IndexError::ReindexInProgress,
                },
            ));
        });

        let captured_after = String::from_utf8(buf.lock().unwrap().clone())
            .expect("tracing-subscriber's fmt output must be valid UTF-8");
        let warn_lines_after: Vec<&str> = captured_after
            .lines()
            .filter(|l| l.contains("WARN"))
            .collect();

        assert_eq!(
            warn_lines_after.len(),
            2,
            "a second WARN must be emitted once the interval has elapsed again -- \
             the cadence must never stop, got: {captured_after:?}"
        );
    }

    /// Builds a fresh capturing subscriber writing into the same shared
    /// buffer as an earlier one, so [`sustained_contention_emits_exactly_one_warn_per_interval`]'s
    /// second phase can install a new scoped subscriber without losing the
    /// first phase's captured output (the buffer, not the subscriber, is
    /// what persists across phases).
    fn subscriber_from(
        buf: &Arc<std::sync::Mutex<Vec<u8>>>,
    ) -> impl tracing::Subscriber + Send + Sync {
        tracing_subscriber::fmt()
            .with_writer(SharedVecMakeWriter(Arc::clone(buf)))
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .without_time()
            .finish()
    }

    /// End-to-end liveness proof for upstream v0.12.0's created-directory
    /// handling, driven through the real `watch()` loop over a real kernel
    /// watcher -- no hand-set state.
    ///
    /// Every other test of this feature populates `handler_roots` directly,
    /// so all of them pass even if `register_handler_roots()` is never
    /// called from `watch()`, or if `watch_roots()` returns empty because
    /// `init_cache()` ran after it instead of before. In either case the
    /// feature is dead in production and only this test notices: it asserts
    /// on the indexed result, so it fails unless the whole chain is live --
    /// refresh_paths -> init_cache -> eligibility.roots -> watch_roots ->
    /// register_handler_roots -> handle_event (records into dir_debouncer) ->
    /// process_pending_created_dirs (coalesced walk) -> debouncer ->
    /// on_modify -> reindex. Drives the real `watch()` loop over a real
    /// kernel watcher, so it reaches the select! timeout arm (which calls
    /// `process_pending_created_dirs`) on its own; no manual drain call is
    /// needed here.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn created_directory_is_indexed_through_the_real_watch_loop() {
        use crate::config::Settings;
        use crate::indexing::facade::IndexFacade;
        use crate::watcher::handlers::CodeFileHandler;

        let tempdir = tempfile::tempdir().unwrap();
        let root = tempdir
            .path()
            .canonicalize()
            .expect("temp dir must canonicalize");

        // Seed one indexed file so the watcher has something to watch and
        // `tracked_paths()` is non-empty at startup.
        std::fs::write(root.join("seed.py"), "def seed():\n    pass\n").unwrap();

        let index_dir = tempfile::tempdir().unwrap();
        // workspace_root set, as a real server's settings.toml has it, and
        // identical to the value handed to the handler below: the handler
        // relativizes paths against its own root while the facade resolves
        // them against settings, so production keeps the two the same.
        let mut settings = Settings {
            index_path: index_dir.path().to_path_buf(),
            workspace_root: Some(root.clone()),
            ..Default::default()
        };
        // `add_indexed_path` populates `indexed_paths_cache` itself, which is
        // what `init_cache` reads to build `eligibility.roots`.
        settings
            .add_indexed_path(root.clone())
            .expect("register the indexed root");

        let mut facade = IndexFacade::new(Arc::new(settings)).expect("facade over temp index");
        facade.index_directory(&root, false).expect("seed index");
        let facade = Arc::new(RwLock::new(facade));

        let handler = CodeFileHandler::new(Arc::clone(&facade), root.clone());
        let watcher = UnifiedWatcher::builder()
            .broadcaster(Arc::new(NotificationBroadcaster::new(16)))
            .indexer(Arc::clone(&facade))
            .workspace_root(root.clone())
            .handler(handler)
            .debounce_ms(0)
            .build()
            .expect("builder has all required fields");

        let watch_task = tokio::spawn(watcher.watch());

        // Let watch() finish startup (refresh_paths, tracked_paths,
        // watch_directory, register_handler_roots) before generating events.
        tokio::time::sleep(Duration::from_millis(750)).await;

        std::fs::create_dir_all(root.join("fresh")).unwrap();
        std::fs::write(
            root.join("fresh/arrival.py"),
            "def arrival_marker():\n    pass\n",
        )
        .unwrap();

        // Poll rather than sleep a fixed span: inotify delivery plus debounce
        // plus reindex has no bounded latency worth hardcoding. A generous
        // deadline keeps this from flaking on a loaded machine while still
        // failing outright if the feature is dead.
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut found = false;
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let f = facade.read().await;
            if f.find_symbols_by_name("arrival_marker", None)
                .iter()
                .any(|s| s.name.as_ref() == "arrival_marker")
            {
                found = true;
                break;
            }
        }

        watch_task.abort();

        assert!(
            found,
            "a source file created inside a NEW directory under a registered \
             root must be indexed by the running watcher; not finding it means \
             the created-directory chain is not wired end to end"
        );
    }

    /// End-to-end liveness proof that `arm_startup_catch_up` re-converges
    /// the index with changes made while no watcher process was running, by
    /// driving the real `watch()` loop over a real kernel watcher -- no
    /// hand-set state.
    ///
    /// `while_down.py` is written to disk *before* `watch()` is ever
    /// called, so no `notify` event exists for it: the file's creation
    /// predates the watcher's own existence. A hand-set `stale`/
    /// `stale_since` (as most other tests in this module use) would prove
    /// nothing about whether `watch()` itself arms the catch-up; only
    /// driving the real loop from a cold start, as this test does, can show
    /// that `arm_startup_catch_up` is actually wired into `watch()`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn startup_catch_up_indexes_files_added_while_watcher_was_down() {
        use crate::config::Settings;
        use crate::indexing::facade::IndexFacade;
        use crate::watcher::handlers::CodeFileHandler;

        let tempdir = tempfile::tempdir().unwrap();
        let root = tempdir
            .path()
            .canonicalize()
            .expect("temp dir must canonicalize");

        std::fs::write(root.join("seed.py"), "def seed():\n    pass\n").unwrap();

        let index_dir = tempfile::tempdir().unwrap();
        let mut settings = Settings {
            index_path: index_dir.path().to_path_buf(),
            workspace_root: Some(root.clone()),
            ..Default::default()
        };
        // A force reindex (which the catch-up path runs) rebuilds from
        // `indexed_paths_cache`, not from whatever happens to already be in
        // the index -- without this, the walk covers nothing and the test
        // would fail for the wrong reason.
        settings
            .add_indexed_path(root.clone())
            .expect("register the indexed root");

        let mut facade = IndexFacade::new(Arc::new(settings)).expect("facade over temp index");
        facade.index_directory(&root, false).expect("seed index");
        let facade = Arc::new(RwLock::new(facade));

        // Written to disk before the watcher exists: no notify event will
        // ever fire for this file. Only startup catch-up can discover it.
        std::fs::write(
            root.join("while_down.py"),
            "def while_down_marker():\n    pass\n",
        )
        .unwrap();

        let handler = CodeFileHandler::new(Arc::clone(&facade), root.clone());
        let watcher = UnifiedWatcher::builder()
            .broadcaster(Arc::new(NotificationBroadcaster::new(16)))
            .indexer(Arc::clone(&facade))
            .workspace_root(root.clone())
            .handler(handler)
            .debounce_ms(0)
            .startup_catch_up(true)
            .build()
            .expect("builder has all required fields");

        let watch_task = tokio::spawn(watcher.watch());

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut found = false;
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let f = facade.read().await;
            if f.find_symbols_by_name("while_down_marker", None)
                .iter()
                .any(|s| s.name.as_ref() == "while_down_marker")
            {
                found = true;
                break;
            }
        }

        watch_task.abort();

        assert!(
            found,
            "a file created on disk before the watcher started must be picked \
             up by a startup catch-up reindex; not finding it means \
             `arm_startup_catch_up` is not wired into `watch()`"
        );
    }

    /// End-to-end liveness proof that startup catch-up also drops symbols
    /// for files deleted while no watcher process was running, driven
    /// through the real `watch()` loop.
    ///
    /// `gone_marker` is indexed, then its file is deleted from disk before
    /// `watch()` is ever called -- no notify event exists for the
    /// deletion either. The incremental `CloneCurrent` walk (`force: false`)
    /// also removes symbols for a vanished file, via the walk's
    /// deleted-file cleanup stage, as long as the root that contained it is
    /// still registered in `indexing.indexed_paths` and thus gets re-walked.
    /// `seed_marker` is the positive control proving a
    /// rebuild actually ran rather than the index simply having been wiped
    /// wholesale: without it, a bug that dropped ALL symbols (not just the
    /// deleted file's) would also make this test pass.
    ///
    /// The poll loop below requires `gone_marker` absent AND `seed_marker`
    /// present *in the same sample*, then breaks. This is deliberate. A
    /// `paths: None` catch-up is staged (`reindex_locked` builds a fresh
    /// generation off-lock and atomically swaps it in, see
    /// `src/indexing/facade.rs` -- cited without line numbers, which rot),
    /// so the live index never shows an emptied window; but before the
    /// swap `gone_marker` is still present, and after it both conditions
    /// hold at once. Reading the two markers as independent samples could
    /// still latch a stale pre-swap `gone_marker` read against a post-swap
    /// `seed_marker` read (or vice versa) and misreport the positive
    /// control. Requiring both conditions jointly in one sample, and
    /// continuing to poll otherwise, pins the assertion to a single
    /// consistent facade view. Do not split this back into two independent
    /// reads across different samples.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn startup_catch_up_drops_symbols_for_files_deleted_while_watcher_was_down() {
        use crate::config::Settings;
        use crate::indexing::facade::IndexFacade;
        use crate::watcher::handlers::CodeFileHandler;

        let tempdir = tempfile::tempdir().unwrap();
        let root = tempdir
            .path()
            .canonicalize()
            .expect("temp dir must canonicalize");

        std::fs::write(root.join("seed.py"), "def seed_marker():\n    pass\n").unwrap();
        let gone_path = root.join("gone.py");
        std::fs::write(&gone_path, "def gone_marker():\n    pass\n").unwrap();

        let index_dir = tempfile::tempdir().unwrap();
        let mut settings = Settings {
            index_path: index_dir.path().to_path_buf(),
            workspace_root: Some(root.clone()),
            ..Default::default()
        };
        settings
            .add_indexed_path(root.clone())
            .expect("register the indexed root");

        let mut facade = IndexFacade::new(Arc::new(settings)).expect("facade over temp index");
        facade.index_directory(&root, false).expect("seed index");
        let facade = Arc::new(RwLock::new(facade));

        // Deleted from disk before the watcher exists: no notify event will
        // ever fire for this removal. Only startup catch-up can converge it.
        std::fs::remove_file(&gone_path).unwrap();

        let handler = CodeFileHandler::new(Arc::clone(&facade), root.clone());
        let watcher = UnifiedWatcher::builder()
            .broadcaster(Arc::new(NotificationBroadcaster::new(16)))
            .indexer(Arc::clone(&facade))
            .workspace_root(root.clone())
            .handler(handler)
            .debounce_ms(0)
            .startup_catch_up(true)
            .build()
            .expect("builder has all required fields");

        let watch_task = tokio::spawn(watcher.watch());

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut gone_absent = false;
        let mut seed_present_at_convergence = false;
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let f = facade.read().await;
            let gone_found = f
                .find_symbols_by_name("gone_marker", None)
                .iter()
                .any(|s| s.name.as_ref() == "gone_marker");
            let seed_found = f
                .find_symbols_by_name("seed_marker", None)
                .iter()
                .any(|s| s.name.as_ref() == "seed_marker");
            // Both conditions must hold in this same sample (see the doc
            // comment above): a rebuild is only "converged" once the
            // deletion has taken effect AND the rest of the index has been
            // restored, not merely once the deletion has taken effect.
            if !gone_found && seed_found {
                gone_absent = true;
                seed_present_at_convergence = true;
                break;
            }
        }

        watch_task.abort();

        assert!(
            gone_absent,
            "symbols for a file deleted while the watcher was down must be \
             dropped by a startup catch-up reindex; still finding them means \
             the rebuild never ran or never reached this file"
        );
        assert!(
            seed_present_at_convergence,
            "seed_marker (positive control) must still be present at the \
             moment gone_marker disappears; its absence would mean the index \
             was wiped wholesale rather than genuinely rebuilt"
        );
    }

    /// Regression guard for catch-up's `force: false` call to
    /// `reindex_locked` (see `maybe_start_catch_up`): with no
    /// `indexing.indexed_paths` registered, the `paths_is_none && force`
    /// refuse-before-cost guard in `reindex_locked` never fires here (it
    /// only fires when `force` is `true`), so this is not a failure path at
    /// all. `reindex_locked`'s `CloneCurrent` strategy hardlink-clones the
    /// already-seeded generation, phase 2 walks the (empty) indexed-paths
    /// list and finds nothing to rebuild, and the episode converges
    /// quietly: the pre-existing index is left untouched, `stale` clears,
    /// and `catch_up_attempts` never leaves zero.
    ///
    /// Drives the exact private methods `watch()`'s event loop calls
    /// (`maybe_start_catch_up` / `poll_catch_up_task`) directly against a
    /// real facade with no `indexing.indexed_paths` registered. This keeps
    /// the watcher owned by the test (rather than moved into
    /// `tokio::spawn(watcher.watch())` as the two e2e tests above do), which
    /// is what makes the convergence path (`catch_up_attempts`/`stale`,
    /// both private) directly observable without needing a cross-thread log
    /// capture.
    ///
    /// Polls with a deadline rather than sleeping a fixed span, bounded well
    /// above one `CATCH_UP_COOLDOWN`-free single-attempt convergence.
    #[tokio::test]
    async fn startup_catch_up_with_no_indexed_paths_succeeds_quietly() {
        use crate::config::Settings;
        use crate::indexing::facade::IndexFacade;

        let tempdir = tempfile::tempdir().unwrap();
        let root = tempdir
            .path()
            .canonicalize()
            .expect("temp dir must canonicalize");

        std::fs::write(root.join("seed.py"), "def seed_marker():\n    pass\n").unwrap();

        let index_dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            index_path: index_dir.path().to_path_buf(),
            workspace_root: Some(root.clone()),
            // Deliberately no `add_indexed_path` call: `indexing.indexed_paths`
            // stays empty, so the incremental walk has nothing registered to
            // re-walk on every attempt.
            ..Default::default()
        };

        let mut facade = IndexFacade::new(Arc::new(settings)).expect("facade over temp index");
        facade.index_directory(&root, false).expect("seed index");
        let before = facade.document_index().count_symbols().unwrap();
        assert!(before > 0, "fixture must seed at least one symbol");
        let facade = Arc::new(RwLock::new(facade));

        let mut watcher = UnifiedWatcher::builder()
            .broadcaster(Arc::new(NotificationBroadcaster::new(16)))
            .indexer(Arc::clone(&facade))
            .workspace_root(root.clone())
            .debounce_ms(0)
            .startup_catch_up(true)
            .build()
            .expect("builder has all required fields");

        watcher.arm_startup_catch_up();
        assert!(
            watcher.stale,
            "arming startup catch-up must mark the watcher stale"
        );

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut converged = false;
        while Instant::now() < deadline {
            watcher.maybe_start_catch_up();
            watcher.poll_catch_up_task().await;

            if !watcher.stale && watcher.catch_up_task.is_none() {
                converged = true;
                break;
            }

            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        assert!(
            converged,
            "expected the catch-up episode to converge quietly within the \
             deadline (stale cleared, no task left in flight) rather than \
             wedge or churn forever"
        );
        assert_eq!(
            watcher.catch_up_attempts, 0,
            "an episode with nothing to rebuild should never register a \
             genuine (non-contention) failure, so catch_up_attempts must \
             stay at zero rather than climbing toward MAX_CATCH_UP_ATTEMPTS"
        );

        let indexer = facade.read().await;
        let after = indexer.document_index().count_symbols().unwrap();
        assert_eq!(
            before, after,
            "a catch-up episode with no indexed paths to walk must leave \
             the pre-existing index's symbol count unchanged"
        );
    }

    /// Regression guard for the cancellation-shutdown path aborting (not
    /// joining, and not merely dropping/detaching) an in-flight catch-up
    /// reindex task.
    ///
    /// `watch()`'s cancellation arm must return promptly once cancelled,
    /// without waiting for `catch_up_task` to finish on its own -- staged
    /// generations (see `src/storage/generation/`) make an abort here safe:
    /// an aborted mid-build reindex only orphans a half-built generation,
    /// reaped by GC on the next start, and never touches the live served
    /// generation. It must also be a genuine `abort()`, not a bare `drop`:
    /// `AbortHandle::is_finished()` on the still-held handle must report
    /// the task as settled (cancelled) shortly after `watch()` returns, not
    /// left silently running in the background.
    ///
    /// Manufactures the in-flight state directly (rather than waiting for a
    /// real `maybe_start_catch_up` to fire) by assigning a task that only
    /// flips a shared flag after a long, deterministic delay to the private
    /// `catch_up_task` field, then cancels the token before spawning
    /// `watch()`. If `watch()` waited on (rather than aborted) the task,
    /// the outer `tokio::time::timeout` below would itself time out.
    #[tokio::test]
    async fn cancellation_aborts_in_flight_catch_up_task_without_waiting_for_it() {
        use crate::config::Settings;
        use crate::indexing::facade::IndexFacade;
        use std::sync::atomic::{AtomicBool, Ordering};

        let tempdir = tempfile::tempdir().unwrap();
        let root = tempdir
            .path()
            .canonicalize()
            .expect("temp dir must canonicalize");

        let index_dir = tempfile::tempdir().unwrap();
        let settings = Settings {
            index_path: index_dir.path().to_path_buf(),
            workspace_root: Some(root.clone()),
            ..Default::default()
        };
        let facade = Arc::new(RwLock::new(
            IndexFacade::new(Arc::new(settings)).expect("facade over temp index"),
        ));

        let token = CancellationToken::new();
        let mut watcher = UnifiedWatcher::builder()
            .broadcaster(Arc::new(NotificationBroadcaster::new(16)))
            .indexer(Arc::clone(&facade))
            .workspace_root(root.clone())
            .debounce_ms(0)
            .cancellation_token(token.clone())
            .build()
            .expect("builder has all required fields");

        // A catch-up task that would only finish well past this test's
        // bound if it were ever awaited -- proving `watch()` returns
        // without waiting for it.
        let catch_up_finished = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&catch_up_finished);
        watcher.catch_up_started_at = Some(Instant::now());
        let catch_up_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(60)).await;
            flag.store(true, Ordering::SeqCst);
            Ok(ReindexOutcome {
                reindexed: 0,
                symbol_count: 0,
                indexed_dirs: Vec::new(),
                files_failed: 0,
                paths_failed: 0,
            })
        });
        // Kept separately (not consumed) so this test can observe the
        // task's post-abort state without re-owning the same `JoinHandle`
        // `watch()`'s cancellation arm already took ownership of and
        // aborted.
        let catch_up_abort_handle = catch_up_task.abort_handle();
        watcher.catch_up_task = Some(catch_up_task);

        // Cancel before spawning `watch()` so its very first `select!`
        // iteration takes the cancellation arm instead of any other branch.
        token.cancel();
        let watch_task = tokio::spawn(watcher.watch());

        let result = tokio::time::timeout(Duration::from_secs(5), watch_task)
            .await
            .expect("watch() must return promptly on cancellation, not wait on the catch-up task")
            .expect("watch() task must not panic");
        result.expect("watch() must return Ok on cooperative cancellation");

        // The catch-up task itself must have been aborted (not merely
        // detached): its `AbortHandle` reports finished+cancelled promptly,
        // rather than only after the 60s sleep would otherwise complete.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !catch_up_abort_handle.is_finished() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            catch_up_abort_handle.is_finished(),
            "the catch-up task must resolve (as aborted) promptly, not keep running"
        );
        assert!(
            !catch_up_finished.load(Ordering::SeqCst),
            "the aborted catch-up task must never reach its completion flag"
        );
    }
}

#[cfg(test)]
mod tests_v013 {
    use super::*;
    use crate::config::Settings;
    use crate::storage::DocumentIndex;
    use crate::watcher::handlers::CodeFileHandler;
    use notify::event::{AccessKind, AccessMode, ModifyKind, RenameMode};
    use std::path::Path;
    use std::sync::Mutex;

    #[derive(Default)]
    struct RegistrationLog {
        individual: Vec<PathBuf>,
        batches: Vec<Vec<PathBuf>>,
        registered: HashSet<PathBuf>,
        commits: usize,
        fail_add: Option<PathBuf>,
        fail_commit: bool,
        allow_recursive: bool,
        recursive: Vec<PathBuf>,
    }

    struct RecordingWatcher(Arc<Mutex<RegistrationLog>>);

    impl Watcher for RecordingWatcher {
        fn new<F: notify::EventHandler>(_: F, _: notify::Config) -> notify::Result<Self> {
            Ok(Self(Arc::new(Mutex::new(RegistrationLog::default()))))
        }

        fn watch(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
            assert_eq!(mode, RecursiveMode::NonRecursive);
            let mut log = self.0.lock().unwrap();
            log.individual.push(path.to_path_buf());
            if log.fail_add.as_deref() == Some(path) {
                return Err(notify::Error::generic("registration rejected"));
            }
            log.registered.insert(path.to_path_buf());
            Ok(())
        }

        fn unwatch(&mut self, _: &Path) -> notify::Result<()> {
            Ok(())
        }

        fn paths_mut(&mut self) -> Box<dyn notify::PathsMut + '_> {
            self.0.lock().unwrap().batches.push(Vec::new());
            Box::new(RecordingBatch(Arc::clone(&self.0)))
        }

        fn kind() -> notify::WatcherKind {
            notify::WatcherKind::NullWatcher
        }
    }

    struct RecordingBatch(Arc<Mutex<RegistrationLog>>);

    impl notify::PathsMut for RecordingBatch {
        fn add(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
            let mut log = self.0.lock().unwrap();
            if mode == RecursiveMode::Recursive {
                assert!(log.allow_recursive, "recursive watch on {path:?}");
                log.recursive.push(path.to_path_buf());
            }
            log.batches.last_mut().unwrap().push(path.to_path_buf());
            if log.fail_add.as_deref() == Some(path) {
                return Err(notify::Error::generic("registration rejected"));
            }
            log.registered.insert(path.to_path_buf());
            Ok(())
        }

        fn remove(&mut self, _: &Path) -> notify::Result<()> {
            Ok(())
        }

        fn commit(self: Box<Self>) -> notify::Result<()> {
            let mut log = self.0.lock().unwrap();
            log.commits += 1;
            if log.fail_commit {
                return Err(notify::Error::generic("commit rejected"));
            }
            Ok(())
        }
    }

    struct TrackedPaths {
        files: Vec<PathBuf>,
        roots: Vec<PathBuf>,
    }

    #[async_trait::async_trait]
    impl WatchHandler for TrackedPaths {
        fn name(&self) -> &str {
            "registration"
        }

        fn matches(&self, _: &Path) -> bool {
            false
        }

        async fn tracked_paths(&self) -> Vec<PathBuf> {
            self.files.clone()
        }

        async fn watch_roots(&self) -> Vec<PathBuf> {
            self.roots.clone()
        }

        async fn on_modify(&self, _: &Path) -> Result<WatchAction, WatchError> {
            Ok(WatchAction::None)
        }

        async fn on_delete(&self, _: &Path) -> Result<WatchAction, WatchError> {
            Ok(WatchAction::None)
        }
    }

    fn record_registrations(watcher: &mut UnifiedWatcher) -> Arc<Mutex<RegistrationLog>> {
        let log = Arc::new(Mutex::new(RegistrationLog::default()));
        watcher._watcher = Box::new(RecordingWatcher(Arc::clone(&log)));
        log
    }

    #[tokio::test]
    async fn startup_registers_new_directories_in_one_batch() {
        let dir = tempfile::tempdir().unwrap();
        let mut watcher = watcher_over(dir.path(), dir.path()).await;
        watcher.handlers = vec![Box::new(TrackedPaths {
            files: vec![PathBuf::from("one/a.rs"), PathBuf::from("two/b.rs")],
            roots: Vec::new(),
        })];
        let log = record_registrations(&mut watcher);
        let mut running = Box::pin(watcher.watch());
        std::future::poll_fn(|cx| {
            assert!(running.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;

        let log = log.lock().unwrap();
        assert_eq!(
            log.batches.len(),
            1,
            "individual calls: {:?}",
            log.individual
        );
        assert_eq!(log.commits, 1);
        assert!(log.individual.is_empty());
        assert_eq!(
            log.batches[0].iter().cloned().collect::<HashSet<_>>(),
            [dir.path().join("one"), dir.path().join("two")].into()
        );
    }

    #[tokio::test]
    async fn handler_roots_register_new_directories_in_one_batch() {
        let dir = tempfile::tempdir().unwrap();
        let mut watcher = watcher_over(dir.path(), dir.path()).await;
        let roots = vec![
            dir.path().join("old"),
            dir.path().join("one"),
            dir.path().join("two"),
        ];
        watcher.registry.add_watch_dir(roots[0].clone());
        watcher.handlers = vec![Box::new(TrackedPaths {
            files: Vec::new(),
            roots: roots.clone(),
        })];
        let log = record_registrations(&mut watcher);

        watcher.register_handler_roots().await;
        watcher.register_handler_roots().await;

        let log = log.lock().unwrap();
        assert_eq!(
            log.batches.len(),
            1,
            "individual calls: {:?}",
            log.individual
        );
        assert_eq!(log.commits, 1);
        assert!(log.individual.is_empty());
        assert_eq!(
            log.batches[0].iter().cloned().collect::<HashSet<_>>(),
            roots[1..].iter().cloned().collect()
        );
        assert_eq!(watcher.handler_roots, roots);
    }

    #[tokio::test]
    async fn created_subtree_registers_new_directories_in_one_batch() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let subtree = root.join("new");
        std::fs::create_dir_all(subtree.join("nested")).unwrap();
        std::fs::write(subtree.join("a.py"), "def a():\n    pass\n").unwrap();
        std::fs::write(subtree.join("nested/b.py"), "def b():\n    pass\n").unwrap();
        let mut watcher = watcher_over(&root, &root).await;
        watcher.handler_roots = vec![root];
        let log = record_registrations(&mut watcher);

        settle_created_dir(&mut watcher, &subtree).await;

        let log = log.lock().unwrap();
        assert_eq!(
            log.batches.len(),
            1,
            "individual calls: {:?}",
            log.individual
        );
        assert_eq!(log.commits, 1);
        assert!(log.individual.is_empty());
        assert_eq!(
            log.batches[0].iter().cloned().collect::<HashSet<_>>(),
            [subtree.clone(), subtree.join("nested")].into()
        );
        assert!(watcher.debouncer.has_pending());
    }

    #[tokio::test]
    async fn index_reload_registers_new_directories_in_one_batch() {
        let dir = tempfile::tempdir().unwrap();
        let mut watcher = watcher_over(dir.path(), dir.path()).await;
        watcher.registry.add_paths([PathBuf::from("old/a.rs")]);
        let roots = vec![dir.path().join("root_one"), dir.path().join("root_two")];
        watcher.handlers = vec![Box::new(TrackedPaths {
            files: vec![
                PathBuf::from("old/a.rs"),
                PathBuf::from("one/b.rs"),
                PathBuf::from("two/c.rs"),
            ],
            roots: roots.clone(),
        })];
        let log = record_registrations(&mut watcher);

        watcher.handle_index_reloaded().await;

        let log = log.lock().unwrap();
        assert_eq!(
            log.batches.len(),
            2,
            "individual calls: {:?}",
            log.individual
        );
        assert_eq!(log.commits, 2);
        assert!(log.individual.is_empty());
        assert_eq!(
            log.batches[0].iter().cloned().collect::<HashSet<_>>(),
            [dir.path().join("one"), dir.path().join("two")].into()
        );
        assert_eq!(
            log.batches[1].iter().cloned().collect::<HashSet<_>>(),
            roots.into_iter().collect()
        );
    }

    #[derive(Clone, Default)]
    struct LogBuffer(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for LogBuffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn registration_sites_preserve_paths_and_continue_after_bad_path() {
        for site in [
            "startup",
            "handler_roots",
            "created_subtree",
            "index_reload",
        ] {
            for fail in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let workspace = dir.path().canonicalize().unwrap();
                let root = workspace.join("root");
                let one = root.join("one");
                let two = root.join("two");
                std::fs::create_dir_all(&one).unwrap();
                std::fs::create_dir_all(&two).unwrap();
                std::fs::write(one.join("a.py"), "def a():\n    pass\n").unwrap();
                std::fs::write(two.join("b.py"), "def b():\n    pass\n").unwrap();
                let mut watcher = watcher_over(&workspace, &root).await;
                watcher.handlers = vec![Box::new(TrackedPaths {
                    files: vec![PathBuf::from("root/one/a.py"), two.join("b.py")],
                    roots: if site == "handler_roots" {
                        vec![PathBuf::from("root/one"), two.clone()]
                    } else {
                        Vec::new()
                    },
                })];
                watcher.handler_roots = vec![root.clone()];
                watcher.registry.add_watch_dir(root.clone());
                let log = record_registrations(&mut watcher);
                log.lock().unwrap().fail_add = fail.then(|| one.clone());
                let output = LogBuffer::default();
                let writer = output.clone();
                let _guard = tracing::subscriber::set_default(
                    tracing_subscriber::fmt()
                        .with_ansi(false)
                        .without_time()
                        .with_max_level(tracing::Level::WARN)
                        .with_writer(move || writer.clone())
                        .finish(),
                );

                match site {
                    "startup" => {
                        let mut running = Box::pin(watcher.watch());
                        std::future::poll_fn(|cx| {
                            assert!(running.as_mut().poll(cx).is_pending());
                            std::task::Poll::Ready(())
                        })
                        .await;
                    }
                    "handler_roots" => watcher.register_handler_roots().await,
                    "created_subtree" => settle_created_dir(&mut watcher, &root).await,
                    "index_reload" => watcher.handle_index_reloaded().await,
                    _ => unreachable!(),
                }

                let expected = if fail {
                    HashSet::from([two])
                } else {
                    HashSet::from([one.clone(), two])
                };
                assert_eq!(log.lock().unwrap().registered, expected, "{site}");
                let output = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
                if fail {
                    let path = crate::parsing::paths::render_absolute_path(&one);
                    assert!(
                        output.contains(&format!(
                            "[watcher] failed to watch {}: registration rejected",
                            path.display()
                        )),
                        "{site}: {output}"
                    );
                } else {
                    assert!(output.is_empty(), "{site}: {output}");
                }
            }
        }
    }

    #[tokio::test]
    async fn registration_reports_failed_paths_without_duplicate_or_empty_batches() {
        for fail_commit in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut watcher = watcher_over(dir.path(), dir.path()).await;
            let one = dir.path().join("one");
            let two = dir.path().join("two");
            let log = record_registrations(&mut watcher);
            {
                let mut log = log.lock().unwrap();
                log.fail_add = Some(one.clone());
                log.fail_commit = fail_commit;
            }

            let failed =
                watcher.watch_directories(&[PathBuf::from("one"), one.clone(), two.clone()]);

            let expected = if fail_commit {
                HashSet::from([one.clone(), two.clone()])
            } else {
                HashSet::from([one.clone()])
            };
            assert_eq!(failed.iter().cloned().collect::<HashSet<_>>(), expected);
            assert_eq!(failed.len(), expected.len());
            assert!(watcher.watch_directories(&[]).is_empty());
            let log = log.lock().unwrap();
            assert_eq!(log.batches.len(), 1);
            assert_eq!(log.commits, 1);
            assert_eq!(log.batches[0].len(), 2);
            assert_eq!(
                log.batches[0].iter().cloned().collect::<HashSet<_>>(),
                [one, two].into()
            );
        }
    }

    #[cfg(target_os = "macos")]
    async fn event_under(
        events: &mut mpsc::UnboundedReceiver<notify::Result<Event>>,
        path: &Path,
        within: Duration,
    ) -> Option<Event> {
        tokio::time::timeout(within, async {
            loop {
                match events.recv().await {
                    Some(Ok(event)) if event.paths.iter().any(|p| p.starts_with(path)) => {
                        return event;
                    }
                    Some(_) => {}
                    None => panic!("notify dropped its sender"),
                }
            }
        })
        .await
        .ok()
    }

    // The site tests observe a recording double. This one drives the
    // builder-constructed watcher: FSEvents implements `paths_mut`
    // natively, so a directory added through it is not live until
    // `commit` restarts the stream, once per batch. notify's trait
    // default calls `watch` inside `add`, which restarts the stream per
    // directory and makes the path live before any commit. Other
    // backends have no native `paths_mut`, so the deferral exists only
    // on macOS. The control leg proves the harness observes events at
    // all; the negative wait can only err toward green under load.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn production_watcher_defers_fsevents_registration_to_commit() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let d_ctrl = root.join("d_ctrl");
        let d_lock = root.join("d_lock");
        std::fs::create_dir(&d_ctrl).unwrap();
        std::fs::create_dir(&d_lock).unwrap();
        let settle = Duration::from_secs(5);
        let silence = Duration::from_millis(500);

        {
            let mut control = watcher_over(&root, &root).await;
            control
                ._watcher
                .watch(&d_ctrl, RecursiveMode::NonRecursive)
                .unwrap();
            let file = d_ctrl.join("one.txt");
            std::fs::write(&file, "x").unwrap();
            assert!(
                event_under(&mut control.event_rx, &file, settle)
                    .await
                    .is_some(),
                "control: raw watch delivered no event for {}",
                file.display()
            );
        }

        let mut watcher = watcher_over(&root, &root).await;
        let mut paths = watcher._watcher.paths_mut();
        paths.add(&d_lock, RecursiveMode::NonRecursive).unwrap();
        std::fs::write(d_lock.join("before.txt"), "x").unwrap();
        let early = event_under(&mut watcher.event_rx, &d_lock, silence).await;
        assert!(
            early.is_none(),
            "registration went live before commit: {early:?}"
        );

        paths.commit().unwrap();
        let after = d_lock.join("after.txt");
        std::fs::write(&after, "x").unwrap();
        assert!(
            event_under(&mut watcher.event_rx, &after, settle)
                .await
                .is_some(),
            "commit did not make {} live",
            after.display()
        );
    }

    fn record_recursive(watcher: &mut UnifiedWatcher) -> Arc<Mutex<RegistrationLog>> {
        watcher.recursive_roots = true;
        let log = record_registrations(watcher);
        log.lock().unwrap().allow_recursive = true;
        log
    }

    #[tokio::test]
    async fn recursive_roots_register_natively_without_their_directories() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().canonicalize().unwrap();
        let root = workspace.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let mut watcher = watcher_over(&workspace, &root).await;
        watcher.handlers = vec![Box::new(TrackedPaths {
            files: vec![
                root.join("one/a.rs"),
                root.join("two/b.rs"),
                workspace.join("conf/settings.toml"),
            ],
            roots: vec![root.clone()],
        })];
        let log = record_recursive(&mut watcher);

        let mut running = Box::pin(watcher.watch());
        std::future::poll_fn(|cx| {
            assert!(running.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;

        let log = log.lock().unwrap();
        assert_eq!(log.recursive, vec![root.clone()]);
        assert_eq!(
            log.registered,
            HashSet::from([root, workspace.join("conf")])
        );
    }

    fn created(path: &Path) -> Event {
        Event {
            kind: EventKind::Create(notify::event::CreateKind::Any),
            paths: vec![path.to_path_buf()],
            attrs: Default::default(),
        }
    }

    // Per-directory watching never delivers events from an ignored tree
    // because the tree is never registered. A recursive root delivers
    // them; `on_modify` would refuse each file, but only after a
    // whole-root discovery walk, so the gate keeps them out of the
    // debouncer.
    #[tokio::test]
    async fn recursive_roots_drop_events_outside_admitted_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let src = root.join("src");
        let ignored = root.join("target/debug");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&ignored).unwrap();
        std::fs::write(src.join("a.py"), "def a():\n    pass\n").unwrap();
        std::fs::write(ignored.join("gen.py"), "def gen():\n    pass\n").unwrap();
        let mut watcher = watcher_over(&root, &root).await;
        let _log = record_recursive(&mut watcher);
        watcher.register_handler_roots().await;
        watcher.watch_directories(std::slice::from_ref(&src));

        watcher.handle_event(created(&ignored.join("gen.py"))).await;
        watcher.handle_event(created(&ignored)).await;
        assert!(!watcher.debouncer.has_pending());
        assert!(!watcher.admitted_dirs.contains(&ignored));

        watcher.handle_event(created(&src.join("a.py"))).await;
        assert!(watcher.debouncer.has_pending());
    }

    #[tokio::test]
    async fn recursive_roots_admit_a_created_subtree_without_native_watches() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut watcher = watcher_over(&root, &root).await;
        let log = record_recursive(&mut watcher);
        watcher.register_handler_roots().await;
        let subtree = root.join("new");
        let nested = subtree.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(subtree.join("a.py"), "def a():\n    pass\n").unwrap();

        watcher.handle_event(created(&subtree)).await;
        settle_created_dir(&mut watcher, &subtree).await;

        assert!(watcher.admitted_dirs.contains(&subtree));
        assert!(watcher.admits(&nested.join("later.py")));
        assert!(watcher.debouncer.has_pending());
        assert_eq!(log.lock().unwrap().registered, HashSet::from([root]));
    }

    // The index root sits below the indexed root and no ignore rule names
    // it, so only the watcher keeps its own writes out of the watch set.
    #[tokio::test]
    async fn test_created_dir_walk_never_admits_the_index_directory() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut watcher = watcher_over(&root, &root).await;
        let _log = record_recursive(&mut watcher);
        watcher.register_handler_roots().await;
        let index = root.join("index");
        let new = root.join("new");
        std::fs::create_dir_all(index.join("gen/1/tantivy")).unwrap();
        std::fs::create_dir_all(&new).unwrap();

        watcher.dir_debouncer = Debouncer::new(0);
        watcher.dir_debouncer.record(index.clone());
        watcher.dir_debouncer.record(new.clone());
        watcher.process_pending_created_dirs().await;

        assert!(watcher.admitted_dirs.contains(&new));
        let admitted: Vec<_> = watcher.admitted_under(&index).collect();
        assert!(admitted.is_empty(), "index storage admitted: {admitted:?}");

        watcher.refresh_on_overflow = true;
        let rescan = Event::new(EventKind::Other)
            .set_flag(notify::event::Flag::Rescan)
            .add_path(index.join("gen"));
        watcher.handle_event(rescan).await;

        assert!(!watcher.stale, "a rescan of index storage loses nothing");
    }

    // With links followed, the walk yields the index under the link's own
    // path, which no lexical comparison with the index root catches. The
    // index is excluded whether it sits inside the walked root or beside it.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_created_dir_walk_never_admits_a_symlink_to_the_index() {
        for (case, root_below_workspace) in [("index inside", ""), ("index beside", "root")] {
            let dir = tempfile::TempDir::new().unwrap();
            let workspace = dir.path().canonicalize().unwrap();
            let root = workspace.join(root_below_workspace);
            let index = workspace.join("index");
            std::fs::create_dir_all(&root).unwrap();
            let mut settings = Settings {
                index_path: index.clone(),
                workspace_root: Some(workspace.clone()),
                ..Default::default()
            };
            settings.indexing.follow_links = true;
            let mut watcher = watcher_with(settings, &workspace, &root).await;
            let _log = record_recursive(&mut watcher);
            watcher.register_handler_roots().await;
            std::fs::create_dir_all(index.join("gen/1/tantivy")).unwrap();
            let new = root.join("new");
            let sub = new.join("sub");
            let alias = new.join("alias");
            let plain = new.join("plain");
            let shared = workspace.join("shared");
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::create_dir_all(&shared).unwrap();
            for file in [
                index.join("gen/1/a.py"),
                index.join("b.py"),
                shared.join("c.py"),
            ] {
                std::fs::write(file, "def f():\n    pass\n").unwrap();
            }
            std::os::unix::fs::symlink(&index, &alias).unwrap();
            std::os::unix::fs::symlink(index.join("b.py"), sub.join("b.py")).unwrap();
            // Control: links to anything but the index are still followed.
            std::os::unix::fs::symlink(&shared, &plain).unwrap();

            watcher.debouncer = Debouncer::new(0);
            settle_created_dir(&mut watcher, &new).await;

            assert!(
                watcher.admitted_dirs.contains(&plain),
                "{case}: link to an ordinary directory not admitted"
            );
            assert_eq!(
                watcher.debouncer.take_ready(),
                [plain.join("c.py")],
                "{case}: only files outside the index may be queued"
            );

            assert!(
                watcher.admitted_dirs.contains(&sub),
                "{case}: sub not admitted"
            );
            let admitted: Vec<_> = watcher.admitted_under(&alias).collect();
            assert!(
                admitted.is_empty(),
                "{case}: index storage admitted through the link: {admitted:?}"
            );
        }
    }

    #[tokio::test]
    async fn recursive_roots_prune_a_vanished_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let pkg = root.join("pkg");
        let deep = root.join("x/y/z");
        std::fs::create_dir_all(pkg.join("sub")).unwrap();
        std::fs::create_dir_all(&deep).unwrap();
        let mut watcher = watcher_over(&root, &root).await;
        let _log = record_recursive(&mut watcher);
        watcher.register_handler_roots().await;
        for dir in [pkg.clone(), pkg.join("sub"), deep.clone()] {
            watcher.registry.add_watch_dir(dir.clone());
            watcher.watch_directories(&[dir]);
        }

        std::fs::remove_dir_all(&pkg).unwrap();
        watcher.handle_event(created(&pkg)).await;
        assert!(watcher.debouncer.has_pending_removals());
        assert!(!watcher.admitted_dirs.contains(&pkg));
        assert!(!watcher.admitted_dirs.contains(&pkg.join("sub")));

        // Recreated at the same path under an ignore rule: membership
        // from before the removal must not admit it.
        std::fs::write(root.join(".codannaignore"), "pkg/\n").unwrap();
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("a.py"), "def a():\n    pass\n").unwrap();
        watcher.handle_event(created(&pkg)).await;
        assert!(!watcher.admitted_dirs.contains(&pkg));
        assert!(!watcher.admits(&pkg.join("a.py")));

        // A vanished ancestor of an admitted directory is a removal
        // observation even though neither it nor its parent is admitted.
        std::fs::remove_dir_all(root.join("x/y")).unwrap();
        assert!(watcher.admits(&root.join("x/y")));
        assert!(!watcher.admits(&root.join("x/other")));
    }

    // Pruning leaves the registry entry behind, so re-admission cannot
    // hang on `add_watch_dir` reporting the directory as new.
    #[tokio::test]
    async fn recursive_roots_readmit_a_recreated_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let pkg = root.join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        let mut watcher = watcher_over(&root, &root).await;
        let _log = record_recursive(&mut watcher);
        watcher.register_handler_roots().await;
        watcher.handle_event(created(&pkg)).await;
        settle_created_dir(&mut watcher, &pkg).await;
        assert!(watcher.admits(&pkg.join("a.py")));

        std::fs::remove_dir_all(&pkg).unwrap();
        watcher.handle_event(created(&pkg)).await;
        assert!(!watcher.admitted_dirs.contains(&pkg));

        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(pkg.join("a.py"), "def a():\n    pass\n").unwrap();
        watcher.handle_event(created(&pkg)).await;
        settle_created_dir(&mut watcher, &pkg).await;
        watcher.handle_index_reloaded().await;

        assert!(watcher.admits(&pkg.join("a.py")));
    }

    // Startup admits tracked-file parents only, so in `x/y/z` neither `x`
    // nor `x/y` is admitted. When `y` is removed and recreated (a branch
    // switch over a package-per-directory tree), the recreation is
    // observed only if an existing ancestor took over the admission.
    #[tokio::test]
    async fn recursive_roots_readmit_a_recreated_deep_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let deep = root.join("x/y/z");
        std::fs::create_dir_all(&deep).unwrap();
        let mut watcher = watcher_over(&root, &root).await;
        let _log = record_recursive(&mut watcher);
        watcher.register_handler_roots().await;
        watcher.registry.add_watch_dir(deep.clone());
        watcher.watch_directories(std::slice::from_ref(&deep));

        std::fs::remove_dir_all(root.join("x/y")).unwrap();
        watcher.handle_event(created(&deep)).await;
        watcher.handle_event(created(&root.join("x/y"))).await;

        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("a.py"), "def a():\n    pass\n").unwrap();
        watcher.handle_event(created(&root.join("x/y"))).await;
        settle_created_dir(&mut watcher, &root.join("x/y")).await;

        assert!(watcher.admits(&deep.join("a.py")));
    }

    // The surviving ancestor only recognizes a recreated directory. Ignore
    // rules can change with the removal (a branch switch that also ignores
    // `x/`), so it must not admit its direct-child files.
    #[tokio::test]
    async fn recursive_roots_surviving_ancestor_admits_no_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let deep = root.join("x/y/z");
        std::fs::create_dir_all(&deep).unwrap();
        let mut watcher = watcher_over(&root, &root).await;
        let _log = record_recursive(&mut watcher);
        watcher.register_handler_roots().await;
        watcher.registry.add_watch_dir(deep.clone());
        watcher.watch_directories(std::slice::from_ref(&deep));

        std::fs::write(root.join(".codannaignore"), "x/\n").unwrap();
        std::fs::remove_dir_all(root.join("x/y")).unwrap();
        watcher.handle_event(created(&deep)).await;
        std::fs::write(root.join("x/generated.py"), "def g():\n    pass\n").unwrap();
        assert!(!watcher.admits(&root.join("x/generated.py")));

        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("a.py"), "def a():\n    pass\n").unwrap();
        watcher.handle_event(created(&root.join("x/y"))).await;
        assert!(!watcher.admits(&deep.join("a.py")));
    }

    // `PathRegistry::rebuild` clears membership on every reload. The root
    // must not register again (FSEvents appends duplicates toward its
    // path limit), and a discovered directory with no indexed file must
    // stay admitted.
    #[tokio::test]
    async fn recursive_roots_survive_index_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let empty = root.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let mut watcher = watcher_over(&root, &root).await;
        let log = record_recursive(&mut watcher);
        watcher.register_handler_roots().await;
        watcher.handle_event(created(&empty)).await;
        settle_created_dir(&mut watcher, &empty).await;

        for _ in 0..3 {
            watcher.handle_index_reloaded().await;
        }

        assert_eq!(log.lock().unwrap().recursive, vec![root]);
        assert!(watcher.admits(&empty.join("first.py")));
    }

    /// Settle one created directory through the production coalescing lane:
    /// record it into `dir_debouncer` (zero window) and drain it with
    /// `process_pending_created_dirs`, the single place that walks and
    /// registers new subtrees.
    async fn settle_created_dir(watcher: &mut UnifiedWatcher, path: &Path) {
        watcher.dir_debouncer = Debouncer::new(0);
        watcher.dir_debouncer.record(path.to_path_buf());
        watcher.process_pending_created_dirs().await;
    }

    async fn watcher_over(dir: &Path, root: &Path) -> UnifiedWatcher {
        let settings = Settings {
            index_path: dir.join("index"),
            workspace_root: None,
            ..Default::default()
        };
        watcher_with(settings, dir, root).await
    }

    async fn watcher_with(mut settings: Settings, dir: &Path, root: &Path) -> UnifiedWatcher {
        settings
            .add_indexed_path(root.to_path_buf())
            .expect("register indexed path");
        let facade = Arc::new(RwLock::new(IndexFacade::new(Arc::new(settings)).unwrap()));
        let handler = CodeFileHandler::new(Arc::clone(&facade), dir.to_path_buf());
        handler.init_cache().await;
        let mut watcher = UnifiedWatcher::builder()
            .handler(handler)
            .broadcaster(Arc::new(NotificationBroadcaster::new(16)))
            .indexer(facade)
            .workspace_root(dir.to_path_buf())
            .build()
            .unwrap();
        // Tests pick the topology; the platform default would make the
        // per-directory tests pass or fail by host.
        watcher.recursive_roots = false;
        watcher
    }

    #[tokio::test]
    async fn unchanged_code_events_do_not_notify_but_edits_do() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let source = root.join("a.py");
        std::fs::write(&source, "def alpha():\n    pass\n").unwrap();
        let mut watcher = watcher_over(dir.path(), &root).await;
        let mut events = watcher.broadcaster.subscribe();

        watcher
            .execute_action(
                WatchAction::ReindexCode {
                    path: source.clone(),
                    created: true,
                },
                "code",
            )
            .await
            .unwrap();
        assert!(matches!(
            events.try_recv().unwrap(),
            FileChangeEvent::FileCreated { path } if path == source
        ));

        // Duplicate observations take the cached branch and emit no reindex
        // notification. This facade has no semantic search, so the snapshot
        // save that the cached branch also skips is not exercised here.
        for _ in 0..2 {
            watcher
                .execute_action(
                    WatchAction::ReindexCode {
                        path: source.clone(),
                        created: false,
                    },
                    "code",
                )
                .await
                .unwrap();
            assert!(matches!(
                events.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ));
        }

        std::fs::write(&source, "def beta():\n    pass\n").unwrap();
        watcher
            .execute_action(
                WatchAction::ReindexCode {
                    path: source.clone(),
                    created: false,
                },
                "code",
            )
            .await
            .unwrap();
        assert!(matches!(
            events.try_recv().unwrap(),
            FileChangeEvent::FileReindexed { path } if path == source
        ));
        let facade = watcher.facade.read().await;
        assert!(facade.find_symbols_by_name("alpha", None).is_empty());
        assert_eq!(facade.find_symbols_by_name("beta", None).len(), 1);
    }

    // A dir rename's from-side arrives as Modify(Name) on a path that no
    // longer exists, and no per-file events follow. A vanished path that
    // prefixes watched directories is a directory removal observation:
    // it must enter the removal wave, not fall to the unmatched trace.
    #[tokio::test]
    async fn vanished_watched_dir_records_a_removal_observation() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        std::fs::write(root.join("pkg/a.py"), "def a():\n    pass\n").unwrap();
        let canonical_root = root.canonicalize().unwrap();
        let pkg = canonical_root.join("pkg");

        let mut watcher = watcher_over(dir.path(), &root).await;
        watcher.registry.add_watch_dir(pkg.clone());

        std::fs::remove_dir_all(&pkg).unwrap();
        watcher
            .handle_event(Event {
                kind: EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
                paths: vec![pkg],
                attrs: Default::default(),
            })
            .await;

        assert!(
            watcher.debouncer.has_pending_removals(),
            "a vanished watched directory must record a removal observation"
        );
    }

    // A dir rename's to-side arrives as Modify(Name) on a path that IS a
    // directory -- never as Create. Disk truth decides the route: an
    // existing directory under a handler root runs created-directory
    // catch-up regardless of event kind.
    #[tokio::test]
    async fn existing_dir_routes_to_catchup_regardless_of_event_kind() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("pkg_renamed")).unwrap();
        std::fs::write(root.join("pkg_renamed/a.py"), "def a():\n    pass\n").unwrap();
        let canonical_root = root.canonicalize().unwrap();

        let mut watcher = watcher_over(dir.path(), &root).await;
        watcher.handler_roots = vec![canonical_root.clone()];

        watcher
            .handle_event(Event {
                kind: EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
                paths: vec![canonical_root.join("pkg_renamed")],
                attrs: Default::default(),
            })
            .await;

        // The fork coalesces created/renamed directories into `dir_debouncer`
        // (records at event time, batched walk deferred to the drain tick),
        // rather than walking inline. The routing still happens on any event
        // kind -- the directory is queued for catch-up, just not yet walked.
        assert!(
            watcher.dir_debouncer.has_pending(),
            "an existing directory must enter the created-directory catch-up debounce on any event kind"
        );
    }

    // inotify emits Access(Open) for every directory read, including
    // the catch-up walk's own opens; routing those into the directory
    // branch livelocks (walk emits Open, Open triggers walk), which
    // starves the debounce drain and silences every notification.
    // Access observes state and never changes it: dropped before any
    // routing. FSEvents emits no Access events, so only Linux
    // exercises this.
    #[tokio::test]
    async fn access_events_route_nowhere() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        std::fs::write(root.join("pkg/a.py"), "def a():\n    pass\n").unwrap();
        let canonical_root = root.canonicalize().unwrap();

        let mut watcher = watcher_over(dir.path(), &root).await;
        watcher.handler_roots = vec![canonical_root.clone()];

        watcher
            .handle_event(Event {
                kind: EventKind::Access(AccessKind::Open(AccessMode::Any)),
                paths: vec![canonical_root.join("pkg")],
                attrs: Default::default(),
            })
            .await;

        assert!(
            !watcher.debouncer.has_pending(),
            "an Access event on a directory must not enter catch-up"
        );
        assert!(
            !watcher.debouncer.has_pending_removals(),
            "an Access event must not record a removal observation"
        );
    }

    #[test]
    fn writer_lock_contention_is_classified_from_the_error_chain() {
        let contended = crate::IndexError::General(
            "Pipeline error: Storage error: Tantivy error: \
             Failed to acquire Lockfile: LockBusy. \
             Some(\"Failed to acquire index lock.\")"
                .to_string(),
        );
        assert!(is_writer_lock_contention(&contended));

        let unrelated = crate::IndexError::General("Pipeline error: parse failed".to_string());
        assert!(!is_writer_lock_contention(&unrelated));
    }

    #[test]
    fn deliver_event_returns_without_a_drainer() {
        let (tx, rx) = mpsc::unbounded_channel();
        let producer = std::thread::spawn(move || {
            for _ in 0..1000 {
                deliver_event(&tx, Ok(Event::new(EventKind::Any)));
            }
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !producer.is_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "a send parked with no drainer on the channel"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        producer.join().expect("producer thread completes");
        assert_eq!(rx.len(), 1000);
    }

    // Two-file python fixture under `root`: `caller` in use_mod.py calls
    // `callee` in pkg/mod.py. Returns the caller path the wave receives.
    fn write_call_fixture(root: &Path) -> PathBuf {
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        std::fs::write(root.join("pkg/__init__.py"), "").unwrap();
        std::fs::write(root.join("pkg/mod.py"), "def callee():\n    return 42\n").unwrap();
        let caller = root.join("use_mod.py");
        std::fs::write(
            &caller,
            "from pkg.mod import callee\n\ndef caller():\n    return callee()\n",
        )
        .unwrap();
        caller
    }

    // The wave holds the facade write guard across the batch sync and its
    // resolution, so no second writer can slip into the gap between them.
    // With another handle holding the index writer for the whole wave, the
    // sync is skipped as contention (not reported as a failure), the wave
    // returns, nothing is written, and the writer is free again afterwards.
    #[tokio::test]
    async fn removal_wave_skips_sync_quietly_when_the_writer_is_held_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().canonicalize().unwrap();
        let root = workspace.join("root");
        let caller = write_call_fixture(&root);
        let mut watcher = watcher_over(&workspace, &root).await;
        watcher.batch_sync_roots = vec![root.clone()];
        let facade = Arc::clone(&watcher.facade);
        let settings = Arc::clone(facade.read().await.settings());
        let other =
            DocumentIndex::new(facade.read().await.document_index().path(), &settings).unwrap();
        let output = LogBuffer::default();
        let writer = output.clone();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_ansi(false)
                .without_time()
                .with_max_level(tracing::Level::INFO)
                .with_writer(move || writer.clone())
                .finish(),
        );

        other.start_batch().unwrap();
        watcher.process_removal_wave(Vec::new(), vec![caller]).await;
        other.rollback_batch().unwrap();

        assert!(
            facade
                .read()
                .await
                .find_symbols_by_name("caller", None)
                .is_empty()
        );
        let text = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        assert!(
            text.contains("batch sync skipped"),
            "contention must be reported as a skip, log: {text}"
        );
        assert!(
            !text.contains("ERROR"),
            "contention must not be an error, log: {text}"
        );
    }

    // A root added by settings reload converges to the startup state:
    // the facade's settings, the eligibility roots, and the batch-sync
    // roots hold it, so files and directories created under it
    // afterwards are discovered.
    #[tokio::test]
    async fn settings_reload_added_root_is_eligible_and_watched() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().canonicalize().unwrap();
        let root_a = workspace.join("a");
        let root_b = workspace.join("b");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        std::fs::write(root_a.join("a1.py"), "def a1():\n    pass\n").unwrap();
        std::fs::write(root_b.join("b1.py"), "def b1():\n    pass\n").unwrap();
        let mut watcher = watcher_over(&workspace, &root_a).await;
        let _log = record_registrations(&mut watcher);

        watcher
            .execute_action(
                WatchAction::ReloadConfig {
                    added: vec![root_b.clone()],
                    removed: Vec::new(),
                },
                "config",
            )
            .await
            .unwrap();
        watcher.handle_index_reloaded().await;

        {
            let facade = watcher.facade.read().await;
            assert!(
                facade.settings().indexed_paths_cache.contains(&root_b),
                "facade settings lack the added root: {:?}",
                facade.settings().indexed_paths_cache
            );
            assert_eq!(facade.find_symbols_by_name("b1", None).len(), 1);
        }
        assert!(
            watcher.handler_roots.contains(&root_b),
            "handler roots: {:?}",
            watcher.handler_roots
        );
        assert!(
            watcher.batch_sync_roots.contains(&root_b),
            "batch sync roots: {:?}",
            watcher.batch_sync_roots
        );

        let created_file = root_b.join("b2.py");
        std::fs::write(&created_file, "def b2():\n    pass\n").unwrap();
        let handler = &watcher.handlers[0];
        assert!(handler.matches(&created_file));
        assert!(matches!(
            handler.on_modify(&created_file).await.unwrap(),
            WatchAction::ReindexCode { created: true, .. }
        ));

        let sub = root_b.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("b3.py"), "def b3():\n    pass\n").unwrap();
        settle_created_dir(&mut watcher, &sub).await;
        assert!(watcher.debouncer.has_pending());
    }

    /// A workspace with `root/pkg/a.py` indexed, and an outside directory
    /// holding its own `a.py`. The index keys files relative to the workspace.
    #[cfg(unix)]
    struct LinkFixture {
        _workspace: tempfile::TempDir,
        outside: tempfile::TempDir,
        root: PathBuf,
        watcher: UnifiedWatcher,
    }

    #[cfg(unix)]
    async fn link_fixture(follow_links: bool) -> LinkFixture {
        link_fixture_with(follow_links, true).await
    }

    /// `configured` sets `settings.workspace_root`; without it the index
    /// keys files by absolute path.
    #[cfg(unix)]
    async fn link_fixture_with(follow_links: bool, configured: bool) -> LinkFixture {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let dir = workspace.path().canonicalize().unwrap();
        let root = dir.join("root");
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        std::fs::write(root.join("pkg/a.py"), "def inside_marker():\n    pass\n").unwrap();
        std::fs::write(
            outside.path().join("a.py"),
            "def outside_marker():\n    pass\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.join("index"),
            workspace_root: configured.then(|| dir.clone()),
            ..Default::default()
        };
        settings.indexing.follow_links = follow_links;
        settings.add_indexed_path(root.clone()).unwrap();
        let mut facade = IndexFacade::new(Arc::new(settings)).unwrap();
        facade.index_directory(&root, false).unwrap();
        let facade = Arc::new(RwLock::new(facade));
        let handler = CodeFileHandler::new(Arc::clone(&facade), dir.clone());
        handler.init_cache().await;
        let watcher = UnifiedWatcher::builder()
            .handler(handler)
            .broadcaster(Arc::new(NotificationBroadcaster::new(16)))
            .indexer(facade)
            .workspace_root(dir)
            .build()
            .unwrap();

        LinkFixture {
            _workspace: workspace,
            outside,
            root,
            watcher,
        }
    }

    #[cfg(unix)]
    impl LinkFixture {
        fn replace_file_with_outside_link(&self) {
            let file = self.root.join("pkg/a.py");
            std::fs::remove_file(&file).unwrap();
            std::os::unix::fs::symlink(self.outside.path().join("a.py"), file).unwrap();
        }

        fn replace_parent_with_outside_link(&self) {
            let pkg = self.root.join("pkg");
            std::fs::rename(&pkg, self.root.with_file_name("moved_pkg")).unwrap();
            std::os::unix::fs::symlink(self.outside.path(), pkg).unwrap();
        }

        async fn modified(&mut self) {
            let file = self.root.join("pkg/a.py");
            self.watcher.process_modification(&file).await;
        }

        async fn has_symbol(&self, name: &str) -> bool {
            let facade = self.watcher.facade.read().await;
            !facade.find_symbols_by_name(name, None).is_empty()
        }

        async fn assert_nothing_indexed_from_the_link(&self) {
            assert!(
                !self.has_symbol("outside_marker").await,
                "the outside file must not be indexed"
            );
            assert!(
                !self.has_symbol("inside_marker").await,
                "the rows of the replaced file must be dropped"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_file_replaced_by_symlink_drops_rows_and_is_not_followed() {
        let mut fixture = link_fixture(false).await;
        assert!(fixture.has_symbol("inside_marker").await);

        fixture.replace_file_with_outside_link();
        fixture.modified().await;

        fixture.assert_nothing_indexed_from_the_link().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_parent_dir_replaced_by_symlink_is_not_followed() {
        let mut fixture = link_fixture(false).await;

        fixture.replace_parent_with_outside_link();
        fixture.modified().await;

        fixture.assert_nothing_indexed_from_the_link().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_followed_links_refuse_a_replacement_leaving_the_workspace() {
        let mut fixture = link_fixture(true).await;

        fixture.replace_file_with_outside_link();
        fixture.modified().await;

        fixture.assert_nothing_indexed_from_the_link().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_followed_links_refuse_a_parent_dir_leaving_the_workspace() {
        let mut fixture = link_fixture(true).await;

        fixture.replace_parent_with_outside_link();
        fixture.modified().await;

        fixture.assert_nothing_indexed_from_the_link().await;
    }

    /// An indexed root outside the workspace is keyed by absolute path, so a
    /// removal that canonicalizes through the new link would miss its rows.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_symlink_replacement_outside_the_workspace_root_drops_rows() {
        let workspace = tempfile::tempdir().unwrap();
        let library = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let dir = workspace.path().canonicalize().unwrap();
        let root = library.path().canonicalize().unwrap();
        let file = root.join("a.py");
        std::fs::write(&file, "def inside_marker():\n    pass\n").unwrap();
        std::fs::write(
            outside.path().join("a.py"),
            "def outside_marker():\n    pass\n",
        )
        .unwrap();

        let mut settings = Settings {
            index_path: dir.join("index"),
            workspace_root: Some(dir.clone()),
            ..Default::default()
        };
        settings.add_indexed_path(root.clone()).unwrap();
        let mut facade = IndexFacade::new(Arc::new(settings)).unwrap();
        facade.index_directory(&root, false).unwrap();
        let facade = Arc::new(RwLock::new(facade));
        let handler = CodeFileHandler::new(Arc::clone(&facade), dir.clone());
        handler.init_cache().await;
        let mut watcher = UnifiedWatcher::builder()
            .handler(handler)
            .broadcaster(Arc::new(NotificationBroadcaster::new(16)))
            .indexer(Arc::clone(&facade))
            .workspace_root(dir)
            .build()
            .unwrap();

        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(outside.path().join("a.py"), &file).unwrap();
        watcher.process_modification(&file).await;

        let facade = facade.read().await;
        assert!(
            facade
                .find_symbols_by_name("outside_marker", None)
                .is_empty()
        );
        assert!(
            facade
                .find_symbols_by_name("inside_marker", None)
                .is_empty()
        );
    }

    /// A removal wave journals observed paths, which are absolute and may be
    /// directories, while rows are stored relative to the workspace root.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_replayed_removals_drop_the_symbols_of_files_and_directories() {
        for removed in ["pkg/a.py", "pkg"] {
            let mut fixture = link_fixture(false).await;
            fixture.watcher.batch_sync_roots = vec![fixture.root.clone()];
            {
                let facade = fixture.watcher.facade.read().await;
                let index_path = facade.settings().index_path.clone();
                crate::storage::IndexPersistence::new(index_path)
                    .save_facade(&facade)
                    .unwrap();
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            std::fs::remove_dir_all(fixture.root.join("pkg")).unwrap();
            fixture
                .watcher
                .record_replay(fixture.root.join(removed), ReplayKind::Remove, false);
            fixture.watcher.served_generation = None;

            fixture.watcher.replay_journal_for_new_generation().await;

            let facade = fixture.watcher.facade.read().await;
            assert!(
                facade
                    .find_symbols_by_name("inside_marker", None)
                    .is_empty(),
                "replayed removal of {removed} must drop its symbols"
            );
        }
    }

    /// Replay skips the handlers, so a journaled reindex of a path that has
    /// since become a symlink must be turned into a removal.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_journal_replay_does_not_index_through_a_symlink() {
        let mut fixture = link_fixture(false).await;
        let index_path = fixture
            .watcher
            .facade
            .read()
            .await
            .settings()
            .index_path
            .clone();
        {
            let facade = fixture.watcher.facade.read().await;
            crate::storage::IndexPersistence::new(index_path)
                .save_facade(&facade)
                .unwrap();
            let marker = facade
                .index_layout()
                .complete_marker(facade.generation_id());
            assert!(marker.exists(), "replay needs a COMPLETE marker");
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        fixture.replace_file_with_outside_link();
        fixture
            .watcher
            .record_replay(PathBuf::from("root/pkg/a.py"), ReplayKind::Reindex, false);
        fixture.watcher.served_generation = None;

        fixture.watcher.replay_journal_for_new_generation().await;

        fixture.assert_nothing_indexed_from_the_link().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_symlink_replacement_without_workspace_root_drops_rows() {
        let mut fixture = link_fixture_with(false, false).await;
        assert!(fixture.has_symbol("inside_marker").await);

        fixture.replace_file_with_outside_link();
        fixture.modified().await;

        fixture.assert_nothing_indexed_from_the_link().await;
    }

    /// A bare relative file name has an empty parent, which cannot stand in
    /// for the containment root.
    #[tokio::test]
    async fn test_replay_of_a_bare_file_name_without_workspace_root_reindexes() {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = Settings {
            index_path: dir.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.indexing.follow_links = true;
        let facade = IndexFacade::new(Arc::new(settings)).unwrap();
        let watcher = UnifiedWatcher::builder()
            .broadcaster(Arc::new(NotificationBroadcaster::new(16)))
            .indexer(Arc::new(RwLock::new(facade)))
            .workspace_root(dir.path().to_path_buf())
            .build()
            .unwrap();

        // Cargo runs tests from the package root, so this file exists.
        let action = watcher
            .replay_action(ReplayEntry {
                path: PathBuf::from("Cargo.toml"),
                kind: ReplayKind::Reindex,
                created: false,
                at: std::time::SystemTime::now(),
            })
            .await;

        assert!(
            matches!(action, Some(WatchAction::ReindexCode { .. })),
            "got {action:?}"
        );
    }
}
