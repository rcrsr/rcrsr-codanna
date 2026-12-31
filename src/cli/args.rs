//! CLI argument parsing using clap.
//!
//! Contains the Cli struct, Commands enum, and all subcommand enums.

use clap::{
    Parser, Subcommand,
    builder::styling::{AnsiColor, Effects, Styles},
};
use std::path::PathBuf;

fn clap_cargo_style() -> Styles {
    Styles::styled()
        .header(AnsiColor::Cyan.on_default() | Effects::BOLD)
        .usage(AnsiColor::Cyan.on_default() | Effects::BOLD)
        .literal(AnsiColor::Green.on_default())
        .placeholder(AnsiColor::Green.on_default())
}

/// Create custom help text with consistent styling
fn create_custom_help() -> String {
    use crate::display::theme::Theme;
    use console::style;

    let mut help = String::new();

    // Quick Start section
    if Theme::should_disable_colors() {
        help.push_str("Quick Start:\n");
    } else {
        help.push_str(&format!("{}\n", style("Quick Start:").cyan().bold()));
    }
    help.push_str("  $ codanna init                      # Initialize in current directory\n");
    help.push_str("  $ codanna index src lib            # Index multiple directories\n");
    help.push_str("  $ codanna add-dir tests            # Add tests directory to indexed paths\n");
    help.push_str("  $ codanna list-dirs                # List all indexed directories\n");
    help.push_str("  $ codanna serve --http --watch     # HTTP server with OAuth\n");
    help.push_str("  $ codanna serve --https --watch    # HTTPS server with TLS\n");
    help.push_str("  $ codanna documents add-collection docs ./docs  # Add doc collection\n");
    help.push_str("  $ codanna documents index          # Index all document collections\n\n");

    // About section
    help.push_str("Index code and query relationships, symbols, and dependencies.\n\n");

    // Usage
    if Theme::should_disable_colors() {
        help.push_str("Usage:");
    } else {
        help.push_str(&format!("{}", style("Usage:").cyan().bold()));
    }
    help.push_str(" codanna [OPTIONS] <COMMAND>\n\n");

    // Commands
    if Theme::should_disable_colors() {
        help.push_str("Commands:\n");
    } else {
        help.push_str(&format!("{}\n", style("Commands:").cyan().bold()));
    }
    help.push_str("  init          Set up .codanna directory\n");
    help.push_str("  index         Build searchable index from codebase\n");
    help.push_str("  add-dir       Add a directory to be indexed\n");
    help.push_str("  remove-dir    Remove a directory from indexed paths\n");
    help.push_str("  list-dirs     List all directories that are being indexed\n");
    help.push_str("  retrieve      Query symbols, relationships, and dependencies\n");
    help.push_str("  serve         Start MCP server\n");
    help.push_str("  ls            List registered and unknown codanna servers/proxies\n");
    help.push_str("  config        Display active settings\n");
    help.push_str("  mcp-test      Test MCP connection\n");
    help.push_str("  mcp           Execute MCP tools directly\n");
    help.push_str("  benchmark     Benchmark parser performance\n");
    help.push_str("  parse         Output AST nodes in JSONL format\n");
    help.push_str("  plugin        Manage Claude Code plugins\n");
    help.push_str("  documents     Index and search document collections\n");
    help.push_str("  help          Print this message or the help of the given subcommand(s)\n\n");

    help.push_str("See 'codanna help <command>' for more information on a specific command.\n\n");

    // Options
    if Theme::should_disable_colors() {
        help.push_str("Options:\n");
    } else {
        help.push_str(&format!("{}\n", style("Options:").cyan().bold()));
    }
    help.push_str("  -c, --config <CONFIG>  Path to custom settings.toml file\n");
    help.push_str("      --info             Show detailed loading information\n");
    help.push_str("  -h, --help             Print help\n");
    help.push_str("  -V, --version          Print version\n\n");

    // Learn More
    if Theme::should_disable_colors() {
        help.push_str("Learn More:\n");
    } else {
        help.push_str(&format!("{}\n", style("Learn More:").cyan().bold()));
    }
    help.push_str("  GitHub: https://github.com/bartolli/codanna");

    help
}

/// Code intelligence system
#[derive(Parser)]
#[command(
    name = "codanna",
    version = env!("CODANNA_VERSION_STRING"),
    about = "Code intelligence system",
    long_about = "Index code and query relationships, symbols, and dependencies.",
    next_line_help = true,
    styles = clap_cargo_style(),
    override_help = create_custom_help()
)]
pub struct Cli {
    /// Path to custom settings.toml file
    #[arg(short, long, global = true)]
    pub config: Option<PathBuf>,

