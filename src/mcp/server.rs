//! CodeIntelligenceServer: construction, server plumbing, custom requests.

use rmcp::model::ErrorData as McpError;
use rmcp::model::*;
use rmcp::{
    ServerHandler,
    handler::server::router::tool::ToolRouter,
    service::{Peer, RequestContext, RoleServer, ServiceError},
    tool_handler,
};
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock};

use crate::Settings;
use crate::documents::{DocumentStore, DocumentStoreSlot};
use crate::indexing::facade::IndexFacade;

/// Serializes every test in the crate that drives a real
/// `ReindexHandles::run` walk, whether directly or via `run_reindex`/
/// `run_reindex_for_test`/`reindex_locked`, across module boundaries.
///
/// `indexing::facade::arm_fail_after_walk_for_test` is keyed by index root,
/// so an unrelated test's walk can no longer consume (or trip over) another
/// test's injected failure; this lock now only keeps the tests that arm it,
/// or that assert on timing across a real walk, from overlapping each
/// other. Reindex-driving tests live in multiple modules (`mcp::server`,
/// `watcher::hot_reload`, `indexing::facade`) that all run concurrently
/// under `cargo test`'s default parallelism, so a module-local lock would
/// not do. Every such test, in every module,
/// acquires this single crate-wide lock for its full duration before
/// touching the reindex machinery. Defined here (rather than in
/// `indexing::facade`, where the failure-injection flag itself lives)
/// because this module owns the majority of the reindex-driving tests that
/// need it; other modules reach it via this fully qualified path.
#[cfg(test)]
pub(crate) static REINDEX_TEST_SERIAL: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Generate guidance for MCP tool responses
pub(crate) fn generate_mcp_guidance(
    settings: &Settings,
    tool: &str,
    result_count: usize,
) -> Option<String> {
    use crate::io::guidance_engine::generate_guidance_from_config;
    generate_guidance_from_config(&settings.guidance, tool, None, result_count)
}

/// Format a Unix timestamp as relative time (e.g., "2 hours ago")
pub fn format_relative_time(timestamp: u64) -> String {
    use chrono::{DateTime, Utc};

    let now = Utc::now();
    let then = DateTime::from_timestamp(timestamp as i64, 0).unwrap_or_else(Utc::now);

    let diff = (now.timestamp() - then.timestamp()) as u64;

    if diff < 60 {
        "just now".to_string()
    } else if diff < 3600 {
        let mins = diff / 60;
        format!("{} minute{} ago", mins, if mins == 1 { "" } else { "s" })
    } else if diff < 86400 {
        let hours = diff / 3600;
        format!("{} hour{} ago", hours, if hours == 1 { "" } else { "s" })
    } else if diff < 604800 {
        let days = diff / 86400;
        format!("{} day{} ago", days, if days == 1 { "" } else { "s" })
    } else {
        // For older dates, show the actual formatted date
        then.format("%Y-%m-%d").to_string()
    }
}

#[derive(Clone)]
pub struct CodeIntelligenceServer {
    pub facade: Arc<RwLock<IndexFacade>>,
    /// Lazily filled; shared across sessions when built via
    /// [`Self::with_document_store_slot`].
    pub document_store: Arc<DocumentStoreSlot>,
    tool_router: ToolRouter<Self>,
    pub(super) peer: Arc<Mutex<Option<Peer<RoleServer>>>>,
    broadcaster: Option<Arc<crate::mcp::notifications::NotificationBroadcaster>>,
    /// Whether the serve path's unified file watcher actually started for
    /// this server. Set once via [`Self::with_file_watch`] and not updated
    /// after startup; `None` ("unknown") until then, because no constructor
    /// here starts a watcher itself and a bare server (e.g. the CLI one-shot
    /// path) has no way to know whether another process is watching.
    file_watch: Option<bool>,
}

impl CodeIntelligenceServer {
    /// The single composition of every `#[tool_router]` block; new routers
    /// are added here and nowhere else.
    pub(crate) fn full_tool_router() -> ToolRouter<Self> {
        Self::symbols_router() + Self::search_router() + Self::admin_router()
    }

    pub fn new(facade: IndexFacade) -> Self {
        Self {
            facade: Arc::new(RwLock::new(facade)),
            document_store: Arc::new(DocumentStoreSlot::new()),
            tool_router: Self::full_tool_router(),
            peer: Arc::new(Mutex::new(None)),
            broadcaster: None,
            file_watch: None,
        }
    }

    /// Create server from an already-loaded facade (most efficient)
    pub fn from_facade(facade: Arc<RwLock<IndexFacade>>) -> Self {
        Self {
            facade,
            document_store: Arc::new(DocumentStoreSlot::new()),
            tool_router: Self::full_tool_router(),
            peer: Arc::new(Mutex::new(None)),
            broadcaster: None,
            file_watch: None,
        }
    }

    /// Create server with existing facade and settings (for HTTP server)
    pub fn new_with_facade(facade: Arc<RwLock<IndexFacade>>, _settings: Arc<Settings>) -> Self {
        Self {
            facade,
            document_store: Arc::new(DocumentStoreSlot::new()),
            tool_router: Self::full_tool_router(),
            peer: Arc::new(Mutex::new(None)),
            broadcaster: None,
            file_watch: None,
        }
    }

    /// Wire the watch-lane broadcaster; enables `subscriptions/listen`.
    pub fn with_broadcaster(
        mut self,
        broadcaster: Arc<crate::mcp::notifications::NotificationBroadcaster>,
    ) -> Self {
        self.broadcaster = Some(broadcaster);
        self
    }

    /// Record whether a file watcher is active for this server instance;
    /// reflected in `get_info()`'s instructions so agents know whether
    /// source edits are picked up automatically or require a manual
    /// `reindex`.
    pub fn with_file_watch(mut self, active: bool) -> Self {
        self.file_watch = Some(active);
        self
    }

    /// Whether this server instance has a file watcher active, as captured
    /// via [`Self::with_file_watch`]. Exposed for `get_index_info`
    /// (`crate::mcp::tools::search`), which is outside `file_watch`'s
    /// module-privacy scope. `None` means the state is unknown.
    pub(crate) fn file_watch(&self) -> Option<bool> {
        self.file_watch
    }

    /// Add document store for document search capability
    pub fn with_document_store(mut self, store: DocumentStore) -> Self {
        self.document_store = Arc::new(DocumentStoreSlot::filled(Arc::new(RwLock::new(store))));
        self
    }

    /// Add document store from existing Arc (for sharing with watcher)
    pub fn with_document_store_arc(mut self, store: Arc<RwLock<DocumentStore>>) -> Self {
        self.document_store = Arc::new(DocumentStoreSlot::filled(store));
        self
    }

    /// Share a document-store slot (e.g. one slot across HTTP sessions) so a
    /// store that appears after startup is picked up by every session.
    pub fn with_document_store_slot(mut self, slot: Arc<DocumentStoreSlot>) -> Self {
        self.document_store = slot;
        self
    }

    /// Get a reference to the facade Arc for external management (e.g., hot-reload)
    pub fn get_facade_arc(&self) -> Arc<RwLock<IndexFacade>> {
        self.facade.clone()
    }
}

/// Cache lifetime for list results. The tool list is static per
/// binary; `toolsListChanged` covers upgrades.
pub(crate) const LIST_CACHE_TTL_MS: u64 = 3_600_000;

/// Build a complete, privately cacheable `tools/list` result.
pub(crate) fn list_tools_result(tools: Vec<Tool>) -> ListToolsResult {
    ListToolsResult {
        result_type: Some(ResultType::COMPLETE),
        tools,
        meta: None,
        next_cursor: None,
        ttl_ms: Some(LIST_CACHE_TTL_MS),
        cache_scope: Some(CacheScope::Private),
    }
}

