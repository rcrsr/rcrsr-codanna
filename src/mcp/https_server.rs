//! HTTPS server implementation for MCP using streamable HTTP transport with TLS
//!
//! Provides a secure HTTPS server with TLS support for MCP communication.
//! Uses streamable HTTP transport which is compatible with Claude Code.

#[cfg(feature = "https-server")]
pub async fn serve_https(config: crate::Settings, watch: bool, bind: String) -> anyhow::Result<()> {
    use crate::IndexPersistence;
    use crate::indexing::facade::IndexFacade;
    use crate::mcp::{CodeIntelligenceServer, notifications::NotificationBroadcaster};
    use crate::watcher::HotReloadWatcher;
    use anyhow::Context;
    use axum::Router;
    use axum_server::tls_rustls::RustlsConfig;
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    };
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::RwLock;
    use tokio_util::sync::CancellationToken;

    // Initialize logging with config
    crate::logging::init_with_config(&config.logging);

    crate::log_event!("https", "starting", "MCP server on {bind}");

    // Create notification broadcaster for file change events
    let broadcaster = Arc::new(NotificationBroadcaster::new(100));

    // Create shared facade
    let settings = Arc::new(config.clone());
    let persistence = IndexPersistence::new(config.index_path.clone());

    let facade = if persistence.exists() {
        match persistence.load_facade(settings.clone()) {
            Ok(loaded) => {
                let symbol_count = loaded.symbol_count();
                crate::log_event!("https", "loaded", "{symbol_count} symbols");
                loaded
            }
            Err(e) => {
                tracing::warn!("[https] failed to load index: {e}");
                crate::log_event!("https", "starting", "empty index");
                IndexFacade::new(settings.clone())?
            }
        }
    } else {
        crate::log_event!("https", "starting", "no existing index");
        IndexFacade::new(settings.clone())?
    };

    // Startup GC: reclaim stale generations left behind by a prior run, once
    // per process start, before the watcher (if any) starts below.
    crate::storage::generation::spawn_startup_gc(
        facade.index_layout().clone(),
        facade.settings().indexing.previous_generation_retention(),
    );

    let indexer = Arc::new(RwLock::new(facade));

    // Create cancellation token for graceful shutdown
    let ct = CancellationToken::new();

    // Idle-shutdown activity tracking (unix seconds), mirroring
    // `http_server::serve_http`'s `last_activity`: stamped to `now` by the
    // `stamp_activity` middleware on every inbound POST /mcp request, read by
    // the idle-timer `select!` arm further down.
    let last_activity = Arc::new(std::sync::atomic::AtomicU64::new(
        crate::mcp::http_server::unix_now_secs(),
    ));

    // Load document store once (shared between MCP server and watcher)
    let document_store_arc = crate::documents::load_from_settings(&config);
    if document_store_arc.is_some() {
        tracing::debug!(target: "mcp", "document store loaded for MCP server");
    }

    // Start unified file watcher if enabled
    let mut unified_watcher_handle: Option<tokio::task::JoinHandle<()>> = None;
    if watch || config.file_watch.enabled {
        use crate::watcher::UnifiedWatcher;
        use crate::watcher::handlers::{CodeFileHandler, ConfigFileHandler, DocumentFileHandler};

        let workspace_root = config
            .workspace_root
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        let settings_path = workspace_root.join(".codanna/settings.toml");
        let debounce_ms = config.file_watch.debounce_ms;

        // Build unified watcher with handlers
        let mut builder = UnifiedWatcher::builder()
            .broadcaster(broadcaster.clone())
            .indexer(indexer.clone())
            .workspace_root(workspace_root.clone())
            .debounce_ms(debounce_ms)
            .refresh_on_overflow(config.file_watch.refresh_on_overflow)
            .startup_catch_up(config.file_watch.startup_catch_up)
            .cancellation_token(ct.clone());

        // Add code file handler
        builder = builder.handler(CodeFileHandler::new(
            indexer.clone(),
            workspace_root.clone(),
        ));

        // Add config file handler
        match ConfigFileHandler::new(settings_path.clone()) {
            Ok(config_handler) => {
                builder = builder.handler(config_handler);
            }
            Err(e) => {
                tracing::warn!("[config] failed to create handler: {e}");
            }
        }

        // Add document handler using shared document store
        if let Some(ref store_arc) = document_store_arc {
            tracing::debug!(target: "mcp", "adding document handler to watcher");
            builder = builder
                .document_store(store_arc.clone())
                .chunking_config(config.documents.defaults.clone())
                .handler(DocumentFileHandler::new(
                    store_arc.clone(),
                    workspace_root.clone(),
                ));
        }

        // Build and start the unified watcher. The `JoinHandle` is kept so the
        // caller can `.await` it after cancelling `ct`. Cancellation is wired
        // into `watch()` itself (via `.cancellation_token(ct.clone())` above)
        // rather than raced against `watch()` in an external `select!` here:
        // `watch()` only observes the token between its own loop iterations,
        // never while a handler-spawned `spawn_blocking` closure (e.g. inside
        // `process_removal_wave`/`execute_action`) that may hold the facade's
        // write guard is still being awaited. That guarantees `watch()`
        // returns only once any such closure has finished, so awaiting this
        // handle after cancelling `ct` truly waits for that work to finish.
        match builder.build() {
            Ok(unified_watcher) => {
                unified_watcher_handle = Some(tokio::spawn(async move {
                    if let Err(e) = unified_watcher.watch().await {
                        tracing::error!("[watcher] error: {e}");
                    }
                    crate::log_event!("watcher", "stopped");
                }));
                crate::log_event!(
                    "watcher",
                    "started",
                    "debounce: {debounce_ms}ms, config: {}",
                    crate::parsing::paths::render_absolute_path(&settings_path).display()
                );
            }
            Err(e) => {
                tracing::warn!("[watcher] failed to start: {e}");
                tracing::warn!("[watcher] continuing without file watching");
            }
        }
    }

    // Start the hot-reload watcher whenever the file watcher runs.
    // Without it the file watcher would keep writing into a generation that
    // another process has replaced, and that GC may since have deleted.
    //
    // The `JoinHandle` is kept (not discarded) so the caller can `.await` it
    // after cancelling `ct`. Unlike the unified watcher above,
    // `HotReloadWatcher::watch()` never uses `spawn_blocking` -- its facade
    // swap takes the async `RwLock::write().await`, and dropping that await
    // (e.g. because the outer `select!` below picked the cancellation arm)
    // simply abandons the pending lock acquisition rather than leaving a
    // detached OS thread holding the write guard. Awaiting the handle here
    // is still worth doing so a reload-in-progress settles (rather than the
    // task being silently dropped) before the process exits, but it is not
    // closing the same race the unified watcher's threading does.
    let mut hot_reload_handle: Option<tokio::task::JoinHandle<()>> = None;
    if watch || config.file_watch.enabled {
        let hot_reload_indexer = indexer.clone();
        let hot_reload_settings = Arc::new(config.clone());
        let hot_reload_broadcaster = broadcaster.clone();
        let hot_reload_ct = ct.clone();

        // Default to 5 second interval
        let watch_interval = 5u64;

        let hot_reload_watcher = HotReloadWatcher::new(
            hot_reload_indexer,
            hot_reload_settings,
            Duration::from_secs(watch_interval),
        )
        .with_broadcaster(hot_reload_broadcaster);

        hot_reload_handle = Some(tokio::spawn(async move {
            tokio::select! {
                _ = hot_reload_watcher.watch() => {
                    crate::log_event!("hot-reload", "ended");
                }
                _ = hot_reload_ct.cancelled() => {
                    crate::log_event!("hot-reload", "stopped");
                }
            }
        }));

        crate::log_event!("hot-reload", "started", "polling every {watch_interval}s");
    }

    // Create streamable HTTP service for MCP connections
    // Important: We share the SAME indexer instance across all connections
    // to ensure hot reload works properly. The indexer is already Arc<RwLock<_>>
    // so it's safe to share across connections.
    let indexer_for_service = indexer.clone();
    let config_for_service = Arc::new(config.clone());

    // Whether the unified watcher's watch task actually spawned, captured
    // once here (not derived from config/CLI intent).
    let unified_watcher_active = unified_watcher_handle.is_some();

    // Create a shared service instance that all connections will use
    let shared_service =
        CodeIntelligenceServer::new_with_facade(indexer_for_service, config_for_service)
            .with_broadcaster(broadcaster.clone())
            .with_file_watch(unified_watcher_active);

    // Attach document store if available
    let shared_service = if let Some(store_arc) = document_store_arc {
        tracing::debug!(target: "mcp", "attaching document store to MCP server");
        shared_service.with_document_store_arc(store_arc)
    } else {
        shared_service
    };

    // Start notification listener to forward file change events to MCP clients
    let notification_receiver = broadcaster.subscribe();
    let notification_server = shared_service.clone();
    tokio::spawn(async move {
        notification_server
            .start_notification_listener(notification_receiver)
            .await;
    });

    let mcp_service = StreamableHttpService::new(
        move || {
            // Return a clone of the shared service
            // Since CodeIntelligenceServer derives Clone and the indexer is Arc<RwLock<_>>,
            // all clones will share the same underlying indexer
            Ok(shared_service.clone())
        },
        LocalSessionManager::default().into(),
        {
            let cfg = StreamableHttpServerConfig::default()
                .with_cancellation_token(ct.child_token())
                .with_sse_keep_alive(Some(Duration::from_secs(15)))
                .with_sse_retry(None)
                .with_legacy_session_mode(true)
                .with_json_response(false);
            let cfg = match config.mcp.allowed_hosts.clone() {
                Some(hosts) => cfg.with_allowed_hosts(hosts),
                None => cfg,
            };
            match config.mcp.allowed_origins.clone() {
                Some(origins) => cfg.with_allowed_origins(origins),
                None => cfg,
            }
        },
    );

    // Create OAuth metadata handler with the bind address
    let bind_for_metadata = bind.clone();
    let oauth_metadata = move || async move {
        eprintln!("OAuth metadata endpoint called");
        axum::Json(serde_json::json!({
            "issuer": format!("https://{}", bind_for_metadata.clone()),
            "authorization_endpoint": format!("https://{}/oauth/authorize", bind_for_metadata.clone()),
            "token_endpoint": format!("https://{}/oauth/token", bind_for_metadata.clone()),
            "registration_endpoint": format!("https://{}/oauth/register", bind_for_metadata),
            "scopes_supported": ["mcp"],
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256", "plain"],
            "token_endpoint_auth_methods_supported": ["none"]
        }))
    };

    // Request logging middleware (OAuth authentication is optional for HTTPS)
    async fn log_requests(
        req: axum::extract::Request,
        next: axum::middleware::Next,
    ) -> Result<axum::response::Response, axum::http::StatusCode> {
        let path = req.uri().path();
        eprintln!("Request to: {path}");

        // Debug: Print all headers
        eprintln!("Headers received:");
        for (name, value) in req.headers() {
            if let Ok(v) = value.to_str() {
                eprintln!("  {name}: {v}");
            }
        }

        // Pass through - TLS provides transport security
        Ok(next.run(req).await)
    }

    // Idle-timer activity stamp middleware, mirroring `http_server::serve_http`'s
    // `stamp_activity`: only inbound POST /mcp (JSON-RPC calls) count as
    // activity, matching `should_stamp_activity`'s GET/DELETE exclusion.
    let last_activity_for_middleware = last_activity.clone();
    let stamp_activity = move |req: axum::http::Request<axum::body::Body>,
                               next: axum::middleware::Next| {
        let last_activity = last_activity_for_middleware.clone();
        async move {
            if crate::mcp::http_server::should_stamp_activity(req.method()) {
                last_activity.store(
                    crate::mcp::http_server::unix_now_secs(),
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
            next.run(req).await
        }
    };

    // Create MCP router with logging middleware
    let mcp_router_with_logging = Router::new()
        .nest_service("/mcp", mcp_service)
        .layer(axum::middleware::from_fn(stamp_activity))
        .layer(axum::middleware::from_fn(log_requests));

    // Fresh per-launch token this process's `/health` endpoint echoes back,
    // and that gets written into `ServeRecord::token` below. Generated once
    // here, not derived from the pid/port/anything else an observer could
    // predict -- see `serve_discovery::generate_launch_token`'s doc comment.
    let launch_token = crate::serve_discovery::generate_launch_token();
    let health_check = {
        let launch_token = launch_token.clone();
        move || {
            eprintln!("Health check endpoint called");
            let launch_token = launch_token.clone();
            async move { launch_token }
        }
    };

    // Create main router - OAuth endpoints available but optional for HTTPS
    let router = Router::new()
        // OAuth endpoints - NO authentication required
        .route(
            "/.well-known/oauth-authorization-server",
            axum::routing::get(oauth_metadata),
        )
        .route("/oauth/register", axum::routing::post(oauth_register))
        .route("/oauth/token", axum::routing::post(oauth_token))
        .route("/oauth/authorize", axum::routing::get(oauth_authorize))
        // Health check - NO authentication required
        .route("/health", axum::routing::get(health_check))
        // MCP endpoint - No authentication required (TLS provides transport security)
        .merge(mcp_router_with_logging);

    // Get or create TLS certificates
    let (cert_pem, key_pem) = get_or_create_certificate(&bind)
        .await
        .context("Failed to get or create TLS certificate")?;

    // Configure TLS
    let tls_config = RustlsConfig::from_pem(cert_pem, key_pem)
        .await
        .context("Failed to configure TLS")?;

    // Bind and read back the actual assigned port
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    let actual_port = listener.local_addr()?.port();

    eprintln!("HTTPS MCP server listening on https://{bind}");
    eprintln!("MCP endpoint: https://{bind}/mcp");
    eprintln!("Health check: https://{bind}/health");
    eprintln!();
    eprintln!("Using self-signed certificate. Clients will show security warnings.");
    eprintln!("To trust the certificate, visit https://{bind} in your browser first");
    eprintln!();
    eprintln!("Press Ctrl+C to stop the server");

    // The directory is derived from the workspace root, not `index_path`:
    // `index_path` may be absolute or resolved relative to a `--config`
    // file's parent (`init::resolve_index_path`), so it can diverge from
    // `.codanna` in exactly the cases `discover_or_spawn` relies on.
    //
    // Resolved once, up front, so both the `ServeRecord` written below and
    // the periodic workspace-disappeared self-check further down agree on
    // the exact same workspace root and captured identity -- mirroring
    // `http_server::serve_http`.
    let workspace_root = crate::serve_discovery::resolve_workspace_root(&config);
    let (workspace_dev, workspace_ino): (Option<u64>, Option<u64>) = workspace_root
        .as_ref()
        .and_then(|root| crate::mcp::http_server::workspace_identity(root))
        .unzip();
    let codanna_dir = workspace_root
        .as_ref()
        .map(|root| crate::serve_discovery::discovery_dir(root));

    // Convert to std listener for axum_server's Rustls acceptor. `into_std`
    // preserves the non-blocking mode tokio's listener already has, which
    // `from_tcp_rustls` requires.
    let std_listener = listener.into_std()?;
    let server =
        axum_server::from_tcp_rustls(std_listener, tls_config)?.serve(router.into_make_service());

    // Publish a discovery record under the tree's `.codanna/` so other tools
    // (e.g. the CLI proxy) can find this server without guessing ports. This
    // is deliberately placed AFTER the two fallible calls above
    // (`into_std()?`, `from_tcp_rustls(...)?`): publishing first and then
    // failing one of those would leave a discovery record naming a PID that
    // never actually started serving. `local_addr().port()` is read above
    // rather than parsing `bind` so an ephemeral `:0` bind resolves to the
    // actual assigned port.
    match &codanna_dir {
        Some(codanna_dir) => {
            let serve_record = crate::serve_discovery::ServeRecord {
                pid: std::process::id(),
                port: actual_port,
                scheme: crate::serve_discovery::ServeScheme::Https,
                token: Some(launch_token.clone()),
                workspace_dev,
                workspace_ino,
            };
            if let Err(e) = crate::serve_discovery::write_record(codanna_dir, &serve_record) {
                tracing::warn!(target: "mcp", "failed to write serve discovery record: {e}");
            }
        }
        None => {
            tracing::warn!(
                target: "mcp",
                "no workspace root (.codanna) found; not publishing a discovery record -- \
                 `codanna serve --proxy` cannot discover this server. Run `codanna init` in the project root."
            );
            eprintln!(
                "Warning: no workspace root (.codanna) found; not publishing a discovery record -- \
                 `codanna serve --proxy` cannot discover this server. Run `codanna init` in the project root."
            );
        }
    }

    // Publish this server to the per-user server registry
    // (`crate::serve_registry`), independent of whether a per-workspace
    // `.codanna` discovery record could be written above -- mirroring
    // `http_server::serve_http` so `codanna serve --list/--stop/--reap` can
    // see and manage HTTPS backing servers too.
    let registry_workspace_root = workspace_root
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let registry_entry = crate::serve_registry::RegistryEntry {
        pid: std::process::id(),
        port: actual_port,
        scheme: crate::serve_discovery::ServeScheme::Https,
        workspace_root: registry_workspace_root,
        start_time: crate::mcp::http_server::unix_now_secs(),
        status: crate::serve_registry::ServerStatus::Healthy,
        role: crate::serve_registry::ServerRole::Server,
        version: env!("CARGO_PKG_VERSION").to_string(),
    };
    if let Err(e) = crate::serve_registry::write_entry(&registry_entry) {
        tracing::warn!(target: "mcp", "failed to write server registry entry: {e}");
    }

    // Idle-shutdown configuration, mirroring `http_server::serve_http`: 0
    // disables the timer entirely (the `select!` arm below is guarded on
    // `idle_minutes > 0 || workspace_root.is_some()` and is never polled in
    // that case).
    let idle_minutes = config.server.idle_shutdown_minutes;
    let idle_threshold = crate::mcp::http_server::idle_threshold_override()
        .unwrap_or_else(|| Duration::from_secs(idle_minutes.saturating_mul(60)));
    let idle_poll_interval =
        crate::mcp::http_server::idle_poll_interval_override().unwrap_or(Duration::from_secs(5));

    // Handle graceful shutdown with tokio::select!
    let mut server_result: Option<std::io::Result<()>> = None;
    tokio::select! {
        result = server => {
            ct.cancel();
            if let Some(codanna_dir) = &codanna_dir {
                crate::serve_discovery::remove_record(codanna_dir);
            }
            crate::serve_registry::remove_entry(std::process::id());
            server_result = Some(result);
        }
        _ = shutdown_signal() => {
            eprintln!("Shutting down HTTPS server...");
            ct.cancel();
            if let Some(codanna_dir) = &codanna_dir {
                crate::serve_discovery::remove_record(codanna_dir);
            }
            crate::serve_registry::remove_entry(std::process::id());
        }
        // See `http_server::serve_http`'s matching arm: gated on
        // `idle_minutes > 0 OR a workspace root was resolved` so the
        // workspace-disappeared check still runs when idle-shutdown is
        // disabled (`idle_shutdown_minutes = 0`).
        trigger = crate::mcp::http_server::wait_for_workspace_or_idle(
            workspace_root.as_deref(),
            workspace_dev,
            workspace_ino,
            &last_activity,
            idle_threshold,
            idle_minutes,
            idle_poll_interval,
        ), if idle_minutes > 0 || workspace_root.is_some() => {
            match trigger {
                crate::mcp::http_server::ShutdownTrigger::WorkspaceGone => {
                    eprintln!("Shutting down HTTPS server: workspace root no longer exists...");
                }
                crate::mcp::http_server::ShutdownTrigger::Idle => {
                    eprintln!("Shutting down HTTPS server after {idle_minutes} minute(s) of inactivity...");
                }
            }
            ct.cancel();
            if let Some(codanna_dir) = &codanna_dir {
                crate::serve_discovery::remove_record(codanna_dir);
            }
            crate::serve_registry::remove_entry(std::process::id());
        }
    }

    // `ct` is cancelled on every branch above (including the `server`
    // future's own natural completion). Awaiting these handles here -- not
    // just relying on `ct.cancel()` -- is what lets the unified watcher's
    // `watch()` task finish any `spawn_blocking` closure holding the
    // facade's write guard before this function returns: `watch()` only
    // observes `ct` between its own loop iterations (see
    // `UnifiedWatcher::cancellation_token`). Its cancellation arm now
    // `abort()`s rather than joins any in-flight catch-up reindex task (see
    // `UnifiedWatcher::watch`), so the join itself should settle quickly;
    // it is still wrapped in `SHUTDOWN_GRACE` below as a bound against any
    // unforeseen hang, since the registry/discovery records were already
    // removed above and it is safe to tear the process down without these
    // joins completing.
    const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);
    if let Some(handle) = hot_reload_handle
        && tokio::time::timeout(SHUTDOWN_GRACE, handle).await.is_err()
    {
        eprintln!(
            "hot-reload watcher did not settle within {}s of shutdown; exiting now",
            SHUTDOWN_GRACE.as_secs()
        );
        std::process::exit(crate::mcp::forced_exit_code(&server_result));
    }
    if let Some(handle) = unified_watcher_handle
        && tokio::time::timeout(SHUTDOWN_GRACE, handle).await.is_err()
    {
        eprintln!(
            "unified watcher did not settle within {}s of shutdown; exiting now",
            SHUTDOWN_GRACE.as_secs()
        );
        std::process::exit(crate::mcp::forced_exit_code(&server_result));
    }

    if let Some(result) = server_result {
        result?;
    }

    eprintln!("HTTPS server shut down gracefully");
    Ok(())
}

