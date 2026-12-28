//! Workspace discovery is bounded by the repository. A command run in an
//! uninitialized repository must not adopt an ancestor's workspace (HOME's or
//! any other), and a command given `--config` must save the settings it loaded.
//!
//! Unix only: the tests redirect HOME through the environment, which does not
//! move the home directory on every platform.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::support::{codanna_binary, index_meta_path, index_root};

/// Upper bound for a `serve` child, so a proxy that keeps serving fails the
/// test instead of hanging it.
const SERVE_DEADLINE: Duration = Duration::from_secs(30);

/// Settings of a workspace at `dir` that indexes its whole tree, with no
/// embedding model. `workspace_root` is set as `codanna init` sets it, and
/// auto-spawn is off so that no proxy can leave a server behind.
fn parent_settings(dir: &Path) -> String {
    format!(
        "index_path = \".codanna/index\"\nworkspace_root = {dir:?}\n\n\
         [indexing]\nparallelism = 97\nindexed_paths = [\".\"]\n\n\
         [semantic_search]\nenabled = false\n\n\
         [server]\nauto_spawn = false\n"
    )
}

/// The CLI command, with HOME independent of the current directory.
fn command_in(home: &Path, cwd: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(codanna_binary());
    command
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .env("CI_SEMANTIC_SEARCH__ENABLED", "false");
    command
}

fn run_in(home: &Path, cwd: &Path, args: &[&str]) -> (i32, String, String) {
    run_in_with_env(home, cwd, &[], args)
}