/// Build the server info advertised at `initialize`. `file_watch` is
/// `None` when the watch state is unknown (e.g. a proxy answering locally).
pub(crate) fn codanna_server_info(file_watch: Option<bool>) -> ServerConfig {
    let watch_sentence = match file_watch {
        Some(true) => {
            "A file watcher is active for this server, so on-disk source changes - including uncommitted edits and new files - are picked up automatically after a short debounce; this is not instant, so a read immediately after an edit can still race the watcher. "
        }
        Some(false) => {
            "No file watcher is active for this server, so edits made after the index was built are not picked up until you call the 'reindex' tool. "
        }
        None => {
            "Whether source edits are picked up without a manual reindex depends on how the backing server was started; call 'get_index_info' to see the current file-watch state, and use the 'reindex' tool if the index looks stale. "
        }
    };
    let freshness_clause = format!(
        "INDEX FRESHNESS: 'find_symbol', 'search_symbols', 'get_file_outline', and 'read_symbol' report what is in the index; they are not approximations. \
        'read_symbol' refuses to return a span whose file has changed on disk since indexing (STALE_INDEX error, detected via a SHA256 hash comparison) - reindex if you hit it. \
        {watch_sentence}\
        Call 'get_index_info' to check index health and the current file-watch state rather than assuming the index is stale. "
    );
    ServerConfig::new(
        ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .enable_resources_list_changed()
            .enable_resources_subscribe()
            .build(),
    )
    .with_server_info(
        Implementation::new("codanna", env!("CARGO_PKG_VERSION"))
            .with_title("Codanna Code Intelligence")
            .with_website_url("https://github.com/bartolli/codanna"),
    )
    .with_instructions(format!(
        "This server provides code intelligence tools for analyzing this codebase. \
        WORKFLOW: Start with 'semantic_search_with_context' or 'semantic_search_docs' to anchor on the right files and APIs - they provide the highest-quality context. \
        Then use 'find_symbol' and 'search_symbols' to lock onto exact files and kinds. \
        'get_calls', 'find_callers', and 'analyze_impact' report call edges resolved statically at index time; an edge is only recorded when its target resolves unambiguously, so calls via dynamic dispatch (trait objects/interfaces), callbacks/closures, macro-generated code, or ambiguous same-named symbols may be missing, and common names can occasionally resolve to the wrong target. An empty or short result means no statically resolved edge was found - it is not evidence that the index is stale or that other tools are unreliable. To confirm, read the code or narrow the query (unique names, symbol_id, kind filters). \
        {freshness_clause}\
        Use 'search_documents' to find relevant project documentation (markdown files). \
        Use 'get_index_info' to understand what's indexed. \
        OUTPUT FORMAT: every tool above accepts an optional `output_format` parameter, \
        either \"text\" (the default, human-readable) or \"json\" (a single machine-readable \
        content block containing a schema_version-tagged envelope with status \
        success/not_found/ambiguous/error and a typed `data` payload). Use \"json\" when \
        you need to parse results programmatically rather than read prose."
    ))
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for CodeIntelligenceServer {
    // Suppresses the tool_handler-generated list_tools, which leaves
    // ttl_ms/cache_scope unset; 2026-07-28 requires both on list results.
    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::ListToolsResult, rmcp::ErrorData> {
        Ok(list_tools_result(self.tool_router.list_all()))
    }

    // The watch lane emits resource-level changes only; tool and prompt
    // categories are never accepted.
    fn accepted_subscription_filter(
        &self,
        requested: &rmcp::model::SubscriptionFilter,
    ) -> Option<rmcp::model::SubscriptionFilter> {
        let mut accepted = requested.clone();
        accepted.tools_list_changed = None;
        accepted.prompts_list_changed = None;
        Some(accepted)
    }

    async fn listen(
        &self,
        context: rmcp::service::SubscriptionContext,
    ) -> Result<(), rmcp::ErrorData> {
        use rmcp::service::SubscriptionSendError;
        use tokio::sync::broadcast::error::RecvError;

        let Some(broadcaster) = self.broadcaster.as_ref() else {
            // No watch lane wired (serve without file watching): hold the
            // stream open until the client cancels; nothing will flow.
            context.cancelled().await;
            return Ok(());
        };
        let mut events = broadcaster.subscribe();
        let sink = context.sink();

        loop {
            let send_result = tokio::select! {
                _ = context.cancelled() => break,
                event = events.recv() => match event {
                    Ok(crate::mcp::notifications::FileChangeEvent::FileReindexed { path }) => {
                        sink.notify_resource_updated(crate::mcp::notifications::resource_uri(&path)).await
                    }
                    Ok(_) => sink.notify_resource_list_changed().await,
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                },
            };
            match send_result {
                Ok(()) => {}
                // The client did not opt in to this category or URI;
                // the filter is doing its job, keep the stream open.
                Err(SubscriptionSendError::NotificationNotAccepted(_)) => {}
                Err(SubscriptionSendError::SubscriptionClosed) => break,
                Err(e) => {
                    tracing::debug!(target: "mcp", "listen send failed: {e}");
                    break;
                }
            }
        }
        Ok(())
    }

    fn get_info(&self) -> ServerConfig {
        codanna_server_info(self.file_watch)
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        // Register client capabilities (required for MCP handshake)
        if context.peer.peer_info().is_none() {
            context.peer.set_peer_info(request);
        }

        // Store the peer reference for sending notifications
        let mut peer_guard = self.peer.lock().await;
        *peer_guard = Some(context.peer.clone());

        // Return the server info
        Ok(self.get_info())
    }

    async fn on_custom_request(
        &self,
        request: CustomRequest,
        _context: RequestContext<RoleServer>,
    ) -> Result<CustomResult, McpError> {
        match request.method.as_str() {
            "requests/codanna/force-reindex" => self.handle_force_reindex(request).await,
            "requests/codanna/index-stats" => self.handle_index_stats().await,
            _ => Err(McpError::new(
                ErrorCode::METHOD_NOT_FOUND,
                format!("Unknown method: {}", request.method),
                None,
            )),
        }
    }
}

/// Outcome of a [`CodeIntelligenceServer::run_reindex`] call, including
/// timing. Built once inside `run_reindex` and shared by every caller (the
/// `force-reindex` custom request, the `reindex` MCP tool, and the CLI's
/// JSON `reindex` path) so each one doesn't independently wrap
/// `Instant::now()`/`elapsed()` around the call and risk drifting on the
/// duration type (a prior copy used `u64` while others used `u128`). Callers
/// format their own output shape from these fields; this type does not
/// change any external JSON output shape.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ReindexRunOutcome {
    pub reindexed: usize,
    pub symbols: usize,
    pub files_failed: usize,
    pub paths_failed: usize,
    pub duration_ms: u128,
    pub documents: Option<DocReindexTotals>,
}

/// Aggregated document-collection reindex totals, produced by
/// `CodeIntelligenceServer::run_document_reindex` when a reindex request
/// asks for `documents: true`. All-`usize` and `Copy` so it can live inline
/// inside `ReindexRunOutcome` without breaking that type's `Copy` bound
/// (`Option<T>` is `Copy` iff `T` is `Copy`).
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct DocReindexTotals {
    /// Number of configured document collections processed.
    pub collections: usize,
    /// Number of files processed across all processed collections.
    pub files_processed: usize,
    /// Number of chunks created across all processed collections.
    pub chunks_created: usize,
    /// Number of chunks removed (from changed/deleted files) across all
    /// processed collections.
    pub chunks_removed: usize,
}

// Custom request handlers
impl CodeIntelligenceServer {
    /// Handle force-reindex request
    async fn handle_force_reindex(&self, request: CustomRequest) -> Result<CustomResult, McpError> {
        let params = request.params.as_ref().and_then(|p| p.as_object());
        let (paths, force, documents) = crate::mcp::requests::ReindexRequest::parse_args(params)
            .map_err(|e| McpError::new(ErrorCode::INVALID_PARAMS, e.to_string(), None))?;

        let outcome = self.run_reindex(paths, force, documents).await?;

        Ok(CustomResult(serde_json::json!({
            "reindexed": outcome.reindexed,
            "symbols": outcome.symbols,
            "files_failed": outcome.files_failed,
            "paths_failed": outcome.paths_failed,
            "duration_ms": outcome.duration_ms,
            "documents": outcome.documents
        })))
    }