    /// Show detailed loading information
    #[arg(long, global = true)]
    pub info: bool,

    #[command(subcommand)]
    pub command: Commands,
}

/// Available CLI commands
#[derive(Subcommand)]
pub enum Commands {
    /// Initialize project
    #[command(about = "Set up .codanna directory with default configuration")]
    Init {
        /// Force overwrite existing configuration
        #[arg(short, long)]
        force: bool,
    },

    /// Index source files or directories
    #[command(about = "Build searchable index from codebase")]
    Index {
        /// Paths to files or directories to index (multiple paths allowed)
        #[arg(value_name = "PATH")]
        paths: Vec<PathBuf>,

        /// Number of threads to use (overrides config)
        #[arg(short, long)]
        threads: Option<usize>,

        /// Force re-indexing even if index exists
        #[arg(short, long)]
        force: bool,

        /// Disable progress bars (overrides settings.toml show_progress)
        #[arg(long)]
        no_progress: bool,

        /// Dry run - show what would be indexed without indexing
        #[arg(long)]
        dry_run: bool,

        /// With --dry-run, list every path (no truncation) instead of the
        /// default 5-line summary
        #[arg(long, requires = "dry_run")]
        list_all: bool,

        /// With --dry-run, print a JSON array of paths to stdout and nothing
        /// else, one array per path argument (indexing runs once per
        /// positional path, so multiple path arguments print multiple
        /// concatenated arrays). Never truncates. Takes precedence over
        /// --list-all. Also used by --status to select JSON output instead
        /// of the human-readable table. Requires --dry-run or --status
        /// (rejected at runtime otherwise, since clap's `requires` cannot
        /// express "one of these two"). Not supported with --gc or
        /// --rollback, which print a plain-text summary and never a JSON
        /// payload.
        #[arg(long, conflicts_with_all = ["gc", "rollback"])]
        json: bool,

        /// Maximum number of files to index
        #[arg(long)]
        max_files: Option<usize>,

        /// Print current-plus-per-generation index status and exit. Fields:
        /// id, state, age, time since last write, size, size not shared with
        /// other generations, recorded error. Read-only: never builds or
        /// writes the index. Combine with --json for machine-readable
        /// output.
        #[arg(long)]
        status: bool,

        /// Run garbage collection over on-disk generations (removes
        /// orphaned, superseded, and damaged generations no longer
        /// referenced by `current`) and print a summary, then exit.
        /// Mutually exclusive with indexing, --status, and --rollback.
        #[arg(long = "gc", conflicts_with_all = ["status", "rollback", "paths"])]
        gc: bool,

        /// Roll `current` back to a specific generation id, or (with no
        /// value given) the newest `Previous`-state generation, then exit.
        /// Refuses a target generation that fails validation. Mutually
        /// exclusive with indexing, --status, and --gc.
        #[arg(long = "rollback", num_args = 0..=1, conflicts_with_all = ["status", "gc", "paths"])]
        rollback: Option<Option<String>>,

        /// Prune tracked indexed paths that no longer exist on disk, or that
        /// are outside the workspace root and not listed in settings.toml,
        /// then print a summary and exit. This prunes the generation's
        /// tracked `index.meta` paths only -- it does not touch
        /// settings.toml's indexed-paths list (use `codanna remove-dir` for
        /// that). Distinct from `--gc`, which removes stale on-disk index
        /// *generations*, not tracked path entries. Mutually exclusive with
        /// indexing and every indexing-only option, --status, --gc, and
        /// --rollback.
        #[arg(
            long = "prune-indexed-paths",
            conflicts_with_all = [
                "status", "gc", "rollback", "paths",
                "force", "dry_run", "json", "threads", "max_files",
                "no_progress", "list_all",
            ]
        )]
        prune_indexed_paths: bool,
    },

    /// Add a directory to the indexed paths list
    #[command(about = "Add a directory to be indexed")]
    AddDir {
        /// Path to directory to add
        path: PathBuf,
    },

    /// Remove a directory from the indexed paths list
    #[command(about = "Remove a directory from indexed paths")]
    RemoveDir {
        /// Path to directory to remove
        path: PathBuf,
    },

    /// List all indexed directories
    #[command(about = "List all directories that are being indexed")]
    ListDirs,

    /// Query code relationships and dependencies
    #[command(
        about = "Search symbols, find callers/callees, analyze impact",
        long_about = "Query indexed symbols, relationships, and dependencies.",
        after_help = "Examples:\n  codanna retrieve symbol main\n  codanna retrieve callers process_file\n  codanna retrieve callers symbol_id:1771\n  codanna retrieve calls init\n  codanna retrieve calls symbol_id:1771\n  codanna retrieve implementations Parser\n  codanna retrieve describe OutputManager\n  codanna retrieve search \"parse\" --limit 10\n\nJSON paths:\n  retrieve symbol     .data.items[0].symbol.name\n  retrieve search     .data.items[].symbol.name\n  retrieve callers    .data.items[].symbol.name\n  retrieve describe   .data.items[0].symbol.name"
    )]
    Retrieve {
        #[command(subcommand)]
        query: RetrieveQuery,
    },

    /// Dump the resolved graph as JSON Lines
    #[command(
        about = "Dump all symbols and relationships as JSON Lines",
        long_about = "Stream the whole index: a begin envelope, one result envelope per symbol, one per relationship, and a terminal summary envelope. Every line is the standard JSON envelope; ordering is unspecified.",
        after_help = "Examples:\n  codanna dump > graph.jsonl\n  codanna dump | jq -c 'select(.type==\"result\") | .data'\n  codanna dump --edges --relation calls\n  codanna dump --symbols --kind method"
    )]
    Dump {
        /// Emit symbol rows only
        #[arg(long, conflicts_with = "edges")]
        symbols: bool,

        /// Emit relationship rows only
        #[arg(long)]
        edges: bool,

        /// Relationship kind to keep (calls, defines, uses, implements, extends)
        #[arg(long, value_name = "KIND", value_parser = crate::dump::parse_relation_kind)]
        relation: Option<crate::relationship::RelationKind>,

        /// Symbol kind to keep for symbol rows (function, method, struct, ...)
        #[arg(long, value_name = "KIND", value_parser = crate::dump::parse_symbol_kind)]
        kind: Option<crate::SymbolKind>,
    },

    /// Show current configuration settings
    #[command(about = "Display active settings from .codanna/settings.toml")]
    Config,

    /// Start MCP server
    #[command(
        about = "Start MCP server",
        long_about = "Start MCP server with optional HTTP/HTTPS modes.",
        after_help = "Examples:\n  codanna serve\n  codanna serve --http --watch\n  codanna serve --https --watch\n  codanna serve --http --bind 0.0.0.0:3000\n  codanna serve --proxy\n\nModes:\n  Default: stdio\n  --http: HTTP with OAuth\n  --https: HTTPS with TLS\n  --proxy: stdio-facing proxy that discovers/spawns a backing HTTP server"
    )]
    Serve {
        /// Watch index file for changes and auto-reload
        #[arg(
            long,
            help = "Watch files and hot-reload on index changes (already on unless [file_watch] enabled = false)"
        )]
        watch: bool,

        /// Check interval in seconds (default: 5)
        #[arg(
            long,
            default_value = "5",
            help = "How often to check for index changes"
        )]
        watch_interval: u64,

        /// Enable HTTP server mode instead of stdio
        #[arg(long, help = "Run as HTTP server instead of stdio transport")]
        http: bool,

        /// Enable HTTPS server mode with TLS
        #[arg(
            long,
            conflicts_with = "http",
            help = "Run as HTTPS server with TLS support"
        )]
        https: bool,

        /// Run as a stdio-facing proxy that delegates to a discovered/spawned HTTP server
        #[arg(
            long,
            conflicts_with_all = ["http", "https"],
            help = "Speak stdio to the client while delegating to a backing HTTP MCP server"
        )]
        proxy: bool,

        /// Bind address for HTTP/HTTPS server
        #[arg(
            long,
            default_value = "127.0.0.1:8080",
            help = "Address to bind HTTP/HTTPS server to"
        )]
        bind: String,

        /// List servers from the per-user server registry instead of starting one
        ///
        /// Deprecated in favor of `codanna ls`, which is now the primary
        /// listing command; this flag is kept for one release cycle and
        /// delegates to the same listing logic.
        // TODO(remove-after: v0.17.0): drop this flag once the deprecation
        // has spanned one full release cycle -- see .github/release-sop.md
        // "Deprecated-for-one-release-cycle flags".
        #[arg(
            long,
            conflicts_with_all = ["http", "https", "proxy", "bind"],
            help = "[DEPRECATED: use `codanna ls`] List codanna serve processes, registered and unknown (pid, port, scheme, workspace, status)"
        )]
        list: bool,

        /// Stop a registered server instead of starting one
        #[arg(
            long,
            value_name = "PID_OR_WORKSPACE",
            conflicts_with_all = ["http", "https", "proxy", "bind"],
            group = "stop_or_kill_all",
            help = "Stop a registered server, identified by pid or workspace-root path (SIGTERM unless --force)"
        )]
        stop: Option<String>,

        /// Prune stale registry entries instead of starting a server
        #[arg(
            long,
            conflicts_with_all = ["http", "https", "proxy", "bind"],
            help = "Remove registry entries whose process is no longer alive (does not signal anything)"
        )]
        reap: bool,

        /// Stop every registered server instead of starting one
        #[arg(
            long,
            conflicts_with_all = ["http", "https", "proxy", "bind"],
            conflicts_with = "stop",
            group = "stop_or_kill_all",
            help = "Stop every registered server (SIGTERM unless --force); pass --include-proxies to also stop registered proxies"
        )]
        stop_all: bool,

        /// Deprecated spelling of `--stop-all`.
        ///
        /// Kept for one release cycle so existing scripts calling
        /// `--kill-all` keep working; `run` merges this into `stop_all` and
        /// prints a deprecation notice. A separate hidden field (not a
        /// clap `alias`) because clap-derive cannot report which spelling
        /// was actually used on the command line, and the deprecation
        /// notice needs that.
        // TODO(remove-after: v0.17.0): drop this flag once the deprecation
        // has spanned one full release cycle -- see .github/release-sop.md
        // "Deprecated-for-one-release-cycle flags".
        #[arg(
            long = "kill-all",
            hide = true,
            conflicts_with = "stop",
            group = "stop_or_kill_all",
            help = "[DEPRECATED: use --stop-all]"
        )]
        kill_all: bool,

        /// With --stop-all, also stop registered proxies (not just backing servers)
        #[arg(
            long,
            // `requires` targets the `stop_or_kill_all` group (not the bare
            // `stop_all` field) so the deprecated `--kill-all` alias also
            // satisfies it -- clap's `requires` only checks the literal id
            // named, and `--kill-all` never sets `stop_all` itself (`run`
            // merges them post-parse), so `requires = "stop_all"` would
            // reject `--kill-all --include-proxies` before that merge ever
            // runs.
            requires = "stop_or_kill_all",
            // Belt-and-suspenders: `stop_all` itself has `conflicts_with =
            // "stop"`, and when `--stop` is present clap treats `stop_all`
            // as blocked and silently skips validating `requires` against
            // it -- so without this explicit conflict, `--stop
            // --include-proxies` would parse successfully with
            // `include_proxies == true` but `stop_all == false`, making
            // `--include-proxies` a silent no-op under `--stop` instead of
            // a rejected combination.
            conflicts_with = "stop",
            help = "With --stop-all, also stop registered proxies, not just backing servers"
        )]
        include_proxies: bool,

        /// Send SIGKILL instead of SIGTERM when used with --stop or --stop-all
        #[arg(
            long,
            requires = "stop_or_kill_all",
            help = "With --stop or --stop-all, send SIGKILL instead of the default SIGTERM"
        )]
        force: bool,

        /// Allow --stop-all to additionally target unregistered pids that
        /// still independently look like `codanna serve` processes (e.g.
        /// started before the registry existed, or from another user's
        /// session this one can still signal). Never permits stopping an
        /// arbitrary pid: every such target must still independently pass
        /// the strict process-identity check
        /// (`io::process::scan_codanna_serve_pids`'s predicate) immediately
        /// before it is signaled.
        ///
        /// A numeric `--stop <pid>` selector no longer needs this flag: it
        /// has always accepted any pid passing the identity check,
        /// registered or not (see `resolve_selector_to_pid`). This flag now
        /// only widens `--stop-all`'s target set, hence `requires =
        /// "stop_all"` (mirroring `--include-proxies`) rather than `--stop`.
        #[arg(
            long,
            // See `include_proxies`'s comment: `requires` targets the
            // `stop_or_kill_all` group so the deprecated `--kill-all` alias
            // also satisfies it.
            requires = "stop_or_kill_all",
            conflicts_with = "stop",
            help = "With --stop-all, also stop unregistered pids that still look like codanna serve"
        )]
        include_unknown: bool,

        /// Deprecated spelling of `--include-unknown`.
        ///
        /// Kept for one release cycle so existing scripts calling
        /// `--include-rogue` keep working; `run` merges this into
        /// `include_unknown` and prints a deprecation notice. A separate
        /// hidden field (not a clap `alias`), mirroring `--kill-all`'s
        /// treatment of `--stop-all`, so the deprecation notice can report
        /// which spelling was actually used.
        // TODO(remove-after: v0.17.0): drop this flag once the deprecation
        // has spanned one full release cycle -- see .github/release-sop.md
        // "Deprecated-for-one-release-cycle flags".
        #[arg(
            long = "include-rogue",
            hide = true,
            requires = "stop_or_kill_all",
            conflicts_with = "stop",
            help = "[DEPRECATED: use --include-unknown]"
        )]
        include_rogue: bool,

        /// With --stop, seconds to wait for the target to exit before
        /// escalating (default: 5)
        #[arg(
            long,
            default_value = "5",
            requires = "stop",
            help = "With --stop, seconds to wait for the signal to take effect before escalating to SIGKILL"
        )]
        timeout: u64,

        /// With --stop, do not escalate to SIGKILL if the target has not
        /// exited within --timeout
        #[arg(
            long,
            requires = "stop",
            conflicts_with = "force",
            help = "With --stop, do not escalate to SIGKILL if the target has not exited within --timeout"
        )]
        no_force: bool,
    },

    /// List every `codanna serve` process visible to the invoking user
    #[command(
        about = "List registered and unknown codanna servers/proxies",
        long_about = "Merge the per-user server registry with a process-table scan into one \
read-only table: registered servers, registered proxies attributed to their backing server, and \
any unknown codanna serve process with no live registry entry. Never loads the code index."
    )]
    Ls,

    /// Test MCP connection
    #[command(name = "mcp-test", about = "Test MCP connection and list tools")]
    McpTest {
        /// Path to server binary (defaults to current binary)
        #[arg(long)]
        server_binary: Option<PathBuf>,

        /// Tool to call (if not specified, just lists tools)
        #[arg(long)]
        tool: Option<String>,

        /// Tool arguments as JSON
        #[arg(long)]
        args: Option<String>,

        /// Delay (seconds) before calling the tool, to exercise watcher reloads
        #[arg(
            long,
            help = "Wait N seconds before calling the tool",
            value_name = "SECONDS"
        )]
        delay: Option<u64>,
    },

    /// Call MCP tools directly (advanced)
    #[command(
        about = "Execute MCP tools directly",
        long_about = "Execute MCP tools directly without spawning a server.\n\nSupports positional arguments, key=value pairs, and JSON arguments.",
        after_help = "Tools:\n  find_symbol       <name>              Exact name lookup\n  search_symbols    query:<text>        Fuzzy text search (kind:<type> limit:<n>)\n  get_calls         <name|symbol_id:N>  What this symbol calls\n  find_callers      <name|symbol_id:N>  What calls this symbol\n  analyze_impact    <name|symbol_id:N>  Full dependency graph\n  semantic_search_docs query:<text>     Code search by meaning\n  semantic_search_with_context query:<text>  Search with relationships\n  search_documents  query:<text>        Search markdown/text docs\n  get_index_info                        Index stats\n\nExamples:\n  codanna mcp find_symbol <name>\n  codanna mcp search_symbols query:<text> kind:function\n  codanna mcp get_calls <name>\n  codanna mcp get_calls symbol_id:<N>\n  codanna mcp semantic_search_docs query:\"<text>\" limit:5\n  codanna mcp search_symbols query:<text> --json | jq '.data[].symbol_id'"
    )]
    Mcp {
        /// Tool to call
        tool: String,

        /// Positional arguments (can be simple values or key:value pairs)
        #[arg(num_args = 0..)]
        positional: Vec<String>,

        /// Tool arguments as JSON (for backward compatibility and complex cases)
        #[arg(long)]
        args: Option<String>,

        /// Output in JSON format
        #[arg(long)]
        json: bool,

        /// Filter output to specific fields (comma-separated)
        #[arg(long, value_delimiter = ',')]
        fields: Option<Vec<String>>,

        /// Check for file changes and reindex before running tool
        #[arg(long)]
        watch: bool,
    },

    /// Benchmark parser performance
    #[command(about = "Benchmark parser performance")]
    Benchmark {
        /// Language to benchmark (rust, python, php, typescript, go, csharp, all)
        #[arg(default_value = "all")]
        language: String,

        /// Custom file to benchmark
        #[arg(short, long)]
        file: Option<PathBuf>,
    },

    /// Parse a file and output AST nodes in JSONL format
    #[command(about = "Parse file and output AST as JSON Lines")]
    Parse {
        /// File to parse
        file: PathBuf,

        /// Output file (defaults to stdout)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Maximum depth to traverse
        #[arg(short = 'd', long)]
        max_depth: Option<usize>,

        /// Include all nodes (by default only named nodes are shown, like tree-sitter)
        #[arg(short = 'a', long)]
        all_nodes: bool,
    },

    /// Manage Claude Code plugins
    #[command(
        about = "Install, update, and manage Claude Code plugins from marketplaces",
        long_about = "Manage Claude Code plugins by installing from Git-based marketplaces.\n\nPlugins extend Claude Code with custom commands, agents, hooks, and MCP servers.\n\nNote: Plugins are installed and managed by codanna per-project in .claude/plugins, not managed by claude code CLI directly.",
        after_help = "Examples:\n  codanna plugin add https://github.com/user/marketplace plugin-name\n  codanna plugin remove plugin-name\n  codanna plugin update plugin-name --ref v2.0\n  codanna plugin list\n  codanna plugin verify plugin-name"
    )]
    Plugin {
        #[command(subcommand)]
        action: PluginAction,
    },

    /// Index and search document collections for RAG
    #[command(
        about = "Index and search document collections",
        long_about = "Index markdown and text documents for semantic search.\n\nDocuments are chunked, embedded, and stored separately from code symbols.",
        after_help = "Examples:\n  codanna documents index --collection docs\n  codanna documents search \"error handling\" --collection docs\n  codanna documents list\n  codanna documents stats docs"
    )]
    Documents {
        #[command(subcommand)]
        action: DocumentAction,
    },

    /// Manage project profiles
    #[command(
        about = "Initialize and manage project profiles",
        long_about = "Manage project profiles for provider-specific initialization.\n\nProfiles set up project structure, configuration files, and provider integration.",
        after_help = "Examples:\n  codanna profile init claude\n  codanna profile install claude --source git@github.com:codanna/profiles.git\n  codanna profile list\n  codanna profile status"
    )]
    Profile {
        #[command(subcommand)]
        action: crate::profiles::commands::ProfileAction,
    },
}