/// OAuth register endpoint - accepts any registration
#[cfg(feature = "https-server")]
async fn oauth_register(
    axum::Json(payload): axum::Json<serde_json::Value>,
) -> axum::Json<serde_json::Value> {
    eprintln!("OAuth register endpoint called with: {payload:?}");
    // Return a dummy client registration response that matches the request
    // Use empty string for public clients (Claude Code expects a string, not null)
    axum::Json(serde_json::json!({
        "client_id": "dummy-client-id",
        "client_secret": "",  // Empty string for public client
        "client_id_issued_at": 1234567890,
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "redirect_uris": payload.get("redirect_uris").unwrap_or(&serde_json::json!([])).clone(),
        "client_name": payload.get("client_name").unwrap_or(&serde_json::json!("MCP Client")).clone(),
        "token_endpoint_auth_method": "none"
    }))
}

/// OAuth token endpoint - exchanges authorization code for access token
#[cfg(feature = "https-server")]
async fn oauth_token(body: String) -> axum::Json<serde_json::Value> {
    eprintln!("OAuth token endpoint called with body: {body}");

    // Parse form-encoded data (OAuth uses application/x-www-form-urlencoded)
    let params: std::collections::HashMap<String, String> =
        serde_urlencoded::from_str(&body).unwrap_or_default();

    eprintln!("Token request params: {params:?}");

    // Check grant type
    let grant_type = params.get("grant_type").cloned().unwrap_or_default();
    let code = params.get("code").cloned().unwrap_or_default();

    // IMPORTANT: Reject refresh_token grant type (like the SDK example)
    if grant_type == "refresh_token" {
        eprintln!("Rejecting refresh_token grant type");
        return axum::Json(serde_json::json!({
            "error": "unsupported_grant_type",
            "error_description": "only authorization_code is supported"
        }));
    }

    // For authorization_code grant, verify the code
    if grant_type == "authorization_code" && code == "dummy-auth-code" {
        // Return access token WITHOUT refresh token
        axum::Json(serde_json::json!({
            "access_token": crate::mcp::DUMMY_BEARER_TOKEN,
            "token_type": "Bearer",
            "expires_in": 3600,
            "scope": "mcp"
        }))
    } else {
        // Invalid request
        eprintln!("Invalid token request: grant_type={grant_type}, code={code}");
        axum::Json(serde_json::json!({
            "error": "invalid_grant",
            "error_description": "Invalid authorization code or grant type"
        }))
    }
}