    /// Run a reindex over the given paths (or all indexed_paths from settings if None),
    /// rebuilding from scratch (rather than incrementally) when `force` is true.
    ///
    /// For `paths: None`, a force reindex builds a fresh generation off to the
    /// side and only atomically publishes-and-swaps it in once complete;
    /// concurrent readers keep serving the current generation throughout and
    /// never observe a partial or empty index. The older "clear-then-rebuild
    /// is not atomic" caveat still applies to `paths: Some(..)`, which remains
    /// an in-place, per-file-granularity update and is not atomic across the
    /// whole set of paths.
    pub(crate) async fn run_reindex(
        &self,
        paths: Option<Vec<String>>,
        force: bool,
        documents: bool,
    ) -> Result<ReindexRunOutcome, McpError> {
        self.run_reindex_with_phase2_signal(paths, force, documents, None)
            .await
    }

    /// Test-only entry point that fires `phase2_started` the moment the
    /// write-lock-held phase 1 (optional clear + handle snapshot) has
    /// completed and the write guard has been dropped, i.e. immediately
    /// before the off-lock phase 2 walk is kicked off. Lets a test wait
    /// for the reindex task to have actually released the write lock
    /// before sampling `try_read`/`try_write`, rather than racing the
    /// task's own scheduling.
    #[cfg(test)]
    pub(crate) async fn run_reindex_for_test(
        &self,
        paths: Option<Vec<String>>,
        force: bool,
        phase2_started: tokio::sync::oneshot::Sender<()>,
    ) -> Result<ReindexRunOutcome, McpError> {
        self.run_reindex_with_phase2_signal(paths, force, false, Some(phase2_started))
            .await
    }

    async fn run_reindex_with_phase2_signal(
        &self,
        paths: Option<Vec<String>>,
        force: bool,
        documents: bool,
        #[cfg_attr(not(test), allow(unused_variables))] phase2_started: Option<
            tokio::sync::oneshot::Sender<()>,
        >,
    ) -> Result<ReindexRunOutcome, McpError> {
        let start = std::time::Instant::now();

        // Bounds the number of explicitly-passed paths only (protects against
        // unbounded request payloads); it must never silently skip files
        // discovered while walking a given path/directory.
        const MAX_REINDEX_PATHS: usize = 1024;
        if let Some(paths) = &paths
            && paths.len() > MAX_REINDEX_PATHS
        {
            return Err(McpError::new(
                ErrorCode::INVALID_PARAMS,
                format!(
                    "Too many paths requested for reindex: {} (max {MAX_REINDEX_PATHS})",
                    paths.len()
                ),
                None,
            ));
        }

        // Reject explicit paths outside the configured workspace root before
        // any work runs. Client-supplied `paths` are otherwise passed
        // straight to `index_file`/`index_directory` with no containment
        // check, letting a request walk/parse arbitrary host files (e.g.
        // "/etc", "../../..") into the index. A brief read lock is enough
        // here since only `settings()` is needed; this runs before the
        // write-lock-held phase 1 below and before the off-lock walk.
        if let Some(paths) = &paths {
            let workspace_root = {
                let indexer = self.facade.read().await;
                indexer
                    .settings()
                    .effective_root()
                    .map(std::path::Path::to_path_buf)
            };

            // `canonicalize()` is a blocking syscall; offload the
            // containment check to `spawn_blocking` to match the rest
            // of this function, which never does blocking I/O directly
            // on the async task (see the off-lock walk below).
            let paths_to_check = paths.clone();
            tokio::task::spawn_blocking(move || {
                // With no configured root, confine to the current directory
                // rather than accepting any host path.
                let (workspace_root, hint) = match workspace_root {
                    Some(root) => (root, ""),
                    None => (
                        std::env::current_dir().map_err(|e| {
                            McpError::new(
                                ErrorCode::INTERNAL_ERROR,
                                format!("Failed to read the current directory: {e}"),
                                None,
                            )
                        })?,
                        "; no `workspace_root` is configured, so paths are confined to the current directory; set `workspace_root` to widen this",
                    ),
                };

                let canonical_root = workspace_root.canonicalize().map_err(|e| {
                    McpError::new(
                        ErrorCode::INTERNAL_ERROR,
                        format!(
                            "Failed to canonicalize workspace root {}: {e}",
                            workspace_root.display()
                        ),
                        None,
                    )
                })?;

                for path in &paths_to_check {
                    let canonical = std::path::Path::new(path).canonicalize().map_err(|e| {
                        McpError::new(
                            ErrorCode::INVALID_PARAMS,
                            format!("Invalid reindex path '{path}': {e}"),
                            None,
                        )
                    })?;

                    if !canonical.starts_with(&canonical_root) {
                        return Err(McpError::new(
                            ErrorCode::INVALID_PARAMS,
                            format!(
                                "Reindex path '{path}' is outside the workspace root ({}) and was rejected{hint}",
                                canonical_root.display()
                            ),
                            None,
                        ));
                    }
                }

                Ok(())
            })
            .await
            .map_err(|e| {
                McpError::new(
                    ErrorCode::INTERNAL_ERROR,
                    format!("path containment check task panicked: {e}"),
                    None,
                )
            })??;
        }

        // The 3-phase orchestration (brief write lock -> off-lock walk ->
        // brief write lock) lives in `indexing::reindex_locked` so
        // both this handler and the file-watcher's catch-up path share the
        // same phase-ordering guarantee.
        let outcome = crate::indexing::reindex_locked(
            &self.facade,
            paths,
            force,
            self.broadcaster.as_deref(),
            None,
            phase2_started,
        )
        .await
        .map_err(|e| match e {
            // Reindex contention is a client-visible, retryable
            // condition (another full reindex is already holding the
            // gate), not an internal fault -- surface it as
            // INVALID_REQUEST with the recovery guidance attached
            // rather than flattening it into INTERNAL_ERROR alongside
            // genuine server-side failures.
            crate::IndexError::ReindexInProgress => McpError::new(
                ErrorCode::INVALID_REQUEST,
                // `recovery_suggestions()` entries carry no trailing
                // punctuation, so join them as their own sentences
                // rather than a bare space that runs them together.
                format!("{e}. {}.", e.recovery_suggestions().join(". ")),
                None,
            ),
            // Same reasoning as `ReindexInProgress` above: this is a
            // client-side configuration condition (no rebuild source
            // configured, or every configured path has gone stale) with
            // concrete recovery steps, not a server fault.
            // INTERNAL_ERROR tells an agent to retry or give up;
            // INVALID_REQUEST + "Run 'codanna index <path>'" tells it
            // what to do instead.
            crate::IndexError::ReindexHasNothingToRebuild => McpError::new(
                ErrorCode::INVALID_REQUEST,
                format!("{e}. {}.", e.recovery_suggestions().join(". ")),
                None,
            ),
            // An unseeded build refused to publish because a root walk
            // failed. Changing the request cannot fix this, so it stays
            // INTERNAL_ERROR, but the recovery steps are folded in so an
            // agent learns the served index is intact and what to check.
            crate::IndexError::ReindexWalkFailed { .. } => McpError::new(
                ErrorCode::INTERNAL_ERROR,
                format!(
                    "Reindex failed: {e}. {}.",
                    e.recovery_suggestions().join(". ")
                ),
                None,
            ),
            other => McpError::new(
                ErrorCode::INTERNAL_ERROR,
                format!("Reindex failed: {other}"),
                None,
            ),
        })?;

        let documents = if documents {
            Some(self.run_document_reindex().await?)
        } else {
            None
        };

        Ok(ReindexRunOutcome {
            reindexed: outcome.reindexed,
            symbols: outcome.symbol_count,
            files_failed: outcome.files_failed,
            paths_failed: outcome.paths_failed,
            duration_ms: start.elapsed().as_millis(),
            documents,
        })
    }