/// Plugin management actions
#[derive(Subcommand)]
pub enum PluginAction {
    /// Install a plugin from a marketplace
    #[command(
        about = "Install a plugin from a marketplace repository",
        after_help = "Examples:\n  codanna plugin add https://github.com/user/marketplace plugin-name\n  codanna plugin add ./local-marketplace my-plugin --ref v1.0"
    )]
    Add {
        /// Marketplace repository URL or local path
        marketplace: String,

        /// Plugin name to install
        plugin_name: String,

        /// Git reference (branch, tag, or commit SHA)
        #[arg(long)]
        r#ref: Option<String>,

        /// Force installation even if conflicts exist
        #[arg(short, long)]
        force: bool,

        /// Perform a dry run without making changes
        #[arg(long)]
        dry_run: bool,
    },

    /// Remove an installed plugin
    #[command(
        about = "Remove an installed plugin and clean up its files",
        after_help = "Example:\n  codanna plugin remove plugin-name"
    )]
    Remove {
        /// Plugin name to remove
        plugin_name: String,

        /// Force removal even if other plugins depend on it
        #[arg(short, long)]
        force: bool,

        /// Perform a dry run without making changes
        #[arg(long)]
        dry_run: bool,
    },

    /// Update an installed plugin
    #[command(
        about = "Update a plugin to a newer version",
        after_help = "Examples:\n  codanna plugin update plugin-name\n  codanna plugin update plugin-name --ref v2.0"
    )]
    Update {
        /// Plugin name to update
        plugin_name: String,

        /// Git reference to update to (branch, tag, or commit SHA)
        #[arg(long)]
        r#ref: Option<String>,

        /// Force update even if local modifications exist
        #[arg(short, long)]
        force: bool,

        /// Perform a dry run without making changes
        #[arg(long)]
        dry_run: bool,
    },

    /// List installed plugins
    #[command(
        about = "List all installed plugins with their versions",
        after_help = "Example:\n  codanna plugin list"
    )]
    List {
        /// Show detailed information
        #[arg(short, long)]
        verbose: bool,

        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },

    /// Verify plugin integrity
    #[command(
        about = "Verify that a plugin's files match their expected checksums",
        after_help = "Examples:\n  codanna plugin verify plugin-name\n  codanna plugin verify --all"
    )]
    Verify {
        /// Plugin name to verify (omit to verify all)
        plugin_name: Option<String>,

        /// Verify all installed plugins
        #[arg(long)]
        all: bool,

        /// Show detailed verification results
        #[arg(short, long)]
        verbose: bool,
    },
}