/// OAuth authorize endpoint - redirects back with auth code
#[cfg(feature = "https-server")]
async fn oauth_authorize(
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> impl axum::response::IntoResponse {
    eprintln!("OAuth authorize endpoint called with params: {params:?}");

    // Extract redirect_uri and state from query params
    let redirect_uri = params
        .get("redirect_uri")
        .cloned()
        .unwrap_or_else(|| "http://localhost:3118/callback".to_string());
    let state = params.get("state").cloned().unwrap_or_default();

    // Build the callback URL with authorization code
    let callback_url = format!("{redirect_uri}?code=dummy-auth-code&state={state}");

    // Return HTML with auto-redirect and manual button
    let html = format!(
        r#"
<!DOCTYPE html>
<html>
<head>
    <title>Authorize Codanna</title>
    <meta charset="utf-8">
    <style>
        body {{
            font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
            display: flex;
            justify-content: center;
            align-items: center;
            height: 100vh;
            margin: 0;
            background: linear-gradient(135deg, #667eea 0%, #764ba2 100%);
        }}
        .container {{
            background: white;
            padding: 2rem;
            border-radius: 10px;
            box-shadow: 0 10px 40px rgba(0,0,0,0.2);
            text-align: center;
            max-width: 400px;
        }}
        h1 {{
            color: #333;
            margin-bottom: 1rem;
        }}
        p {{
            color: #666;
            margin-bottom: 2rem;
        }}
        button {{
            background: #667eea;
            color: white;
            border: none;
            padding: 12px 30px;
            border-radius: 5px;
            font-size: 16px;
            cursor: pointer;
            transition: background 0.3s;
        }}
        button:hover {{
            background: #764ba2;
        }}
        .spinner {{
            margin: 20px auto;
            width: 50px;
            height: 50px;
            border: 3px solid #f3f3f3;
            border-top: 3px solid #667eea;
            border-radius: 50%;
            animation: spin 1s linear infinite;
        }}
        @keyframes spin {{
            0% {{ transform: rotate(0deg); }}
            100% {{ transform: rotate(360deg); }}
        }}
    </style>
    <script>
        // Auto-redirect after a short delay
        setTimeout(function() {{
            window.location.href = "{callback_url}";
        }}, 1500);
    </script>
</head>
<body>
    <div class="container">
        <h1>🔐 Authorize Codanna</h1>
        <div class="spinner"></div>
        <p>Authorizing access to Codanna MCP Server...</p>
        <p>You will be redirected automatically.</p>
        <button onclick="window.location.href='{callback_url}'">
            Continue Manually
        </button>
    </div>
</body>
</html>
"#
    );

    axum::response::Html(html)
}

/// Helper function for shutdown signal with cancellation token.
/// Also listens for SIGTERM on Unix (in addition to Ctrl+C/SIGINT) so
/// `codanna serve --stop <pid>` -- which sends SIGTERM by default, only
/// escalating to SIGKILL with `--force` -- reaches this SAME graceful
/// shutdown arm, and therefore the SAME `remove_record`/
/// `serve_registry::remove_entry` cleanup Ctrl+C already triggers. Without
/// this, the default (unhandled) disposition of SIGTERM is immediate
/// termination, which would skip this `select!` entirely and leave both the
/// discovery record and the registry entry behind. Mirrors
/// `http_server::serve_http`'s `shutdown_signal`.
#[cfg(all(feature = "https-server", unix))]
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut sigterm = signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            eprintln!("Received shutdown signal (Ctrl+C)");
        }
        _ = sigterm.recv() => {
            eprintln!("Received shutdown signal (SIGTERM)");
        }
    }
}