fn run_in_with_env(
    home: &Path,
    cwd: &Path,
    env: &[(&str, &str)],
    args: &[&str],
) -> (i32, String, String) {
    let output = command_in(home, cwd, args)
        .envs(env.iter().copied())
        .output()
        .expect("run codanna CLI");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Runs a command that may serve until stdin closes. stdin stays open and the
/// output goes to files under `logs`, so the wait is bounded by
/// `SERVE_DEADLINE`; past it the child is killed and the test fails.
fn run_bounded(home: &Path, cwd: &Path, logs: &Path, args: &[&str]) -> (i32, String, String) {
    let stdout_path = logs.join("serve.stdout");
    let stderr_path = logs.join("serve.stderr");
    let log = |path: &Path| std::fs::File::create(path).expect("create log file");
    let read = |path: &Path| {
        String::from_utf8_lossy(&std::fs::read(path).expect("read log file")).into_owned()
    };
    let mut child = command_in(home, cwd, args)
        .stdin(Stdio::piped())
        .stdout(log(&stdout_path))
        .stderr(log(&stderr_path))
        .spawn()
        .expect("spawn codanna CLI");

    let deadline = Instant::now() + SERVE_DEADLINE;
    loop {
        if let Some(status) = child.try_wait().expect("poll child") {
            return (
                status.code().unwrap_or(-1),
                read(&stdout_path),
                read(&stderr_path),
            );
        }
        if Instant::now() >= deadline {
            child.kill().expect("kill child");
            child.wait().expect("reap child");
            panic!(
                "{args:?} still running after {SERVE_DEADLINE:?}\n{}\n{}",
                read(&stdout_path),
                read(&stderr_path)
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// A temporary tree that is itself a repository, so no upward walk escapes it,
/// holding an empty HOME. Returns the guard, the canonical root and the HOME.
fn isolated_tree() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp = tempfile::TempDir::new().expect("temp tree");
    let root = temp.path().canonicalize().expect("canonical root");
    make_dir(&root.join(".git"));
    let home = root.join("home");
    make_dir(&home);
    (temp, root, home)
}

fn make_dir(dir: &Path) {
    std::fs::create_dir_all(dir).expect("create directory");
}

fn write(path: &Path, content: &str) {
    make_dir(path.parent().expect("file has a parent"));
    std::fs::write(path, content).expect("write file");
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).expect("read file")
}

fn read_table(path: &Path) -> toml::Table {
    read(path).parse().expect("settings stay valid TOML")
}

/// The `Error:` line of `stderr`. Warnings printed before it share some of its
/// wording, so assertions on the error must not look at the whole stream.
fn error_line(stderr: &str) -> &str {
    stderr
        .lines()
        .find(|line| line.starts_with("Error: "))
        .unwrap_or_default()
}

/// Makes `dir` a configured workspace with one decoy source file.
/// Returns its `settings.toml`.
fn make_workspace_with_decoy(dir: &Path) -> PathBuf {
    let settings = dir.join(".codanna/settings.toml");
    write(&settings, &parent_settings(dir));
    write(&dir.join("decoy.rs"), "pub fn decoy_symbol() {}\n");
    settings
}

/// A standalone repository with one source file and no workspace of its own.
fn make_uninitialized_repo(dir: &Path) {
    make_dir(&dir.join(".git"));
    write(&dir.join("src/lib.rs"), "pub fn repo_symbol() {}\n");
}

/// Runs `index .` in an uninitialized `repo` below the configured `parent`
/// and asserts the repository got its own workspace and the parent none.
fn assert_index_stays_in_repo(home: &Path, parent: &Path, repo: &Path) {
    let settings = make_workspace_with_decoy(parent);
    let settings_before = read(&settings);
    make_uninitialized_repo(repo);

    let (exit, stdout, stderr) = run_in(home, repo, &["index", ".", "--no-progress"]);
    assert_eq!(exit, 0, "index must succeed\n{stdout}\n{stderr}");
    assert!(
        repo.join(".codanna/settings.toml").is_file(),
        "the repository must get its own settings\n{stdout}\n{stderr}"
    );
    assert!(
        index_root(repo).join("current").is_file() && index_meta_path(repo).is_file(),
        "the repository must get its own published index\n{stdout}\n{stderr}"
    );

    let (exit, stdout, stderr) = run_in(home, repo, &["retrieve", "symbol", "repo_symbol"]);
    assert_eq!(exit, 0, "the repo symbol must be found\n{stdout}\n{stderr}");
    assert!(stdout.contains("src/lib.rs"), "{stdout}\n{stderr}");

    let (exit, stdout, stderr) = run_in(home, repo, &["retrieve", "symbol", "decoy_symbol"]);
    assert_ne!(exit, 0, "the decoy must not be found\n{stdout}\n{stderr}");
    assert!(!stdout.contains("decoy.rs"), "{stdout}\n{stderr}");

    assert!(
        !index_root(parent).exists(),
        "no index may be created for the parent workspace"
    );
    assert_eq!(
        read(&settings),
        settings_before,
        "the parent settings must be unchanged"
    );
}

#[test]
fn test_index_in_uninitialized_repo_ignores_home_workspace() {
    let (_temp, _root, home) = isolated_tree();

    assert_index_stays_in_repo(&home, &home, &home.join("project"));
}

#[test]
fn test_index_in_uninitialized_repo_ignores_parent_workspace() {
    let (_temp, root, home) = isolated_tree();
    let parent = root.join("parent");

    assert_index_stays_in_repo(&home, &parent, &parent.join("project"));
}

#[test]
fn test_retrieve_in_uninitialized_repo_does_not_open_home_index() {
    let (_temp, _root, home) = isolated_tree();
    make_workspace_with_decoy(&home);
    let repo = home.join("project");
    make_uninitialized_repo(&repo);
    let args = ["retrieve", "symbol", "decoy_symbol"];

    let (exit, stdout, stderr) = run_in(&home, &repo, &args);
    assert_ne!(exit, 0, "retrieve must fail\n{stdout}\n{stderr}");
    assert!(
        !index_root(&home).exists(),
        "retrieve must not create an index for HOME\n{stdout}\n{stderr}"
    );

    // Only a published HOME index can show whether retrieve opens it.
    let (exit, stdout, stderr) = run_in(&home, &home, &["index", ".", "--no-progress"]);
    assert_eq!(exit, 0, "indexing HOME must succeed\n{stdout}\n{stderr}");

    let (exit, stdout, stderr) = run_in(&home, &repo, &args);
    assert_ne!(
        exit, 0,
        "retrieve must not answer from the HOME index\n{stdout}\n{stderr}"
    );
    assert!(!stdout.contains("decoy.rs"), "{stdout}\n{stderr}");
}

#[test]
fn test_add_dir_does_not_create_home_settings() {
    let (_temp, _root, home) = isolated_tree();
    make_dir(&home.join(".codanna"));
    let project = home.join("project");
    make_dir(&project);

    let (exit, stdout, stderr) = run_in(&home, &project, &["add-dir", "."]);

    assert_eq!(exit, 1, "add-dir must fail\n{stdout}\n{stderr}");
    let error = error_line(&stderr);
    assert!(
        error.contains("No configuration file found")
            && error.contains("codanna init")
            && error.contains("--config"),
        "the error must name `codanna init` and `--config`\n{stdout}\n{stderr}"
    );
    assert!(
        !home.join(".codanna/settings.toml").exists(),
        "add-dir must not create settings in HOME"
    );
}

#[test]
fn test_add_collection_with_config_preserves_parent_settings() {
    let (_temp, root, home) = isolated_tree();
    let parent = root.join("parent");
    let settings = make_workspace_with_decoy(&parent);
    let repo = parent.join("project");
    make_uninitialized_repo(&repo);
    make_dir(&repo.join("docs"));
    // The repository's own settings differ, so saving anything other than
    // the file named by `--config` would be visible in the parent's.
    write(
        &repo.join(".codanna/settings.toml"),
        "[indexing]\nparallelism = 3\n\n[semantic_search]\nenabled = false\n",
    );

    let (exit, stdout, stderr) = run_in(
        &home,
        &repo,
        &[
            "--config",
            "../.codanna/settings.toml",
            "documents",
            "add-collection",
            "repo-docs",
            "docs",
        ],
    );
    assert_eq!(exit, 0, "add-collection must succeed\n{stdout}\n{stderr}");

    let saved = read_table(&settings);
    assert_eq!(
        saved["indexing"]["parallelism"].as_integer(),
        Some(97),
        "the parent's own values must survive\n{saved}"
    );
    assert!(
        saved["documents"]["collections"].get("repo-docs").is_some(),
        "the collection must be added\n{saved}"
    );
}

#[test]
fn test_config_in_uninitialized_repo_ignores_ancestor_settings() {
    for ancestor_is_home in [true, false] {
        let (_temp, root, home) = isolated_tree();
        let ancestor = if ancestor_is_home {
            home.clone()
        } else {
            root.join("parent")
        };
        make_workspace_with_decoy(&ancestor);
        let repo = ancestor.join("project");
        make_uninitialized_repo(&repo);

        let (exit, stdout, stderr) = run_in(&home, &repo, &["config"]);
        assert_eq!(exit, 0, "config must succeed\n{stdout}\n{stderr}");
        assert!(
            !stdout.contains("parallelism = 97"),
            "config must not show the settings of {}\n{stdout}\n{stderr}",
            ancestor.display()
        );

        let (exit, stdout, stderr) = run_in(&home, &repo, &["list-dirs"]);
        assert_eq!(exit, 0, "list-dirs must succeed\n{stdout}\n{stderr}");
        assert!(
            stdout.contains("(none configured)"),
            "list-dirs must not show the directories of {}\n{stdout}\n{stderr}",
            ancestor.display()
        );
    }
}

#[test]
fn test_proxy_in_uninitialized_repo_ignores_home_workspace() {
    let (_temp, root, home) = isolated_tree();
    make_workspace_with_decoy(&home);
    let repo = home.join("project");
    make_uninitialized_repo(&repo);

    let (exit, stdout, stderr) = run_bounded(&home, &repo, &root, &["serve", "--proxy"]);

    assert_eq!(exit, 1, "the proxy must fail\n{stdout}\n{stderr}");
    let error = stderr
        .lines()
        .find(|line| line.contains("could not resolve workspace root"))
        .unwrap_or_else(|| panic!("no workspace root error\n{stdout}\n{stderr}"));
    assert!(error.contains("workspace_root"), "{stdout}\n{stderr}");
    assert!(
        !home.join(".codanna/serve.json").exists(),
        "no server may be recorded for HOME"
    );
}

#[test]
fn test_missing_relative_config_does_not_load_ancestor() {
    let (_temp, root, home) = isolated_tree();
    let parent = root.join("parent");
    let parent_file = make_workspace_with_decoy(&parent);
    let parent_before = read(&parent_file);
    let repo = parent.join("project");
    make_uninitialized_repo(&repo);
    make_dir(&repo.join("docs"));

    // `add-collection` reloads the file before saving it, so the settings a
    // command runs on have to be observed separately.
    let (exit, stdout, stderr) = run_in(
        &home,
        &repo,
        &["--config", ".codanna/settings.toml", "config"],
    );
    assert_eq!(exit, 0, "config must succeed\n{stdout}\n{stderr}");
    assert!(
        !stdout.contains("parallelism = 97"),
        "a missing --config file must not load the parent's\n{stdout}\n{stderr}"
    );
    assert!(
        stderr
            .lines()
            .any(|line| line.starts_with("Warning: --config ")
                && line.contains(".codanna/settings.toml")
                && line.contains("default configuration")),
        "a missing --config file must be reported on stderr\n{stdout}\n{stderr}"
    );
    assert!(!stdout.contains("Warning:"), "{stdout}\n{stderr}");

    let (exit, stdout, stderr) = run_in(
        &home,
        &repo,
        &[
            "--config",
            ".codanna/settings.toml",
            "documents",
            "add-collection",
            "repo-docs",
            "docs",
        ],
    );
    assert_eq!(exit, 0, "add-collection must succeed\n{stdout}\n{stderr}");

    let saved = read_table(&repo.join(".codanna/settings.toml"));
    assert!(
        saved["documents"]["collections"].get("repo-docs").is_some(),
        "the collection must be added\n{saved}"
    );
    assert_ne!(
        saved["indexing"]["parallelism"].as_integer(),
        Some(97),
        "the parent's values must not be copied\n{saved}"
    );
    assert_eq!(
        saved
            .get("workspace_root")
            .and_then(toml::Value::as_str)
            .map(Path::new),
        Some(repo.as_path()),
        "the new file must record its own workspace\n{saved}"
    );
    assert_eq!(
        read(&parent_file),
        parent_before,
        "the parent settings must be unchanged"
    );
}

#[test]
fn test_remove_collection_with_config_edits_that_file() {
    let (_temp, root, home) = isolated_tree();
    let parent = root.join("parent");
    let parent_file = make_workspace_with_decoy(&parent);
    write(
        &parent_file,
        &format!(
            "{}\n[documents.collections.parent-docs]\npaths = [\"docs\"]\n",
            parent_settings(&parent)
        ),
    );
    let repo = parent.join("project");
    make_uninitialized_repo(&repo);
    let repo_file = repo.join(".codanna/settings.toml");
    write(
        &repo_file,
        "[indexing]\nparallelism = 3\n\n[semantic_search]\nenabled = false\n",
    );
    let repo_before = read(&repo_file);

    let (exit, stdout, stderr) = run_in(
        &home,
        &repo,
        &[
            "--config",
            "../.codanna/settings.toml",
            "documents",
            "remove-collection",
            "parent-docs",
        ],
    );
    assert_eq!(
        exit, 0,
        "remove-collection must succeed\n{stdout}\n{stderr}"
    );

    let saved = read_table(&parent_file);
    assert!(
        saved
            .get("documents")
            .and_then(|documents| documents.get("collections"))
            .and_then(|collections| collections.get("parent-docs"))
            .is_none(),
        "the collection must be removed\n{saved}"
    );
    assert_eq!(
        saved["indexing"]["parallelism"].as_integer(),
        Some(97),
        "the parent's own values must survive\n{saved}"
    );
    assert_eq!(
        saved
            .get("workspace_root")
            .and_then(toml::Value::as_str)
            .map(Path::new),
        Some(parent.as_path()),
        "the parent's workspace_root must survive\n{saved}"
    );
    assert_eq!(
        read(&repo_file),
        repo_before,
        "the repository's settings must be unchanged"
    );
}

#[test]
fn test_env_overrides_apply_but_are_not_saved() {
    let (_temp, root, home) = isolated_tree();
    let parent = root.join("parent");
    let settings = make_workspace_with_decoy(&parent);
    let extra = root.join("extra");
    make_dir(&extra);
    make_dir(&parent.join("docs"));
    let config = settings.to_str().expect("UTF-8 temp path");
    let nested = [("CI_INDEXING__PARALLELISM", "89")];
    let run = |env: &[(&str, &str)], command: &[&str]| {
        let args = [&["--config", config], command].concat();
        let (exit, stdout, stderr) = run_in_with_env(&home, &parent, env, &args);
        assert_eq!(exit, 0, "{command:?} must succeed\n{stdout}\n{stderr}");
        stdout
    };
    let shows = |stdout: &str, line: &str| stdout.lines().any(|shown| shown.trim() == line);

    let stdout = run(&nested, &["config"]);
    assert!(
        shows(&stdout, "parallelism = 89"),
        "the `__` form must override the file\n{stdout}"
    );
    let stdout = run(&[("CI_INDEXING_PARALLELISM", "61")], &["config"]);
    assert!(
        shows(&stdout, "parallelism = 97"),
        "the single-underscore form must not apply\n{stdout}"
    );

    run(
        &nested,
        &["add-dir", extra.to_str().expect("UTF-8 temp path")],
    );
    run(
        &nested,
        &["documents", "add-collection", "env-docs", "docs"],
    );

    let saved = read_table(&settings);
    assert!(
        saved["indexing"]["indexed_paths"]
            .as_array()
            .is_some_and(|paths| paths.len() == 2),
        "add-dir must have saved\n{saved}"
    );
    assert!(
        saved["documents"]["collections"].get("env-docs").is_some(),
        "add-collection must have saved\n{saved}"
    );
    assert_eq!(
        saved["indexing"]["parallelism"].as_integer(),
        Some(97),
        "the env override must not be saved\n{saved}"
    );
}

#[test]
fn test_index_from_subdirectory_prints_workspace_index_path() {
    let (_temp, root, home) = isolated_tree();
    let repo = root.join("repo");
    make_workspace_with_decoy(&repo);
    let sub = repo.join("sub");
    write(&sub.join("s.rs"), "pub fn sub_symbol() {}\n");

    let (exit, stdout, stderr) =
        run_in(&home, &sub, &["index", "s.rs", "--force", "--no-progress"]);

    assert_eq!(exit, 0, "index must succeed\n{stdout}\n{stderr}");
    let expected = format!("Index saved to: {}", index_root(&repo).display());
    assert!(
        stdout.lines().any(|line| line == expected),
        "expected the line `{expected}`\n{stdout}\n{stderr}"
    );
    assert!(
        index_root(&repo).join("current").is_file(),
        "the index must be published in the workspace root\n{stdout}\n{stderr}"
    );
    assert!(
        !sub.join(".codanna").exists(),
        "no workspace may be created in the subdirectory"
    );
}

#[test]
fn test_index_completes_workspace_directory_without_settings() {
    let (_temp, root, home) = isolated_tree();
    let repo = root.join("repo");
    make_uninitialized_repo(&repo);
    make_dir(&repo.join(".codanna"));
    let sub = repo.join("src");

    let (exit, stdout, stderr) = run_in(&home, &sub, &["index", "lib.rs", "--no-progress"]);

    assert_eq!(exit, 0, "index must succeed\n{stdout}\n{stderr}");
    assert!(
        repo.join(".codanna/settings.toml").is_file(),
        "the settings belong in the workspace directory\n{stdout}\n{stderr}"
    );
    assert!(
        !sub.join(".codanna").exists(),
        "no workspace may be created in the subdirectory\n{stdout}\n{stderr}"
    );
}

#[test]
fn test_index_in_home_without_workspace_fails_and_writes_nothing() {
    let (_temp, _root, home) = isolated_tree();
    make_dir(&home.join(".codanna"));
    write(&home.join("lib.rs"), "pub fn home_symbol() {}\n");

    for args in [&["index"][..], &["index", "."][..]] {
        let (exit, stdout, stderr) = run_in(&home, &home, args);

        assert_eq!(exit, 1, "{args:?}\n{stdout}\n{stderr}");
        let error = error_line(&stderr);
        assert!(
            error.contains("home directory has no codanna workspace")
                && error.contains("codanna init")
                && error.contains("--config"),
            "{args:?}\n{stdout}\n{stderr}"
        );
        for created in [".codanna/settings.toml", ".codanna/index", ".codannaignore"] {
            assert!(
                !home.join(created).exists(),
                "{args:?} must not create {created}\n{stdout}\n{stderr}"
            );
        }
    }
}

#[test]
fn test_index_in_home_after_init() {
    let (_temp, _root, home) = isolated_tree();
    write(&home.join("lib.rs"), "pub fn home_symbol() {}\n");

    let (exit, stdout, stderr) = run_in(&home, &home, &["init"]);
    assert_eq!(exit, 0, "init must succeed\n{stdout}\n{stderr}");

    let (exit, stdout, stderr) = run_in(&home, &home, &["index", ".", "--no-progress"]);
    assert_eq!(exit, 0, "index must succeed\n{stdout}\n{stderr}");

    let (exit, stdout, stderr) = run_in(&home, &home, &["retrieve", "symbol", "home_symbol"]);
    assert_eq!(exit, 0, "the symbol must be found\n{stdout}\n{stderr}");
}

#[test]
fn test_index_in_home_with_corrupt_settings_reports_config_error() {
    let (_temp, _root, home) = isolated_tree();
    write(&home.join(".codanna/settings.toml"), "not toml [\n");

    let (exit, stdout, stderr) = run_in(&home, &home, &["index", "."]);

    assert_ne!(exit, 0, "index must fail\n{stdout}\n{stderr}");
    assert!(stderr.contains("Configuration error"), "{stdout}\n{stderr}");
}

#[test]
fn test_index_does_not_adopt_stray_config_dir_outside_repository_root() {
    let (_temp, root, home) = isolated_tree();
    let stray = root.join("plain");
    make_dir(&stray.join(".codanna"));
    let sub = stray.join("sub");
    write(&sub.join("lib.rs"), "pub fn sub_symbol() {}\n");

    let (exit, stdout, stderr) = run_in(&home, &sub, &["index", "lib.rs", "--no-progress"]);

    assert_eq!(exit, 0, "index must succeed\n{stdout}\n{stderr}");
    let initialized = format!("Initializing project configuration in {}", sub.display());
    assert!(
        stderr.lines().any(|line| line == initialized),
        "{stdout}\n{stderr}"
    );
    assert!(
        sub.join(".codanna/settings.toml").is_file(),
        "{stdout}\n{stderr}"
    );
    assert!(
        !stray.join(".codanna/settings.toml").exists(),
        "the stray directory must be left alone\n{stdout}\n{stderr}"
    );
}

/// A `--config` file without `workspace_root` still names its workspace, so
/// `reindex` accepts paths inside it from any directory below.
#[test]
fn test_reindex_with_config_is_confined_to_the_config_workspace() {
    let (_temp, root, home) = isolated_tree();
    let parent = root.join("parent");
    write(
        &parent.join(".codanna/settings.toml"),
        "[semantic_search]\nenabled = false\n",
    );
    write(&parent.join("other/other.rs"), "pub fn other_symbol() {}\n");
    write(&root.join("outside.rs"), "pub fn outside_symbol() {}\n");
    let sub = parent.join("sub");
    make_dir(&sub);
    let config = "../.codanna/settings.toml";
    let (exit, stdout, stderr) = run_in(
        &home,
        &sub,
        &["--config", config, "index", "../other", "--no-progress"],
    );
    assert_eq!(exit, 0, "index must succeed\n{stdout}\n{stderr}");

    let reindex = |path: &Path| {
        let args = format!(
            "{{\"paths\":[{:?}]}}",
            path.to_str().expect("UTF-8 temp path")
        );
        run_in(
            &home,
            &sub,
            &["--config", config, "mcp", "reindex", "--args", &args],
        )
    };

    let (exit, stdout, stderr) = reindex(&parent.join("other/other.rs"));
    assert_eq!(exit, 0, "a workspace path\n{stdout}\n{stderr}");

    let (exit, stdout, stderr) = reindex(&root.join("outside.rs"));
    assert_ne!(exit, 0, "an outside path\n{stdout}\n{stderr}");
    assert!(
        format!("{stdout}{stderr}").contains("outside the workspace root"),
        "{stdout}\n{stderr}"
    );
}

#[test]
fn test_relative_config_below_current_dir_keeps_index_in_workspace() {
    let (_temp, root, home) = isolated_tree();
    let parent = root.join("parent");
    make_workspace_with_decoy(&parent);

    let (exit, stdout, stderr) = run_in(
        &home,
        &root,
        &[
            "--config",
            "parent/.codanna/settings.toml",
            "index",
            "--no-progress",
        ],
    );

    assert_eq!(exit, 0, "index must succeed\n{stdout}\n{stderr}");
    assert!(
        index_root(&parent).join("current").is_file(),
        "{stdout}\n{stderr}"
    );
    assert!(
        !parent.join("parent").exists(),
        "the index must not be nested under the workspace\n{stdout}\n{stderr}"
    );
}

#[test]
fn test_table_named_ci_variables_are_ignored() {
    let (_temp, root, home) = isolated_tree();
    let parent = root.join("parent");
    let settings = make_workspace_with_decoy(&parent);
    let config = settings.to_str().expect("UTF-8 temp path");
    let env = [
        ("CI_SERVER", "yes"),
        ("CI_LOGGING", "1"),
        ("CI_SERVER__MODE", "http"),
    ];

    for args in [&["config"][..], &["--config", config, "config"][..]] {
        let (exit, stdout, stderr) = run_in_with_env(&home, &parent, &env, args);

        assert_eq!(exit, 0, "{args:?}\n{stdout}\n{stderr}");
        assert!(
            stdout.lines().any(|line| line.trim() == "mode = \"http\""),
            "the `__` form must still override\n{stdout}\n{stderr}"
        );
    }

    let inline = [("CI_SERVER", "{mode=\"http\"}")];
    let (exit, stdout, stderr) = run_in_with_env(&home, &parent, &inline, &["config"]);
    assert_eq!(exit, 0, "{stdout}\n{stderr}");
    assert!(
        stdout.lines().any(|line| line.trim() == "mode = \"http\""),
        "an inline table must still override\n{stdout}\n{stderr}"
    );
}