/// Document collection management actions
#[derive(Subcommand)]
pub enum DocumentAction {
    /// Index documents from a collection
    #[command(
        about = "Index documents from a configured collection",
        after_help = "Examples:\n  codanna documents index --collection docs\n  codanna documents index --all\n  codanna documents index --no-progress"
    )]
    Index {
        /// Collection name to index (from settings.toml)
        #[arg(long)]
        collection: Option<String>,

        /// Index all configured collections
        #[arg(long)]
        all: bool,

        /// Force re-indexing of all files
        #[arg(short, long)]
        force: bool,

        /// Disable progress bars (overrides settings.toml show_progress)
        #[arg(long)]
        no_progress: bool,
    },

    /// Search documents
    #[command(
        about = "Search indexed documents using natural language",
        after_help = "Examples:\n  codanna documents search \"error handling\"\n  codanna documents search \"authentication\" --collection docs --limit 5\n  codanna documents search query:\"auth\" limit:3 --json"
    )]
    Search {
        /// Positional arguments (query and/or key:value pairs like limit:5)
        #[arg(num_args = 0..)]
        args: Vec<String>,

        /// Filter by collection name (repeatable for multi-select)
        #[arg(long, action = clap::ArgAction::Append)]
        collection: Vec<String>,

        /// Exclude a collection name from results (repeatable)
        #[arg(long, action = clap::ArgAction::Append)]
        exclude_collection: Vec<String>,

        /// Maximum results to return
        #[arg(short, long)]
        limit: Option<usize>,

        /// Minimum similarity score (cosine similarity, range -1 to 1)
        #[arg(long)]
        threshold: Option<f32>,

        /// Output in JSON format
        #[arg(long)]
        json: bool,

        /// Select specific fields in JSON output (comma-separated)
        #[arg(long, value_delimiter = ',')]
        fields: Option<Vec<String>>,
    },

    /// List collections
    #[command(
        about = "List all document collections",
        after_help = "Example:\n  codanna documents list"
    )]
    List {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },

    /// Show collection statistics
    #[command(
        about = "Show statistics for a collection",
        after_help = "Example:\n  codanna documents stats docs"
    )]
    Stats {
        /// Collection name
        collection: String,

        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },

    /// Add a collection to settings.toml
    #[command(
        about = "Add a document collection to settings.toml",
        after_help = "Examples:\n  codanna documents add-collection docs ./docs\n  codanna documents add-collection api-docs ./api --pattern \"**/*.md\""
    )]
    AddCollection {
        /// Collection name
        name: String,

        /// Path to include in the collection
        path: PathBuf,

        /// Glob pattern for file matching (default: **/*.md)
        #[arg(short, long)]
        pattern: Option<String>,

        /// Exclude this collection from unscoped searches by default
        /// (still searchable by naming it explicitly).
        #[arg(long)]
        no_default: bool,
    },

    /// Remove a collection from settings.toml
    #[command(
        about = "Remove a document collection from settings.toml",
        after_help = "Examples:\n  codanna documents remove-collection docs\n\nNote: Run 'codanna documents index' after to clean the index."
    )]
    RemoveCollection {
        /// Collection name to remove
        name: String,
    },
}