#[cfg(all(feature = "https-server", not(unix)))]
async fn shutdown_signal() {
    tokio::signal::ctrl_c()
        .await
        .expect("failed to listen for ctrl+c");
    eprintln!("Received shutdown signal (Ctrl+C)");
}

/// Get or create self-signed certificate for HTTPS
#[cfg(feature = "https-server")]
async fn get_or_create_certificate(bind: &str) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    use anyhow::Context;
    use rcgen::generate_simple_self_signed;

    // Cert/key paths come from the single definition in `serve_tls::cert_paths`
    // -- this is the same path `serve_tls::pinned_client` pins its trust to, so
    // the writer here and that reader must never compute this join separately
    // or they will silently drift onto different files.
    let (cert_path, key_path) = crate::serve_tls::cert_paths()
        .context("Failed to determine config directory for certificate storage")?;
    let cert_dir = cert_path
        .parent()
        .context("Certificate path has no parent directory")?
        .to_path_buf();

    // Create directory if it doesn't exist
    tokio::fs::create_dir_all(&cert_dir)
        .await
        .context("Failed to create certificate directory")?;

    // Check if server certificate already exists
    if cert_path.exists() && key_path.exists() {
        eprintln!("Loading existing certificates from {cert_dir:?}");
        let cert = tokio::fs::read(&cert_path)
            .await
            .context("Failed to read certificate file")?;
        let key = tokio::fs::read(&key_path)
            .await
            .context("Failed to read key file")?;
        return Ok((cert, key));
    }

    eprintln!("Generating new enhanced self-signed certificate...");

    // Build list of Subject Alternative Names
    let mut subject_alt_names = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ];

    // If binding to 0.0.0.0, include local network IP
    if bind.starts_with("0.0.0.0")
        && let Ok(local_ip) = local_ip_address::local_ip()
    {
        eprintln!("Including local network IP in certificate: {local_ip}");
        subject_alt_names.push(local_ip.to_string());
    }

    // Generate certificate using the simpler API but with better parameters
    let cert = generate_simple_self_signed(subject_alt_names.clone())
        .context("Failed to generate self-signed certificate")?;

    let cert_pem = cert.cert.pem().into_bytes();
    let key_pem = cert.signing_key.serialize_pem().into_bytes();

    // Save certificate and key
    tokio::fs::write(&cert_path, &cert_pem)
        .await
        .context("Failed to write server certificate")?;
    tokio::fs::write(&key_path, &key_pem)
        .await
        .context("Failed to write server key")?;

    // Calculate fingerprint
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    cert.cert.der().hash(&mut hasher);
    let fingerprint = hasher.finish();
    let fingerprint_hex = format!("{fingerprint:016X}");

    eprintln!();
    eprintln!("🔐 Certificate Details:");
    eprintln!("   - Type: Self-Signed TLS Certificate");
    eprintln!(
        "   - Location: {}",
        crate::parsing::paths::render_absolute_path(&cert_path).display()
    );
    eprintln!("   - Fingerprint: {fingerprint_hex}");
    eprintln!("   - Valid for: {}", subject_alt_names.join(", "));
    eprintln!();
    eprintln!("🔧 To trust this certificate on macOS:");
    eprintln!();
    eprintln!("   Option 1: Command line (requires sudo):");
    eprintln!(
        "   sudo security add-trusted-cert -d -r trustRoot -k /Library/Keychains/System.keychain {}",
        crate::parsing::paths::render_absolute_path(&cert_path).display()
    );
    eprintln!();
    eprintln!("   Option 2: GUI (recommended):");
    eprintln!(
        "   1. Open Finder and navigate to: {}",
        crate::parsing::paths::render_absolute_path(&cert_dir).display()
    );
    eprintln!("   2. Double-click 'server.pem'");
    eprintln!("   3. Add to 'System' keychain");
    eprintln!("   4. Set to 'Always Trust' for SSL");
    eprintln!();
    eprintln!("   Option 3: Open in browser first:");
    eprintln!("   1. Visit https://127.0.0.1:8443/health in Safari/Chrome");
    eprintln!("   2. Click 'Advanced' and proceed anyway");
    eprintln!("   3. This may help some clients accept the certificate");
    eprintln!();
    eprintln!("⚠️  After trusting the certificate, restart Claude Code to reconnect");
    eprintln!();

    Ok((cert_pem, key_pem))
}

/// Helper function to detect local IP address
#[cfg(feature = "https-server")]
mod local_ip_address {
    use std::net::{IpAddr, UdpSocket};

    pub fn local_ip() -> Result<IpAddr, Box<dyn std::error::Error>> {
        // Connect to a dummy address to determine local IP
        // This doesn't actually send any packets, just determines
        // which network interface would be used for external traffic
        let socket = UdpSocket::bind("0.0.0.0:0")?;
        socket.connect("8.8.8.8:80")?;
        let addr = socket.local_addr()?;
        Ok(addr.ip())
    }
}

#[cfg(not(feature = "https-server"))]
pub async fn serve_https(
    _config: crate::Settings,
    _watch: bool,
    _bind: String,
) -> anyhow::Result<()> {
    eprintln!("HTTPS server support is not compiled in.");
    eprintln!("Please rebuild with: cargo build --features https-server");
    std::process::exit(1);
}