    /// Reindex every document collection configured in `settings.documents`,
    /// discovering new/changed/removed files per collection (the same
    /// change-detection `DocumentStore::index_collection` uses for
    /// `codanna documents index`), and aggregate the resulting
    /// [`crate::documents::IndexStats`] into a single [`DocReindexTotals`].
    ///
    /// Requires a document store to already be configured on this server
    /// (`self.document_store`, loaded lazily from `settings.documents` -- see
    /// `crate::documents::load_from_settings`). A
    /// collection sync failure is surfaced as an error naming the failing
    /// collection rather than logged and skipped: silently dropping a
    /// document-sync failure would let a `reindex documents:true` caller
    /// believe every collection is up to date when one silently isn't.
    async fn run_document_reindex(&self) -> Result<DocReindexTotals, McpError> {
        let settings = {
            let indexer = self.facade.read().await;
            std::sync::Arc::clone(indexer.settings())
        };

        let documents_enabled = settings.documents.enabled;
        let Some(store_arc) = self.document_store.resolve(settings.clone()).await else {
            let message = if documents_enabled {
                "Document reindex not available (no indexed collections, or the store failed to load; see server log). \
                Run 'codanna documents index'; the running server picks it up on the next call."
            } else {
                "Document reindex requested but documents are disabled. \
                Enable `[documents] enabled = true` and configure a collection, \
                then restart the MCP server."
            };
            return Err(McpError::new(
                ErrorCode::INVALID_PARAMS,
                message.to_string(),
                None,
            ));
        };

        let mut totals = DocReindexTotals {
            collections: 0,
            files_processed: 0,
            chunks_created: 0,
            chunks_removed: 0,
        };

        // The write guard is scoped per-collection (acquired and dropped
        // inside the loop body) rather than held once across the whole loop,
        // so a slow collection (file I/O, tantivy commit, embedding
        // generation) does not hold the exclusive lock for the other
        // collections' worth of work too -- readers get a chance to
        // interleave between collections instead of being blocked for the
        // entire reindex.
        for (name, config) in &settings.documents.collections {
            // `index_collection` performs blocking file I/O, tantivy commits,
            // and embedding generation, so the owned write guard is moved
            // into `spawn_blocking` (mirroring `reindex_locked` in
            // `indexing/facade.rs`) rather than doing that work directly on
            // the async worker while the write lock is held.
            let owned_guard = Arc::clone(&store_arc).write_owned().await;
            let config = config.clone();
            let defaults = settings.documents.defaults.clone();
            let name_owned = name.clone();
            let stats = tokio::task::spawn_blocking(move || {
                let mut store = owned_guard;
                store.index_collection(&name_owned, &config, &defaults)
            })
            .await
            .map_err(|e| {
                McpError::new(
                    ErrorCode::INTERNAL_ERROR,
                    format!(
                        "Document reindex failed for collection '{name}': {}",
                        crate::utils::describe_join_error(&e)
                    ),
                    None,
                )
            })?
            .map_err(|e| {
                McpError::new(
                    ErrorCode::INTERNAL_ERROR,
                    format!("Document reindex failed for collection '{name}': {e}"),
                    None,
                )
            })?;

            totals.collections += 1;
            totals.files_processed += stats.files_processed;
            totals.chunks_created += stats.chunks_created;
            totals.chunks_removed += stats.chunks_removed;
        }

        Ok(totals)
    }

    /// Handle index-stats request
    async fn handle_index_stats(&self) -> Result<CustomResult, McpError> {
        let indexer = self.facade.read().await;

        let semantic = if let Some(metadata) = indexer.get_semantic_metadata() {
            let live_count = indexer.semantic_search_embedding_count();
            serde_json::json!({
                "enabled": true,
                "model": metadata.model_name,
                "embeddings": live_count,
                "dimensions": metadata.dimension
            })
        } else {
            serde_json::json!({
                "enabled": false
            })
        };

        Ok(CustomResult(serde_json::json!({
            "symbols": indexer.symbol_count(),
            "files": indexer.file_count(),
            "relationships": indexer.relationship_count(),
            "semantic": semantic
        })))
    }