/// Query types for retrieving indexed information.
///
/// Supports symbol lookups, relationship queries, impact analysis, and full-text search.
#[derive(Subcommand)]
pub enum RetrieveQuery {
    /// Find a symbol by name
    #[command(
        after_help = "Examples:\n  codanna retrieve symbol main\n  codanna retrieve symbol symbol_id:1771\n  codanna retrieve symbol name:main --json\n  codanna retrieve symbol MyStruct --json | jq '.file'\n  codanna retrieve symbol main --json --fields=id,name,file_path"
    )]
    Symbol {
        /// Positional arguments (symbol name and/or key:value pairs)
        #[arg(num_args = 0..)]
        args: Vec<String>,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Filter output to specific fields (comma-separated)
        #[arg(long, value_delimiter = ',')]
        fields: Option<Vec<String>>,
    },

    /// Show what functions a given function calls
    #[command(
        after_help = "Examples:\n  codanna retrieve calls process_file\n  codanna retrieve calls symbol_id:1771\n  codanna retrieve calls function:process_file --json\n  codanna retrieve calls main --json --fields=name,file_path"
    )]
    Calls {
        /// Positional arguments (function name and/or key:value pairs)
        #[arg(num_args = 0..)]
        args: Vec<String>,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Filter output to specific fields (comma-separated)
        #[arg(long, value_delimiter = ',')]
        fields: Option<Vec<String>>,
    },

    /// Show what functions call a given function
    #[command(
        after_help = "Examples:\n  codanna retrieve callers main\n  codanna retrieve callers symbol_id:1771\n  codanna retrieve callers function:main --json\n  codanna retrieve callers main --json --fields=name,file_path"
    )]
    Callers {
        /// Positional arguments (function name and/or key:value pairs)
        #[arg(num_args = 0..)]
        args: Vec<String>,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Filter output to specific fields (comma-separated)
        #[arg(long, value_delimiter = ',')]
        fields: Option<Vec<String>>,
    },

    /// Show what types implement a given trait
    #[command(
        after_help = "Examples:\n  codanna retrieve implementations Parser\n  codanna retrieve implementations trait:Parser --json\n  codanna retrieve implementations Parser --json --fields=name,file_path"
    )]
    Implementations {
        /// Positional arguments (trait name and/or key:value pairs)
        #[arg(num_args = 0..)]
        args: Vec<String>,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
        /// Filter output to specific fields (comma-separated)
        #[arg(long, value_delimiter = ',')]
        fields: Option<Vec<String>>,
    },

    /// Search for symbols using full-text search
    #[command(
        after_help = "Examples:\n  # Traditional flag format\n  codanna retrieve search \"parse\" --limit 5 --kind function\n  \n  # Key:value format (Unix-style)\n  codanna retrieve search query:parse limit:5 kind:function\n  \n  # Mixed format\n  codanna retrieve search \"parse\" limit:5 --json\n  codanna retrieve search \"parse\" --json --fields=name,file_path"
    )]
    Search {
        /// Positional arguments (query and/or key:value pairs)
        #[arg(num_args = 0..)]
        args: Vec<String>,

        /// Maximum number of results (flag format)
        #[arg(short, long)]
        limit: Option<usize>,

        /// Filter by symbol kind (flag format)
        #[arg(short, long)]
        kind: Option<String>,

        /// Filter by module path (flag format)
        #[arg(short, long)]
        module: Option<String>,

        /// Output in JSON format
        #[arg(long)]
        json: bool,

        /// Filter output to specific fields (comma-separated)
        #[arg(long, value_delimiter = ',')]
        fields: Option<Vec<String>>,
    },

    /// Show information about a symbol
    #[command(
        after_help = "Examples:\n  codanna retrieve describe SimpleIndexer\n  codanna retrieve describe symbol:SimpleIndexer --json\n  codanna retrieve describe main --json --fields=name,kind,calls"
    )]
    Describe {
        /// Positional arguments (symbol name and/or key:value pairs)
        #[arg(num_args = 0..)]
        args: Vec<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
        /// Filter output to specific fields (comma-separated)
        #[arg(long, value_delimiter = ',')]
        fields: Option<Vec<String>>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `--include-proxies`/`--include-unknown` `requires` the
    /// `stop_or_kill_all` group, not the bare `stop_all` field, so the
    /// deprecated `--kill-all` alias (merged into `stop_all` post-parse by
    /// `cli::commands::serve::run`) must also satisfy it at parse time.
    #[test]
    fn test_kill_all_with_include_proxies_parses() {
        let cli =
            Cli::try_parse_from(["codanna", "serve", "--kill-all", "--include-proxies"]).unwrap();
        match cli.command {
            Commands::Serve {
                kill_all,
                include_proxies,
                ..
            } => {
                assert!(kill_all);
                assert!(include_proxies);
            }
            _ => panic!("expected Commands::Serve"),
        }
    }

    #[test]
    fn test_kill_all_with_include_unknown_parses() {
        let cli =
            Cli::try_parse_from(["codanna", "serve", "--kill-all", "--include-unknown"]).unwrap();
        match cli.command {
            Commands::Serve {
                kill_all,
                include_unknown,
                ..
            } => {
                assert!(kill_all);
                assert!(include_unknown);
            }
            _ => panic!("expected Commands::Serve"),
        }
    }
}