    /// Send a custom notification to the connected client
    pub async fn notify_custom(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<(), ServiceError> {
        let peer_guard = self.peer.lock().await;
        if let Some(peer) = peer_guard.as_ref() {
            peer.send_notification(ServerNotification::CustomNotification(
                CustomNotification::new(method, Some(params)),
            ))
            .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;
    use std::time::Duration;

    #[test]
    fn test_full_tool_router_lists_exactly_the_known_tools() {
        let mut names: Vec<String> = CodeIntelligenceServer::full_tool_router()
            .list_all()
            .iter()
            .map(|t| t.name.to_string())
            .collect();
        names.sort();
        let mut expected: Vec<String> = [
            "find_symbol",
            "find_symbols",
            "get_calls",
            "find_callers",
            "analyze_impact",
            "get_index_info",
            "search_symbols",
            "semantic_search_docs",
            "semantic_search_with_context",
            "search_documents",
            "reindex",
            "get_file_outline",
            "read_symbol",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        expected.sort();
        assert_eq!(names, expected);
    }

    #[test]
    fn test_server_info_unknown_watch_is_neutral() {
        let info = codanna_server_info(None);
        assert!(info.capabilities.tools.is_some());
        let resources = info
            .capabilities
            .resources
            .as_ref()
            .expect("resources capability advertised");
        assert_eq!(resources.list_changed, Some(true));
        let text = info.instructions.expect("instructions present");
        assert!(text.contains("get_index_info"));
        assert!(!text.contains("No file watcher is active"));
    }

    #[test]
    fn test_server_info_known_watch_states_keep_their_sentences() {
        let on = codanna_server_info(Some(true))
            .instructions
            .expect("instructions present");
        assert!(on.contains("A file watcher is active for this server"));
        let off = codanna_server_info(Some(false))
            .instructions
            .expect("instructions present");
        assert!(off.contains("No file watcher is active for this server"));
    }

    #[test]
    fn test_list_tools_result_sets_cache_metadata() {
        let result = list_tools_result(Vec::new());
        assert_eq!(result.result_type, Some(ResultType::COMPLETE));
        assert_eq!(result.ttl_ms, Some(LIST_CACHE_TTL_MS));
        assert_eq!(result.cache_scope, Some(CacheScope::Private));
        assert!(result.next_cursor.is_none());
    }

    // `REINDEX_TEST_SERIAL` (crate-wide serialization lock for
    // reindex-driving tests, defined above `mod tests`) is brought in by
    // `use super::*`. `watcher::hot_reload`'s reindex-driving test acquires
    // the same lock via `crate::mcp::server::REINDEX_TEST_SERIAL`.

    /// Terminal-state / provenance regression for `run_reindex`'s off-lock
    /// phase 2 walk. `run_reindex` is `pub(crate)` and the facade lives
    /// behind `Arc<RwLock<IndexFacade>>` on the server, so only an in-module
    /// test can reach it directly (tests/ integration cannot).
    ///
    /// The 3-phase orchestration under test here now lives in
    /// `indexing::reindex_locked`; this handler is a thin wrapper
    /// around it, but the discriminating behavior (write lock released
    /// before the off-lock walk) is unchanged and still exercised via
    /// `run_reindex_for_test`.
    ///
    /// Drives a force reindex over a non-trivial fixture (many source
    /// files) and asserts a read guard is repeatedly acquirable via
    /// `try_read()` while the reindex is still in flight. This is the
    /// discriminating check: a long-write-hold implementation (the entire
    /// reindex under one write lock) would fail `try_read()` for the whole
    /// wall-clock duration of the reindex, while the current
    /// snapshot-handles-then-off-lock-walk implementation releases the
    /// write lock before the heavy walk runs. A symbol-count check alone
    /// would not falsify a long-write-hold implementation.
    ///
    /// Crucially, sampling only begins *after* `run_reindex_for_test`
    /// signals (via a oneshot channel fired the instant phase 1's write
    /// guard has been dropped) that phase 2 is about to start. Without this
    /// synchronization, `tokio::spawn` merely schedules the reindex task; a
    /// naive poll loop could observe `try_read()` succeeding purely because
    /// the spawned task had not yet been polled at all (the pre-start
    /// window), which trivially succeeds under BOTH the correct
    /// off-lock implementation and a buggy long-write-hold implementation,
    /// and therefore would not discriminate between them. Requiring several
    /// consecutive successful samples, spread across the task's measured
    /// in-flight lifetime and gated behind the phase-2-started signal,
    /// ensures the read guard is genuinely acquirable *during* the walk
    /// rather than merely before the task has started running.
    #[tokio::test]
    async fn run_reindex_releases_write_lock_during_off_lock_walk() {
        let _serial_guard = REINDEX_TEST_SERIAL.lock().await;
        let temp = tempfile::tempdir().expect("create temp root");
        let source_dir = temp.path().join("src");
        std::fs::create_dir_all(&source_dir).expect("create source dir");

        // Enough files (each with multiple symbols) that the off-lock walk
        // in phase 2 takes long enough to reliably observe a read guard
        // acquired while it is still in flight.
        const FILE_COUNT: usize = 300;
        for i in 0..FILE_COUNT {
            std::fs::write(
                source_dir.join(format!("mod_{i}.py")),
                format!(
                    "def fn_{i}_a():\n    pass\n\n\ndef fn_{i}_b():\n    pass\n\n\nclass Cls{i}:\n    def method(self):\n        pass\n"
                ),
            )
            .unwrap_or_else(|e| panic!("write mod_{i}.py fixture: {e}"));
        }

        let mut settings = Settings {
            index_path: temp.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.indexing.indexed_paths = vec![source_dir.clone()];

        // Ground truth for the expected terminal symbol count: index the
        // same fixture directly via the pre-existing `index_directory` path
        // on an independent facade/index dir, rather than hand-deriving a
        // formula that depends on parser internals (e.g. whether `self`
        // parameters are indexed as symbols).
        let expected_symbol_count = {
            let expected_settings = Settings {
                index_path: temp.path().join("expected_index"),
                workspace_root: None,
                ..Default::default()
            };
            let mut expected_facade =
                IndexFacade::new(Arc::new(expected_settings)).expect("create ground-truth facade");
            expected_facade
                .index_directory(&source_dir, false)
                .expect("index fixture directory for ground truth");
            expected_facade.symbol_count()
        };
        assert!(
            expected_symbol_count > 0,
            "fixture must produce a non-zero ground-truth symbol count"
        );

        let facade =
            IndexFacade::new(Arc::new(settings)).expect("create facade over temp index dir");
        let server = CodeIntelligenceServer::new(facade);

        let (phase2_started_tx, phase2_started_rx) = tokio::sync::oneshot::channel();

        let reindex_server = server.clone();
        let reindex_task = tokio::spawn(async move {
            reindex_server
                .run_reindex_for_test(None, true, phase2_started_tx)
                .await
        });

        // Wait for the reindex task to signal that phase 1 (the brief write
        // lock used to optionally clear the index and snapshot reindex
        // handles) has completed and its write guard has been dropped. This
        // rules out the pre-start window where `try_read()` would trivially
        // succeed simply because the spawned task had not yet been polled.
        phase2_started_rx
            .await
            .expect("run_reindex_for_test must signal phase 2 start before returning");

        // Now sample `try_read()` while the reindex task is still in
        // flight. Require several consecutive successes spread over the
        // task's measured lifetime (rather than a single success) so a
        // regression that re-introduces a long-write-hold -- which would
        // still fire the phase-2-started signal, since that call is
        // unconditional, but would keep the write guard alive across the
        // walk -- reliably fails this assertion instead of getting lucky on
        // a single sample.
        const REQUIRED_CONSECUTIVE_SUCCESSES: u32 = 5;
        let mut consecutive_successes = 0u32;
        let mut attempts = 0;
        while !reindex_task.is_finished() && attempts < 200_000 {
            if server.facade.try_read().is_ok() {
                consecutive_successes += 1;
                if consecutive_successes >= REQUIRED_CONSECUTIVE_SUCCESSES {
                    break;
                }
            } else {
                consecutive_successes = 0;
            }
            attempts += 1;
            if attempts % 100 == 0 {
                tokio::time::sleep(Duration::from_micros(50)).await;
            } else {
                tokio::task::yield_now().await;
            }
        }

        let acquired_while_in_flight = consecutive_successes >= REQUIRED_CONSECUTIVE_SUCCESSES;

        let result = reindex_task.await.expect("reindex task must not panic");

        assert!(
            acquired_while_in_flight,
            "expected try_read() to succeed {REQUIRED_CONSECUTIVE_SUCCESSES} times in a row \
             while run_reindex was still in flight (after phase 2 started); with a \
             long-write-hold implementation try_read() fails for the reindex's entire \
             in-flight duration"
        );

        let outcome = result.expect("run_reindex must return Ok");
        assert_eq!(
            outcome.symbols, expected_symbol_count,
            "expected run_reindex to produce the ground-truth symbol count for the fixture"
        );
    }

    /// Security-boundary regression for `run_reindex`'s path containment
    /// check (server.rs): with `workspace_root` set, an explicit reindex
    /// path outside that root must be rejected with `INVALID_PARAMS` rather
    /// than being walked/parsed into the index. The existing
    /// `run_reindex_releases_write_lock_during_off_lock_walk` test above
    /// passes no explicit paths and therefore never reaches the
    /// `canonicalize()`/`starts_with()` check this test exercises.
    #[tokio::test]
    async fn run_reindex_rejects_explicit_path_outside_workspace_root() {
        let _serial_guard = REINDEX_TEST_SERIAL.lock().await;
        let temp = tempfile::tempdir().expect("create temp root");

        let workspace_root = temp.path().join("workspace");
        std::fs::create_dir_all(&workspace_root).expect("create workspace root dir");

        let inside_dir = workspace_root.join("src");
        std::fs::create_dir_all(&inside_dir).expect("create inside-workspace dir");
        std::fs::write(
            inside_dir.join("inside.py"),
            "def inside_symbol():\n    pass\n",
        )
        .expect("write inside-workspace fixture");

        // A sibling directory that exists on disk but is NOT under
        // `workspace_root` — the containment check must reject it.
        let outside_dir = temp.path().join("outside");
        std::fs::create_dir_all(&outside_dir).expect("create outside-workspace dir");
        std::fs::write(
            outside_dir.join("outside.py"),
            "def outside_symbol():\n    pass\n",
        )
        .expect("write outside-workspace fixture");

        let settings = Settings {
            index_path: temp.path().join("index"),
            workspace_root: Some(workspace_root.clone()),
            ..Default::default()
        };

        let facade =
            IndexFacade::new(Arc::new(settings)).expect("create facade over temp index dir");
        let server = CodeIntelligenceServer::new(facade);

        // (a) An explicit path OUTSIDE the workspace root must be rejected
        // with INVALID_PARAMS, not silently walked/parsed into the index.
        let outside_path = outside_dir.to_str().expect("utf8 path").to_string();
        let outside_result = server
            .run_reindex(Some(vec![outside_path]), false, false)
            .await;
        let outside_err =
            outside_result.expect_err("reindex path outside the workspace root must be rejected");
        assert_eq!(
            outside_err.code,
            ErrorCode::INVALID_PARAMS,
            "expected INVALID_PARAMS for a reindex path outside the workspace root, got: {outside_err:?}"
        );

        // (b) An explicit path INSIDE the workspace root must succeed and
        // actually index the file.
        let inside_path = inside_dir
            .join("inside.py")
            .to_str()
            .expect("utf8 path")
            .to_string();
        let inside_outcome = server
            .run_reindex(Some(vec![inside_path]), false, false)
            .await
            .expect("reindex path inside the workspace root must succeed");
        assert_eq!(
            inside_outcome.reindexed, 1,
            "expected the in-workspace file to be reindexed"
        );

        // (c) A nonexistent explicit path must error (canonicalize fails)
        // rather than silently no-op'ing.
        let nonexistent_path = workspace_root
            .join("does_not_exist.py")
            .to_str()
            .expect("utf8 path")
            .to_string();
        let nonexistent_result = server
            .run_reindex(Some(vec![nonexistent_path]), false, false)
            .await;
        let nonexistent_err = nonexistent_result
            .expect_err("reindex over a nonexistent explicit path must error, not silently no-op");
        assert_eq!(
            nonexistent_err.code,
            ErrorCode::INVALID_PARAMS,
            "expected INVALID_PARAMS for a nonexistent reindex path, got: {nonexistent_err:?}"
        );
    }

    /// Without a configured root, explicit paths are confined to the current
    /// directory and the rejection says how to widen that.
    #[tokio::test]
    async fn test_run_reindex_without_workspace_root_rejects_outside_current_dir() {
        let _serial_guard = REINDEX_TEST_SERIAL.lock().await;
        let temp = tempfile::tempdir().expect("create temp root");
        let outside = temp.path().join("outside.py");
        std::fs::write(&outside, "def outside_symbol():\n    pass\n").expect("write fixture");

        let settings = Settings {
            index_path: temp.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        let facade =
            IndexFacade::new(Arc::new(settings)).expect("create facade over temp index dir");
        let server = CodeIntelligenceServer::new(facade);

        let err = server
            .run_reindex(
                Some(vec![outside.to_str().expect("utf8 path").to_string()]),
                false,
                false,
            )
            .await
            .expect_err("a path outside the current directory must be rejected");

        assert_eq!(err.code, ErrorCode::INVALID_PARAMS, "got: {err:?}");
        assert!(err.message.contains("workspace_root"), "got: {err:?}");
    }

    /// A reindex over an unreadable explicit file reports it in
    /// `files_failed` while still returning success.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_reindex_reports_unreadable_file_as_failed() {
        use std::os::unix::fs::PermissionsExt;
        let _serial_guard = REINDEX_TEST_SERIAL.lock().await;
        let temp = tempfile::tempdir().expect("create temp root");
        let workspace_root = temp.path().join("workspace");
        std::fs::create_dir_all(&workspace_root).expect("create workspace root dir");
        let bad = workspace_root.join("unreadable.py");
        std::fs::write(&bad, "def hidden():\n    pass\n").expect("write fixture");
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o000))
            .expect("chmod fixture");
        if std::fs::File::open(&bad).is_ok() {
            // Running as root: permissions are not enforced.
            eprintln!("SKIPPED: file permissions are not enforced (running as root)");
            return;
        }

        let settings = Settings {
            index_path: temp.path().join("index"),
            workspace_root: Some(workspace_root),
            ..Default::default()
        };
        let facade =
            IndexFacade::new(Arc::new(settings)).expect("create facade over temp index dir");
        let server = CodeIntelligenceServer::new(facade);

        let outcome = server
            .run_reindex(
                Some(vec![bad.to_str().expect("utf8 path").to_string()]),
                false,
                false,
            )
            .await
            .expect("per-file failures must not fail the reindex");
        assert_eq!(outcome.files_failed, 1);
        assert_eq!(outcome.reindexed, 0);
    }

    /// Writes `file_count` small Python source files (each with a couple of
    /// functions and a class) into `dir`, for fixtures that need a phase 2
    /// walk long enough to reliably observe in-flight behavior.
    ///
    /// `fn_{i}_a` calls `fn_{i}_b` so Phase 2's Pass 2 (Calls/other
    /// relationships) is non-empty: `WriteStage::flush()` in
    /// `indexing/pipeline/phase2.rs` only runs inside the `if
    /// !others.is_empty()` branch, so a fixture with zero cross-symbol
    /// relationships would leave the batch writer open past the end of
    /// reindex, unrelated to (and pre-existing relative to) the gate
    /// behavior under test here.
    fn write_symbol_fixture(dir: &std::path::Path, file_count: usize) {
        for i in 0..file_count {
            std::fs::write(
                dir.join(format!("mod_{i}.py")),
                format!(
                    "def fn_{i}_a():\n    fn_{i}_b()\n\n\ndef fn_{i}_b():\n    pass\n\n\nclass Cls{i}:\n    def method(self):\n        pass\n"
                ),
            )
            .unwrap_or_else(|e| panic!("write mod_{i}.py fixture: {e}"));
        }
    }

    /// Regression for the GH #44 fix: `reindex_locked`'s gate
    /// (`IndexFacade::reindex_gate`) must reject a concurrent reindex
    /// request while another one is in flight, AND the winning reindex must
    /// still complete with the full, uncorrupted symbol count.
    ///
    /// The rejection-only half of this is not sufficient on its own: a gate
    /// that is wired to reject concurrent callers but acquired/released at
    /// the wrong point relative to phase 1's staged `open_build` and phase
    /// 2's off-lock walk could still let a losing caller's side effects (a
    /// second build published over, or swapped in ahead of, the winner's)
    /// truncate the winning reindex's result. Only
    /// asserting the winning reindex's terminal symbol count against the
    /// ground-truth oracle (mirroring
    /// `run_reindex_releases_write_lock_during_off_lock_walk` above)
    /// discriminates that corruption path from a merely-cosmetic rejection.
    ///
    /// Synchronization goes through `phase2_started`, not `sleep()`: the
    /// signal fires after phase 1's write guard has dropped and the gate
    /// permit is still held across the off-lock phase 2 walk, which is
    /// exactly the window a naive implementation could get wrong by either
    /// acquiring the permit after the write lock (letting a second caller's
    /// phase 1 interleave) or dropping it before phase 2 (letting a second
    /// caller open, publish, and swap in its own generation mid-walk).
    #[tokio::test]
    async fn run_reindex_rejects_concurrent_request_without_corrupting_the_completed_reindex() {
        let _serial_guard = REINDEX_TEST_SERIAL.lock().await;
        let temp = tempfile::tempdir().expect("create temp root");
        let source_dir = temp.path().join("src");
        std::fs::create_dir_all(&source_dir).expect("create source dir");

        // Enough files that the off-lock phase 2 walk of reindex A is still
        // in flight (gate permit still held) when reindex B is attempted
        // immediately after the phase2_started signal fires.
        const FILE_COUNT: usize = 300;
        write_symbol_fixture(&source_dir, FILE_COUNT);

        let mut settings = Settings {
            index_path: temp.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.indexing.indexed_paths = vec![source_dir.clone()];

        // Ground-truth oracle: index the same fixture directly via
        // `index_directory` on an independent facade/index dir, rather than
        // hand-deriving an expected count.
        let expected_symbol_count = {
            let expected_settings = Settings {
                index_path: temp.path().join("expected_index"),
                workspace_root: None,
                ..Default::default()
            };
            let mut expected_facade =
                IndexFacade::new(Arc::new(expected_settings)).expect("create ground-truth facade");
            expected_facade
                .index_directory(&source_dir, false)
                .expect("index fixture directory for ground truth");
            expected_facade.symbol_count()
        };
        assert!(
            expected_symbol_count > 0,
            "fixture must produce a non-zero ground-truth symbol count"
        );

        let facade =
            IndexFacade::new(Arc::new(settings)).expect("create facade over temp index dir");
        let server = CodeIntelligenceServer::new(facade);

        let (phase2_started_tx, phase2_started_rx) = tokio::sync::oneshot::channel();

        let reindex_a_server = server.clone();
        let reindex_a_task = tokio::spawn(async move {
            reindex_a_server
                .run_reindex_for_test(None, true, phase2_started_tx)
                .await
        });

        // Wait until reindex A has released phase 1's write lock and is
        // about to enter the off-lock phase 2 walk. The gate permit is held
        // across this entire window, so a concurrent request attempted now
        // must be rejected rather than queued or allowed to interleave.
        phase2_started_rx
            .await
            .expect("reindex A must signal phase 2 start before completing");

        let reindex_b_server = server.clone();
        let reindex_b_result = reindex_b_server.run_reindex(None, true, false).await;
        let reindex_b_err = reindex_b_result.expect_err(
            "a concurrent reindex request must be rejected while another reindex holds the gate",
        );
        assert_eq!(
            reindex_b_err.code,
            ErrorCode::INVALID_REQUEST,
            "expected INVALID_REQUEST for a reindex rejected by gate contention, got: {reindex_b_err:?}"
        );

        let reindex_a_outcome = reindex_a_task
            .await
            .expect("reindex A task must not panic")
            .expect(
                "reindex A must still complete successfully despite the rejected concurrent request",
            );

        // The discriminating assertion: a rejection-only check would still
        // pass against an implementation where the gate rejects concurrent
        // callers correctly but the winning reindex's own result got
        // truncated (e.g. by a permit acquired/released at the wrong phase
        // boundary). Only the full ground-truth count catches that.
        assert_eq!(
            reindex_a_outcome.symbols, expected_symbol_count,
            "expected reindex A to complete with the full ground-truth symbol count, not a \
             corrupted/partial one, despite the concurrent request that was rejected"
        );
    }

    /// Regression for the GH #44 fix: the reindex gate's permit must be
    /// released once a reindex has fully completed, so a subsequent reindex
    /// on the same facade succeeds rather than being permanently rejected
    /// (a leaked permit -- e.g. dropped too early and never re-acquired, or
    /// held past phase 3 -- would make every later reindex fail with
    /// `ReindexInProgress` forever).
    #[tokio::test]
    async fn run_reindex_permit_is_released_after_completion_allowing_a_subsequent_reindex() {
        let _serial_guard = REINDEX_TEST_SERIAL.lock().await;
        let temp = tempfile::tempdir().expect("create temp root");
        let source_dir = temp.path().join("src");
        std::fs::create_dir_all(&source_dir).expect("create source dir");

        write_symbol_fixture(&source_dir, 5);

        let mut settings = Settings {
            index_path: temp.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.indexing.indexed_paths = vec![source_dir.clone()];

        let facade =
            IndexFacade::new(Arc::new(settings)).expect("create facade over temp index dir");
        let server = CodeIntelligenceServer::new(facade);

        let first_outcome = server
            .run_reindex(None, true, false)
            .await
            .expect("first reindex must succeed");
        assert!(
            first_outcome.symbols > 0,
            "first reindex must produce a non-zero symbol count"
        );

        let second_outcome = server.run_reindex(None, true, false).await.expect(
            "second reindex must succeed once the first has fully completed and released the \
             gate permit",
        );
        assert_eq!(
            second_outcome.symbols, first_outcome.symbols,
            "expected the second reindex to reproduce the same symbol count as the first"
        );
    }

    /// Pins the `IndexError::ReindexHasNothingToRebuild` -> `McpError`
    /// mapping added alongside the `ReindexInProgress` arm above: it must
    /// surface as `INVALID_REQUEST` with the recovery suggestions folded
    /// into the message, not fall through to the generic `INTERNAL_ERROR`
    /// arm.
    #[tokio::test]
    async fn run_reindex_maps_nothing_to_rebuild_to_invalid_request() {
        let temp = tempfile::tempdir().expect("create temp root");

        // No `indexing.indexed_paths` registered, so a force reindex with
        // no explicit paths has nothing to rebuild from.
        let settings = Settings {
            index_path: temp.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };

        let facade =
            IndexFacade::new(Arc::new(settings)).expect("create facade over temp index dir");
        let server = CodeIntelligenceServer::new(facade);

        let err = server
            .run_reindex(None, true, false)
            .await
            .expect_err("force reindex with no rebuild source must be refused");

        assert_eq!(
            err.code,
            ErrorCode::INVALID_REQUEST,
            "expected INVALID_REQUEST for a reindex with nothing to rebuild, got: {err:?}"
        );
        assert!(
            err.message.contains("codanna index"),
            "expected the recovery suggestion naming 'codanna index <path>' in the message: {err:?}"
        );
    }

    /// Pins the `IndexError::ReindexWalkFailed` -> `McpError` mapping: a
    /// force reindex whose root walk fails must surface as
    /// `INTERNAL_ERROR` (the request cannot fix it) with the recovery
    /// suggestions folded into the message.
    #[tokio::test]
    async fn test_run_reindex_maps_walk_failed_to_internal_error() {
        let _serial_guard = REINDEX_TEST_SERIAL.lock().await;
        let temp = tempfile::tempdir().expect("create temp root");
        let root_a = temp.path().join("root_a");
        let root_b = temp.path().join("root_b");
        std::fs::create_dir_all(&root_a).expect("create root a");
        std::fs::create_dir_all(&root_b).expect("create root b");
        write_symbol_fixture(&root_a, 2);
        write_symbol_fixture(&root_b, 2);

        let mut settings = Settings {
            index_path: temp.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.indexing.indexed_paths = vec![root_a.clone(), root_b.clone()];

        let facade =
            IndexFacade::new(Arc::new(settings)).expect("create facade over temp index dir");
        let server = CodeIntelligenceServer::new(facade);

        crate::indexing::facade::arm_fail_root_walk_for_test(&root_b);
        let err = server
            .run_reindex(None, true, false)
            .await
            .expect_err("force reindex with a failed root walk must be refused");

        assert_eq!(
            err.code,
            ErrorCode::INTERNAL_ERROR,
            "expected INTERNAL_ERROR for a failed root walk, got: {err:?}"
        );
        assert!(
            err.message.contains("served index is unchanged"),
            "expected the message to state the served index is unchanged: {err:?}"
        );
        assert!(
            err.message.contains("remove-dir"),
            "expected the recovery suggestion naming 'remove-dir' in the message: {err:?}"
        );
    }

    /// Atomicity regression: a concurrent reader polling `symbol_count()`
    /// through a full `force: true, paths: None` reindex must never observe
    /// a count below the pre-reindex baseline at any sample, and the
    /// terminal count must match a ground-truth oracle built independently
    /// over the same source. A naive implementation that clears the live
    /// index before rebuilding it (rather than building a fresh generation
    /// off to the side and swapping it in only once complete) would let a
    /// concurrent reader observe a transient near-zero count mid-reindex;
    /// only the read-never-dips assertion below, sampled continuously
    /// across the reindex's whole in-flight duration, discriminates that
    /// from the current build-then-swap implementation.
    #[tokio::test]
    async fn run_reindex_readers_never_observe_a_count_below_pre_reindex_during_atomic_swap() {
        let _serial_guard = REINDEX_TEST_SERIAL.lock().await;
        let temp = tempfile::tempdir().expect("create temp root");
        let source_dir = temp.path().join("src");
        std::fs::create_dir_all(&source_dir).expect("create source dir");

        // Enough files that phase 2's off-lock walk stays in flight long
        // enough for the reader task to collect several samples.
        const FILE_COUNT: usize = 300;
        write_symbol_fixture(&source_dir, FILE_COUNT);

        let mut settings = Settings {
            index_path: temp.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.indexing.indexed_paths = vec![source_dir.clone()];

        // Ground-truth oracle: index the same fixture directly via
        // `index_directory` on an independent facade/index dir.
        let expected_symbol_count = {
            let expected_settings = Settings {
                index_path: temp.path().join("expected_index"),
                workspace_root: None,
                ..Default::default()
            };
            let mut expected_facade =
                IndexFacade::new(Arc::new(expected_settings)).expect("create ground-truth facade");
            expected_facade
                .index_directory(&source_dir, false)
                .expect("index fixture directory for ground truth");
            expected_facade.symbol_count()
        };
        assert!(
            expected_symbol_count > 0,
            "fixture must produce a non-zero ground-truth symbol count"
        );

        // Seed the facade under test with the SAME fixture before the
        // atomicity-under-test reindex runs, so the pre-reindex baseline is
        // non-zero and a transient near-zero window mid-reindex is
        // actually detectable.
        let mut facade =
            IndexFacade::new(Arc::new(settings)).expect("create facade over temp index dir");
        facade
            .index_directory(&source_dir, false)
            .expect("seed facade before the atomicity-under-test reindex");
        let pre_reindex_count = facade.symbol_count();
        assert_eq!(
            pre_reindex_count, expected_symbol_count,
            "seeded facade must already match the ground-truth oracle before reindexing"
        );

        let server = CodeIntelligenceServer::new(facade);

        let (phase2_started_tx, phase2_started_rx) = tokio::sync::oneshot::channel();
        let reindex_server = server.clone();
        let reindex_task = tokio::spawn(async move {
            reindex_server
                .run_reindex_for_test(None, true, phase2_started_tx)
                .await
        });

        phase2_started_rx
            .await
            .expect("reindex must signal phase 2 start before completing");

        let reader_facade = server.facade.clone();
        let reader_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader_stop_flag = Arc::clone(&reader_stop);
        let reader_task = tokio::spawn(async move {
            let mut observed_below_baseline: Option<usize> = None;
            while !reader_stop_flag.load(std::sync::atomic::Ordering::SeqCst) {
                let count = reader_facade.read().await.symbol_count();
                if count < pre_reindex_count && observed_below_baseline.is_none() {
                    observed_below_baseline = Some(count);
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            observed_below_baseline
        });

        let outcome = reindex_task
            .await
            .expect("reindex task must not panic")
            .expect("reindex must succeed");

        reader_stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let observed_below_baseline = reader_task.await.expect("reader task must not panic");

        assert!(
            observed_below_baseline.is_none(),
            "reader observed a symbol_count() ({:?}) below the pre-reindex baseline \
             ({pre_reindex_count}) while a force reindex was in flight -- the swap is not atomic",
            observed_below_baseline
        );
        assert_eq!(
            outcome.symbols, expected_symbol_count,
            "expected the reindex to terminate at the ground-truth oracle's symbol count"
        );
        assert_eq!(
            server.facade.read().await.symbol_count(),
            expected_symbol_count,
            "expected the live facade's terminal symbol_count to match the ground-truth oracle"
        );
    }

    /// A staged `force` reindex must carry semantic search into the fresh
    /// generation whenever settings enable it -- even when the facade
    /// driving it never loaded an embedding model (the lite facade that
    /// `codanna mcp reindex` runs on). Keying only on the live facade
    /// published a generation with no `semantic/` at all, and the serving
    /// process's next hot-reload of `current` silently lost semantic search.
    #[tokio::test]
    async fn reindex_locked_fresh_build_enables_semantic_search_from_settings_on_a_lite_facade() {
        let _serial_guard = REINDEX_TEST_SERIAL.lock().await;
        let temp = tempfile::tempdir().expect("create temp root");
        let source_dir = temp.path().join("src");
        std::fs::create_dir_all(&source_dir).expect("create source dir");
        // Embeddings are generated from doc comments only, so the fixture
        // must carry one.
        std::fs::write(
            source_dir.join("documented.py"),
            "def parse_config(path):\n    \"\"\"Parse the configuration file at path.\"\"\"\n    return path\n",
        )
        .expect("write documented fixture");

        let mut settings = Settings {
            index_path: temp.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.indexing.indexed_paths = vec![source_dir.clone()];
        settings.semantic_search.enabled = true;
        let index_path = settings.index_path.clone();

        // Lite facade: semantic search enabled in settings, never enabled on
        // the facade itself.
        let mut facade =
            IndexFacade::new(Arc::new(settings)).expect("create facade over temp index dir");
        facade
            .index_directory(&source_dir, false)
            .expect("seed facade before the force reindex");
        assert!(
            !facade.has_semantic_search(),
            "precondition: the driving facade must be lite (no semantic search loaded)"
        );

        let facade_arc = Arc::new(tokio::sync::RwLock::new(facade));
        crate::indexing::reindex_locked(&facade_arc, None, true, None, None, None)
            .await
            .expect("force reindex_locked on a lite facade");

        let published = facade_arc.read().await;
        assert!(
            published.has_semantic_search(),
            "the published generation's facade must carry semantic search"
        );
        assert!(
            published.semantic_search_embedding_count() > 0,
            "the fresh generation must have embeddings for the walked symbols"
        );
        let layout = crate::storage::IndexLayout::new(index_path);
        assert!(
            layout
                .semantic_dir(published.generation_id())
                .join("metadata.json")
                .is_file(),
            "the fresh generation must persist its semantic store on disk"
        );
    }

    /// Orphan-on-failure regression: when `ReindexHandles::run`'s injected
    /// post-walk failure fires, `reindex_locked` must return `Err` and the
    /// live facade must be genuinely untouched -- not merely "an error was
    /// returned" while the facade was mutated in some other way. The build
    /// generation that was under construction is abandoned (its `BUILDING`
    /// guard is released when the build facade drops without ever reaching
    /// phase 3's publish/swap) rather than promoted to `current`.
    ///
    /// The abandoned build must classify as `Orphan` immediately -- even
    /// though its `BUILDING` marker names this still-running process --
    /// because the dropped guard released the marker's lock (see
    /// `Building::is_alive`); otherwise a failed in-process reindex would
    /// pin an un-GC-able generation for the life of the server.
    #[tokio::test]
    async fn reindex_locked_orphans_the_build_generation_on_injected_walk_failure() {
        let _serial_guard = REINDEX_TEST_SERIAL.lock().await;
        let temp = tempfile::tempdir().expect("create temp root");
        let source_dir = temp.path().join("src");
        std::fs::create_dir_all(&source_dir).expect("create source dir");
        write_symbol_fixture(&source_dir, 5);

        let mut settings = Settings {
            index_path: temp.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.indexing.indexed_paths = vec![source_dir.clone()];
        let index_path = settings.index_path.clone();

        let mut facade =
            IndexFacade::new(Arc::new(settings)).expect("create facade over temp index dir");
        facade
            .index_directory(&source_dir, false)
            .expect("seed facade before the injected-failure reindex");

        let facade_arc = Arc::new(tokio::sync::RwLock::new(facade));
        let layout = crate::storage::IndexLayout::new(index_path.clone());
        let pre_symbol_count = facade_arc.read().await.symbol_count();
        let pre_generation_id = facade_arc.read().await.generation_id().clone();

        crate::indexing::facade::arm_fail_after_walk_for_test(&index_path);
        let result =
            crate::indexing::reindex_locked(&facade_arc, None, true, None, None, None).await;
        assert!(
            result.is_err(),
            "expected reindex_locked to surface the injected post-walk failure as Err"
        );

        // The live facade must be genuinely untouched by the failed
        // reindex: same symbol count AND same generation id as before the
        // call, not just "an error was returned".
        assert_eq!(
            facade_arc.read().await.symbol_count(),
            pre_symbol_count,
            "live facade symbol_count must be unchanged after a failed reindex"
        );
        assert_eq!(
            facade_arc.read().await.generation_id(),
            &pre_generation_id,
            "live facade generation_id must be unchanged after a failed reindex"
        );

        let generations = crate::storage::generation::list_generations(&layout)
            .expect("list generations after the injected failure");

        // Exactly one generation besides the untouched `current` one must
        // exist -- the abandoned build -- and it must already be an
        // `Orphan`: the guard dropped with the build facade, so the marker's
        // lock is free even though its pid is this live process.
        let abandoned: Vec<_> = generations
            .iter()
            .filter(|(id, _, _, _)| *id != pre_generation_id)
            .collect();
        assert_eq!(
            abandoned.len(),
            1,
            "expected exactly one abandoned build generation left behind by the failed \
             reindex, got: {generations:?}"
        );
        assert_eq!(
            abandoned[0].1,
            crate::storage::GenerationState::Orphan,
            "an abandoned in-process build must classify as Orphan without waiting for \
             the process to die: {generations:?}"
        );

        let retention = crate::storage::generation::RetentionPolicy {
            max_age: std::time::Duration::from_secs(3600),
            max_previous: usize::MAX,
        };
        let gc_summary = crate::storage::generation::gc(&layout, retention)
            .expect("gc must succeed after the injected failure");
        assert_eq!(
            gc_summary.removed.len(),
            1,
            "gc must remove exactly the one orphan generation, got: {gc_summary:?}"
        );

        let generations_after_gc = crate::storage::generation::list_generations(&layout)
            .expect("list generations after gc");
        assert!(
            generations_after_gc
                .iter()
                .all(|(_, state, _, _)| *state != crate::storage::GenerationState::Orphan),
            "no orphan generation must remain after gc, got: {generations_after_gc:?}"
        );
    }

    #[tokio::test]
    async fn test_run_document_reindex_on_empty_slot_errors_without_restart_wording() {
        let temp = tempfile::tempdir().expect("create temp root");
        let mut settings = Settings {
            index_path: temp.path().join("index"),
            workspace_root: None,
            ..Default::default()
        };
        settings.documents.enabled = true;
        let facade = IndexFacade::new(Arc::new(settings)).expect("create facade");
        let server = CodeIntelligenceServer::new(facade);

        let err = server
            .run_document_reindex()
            .await
            .expect_err("empty slot with no document index must error");

        assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
        assert!(
            !err.message.to_lowercase().contains("restart"),
            "message must not demand a restart: {}",
            err.message
        );
    }
}
