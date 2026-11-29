//! Language Server Protocol backend for Typhon.
//!
//! Implements a `tower-lsp-server` backend that re-runs the type-check
//! pipeline whenever a file is opened or changed and publishes the resulting
//! diagnostics back to the editor. Hover, go-to-definition, completion, and
//! code-action requests are served from a cached [`ResolvedModule`] so
//! repeated queries on unchanged files skip the name-resolution pass.

use std::collections::HashMap;
use std::sync::Arc;

use miette::{Diagnostic as MietteDiagnostic, LabeledSpan};
use tokio::sync::Mutex;
use tower_lsp_server::ls_types::{
    CodeAction, CodeActionKind, CodeActionOrCommand, CodeActionParams,
    CodeActionProviderCapability, CodeActionResponse, CompletionItem, CompletionItemKind,
    CompletionOptions, CompletionParams, CompletionResponse, Diagnostic, DiagnosticSeverity,
    DidChangeTextDocumentParams, DidChangeWatchedFilesParams, DidCloseTextDocumentParams,
    DidOpenTextDocumentParams, Documentation, GotoDefinitionParams, GotoDefinitionResponse, Hover,
    HoverContents, HoverParams, HoverProviderCapability, InitializeParams, InitializeResult,
    InitializedParams, Location, MarkupContent, MarkupKind, MessageType, NumberOrString, OneOf,
    Position, Range, SemanticTokensFullOptions, SemanticTokensOptions, SemanticTokensParams,
    SemanticTokensResult, SemanticTokensServerCapabilities, ServerCapabilities,
    TextDocumentSyncCapability, TextDocumentSyncKind, TextEdit, Uri, WorkspaceEdit,
};
use tower_lsp_server::{jsonrpc, Client, LanguageServer, LspService, Server};
use tyc_db::{
    check_source_file, check_source_file_with_imports, module_shapes_query, preprocessed_full,
    preprocessed_text, resolved_module_arc, set_source_text, ArcPreprocessResult, ModuleShapes,
    SourceFile, TycDatabase,
};
use tyc_diagnostics::TycError;
use tyc_resolve::{
    BindingKind, ClassKind, ImportInfo, Mutability, ResolveOptions, ResolvedModule, SymbolAtOffset,
};

mod members;
mod position_map;
mod semantic;
mod stdlib_stubs;
mod transport;
mod venv_introspect;

/// Manual resolved-module cache for cross-file import resolution.
///
/// Keyed by file:// URI; value is `(preprocessed_text, Arc<ResolvedModule>)`.
/// Used only for target files that may not be open in the editor (no Salsa
/// `SourceFile` handle).  Same-file hover/definition/completion use the
/// Salsa-tracked `resolved_module` query instead.
type ResolvedCache = Arc<Mutex<HashMap<String, (String, Arc<ResolvedModule>)>>>;

/// Per-project-root cache of the editor lint knobs, tagged with the
/// `typhon.toml` mtime they were read from (see the field doc on
/// [`Backend::lint_options_cache`]). Aliased to keep the field type under
/// clippy's `type_complexity` threshold, matching [`ResolvedCache`].
/// Cache key for a project's `typhon.toml`: a hash of its bytes.
///
/// The caches below existed to avoid re-parsing the config on every keystroke,
/// and were keyed on mtime alone. On a filesystem with coarse timestamp
/// resolution two saves inside one tick share an mtime, so an editor that does
/// not send the optional watched-file notification would keep serving the
/// stale `off`/`warn`/`error` settings until the next write or a restart —
/// the editor and CI disagreeing about severity, which is the exact defect
/// these knobs were wired up to fix. Hashing the bytes removes the window
/// entirely; the read is a page-cached ~1 KB file, negligible beside the
/// type-check it gates, and the parse (the actual cost) is still skipped on a
/// hit. `None` means "unreadable" and always misses. (PR #360 review, Codex P2.)
fn config_fingerprint(root: &std::path::Path) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let bytes = std::fs::read(root.join("typhon.toml")).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    Some(hasher.finish())
}

type LintOptionsCache =
    Arc<Mutex<HashMap<std::path::PathBuf, (Option<u64>, tyc_analyse::LintOptions)>>>;

/// Per-project-root cache of the `[strictness]` *severity* knobs, tagged with
/// the `typhon.toml` mtime they were read from — the severity twin of
/// [`LintOptionsCache`], and cached for the same reason: `check_and_publish`
/// runs per keystroke, and re-reading + re-parsing `typhon.toml` on every one
/// was exactly what the mtime-keyed lint-options cache was introduced to
/// avoid (PR #192 review). `SeverityOverrides` holds `String`s, so entries are
/// cloned rather than copied.
type SeverityOverridesCache =
    Arc<Mutex<HashMap<std::path::PathBuf, (Option<u64>, tyc_diagnostics::SeverityOverrides)>>>;

/// One project's source listing (`.dty` stubs, `.ty` sources) from the shared
/// symlink-safe walk, with the time it was taken.
#[derive(Debug, Clone)]
struct SourceWalk {
    taken: std::time::Instant,
    dty: Vec<std::path::PathBuf>,
    ty: Vec<std::path::PathBuf>,
}

/// How long a cached [`SourceWalk`] serves checks before the tree is walked
/// again. Watched-file create/delete events and opening a file the listing
/// does not contain refresh it sooner; the bound covers editors that send
/// neither.
const SOURCE_WALK_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// Per-source-directory [`SourceWalk`] cache. A plain `std` mutex: it is only
/// touched from blocking threads, for the length of a lookup or a walk.
type SourceWalkCache = Arc<std::sync::Mutex<HashMap<std::path::PathBuf, SourceWalk>>>;

/// The project's sources, from the cache when fresh. `current` is the file
/// being checked: a listing that lacks it (a file created since the walk) is
/// refreshed rather than served.
fn project_sources(
    cache: &SourceWalkCache,
    src_dir: &std::path::Path,
    current: Option<&std::path::Path>,
) -> SourceWalk {
    let mut guard = match cache.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if let Some(walk) = guard.get(src_dir) {
        let fresh = walk.taken.elapsed() < SOURCE_WALK_TTL;
        let knows_current = current.is_none_or(|c| {
            !c.starts_with(src_dir)
                || c.extension().is_none_or(|e| e != "ty")
                || walk.ty.iter().any(|f| f == c)
        });
        if fresh && knows_current {
            return walk.clone();
        }
    }
    let walk = SourceWalk {
        taken: std::time::Instant::now(),
        dty: collect_files_with_ext(src_dir, "dty"),
        ty: collect_files_with_ext(src_dir, "ty"),
    };
    guard.insert(src_dir.to_path_buf(), walk.clone());
    walk
}

/// The Typhon LSP backend. Holds a single shared salsa database and the
/// `Client` handle used to send notifications back to the editor.
///
/// The database is wrapped in [`Arc<tokio::sync::Mutex<_>>`] so the
/// `check_source_file` call can run on a blocking executor thread without
/// pinning the async runtime — concurrent `hover` and `shutdown`
/// requests stay responsive while a file is being checked.
#[derive(Clone)]
pub struct Backend {
    client: Client,
    db: Arc<Mutex<TycDatabase>>,
    log_level: LogLevel,
    /// Per-document Salsa handles, keyed by URI string.
    ///
    /// The [`SourceFile`] handle is the Salsa input for this document; on
    /// `did_change` it is updated via `tyc_db::set_source_text` so Salsa
    /// propagates invalidations incrementally rather than creating a fresh
    /// entity — and so byte-identical text doesn't invalidate anything at all.
    /// Raw text is stored inside the Salsa input itself and read back via
    /// `source_file.text(db)` when needed, avoiding dual-state synchronisation.
    ///
    /// This map is also the authoritative text for *every* open file, not
    /// just the one being checked: the cross-module shape builder reads
    /// sibling modules through these handles rather than from disk.
    documents: Arc<Mutex<HashMap<String, SourceFile>>>,
    /// Resolved-module cache for cross-file import resolution.
    ///
    /// Stores resolved modules for target files that may not be open in the
    /// editor (no Salsa SourceFile).  Keyed by file:// URI; evicted when
    /// the preprocessed text changes.
    resolved_cache: ResolvedCache,
    /// Per-project-root introspection caches. Keyed on the directory
    /// containing the project's `typhon.toml`; value is a Mutex-guarded
    /// cache that shells to `.venv/bin/python` on misses and remembers
    /// the result. One cache per project keeps unrelated workspaces
    /// from sharing module results — different venvs have different
    /// installed packages.
    ///
    /// The *inner* mutex is a `std::sync::Mutex` (not a `tokio::Mutex`)
    /// because every consumer holds it across a synchronous subprocess
    /// call, and `tokio::Mutex::blocking_lock` panics from an async
    /// context. The whole introspection block is wrapped in
    /// `tokio::task::spawn_blocking` at the call site so the
    /// single-threaded LSP runtime keeps serving unrelated requests.
    introspection: Arc<
        Mutex<
            HashMap<std::path::PathBuf, Arc<std::sync::Mutex<venv_introspect::IntrospectionCache>>>,
        >,
    >,
    /// Per-project-root signature caches for *type checking* (distinct from
    /// `introspection`, which serves member completion). Holds a
    /// [`tyc_venv::VenvSignatures`] so live diagnostics flag wrong-typed /
    /// wrong-arity third-party calls — the same enrichment `tyc check` /
    /// `tyc build` perform, reused across keystrokes (the cache invalidates
    /// itself on `.venv` change). Same tokio-outer / std-inner locking as
    /// `introspection`: the enrichment shells to Python inside
    /// `spawn_blocking`.
    signature_caches:
        Arc<Mutex<HashMap<std::path::PathBuf, Arc<std::sync::Mutex<tyc_venv::VenvSignatures>>>>>,
    /// Per-project-root auto-import index. Keyed on the directory
    /// containing the project's `typhon.toml`; value is a Mutex-guarded
    /// `ProjectIndex` that's refreshed lazily on every completion
    /// request. Same locking shape as `introspection`: tokio outer,
    /// std inner because refresh + parse runs inside `spawn_blocking`.
    project_indexes: Arc<Mutex<HashMap<std::path::PathBuf, Arc<std::sync::Mutex<ProjectIndex>>>>>,
    /// Per-project-root index of project source files registered with
    /// the Salsa database. Used by the cross-module shape lookup so
    /// `module_shapes_query` can cache extraction on file-text basis:
    /// a keystroke in `src/main.ty` doesn't re-parse `src/clients.ty`.
    ///
    /// Outer key: project root path (the directory containing
    /// `typhon.toml`). Inner: dotted module name (e.g. `"foo.bar"`)
    /// → Salsa `SourceFile` handle.
    ///
    /// Entries are refreshed lazily inside `check_and_publish`: every
    /// `.ty` / `.dty` file under the project's src tree is registered
    /// before the cross-module shape map is assembled. A file the client
    /// has open reuses that document's [`SourceFile`] handle verbatim
    /// (one input per file); the rest have their on-disk text pushed
    /// through `tyc_db::set_source_text`, which writes only on a real
    /// change.
    project_files: Arc<Mutex<HashMap<std::path::PathBuf, HashMap<String, SourceFile>>>>,
    /// Last document version we've already kicked off a venv-
    /// introspection prewarm for, keyed by URI. Used to debounce
    /// the per-keystroke prewarm: when the editor sends ten
    /// `did_change` events in a row, only the first spawns the
    /// background introspection task. Subsequent calls bail out as
    /// soon as the version matches.
    ///
    /// Keyed by full URI string so two files in the same project
    /// don't share state. `None` version is treated as "always run"
    /// because `tower-lsp-server` reserves the unversioned shape
    /// for the synthetic-open form (`source_file_for` injecting an
    /// untracked file).
    prewarmed_versions: Arc<Mutex<HashMap<String, i32>>>,
    /// Per-project-root cache of the `[strictness]` knobs that gate the
    /// editor advisory lints (`suggest-gather`, `allow-secret-comptime`),
    /// keyed by the project root directory and tagged with the
    /// `typhon.toml` modification time it was read from. A keystroke neither
    /// re-reads + re-parses the file (the `stat` is far cheaper) nor risks
    /// going stale: a changed mtime forces a re-read on the very next check,
    /// so the knobs stay current even for an editor that never sends
    /// `workspace/didChangeWatchedFiles`. The watcher additionally re-checks
    /// open documents on a `typhon.toml` edit so the refresh is immediate.
    lint_options_cache: LintOptionsCache,
    /// Mtime-keyed cache of the `[strictness]` severity knobs — same policy
    /// and staleness story as [`Self::lint_options_cache`], for the
    /// `apply_severity_overrides` pass that runs on every check.
    severity_overrides_cache: SeverityOverridesCache,
    /// Declared workspace root URI from the client (`InitializeParams`).
    workspace_root: Arc<Mutex<Option<Uri>>>,
    /// Cached per-project source listings (W4-08): the walk used to run on
    /// every keystroke.
    source_walks: SourceWalkCache,
    /// Set by the `shutdown` request. `exit` (or the client hanging up)
    /// without it is an abnormal termination: exit code 1, per the spec.
    shutdown_requested: Arc<std::sync::atomic::AtomicBool>,
    /// Salsa inputs of documents the client closed, by URI. Salsa never frees
    /// an input, so a reopen reuses the old one instead of allocating another
    /// (W4-11: 300 reopen cycles grew RSS from 5 MB to 75 MB).
    closed_documents: Arc<Mutex<HashMap<String, SourceFile>>>,
    /// `typhon.toml` files currently reported invalid, with the reported
    /// message, so a fix clears the report and an unchanged error is not
    /// republished on every keystroke.
    config_errors: Arc<Mutex<HashMap<std::path::PathBuf, String>>>,
    /// Latest version the client sent for each open document. Edits that
    /// arrive out of order never overwrite newer text, and every publish
    /// carries the version its text came from.
    doc_versions: Arc<std::sync::Mutex<HashMap<String, i32>>>,
    /// Per-document check generation (W4-10). Every edit, close or refresh
    /// bumps it; a scheduled check runs only if its generation is still
    /// current when its debounce expires, stops between phases once it is
    /// not, and never publishes a superseded result.
    check_generations: Arc<std::sync::Mutex<HashMap<String, u64>>>,
}

/// How long an edit waits for the next keystroke before it is checked
/// (W4-10). A burst of edits is checked once, after the last one.
const EDIT_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(100);

/// Lock a `std` mutex, recovering the data if a panicking holder poisoned it.
fn lock_std<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

/// `true` when `gen` is still `uri`'s current check generation.
fn generation_is_current(
    generations: &std::sync::Mutex<HashMap<String, u64>>,
    uri: &str,
    gen: u64,
) -> bool {
    lock_std(generations).get(uri) == Some(&gen)
}

/// Whether the module `module` (dotted, within the project whose sources
/// live in `src_dir`) is imported by the document at `path`, per its resolved
/// imports. A package and its submodules count as related in both directions
/// (`from pkg import x` reaches `pkg.x` through a facade). A document that did
/// not resolve (a parse error) counts as an importer: re-checking it is the
/// safe answer.
fn imports_module(
    resolved: &ResolvedModule,
    path: &std::path::Path,
    src_dir: &std::path::Path,
    module: &str,
) -> bool {
    if resolved.scopes.is_empty() {
        return true;
    }
    let related = |name: &str| {
        name == module
            || module.starts_with(&format!("{name}."))
            || name.starts_with(&format!("{module}."))
    };
    resolved
        .scopes
        .iter()
        .flat_map(|scope| scope.bindings.iter())
        .filter_map(|b| b.import_info.as_ref())
        .any(|info| {
            let base = if info.level > 0 {
                canonical_relative_module(path, src_dir, &info.module, info.level)
            } else {
                Some(info.module.clone())
            };
            let Some(base) = base else {
                return false;
            };
            if !base.is_empty() && related(&base) {
                return true;
            }
            info.member.as_ref().is_some_and(|member| {
                let full = if base.is_empty() {
                    member.clone()
                } else {
                    format!("{base}.{member}")
                };
                related(&full)
            })
        })
}

impl std::fmt::Debug for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Backend").finish_non_exhaustive()
    }
}

impl Backend {
    /// A backend with empty caches, talking to `client`. `shutdown_requested`
    /// is raised when the client sends `shutdown`.
    fn new(
        client: Client,
        log_level: LogLevel,
        shutdown_requested: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        Backend {
            client,
            db: Arc::new(Mutex::new(TycDatabase::new())),
            log_level,
            documents: Arc::new(Mutex::new(HashMap::new())),
            resolved_cache: Arc::new(Mutex::new(HashMap::new())),
            introspection: Arc::new(Mutex::new(HashMap::new())),
            signature_caches: Arc::new(Mutex::new(HashMap::new())),
            project_indexes: Arc::new(Mutex::new(HashMap::new())),
            project_files: Arc::new(Mutex::new(HashMap::new())),
            prewarmed_versions: Arc::new(Mutex::new(HashMap::new())),
            lint_options_cache: Arc::new(Mutex::new(HashMap::new())),
            severity_overrides_cache: Arc::new(Mutex::new(HashMap::new())),
            workspace_root: Arc::new(Mutex::new(None)),
            source_walks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            shutdown_requested,
            closed_documents: Arc::new(Mutex::new(HashMap::new())),
            config_errors: Arc::new(Mutex::new(HashMap::new())),
            doc_versions: Arc::new(std::sync::Mutex::new(HashMap::new())),
            check_generations: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    /// Report an invalid `typhon.toml` on the file itself, the way `tyc
    /// check` refuses to run on it, and clear the report once it is valid
    /// again (W4-11: the server used to fall back to defaults silently).
    async fn report_config(&self, lookup: &WorkspaceLookup) {
        let (toml_path, message, error) = match lookup {
            WorkspaceLookup::Invalid(path, err) => (path.clone(), Some(err.to_string()), Some(err)),
            WorkspaceLookup::Project(root, _) => (root.join("typhon.toml"), None, None),
            WorkspaceLookup::None => return,
        };
        {
            let mut reported = self.config_errors.lock().await;
            match &message {
                Some(m) if reported.get(&toml_path) == Some(m) => return,
                Some(m) => {
                    reported.insert(toml_path.clone(), m.clone());
                }
                None => {
                    if reported.remove(&toml_path).is_none() {
                        return;
                    }
                }
            }
        }
        let Some(uri) = self.path_to_client_uri(&toml_path).await else {
            return;
        };
        let diagnostics = match (message, error) {
            (Some(message), Some(error)) => {
                let text = std::fs::read_to_string(&toml_path).unwrap_or_default();
                vec![Diagnostic {
                    range: config_error_range(&text, error),
                    severity: Some(DiagnosticSeverity::ERROR),
                    source: Some("tyc".to_owned()),
                    message,
                    ..Default::default()
                }]
            }
            _ => Vec::new(),
        };
        self.client
            .publish_diagnostics(uri, diagnostics, None)
            .await;
    }

    /// Convert an internal path to a client-facing URI.
    ///
    /// Keeps canonical paths internal for identity and equality. When returning
    /// a location to the client:
    /// 1. If the file is already open, returns the exact URI opened by the client.
    /// 2. If the file lives within the declared workspace root, rebases the
    ///    canonical path onto the client's workspace root URI (preserving
    ///    symlink prefixes like `/var/folders` or `/tmp` rather than macOS
    ///    `/private/var/...`).
    /// 3. Otherwise returns a standard file:// URI.
    async fn path_to_client_uri(&self, path: &std::path::Path) -> Option<Uri> {
        let canonical_target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());

        // 1. If the file is currently open in the editor, use its open URI.
        {
            let docs = self.documents.lock().await;
            for uri_str in docs.keys() {
                if let Some(doc_path) = uri_str_to_path(uri_str) {
                    let doc_canonical = doc_path.canonicalize().unwrap_or(doc_path);
                    if doc_canonical == canonical_target {
                        if let Ok(uri) = std::str::FromStr::from_str(uri_str) {
                            return Some(uri);
                        }
                    }
                }
            }
        }

        // 2. Otherwise rebase the canonical path onto the client's workspace-root URI.
        let root_guard = self.workspace_root.lock().await;
        if let Some(root_uri) = root_guard.as_ref() {
            if let Some(client_root_path) = uri_to_path(root_uri) {
                let canonical_root = client_root_path
                    .canonicalize()
                    .unwrap_or_else(|_| client_root_path.clone());
                if let Ok(rel) = canonical_target.strip_prefix(&canonical_root) {
                    let rebased = client_root_path.join(rel);
                    if let Some(s) = rebased.to_str() {
                        let encoded = percent_encode(s);
                        if let Ok(uri) = std::str::FromStr::from_str(&format!("file://{encoded}")) {
                            return Some(uri);
                        }
                    }
                }
            }
        }

        // 3. Fallback: if path is absolute, encode directly without canonicalising.
        if path.is_absolute() {
            if let Some(s) = path.to_str() {
                let encoded = percent_encode(s);
                if let Ok(uri) = std::str::FromStr::from_str(&format!("file://{encoded}")) {
                    return Some(uri);
                }
            }
        }

        path_to_uri(path)
    }

    /// Re-check every open document (debounced, without cascading) — for a
    /// `typhon.toml` change, which can affect any of them.
    async fn refresh_open_documents(&self) {
        let open: Vec<String> = self.documents.lock().await.keys().cloned().collect();
        for uri_str in open {
            if let Ok(uri) = Uri::from_str(&uri_str) {
                let gen = self.begin_check(&uri_str);
                self.spawn_check(uri, gen, EDIT_DEBOUNCE, false);
            }
        }
    }

    /// Start a new check generation for `uri`, superseding any check that is
    /// pending or running for it. Returns the new generation.
    fn begin_check(&self, uri: &str) -> u64 {
        let mut gens = lock_std(&self.check_generations);
        let gen = gens.entry(uri.to_owned()).or_insert(0);
        *gen += 1;
        *gen
    }

    /// Check `uri` after `delay`, unless a newer generation supersedes `gen`
    /// first. With `cascade`, the open documents that import it are then
    /// refreshed (an edit changes what they see; a refresh does not).
    fn spawn_check(&self, uri: Uri, gen: u64, delay: std::time::Duration, cascade: bool) {
        let this = self.clone();
        tokio::spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if !generation_is_current(&this.check_generations, uri.as_str(), gen) {
                return;
            }
            if this.check_document(&uri, gen).await && cascade {
                if let Some(path) = uri_to_path(&uri) {
                    this.refresh_importers(&path).await;
                }
            }
        });
    }

    /// Re-check the open documents that import the module at `changed` —
    /// only those, never `changed` itself, debounced and without cascading
    /// further (W4-10). W4-09 re-checked every open document on every edit.
    async fn refresh_importers(&self, changed: &std::path::Path) {
        let Some((root, src_dir)) = find_workspace_layout(changed) else {
            return;
        };
        let src_root_name = src_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("src")
            .to_owned();
        let changed_module = path_to_dotted(changed, &src_root_name);
        let changed_key = path_lookup_key(changed);
        let candidates: Vec<(String, std::path::PathBuf, SourceFile)> = {
            let docs = self.documents.lock().await;
            docs.iter()
                .filter_map(|(uri, sf)| {
                    let path = uri_str_to_path(uri)?;
                    (path_lookup_key(&path) != changed_key).then(|| (uri.clone(), path, *sf))
                })
                .collect()
        };
        if candidates.is_empty() {
            return;
        }
        let db = Arc::clone(&self.db);
        let importers: Vec<String> = tokio::task::spawn_blocking(move || {
            let db = db.blocking_lock();
            candidates
                .into_iter()
                .filter(|(_, path, sf)| {
                    find_workspace_layout(path).is_some_and(|(r, _)| r == root)
                        && imports_module(
                            &resolved_module_arc(&*db, *sf),
                            path,
                            &src_dir,
                            &changed_module,
                        )
                })
                .map(|(uri, _, _)| uri)
                .collect()
        })
        .await
        .unwrap_or_default();
        for uri_str in importers {
            if let Ok(uri) = Uri::from_str(&uri_str) {
                let gen = self.begin_check(&uri_str);
                self.spawn_check(uri, gen, EDIT_DEBOUNCE, false);
            }
        }
    }

    /// `true` when the open document `uri` holds text that differs from the
    /// file on disk — what its importers see changes when it opens or closes.
    async fn differs_from_disk(&self, uri: &Uri, sf: SourceFile) -> bool {
        let Some(path) = uri_to_path(uri) else {
            return false;
        };
        let text = {
            let db = self.db.lock().await;
            sf.text(&*db).clone()
        };
        std::fs::read_to_string(&path).map_or(true, |disk| disk != text)
    }

    /// True if a message at `level` should be forwarded to the editor.
    fn should_log(&self, level: MessageType) -> bool {
        // `MessageType` ranking, low-to-high: LOG < INFO < WARNING < ERROR.
        // We treat LOG as the debug-only channel.
        let rank = |m: MessageType| match m {
            MessageType::ERROR => 4,
            MessageType::WARNING => 3,
            MessageType::INFO => 2,
            MessageType::LOG => 1,
            _ => 2,
        };
        let threshold = match self.log_level {
            LogLevel::Error => 4,
            LogLevel::Warn => 3,
            LogLevel::Info => 2,
            LogLevel::Debug => 1,
        };
        rank(level) >= threshold
    }

    async fn log(&self, level: MessageType, msg: impl Into<String>) {
        if self.should_log(level) {
            self.client.log_message(level, msg.into()).await;
        }
    }

    /// Store `text` as the content of `uri_str` (creating, or reusing a
    /// closed document's, Salsa input). An edit older than the version
    /// already stored is ignored, so out-of-order notifications never roll
    /// the buffer back. Hover and completion read the new text immediately;
    /// only the check is debounced.
    async fn update_document(&self, uri_str: &str, text: String, version: Option<i32>) {
        if let Some(v) = version {
            let mut versions = lock_std(&self.doc_versions);
            if versions.get(uri_str).is_some_and(|&old| old > v) {
                return;
            }
            versions.insert(uri_str.to_owned(), v);
        }
        // Upsert the SourceFile in the Salsa database.
        //
        // On `did_open` we create a fresh entity; on `did_change` we push the
        // new text through `set_source_text` on the existing handle so Salsa
        // can propagate the invalidation incrementally: queries that depend on
        // this file's text are re-evaluated on the next access, but queries for
        // *other* files stay cached. `set_source_text` compares before it
        // writes — raw `set_text` does not (F56) — so a `did_change` that
        // delivers byte-identical text (a formatter round-trip, an editor
        // re-sync) leaves the whole cache warm.
        let open = {
            let docs = self.documents.lock().await;
            docs.get(uri_str).copied()
        };
        // A document reopened after a close gets its old input back.
        let existing = match open {
            Some(sf) => Some(sf),
            None => self.closed_documents.lock().await.remove(uri_str),
        };
        let source_file = {
            let mut db_guard = self.db.lock().await;
            // Re-check under the db lock: a newer edit may have been stored
            // while this one waited for it.
            if let Some(v) = version {
                if lock_std(&self.doc_versions)
                    .get(uri_str)
                    .is_some_and(|&newest| newest > v)
                {
                    return;
                }
            }
            if let Some(sf) = existing {
                set_source_text(&mut db_guard, sf, text);
                sf
            } else {
                SourceFile::new(&*db_guard, uri_str.to_owned(), text)
            }
        };
        self.documents
            .lock()
            .await
            .insert(uri_str.to_owned(), source_file);
    }

    /// Run the check pipeline on the open document `uri` and publish its
    /// diagnostics (warnings + errors), tagged with the version its text came
    /// from. Returns `false` when the document is not open or `gen` was
    /// superseded before the result could be published.
    ///
    /// The check runs inside [`tokio::task::spawn_blocking`] because the
    /// compiler pipeline is CPU-bound and synchronous. It holds the database
    /// lock in two phases — registering the project's inputs, then checking —
    /// and releases it around the venv enrichment (which may shell to
    /// Python), so hover and completion are not stuck behind that. Between
    /// phases it stops as soon as a newer edit supersedes `gen` (W4-10).
    async fn check_document(&self, uri: &Uri, gen: u64) -> bool {
        let uri_str = uri.as_str().to_owned();
        let db = Arc::clone(&self.db);
        let Some(source_file) = self.documents.lock().await.get(&uri_str).copied() else {
            return false;
        };
        let version = lock_std(&self.doc_versions).get(&uri_str).copied();
        let text = {
            let db = self.db.lock().await;
            source_file.text(&*db).clone()
        };

        // Snapshot every open document's handle keyed by filesystem path, so
        // the cross-module shape builder below can read sibling modules from
        // their live buffers instead of from disk (F57). `SourceFile` is
        // `Copy`, so this is a cheap handle snapshot — the text stays in Salsa
        // and is only read under the db lock inside the blocking closure.
        let open_docs: HashMap<std::path::PathBuf, SourceFile> = {
            let docs = self.documents.lock().await;
            docs.iter()
                .filter_map(|(doc_uri, sf)| {
                    uri_str_to_path(doc_uri).map(|p| (path_lookup_key(&p), *sf))
                })
                .collect()
        };
        let uri = uri.clone();

        // Resolve the project root once on the async side so the
        // blocking closure (which holds the salsa db lock) only needs
        // the cheap filesystem walk + cached queries below.
        // `uri.path()` is still percent-encoded, so a workspace whose path
        // contains a space (or any character an editor escapes) produced a
        // path with a literal `%20` in it, `find_workspace_layout` found no
        // `typhon.toml`, and the server silently fell back to single-file
        // mode: no cross-module checking, no venv introspection, no
        // `[strictness]`. `uri_to_path` is the decoding conversion the rest of
        // this file already uses.
        let path_for_root =
            uri_to_path(&uri).unwrap_or_else(|| std::path::PathBuf::from(uri.path().as_str()));
        let lookup = lookup_workspace(&path_for_root);
        self.report_config(&lookup).await;
        let workspace = match lookup {
            WorkspaceLookup::Project(root, src) => Some((root, src)),
            _ => None,
        };
        let project_files_arc = Arc::clone(&self.project_files);
        let source_walks_arc = Arc::clone(&self.source_walks);
        let current_path = path_lookup_key(&path_for_root);

        // Per-project venv signature caches, for folding third-party shapes
        // into the check so wrong-typed / wrong-arity third-party calls show
        // up as live diagnostics. Only the Arc is cloned here on the async
        // side; the get-or-create (which reads `typhon.toml` and scans the
        // venv) and the Python-shelling enrichment all run inside the blocking
        // closure below, off the async executor.
        let signature_caches_arc = Arc::clone(&self.signature_caches);
        // Per-root `[strictness]` lint-knob cache, reused across keystrokes;
        // `did_change_watched_files` clears it when `typhon.toml` changes.
        let lint_options_cache_arc = Arc::clone(&self.lint_options_cache);
        // Its severity twin, for the `apply_severity_overrides` pass.
        let severity_overrides_cache_arc = Arc::clone(&self.severity_overrides_cache);

        let uri_str_for_check = uri_str.clone();
        let text_for_check = text.clone();
        let generations = Arc::clone(&self.check_generations);
        let result = tokio::task::spawn_blocking(move || {
            // The editor evaluates `comptime` too. The policy is installed
            // here, on the thread that runs this check and for this file's
            // project: a pool thread serves many projects, and one opened
            // earlier must neither lend its `[env] allow` list to this file
            // nor withhold this project's own.
            tyc_analyse::set_comptime_env_policy_for_thread(project_env_policy(
                workspace.as_ref().map(|(root, _)| root.as_path()),
            ));
            let still_current = || generation_is_current(&generations, &uri_str_for_check, gen);
            let db_arc = db;
            // Phase 1, under the db lock: register the project's inputs and
            // build the cross-module shape registry.
            let mut db = db_arc.blocking_lock();
            // Build the project-wide shape registry inside the
            // blocking closure so the salsa-cached
            // `module_shapes_query` does the heavy lifting: only the
            // file whose text actually changed re-runs the parse.
            // Salsa's own `set_text` is NOT value-comparing, so the
            // builder routes every write through
            // `tyc_db::set_source_text`, which compares first — that
            // is what keeps re-uploading unchanged on-disk text from
            // churning the cache. Every document the client has open
            // is served from its live buffer input (`open_docs`), so
            // cross-module diagnostics react to unsaved edits in any
            // module within one keystroke, not just the edited one.
            let registry = if let Some((_root, src_dir)) = workspace.as_ref() {
                let src_root_name = src_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("src")
                    .to_owned();
                // The project's source listing, from the shared symlink-safe
                // walk and cached across keystrokes (W4-08).
                let sources = project_sources(
                    &source_walks_arc,
                    &path_lookup_key(src_dir),
                    Some(&current_path),
                );
                #[allow(clippy::explicit_auto_deref)]
                let mut shapes = build_project_shapes_salsa(
                    &mut *db,
                    &project_files_arc,
                    src_dir,
                    &sources,
                    &src_root_name,
                    &uri_str_for_check,
                    &text_for_check,
                    &open_docs,
                );
                // Seed compiler-bundled stubs (httpx, requests, …) so the
                // editor surfaces their shapes live, matching `tyc check` /
                // `tyc build`. Before venv enrichment (which skips modules
                // already in the map).
                tyc_db::seed_bundled_stubs(&mut shapes);
                Some((shapes, sources))
            } else {
                None
            };
            drop(db);
            if !still_current() {
                return None;
            }
            // Venv enrichment may shell to Python: done without the db lock.
            let project_shapes = if let Some((mut shapes, sources)) = registry {
                // Fold venv-introspected third-party shapes into the project
                // map so the cross-module check flags wrong-typed / -arity
                // calls to installed dependencies live in the editor. All of
                // this — reading `typhon.toml`, scanning the venv, and the
                // Python-shelling introspection — runs on this blocking thread.
                // The persistent per-project cache means a keystroke only
                // shells to Python when a new dependency module appears or the
                // venv changed. (`enrich_into`'s import scan reads `.ty` files
                // from disk — a freshly-typed, unsaved `import` is picked up on
                // the next save.)
                if let Some(root) = workspace.as_ref().map(|(r, _)| r) {
                    let allowed = tyc_venv::allowed_top_level_from_project(root);
                    if !allowed.is_empty() {
                        let sig_cache = {
                            let mut caches = signature_caches_arc.blocking_lock();
                            let entry = caches.entry(root.clone()).or_insert_with(|| {
                                Arc::new(std::sync::Mutex::new(
                                    tyc_venv::VenvSignatures::for_project_root(
                                        root,
                                        allowed.clone(),
                                    ),
                                ))
                            });
                            // Keep the allow-list current if deps changed.
                            if let Ok(mut vs) = entry.lock() {
                                vs.set_allowed_top_level(allowed);
                            }
                            Arc::clone(entry)
                        };
                        if let Ok(mut vs) = sig_cache.lock() {
                            let project_module_set: std::collections::HashSet<String> =
                                shapes.keys().cloned().collect();
                            let _ = vs.enrich_into(&sources.ty, &project_module_set, &mut shapes);
                        };
                    }
                }
                std::sync::Arc::new(shapes)
            } else {
                std::sync::Arc::new(std::collections::HashMap::new())
            };
            if !still_current() {
                return None;
            }
            // Phase 2, under the db lock again: the check itself.
            let mut db = db_arc.blocking_lock();
            #[allow(clippy::explicit_auto_deref)]
            let mut diags = if project_shapes.is_empty() {
                // No workspace layout discovered — fall back to the
                // Salsa-cached per-file check so isolated edits keep
                // the LSP cache warm.
                check_source_file(&mut *db, source_file)
            } else {
                // Cross-module-aware check, backed by the Salsa
                // `module_shapes_query` cache: unchanged sibling
                // files reuse the cached extraction, so a keystroke
                // in the open file only re-parses that one file.
                // Use the SourceFile-backed entry point so the
                // tracked `preprocessed_full` / `resolved_module`
                // queries can return cached values for unchanged
                // files. The LSP already holds `source_file` across
                // edits, which is the input that gates the cache.
                // (`uri_str_for_check` / `text_for_check` are
                // consumed in the `build_project_shapes_salsa` call
                // above so we don't need to thread them again here.)
                check_source_file_with_imports(&mut *db, source_file, &project_shapes)
            };
            // Apply the project's `[strictness]` severity knobs, through the
            // same `tyc-diagnostics` rules the CLI uses. Without this the
            // editor ignored every knob: a project that set
            // `exhaustive-match = "off"` or `unused-import = "off"` in its
            // `typhon.toml` still got the squiggle on every keystroke, so the
            // editor and CI disagreed about what counted as an error.
            //
            // Read through the same mtime-keyed pattern as the lint-options
            // cache below: `stat` per check (cheap), re-read + re-parse only
            // on a real `typhon.toml` change, I/O outside the lock. A racing
            // double-miss just reads twice and stores the same value.
            if let Some((root, _)) = workspace.as_ref() {
                let stamp = config_fingerprint(root);
                let cached = severity_overrides_cache_arc
                    .blocking_lock()
                    .get(root)
                    .cloned();
                let overrides = match cached {
                    Some((cached_stamp, overrides))
                        if cached_stamp.is_some() && cached_stamp == stamp =>
                    {
                        overrides
                    }
                    _ => {
                        let overrides = read_severity_overrides(root);
                        severity_overrides_cache_arc
                            .blocking_lock()
                            .insert(root.clone(), (stamp, overrides.clone()));
                        overrides
                    }
                };
                diags = tyc_diagnostics::apply_severity_overrides(diags, &overrides);
            }

            // Retrieve the preprocessed source for diagnostic position
            // mapping.  After `check_source_file` runs the full pipeline the
            // Salsa `preprocessed_text` query is populated; hover/definition
            // handlers that call it afterward benefit from the cache.
            let mapping_source = preprocessed_text(&*db, source_file);

            // Editor advisory lints — the same pure-AST passes `tyc check`
            // runs (empty-collection, typing-alias, mutable-default,
            // `is`-literal, loop-closure, secret-literal, and the
            // `gather_opportunity` concurrency nudge), surfaced live in the
            // editor via the shared `editor_lint_diagnostics`. The salsa
            // type-check above does not run these, so without this the
            // hints only showed up in CI / `tyc build`. Spans are offsets
            // into `mapping_source`, the preprocessed text we parse here —
            // self-consistent with the existing diagnostics, which map
            // against the same source. The `[strictness]` knobs are read
            // from the project's `typhon.toml` so a `suggest-gather = false`
            // silences the editor hint exactly as it does the CLI.
            if let Ok(parsed) = tyc_syntax::parse_module(&mapping_source) {
                let opts = workspace
                    .as_ref()
                    .map(|(root, _)| {
                        // mtime-keyed cache: `stat` the file (cheap) and reuse
                        // the parsed knobs while the mtime is unchanged. Only a
                        // real edit triggers the `read_to_string` + toml parse,
                        // so this is fresh even without a file-watcher event yet
                        // avoids per-keystroke parsing. Both the `stat` and the
                        // read run *outside* the lock — holding it across
                        // `std::fs` I/O would block concurrent checks; a racing
                        // double-miss just reads twice and stores the same
                        // value. (PR #192 review.)
                        let stamp = config_fingerprint(root);
                        if let Some((cached_stamp, opts)) =
                            lint_options_cache_arc.blocking_lock().get(root).copied()
                        {
                            if cached_stamp.is_some() && cached_stamp == stamp {
                                return opts;
                            }
                        }
                        let opts = read_lint_options(root);
                        lint_options_cache_arc
                            .blocking_lock()
                            .insert(root.clone(), (stamp, opts));
                        opts
                    })
                    .unwrap_or_default();
                // `lazy_import_opportunity` needs preprocess-derived facts
                // that don't survive into the AST (already-lazy import
                // aliases, `pub` names, `pub *`). Pull them from the cached
                // full-preprocess Salsa query — a hit for the file we just
                // checked — so the perf family behaves identically to
                // `tyc check`.
                let prep_full = tyc_db::preprocessed_full(&*db, source_file);
                let perf_ctx = tyc_analyse::PerfLintContext {
                    lazy_import_aliases: prep_full
                        .lazy_imports
                        .iter()
                        .map(|li| li.alias.clone())
                        .collect(),
                    pub_names: prep_full.pub_names.clone(),
                    has_pub_star: !prep_full.pub_star_lines.is_empty(),
                };
                let mut lint_diags = tyc_analyse::editor_lint_diagnostics(
                    &parsed.into_syntax(),
                    &uri_str_for_check,
                    &mapping_source,
                    opts,
                    &perf_ctx,
                );
                // Same relocation the shared pipeline applies to its own
                // diagnostics: report the editor's line, not the buffer's.
                lint_diags.remap_lines(
                    &mapping_source,
                    &prep_full.line_map,
                    &uri_str_for_check,
                    &text_for_check,
                );
                diags.extend(lint_diags);
                // `lazy from` is gone from the preprocessed buffer, so its
                // target gate reads the editor text directly.
                if let Some((major, minor)) = opts.python_target {
                    diags.extend(tyc_analyse::lazy_from_target_diagnostics(
                        &uri_str_for_check,
                        &text_for_check,
                        major,
                        minor,
                    ));
                }
            }
            Some((diags, mapping_source))
        })
        .await;

        let (diags, mapping_source) = match result {
            Ok(Some(value)) => value,
            // Superseded by a newer edit between phases.
            Ok(None) => return false,
            Err(e) => {
                self.log(
                    MessageType::ERROR,
                    format!("tyc-lsp: check task panicked: {e}"),
                )
                .await;
                return false;
            }
        };
        // A result for text the user has since changed is not published; the
        // newer generation's check publishes instead.
        if !generation_is_current(&self.check_generations, &uri_str, gen) {
            return false;
        }

        let mut out = Vec::with_capacity(diags.error_count() + diags.warning_count());
        for err in diags.errors() {
            let src = diagnostic_source(err, &text, &mapping_source);
            if let Some(d) = tyc_error_to_lsp(err, src, DiagnosticSeverity::ERROR) {
                out.push(d);
            }
        }
        for warn in diags.warnings() {
            let src = diagnostic_source(warn, &text, &mapping_source);
            // Honour each diagnostic's declared miette severity: advisory
            // lints (`gather_opportunity`, `mutable_default_param`, …) render
            // as unobtrusive HINTs rather than yellow WARNINGs, matching how
            // the terminal renders the `☞` advice badge.
            if let Some(d) = tyc_error_to_lsp(warn, src, advisory_severity(warn)) {
                out.push(d);
            }
        }

        let uri_for_prewarm = uri.clone();
        self.client.publish_diagnostics(uri, out, version).await;

        // Pre-warm the venv-introspection cache for every third-party
        // import in the open document. Runs as a detached background
        // task so it never blocks diagnostics publishing — by the
        // time the user hovers a third-party symbol, the
        // `cache.members(...)` call inside `hover_import_extras` hits
        // a populated entry and returns in microseconds instead of
        // shelling to Python.
        //
        // Debounced per-URI by the document version: the LSP fires
        // a `did_change` on every keystroke, but we only need to
        // re-walk the imports once per *content* change, and even
        // then the cache lookups are idempotent. Without this gate
        // a fast typist would queue dozens of `spawn_blocking` tasks
        // before the first one had a chance to populate the cache.
        self.spawn_introspection_prewarm(uri_for_prewarm, version)
            .await;
        true
    }

    /// Spawn a detached task that introspects every third-party
    /// import in the document at `uri`, populating the cache so
    /// later hover requests don't have to wait on a subprocess.
    ///
    /// Debounced via `prewarmed_versions`: when the editor sends
    /// many `did_change` events in rapid succession, only the first
    /// for each unique version spawns a new task. Subsequent calls
    /// at the same version short-circuit at the version check.
    async fn spawn_introspection_prewarm(&self, uri: Uri, version: Option<i32>) {
        // Version-based debounce. `None` means an untracked open
        // (rare; the synthetic-document path), in which case we run
        // unconditionally — there's no version to dedupe against.
        if let Some(v) = version {
            let uri_str = uri.as_str().to_owned();
            let mut versions = self.prewarmed_versions.lock().await;
            if versions.get(&uri_str) == Some(&v) {
                return;
            }
            versions.insert(uri_str, v);
        }
        let Some(sf) = self.source_file_for(&uri).await else {
            return;
        };
        let resolved = {
            let db = self.db.lock().await;
            resolved_module_arc(&*db, sf)
        };
        // Collect dotted module names referenced through import
        // bindings in the module's top-level scope. Skip relative
        // imports (resolver writes them as `.` / `..foo`) — those are
        // project-local and don't go through venv introspection.
        //
        // For each import, prewarm BOTH the bare module path and any
        // dotted submodule the user typed. Without the submodule
        // pass, `import torch.nn as nn` would only prewarm `torch`
        // (a noisy `dir(torch)` call) and the user's first `nn.<dot>`
        // would block on the slow first-import of `torch.nn`. Pre-
        // warming `torch.nn` directly here means the completion path
        // hits a cached entry.
        let mut modules: std::collections::HashSet<String> = std::collections::HashSet::new();
        if let Some(scope0) = resolved.scopes.first() {
            for binding in &scope0.bindings {
                if let Some(info) = &binding.import_info {
                    if info.module.starts_with('.') || info.module.is_empty() {
                        continue;
                    }
                    // Always warm the full dotted module path the user
                    // referenced (`torch.nn`, `numpy.linalg`).
                    modules.insert(info.module.clone());
                    // `from foo.bar import baz` may also expose `baz`
                    // as a submodule — warm `foo.bar.baz` in case it
                    // resolves to a module rather than a class/value.
                    // The introspection cache records the success/
                    // failure either way, so a non-module member here
                    // costs one subprocess and is forgotten.
                    if let Some(member) = info.member.as_deref() {
                        if !member.is_empty()
                            && member
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || c == '_')
                        {
                            modules.insert(format!("{}.{}", info.module, member));
                        }
                    }
                }
            }
        }
        if modules.is_empty() {
            return;
        }
        let Some((root, cache)) = self.introspection_cache_for(&uri).await else {
            return;
        };
        tokio::task::spawn_blocking(move || {
            // Sort for determinism — same warm order on every open
            // makes log output easier to read when debugging cold
            // hovers, and stable cache-insert order pins cross-test
            // expectations.
            let mut modules: Vec<String> = modules.into_iter().collect();
            modules.sort();
            for module in modules {
                // Recover from a poisoned cache rather than aborting
                // the rest of the warmup. A panic during a previous
                // introspection shouldn't permanently disable
                // hover-extras for every subsequent module.
                let mut guard = match cache.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                // `members()` is idempotent — already-cached entries
                // (success *or* failure) short-circuit; only the
                // first call per module per session pays the
                // subprocess cost.
                let _ = guard.members(&root, &module);
            }
        });
    }
}

impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> jsonrpc::Result<InitializeResult> {
        #[allow(deprecated)]
        let root = params.root_uri.or_else(|| {
            params
                .workspace_folders
                .as_ref()
                .and_then(|folders| folders.first().map(|f| f.uri.clone()))
        });
        if let Some(r) = root {
            *self.workspace_root.lock().await = Some(r);
        }
        Ok(InitializeResult {
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Kind(
                    TextDocumentSyncKind::FULL,
                )),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                definition_provider: Some(OneOf::Left(true)),
                completion_provider: Some(CompletionOptions {
                    // Trigger on `.` so member access pulls up class/instance
                    // bindings (currently we just return the visible-name list;
                    // the LSP client filters by prefix as the user types).
                    trigger_characters: Some(vec![".".to_string()]),
                    ..Default::default()
                }),
                code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
                // Advertise semantic tokens with the legend declared in
                // `semantic::legend()`. Indices into that legend are
                // baked into the token stream, so changing the order
                // would force every theme to re-bind colours — keep
                // it stable across releases.
                semantic_tokens_provider: Some(
                    SemanticTokensServerCapabilities::SemanticTokensOptions(
                        SemanticTokensOptions {
                            legend: semantic::legend(),
                            full: Some(SemanticTokensFullOptions::Bool(true)),
                            ..Default::default()
                        },
                    ),
                ),
                ..Default::default()
            },
            ..Default::default()
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        self.log(MessageType::INFO, "tyc-lsp ready").await;
    }

    async fn shutdown(&self) -> jsonrpc::Result<()> {
        self.shutdown_requested
            .store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let doc = params.text_document;
        let uri_str = doc.uri.as_str().to_owned();
        let gen = self.begin_check(&uri_str);
        self.update_document(&uri_str, doc.text, Some(doc.version))
            .await;
        // First diagnostics without a debounce.
        self.check_document(&doc.uri, gen).await;
        // Importers saw the file on disk; refresh them only if the buffer
        // says something else.
        let sf = self.documents.lock().await.get(&uri_str).copied();
        if let Some(sf) = sf {
            if self.differs_from_disk(&doc.uri, sf).await {
                if let Some(path) = uri_to_path(&doc.uri) {
                    self.refresh_importers(&path).await;
                }
            }
        }
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        if params.content_changes.is_empty() {
            return;
        }
        let uri = params.text_document.uri;
        let uri_str = uri.as_str().to_owned();
        // We advertise FULL sync, so a change normally carries the whole
        // buffer. The changes still apply in order — the last full text wins,
        // and a ranged edit from a client that sends one anyway is spliced in
        // rather than taken for the whole document.
        // Only a ranged first change edits the stored buffer.
        let base = if params.content_changes[0].range.is_some() {
            self.document_text(&uri).await.unwrap_or_default()
        } else {
            String::new()
        };
        let text = apply_content_changes(base, params.content_changes);
        // Supersede any pending or running check before the text changes,
        // then store the text now (hover and completion see it at once) and
        // check once the burst of keystrokes pauses (W4-10).
        let gen = self.begin_check(&uri_str);
        self.update_document(&uri_str, text, Some(params.text_document.version))
            .await;
        self.spawn_check(uri, gen, EDIT_DEBOUNCE, true);
    }

    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        let mut config_changed = false;
        let mut sources_changed: Vec<std::path::PathBuf> = Vec::new();
        for change in &params.changes {
            let Some(path) = uri_to_path(&change.uri) else {
                continue;
            };
            if path.file_name().is_some_and(|n| n == "typhon.toml") {
                config_changed = true;
            } else if path.extension().is_some_and(|e| e == "ty" || e == "dty") {
                sources_changed.push(path);
            }
        }
        if !config_changed && sources_changed.is_empty() {
            return;
        }
        self.resolved_cache.lock().await.clear();
        // A source was created, deleted or changed: the next check walks the
        // tree again rather than serving the cached listing.
        lock_std(&self.source_walks).clear();
        if config_changed {
            // Settings can change any document's diagnostics.
            self.refresh_open_documents().await;
            return;
        }
        let open: std::collections::HashSet<std::path::PathBuf> = {
            let docs = self.documents.lock().await;
            docs.keys()
                .filter_map(|u| uri_str_to_path(u))
                .map(|p| path_lookup_key(&p))
                .collect()
        };
        for path in sources_changed {
            // An open document's buffer, not its file, is what everyone sees;
            // saving it changes nothing.
            if open.contains(&path_lookup_key(&path)) {
                continue;
            }
            self.refresh_importers(&path).await;
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        // Clear diagnostics when the user closes a file so stale errors do
        // not linger in the editor.
        let uri = params.text_document.uri;
        let uri_str = uri.as_str().to_owned();
        // Cancel any pending or running check of the closed document.
        self.begin_check(&uri_str);
        let closed = {
            let mut docs = self.documents.lock().await;
            docs.remove(&uri_str)
        };
        // Importers now see the file on disk instead of the buffer.
        let refresh = match closed {
            Some(sf) => self.differs_from_disk(&uri, sf).await,
            None => false,
        };
        if let Some(sf) = closed {
            self.closed_documents
                .lock()
                .await
                .insert(uri_str.clone(), sf);
        }
        lock_std(&self.doc_versions).remove(&uri_str);
        {
            // Drop the per-document debounce entry so reopening the
            // file re-runs the prewarm (the venv may have changed
            // between open / close / reopen via `uv sync`).
            let mut versions = self.prewarmed_versions.lock().await;
            versions.remove(&uri_str);
        }
        self.evict_resolved_cache(&uri_str).await;
        self.client
            .publish_diagnostics(uri.clone(), Vec::new(), None)
            .await;
        if refresh {
            if let Some(path) = uri_to_path(&uri) {
                self.refresh_importers(&path).await;
            }
        }
    }

    async fn hover(&self, params: HoverParams) -> jsonrpc::Result<Option<Hover>> {
        let uri = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;
        let Some(sf) = self.source_file_for(&uri).await else {
            return Ok(None);
        };
        // Both `preprocessed_full` and `resolved_module` are Salsa-tracked
        // queries that hit the cache when the file hasn't changed since the
        // last `check_source_file` call.
        let Some((original, prep_full, resolved)) = self.document_queries(sf).await else {
            return Ok(None);
        };
        let preprocessed = prep_full.python_source.as_str();
        // The editor's position is in the text the user wrote; the resolver
        // indexed the expanded buffer (W4-07).
        let positions =
            position_map::PositionMap::new(&original, preprocessed, &prep_full.line_map);
        let offset = positions.to_preprocessed(position);
        // `p.norm` with `p` an instance of a project class: the member.
        if let Some((receiver, member)) = extract_member_access_at_offset(preprocessed, offset) {
            if let Some(found) = self
                .class_members_for(
                    &uri,
                    preprocessed.to_owned(),
                    Arc::clone(&resolved),
                    receiver,
                    offset,
                )
                .await
            {
                if let Some(m) = found.members.iter().find(|m| m.name == member) {
                    let (start, end) = identifier_bounds(preprocessed, offset);
                    return Ok(Some(Hover {
                        contents: HoverContents::Markup(MarkupContent {
                            kind: MarkupKind::Markdown,
                            value: render_member_hover(&found.class, m),
                        }),
                        range: Some(positions.range_to_original(start, end)),
                    }));
                }
            }
        }
        let Some(symbol) = resolved.symbol_at_offset(offset) else {
            return Ok(None);
        };
        if position_map::is_desugaring_temporary(&symbol.name)
            || symbol
                .definition
                .is_some_and(|d| position_map::is_desugaring_temporary(&d.name))
        {
            return Ok(None);
        }

        // Build the base hover body (kind + name + declaration-site
        // marker) from the resolver's view of the symbol. When the
        // symbol points at a third-party import, enrich it with the
        // package's real signature + docstring recovered through the
        // venv introspection cache — this is the "what is this
        // thing?" preview the user expects when hovering a foreign
        // class or function. Project / stdlib symbols fall through to
        // the base body unchanged.
        //
        // Rendered as `MarkupContent { kind: Markdown, … }` so the
        // editor formats fenced code blocks, italics, and headings
        // properly. `MarkedString::String` (the older shape) is
        // treated as plain text by most clients including VS Code.
        let mut body = render_hover(&symbol);
        if let Some(import_extras) = self.hover_import_extras(&uri, &symbol).await {
            body.push_str("\n\n");
            body.push_str(&import_extras);
        }
        let range = Some(positions.range_to_original(symbol.span.0, symbol.span.1));
        Ok(Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: body,
            }),
            range,
        }))
    }

    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> jsonrpc::Result<Option<SemanticTokensResult>> {
        let uri = params.text_document.uri;
        let Some(sf) = self.source_file_for(&uri).await else {
            return Ok(None);
        };
        // Pull the preprocessed source + resolved bindings + full
        // preprocess result + raw on-disk text out of Salsa — all
        // tracked queries, so the second call on an unchanged file is
        // a cache hit. Cloning the `Arc` is cheap. The full result
        // carries the per-line strip metadata the semantic-tokens
        // remap pass needs to translate preprocessed-source columns
        // back to original-source columns so colours land on the right
        // characters when `pub` / `comptime` / `freeze` / `lazy`
        // modifiers shifted them. `salsa_text` is the SourceFile's
        // stored text — used as a fallback when the editor buffer
        // entry has gone away (e.g. concurrent close); falling back to
        // the *preprocessed* text would defeat the remap, since the
        // whole point is to translate into the original Typhon source.
        // `original` is the document's own (pre-preprocess) text, which the
        // client renders the colours over.
        let Some((original, prep_full, resolved)) = self.document_queries(sf).await else {
            return Ok(None);
        };
        // Build the callee → signature map the kwarg pass consults.
        // Walks the resolver's top-level bindings to find every
        // imported class / function name, then asks the introspection
        // cache for its signature so `Agent(client=…)` can colour
        // `client` orange when it really is on the Agent constructor.
        // Cache miss / no venv / parse failure → empty entry, which
        // disables kwarg colouring for that callee (white) without
        // affecting the rest of the file.
        let (callee_signatures, attribute_kinds) =
            self.build_callee_signatures(&uri, &resolved).await;
        // The parse and the token walk are CPU work over the whole file: on a
        // blocking thread, not the server's async thread (W4-10).
        let tokens = tokio::task::spawn_blocking(move || {
            let preprocessed = prep_full.python_source.as_str();
            let line_shifts = prep_full.0.line_col_shifts();
            // Parse the preprocessed source for the AST walk
            // (attribute-access tokens). The result isn't Salsa-cached for
            // the LSP, so we re-parse here.
            let module = match tyc_syntax::parse_module(preprocessed) {
                Ok(p) => p.into_syntax(),
                // Parse errors are surfaced through diagnostics already; the
                // semantic-tokens stream stays empty so the editor falls back
                // to the TextMate grammar without a confusing partial
                // colouring.
                Err(_) => return tower_lsp_server::ls_types::SemanticTokens::default(),
            };
            semantic::compute_with_original(
                preprocessed,
                &original,
                &line_shifts,
                &prep_full.line_map,
                &resolved,
                &module,
                tyc_resolve::python_stdlib_modules(),
                &callee_signatures,
                &attribute_kinds,
            )
        })
        .await
        .unwrap_or_default();
        Ok(Some(SemanticTokensResult::Tokens(tokens)))
    }

    async fn completion(
        &self,
        params: CompletionParams,
    ) -> jsonrpc::Result<Option<CompletionResponse>> {
        let uri = params.text_document_position.text_document.uri;
        let position = params.text_document_position.position;
        let Some(sf) = self.source_file_for(&uri).await else {
            return Ok(None);
        };
        let Some((original, prep_full, resolved)) = self.document_queries(sf).await else {
            return Ok(None);
        };
        let preprocessed = prep_full.python_source.clone();
        // Everything below reads the expanded buffer, so move the editor's
        // position into it first (W4-07).
        let position =
            position_map::PositionMap::new(&original, &preprocessed, &prep_full.line_map)
                .to_preprocessed_position(position);
        // Mid-type buffers (`os.<cursor>`) typically don't parse — the
        // trailing dot is a syntax error. The cached `ResolvedModule`
        // returned above is empty in that state, so imports aren't
        // visible to `compute_completion_items` and aliased lookups
        // (`import numpy as np; np.<cursor>`) fail. Patch the source
        // with a placeholder identifier after the cursor's bare `.`
        // and re-resolve so the resolver can see the rest of the
        // module. We only pay this cost when the cached resolution is
        // empty (parse failure), so happy-path edits don't take the
        // hit.
        let (preprocessed, resolved) = if resolved.scopes.is_empty() {
            try_fixup_and_resolve(&preprocessed, position)
                .map(|(p, r)| (p, Arc::new(r)))
                .unwrap_or((preprocessed, resolved))
        } else {
            (preprocessed, resolved)
        };
        // Pre-fetch introspection results for the candidate modules
        // *before* dropping into the synchronous completion path. The
        // cache shells to `.venv/bin/python`, which is a blocking
        // operation — calling it from inside the async handler would
        // wedge the LSP's single-threaded runtime, and the previous
        // `tokio::Mutex::blocking_lock` shape panicked outright.
        // `spawn_blocking` parks the work on Tokio's blocking thread
        // pool while the runtime keeps serving other requests.
        let cursor_offset = position_to_byte(&preprocessed, position);
        let receiver = extract_member_access_receiver(&preprocessed, cursor_offset);
        let from_import = extract_from_import_module(&preprocessed, cursor_offset);
        // `candidate_module_paths` already returns unique paths, and the
        // other two branches yield at most one element each — no dedup
        // pass is needed.
        let candidates: Vec<String> = match (&receiver, &from_import) {
            (Some(r), _) => candidate_module_paths(&resolved, r, cursor_offset),
            (None, Some(m)) => vec![m.clone()],
            (None, None) => Vec::new(),
        };
        // Resolve project src_dir + the venv introspection cache up
        // front (both need async locks), then hand the resulting handles
        // to a single `spawn_blocking` task that does *all* the
        // blocking work — file reads + parse + resolve for project
        // modules, and the `.venv/bin/python` shell for venv ones.
        // Doing both in one task keeps the LSP runtime responsive and
        // avoids running synchronous compiler work on the async
        // executor.
        let project_src_dir = uri_to_path(&uri)
            .and_then(|p| find_workspace_layout(&p))
            .map(|(_, src)| src);
        let venv_cache = self.introspection_cache_for(&uri).await;
        let prefetched: HashMap<String, Vec<CompletionItem>> = if candidates.is_empty() {
            HashMap::new()
        } else {
            let candidates_for_task = candidates.clone();
            tokio::task::spawn_blocking(move || {
                let mut map: HashMap<String, Vec<CompletionItem>> = HashMap::new();
                // Pass 1: project files. First-party `.ty`s win over
                // venv-installed packages with the same import name
                // (PYTHONPATH semantics) — we resolve them first and
                // skip the venv pass for anything already populated.
                //
                // When the file *exists* but parse/resolve fails (a
                // common mid-keystroke state on the file you're
                // editing), claim the module for the project anyway
                // by inserting an empty list. Falling through to venv
                // would surface a *different* third-party package
                // with the same import name — better to show "no
                // suggestions" until the file parses again than to
                // mislead with unrelated symbols.
                if let Some(src_dir) = project_src_dir.as_ref() {
                    for module in &candidates_for_task {
                        if resolve_module_to_file(src_dir, module).is_some() {
                            let items = project_module_members(src_dir, module).unwrap_or_default();
                            map.insert(module.clone(), items);
                        }
                    }
                }
                // Pass 2: venv introspection for whatever the project
                // didn't cover.
                if let Some((root, cache)) = venv_cache {
                    // `lock()` on a poisoned std::Mutex returns `Err`;
                    // recover the data anyway — poisoning came from a
                    // panic in an earlier completion, which we recorded
                    // as a `None` cache entry, so the next request just
                    // re-runs the lookup.
                    let mut guard = match cache.lock() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    for module in &candidates_for_task {
                        if map.contains_key(module) {
                            continue;
                        }
                        if let Some(members) = guard.members(&root, module) {
                            map.insert(
                                module.clone(),
                                introspected_members_to_completion(&members),
                            );
                        }
                    }
                }
                map
            })
            .await
            .unwrap_or_default()
        };
        let introspect_closure =
            |module: &str| -> Option<Vec<CompletionItem>> { prefetched.get(module).cloned() };
        let introspect_ref: Option<&IntrospectFn<'_>> = if prefetched.is_empty() {
            None
        } else {
            Some(&introspect_closure)
        };
        let mut items = compute_completion_items_with_introspection(
            &resolved,
            &preprocessed,
            position,
            introspect_ref,
        );
        // `p.` where `p` is an instance of (or names) a project class: the
        // class's fields and methods.
        if items.is_empty() {
            if let Some(receiver) = receiver.clone() {
                if let Some(found) = self
                    .class_members_for(
                        &uri,
                        preprocessed.clone(),
                        Arc::clone(&resolved),
                        receiver,
                        cursor_offset,
                    )
                    .await
                {
                    items = found
                        .members
                        .iter()
                        .map(class_member_to_completion)
                        .collect();
                }
            }
        }
        // Desugaring temporaries (`__typhon_q_0__`, `__typhon_impl_Point`) are
        // bindings in the expanded buffer but not names the user can write.
        items.retain(|item| !position_map::is_desugaring_temporary(&item.label));

        // Auto-import suggestions: only meaningful in open-completion
        // context (the receiver / from-import branches already return
        // their own focused menus). For each top-level public symbol
        // declared in some sibling `.ty` we don't currently have in
        // scope, append a `CompletionItem` whose `additionalTextEdits`
        // inserts the corresponding import when the user accepts.
        if receiver.is_none() && from_import.is_none() {
            if let Some((src_dir, index)) = self.project_index_for(&uri).await {
                let raw_source = self.document_text(&uri).await.unwrap_or_default();
                let current_module =
                    uri_to_path(&uri).and_then(|p| compute_module_path(&src_dir, &p));
                let in_scope: std::collections::HashSet<String> =
                    items.iter().map(|i| i.label.clone()).collect();
                // Scan the file *once* for the import-insertion anchor;
                // every suggested symbol reuses the same range, just
                // with a different `new_text`. Without this each
                // suggestion would re-scan the entire file, making
                // open-completion in large projects O(symbols × lines).
                let insertion_range = auto_import_insertion_range(&raw_source);
                let auto_import_items = tokio::task::spawn_blocking(move || {
                    let mut guard = match index.lock() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    guard.refresh(&src_dir);
                    let mut out: Vec<CompletionItem> = Vec::new();
                    for (name, entries) in &guard.by_name {
                        if in_scope.contains(name) {
                            continue;
                        }
                        for entry in entries {
                            // Don't suggest importing from the file we
                            // are editing — the user can just write the
                            // name directly.
                            if Some(&entry.module) == current_module.as_ref() {
                                continue;
                            }
                            out.push(CompletionItem {
                                label: name.clone(),
                                kind: Some(binding_kind_to_completion_kind(entry.kind)),
                                detail: Some(format!("from {}", entry.module)),
                                additional_text_edits: Some(vec![auto_import_text_edit_at(
                                    insertion_range,
                                    &entry.module,
                                    name,
                                )]),
                                // Sort auto-import items below the
                                // in-scope / keyword / builtin menu so
                                // the editor prefers names the user has
                                // already imported.
                                sort_text: Some(format!("z{name}")),
                                ..Default::default()
                            });
                        }
                    }
                    out
                })
                .await
                .unwrap_or_default();
                items.extend(auto_import_items);
            }
        }

        Ok(Some(CompletionResponse::Array(items)))
    }

    async fn code_action(
        &self,
        params: CodeActionParams,
    ) -> jsonrpc::Result<Option<CodeActionResponse>> {
        let uri = params.text_document.uri;
        // code_action only needs raw text (no preprocessing); read it from
        // the documents cache without touching the db.
        let Some(text) = self.document_text(&uri).await else {
            return Ok(None);
        };
        let actions = compute_code_actions(&uri, &text, &params.context.diagnostics);
        if actions.is_empty() {
            Ok(None)
        } else {
            Ok(Some(actions))
        }
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> jsonrpc::Result<Option<GotoDefinitionResponse>> {
        let uri = params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;
        let Some(sf) = self.source_file_for(&uri).await else {
            return Ok(None);
        };
        let Some((original, prep_full, resolved)) = self.document_queries(sf).await else {
            return Ok(None);
        };
        let preprocessed = prep_full.python_source.clone();
        // The editor's `position` is in *original* (pre-preprocess) text
        // coordinates, but `preprocessed` is what the resolver bindings,
        // `symbol_at_offset`, `scope_at_offset`, and the member fast path all
        // index. Preprocessing strips leading modifier keywords (`comptime `,
        // `freeze `, `lazy `, `newtype `, `pub `) from a line, which shifts
        // every column on that line left by the keyword width. Mapping the
        // position through the same per-line shift table the hover /
        // semantic-tokens paths use (`line_col_shifts`) keeps the offset in
        // the preprocessed buffer's coordinate space — without it a short
        // member name like `f` in `comptime let x = u.f()` lands past the
        // token and the cross-file jump silently fails (E1).
        //
        // Sugar expansion (`?`, `gather:`, with-chains) also inserts lines, so
        // the position goes through the expansion line table as well (W4-07).
        let positions =
            position_map::PositionMap::new(&original, &preprocessed, &prep_full.line_map);
        let offset = positions.to_preprocessed(position);

        // Member-access cross-file jump: clicking on `Bar` in `f.Bar`
        // (after `import foo as f` / `import pkg.sub`) has no resolver
        // reference to follow — the resolver records the receiver `f` but
        // not the attribute name `Bar`.  Recover the `(alias, member)` pair
        // textually; if `alias` is a bare-import binding, build an
        // `ImportInfo` for `member` and resolve it in the alias's module.
        if let Some((receiver, member)) = extract_member_access_at_offset(&preprocessed, offset) {
            // Only the left-most segment of a dotted receiver names a
            // binding in scope (`pkg` in `pkg.sub.Thing`); the alias lookup
            // uses that root.
            let alias_root = receiver.split('.').next().unwrap_or(&receiver);
            // Resolve `alias_root` as it's actually bound *at the cursor*,
            // walking the scope chain from the innermost enclosing scope.
            // A module-level `import utils as u` is only the right target
            // when nothing nearer shadows it — e.g. `def f(u): u.helper()`
            // binds `u` as a parameter, so the member jump must NOT leap
            // into `utils`. Taking the binding the resolver sees at this
            // offset (rather than always the module-scope import) makes
            // the fast path respect lexical shadowing; when a non-import
            // binding wins, `b.kind == Import` is false and we fall through
            // to the normal single-file symbol lookup below.
            let cursor_scope = resolved.scope_at_offset(offset);
            if let Some(import) = resolved
                .lookup(cursor_scope, alias_root)
                .map(|(b, _)| b)
                .filter(|b| b.kind == BindingKind::Import)
                .and_then(|b| b.import_info.as_ref())
                .filter(|info| info.member.is_none())
            {
                // For `import pkg.sub` the bound name is `pkg`, but a
                // `pkg.sub.Thing` access targets the `pkg.sub` module. Splice
                // any extra receiver segments onto the import's module path.
                let extra = receiver.split('.').skip(1).collect::<Vec<_>>().join(".");
                let module = if extra.is_empty() {
                    import.module.clone()
                } else {
                    format!("{}.{extra}", import.module)
                };
                let target = ImportInfo {
                    module,
                    member: Some(member.clone()),
                    level: import.level,
                };
                if let Some(loc) = self.resolve_cross_file_import(&uri, &target).await {
                    return Ok(Some(GotoDefinitionResponse::Scalar(loc)));
                }
            }
        }

        // `p.norm` with `p` an instance of a project class: the member's
        // declaration, in this file or the one the class is imported from.
        if let Some((receiver, member)) = extract_member_access_at_offset(&preprocessed, offset) {
            if let Some(found) = self
                .class_members_for(
                    &uri,
                    preprocessed.clone(),
                    Arc::clone(&resolved),
                    receiver,
                    offset,
                )
                .await
            {
                if let Some(m) = found.members.iter().find(|m| m.name == member) {
                    let range = found.declaration_range(m, &positions);
                    let target = match &found.foreign {
                        Some(f) => match self.path_to_client_uri(&f.path).await {
                            Some(u) => u,
                            None => return Ok(None),
                        },
                        None => uri,
                    };
                    return Ok(Some(GotoDefinitionResponse::Scalar(Location {
                        uri: target,
                        range,
                    })));
                }
            }
        }

        let Some(symbol) = resolved.symbol_at_offset(offset) else {
            return Ok(None);
        };
        let Some(def) = symbol.definition else {
            return Ok(None);
        };

        // Cross-file go-to-definition: when the local declaration site is
        // an `import` binding, resolve the module path back to a sibling
        // `.ty` source in the workspace and jump to the member's
        // declaration there.  Falls through to the local declaration span
        // when the import can't be resolved on disk (e.g. third-party
        // stdlib, missing source file).
        if def.kind == BindingKind::Import {
            if let Some(info) = &def.import_info {
                if let Some(loc) = self.resolve_cross_file_import(&uri, info).await {
                    return Ok(Some(GotoDefinitionResponse::Scalar(loc)));
                }
            }
        }

        if position_map::is_desugaring_temporary(&def.name) {
            return Ok(None);
        }
        let location = Location {
            uri,
            range: positions.range_to_original(def.span.0, def.span.1),
        };
        Ok(Some(GotoDefinitionResponse::Scalar(location)))
    }
}

impl Backend {
    /// Collect every top-level imported class / function name from
    /// `resolved`, look each one up in the per-project introspection
    /// cache, and parse the signature into a [`semantic::CalleeSignature`].
    /// Returns an empty map when there's no venv / cache for this
    /// URI — kwarg colouring degrades to "no token", which is the
    /// honest default for "we don't know what this callable accepts".
    ///
    /// Runs off the async runtime so the synchronous `Mutex::lock` +
    /// potential cold subprocess spawn inside `members()` can't stall
    /// the LSP. The prewarm pass at document open / change keeps the
    /// cache hot, so this is usually a fast hash lookup.
    async fn build_callee_signatures(
        &self,
        uri: &Uri,
        resolved: &tyc_resolve::ResolvedModule,
    ) -> (semantic::CalleeSignatures, semantic::AttributeKinds) {
        use semantic::{AttributeKinds, CalleeSignatures};
        let mut out = CalleeSignatures::new();
        let mut attr_kinds = AttributeKinds::new();
        let Some((root, cache)) = self.introspection_cache_for(uri).await else {
            return (out, attr_kinds);
        };
        // Two shapes of import the kwarg classifier handles:
        //
        // 1. `from X import Y` — the binding name `Y` is the callee
        //    name we want to colour kwargs for. Lookup key in the
        //    final map is just `Y`.
        // 2. `import X` (and `import X as Z`) — the binding alone
        //    isn't callable; the call site is `X.Foo(…)` /
        //    `Z.Foo(…)`. We fetch the *entire* member list for
        //    module X and emit one map entry per public member,
        //    keyed `Z.Foo` so the attribute-callee path in
        //    `AstWalker::callee_signature_for` can construct the
        //    same key from the AST.
        //
        // Bare-import expansion makes the map a bit bigger (a
        // module with 50 public symbols → 50 entries), but the
        // venv cache is already warm by the time semantic-tokens
        // requests come in, so this is just memcpy work.
        let mut named_wanted: Vec<(String, String, String)> = Vec::new();
        let mut bare_wanted: Vec<(String, String)> = Vec::new();
        if let Some(module_scope) = resolved.scopes.first() {
            for binding in &module_scope.bindings {
                if !matches!(binding.kind, tyc_resolve::BindingKind::Import) {
                    continue;
                }
                let Some(info) = &binding.import_info else {
                    continue;
                };
                match &info.member {
                    Some(member) => {
                        named_wanted.push((
                            binding.name.clone(),
                            info.module.clone(),
                            member.clone(),
                        ));
                    }
                    None => {
                        bare_wanted.push((binding.name.clone(), info.module.clone()));
                    }
                }
            }
        }
        if named_wanted.is_empty() && bare_wanted.is_empty() {
            return (out, attr_kinds);
        }
        let mut by_module: std::collections::HashMap<String, Vec<(String, String)>> =
            std::collections::HashMap::new();
        for (binding_name, module, member) in named_wanted {
            by_module
                .entry(module)
                .or_default()
                .push((binding_name, member));
        }
        let bare_by_module: std::collections::HashMap<String, Vec<String>> = bare_wanted
            .into_iter()
            .fold(std::collections::HashMap::new(), |mut acc, (bn, mod_)| {
                acc.entry(mod_).or_default().push(bn);
                acc
            });
        let root = root.clone();
        let (signature_pairs, attr_pairs) = tokio::task::spawn_blocking(move || {
            let mut guard = match cache.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            let mut signatures: Vec<(String, semantic::CalleeSignature)> = Vec::new();
            let mut attrs: Vec<(String, String)> = Vec::new();
            for (module, members_wanted) in by_module {
                let Some(members) = guard.members(&root, &module) else {
                    continue;
                };
                for (binding_name, member_name) in members_wanted {
                    let Some(m) = members.iter().find(|m| m.name == member_name) else {
                        continue;
                    };
                    if let Some(sig) = m.signature.as_deref() {
                        signatures.push((binding_name.clone(), semantic::parse_signature(sig)));
                    }
                    // `from M import N` exposes N directly; future
                    // chained attribute access (`N.something`) would
                    // need a second introspection on N, which we
                    // don't do here. Recording the kind for N alone
                    // is unused by the attribute walker (which only
                    // keys `<receiver>.<attr>` shapes), so we skip
                    // the entry for the named case.
                }
            }
            // Bare imports: emit `binding.Foo` keys so attribute
            // callees (`agent_framework.Agent(client=…)`) can match
            // the same lookup path, AND record each member's kind so
            // the semantic-token pass can paint `nn.Module` as a
            // class instead of a generic property.
            for (module, binding_names) in bare_by_module {
                let Some(members) = guard.members(&root, &module) else {
                    continue;
                };
                for m in members.iter() {
                    let parsed = m.signature.as_deref().map(semantic::parse_signature);
                    for binding_name in &binding_names {
                        let key = format!("{}.{}", binding_name, m.name);
                        if let Some(sig) = &parsed {
                            signatures.push((key.clone(), sig.clone()));
                        }
                        attrs.push((key, m.kind.clone()));
                    }
                }
            }
            (signatures, attrs)
        })
        .await
        .unwrap_or_default();
        for (name, sig) in signature_pairs {
            out.insert(name, sig);
        }
        for (key, kind) in attr_pairs {
            attr_kinds.insert(key, kind);
        }
        (out, attr_kinds)
    }
}

impl Backend {
    /// [`instance_members`] off the async runtime (it parses, and may read
    /// another project file).
    async fn class_members_for(
        &self,
        uri: &Uri,
        preprocessed: String,
        resolved: Arc<ResolvedModule>,
        receiver: String,
        offset: usize,
    ) -> Option<ClassMembers> {
        let current = uri_to_path(uri);
        tokio::task::spawn_blocking(move || {
            instance_members(
                &preprocessed,
                &resolved,
                &receiver,
                offset,
                current.as_deref(),
            )
        })
        .await
        .ok()
        .flatten()
    }

    /// Look up the most recent raw Typhon source text for `uri`.  Returns
    /// `None` when the editor has not yet opened the file or it was closed.
    /// Text is read back from the Salsa database rather than a duplicate store.
    async fn document_text(&self, uri: &Uri) -> Option<String> {
        let sf = {
            let docs = self.documents.lock().await;
            docs.get(uri.as_str()).copied()?
        };
        let db = self.db.lock().await;
        Some(sf.text(&*db).clone())
    }

    /// Return the [`SourceFile`] Salsa handle for `uri`, or `None` when the
    /// file has not been opened.
    async fn source_file_for(&self, uri: &Uri) -> Option<SourceFile> {
        let docs = self.documents.lock().await;
        docs.get(uri.as_str()).copied()
    }

    /// The document's text, full preprocess result and resolved module.
    /// Salsa computes them on a blocking thread (W4-10): after an edit the
    /// first request re-runs preprocess + parse + resolve, which used to
    /// happen on the server's single async thread and stall every other
    /// request behind it. `None` if the blocking task panicked.
    async fn document_queries(
        &self,
        sf: SourceFile,
    ) -> Option<(String, ArcPreprocessResult, Arc<ResolvedModule>)> {
        let db = Arc::clone(&self.db);
        tokio::task::spawn_blocking(move || {
            let db = db.blocking_lock();
            (
                sf.text(&*db).clone(),
                preprocessed_full(&*db, sf),
                resolved_module_arc(&*db, sf),
            )
        })
        .await
        .ok()
    }

    /// Render the import-specific addition to a hover body: the
    /// declared module path, the recovered signature (in a fenced
    /// `python` code block), and the runtime docstring. Returns
    /// `None` when the symbol isn't an import, when no `typhon.toml`
    /// ancestor anchors a venv, or when introspection failed (no
    /// Python on PATH, import-time error, timeout) — the hover falls
    /// back to the base body in those cases.
    ///
    /// The lookup runs the same introspection cache that powers
    /// completion (`venv_introspect`), so the data is shared and the
    /// per-module subprocess fires at most once per session.
    /// `check_and_publish` pre-warms the cache for every third-party
    /// import in the open document, so the typical hover hits a
    /// fully-populated entry without spawning a subprocess.
    async fn hover_import_extras(
        &self,
        uri: &Uri,
        symbol: &tyc_resolve::SymbolAtOffset<'_>,
    ) -> Option<String> {
        let def = symbol.definition?;
        let import_info = def.import_info.as_ref()?;
        let (root, cache) = self.introspection_cache_for(uri).await?;
        // Run the cache lookup off the async runtime. The lookup can
        // shell to `python` on a cold miss; doing it on the LSP's
        // single-threaded runtime would stall every other request.
        let module = import_info.module.clone();
        let member_name = import_info.member.clone();
        let root_for_task = root.clone();
        let lookup_result: (
            Option<Arc<Vec<venv_introspect::MemberInfo>>>,
            Option<venv_introspect::IntrospectionFailure>,
            Option<std::path::PathBuf>,
        ) = tokio::task::spawn_blocking(move || {
            // Recover from a poisoned mutex rather than silently
            // disabling hover extras for the rest of the session.
            // A poisoned cache still has valid `MemberInfo` entries
            // from any prior successful introspection; the
            // completion path uses the same recovery shape.
            let mut guard = match cache.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            let members = guard.members(&root_for_task, &module);
            let failure = guard.last_failure(&module).cloned();
            let python = guard.python_bin().map(|p| p.to_path_buf());
            (members, failure, python)
        })
        .await
        .ok()?;
        let (members, failure, python_bin) = lookup_result;
        let target_name = member_name.as_deref().unwrap_or("");
        let mut out = String::new();
        out.push_str(&format!("📦 from `{}`", import_info.module));
        if !target_name.is_empty() {
            if let Some(member) = members
                .as_ref()
                .and_then(|ms| ms.iter().find(|m| m.name == target_name))
            {
                let kind_label = match member.kind.as_str() {
                    "class" => "class",
                    "function" => "function",
                    "module" => "submodule",
                    _ => "value",
                };
                out.push_str(&format!(" — *{}*", kind_label));
                if let Some(sig) = &member.signature {
                    out.push_str(&format!(
                        "\n\n```python\n{}{}\n```",
                        target_name,
                        sig_tail(sig, target_name)
                    ));
                }
                if let Some(bases) = member.bases.as_ref().filter(|b| !b.is_empty()) {
                    out.push_str("\n\n*inherits:* ");
                    for (i, base) in bases.iter().enumerate() {
                        if i > 0 {
                            out.push_str(" → ");
                        }
                        out.push('`');
                        out.push_str(base);
                        out.push('`');
                    }
                }
                if let Some(methods) = member.methods.as_ref().filter(|m| !m.is_empty()) {
                    out.push_str("\n\n*methods:* ");
                    for (i, m) in methods.iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        out.push('`');
                        out.push_str(m);
                        out.push_str("()`");
                    }
                }
                if let Some(doc) = &member.documentation {
                    out.push_str("\n\n");
                    out.push_str(&render_docstring(doc));
                }
            } else if let Some(reason) =
                render_introspection_failure(&failure, python_bin.as_deref(), &import_info.module)
            {
                out.push_str("\n\n");
                out.push_str(&reason);
            }
        } else if let Some(reason) =
            render_introspection_failure(&failure, python_bin.as_deref(), &import_info.module)
        {
            // Bare `import torch` — no member to look up, but if the
            // module itself failed to introspect we still surface the
            // hint so the user can fix the install / venv before
            // they get to completion.
            out.push_str("\n\n");
            out.push_str(&reason);
        }
        Some(out)
    }

    /// Locate `uri`'s project root (walking upward for `typhon.toml`)
    /// and return its [`venv_introspect::IntrospectionCache`], creating
    /// one on first access. Returns `None` when the URI isn't a local
    /// `file://` path or no `typhon.toml` ancestor exists.
    ///
    /// One cache per project root keeps different workspaces isolated:
    /// project A's `requests` package shouldn't appear as a completion
    /// when project B (which doesn't depend on it) is active.
    async fn introspection_cache_for(
        &self,
        uri: &Uri,
    ) -> Option<(
        std::path::PathBuf,
        Arc<std::sync::Mutex<venv_introspect::IntrospectionCache>>,
    )> {
        // We only know how to introspect when the editor is operating
        // on a real path. `file:///` URIs convert; anything else
        // (`untitled:` / `inmemory:`) doesn't have a venv to point at.
        let path = uri_to_path(uri)?;
        let root = venv_introspect::find_project_root(&path)?;
        let mut guard = self.introspection.lock().await;
        let cache = guard
            .entry(root.clone())
            .or_insert_with(|| {
                Arc::new(std::sync::Mutex::new(
                    venv_introspect::IntrospectionCache::for_project_root(&root),
                ))
            })
            .clone();
        Some((root, cache))
    }

    /// Return the auto-import index for `uri`'s project root, plus the
    /// `src` directory the index should scan. Creates an empty index
    /// on first access; subsequent calls reuse the cached entry so
    /// refresh sees the per-file mtime state from earlier runs.
    /// Returns `None` when `uri` isn't a real file path or no
    /// `typhon.toml` ancestor exists.
    async fn project_index_for(
        &self,
        uri: &Uri,
    ) -> Option<(std::path::PathBuf, Arc<std::sync::Mutex<ProjectIndex>>)> {
        let path = uri_to_path(uri)?;
        let (root, src_dir) = find_workspace_layout(&path)?;
        let mut guard = self.project_indexes.lock().await;
        let index = guard
            .entry(root)
            .or_insert_with(|| Arc::new(std::sync::Mutex::new(ProjectIndex::default())))
            .clone();
        Some((src_dir, index))
    }

    /// Return a [`ResolvedModule`] for a cross-file target URI, caching the
    /// result so repeated go-to-definition jumps into the same module skip
    /// parse + resolve.  Only used for files that are not open in the editor
    /// (same-file operations use the Salsa `resolved_module` query instead).
    ///
    /// `raw_class_byte_starts` lets the resolver tag `class!` declarations
    /// in the cross-file target so hover renders the raw-class marker even
    /// after a go-to-definition jump.
    async fn get_or_resolve(
        &self,
        uri_str: &str,
        preprocessed: &str,
        raw_class_byte_starts: Vec<u32>,
    ) -> Option<Arc<ResolvedModule>> {
        // Fast path: check the cache under a short lock.
        {
            let cache = self.resolved_cache.lock().await;
            if let Some((cached_prep, cached_module)) = cache.get(uri_str) {
                if cached_prep.as_str() == preprocessed {
                    return Some(Arc::clone(cached_module));
                }
            }
        }
        // Slow path: parse and resolve, then store. The LSP doesn't
        // surface unused-import diagnostics on a per-keystroke basis, so
        // the lazy-import remap path stays inert here (empty list +
        // None original source); the disk-backed `tyc check` carries
        // the user-friendly FINDINGS #15 remap.
        let options = ResolveOptions {
            raw_class_byte_starts,
            lazy_import_remaps: Vec::new(),
            original_source: None,
        };
        let resolved = resolve_in_preprocessed(preprocessed, options)?;
        let arc = Arc::new(resolved);
        {
            let mut cache = self.resolved_cache.lock().await;
            cache.insert(
                uri_str.to_owned(),
                (preprocessed.to_owned(), Arc::clone(&arc)),
            );
        }
        Some(arc)
    }

    /// Evict the cross-file cache entry for `uri`.  Called on `did_close` so
    /// stale entries from cross-file jumps don't linger in memory.
    async fn evict_resolved_cache(&self, uri_str: &str) {
        let mut cache = self.resolved_cache.lock().await;
        cache.remove(uri_str);
    }

    /// Resolve an import binding to a `Location` in the originating `.ty`
    /// file, if it can be found on disk.
    ///
    /// Resolution walks up from the current file looking for a `typhon.toml`
    /// to find the workspace root; the configured `src` directory then
    /// anchors the dotted-module lookup.  Returns `None` for stdlib /
    /// third-party imports — those have no `.ty` source to jump to.
    ///
    /// The returned [`Location`] is mapped back to *original* `.ty`
    /// offsets so the LSP client lands on the same column the user sees,
    /// not the preprocessed offset (which would be off by `len("let ")`
    /// for a `let`/`mut` declaration).  The resolved module is cached in
    /// `resolved_cache` keyed by file:// URI so subsequent requests for
    /// the same target skip the parse + resolve work.
    async fn resolve_cross_file_import(
        &self,
        current: &Uri,
        info: &ImportInfo,
    ) -> Option<Location> {
        let current_path = uri_to_path(current)?;
        let (_project_root, src_dir) = find_workspace_layout(&current_path)?;
        // `from .kinds import Shape` names a sibling of the importing file's
        // package, not `src/kinds.ty`.
        let module = if info.level > 0 {
            canonical_relative_module(&current_path, &src_dir, &info.module, info.level)?
        } else {
            info.module.clone()
        };
        let module_path = resolve_module_to_file(&src_dir, &module)?;
        let original_source = std::fs::read_to_string(&module_path).ok()?;

        // Cache key: the canonicalised file:// URI of the target file.
        // We store `(preprocessed_text, ResolvedModule)` exactly like the
        // primary did-open path so repeated jumps into the same module
        // skip parse + resolve.
        let target_uri = path_to_uri(&module_path)?;
        let target_uri_str = target_uri.as_str().to_owned();

        // The same expansion chain the open-document path runs, so the line
        // table can carry a declaration below a `?` back to its own line.
        let prep = tyc_syntax::preprocess::expand_and_preprocess_mapped(&original_source, false);
        let raw_class_byte_starts =
            tyc_syntax::preprocess::line_byte_starts(&prep.python_source, &prep.raw_class_lines);
        let resolved = match self
            .get_or_resolve(&target_uri_str, &prep.python_source, raw_class_byte_starts)
            .await
        {
            Some(r) => r,
            None => return None,
        };

        let module_scope = 0;
        let (start_prep, end_prep) = match &info.member {
            // `from foo import Bar` / `f.Bar`: jump to `Bar`'s declaration.
            // If the member isn't a top-level binding in the target module
            // (re-export, typo, dynamic attr) we return `None` rather than
            // silently landing at the top of the file — the caller then
            // falls back to the local declaration site, never a wrong jump.
            Some(name) => {
                let b = resolved
                    .scopes
                    .get(module_scope)?
                    .bindings
                    .iter()
                    .find(|b| &b.name == name)?;
                (b.span.0, b.span.1)
            }
            // Bare `import foo` / `import pkg.sub`: the binding *is* the
            // module, so jump to the top of its source file.
            None => (0, 0),
        };
        // Map the preprocessed span back onto the text on disk.
        let range =
            position_map::PositionMap::new(&original_source, &prep.python_source, &prep.line_map)
                .range_to_original(start_prep, end_prep);
        let client_uri = self
            .path_to_client_uri(&module_path)
            .await
            .unwrap_or(target_uri);
        Some(Location {
            uri: client_uri,
            range,
        })
    }
}

/// Convert an `lsp_types::Uri` into a local filesystem path.  Only `file:`
/// URIs are supported — anything else (e.g. `untitled:`) returns `None`.
fn uri_to_path(uri: &Uri) -> Option<std::path::PathBuf> {
    uri_str_to_path(uri.as_str())
}

/// [`uri_to_path`] for an already-stringified URI. The `documents` map is
/// keyed by URI string, so the open-document lookup needs this form.
fn uri_str_to_path(uri: &str) -> Option<std::path::PathBuf> {
    let stripped = uri.strip_prefix("file://")?;
    // Strip the host component (always empty for local files but the LSP
    // URI may emit it as "//"). Anything past the first `/` is the path.
    let path = if let Some(rest) = stripped.strip_prefix('/') {
        format!("/{rest}")
    } else {
        stripped.to_owned()
    };
    Some(std::path::PathBuf::from(percent_decode(&path)))
}

/// Normalise a path for use as a lookup key: canonicalise when the file
/// exists (so symlinks and `..` segments compare equal), fall back to the
/// path as given when it doesn't (unsaved / network FS).
fn path_lookup_key(path: &std::path::Path) -> std::path::PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Convert a local filesystem path back into an `lsp_types::Uri`.
fn path_to_uri(path: &std::path::Path) -> Option<Uri> {
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let s = abs.to_str()?;
    let encoded = percent_encode(s);
    Uri::from_str(&format!("file://{encoded}")).ok()
}

/// Minimal RFC 3986 percent-encoder for file paths. Encodes everything that
/// isn't an ASCII alphanumeric, `/`, `.`, `-`, or `_` so spaces, `?`, etc.
/// survive the round-trip without confusing the LSP client.
fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'_' | b'~');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Minimal percent decoder — inverse of [`percent_encode`].
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| {
        // Invalid UTF-8 means the URI was corrupted upstream; fall back to
        // the lossy decode rather than panic so the LSP request still
        // returns a (possibly imprecise) answer.
        String::from_utf8_lossy(&e.into_bytes()).into_owned()
    })
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Salsa-backed project shape registry builder.
///
/// Walks every `.ty` / `.dty` file under `src_dir`, ensures each one
/// is registered as a [`SourceFile`] input in the Salsa database, and
/// then queries [`module_shapes_query`] for each. Inputs are updated
/// through [`set_source_text`], which writes only when the text really
/// changed, so the per-file `module_shapes_query` cache survives; net
/// result: a keystroke in `main.ty` only triggers shape extraction for
/// `main.ty`, not every sibling.
///
/// `open_docs` maps a normalised filesystem path (see [`path_lookup_key`])
/// to the live, buffer-backed [`SourceFile`] the backend holds for every
/// document the client has opened. Those handles are the source of truth:
/// a project file that is open in the editor is served straight from its
/// document input, never re-read from disk. Before this, only the
/// *currently-checked* document used its buffer and every other open
/// document was overwritten with stale on-disk bytes — so adding a member
/// in module A lit module B up red until A was saved (F57). Disk is the
/// fallback for project files the client has not opened.
///
/// `current_uri` + `current_text` still carry the in-flight buffer of the
/// document being checked, as a belt-and-braces path for a file that is
/// being checked without a `documents` entry (the synthetic-open form).
///
/// `project_files` is the per-project handle table that survives
/// across calls — without it we'd create a new `SourceFile` on every
/// keystroke and the per-file salsa cache would never hit.
///
/// `.dty` stubs are registered first; the second pass over `.ty`
/// files skips dotted names already in the map so authored stubs
/// remain the authoritative surface for any module.
#[allow(clippy::too_many_arguments)]
fn build_project_shapes_salsa(
    db: &mut TycDatabase,
    project_files: &Arc<Mutex<HashMap<std::path::PathBuf, HashMap<String, SourceFile>>>>,
    src_dir: &std::path::Path,
    sources: &SourceWalk,
    src_root_name: &str,
    current_uri: &str,
    current_text: &str,
    open_docs: &HashMap<std::path::PathBuf, SourceFile>,
) -> std::collections::HashMap<String, ModuleShapes> {
    let project_root = src_dir
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| src_dir.to_path_buf());

    let mut shapes: std::collections::HashMap<String, ModuleShapes> =
        std::collections::HashMap::new();

    let mut per_project = project_files.blocking_lock();
    let entries = per_project.entry(project_root.clone()).or_default();

    // `.dty` stubs first, so `.ty` insertions skip them on
    // collisions — authored stubs are the source of truth.
    for file in sources.dty.iter().chain(sources.ty.iter()) {
        let dotted = path_to_dotted(file, src_root_name);
        if shapes.contains_key(&dotted) {
            continue;
        }
        let Some(source_file) = shape_input_for(
            db,
            entries,
            open_docs,
            &dotted,
            file,
            current_uri,
            current_text,
        ) else {
            continue;
        };
        shapes.insert(dotted, (*module_shapes_query(db, source_file).0).clone());
    }

    shapes
}

/// Resolve the Salsa input that `module_shapes_query` should read for one
/// project file.
///
/// Precedence, highest first:
///
/// 1. The live document input, when the client has this file open. Its text
///    is already the editor buffer, so nothing is written and no filesystem
///    read happens. The handle is also recorded in `entries`, so a file has
///    exactly one input whether or not it happens to be open.
/// 2. `current_text`, when this file is the document being checked but has no
///    `documents` entry yet (synthetic open).
/// 3. The on-disk contents.
///
/// Returns `None` for a file that is not open and cannot be read.
fn shape_input_for(
    db: &mut TycDatabase,
    entries: &mut HashMap<String, SourceFile>,
    open_docs: &HashMap<std::path::PathBuf, SourceFile>,
    dotted: &str,
    file: &std::path::Path,
    current_uri: &str,
    current_text: &str,
) -> Option<SourceFile> {
    if let Some(&sf) = open_docs.get(&path_lookup_key(file)) {
        entries.insert(dotted.to_owned(), sf);
        return Some(sf);
    }
    let text = if uri_matches_path(current_uri, file) {
        current_text.to_owned()
    } else {
        std::fs::read_to_string(file).ok()?
    };
    Some(upsert_source_file(db, entries, dotted, file, text))
}

/// Locate or create the Salsa `SourceFile` handle for a project
/// module. If we already have a handle, push the new text through
/// [`set_source_text`], which writes only when the content actually
/// differs; otherwise allocate one via `SourceFile::new`. Either way,
/// returns a handle that `module_shapes_query` can consume.
///
/// The value comparison is load-bearing: salsa's raw `set_text` stamps the
/// field as written at the current revision without looking at the value, so
/// the unconditional re-upload this function used to perform invalidated
/// `module_shapes_query` for every project file on every keystroke (F56).
fn upsert_source_file(
    db: &mut TycDatabase,
    entries: &mut HashMap<String, SourceFile>,
    dotted: &str,
    path: &std::path::Path,
    text: String,
) -> SourceFile {
    if let Some(&sf) = entries.get(dotted) {
        set_source_text(db, sf, text);
        sf
    } else {
        let sf = SourceFile::new(db, path.to_string_lossy().into_owned(), text);
        entries.insert(dotted.to_owned(), sf);
        sf
    }
}

/// Every `.{ext}` file under `root`, sorted, through the shared symlink-safe
/// walk the CLI uses (`tyc_venv::walk`): it terminates on symlink cycles and
/// skips links that leave the tree. The copy this replaced had no loop guard,
/// so `ln -s . src/a; ln -s . src/b` stalled the server for good (W4-08).
fn collect_files_with_ext(root: &std::path::Path, ext: &str) -> Vec<std::path::PathBuf> {
    let mut acc = tyc_venv::walk::Walk::lenient(ext)
        .collect_quiet(root)
        .unwrap_or_default();
    acc.sort();
    acc
}

/// Map a file path to its dotted Python module name. Identical
/// semantics to `tyc::commands::util::path_to_dotted` (kept private
/// here so the LSP crate doesn't need to depend on the CLI binary
/// crate).
fn path_to_dotted(path: &std::path::Path, src_root: &str) -> String {
    let components: Vec<String> = path
        .with_extension("")
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(os) => Some(os.to_string_lossy().to_string()),
            _ => None,
        })
        .collect();
    let src_idx = components.iter().rposition(|c| c == src_root);
    let tail: Vec<&str> = match src_idx {
        Some(i) => components[i + 1..].iter().map(|s| s.as_str()).collect(),
        None => components
            .last()
            .map(|s| vec![s.as_str()])
            .unwrap_or_default(),
    };
    let mut tail = tail;
    if tail.last().is_some_and(|s| *s == "__init__") {
        tail.pop();
    }
    tail.join(".")
}

/// Best-effort check that an editor URI refers to the same file as
/// `path`. Compares canonicalised forms so symlinks and `..` segments
/// don't fool the equality check; falls back to suffix matching when
/// canonicalisation fails (paths that don't exist yet, network FS).
fn uri_matches_path(uri: &str, path: &std::path::Path) -> bool {
    let Some(uri_path_str) = uri.strip_prefix("file://") else {
        return false;
    };
    let uri_path = std::path::PathBuf::from(uri_path_str);
    match (uri_path.canonicalize(), path.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => uri_path == path,
    }
}

/// The project a document belongs to, per the nearest `typhon.toml`.
#[derive(Debug)]
enum WorkspaceLookup {
    /// No `typhon.toml` above the file: single-file mode.
    None,
    /// A valid project: `(project_root, src_dir)`.
    Project(std::path::PathBuf, std::path::PathBuf),
    /// A `typhon.toml` the CLI would refuse: its path and the CLI's error.
    Invalid(std::path::PathBuf, tyc_venv::config::ConfigError),
}

/// Walk up from `file_path` to the nearest `typhon.toml` and load it with the
/// CLI's validating loader (`tyc_venv::config`), so the server accepts and
/// rejects exactly what `tyc check` does. In particular an absolute or `..`
/// `[project] src` is refused instead of walked (W4-08) — `src = "/"` used to
/// walk the whole filesystem on every keystroke.
/// The `comptime env()` policy of the project rooted at `root` (see
/// [`tyc_analyse::ComptimeEnvPolicy`]); the default — credential-named
/// variables refused — when there is no project or its config is invalid.
fn project_env_policy(root: Option<&std::path::Path>) -> tyc_analyse::ComptimeEnvPolicy {
    let Some(config) = root
        .and_then(|root| tyc_venv::config::TyphonConfig::load_file(&root.join("typhon.toml")).ok())
    else {
        return tyc_analyse::ComptimeEnvPolicy::default();
    };
    let mut allowed = config.env.allow.clone();
    allowed.extend(config.env.required.iter().cloned());
    tyc_analyse::ComptimeEnvPolicy {
        allow_credentials: config.strictness.allow_secret_comptime,
        allowed,
        strict: config.env.strict,
    }
}

fn lookup_workspace(file_path: &std::path::Path) -> WorkspaceLookup {
    let Some(parent) = file_path.parent() else {
        return WorkspaceLookup::None;
    };
    let mut dir = parent.to_path_buf();
    loop {
        let candidate = dir.join("typhon.toml");
        if candidate.exists() {
            return match tyc_venv::config::TyphonConfig::load_file(&candidate) {
                Ok(config) => {
                    let src_dir = dir.join(&config.project.src);
                    WorkspaceLookup::Project(dir, src_dir)
                }
                Err(e) => WorkspaceLookup::Invalid(candidate, e),
            };
        }
        if !dir.pop() {
            return WorkspaceLookup::None;
        }
    }
}

/// `(project_root, src_dir)` for `file_path`'s project — `src_dir` defaults to
/// `project_root/src`, matching `tyc init`. `None` outside a project and for a
/// project whose `typhon.toml` is invalid (the server then checks the file on
/// its own and reports the config error on `typhon.toml`).
fn find_workspace_layout(
    file_path: &std::path::Path,
) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    match lookup_workspace(file_path) {
        WorkspaceLookup::Project(root, src) => Some((root, src)),
        _ => None,
    }
}

/// Where in `typhon.toml` (`text`) an error belongs: the line and column a
/// TOML syntax error names, else the line assigning the key the error is
/// about, else the top of the file.
fn config_error_range(text: &str, error: &tyc_venv::config::ConfigError) -> Range {
    let whole_line = |line: usize| -> Range {
        let len = text
            .lines()
            .nth(line)
            .map_or(0, |l| l.encode_utf16().count());
        Range {
            start: Position {
                line: line as u32,
                character: 0,
            },
            end: Position {
                line: line as u32,
                character: len as u32,
            },
        }
    };
    if let tyc_venv::config::ConfigError::Parse { cause, .. } = error {
        // `TOML parse error at line 3, column 5`
        let at = |marker: &str| -> Option<usize> {
            let rest = &cause[cause.find(marker)? + marker.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse().ok()
        };
        if let (Some(line), Some(col)) = (at("at line "), at(", column ")) {
            let line = line.saturating_sub(1);
            let mut range = whole_line(line);
            range.start.character = (col.saturating_sub(1) as u32).min(range.end.character);
            return range;
        }
        return whole_line(0);
    }
    if let Some(key) = error.key() {
        for (i, line) in text.lines().enumerate() {
            let trimmed = line.trim_start();
            let rest = trimmed
                .strip_prefix(key)
                .or_else(|| trimmed.strip_prefix(&format!("\"{key}\"")));
            if rest.is_some_and(|r| r.trim_start().starts_with('=')) {
                return whole_line(i);
            }
        }
    }
    whole_line(0)
}

/// `[project] src` from a valid `typhon.toml` (the CLI's loader; `None` when
/// the file is unreadable or invalid).
#[cfg(test)]
fn parse_src_dir(toml_path: &std::path::Path) -> Option<String> {
    tyc_venv::config::TyphonConfig::load_file(toml_path)
        .ok()
        .map(|c| c.project.src)
}

/// Read the `[strictness]` knobs that gate the editor advisory lints
/// (`suggest-gather`, `suggest-perf`, `allow-secret-comptime`) from the
/// project's `typhon.toml`. Any missing file / key falls back to
/// [`tyc_analyse::LintOptions::default`], which reproduces the default
/// `typhon.toml` behaviour (gather on, perf on, secret-literal lint on) — so
/// an editor buffer in a project without an explicit `[strictness]` table
/// still gets the on-by-default advice, exactly like `tyc check`.
fn read_lint_options(root: &std::path::Path) -> tyc_analyse::LintOptions {
    let mut opts = tyc_analyse::LintOptions {
        // The CLI's default `[python] target`, for files outside a project.
        python_target: Some((3, 13)),
        ..tyc_analyse::LintOptions::default()
    };
    let Ok(text) = std::fs::read_to_string(root.join("typhon.toml")) else {
        return opts;
    };
    let Ok(parsed) = toml::from_str::<toml::Value>(&text) else {
        return opts;
    };
    // `[python] free-threaded` gates the parallel advice lints.
    if let Some(b) = parsed
        .get("python")
        .and_then(|p| p.as_table())
        .and_then(|t| t.get("free-threaded"))
        .and_then(|v| v.as_bool())
    {
        opts.free_threaded = b;
    }
    // `[python] target` (default 3.13, as in the CLI) gates
    // `tyc::requires_newer_python`.
    let target = parsed
        .get("python")
        .and_then(|p| p.as_table())
        .and_then(|t| t.get("target"))
        .and_then(|v| v.as_str())
        .unwrap_or("3.13");
    opts.python_target = tyc_venv::config::parse_python_target(target)
        .and_then(|(major, minor)| Some((u8::try_from(major).ok()?, u8::try_from(minor).ok()?)));
    // `[optimise] level = 1` flips the `auto-parallel` default on.
    let optimise_level1 = parsed
        .get("optimise")
        .and_then(|o| o.as_table())
        .and_then(|t| t.get("level"))
        .and_then(|v| v.as_integer())
        .is_some_and(|n| n >= 1);
    let Some(strictness) = parsed.get("strictness").and_then(|s| s.as_table()) else {
        // No `[strictness]` table — `auto-parallel` still takes the
        // optimise-level default so the advice matches the build.
        opts.auto_parallel = optimise_level1;
        return opts;
    };
    if let Some(b) = strictness.get("suggest-gather").and_then(|v| v.as_bool()) {
        opts.suggest_gather = b;
    }
    if let Some(b) = strictness.get("suggest-perf").and_then(|v| v.as_bool()) {
        opts.suggest_perf = b;
    }
    if let Some(b) = strictness.get("suggest-parallel").and_then(|v| v.as_bool()) {
        opts.suggest_parallel = b;
    }
    if let Some(b) = strictness
        .get("allow-secret-comptime")
        .and_then(|v| v.as_bool())
    {
        opts.allow_secret_comptime = b;
    }
    // `auto-parallel` and `auto-parallel-reductions` silence the
    // `parallel_opportunity` advice when the rewrite is already enabled.
    opts.auto_parallel = strictness
        .get("auto-parallel")
        .and_then(|v| v.as_bool())
        .unwrap_or(optimise_level1);
    if let Some(b) = strictness
        .get("auto-parallel-reductions")
        .and_then(|v| v.as_bool())
    {
        opts.auto_parallel_reductions = b;
    }
    if let Some(n) = strictness
        .get("parallel-min-size")
        .and_then(|v| v.as_integer())
    {
        opts.parallel_min_size = n.max(0) as u64;
    }
    opts
}

/// Read the `[strictness]` *severity* knobs from the project's `typhon.toml`.
///
/// Distinct from [`read_lint_options`], which reads the advice-lint *gates*.
/// The severity knobs decide whether a diagnostic is an error, a warning, or
/// suppressed; they were not read at all here, so `tyc lsp` and `tyc check`
/// disagreed about the severity of these diagnostics.
///
/// Unreadable or malformed config falls back to defaults, matching the CLI.
fn read_severity_overrides(root: &std::path::Path) -> tyc_diagnostics::SeverityOverrides {
    let mut out = tyc_diagnostics::SeverityOverrides::default();
    let Ok(text) = std::fs::read_to_string(root.join("typhon.toml")) else {
        return out;
    };
    let Ok(parsed) = toml::from_str::<toml::Value>(&text) else {
        return out;
    };
    let Some(strictness) = parsed.get("strictness").and_then(|s| s.as_table()) else {
        return out;
    };
    // A value the CLI rejects (`"eror"`, `"WARN"`) must not be honoured
    // here either: `tyc check` refuses to run with it, so silently taking
    // it in the editor is exactly the CLI/LSP disagreement the severity
    // plumbing exists to prevent. An invalid value falls back to the
    // diagnostic's default, which is the state the project is really in
    // until the manifest is fixed.
    let read = |key: &str| -> String {
        let raw = strictness
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if tyc_diagnostics::is_valid_severity(raw) {
            raw.to_owned()
        } else {
            String::new()
        }
    };
    out.unused_import = read("unused-import");
    out.methods_in_class_body = read("methods-in-class-body");
    out.nullable_use = read("nullable-use");
    out.require_with = read("require-with");
    out.blocking_in_async = read("blocking-in-async");
    out.stub_check = read("stub-check");
    out.exhaustive_match = read("exhaustive-match");
    out
}

/// Map a dotted module name to a source file path under `src_dir`.
///
/// `pkg.util` → `src_dir/pkg/util.ty`, falling back to
/// `src_dir/pkg/util/__init__.ty` when the leaf is itself a package.
/// A `.ty` source is preferred; when none exists the same candidates are
/// retried with a `.py` extension so go-to-definition can also land in a
/// hand-written `.py` sibling that lives alongside the Typhon sources.
/// Returns `None` when neither candidate exists on disk.
/// The absolute dotted name a relative import (`level` leading dots,
/// `module` as written, possibly empty for `from . import x`) names from
/// `current_path`: the file's package directory climbs one level per extra
/// dot, and the written module is appended. `None` when the import climbs
/// out of `src_dir` or names nothing.
fn canonical_relative_module(
    current_path: &std::path::Path,
    src_dir: &std::path::Path,
    module: &str,
    level: u32,
) -> Option<String> {
    // A module's package is its directory — for `pkg/sub.ty` and for
    // `pkg/__init__.ty` alike.
    let mut base = current_path.parent()?.to_path_buf();
    for _ in 1..level {
        base = base.parent()?.to_path_buf();
    }
    let rel = base.strip_prefix(src_dir).ok()?;
    let mut parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if !module.is_empty() {
        parts.extend(module.split('.').map(str::to_owned));
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("."))
}

fn resolve_module_to_file(src_dir: &std::path::Path, module: &str) -> Option<std::path::PathBuf> {
    let parts: Vec<&str> = module.split('.').collect();
    if parts.is_empty() {
        return None;
    }
    let mut leaf = src_dir.to_path_buf();
    for (i, segment) in parts.iter().enumerate() {
        if i + 1 == parts.len() {
            // `.ty` wins over `.py` at every step so a Typhon source masks
            // a stale generated `.py` of the same name.
            for ext in ["ty", "py"] {
                let direct = leaf.join(format!("{segment}.{ext}"));
                if direct.exists() {
                    return Some(direct);
                }
                let pkg_init = leaf.join(segment).join(format!("__init__.{ext}"));
                if pkg_init.exists() {
                    return Some(pkg_init);
                }
            }
            return None;
        } else {
            leaf = leaf.join(segment);
        }
    }
    None
}

use std::str::FromStr;

/// Parse and resolve a pre-preprocessed Python source string so hover and
/// go-to-definition can query bindings and references.  Returns `None` when
/// the source fails to parse.
///
/// `options` carries Typhon-specific metadata the parser cannot recover from
/// the preprocessed text (e.g. which `class` declarations were originally
/// written `class!`).
fn resolve_in_preprocessed(preprocessed: &str, options: ResolveOptions) -> Option<ResolvedModule> {
    let parsed = tyc_syntax::parse_module(preprocessed).ok()?;
    let module = parsed.into_syntax();
    let (resolved, _) =
        tyc_resolve::resolve_module_with("<lsp>".to_owned(), preprocessed, &module, options);
    Some(resolved)
}

/// Look up a dotted module name against the project's `src` directory
/// and return its top-level public bindings as completion items.
///
/// Reuses [`resolve_module_to_file`] for the `.ty` / `__init__.ty`
/// search and the standard preprocess + parse + resolve pipeline for
/// the file's contents. Returns `None` when the module doesn't map to
/// a file we can read, parse, and resolve.
///
/// Used by the LSP completion handler to surface cross-file imports —
/// typing `from utils import <cursor>` against the user's own
/// `src/utils.ty` now produces the same menu as `import os` would.
/// Underscore-prefixed names and `import`-bound re-exports are
/// excluded; only the symbols the file genuinely defines surface.
fn project_module_members(src_dir: &std::path::Path, module: &str) -> Option<Vec<CompletionItem>> {
    let file = resolve_module_to_file(src_dir, module)?;
    let source = std::fs::read_to_string(&file).ok()?;
    let prep = tyc_syntax::preprocess::preprocess(&source);
    let raw_class_byte_starts =
        tyc_syntax::preprocess::line_byte_starts(&prep.python_source, &prep.raw_class_lines);
    let resolved = resolve_in_preprocessed(
        &prep.python_source,
        ResolveOptions {
            raw_class_byte_starts,
            lazy_import_remaps: Vec::new(),
            original_source: None,
        },
    )?;
    let module_scope = resolved.scopes.first()?;
    let items: Vec<CompletionItem> = module_scope
        .bindings
        .iter()
        .filter(|b| !b.name.starts_with('_'))
        // Drop bindings introduced by `import` statements: surfacing
        // them would mean re-exporting every helper the module
        // imports, which isn't what the user means by "show me what
        // this module exports."
        .filter(|b| b.kind != BindingKind::Import)
        .map(binding_to_completion)
        .collect();
    Some(items)
}

/// The class an `obj.` receiver refers to and its members (see
/// [`members`]).
struct ClassMembers {
    class: String,
    members: Vec<members::ClassMember>,
    /// The project file the class is declared in, when it is not the
    /// document the request is about; member spans index its preprocessed
    /// text.
    foreign: Option<ForeignSource>,
}

/// A project source read from disk for [`ClassMembers`].
struct ForeignSource {
    path: std::path::PathBuf,
    original: String,
    prep: tyc_syntax::preprocess::PreprocessResult,
}

impl ClassMembers {
    /// The editor range of `member`'s declaration (in the foreign file when
    /// there is one, else in the document `positions` describes).
    fn declaration_range(
        &self,
        member: &members::ClassMember,
        positions: &position_map::PositionMap<'_>,
    ) -> Range {
        match &self.foreign {
            Some(f) => {
                position_map::PositionMap::new(&f.original, &f.prep.python_source, &f.prep.line_map)
                    .range_to_original(member.span.0, member.span.1)
            }
            None => positions.range_to_original(member.span.0, member.span.1),
        }
    }
}

/// Members of the project class that `receiver` (a bare identifier) refers to
/// at `offset` of the document's `preprocessed` text: a parameter or binding
/// annotated with the class, a constructor call, `self` in a method, or the
/// class name itself. A class imported from another project module is read
/// from `current`'s project. `None` when the receiver's class is not known.
fn instance_members(
    preprocessed: &str,
    resolved: &ResolvedModule,
    receiver: &str,
    offset: usize,
    current: Option<&std::path::Path>,
) -> Option<ClassMembers> {
    let module = tyc_syntax::parse_module(preprocessed).ok()?.into_syntax();
    match members::receiver_class(&module, resolved, receiver, offset)? {
        members::ClassOrigin::Local(class) => {
            let members = members::class_members(&module, preprocessed, &class);
            (!members.is_empty()).then_some(ClassMembers {
                class,
                members,
                foreign: None,
            })
        }
        members::ClassOrigin::Imported {
            module: from,
            name,
            level,
        } => {
            let current = current?;
            let (_, src_dir) = find_workspace_layout(current)?;
            let from = if level > 0 {
                canonical_relative_module(current, &src_dir, &from, level)?
            } else {
                from
            };
            let path = resolve_module_to_file(&src_dir, &from)?;
            if path.extension().is_none_or(|e| e != "ty") {
                return None;
            }
            let original = std::fs::read_to_string(&path).ok()?;
            let prep = tyc_syntax::preprocess::expand_and_preprocess_mapped(&original, false);
            let foreign = tyc_syntax::parse_module(&prep.python_source)
                .ok()?
                .into_syntax();
            let members = members::class_members(&foreign, &prep.python_source, &name);
            (!members.is_empty()).then_some(ClassMembers {
                class: name,
                members,
                foreign: Some(ForeignSource {
                    path,
                    original,
                    prep,
                }),
            })
        }
    }
}

fn class_member_to_completion(member: &members::ClassMember) -> CompletionItem {
    let kind = match member.kind {
        members::MemberKind::Field => CompletionItemKind::FIELD,
        members::MemberKind::Method => CompletionItemKind::METHOD,
        members::MemberKind::Property => CompletionItemKind::PROPERTY,
    };
    CompletionItem {
        label: member.name.clone(),
        kind: Some(kind),
        detail: (!member.detail.is_empty()).then(|| member.detail.clone()),
        ..Default::default()
    }
}

fn render_member_hover(class: &str, member: &members::ClassMember) -> String {
    let (what, code) = match member.kind {
        members::MemberKind::Field if member.detail.is_empty() => ("field", None),
        members::MemberKind::Field => {
            ("field", Some(format!("{}: {}", member.name, member.detail)))
        }
        members::MemberKind::Property if member.detail.is_empty() => ("property", None),
        members::MemberKind::Property => (
            "property",
            Some(format!("{}: {}", member.name, member.detail)),
        ),
        members::MemberKind::Method => ("method", Some(member.detail.clone())),
    };
    let mut body = format!("**{}** — *{what}* of `{class}`", member.name);
    if let Some(code) = code {
        body.push_str(&format!("\n\n```typhon\n{code}\n```"));
    }
    body
}

/// Byte range of the identifier around `offset` in `text`.
fn identifier_bounds(text: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(text.len());
    if !text.is_char_boundary(offset) {
        return (offset, offset);
    }
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    let start = text[..offset]
        .char_indices()
        .rev()
        .take_while(|(_, c)| is_ident(*c))
        .last()
        .map_or(offset, |(i, _)| i);
    let end = text[offset..]
        .char_indices()
        .find(|(_, c)| !is_ident(*c))
        .map_or(text.len(), |(i, _)| offset + i);
    (start, end)
}

/// One entry in the project-wide symbol index: a top-level public
/// binding declared in some `.ty` file of the user's project, along
/// with the dotted module path it lives in. Used to drive auto-import
/// suggestions on open-completion.
#[derive(Clone, Debug)]
struct AutoImportEntry {
    module: String,
    kind: BindingKind,
}

/// Cached per-file index state. Keyed in [`ProjectIndex::files`] by
/// the file's absolute path. The `(mtime, len)` stamp lets refresh
/// skip parse + resolve work when the file hasn't changed — pairing
/// length with mtime catches edits that land within a single
/// filesystem tick (some macOS / Linux filesystems only have
/// 1-second mtime resolution, so a fast save sequence can keep the
/// same timestamp).
#[derive(Debug)]
struct IndexedFile {
    mtime: std::time::SystemTime,
    len: u64,
    module: String,
    symbols: Vec<(String, BindingKind)>,
}

/// Per-project index of top-level public symbols across every `.ty`
/// file under `src_dir`. Drives auto-import suggestions on
/// open-completion: typing `Agent<Ctrl+Space>` looks up `Agent` in
/// `by_name`, and each matching `(module, kind)` becomes a
/// `CompletionItem` whose `additionalTextEdits` insert
/// `from <module> import Agent` at the top of the current file.
///
/// The index is *lazy*: `refresh` runs on demand from the completion
/// handler, statting every `.ty` file once per call and re-parsing
/// only files whose mtime advanced. Empty projects + steady-state
/// editing are cheap (just stat calls); a cold cache pays one parse
/// per file.
#[derive(Debug, Default)]
struct ProjectIndex {
    files: HashMap<std::path::PathBuf, IndexedFile>,
    by_name: HashMap<String, Vec<AutoImportEntry>>,
}

impl ProjectIndex {
    /// Walk `src_dir` for `.ty` files, refresh changed entries, drop
    /// stale ones, and rebuild [`by_name`] when anything changed.
    fn refresh(&mut self, src_dir: &std::path::Path) {
        let live = collect_ty_files(src_dir);
        let mut dirty = false;

        // Drop entries whose files no longer exist.
        let stale: Vec<std::path::PathBuf> = self
            .files
            .keys()
            .filter(|p| !live.contains(*p))
            .cloned()
            .collect();
        for p in stale {
            self.files.remove(&p);
            dirty = true;
        }

        // Add or refresh entries.
        for path in live {
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let Ok(mtime) = meta.modified() else { continue };
            let len = meta.len();
            let unchanged = self
                .files
                .get(&path)
                .is_some_and(|entry| entry.mtime == mtime && entry.len == len);
            if unchanged {
                continue;
            }
            let Some(module) = compute_module_path(src_dir, &path) else {
                continue;
            };
            let Ok(source) = std::fs::read_to_string(&path) else {
                continue;
            };
            let symbols = extract_top_level_publics(&source);
            self.files.insert(
                path,
                IndexedFile {
                    mtime,
                    len,
                    module,
                    symbols,
                },
            );
            dirty = true;
        }

        if dirty {
            self.rebuild_by_name();
        }
    }

    fn rebuild_by_name(&mut self) {
        self.by_name.clear();
        for entry in self.files.values() {
            for (name, kind) in &entry.symbols {
                self.by_name
                    .entry(name.clone())
                    .or_default()
                    .push(AutoImportEntry {
                        module: entry.module.clone(),
                        kind: *kind,
                    });
            }
        }
    }
}

/// Recursively collect every `.ty` file under `dir`, skipping common
/// vendor directories (`.venv`, `node_modules`, dot-prefixed hidden
/// folders) so we don't accidentally parse the user's installed
/// dependencies.
fn collect_ty_files(dir: &std::path::Path) -> std::collections::HashSet<std::path::PathBuf> {
    let mut out = std::collections::HashSet::new();
    walk_ty(dir, &mut out);
    out
}

fn walk_ty(dir: &std::path::Path, out: &mut std::collections::HashSet<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_dir() {
            let skip = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.') || n == "node_modules" || n == "target");
            if !skip {
                walk_ty(&path, out);
            }
        } else if file_type.is_file() && path.extension().and_then(|e| e.to_str()) == Some("ty") {
            out.insert(path);
        }
    }
}

/// Convert a `.ty` file path under `src_dir` into the dotted module
/// path that imports would use. `src/tools/web_tools.ty` →
/// `"tools.web_tools"`; `src/pkg/__init__.ty` → `"pkg"` (the
/// `__init__` segment is implicit, matching Python's package model).
fn compute_module_path(src_dir: &std::path::Path, file: &std::path::Path) -> Option<String> {
    let rel = file.strip_prefix(src_dir).ok()?;
    let no_ext = rel.with_extension("");
    let mut parts: Vec<String> = no_ext
        .iter()
        .filter_map(|c| c.to_str().map(|s| s.to_owned()))
        .collect();
    if parts.last().map(String::as_str) == Some("__init__") {
        parts.pop();
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("."))
}

/// Parse + resolve `source` and return its top-level public symbols
/// suitable for the project index. Underscore-prefixed names and
/// `import`-bound re-exports are filtered, matching the from-import
/// completion path's notion of "what this module exports".
fn extract_top_level_publics(source: &str) -> Vec<(String, BindingKind)> {
    let prep = tyc_syntax::preprocess::preprocess(source);
    let raw_class_byte_starts =
        tyc_syntax::preprocess::line_byte_starts(&prep.python_source, &prep.raw_class_lines);
    let Some(resolved) = resolve_in_preprocessed(
        &prep.python_source,
        ResolveOptions {
            raw_class_byte_starts,
            lazy_import_remaps: Vec::new(),
            original_source: None,
        },
    ) else {
        return Vec::new();
    };
    let Some(module_scope) = resolved.scopes.first() else {
        return Vec::new();
    };
    module_scope
        .bindings
        .iter()
        .filter(|b| !b.name.starts_with('_'))
        .filter(|b| b.kind != BindingKind::Import)
        .map(|b| (b.name.clone(), b.kind))
        .collect()
}

/// Compute the (zero-width) insertion [`Range`] for an auto-import
/// statement in `raw_source`. Lands after the last top-level `import`
/// / `from … import …` statement; falls through to a position past
/// any leading shebang / module docstring when no imports exist yet.
///
/// Indented imports (e.g. `import foo` inside a function body) are
/// ignored — anchoring on those would let the auto-import drop a
/// top-level statement into the middle of a block, producing
/// syntactically broken code.
///
/// Doesn't try to merge into an existing `from <module> import …` for
/// the same module — that would need real lexer state to handle
/// parenthesised multi-line forms safely. The duplicate import that
/// results from picking auto-import twice for the same name is
/// already surfaced by `tyc check` as a `duplicate_binding` error, so
/// the user sees the redundancy immediately.
fn auto_import_insertion_range(raw_source: &str) -> Range {
    let lines: Vec<&str> = raw_source.lines().collect();
    let insert_line = scan_last_top_level_import(&lines)
        .unwrap_or_else(|| scan_past_shebang_and_docstring(&lines));
    let pos = Position {
        line: insert_line,
        character: 0,
    };
    Range {
        start: pos,
        end: pos,
    }
}

/// Build the `additionalTextEdits` payload for a single auto-import
/// suggestion. The expensive line-scan happens once per completion
/// request (in [`auto_import_insertion_range`]); this just stamps the
/// resulting `Range` with the per-symbol `from <module> import <name>`
/// text so the cost is O(symbols) instead of O(symbols × lines).
fn auto_import_text_edit_at(range: Range, module: &str, name: &str) -> TextEdit {
    TextEdit {
        range,
        new_text: format!("from {module} import {name}\n"),
    }
}

/// Return the line index *after* the last top-level `import` /
/// `from … import …` statement, or `None` when the file has no
/// top-level imports. Lines that begin with whitespace before the
/// keyword are nested inside another block and don't count.
fn scan_last_top_level_import(lines: &[&str]) -> Option<u32> {
    let mut last: Option<u32> = None;
    for (i, line) in lines.iter().enumerate() {
        if line.starts_with("import ") || line.starts_with("from ") {
            last = Some((i + 1) as u32);
        }
    }
    last
}

/// Skip a leading `#!` shebang and any module docstring, returning
/// the first line index that's safe to insert a top-level statement
/// at. Conservative: anything we can't classify cleanly stops the
/// scan and the insert lands above it.
fn scan_past_shebang_and_docstring(lines: &[&str]) -> u32 {
    let mut idx: usize = 0;
    if lines.first().is_some_and(|l| l.starts_with("#!")) {
        idx += 1;
    }
    // Skip blank lines / comments between shebang and docstring.
    while let Some(line) = lines.get(idx) {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            idx += 1;
        } else {
            break;
        }
    }
    // Module docstring: triple-quoted string literal at top level.
    // Handles both `"""..."""` and `'''...'''`, single-line and
    // multi-line, with an optional `r`, `b`, or `u` prefix.
    if let Some(line) = lines.get(idx) {
        let trimmed = line.trim_start();
        let stripped = trimmed
            .strip_prefix(|c: char| matches!(c, 'r' | 'R' | 'b' | 'B' | 'u' | 'U'))
            .unwrap_or(trimmed);
        let opener = if stripped.starts_with("\"\"\"") {
            Some("\"\"\"")
        } else if stripped.starts_with("'''") {
            Some("'''")
        } else {
            None
        };
        if let Some(q) = opener {
            // Single-line docstring (closer on the same line, after
            // the opener) — advance one line and we're done.
            let body = &stripped[q.len()..];
            if body.contains(q) {
                idx += 1;
            } else {
                // Multi-line: walk forward until the closer.
                idx += 1;
                while let Some(line) = lines.get(idx) {
                    idx += 1;
                    if line.contains(q) {
                        break;
                    }
                }
            }
        }
    }
    idx as u32
}

fn binding_kind_to_completion_kind(kind: BindingKind) -> CompletionItemKind {
    match kind {
        BindingKind::Function => CompletionItemKind::FUNCTION,
        BindingKind::Class => CompletionItemKind::CLASS,
        BindingKind::Parameter => CompletionItemKind::VARIABLE,
        BindingKind::Import => CompletionItemKind::MODULE,
        BindingKind::Loop => CompletionItemKind::VARIABLE,
        BindingKind::Value => CompletionItemKind::VARIABLE,
    }
}

/// Log-message level for the LSP backend. Maps the user-facing `--log-level`
/// flag onto the subset of severities the `client.log_message` channel
/// supports. `Info` is the default; `Error` suppresses all but errors.
#[derive(Debug, Clone, Copy, Default)]
pub enum LogLevel {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
}

impl LogLevel {
    /// Parse a `--log-level` argument. Falls back to `Info` for unknown
    /// values so a typo doesn't silently disable status messages.
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "error" => LogLevel::Error,
            "warn" | "warning" => LogLevel::Warn,
            "debug" | "trace" => LogLevel::Debug,
            _ => LogLevel::Info,
        }
    }
}

/// Spin up the LSP backend on stdin/stdout. Blocks until the editor sends
/// `exit`. Spawns its own tokio runtime so the caller can stay synchronous.
///
/// `log_level` controls the severity threshold for messages the backend
/// forwards to the editor via `client.log_message`. Messages below the
/// threshold are dropped.
/// Serve LSP on stdin/stdout until the client sends `exit` or hangs up.
/// Returns the process exit code: 0 after a `shutdown` request, 1 otherwise
/// (the spec's rule for `exit`; a client that vanishes without `shutdown` is
/// not a clean exit either).
pub fn run_stdio(log_level: LogLevel) -> i32 {
    // Match the CLI's deep-recursion headroom (see `tyc/src/main.rs`): the
    // recursive-descent parser and the AST/type walkers can recurse as deep
    // as the user nests brackets/expressions, which overflows the default
    // ~2 MiB tokio blocking-thread stack and aborts the whole language
    // server. `check_and_publish` runs the pipeline inside `spawn_blocking`,
    // and `thread_stack_size` applies to the blocking pool, so this gives the
    // check path the same 256 MiB stack the CLI reserves for its worker.
    const LSP_STACK_SIZE: usize = 256 * 1024 * 1024;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .thread_stack_size(LSP_STACK_SIZE)
        .build()
        .expect("failed to start tokio runtime for tyc-lsp");

    let shutdown_requested = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&shutdown_requested);
    runtime.block_on(async move {
        // The transport guard (W4-11) sits between stdio and the library:
        // stdin → guard → server, and server → relay → writer → stdout, with
        // the guard's error replies joining the writer's queue a whole frame
        // at a time.
        let (to_server, server_in) = tokio::io::duplex(1 << 16);
        let (server_out, from_server) = tokio::io::duplex(1 << 16);
        let (frames_tx, frames_rx) = tokio::sync::mpsc::unbounded_channel();
        let writer = tokio::spawn(transport::write_frames(tokio::io::stdout(), frames_rx));
        let guard = tokio::spawn(transport::guard_input(
            tokio::io::BufReader::new(tokio::io::stdin()),
            to_server,
            frames_tx.clone(),
        ));
        let relay = tokio::spawn(transport::relay_output(
            tokio::io::BufReader::new(from_server),
            frames_tx,
        ));

        let (service, socket) =
            LspService::new(move |client| Backend::new(client, log_level, flag));
        Server::new(server_in, server_out, socket)
            .serve(service)
            .await;

        // `serve` dropped its output end, so the relay drains and stops. The
        // guard may still be parked on a stdin read the client never closes.
        let _ = relay.await;
        guard.abort();
        let _ = guard.await;
        let _ = writer.await;
    });
    // Don't wait for a blocking stdin read that will never complete.
    runtime.shutdown_background();
    if shutdown_requested.load(std::sync::atomic::Ordering::SeqCst) {
        0
    } else {
        1
    }
}

/// Typhon-specific keywords that the LSP advertises in completion.  Kept
/// in one place so adding a new keyword (e.g. `gather`, `pure`) updates
/// completion uniformly.
const TYPHON_KEYWORDS: &[&str] = &[
    "let",
    "mut",
    "interface",
    "model",
    "impl",
    "extend",
    "unsafe",
    "comptime",
    "lazy",
    "gather",
    "go",
    "pure",
    "memo",
    // Raw-class modifier: `class! Foo(Base):` skips dataclass injection.
    "class!",
];

/// A short, hand-curated list of Python builtins surfaced in completion so
/// the LSP has something to offer even before any names are declared.  The
/// resolver already accepts these as in-scope (see `builtin_names()` in
/// `tyc-resolve`) so a completion that picks one is always valid.
const COMMON_BUILTINS: &[&str] = &[
    "print",
    "len",
    "range",
    "abs",
    "min",
    "max",
    "sum",
    "sorted",
    "list",
    "dict",
    "set",
    "tuple",
    "int",
    "str",
    "float",
    "bool",
    "bytes",
    "isinstance",
    "issubclass",
    "type",
    "enumerate",
    "zip",
    "map",
    "filter",
    "any",
    "all",
];

/// Build the list of completion items for a cursor in `preprocessed` text
/// at `position`.  Pure of LSP plumbing so it can be unit-tested.
///
/// Two modes:
///
/// 1. **Member access** — when the cursor sits just after a `.` (or
///    after `<identifier>.<prefix>`), [`extract_member_access_receiver`]
///    returns the dotted receiver. We resolve that receiver through the
///    scope chain; if it bottoms out at an `import` binding, the
///    imported module is queried via the optional venv-introspection
///    callback (production wiring) and, on failure, via the curated
///    [`stdlib_stubs`] table.
///    Type-driven completion for builtin-typed `let` bindings
///    (`let xs: list[int] = []; xs.<TAB>` → list methods) is not wired
///    yet; tracked as a follow-up.
/// 2. **Open completion** — the original behaviour: every binding
///    visible from the cursor's scope, every Typhon keyword, and a
///    small set of common Python builtins.
///
/// The LSP client is responsible for prefix-filtering the returned list,
/// so we always return the full menu rather than filtering ourselves.
pub fn compute_completion_items(
    resolved: &ResolvedModule,
    preprocessed: &str,
    position: Position,
) -> Vec<CompletionItem> {
    compute_completion_items_with_introspection(resolved, preprocessed, position, None)
}

/// Variant of [`compute_completion_items`] that accepts a venv-driven
/// introspection callback. When supplied, the callback is consulted
/// first for member-access completions; it receives the resolved
/// dotted module path (e.g. `"os.path"` after walking through
/// `ImportInfo`) and returns the introspected member list. A `None`
/// return signals "module not importable / no venv available" and we
/// fall back to the curated [`stdlib_stubs`] tables.
///
/// The production LSP backend passes a closure that delegates to
/// [`venv_introspect::IntrospectionCache`]; unit tests pass `None` to
/// exercise the curated-stub path deterministically.
pub fn compute_completion_items_with_introspection(
    resolved: &ResolvedModule,
    preprocessed: &str,
    position: Position,
    introspect: Option<&IntrospectFn<'_>>,
) -> Vec<CompletionItem> {
    let offset = position_to_byte(preprocessed, position);
    // Member-access path: detect `receiver.` (with optional partial member
    // name) immediately before the cursor and try to surface stub members.
    if let Some(receiver) = extract_member_access_receiver(preprocessed, offset) {
        if let Some(items) = member_completion_items(resolved, &receiver, offset, introspect) {
            return items;
        }
        // Receiver was an identifier but we couldn't resolve it to a
        // known module / builtin. Returning an empty list is intentional
        // here: emitting the open-completion menu after `.` would just
        // be noise (none of those names are valid members) and confuse
        // the editor's UX. The client falls back to its own filtering
        // on the next keystroke once more context is typed.
        return Vec::new();
    }
    // From-import path: cursor sits inside the import list of a
    // `from <module> import <cursor>` statement. Surface the module's
    // exported members so the user can pick from real names instead of
    // typing them blind. When neither venv introspection nor the
    // curated stubs know the module, return empty — keywords/builtins
    // would be misleading here, they aren't valid as imported names.
    if let Some(module) = extract_from_import_module(preprocessed, offset) {
        return module_member_items(&module, introspect).unwrap_or_default();
    }
    let scope_id = resolved.scope_at_offset(offset);
    let mut items: Vec<CompletionItem> = Vec::new();
    for b in resolved.visible_bindings(scope_id) {
        items.push(binding_to_completion(b));
    }
    for kw in TYPHON_KEYWORDS {
        items.push(simple_completion(
            kw,
            CompletionItemKind::KEYWORD,
            Some("Typhon keyword".to_owned()),
        ));
    }
    for name in COMMON_BUILTINS {
        items.push(simple_completion(
            name,
            CompletionItemKind::FUNCTION,
            Some("builtin".to_owned()),
        ));
    }
    items
}

/// Re-parse `preprocessed` after inserting a placeholder identifier
/// where the cursor sits, returning the patched text + a fresh
/// `ResolvedModule`. Used as a fallback when the cached resolution is
/// empty (typical mid-keystroke state: the source has a trailing `.`
/// and the parser refuses).
///
/// The patch is intentionally minimal: a single byte `X` is appended
/// after a trailing `.` before the cursor when one exists. That turns
/// `os.<cursor>` into `os.X<cursor>` which parses cleanly. We never
/// touch the cursor position — `compute_completion_items` reads from
/// the same offset, and the placeholder appears strictly after it, so
/// receiver extraction still sees `os` as the receiver.
///
/// Returns `None` when no useful fix-up exists (e.g. the cursor is not
/// after a `.`), letting the caller fall back to the empty resolution.
fn try_fixup_and_resolve(
    preprocessed: &str,
    position: Position,
) -> Option<(String, ResolvedModule)> {
    let offset = position_to_byte(preprocessed, position);
    // Cursor must sit immediately after `<id>.` (with possibly some
    // already-typed partial member chars between the dot and the cursor).
    let bytes = preprocessed.as_bytes();
    if offset > bytes.len() {
        return None;
    }
    // Walk left past any in-progress identifier chars.
    let mut i = offset;
    while i > 0 {
        let c = bytes[i - 1];
        if c.is_ascii_alphanumeric() || c == b'_' {
            i -= 1;
        } else {
            break;
        }
    }
    if i == 0 || bytes[i - 1] != b'.' {
        return None;
    }
    // Insert `X` (a stand-in identifier) at byte offset `offset` — i.e.
    // right where the cursor sits. Pushing it strictly *after* the
    // cursor matters: `extract_member_access_receiver` reads from the
    // cursor backwards, so the placeholder doesn't show up in the
    // receiver text.
    let mut patched = String::with_capacity(preprocessed.len() + 1);
    patched.push_str(&preprocessed[..offset]);
    patched.push('X');
    patched.push_str(&preprocessed[offset..]);
    // Re-run preprocess + parse + resolve on the patched source. If any
    // step still fails (broken source elsewhere in the file), bail.
    let prep = tyc_syntax::preprocess::preprocess(&patched);
    let parsed = tyc_syntax::parse_module(&prep.python_source).ok()?;
    let (resolved, _) = tyc_resolve::resolve_module(
        "<lsp-fixup>".to_owned(),
        &prep.python_source,
        parsed.syntax(),
    );
    Some((prep.python_source, resolved))
}

/// Scan backwards from `offset` looking for a `<dotted-name>.<partial>?`
/// pattern and return the dotted name. Returns `None` when the cursor is
/// not in a member-access context.
///
/// We're operating on raw text (not the AST) deliberately: completion
/// fires *while* the user is typing, so the surrounding source very
/// often does not parse. Skipping the AST keeps us robust against
/// in-flight syntax.
///
/// The receiver is allowed to be a multi-segment dotted name (`os.path`,
/// `pkg.sub.mod`) so completion works on submodules too. We don't try to
/// look inside parens, brackets, or string literals — those forms would
/// need real lexer state, and the failure mode (no completion menu) is
/// strictly less bad than guessing wrong.
pub fn extract_member_access_receiver(text: &str, offset: usize) -> Option<String> {
    let bytes = text.as_bytes();
    if offset > bytes.len() {
        return None;
    }
    // Skip any in-progress member name to the left of the cursor — chars
    // that could be part of an identifier. The cursor might sit anywhere
    // from immediately after `.` to several characters into the member
    // name (`os.path.jo|`), so we walk left over identifier characters
    // first and then expect to land on a `.`.
    let mut i = offset;
    while i > 0 {
        let c = bytes[i - 1];
        if c.is_ascii_alphanumeric() || c == b'_' {
            i -= 1;
        } else {
            break;
        }
    }
    if i == 0 {
        return None;
    }
    if bytes[i - 1] != b'.' {
        return None;
    }
    // Now walk left over the dotted receiver. Identifier chars plus `.`
    // are the only allowed glyphs; whitespace, parens, etc. terminate
    // the receiver.
    let end = i - 1; // index of the `.` immediately before the partial member
    let mut start = end;
    while start > 0 {
        let c = bytes[start - 1];
        if c.is_ascii_alphanumeric() || c == b'_' || c == b'.' {
            start -= 1;
        } else {
            break;
        }
    }
    // Trim any trailing `.` from the receiver (shouldn't happen — we
    // anchored on a `.` and `end` points at it — but be defensive). The
    // receiver text spans `[start, end)`.
    if start >= end {
        return None;
    }
    let receiver = &text[start..end];
    // Reject a receiver that's empty after stripping or that starts /
    // ends with `.` — those signal a syntactically incomplete chain
    // (`.foo`, `os..path`) and we can't meaningfully complete them.
    if receiver.is_empty() || receiver.starts_with('.') || receiver.ends_with('.') {
        return None;
    }
    Some(receiver.to_owned())
}

/// When the cursor sits on the *member* identifier of a `receiver.member`
/// attribute access (`f.Bar`, `pkg.util.Thing`), return
/// `(receiver, member)` where `receiver` is the dotted text left of the
/// final `.` and `member` is the identifier under the cursor.
///
/// Drives cross-file go-to-definition for bare-import aliases: clicking on
/// `Bar` in `f.Bar` (after `import foo as f`) has no resolver reference to
/// follow — the resolver doesn't record attribute names — so we recover the
/// `(alias, member)` pair textually and resolve the member in the alias's
/// module instead.  Returns `None` when the cursor isn't on the member of a
/// `receiver.member` form.
pub fn extract_member_access_at_offset(text: &str, offset: usize) -> Option<(String, String)> {
    let bytes = text.as_bytes();
    if offset > bytes.len() {
        return None;
    }
    // Expand left and right over identifier characters to cover the full
    // member name regardless of where in it the cursor sits.
    let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut member_start = offset;
    while member_start > 0 && is_ident(bytes[member_start - 1]) {
        member_start -= 1;
    }
    let mut member_end = offset;
    while member_end < bytes.len() && is_ident(bytes[member_end]) {
        member_end += 1;
    }
    if member_start == member_end {
        return None;
    }
    // The member must be immediately preceded by a `.`.
    if member_start == 0 || bytes[member_start - 1] != b'.' {
        return None;
    }
    let receiver = extract_member_access_receiver(text, member_start)?;
    let member = text[member_start..member_end].to_owned();
    // A leading identifier char would make this an in-progress chain rather
    // than a settled `receiver.member`; the receiver extractor already
    // rejects those, so reaching here means we have a clean pair.
    Some((receiver, member))
}

/// Detect that the cursor sits inside the import list of a
/// `from <module> import <cursor>` statement and return `<module>` —
/// the dotted module name whose exported members the editor should
/// surface as completions.
///
/// Returns `None` when the cursor isn't in such a position (regular
/// code, plain `import X`, or a `from X import …` that hasn't reached
/// the `import` keyword yet).
///
/// Like [`extract_member_access_receiver`], this operates on raw text
/// rather than the AST: completion fires while the user is typing and
/// the source very often doesn't parse, so an AST-based detector would
/// miss the most common case. We restrict ourselves to the same line
/// as the cursor for v1; parenthesised multi-line imports
/// (`from x import (\n    <cursor>\n)`) fall through and return `None`.
pub fn extract_from_import_module(text: &str, offset: usize) -> Option<String> {
    if offset > text.len() {
        return None;
    }
    let bytes = text.as_bytes();
    // Find the start of the current logical line.
    let mut line_start = offset;
    while line_start > 0 && bytes[line_start - 1] != b'\n' {
        line_start -= 1;
    }
    let prefix = &text[line_start..offset];
    let trimmed = prefix.trim_start();
    // Must literally start with "from " — we don't try to handle
    // `\timport-as-expression` or other oddities.
    let after_from = trimmed.strip_prefix("from ")?.trim_start();
    // Scan the dotted module name greedily.
    let mut module_end = 0;
    for (i, c) in after_from.char_indices() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '.' {
            module_end = i + c.len_utf8();
        } else {
            break;
        }
    }
    if module_end == 0 {
        return None;
    }
    let module = &after_from[..module_end];
    // Module mustn't start or end with `.` — `from .foo` is a relative
    // import we don't introspect, and `from foo.` is mid-typing the
    // module path (the user hasn't reached `import` yet).
    if module.starts_with('.') || module.ends_with('.') {
        return None;
    }
    // After the module there must be whitespace, then `import`, then
    // a separator (space, paren, or end of slice — the partial import
    // list starts here).
    let after_module = &after_from[module_end..];
    let after_ws = after_module.trim_start();
    if after_ws.len() == after_module.len() {
        // No whitespace between module and the next token → still
        // typing the module name.
        return None;
    }
    let rest = after_ws.strip_prefix("import")?;
    // The character following "import" determines whether we're in
    // the import list. We accept the cursor sitting *exactly* at
    // "import|" (empty `rest`) so completion fires as soon as the
    // user finishes typing the keyword.
    match rest.chars().next() {
        None => {}
        Some(c) if c.is_whitespace() || c == '(' => {}
        _ => return None,
    }
    // Guard against the cursor having walked off the end of the
    // import statement on the same line. `from os import path; x = `
    // or `from os import path  # comment ` both literally start with
    // `from … import …` but the cursor is no longer in the import
    // list — `;` ends the statement, `#` starts a comment.  Either
    // means open-code (or comment) completion is the right answer,
    // not module members.
    if rest.contains(';') || rest.contains('#') {
        return None;
    }
    Some(module.to_owned())
}

/// Signature for the per-completion-request introspection callback.
/// Defined as a type alias so the function/handler signatures don't
/// trip clippy's `type_complexity` lint and stay readable.
type IntrospectFn<'a> = dyn Fn(&str) -> Option<Vec<CompletionItem>> + 'a;

/// Resolve `receiver` against the scope visible at `offset` and return
/// the candidate dotted module paths to query for member completion.
/// Each path is tried in order; the first one that produces members
/// wins. Returns an empty `Vec` when no plausible interpretation
/// exists (unknown receiver, non-import binding, etc.).
///
/// Used both at completion time (to feed `member_completion_items`)
/// and at the async-handler boundary (to know which modules to
/// pre-introspect before entering the synchronous completion path).
///
/// Interpretations, in priority order:
///
/// 1. **Dotted module path** — `os.path`, `urllib.parse`: the receiver
///    text *is* the module path. Handles the common case where the
///    user typed the fully-qualified name without aliasing.
/// 2. **Imported alias** — `np` from `import numpy as np`: walk the
///    binding's `ImportInfo` back to the original module name. For
///    dotted receivers (`np.linalg.`), the alias resolves only the
///    head; the trailing segments are appended onto the
///    `ImportInfo.module` path.
fn candidate_module_paths(resolved: &ResolvedModule, receiver: &str, offset: usize) -> Vec<String> {
    let mut out: Vec<String> = vec![receiver.to_owned()];
    let (head, tail) = match receiver.split_once('.') {
        Some((h, t)) => (h, Some(t)),
        None => (receiver, None),
    };
    let scope_id = resolved.scope_at_offset(offset);
    let Some(binding) = resolved.lookup(scope_id, head).map(|(b, _)| b) else {
        return out;
    };
    if binding.kind != BindingKind::Import {
        return out;
    }
    let Some(info) = binding.import_info.as_ref() else {
        return out;
    };
    let module_path = match (info.member.as_deref(), tail) {
        // `import os` + receiver `os.path` → `"os.path"`.
        (None, Some(t)) => format!("{}.{}", info.module, t),
        // `import os` + receiver `os` → `"os"`.
        (None, None) => info.module.clone(),
        // `from os import path` + receiver `path` → `"os.path"`.
        (Some(m), None) => format!("{}.{}", info.module, m),
        // `from os import path` + receiver `path.foo` → `"os.path.foo"`.
        (Some(m), Some(t)) => format!("{}.{}.{}", info.module, m, t),
    };
    if !out.contains(&module_path) {
        out.push(module_path);
    }
    out
}

/// Resolve `receiver` against the scope visible at `offset` and, if it
/// bottoms out at a known import, return the matching stub members.
/// Calls [`candidate_module_paths`] to enumerate interpretations and
/// then delegates to [`module_member_items`] for the introspect/stub
/// lookup applied to each candidate.
fn member_completion_items(
    resolved: &ResolvedModule,
    receiver: &str,
    offset: usize,
    introspect: Option<&IntrospectFn<'_>>,
) -> Option<Vec<CompletionItem>> {
    candidate_module_paths(resolved, receiver, offset)
        .iter()
        .find_map(|module| module_member_items(module, introspect))
}

/// Look up the completion items for a single dotted module path:
/// ask the venv-driven introspection callback first, then fall back
/// to the curated [`stdlib_stubs`] table. Returns `None` when neither
/// source knows the module — letting the caller decide whether to
/// surface a fallback menu or stay quiet.
fn module_member_items(
    module: &str,
    introspect: Option<&IntrospectFn<'_>>,
) -> Option<Vec<CompletionItem>> {
    if let Some(cb) = introspect {
        if let Some(items) = cb(module) {
            return Some(items);
        }
    }
    stdlib_stubs::lookup(module).map(stub_members_to_completion)
}

/// Convert a venv-introspected [`venv_introspect::MemberInfo`] list
/// into LSP `CompletionItem`s, mapping the string `kind` to the LSP
/// enum and skipping any member whose name starts with `_` (the
/// introspect script already drops those, but the second filter
/// here makes the public contract self-contained).
pub(crate) fn introspected_members_to_completion(
    members: &[venv_introspect::MemberInfo],
) -> Vec<CompletionItem> {
    members
        .iter()
        .filter(|m| !m.name.starts_with('_'))
        .map(|m| CompletionItem {
            label: m.name.clone(),
            kind: Some(introspected_kind_to_lsp(&m.kind)),
            detail: m.signature.clone(),
            documentation: m.documentation.clone().map(Documentation::String),
            ..Default::default()
        })
        .collect()
}

/// Map the string kind the Python helper writes (`"function"`,
/// `"class"`, `"module"`, `"value"`) to a `CompletionItemKind` so the
/// editor renders the appropriate icon.
fn introspected_kind_to_lsp(kind: &str) -> CompletionItemKind {
    match kind {
        "class" => CompletionItemKind::CLASS,
        "module" => CompletionItemKind::MODULE,
        "function" => CompletionItemKind::FUNCTION,
        _ => CompletionItemKind::VALUE,
    }
}

/// Convert a slice of curated [`stdlib_stubs::StubMember`] entries into
/// LSP `CompletionItem`s, populating `detail` from the signature line
/// and `documentation` from the one-liner doc when present.
fn stub_members_to_completion(members: &[stdlib_stubs::StubMember]) -> Vec<CompletionItem> {
    members
        .iter()
        .map(|m| CompletionItem {
            label: m.name.to_owned(),
            kind: Some(m.kind),
            detail: m.signature.map(|s| s.to_owned()),
            documentation: m.documentation.map(|d| Documentation::String(d.to_owned())),
            ..Default::default()
        })
        .collect()
}

/// Build the list of code actions for `diagnostics` against `text`.
/// Pure of LSP plumbing so it can be unit-tested.
///
/// v1 surfaces a single action: a `tyc::unused_import` diagnostic gets
/// a "Remove unused import" quick-fix that deletes the offending line,
/// but **only when the line is a single, simple import statement**.
/// Lines that mix multiple imports (`import os, sys`), chain statements
/// with `;`, or otherwise carry content beyond the import are skipped:
/// deleting the whole line would lose the still-used parts.  A
/// follow-up can offer a surgical edit that removes just the dead
/// alias for the comma case.
pub fn compute_code_actions(
    uri: &Uri,
    text: &str,
    diagnostics: &[Diagnostic],
) -> Vec<CodeActionOrCommand> {
    let mut actions: Vec<CodeActionOrCommand> = Vec::new();
    for diag in diagnostics {
        if !diagnostic_code_matches(diag, "tyc::unused_import") {
            continue;
        }
        // The diagnostic's line is an offset into the *preprocessed* buffer,
        // and this edit is applied to the editor buffer — so any line-count
        // change above the import (an injected prelude import, a `gather:`
        // block, a `with`-chain) makes them disagree, and the quick-fix
        // cheerfully deleted a completely different line. Silently removing a
        // *used* import is about the worst thing a "safe" quick-fix can do.
        //
        // The diagnostic names the offending import, so require the line being
        // deleted to actually import that name. If it does not, look for the
        // one line in the file that does; if that is ambiguous or absent, emit
        // no action at all. The diagnostic still shows — the user just fixes it
        // by hand — which is the right failure direction for a destructive
        // edit.
        let Some(name) = unused_import_name(diag) else {
            continue;
        };
        let Some(line) = resolve_unused_import_line(text, diag.range.start.line, &name) else {
            continue;
        };
        let line_range = whole_line_range(text, line);
        let edit = TextEdit {
            range: line_range,
            new_text: String::new(),
        };
        let mut changes = std::collections::HashMap::new();
        changes.insert(uri.clone(), vec![edit]);
        actions.push(CodeActionOrCommand::CodeAction(CodeAction {
            title: "Remove unused import".to_string(),
            kind: Some(CodeActionKind::QUICKFIX),
            diagnostics: Some(vec![diag.clone()]),
            edit: Some(WorkspaceEdit {
                changes: Some(changes),
                document_changes: None,
                change_annotations: None,
            }),
            command: None,
            is_preferred: Some(true),
            disabled: None,
            data: None,
        }));
    }
    actions
}

/// The imported name a `tyc::unused_import` diagnostic refers to.
///
/// The message is `imported name '<name>' is never used`.
fn unused_import_name(diag: &Diagnostic) -> Option<String> {
    let msg = &diag.message;
    // Accept a backtick-quoted name too, so a future rewording of the
    // diagnostic cannot silently disable the quick-fix.
    let quote = msg.chars().find(|c| *c == '\'' || *c == '`')?;
    let start = msg.find(quote)? + quote.len_utf8();
    let end = msg[start..].find(quote)? + start;
    let name = &msg[start..end];
    if name.is_empty() {
        None
    } else {
        Some(name.to_owned())
    }
}

/// The line in `text` that a "Remove unused import" edit may delete.
///
/// Prefers `hinted` (the diagnostic's own line) when it really is a safe
/// single import binding `name`. Otherwise falls back to the unique line in
/// the file that is — and returns `None` when there is no such line or more
/// than one, so no edit is offered rather than a wrong one.
fn resolve_unused_import_line(text: &str, hinted: u32, name: &str) -> Option<u32> {
    let binds = |line: &str| is_safe_single_import_line(line) && import_line_binds(line, name);
    if binds(nth_line_content(text, hinted)) {
        return Some(hinted);
    }
    let mut found: Option<u32> = None;
    for (i, line) in text.lines().enumerate() {
        if binds(line) {
            if found.is_some() {
                return None; // ambiguous
            }
            found = Some(i as u32);
        }
    }
    found
}

/// True when `line` is an import statement that binds `name`.
///
/// Handles `import m`, `import m as n`, `import a.b` (binds `a`),
/// `from m import x` and `from m import x as y`.
fn import_line_binds(line: &str, name: &str) -> bool {
    let core = line.split_once('#').map(|(b, _)| b).unwrap_or(line).trim();
    let bound = if let Some(rest) = core.strip_prefix("from ") {
        match rest.split_once(" import ") {
            Some((_, after)) => after,
            None => return false,
        }
    } else if let Some(rest) = core.strip_prefix("import ") {
        rest
    } else {
        return false;
    };
    let bound = bound.trim();
    match bound.split_once(" as ") {
        // An `as` clause binds the alias.
        Some((_, alias)) => alias.trim() == name,
        // `import a.b.c` binds the root segment; `from m import x` binds `x`.
        None => bound.split('.').next().unwrap_or(bound).trim() == name,
    }
}

/// Extract the text content of `text`'s line `line` (0-indexed),
/// without the trailing newline. Returns `""` if the line is out of
/// range.
fn nth_line_content(text: &str, line: u32) -> &str {
    let mut current: u32 = 0;
    let mut start: usize = 0;
    let bytes = text.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if current == line {
            // Find end of this line.
            let end = bytes[i..]
                .iter()
                .position(|c| *c == b'\n')
                .map(|p| i + p)
                .unwrap_or(bytes.len());
            return &text[start..end];
        }
        if *b == b'\n' {
            current += 1;
            start = i + 1;
        }
    }
    if current == line {
        return &text[start..];
    }
    ""
}

/// True when `line` is exactly one simple import statement: `import X`,
/// `import X as Y`, or `from M import N` / `from M import N as A` with
/// no commas (which would indicate multiple imports), no semicolons
/// (which would chain a second statement), and no inline `#` comment
/// containing meaningful directives. The leading and trailing
/// whitespace is allowed; a trailing `#` line-comment is also tolerated
/// because dropping it with the import is harmless.
fn is_safe_single_import_line(line: &str) -> bool {
    // Strip a trailing line-comment first; we ignore it for the safety
    // check because it's documentation for the import that's about to
    // disappear anyway. Be careful not to split inside a string literal —
    // imports never contain string literals so a simple `#` search
    // suffices.
    let core = match line.split_once('#') {
        Some((before, _)) => before,
        None => line,
    };
    let trimmed = core.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains(';') {
        return false;
    }
    // `import a, b` and `from m import a, b` both signal multiple imports
    // and make the whole-line edit unsafe — only the unused name should
    // be removed in those cases, which the v1 quick-fix doesn't support.
    if trimmed.contains(',') {
        return false;
    }
    trimmed.starts_with("import ") || trimmed.starts_with("from ")
}

/// Convert a resolved binding to an LSP completion item.  The item kind
/// hints the editor's icon (function vs class vs variable); detail is a
/// short type-ish string the editor shows alongside the name.
fn binding_to_completion(binding: &tyc_resolve::Binding) -> CompletionItem {
    let kind = match binding.kind {
        BindingKind::Function => CompletionItemKind::FUNCTION,
        BindingKind::Class => CompletionItemKind::CLASS,
        BindingKind::Parameter => CompletionItemKind::VARIABLE,
        BindingKind::Import => CompletionItemKind::MODULE,
        BindingKind::Loop => CompletionItemKind::VARIABLE,
        BindingKind::Value => match binding.mutability {
            Mutability::Let => CompletionItemKind::CONSTANT,
            Mutability::Mut => CompletionItemKind::VARIABLE,
        },
    };
    let detail = match binding.kind {
        BindingKind::Function => Some("function".to_owned()),
        BindingKind::Class => Some("class".to_owned()),
        BindingKind::Parameter => Some("parameter".to_owned()),
        BindingKind::Import => Some("import".to_owned()),
        BindingKind::Loop => Some("loop binding".to_owned()),
        BindingKind::Value => Some(
            match binding.mutability {
                Mutability::Let => "let",
                Mutability::Mut => "mut",
            }
            .to_owned(),
        ),
    };
    CompletionItem {
        label: binding.name.clone(),
        kind: Some(kind),
        detail,
        ..Default::default()
    }
}

fn simple_completion(
    label: &str,
    kind: CompletionItemKind,
    detail: Option<String>,
) -> CompletionItem {
    CompletionItem {
        label: label.to_owned(),
        kind: Some(kind),
        detail,
        ..Default::default()
    }
}

/// Return the LSP `Range` covering the entirety of `line` (including its
/// terminating newline, so deleting the edit removes the whole line).
fn whole_line_range(text: &str, line: u32) -> Range {
    // Walk to the start of `line` and to the start of `line + 1` (or EOF).
    let mut byte = 0usize;
    let mut seen_lines: u32 = 0;
    let bytes = text.as_bytes();
    let mut start = None;
    while byte < bytes.len() {
        if seen_lines == line && start.is_none() {
            start = Some(byte);
        }
        if seen_lines == line + 1 {
            break;
        }
        if bytes[byte] == b'\n' {
            seen_lines += 1;
        }
        byte += 1;
    }
    if start.is_none() {
        // Line out of range — collapse to a zero-width edit at EOF so the
        // editor can still apply the action without erroring.
        return Range {
            start: byte_to_position(text, bytes.len()),
            end: byte_to_position(text, bytes.len()),
        };
    }
    Range {
        start: byte_to_position(text, start.unwrap()),
        end: byte_to_position(text, byte),
    }
}

/// True when the diagnostic carries a code matching `wanted` (e.g.
/// `tyc::unused_import`).  Used to gate code-action eligibility.
fn diagnostic_code_matches(diag: &Diagnostic, wanted: &str) -> bool {
    match &diag.code {
        Some(NumberOrString::String(s)) => s == wanted,
        _ => false,
    }
}

/// Render the human-friendly explanation for a failed venv
/// introspection so the hover popover surfaces actionable next steps
/// instead of silently omitting the body. Common cases:
///
/// - `NoPython` — no `.venv/bin/python` and no `python3` on `PATH`.
///   Suggest running `tyc sync` (creates the venv) or installing
///   Python.
/// - `ImportFailed` — the chosen interpreter ran but couldn't import
///   the module. Almost always means the package isn't installed in
///   *that* interpreter, even though it may be installed elsewhere.
/// - `Timeout` — exceeded the 10-second cap. Rare; usually points at
///   a misbehaving import-time side effect.
/// - `SpawnFailed` — `python` couldn't be launched at all.
///
/// Returns `None` when there's nothing actionable to surface (no
/// failure recorded — meaning introspection just hasn't been
/// attempted yet for this name).
fn render_introspection_failure(
    failure: &Option<venv_introspect::IntrospectionFailure>,
    python_bin: Option<&std::path::Path>,
    module: &str,
) -> Option<String> {
    let failure = failure.as_ref()?;
    let interp_hint = |p: &std::path::Path| format!("`{}`", p.display());
    let body = match failure {
        venv_introspect::IntrospectionFailure::NoPython => {
            "⚠️ no Python interpreter found — autocomplete is disabled. \
             Create a venv with `tyc sync` or install Python and ensure \
             `python3` is on your `PATH`."
                .to_owned()
        }
        venv_introspect::IntrospectionFailure::ImportFailed { python_bin } => format!(
            "⚠️ `{module}` is not importable in {bin}. \
             Install it with `tyc add {root}` (or `uv pip install {root}` \
             from your project root).",
            module = module,
            bin = interp_hint(python_bin),
            root = module.split('.').next().unwrap_or(module),
        ),
        venv_introspect::IntrospectionFailure::Timeout { python_bin } => format!(
            "⚠️ importing `{module}` in {bin} timed out after 10s — \
             the package may have an expensive import-time side effect. \
             Try `python -c 'import {module}'` directly to reproduce.",
            module = module,
            bin = interp_hint(python_bin),
        ),
        venv_introspect::IntrospectionFailure::SpawnFailed { python_bin } => format!(
            "⚠️ could not launch {bin} to introspect `{module}` — \
             check that the interpreter is executable.",
            bin = interp_hint(python_bin),
            module = module,
        ),
    };
    // `python_bin` arg is passed through but the per-variant data already
    // carries the path on the variants that need it; the outer arg is
    // available for future extensions (e.g. listing which interpreter
    // the cache fell back to).
    let _ = python_bin;
    Some(body)
}

/// Render the hover body for a resolved symbol.  Uses GitHub-flavoured
/// markdown so editors that interpret it (VS Code, JetBrains) format the
/// kind/mutability tags consistently.
fn render_hover(symbol: &SymbolAtOffset<'_>) -> String {
    let Some(def) = symbol.definition else {
        return format!("**{}** — unresolved reference", symbol.name);
    };
    let kind = match def.kind {
        BindingKind::Value => match def.mutability {
            Mutability::Let => "immutable binding",
            Mutability::Mut => "mutable binding",
        },
        BindingKind::Function => "function",
        BindingKind::Class => match def.class_kind {
            ClassKind::Plain => "class",
            ClassKind::Raw => "raw class (`class!`)",
        },
        BindingKind::Parameter => "parameter",
        BindingKind::Import => "import",
        BindingKind::Loop => "loop binding",
    };
    let suffix = if symbol.is_definition {
        " (declaration site)"
    } else {
        ""
    };
    format!("**{}** — *{}*{}", def.name, kind, suffix)
}

/// Render a Python docstring for inclusion in an LSP hover. Strips
/// the common leading-whitespace indent (PEP 257), trims surrounding
/// blank lines, and caps the result so a 500-line module-level
/// docstring doesn't blow up the hover popover. Markdown-renders
/// naturally because the LSP client treats the value as Markdown.
fn render_docstring(doc: &str) -> String {
    // Compute the minimum leading-whitespace indent across non-blank
    // lines (skipping the first line, which is conventionally on the
    // opening triple-quote and has zero leading indent regardless).
    let common_indent: usize = doc
        .lines()
        .skip(1)
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.chars().take_while(|c| *c == ' ' || *c == '\t').count())
        .min()
        .unwrap_or(0);
    let stripped: Vec<String> = doc
        .lines()
        .enumerate()
        .map(|(i, line)| {
            if i == 0 {
                line.trim_end().to_owned()
            } else if line.len() >= common_indent {
                line[common_indent..].trim_end().to_owned()
            } else {
                line.trim_end().to_owned()
            }
        })
        .collect();
    let trimmed: Vec<&str> = {
        let first = stripped.iter().position(|line| !line.is_empty());
        let last = stripped.iter().rposition(|line| !line.is_empty());
        // When there's no non-blank line, return the empty slice
        // (rather than the full all-blank one) — caller treats the
        // docstring as effectively absent.
        match (first, last) {
            (Some(start), Some(end)) => stripped[start..=end].iter().map(|s| s.as_str()).collect(),
            _ => Vec::new(),
        }
    };
    let formatted = format_docstring_sections(&trimmed);
    let formatted = clean_rst_inline(&formatted);
    // Cap the docstring so a multi-thousand-line module-level docstring
    // (numpy.array has one of these) doesn't flood the popover. 40
    // lines + a `…` continuation marker is enough for the use-case
    // (a quick "what does this do" preview).
    const MAX_LINES: usize = 40;
    let line_count = formatted.lines().count();
    if line_count <= MAX_LINES {
        formatted
    } else {
        let mut out: String = formatted
            .lines()
            .take(MAX_LINES)
            .collect::<Vec<_>>()
            .join("\n");
        out.push_str("\n\n*…(docstring truncated; run `help()` for full text)*");
        out
    }
}

/// Best-effort pass that converts the most common RST inline markup
/// to Markdown so the hover popover doesn't show raw reST. Targets:
///
/// - ``\`\`code\`\``` (RST double-backtick code) → ``\`code\``` (Markdown).
/// - `:class:\`Foo\``, `:func:\`bar\``, `:meth:\`baz\``, `:mod:\`mod\``,
///   `:obj:\`x\``, `:ref:\`label\``, `:exc:\`E\``, `:attr:\`a\``,
///   `:data:\`d\`` — Sphinx cross-reference roles. The role name is
///   stripped, leaving just the referenced symbol in backticks.
///
/// Deliberately conservative: anything that doesn't match exactly
/// passes through unchanged so we don't mangle plain prose that
/// happens to contain a colon or a backtick.
fn clean_rst_inline(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // ``\`\`code\`\``` → ``\`code\```
        //
        // But NOT triple-backtick Markdown code fences (``` ```python
        // … ``` ```): if we see three or more consecutive backticks,
        // skip past the whole fenced run untouched. Greedily eating
        // a `` `` `` pair out of a fence would collapse the fence
        // marker into malformed inline code and destroy the block.
        if bytes.get(i) == Some(&b'`') && bytes.get(i + 1) == Some(&b'`') {
            if bytes.get(i + 2) == Some(&b'`') {
                // Triple-backtick fence — copy the entire run of
                // consecutive backticks verbatim and continue.
                let run_end = bytes[i..]
                    .iter()
                    .position(|&b| b != b'`')
                    .map(|n| i + n)
                    .unwrap_or(bytes.len());
                out.push_str(&text[i..run_end]);
                i = run_end;
                continue;
            }
            if let Some(rel) = text[i + 2..].find("``") {
                let inner = &text[i + 2..i + 2 + rel];
                out.push('`');
                out.push_str(inner);
                out.push('`');
                i += 2 + rel + 2;
                continue;
            }
        }
        // `:role:\`target\``
        if bytes.get(i) == Some(&b':') {
            // Tolerant scan for `[a-z]+:` followed by a backticked
            // target. Anything else passes through.
            let role_end = text[i + 1..]
                .find(':')
                .map(|n| i + 1 + n)
                .filter(|&n| n - i - 1 > 0 && n - i - 1 < 16);
            if let Some(end) = role_end {
                let role = &text[i + 1..end];
                let after = end + 1;
                if role.chars().all(|c| c.is_ascii_alphabetic() || c == '_')
                    && bytes.get(after) == Some(&b'`')
                {
                    if let Some(rel) = text[after + 1..].find('`') {
                        let target = &text[after + 1..after + 1 + rel];
                        out.push('`');
                        out.push_str(target);
                        out.push('`');
                        i = after + 1 + rel + 1;
                        continue;
                    }
                }
            }
        }
        // Default: copy one UTF-8 character verbatim.
        let ch_len = text[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        out.push_str(&text[i..i + ch_len]);
        i += ch_len;
    }
    out
}

/// Detect and re-render structured sections of a Python docstring
/// (Google / NumPy / Sphinx flavour) as proper Markdown so the LSP
/// hover popover shows headings and parameter lists instead of a
/// wall of indented text.
///
/// Supported shapes:
///
/// - **Google.** `Args:` / `Arguments:` / `Returns:` / `Raises:` /
///   `Yields:` / `Examples:` / `Attributes:` / `Note:` / `Warning:`
///   followed by an indented block. Param lines (`name: desc` or
///   `name (type): desc`) become `- **name** — desc` bullets.
/// - **NumPy.** A header line followed by a row of `---` underlines.
///   Parameters use `name : type\n    desc`; we collapse to a
///   single bullet per name.
/// - **Sphinx / reST.** `:param NAME: desc` and `:returns: desc` /
///   `:raises Exc: desc` become bullets under synthesised headings.
///
/// Unknown / unrecognised content is preserved verbatim — falling
/// back to the upstream library's wording is always safer than
/// guessing structure.
fn format_docstring_sections(lines: &[&str]) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();
        // NumPy section: `Header\n------` shape (the underline must
        // be at least 3 dashes long). When the header maps to a
        // recognised section name (`Parameters`, `Returns`, …) the
        // canonical form is used so themes can target it. Unknown
        // headers fall back to the *original* text — better than
        // collapsing every section the author invented into a
        // single `**Section**` bucket.
        if i + 1 < lines.len() && is_numpy_underline(lines[i + 1]) && !trimmed.is_empty() {
            let title = canonical_section_title_opt(trimmed)
                .map(str::to_owned)
                .unwrap_or_else(|| trimmed.to_owned());
            out.push(format!("**{title}**"));
            out.push(String::new());
            i += 2;
            // Collect the body lines for this section until the next
            // header (NumPy underline detection) or end of doc.
            let body_start = i;
            while i < lines.len()
                && !(i + 1 < lines.len()
                    && is_numpy_underline(lines[i + 1])
                    && !lines[i].trim().is_empty())
            {
                i += 1;
            }
            render_param_block(&lines[body_start..i], &mut out);
            continue;
        }
        // Google-style header: a section name followed by `:` on a
        // line by itself.
        if let Some(title) = google_section_header(line) {
            out.push(format!("**{title}**"));
            out.push(String::new());
            i += 1;
            // The Google block is bounded by the next non-indented
            // line. Headers themselves are flush-left after the
            // PEP 257 strip; the block is one indent level deeper.
            let body_start = i;
            while i < lines.len()
                && (lines[i].starts_with(' ') || lines[i].starts_with('\t') || lines[i].is_empty())
            {
                i += 1;
            }
            render_param_block(&lines[body_start..i], &mut out);
            continue;
        }
        // Sphinx / reST `:param X: desc`. We collect runs into a
        // synthetic Parameters heading so the user gets a list.
        // Continuation lines (indented body under a `:param`) are
        // appended to the current bullet so multi-line parameter
        // descriptions survive the re-render — dropping them would
        // silently lose docstring content.
        if trimmed.starts_with(":param ") || trimmed.starts_with(":parameter ") {
            let block_start = i;
            while i < lines.len()
                && (lines[i].trim_start().starts_with(":param ")
                    || lines[i].trim_start().starts_with(":parameter ")
                    || (i > block_start && (lines[i].starts_with(' ') || lines[i].is_empty())))
            {
                i += 1;
            }
            out.push("**Parameters**".to_owned());
            out.push(String::new());
            let mut current_bullet: Option<String> = None;
            for sphinx_line in &lines[block_start..i] {
                let stripped = sphinx_line.trim_start();
                if let Some(bullet) = sphinx_param_to_bullet(stripped) {
                    if let Some(prev) = current_bullet.take() {
                        out.push(prev);
                    }
                    current_bullet = Some(bullet);
                } else if !stripped.is_empty() {
                    if let Some(b) = current_bullet.as_mut() {
                        b.push(' ');
                        b.push_str(stripped);
                    }
                }
            }
            if let Some(b) = current_bullet.take() {
                out.push(b);
            }
            continue;
        }
        // Sphinx `:raises Exc: desc` (and the singular `:raise`).
        // Collected like `:param` so a run of consecutive raises
        // directives produces a single **Raises** section.
        if trimmed.starts_with(":raises ")
            || trimmed.starts_with(":raise ")
            || trimmed.starts_with(":except ")
        {
            let block_start = i;
            while i < lines.len()
                && (lines[i].trim_start().starts_with(":raises ")
                    || lines[i].trim_start().starts_with(":raise ")
                    || lines[i].trim_start().starts_with(":except ")
                    || (i > block_start && (lines[i].starts_with(' ') || lines[i].is_empty())))
            {
                i += 1;
            }
            out.push("**Raises**".to_owned());
            out.push(String::new());
            let mut current_bullet: Option<String> = None;
            for sphinx_line in &lines[block_start..i] {
                let stripped = sphinx_line.trim_start();
                if let Some(bullet) = sphinx_raises_to_bullet(stripped) {
                    if let Some(prev) = current_bullet.take() {
                        out.push(prev);
                    }
                    current_bullet = Some(bullet);
                } else if !stripped.is_empty() {
                    if let Some(b) = current_bullet.as_mut() {
                        b.push(' ');
                        b.push_str(stripped);
                    }
                }
            }
            if let Some(b) = current_bullet.take() {
                out.push(b);
            }
            continue;
        }
        if trimmed.starts_with(":returns:") || trimmed.starts_with(":return:") {
            let desc = trimmed
                .trim_start_matches(":returns:")
                .trim_start_matches(":return:")
                .trim();
            out.push("**Returns**".to_owned());
            out.push(String::new());
            if !desc.is_empty() {
                out.push(desc.to_owned());
            }
            i += 1;
            continue;
        }
        // Fallback — preserve the line verbatim.
        out.push(line.to_owned());
        i += 1;
    }
    // Collapse runs of more than one blank line — the re-rendering
    // can leave empty entries where source had a single blank.
    let mut collapsed: Vec<String> = Vec::with_capacity(out.len());
    let mut prev_blank = false;
    for line in out {
        let is_blank = line.is_empty();
        if is_blank && prev_blank {
            continue;
        }
        prev_blank = is_blank;
        collapsed.push(line);
    }
    collapsed.join("\n")
}

/// `Args:` → `Args`. `args:` and `Args :` are also accepted (tolerant
/// to author typos). Returns `None` when the line isn't a Google-style
/// section header.
fn google_section_header(line: &str) -> Option<&'static str> {
    let trimmed = line.trim();
    let body = trimmed.strip_suffix(':')?;
    canonical_section_title_opt(body.trim())
}

/// NumPy underline: a line of only `-` / `=` / `~` characters, at
/// least 3 long. NumPy itself uses `-`; some authors use `=`.
fn is_numpy_underline(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.len() >= 3 && trimmed.chars().all(|c| c == '-' || c == '=' || c == '~')
}

/// Map a section name to its canonical capitalised form. Returns
/// `None` for unrecognised names.
fn canonical_section_title_opt(name: &str) -> Option<&'static str> {
    Some(match name.to_ascii_lowercase().as_str() {
        "args" | "arguments" | "params" | "parameters" => "Parameters",
        "returns" | "return" => "Returns",
        "yields" | "yield" => "Yields",
        "raises" | "raise" | "except" | "exceptions" => "Raises",
        "examples" | "example" => "Examples",
        "attributes" => "Attributes",
        "note" | "notes" => "Note",
        "warning" | "warnings" => "Warning",
        "see also" => "See Also",
        _ => return None,
    })
}

/// Render the contents of a parameter block (Google `Args:` body or
/// NumPy `Parameters` body) as Markdown bullets. Lines that don't
/// look like `name: description` are preserved verbatim so prose
/// inside a section doesn't get mangled.
fn render_param_block(body: &[&str], out: &mut Vec<String>) {
    // Detect the indent the block's first param line uses; subsequent
    // continuation lines that share or exceed that indent are folded
    // into the same bullet.
    let mut current_bullet: Option<String> = None;
    for line in body {
        if line.trim().is_empty() {
            if let Some(b) = current_bullet.take() {
                out.push(b);
            }
            continue;
        }
        let stripped = line.trim_start();
        // Detect `name: description` (Google) or `name : type` (NumPy).
        if let Some((name, rest)) = split_param_line(stripped) {
            if let Some(b) = current_bullet.take() {
                out.push(b);
            }
            let bullet = if rest.is_empty() {
                format!("- **{name}**")
            } else {
                format!("- **{name}** — {rest}")
            };
            current_bullet = Some(bullet);
        } else if current_bullet.is_some() {
            // Continuation of the previous bullet.
            if let Some(b) = current_bullet.as_mut() {
                b.push(' ');
                b.push_str(stripped);
            }
        } else {
            // Free prose inside the section.
            if let Some(b) = current_bullet.take() {
                out.push(b);
            }
            out.push(line.to_string());
        }
    }
    if let Some(b) = current_bullet.take() {
        out.push(b);
    }
}

/// Split `name: description` (Google) or `name (type): description`
/// or `name : type` (NumPy first line) into `(name, description)`.
/// Returns `None` when the line doesn't fit any of those shapes.
fn split_param_line(line: &str) -> Option<(String, String)> {
    let (head, tail) = line.split_once(':')?;
    let head = head.trim();
    // Names must look like Python identifiers (possibly with a
    // trailing `(type)` annotation, which we strip).
    let name = head.split_whitespace().next()?.trim();
    if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    Some((name.to_owned(), tail.trim().to_owned()))
}

/// `:param name: description` → `- **name** — description`.
fn sphinx_param_to_bullet(line: &str) -> Option<String> {
    let rest = line
        .strip_prefix(":param ")
        .or_else(|| line.strip_prefix(":parameter "))?;
    let (name, desc) = rest.split_once(':')?;
    Some(format!("- **{}** — {}", name.trim(), desc.trim()))
}

/// `:raises ValueError: description` → `- **ValueError** — description`.
/// Accepts the singular `:raise` and the obscure `:except` variants
/// the older docutils dialect used.
fn sphinx_raises_to_bullet(line: &str) -> Option<String> {
    let rest = line
        .strip_prefix(":raises ")
        .or_else(|| line.strip_prefix(":raise "))
        .or_else(|| line.strip_prefix(":except "))?;
    let (exc, desc) = rest.split_once(':')?;
    Some(format!("- **{}** — {}", exc.trim(), desc.trim()))
}

/// `inspect.signature(obj)` returns the pretty form `(arg1, arg2=…)`,
/// which the Python helper script prepends with `name`. When the name
/// has been stitched on for completion / hover purposes but we want
/// the parenthesised tail on its own (so the code-block reads as a
/// proper Python signature), peel off the leading identifier.
///
/// Defensive: if the signature doesn't start with the target name,
/// return it unchanged — the script may have returned an unfamiliar
/// shape for C extensions or stub-less builtins.
fn sig_tail<'a>(sig: &'a str, name: &str) -> &'a str {
    sig.strip_prefix(name).unwrap_or(sig)
}

/// Convert an LSP `Position` (line + UTF-16 column) to a byte offset.
/// Out-of-range positions clamp to the end of the document.
fn position_to_byte(source: &str, position: Position) -> usize {
    let mut current_line: u32 = 0;
    let mut current_column: u32 = 0;
    let mut byte: usize = 0;
    for ch in source.chars() {
        if current_line == position.line && current_column >= position.character {
            return byte;
        }
        if ch == '\n' {
            if current_line == position.line {
                // Position requested beyond this line's content; clamp here.
                return byte;
            }
            current_line += 1;
            current_column = 0;
        } else if current_line == position.line {
            current_column += ch.len_utf16() as u32;
        }
        byte += ch.len_utf8();
    }
    byte
}

/// Apply `changes` to `text` in order: a change without a range replaces the
/// whole buffer, a ranged one replaces that (UTF-16) range.
fn apply_content_changes(
    mut text: String,
    changes: Vec<tower_lsp_server::ls_types::TextDocumentContentChangeEvent>,
) -> String {
    for change in changes {
        match change.range {
            None => text = change.text,
            Some(range) => {
                let start = position_to_byte(&text, range.start);
                let end = position_to_byte(&text, range.end).max(start);
                text.replace_range(start..end, &change.text);
            }
        }
    }
    text
}

// ── helpers ───────────────────────────────────────────────────────────────────

/// Convert a Typhon diagnostic to an LSP `Diagnostic`. Returns `None` when
/// the diagnostic carries no positional label (e.g. an I/O error that is
/// not anchored to a specific source span — those go through the LSP log
/// channel instead, handled by the caller).
/// Map a non-error diagnostic's declared miette severity to the LSP
/// severity used for its editor squiggle. Advice (the `☞` badge in the
/// terminal — `gather_opportunity`, `mutable_default_param`, …) becomes a
/// faint `HINT`; an explicit `Warning` stays a yellow `WARNING`. Errors
/// never reach here — they're published with `ERROR` severity directly.
fn advisory_severity(diag: &TycError) -> DiagnosticSeverity {
    match miette::Diagnostic::severity(diag) {
        Some(miette::Severity::Advice) => DiagnosticSeverity::HINT,
        _ => DiagnosticSeverity::WARNING,
    }
}

fn tyc_error_to_lsp(
    err: &TycError,
    source: &str,
    severity: DiagnosticSeverity,
) -> Option<Diagnostic> {
    let label = first_label(err)?;
    let span = label.inner();
    let start = byte_to_position(source, span.offset());
    let end = byte_to_position(source, span.offset() + span.len());
    let message = err.to_string();
    let code = err.code().map(|c| NumberOrString::String(c.to_string()));
    Some(Diagnostic {
        range: Range { start, end },
        severity: Some(severity),
        code,
        code_description: None,
        source: Some("tyc".into()),
        message,
        related_information: None,
        tags: None,
        data: None,
    })
}

fn first_label(err: &TycError) -> Option<LabeledSpan> {
    err.labels()?.next()
}

/// Pick the text that a diagnostic's byte offsets are anchored to.
///
/// `validate_question_ops` errors carry offsets into the **original** Typhon
/// source. Every other diagnostic produced by `check_file` (parse, resolve,
/// type-check, unused-import, etc.) is anchored to the **preprocessed**
/// source because that's what the parser and resolver see after `let`/`mut`
/// stripping and sugar expansion. Selecting the correct reference text per
/// diagnostic variant keeps published LSP ranges aligned with the editor
/// buffer instead of drifting by a column or two after `val` is removed.
fn diagnostic_source<'a>(err: &TycError, original: &'a str, preprocessed: &'a str) -> &'a str {
    // A diagnostic already relocated onto the editor buffer
    // (`Diagnostics::remap_lines`, run by the shared check pipeline) carries
    // that text; so do the `?` / `lazy` validators, which run before any sugar
    // expansion. Everything else is anchored to the preprocessed buffer.
    if err.source_text() == Some(original) {
        return original;
    }
    match err {
        TycError::InvalidQuestionOp { .. } | TycError::LazyUsage { .. } => original,
        _ => preprocessed,
    }
}

/// Convert a byte offset in `source` to an LSP `Position` (line + UTF-16
/// column). Out-of-range offsets clamp to the end of the document.
///
/// LSP defaults to UTF-16 code units for column counts, so we sum
/// `char::len_utf16()` rather than byte length.
fn byte_to_position(source: &str, target: usize) -> Position {
    let mut line: u32 = 0;
    let mut column: u32 = 0;
    let mut byte: usize = 0;
    for ch in source.chars() {
        if byte >= target {
            break;
        }
        if ch == '\n' {
            line += 1;
            column = 0;
        } else {
            column += ch.len_utf16() as u32;
        }
        byte += ch.len_utf8();
    }
    Position {
        line,
        character: column,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh [`SourceWalk`] of `src`, for tests that build the registry
    /// directly.
    fn walk_of(src: &std::path::Path) -> SourceWalk {
        SourceWalk {
            taken: std::time::Instant::now(),
            dty: collect_files_with_ext(src, "dty"),
            ty: collect_files_with_ext(src, "ty"),
        }
    }

    #[test]
    fn advisory_severity_maps_advice_to_hint() {
        // `gather_opportunity` is declared `severity(Advice)` → faint HINT.
        let advice = TycError::gather_opportunity(2, "x.ty", "await a()\nawait b()\n", 0, 7);
        assert_eq!(advisory_severity(&advice), DiagnosticSeverity::HINT);
        // A `severity(Warning)` diagnostic stays a yellow WARNING.
        let warn = TycError::contains_secret_literal("API_KEY", "literal");
        assert_eq!(advisory_severity(&warn), DiagnosticSeverity::WARNING);
    }

    #[test]
    fn read_lint_options_defaults_without_config() {
        // No `typhon.toml` at the root → on-by-default advice.
        let tmp = tempfile::tempdir().unwrap();
        let opts = read_lint_options(tmp.path());
        assert!(opts.suggest_gather, "gather advice defaults on");
        assert!(
            !opts.allow_secret_comptime,
            "secret-literal lint defaults on"
        );
    }

    #[test]
    fn read_lint_options_reads_python_target() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(read_lint_options(tmp.path()).python_target, Some((3, 13)));
        std::fs::write(
            tmp.path().join("typhon.toml"),
            "[project]\nname = \"x\"\nsrc = \"src\"\n[python]\ntarget = \"3.15\"\n",
        )
        .unwrap();
        assert_eq!(read_lint_options(tmp.path()).python_target, Some((3, 15)));
    }

    #[test]
    fn read_lint_options_parses_strictness_knobs() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("typhon.toml"),
            "[project]\nname = \"x\"\nsrc = \"src\"\n\
             [strictness]\nsuggest-gather = false\nallow-secret-comptime = true\n",
        )
        .unwrap();
        let opts = read_lint_options(tmp.path());
        assert!(
            !opts.suggest_gather,
            "suggest-gather = false must be honoured"
        );
        assert!(
            opts.allow_secret_comptime,
            "allow-secret-comptime = true must be honoured"
        );
    }

    #[test]
    fn read_severity_overrides_defaults_without_config() {
        // No `typhon.toml` → every knob unset ("" = take the diagnostic's
        // default), matching the CLI's behaviour for a config-less check.
        let tmp = tempfile::tempdir().unwrap();
        let overrides = read_severity_overrides(tmp.path());
        assert!(overrides.unused_import.is_empty());
        assert!(overrides.nullable_use.is_empty());
        assert!(overrides.exhaustive_match.is_empty());
    }

    #[test]
    fn read_severity_overrides_ignores_values_the_cli_rejects() {
        // `tyc check` refuses to run with an unknown `[strictness]`
        // severity, so the editor must not quietly honour one — otherwise a
        // typo silences a check in the editor while CI still fails on it.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("typhon.toml"),
            "[project]\nname = \"x\"\nsrc = \"src\"\n\
             [strictness]\n\
             unused-import = \"eror\"\n\
             nullable-use = \"WARN\"\n\
             require-with = \"error\"\n",
        )
        .unwrap();
        let overrides = read_severity_overrides(tmp.path());
        assert!(
            overrides.unused_import.is_empty(),
            "a typo must fall back to the default, not be honoured"
        );
        assert!(
            overrides.nullable_use.is_empty(),
            "severity values are case-sensitive on the CLI, so they are here too"
        );
        assert_eq!(
            overrides.require_with, "error",
            "a valid value alongside an invalid one still applies"
        );
    }

    #[test]
    fn read_severity_overrides_parses_every_knob() {
        // The editor must honour the same `[strictness]` severity knobs as
        // `tyc check` — including `nullable-use`, which gates the
        // warn-emitted attribute-rooted form of `tyc::nullable_use`.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("typhon.toml"),
            "[project]\nname = \"x\"\nsrc = \"src\"\n\
             [strictness]\n\
             unused-import = \"off\"\n\
             methods-in-class-body = \"error\"\n\
             nullable-use = \"off\"\n\
             require-with = \"error\"\n\
             blocking-in-async = \"off\"\n\
             stub-check = \"warn\"\n\
             exhaustive-match = \"warn\"\n",
        )
        .unwrap();
        let overrides = read_severity_overrides(tmp.path());
        assert_eq!(overrides.unused_import, "off");
        assert_eq!(overrides.methods_in_class_body, "error");
        assert_eq!(overrides.nullable_use, "off");
        assert_eq!(overrides.require_with, "error");
        assert_eq!(overrides.blocking_in_async, "off");
        assert_eq!(overrides.stub_check, "warn");
        assert_eq!(overrides.exhaustive_match, "warn");
    }

    /// The config caches key on a content hash, not the mtime they used to
    /// use: two saves inside one filesystem timestamp tick share an mtime, and
    /// an editor that sends no watched-file notification would then serve the
    /// stale severities until the next write or a restart.
    #[test]
    fn config_fingerprint_changes_when_content_changes_within_one_mtime_tick() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("typhon.toml");
        let base = "[project]\nname = \"x\"\nsrc = \"src\"\n[strictness]\n";

        std::fs::write(&cfg, format!("{base}unused-import = \"off\"\n")).unwrap();
        let before = config_fingerprint(tmp.path());
        let mtime_before = std::fs::metadata(&cfg).unwrap().modified().unwrap();

        // Rewrite with different content, then force the mtime back to what it
        // was — the coarse-timestamp collision, made deterministic.
        std::fs::write(&cfg, format!("{base}unused-import = \"error\"\n")).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&cfg)
            .unwrap()
            .set_modified(mtime_before)
            .unwrap();
        assert_eq!(
            std::fs::metadata(&cfg).unwrap().modified().unwrap(),
            mtime_before,
            "the collision must actually be reproduced for this test to mean anything"
        );

        let after = config_fingerprint(tmp.path());
        assert!(before.is_some() && after.is_some());
        assert_ne!(
            before, after,
            "an mtime-keyed cache would miss this edit and keep the stale severities"
        );

        // And the parsed result really did change, so the miss matters.
        assert_eq!(read_severity_overrides(tmp.path()).unused_import, "error");
    }

    /// An unreadable config always misses rather than pinning a stale entry.
    #[test]
    fn config_fingerprint_is_none_when_the_config_is_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(config_fingerprint(tmp.path()), None);
    }

    // ── End-to-end LSP harness ──────────────────────────────────────────────
    //
    // Drives the real `Backend` over an in-memory duplex pair (no sockets, no
    // subprocess) so the `did_open` → `publishDiagnostics` path — editor
    // advisory lints and HINT severity mapping included — is covered by a
    // committed test, not just the unit pieces.

    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

    /// Source with two independent awaited calls → one gather opportunity.
    const GATHER_SRC: &str = "async def load(users, posts, uid):\n    \
        a = await users.get(uid)\n    \
        b = await posts.get(uid)\n    \
        return (a, b)\n";

    /// Spin up the real server over an in-memory pipe; return the client-side
    /// (writer, reader) duplex halves.
    fn spawn_backend() -> (DuplexStream, DuplexStream) {
        let (service, socket) = LspService::new(|client| {
            Backend::new(
                client,
                LogLevel::Error,
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            )
        });
        let (to_server, server_in) = tokio::io::duplex(64 * 1024);
        let (server_out, from_server) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            Server::new(server_in, server_out, socket)
                .serve(service)
                .await
        });
        (to_server, from_server)
    }

    async fn send(w: &mut DuplexStream, v: serde_json::Value) {
        let body = serde_json::to_vec(&v).unwrap();
        w.write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
            .await
            .unwrap();
        w.write_all(&body).await.unwrap();
        w.flush().await.unwrap();
    }

    /// Read one framed JSON-RPC message.
    async fn recv(r: &mut DuplexStream) -> serde_json::Value {
        let mut header = Vec::new();
        let mut byte = [0u8; 1];
        while !header.ends_with(b"\r\n\r\n") {
            r.read_exact(&mut byte).await.unwrap();
            header.push(byte[0]);
        }
        let header = String::from_utf8(header).unwrap();
        let len: usize = header
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|n| n.trim().to_owned())
            })
            .expect("Content-Length header")
            .parse()
            .unwrap();
        let mut body = vec![0u8; len];
        r.read_exact(&mut body).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    /// `initialize` (optionally rooted at `root_uri`) + `initialized`.
    async fn handshake(to: &mut DuplexStream, from: &mut DuplexStream, root_uri: Option<&str>) {
        let params = match root_uri {
            Some(u) => serde_json::json!({ "capabilities": {}, "rootUri": u }),
            None => serde_json::json!({ "capabilities": {} }),
        };
        send(
            to,
            serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":params}),
        )
        .await;
        loop {
            // Drain until the initialize response.
            if recv(from).await.get("id").and_then(|i| i.as_i64()) == Some(1) {
                break;
            }
        }
        send(
            to,
            serde_json::json!({"jsonrpc":"2.0","method":"initialized","params":{}}),
        )
        .await;
    }

    async fn did_open(to: &mut DuplexStream, uri: &str, text: &str) {
        send(
            to,
            serde_json::json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{
                "textDocument":{"uri":uri,"languageId":"typhon","version":1,"text":text}}}),
        )
        .await;
    }

    /// Read messages until the next `publishDiagnostics` for `uri`; return its
    /// `diagnostics` array.
    async fn next_diagnostics(r: &mut DuplexStream, uri: &str) -> Vec<serde_json::Value> {
        loop {
            let msg = recv(r).await;
            if msg.get("method").and_then(|m| m.as_str()) == Some("textDocument/publishDiagnostics")
                && msg["params"]["uri"].as_str() == Some(uri)
            {
                return msg["params"]["diagnostics"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
            }
        }
    }

    fn gather_hint(diags: &[serde_json::Value]) -> Option<&serde_json::Value> {
        diags.iter().find(|d| {
            d["code"]
                .as_str()
                .is_some_and(|c| c.contains("gather_opportunity"))
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lsp_publishes_gather_hint_on_did_open() {
        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, None).await;
        let uri = "file:///tmp/tyc_lsp_gather_e2e/main.ty";
        did_open(&mut to, uri, GATHER_SRC).await;

        let diag = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                if let Some(d) = gather_hint(&next_diagnostics(&mut from, uri).await) {
                    return d.clone();
                }
            }
        })
        .await
        .expect("timed out waiting for a gather_opportunity diagnostic");

        assert_eq!(
            diag["severity"].as_i64(),
            Some(4),
            "gather advice must publish as HINT (severity 4); got {diag}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lsp_watcher_refreshes_after_typhon_toml_change() {
        // Project with the nudge OFF.
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let toml_path = tmp.path().join("typhon.toml");
        std::fs::write(
            &toml_path,
            "[project]\nname=\"x\"\nsrc=\"src\"\n[strictness]\nsuggest-gather = false\n",
        )
        .unwrap();
        std::fs::write(src_dir.join("main.ty"), GATHER_SRC).unwrap();

        let file_uri = format!("file://{}", src_dir.join("main.ty").display());
        let toml_uri = format!("file://{}", toml_path.display());
        let root_uri = format!("file://{}", tmp.path().display());

        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, Some(&root_uri)).await;

        // suggest-gather = false → the open file gets no gather hint.
        did_open(&mut to, &file_uri, GATHER_SRC).await;
        let first = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            next_diagnostics(&mut from, &file_uri),
        )
        .await
        .expect("timed out on the initial didOpen diagnostics");
        assert!(
            gather_hint(&first).is_none(),
            "suggest-gather = false must suppress the editor hint; got {first:?}"
        );

        // Flip the knob on and fire the watched-file notification.
        std::fs::write(
            &toml_path,
            "[project]\nname=\"x\"\nsrc=\"src\"\n[strictness]\nsuggest-gather = true\n",
        )
        .unwrap();
        send(
            &mut to,
            serde_json::json!({"jsonrpc":"2.0","method":"workspace/didChangeWatchedFiles","params":{
                "changes":[{"uri":toml_uri,"type":2}]}}),
        )
        .await;

        // The watcher invalidates the cached knobs and re-checks open docs →
        // the hint now appears without the user touching `main.ty`.
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                if gather_hint(&next_diagnostics(&mut from, &file_uri).await).is_some() {
                    return;
                }
            }
        })
        .await
        .expect("watcher must re-publish the hint after the typhon.toml change");
    }

    #[test]
    fn byte_to_position_ascii() {
        let src = "abc\ndef\nghij";
        // Beginning.
        assert_eq!(
            byte_to_position(src, 0),
            Position {
                line: 0,
                character: 0
            }
        );
        // Middle of first line.
        assert_eq!(
            byte_to_position(src, 2),
            Position {
                line: 0,
                character: 2
            }
        );
        // Start of second line (after first `\n`).
        assert_eq!(
            byte_to_position(src, 4),
            Position {
                line: 1,
                character: 0
            }
        );
        // Inside third line.
        assert_eq!(
            byte_to_position(src, 9),
            Position {
                line: 2,
                character: 1
            }
        );
    }

    #[test]
    fn byte_to_position_handles_multibyte() {
        // 'é' is 2 bytes in UTF-8 but 1 code unit in UTF-16.
        let src = "café\n";
        // Position of '\n' (byte 5) is column 4 (one UTF-16 unit per char).
        assert_eq!(
            byte_to_position(src, 5),
            Position {
                line: 0,
                character: 4
            }
        );
    }

    #[test]
    fn log_level_parses_common_spellings() {
        assert!(matches!(LogLevel::parse("error"), LogLevel::Error));
        assert!(matches!(LogLevel::parse("ERROR"), LogLevel::Error));
        assert!(matches!(LogLevel::parse("warn"), LogLevel::Warn));
        assert!(matches!(LogLevel::parse("warning"), LogLevel::Warn));
        assert!(matches!(LogLevel::parse("info"), LogLevel::Info));
        assert!(matches!(LogLevel::parse("debug"), LogLevel::Debug));
        assert!(matches!(LogLevel::parse("trace"), LogLevel::Debug));
        // Unknown values fall back to Info rather than dropping all logs,
        // so a typo doesn't silently mute the channel.
        assert!(matches!(LogLevel::parse("bogus"), LogLevel::Info));
    }

    #[test]
    fn byte_to_position_clamps_to_end() {
        let src = "x = 1";
        assert_eq!(
            byte_to_position(src, 100),
            Position {
                line: 0,
                character: 5
            }
        );
    }

    #[test]
    fn position_to_byte_round_trips_ascii() {
        let src = "abc\ndef\nghij";
        // Round-trip the same set of offsets used by byte_to_position_ascii.
        for offset in [0usize, 2, 4, 9] {
            let pos = byte_to_position(src, offset);
            assert_eq!(position_to_byte(src, pos), offset);
        }
    }

    #[test]
    fn position_to_byte_handles_multibyte() {
        // `café\n` occupies bytes 0..6 ('é' is 2 bytes), `x` starts at byte 6.
        // Column 0 on line 1 therefore maps to byte 6.
        let src = "café\nx";
        let pos = Position {
            line: 1,
            character: 0,
        };
        assert_eq!(position_to_byte(src, pos), 6);
    }

    #[test]
    fn render_docstring_strips_pep257_indent() {
        // Python docstring with the typical 4-space indent on
        // continuation lines. Renderer must strip the common indent
        // before delegating to the section formatter. Without the
        // PEP 257 pass, every body line would still be indented and
        // the `Args:` header detection would miss the section.
        let doc = "Build a new Agent.\n\n    Args:\n        name: human-readable label.\n        client: the LLM client to call.\n    ";
        let out = render_docstring(doc);
        // First line preserved as the docstring intro.
        assert!(out.starts_with("Build a new Agent."), "intro: {out}");
        // PEP 257 indent stripped: the section formatter would only
        // match `Args:` flush-left, which it does in this output.
        assert!(out.contains("**Parameters**"), "section header: {out}");
        assert!(
            out.contains("- **name** — human-readable label."),
            "name bullet: {out}"
        );
    }

    #[test]
    fn render_docstring_truncates_at_40_lines() {
        // A pathological multi-thousand-line docstring (numpy.array
        // ships one of these) must not flood the hover popover.
        let mut doc = String::new();
        for i in 0..200 {
            doc.push_str(&format!("line {i}\n"));
        }
        let out = render_docstring(&doc);
        assert!(out.contains("line 0"), "first line preserved");
        assert!(out.contains("line 39"), "last kept line preserved");
        assert!(!out.contains("line 40"), "first dropped line absent");
        assert!(
            out.contains("docstring truncated"),
            "truncation marker present: {out}"
        );
    }

    #[test]
    fn render_docstring_handles_first_line_only() {
        let out = render_docstring("Add two numbers.");
        assert_eq!(out, "Add two numbers.");
    }

    #[test]
    fn render_docstring_formats_google_style_args() {
        // Google-style `Args:` block — the most common shape in
        // modern Python. The renderer must produce a bold section
        // header and bullet each parameter so the hover popover
        // reads as structured text.
        let doc = "Build a new Agent.\n\n    Args:\n        name: human-readable label.\n        client: the LLM client to call.\n        tools: list of tool callables.\n\n    Returns:\n        A configured Agent instance.\n";
        let out = render_docstring(doc);
        assert!(out.contains("**Parameters**"), "Args header: {out}");
        assert!(
            out.contains("- **name** — human-readable label."),
            "name bullet: {out}"
        );
        assert!(
            out.contains("- **client** — the LLM client to call."),
            "client bullet: {out}"
        );
        assert!(out.contains("**Returns**"), "Returns header: {out}");
    }

    #[test]
    fn render_docstring_formats_numpy_style_parameters() {
        // NumPy's `Parameters\n----------` underline shape.
        let doc = "Compute the dot product.\n\nParameters\n----------\na : ndarray\n    First operand.\nb : ndarray\n    Second operand.\n\nReturns\n-------\nfloat\n    The scalar dot product.\n";
        let out = render_docstring(doc);
        assert!(out.contains("**Parameters**"));
        assert!(out.contains("- **a**"), "a bullet: {out}");
        assert!(out.contains("- **b**"), "b bullet: {out}");
        assert!(out.contains("**Returns**"));
    }

    #[test]
    fn render_docstring_formats_sphinx_param_directives() {
        // Sphinx / reST `:param name: desc` directives.
        let doc = "Connect to the server.\n\n:param host: hostname to dial.\n:param port: TCP port.\n:returns: a Connection.\n";
        let out = render_docstring(doc);
        assert!(out.contains("**Parameters**"));
        assert!(out.contains("- **host** — hostname to dial."));
        assert!(out.contains("- **port** — TCP port."));
        assert!(out.contains("**Returns**"));
        assert!(out.contains("a Connection."));
    }

    #[test]
    fn render_docstring_preserves_unrecognised_sections() {
        // Free prose without any section headers passes through
        // unchanged — better to be conservative than to mangle.
        let doc = "Simple one-liner with no structure.";
        let out = render_docstring(doc);
        assert_eq!(out, "Simple one-liner with no structure.");
    }

    #[test]
    fn render_docstring_formats_sphinx_raises_directive() {
        // `:raises Exc: desc` was advertised in the PR but the
        // original implementation had no handler — the directive
        // would have fallen through verbatim. Regression: collect
        // a run of `:raises` lines under a synthesised **Raises**
        // heading with bullets.
        let doc = "Connect.\n\n:raises ConnectionError: dial failed.\n:raises TimeoutError: server didn't respond.\n";
        let out = render_docstring(doc);
        assert!(out.contains("**Raises**"), "header: {out}");
        assert!(
            out.contains("- **ConnectionError** — dial failed."),
            "first bullet: {out}"
        );
        assert!(
            out.contains("- **TimeoutError** — server didn't respond."),
            "second bullet: {out}"
        );
    }

    #[test]
    fn render_docstring_folds_sphinx_param_continuations() {
        // Multi-line `:param` descriptions used to get dropped:
        // the block collector grabbed the continuation lines but
        // the renderer only emitted bullets for `:param` directives.
        // Continuation text now folds into the prior bullet so no
        // docstring content is lost.
        let doc = "Open.\n\n:param host: hostname to dial,\n    accepts IPv4 and IPv6 addresses.\n:param port: TCP port.\n";
        let out = render_docstring(doc);
        let host_bullet = out
            .lines()
            .find(|l| l.starts_with("- **host**"))
            .expect("host bullet present");
        assert!(
            host_bullet.contains("accepts IPv4 and IPv6 addresses."),
            "continuation folded in: {host_bullet}"
        );
    }

    #[test]
    fn render_docstring_preserves_unknown_numpy_header_text() {
        // NumPy underlines can sit under any header the author
        // wrote. When the title doesn't match one of the curated
        // sections (`Parameters`, `Returns`, …) the original text
        // is preserved instead of being collapsed to a generic
        // **Section** stub.
        let doc = "Compute.\n\nGotchas\n-------\nWatch out for division by zero.\n";
        let out = render_docstring(doc);
        assert!(
            out.contains("**Gotchas**"),
            "original header preserved: {out}"
        );
        assert!(!out.contains("**Section**"), "no Section stub: {out}");
        assert!(out.contains("Watch out for division by zero."));
    }

    #[test]
    fn render_docstring_preserves_markdown_code_fences() {
        // ` ```python … ``` ` is a Markdown code fence and must
        // pass through the RST inline cleanup intact. The earlier
        // pass searched for the next `` `` `` globally, which would
        // eat the fence opener and collapse the block into
        // malformed inline backticks.
        let doc = "Build it.\n\n```python\nfoo()\n```\n";
        let out = render_docstring(doc);
        assert!(out.contains("```python"), "fence opener preserved: {out}");
        assert!(
            out.trim_end().ends_with("```"),
            "fence closer preserved: {out:?}"
        );
        assert!(out.contains("foo()"), "fenced body preserved: {out}");
    }

    #[test]
    fn render_docstring_cleans_rst_double_backtick_code() {
        // RST uses ``\`\`code\`\``` for inline code; Markdown wants
        // a single backtick. The hover popover was showing the
        // double backticks literally instead of rendering as code.
        let doc = "Returns ``True`` when the input is non-empty.";
        let out = render_docstring(doc);
        assert!(!out.contains("``True``"), "doubles stripped: {out}");
        assert!(out.contains("`True`"), "single backticks left: {out}");
    }

    #[test]
    fn render_docstring_cleans_sphinx_role_directives() {
        // `:class:\`Foo\`` is a Sphinx cross-reference. The role name
        // should drop, leaving just the backticked symbol so the
        // popover doesn't surface raw reST role syntax.
        let doc = "Construct a :class:`Agent` configured with a :func:`make_client` factory.";
        let out = render_docstring(doc);
        assert!(out.contains("`Agent`"), "class ref kept: {out}");
        assert!(out.contains("`make_client`"), "func ref kept: {out}");
        assert!(!out.contains(":class:"), "role stripped: {out}");
        assert!(!out.contains(":func:"), "role stripped: {out}");
    }

    #[test]
    fn render_docstring_handles_examples_section() {
        let doc = "Do the thing.\n\n    Examples:\n        >>> do_the_thing()\n        42\n";
        let out = render_docstring(doc);
        assert!(out.contains("**Examples**"), "header: {out}");
        assert!(out.contains(">>> do_the_thing()"), "code line: {out}");
    }

    #[test]
    fn render_docstring_empty_input_is_empty() {
        // The Python script returns `None` for empty docstrings, but
        // the helper has to be defensive against an explicit empty
        // string sneaking through (e.g. `__doc__ = ""`).
        assert_eq!(render_docstring(""), "");
        assert_eq!(render_docstring("   \n  \n  "), "");
    }

    #[test]
    fn sig_tail_strips_leading_name() {
        // `inspect.signature(Cls)` returns `(arg1, arg2=…)`; the
        // Python script prefixes the class name so completions read
        // as a full signature. For the code-block in hover we want
        // the parenthesised tail alone.
        assert_eq!(
            sig_tail("Agent(*, name, client)", "Agent"),
            "(*, name, client)"
        );
    }

    #[test]
    fn sig_tail_passes_through_unknown_shape() {
        // C extensions with unusual signature pretty-printing
        // shouldn't be mangled by the prefix strip.
        assert_eq!(sig_tail("[built-in]", "Agent"), "[built-in]");
    }

    #[test]
    fn render_hover_describes_val_binding() {
        use tyc_resolve::{Binding, BindingKind, ClassKind, Mutability};
        let binding = Binding {
            name: "x".to_owned(),
            kind: BindingKind::Value,
            mutability: Mutability::Let,
            span: (4, 5),
            import_info: None,
            class_kind: ClassKind::Plain,
        };
        let symbol = SymbolAtOffset {
            name: "x".to_owned(),
            span: (4, 5),
            definition: Some(&binding),
            is_definition: true,
        };
        let body = render_hover(&symbol);
        assert!(body.contains("immutable"), "got: {body}");
        assert!(body.contains("declaration site"), "got: {body}");
    }

    #[test]
    fn render_hover_describes_function() {
        use tyc_resolve::{Binding, BindingKind, ClassKind, Mutability};
        let binding = Binding {
            name: "main".to_owned(),
            kind: BindingKind::Function,
            mutability: Mutability::Mut,
            span: (4, 8),
            import_info: None,
            class_kind: ClassKind::Plain,
        };
        let symbol = SymbolAtOffset {
            name: "main".to_owned(),
            span: (10, 14),
            definition: Some(&binding),
            is_definition: false,
        };
        let body = render_hover(&symbol);
        assert!(body.contains("function"), "got: {body}");
        assert!(!body.contains("declaration site"), "got: {body}");
    }

    #[test]
    fn render_hover_distinguishes_raw_class() {
        use tyc_resolve::{Binding, BindingKind, ClassKind, Mutability};
        let raw = Binding {
            name: "MyModel".to_owned(),
            kind: BindingKind::Class,
            mutability: Mutability::Mut,
            span: (0, 7),
            import_info: None,
            class_kind: ClassKind::Raw,
        };
        let plain = Binding {
            name: "User".to_owned(),
            kind: BindingKind::Class,
            mutability: Mutability::Mut,
            span: (0, 4),
            import_info: None,
            class_kind: ClassKind::Plain,
        };
        let raw_sym = SymbolAtOffset {
            name: raw.name.clone(),
            span: raw.span,
            definition: Some(&raw),
            is_definition: true,
        };
        let plain_sym = SymbolAtOffset {
            name: plain.name.clone(),
            span: plain.span,
            definition: Some(&plain),
            is_definition: true,
        };
        let raw_body = render_hover(&raw_sym);
        let plain_body = render_hover(&plain_sym);
        assert!(raw_body.contains("raw class"), "got: {raw_body}");
        assert!(raw_body.contains("class!"), "got: {raw_body}");
        assert!(!plain_body.contains("raw class"), "got: {plain_body}");
    }

    // ── cross-file import resolution ─────────────────────────────────────

    #[test]
    fn canonical_relative_module_resolves_against_the_importing_package() {
        use std::path::Path;
        let src = Path::new("/proj/src");
        let sub = Path::new("/proj/src/pkg/sub.ty");
        let init = Path::new("/proj/src/pkg/__init__.ty");
        assert_eq!(
            canonical_relative_module(sub, src, "kinds", 1).as_deref(),
            Some("pkg.kinds")
        );
        assert_eq!(
            canonical_relative_module(init, src, "kinds", 1).as_deref(),
            Some("pkg.kinds")
        );
        assert_eq!(
            canonical_relative_module(sub, src, "top", 2).as_deref(),
            Some("top")
        );
        assert_eq!(
            canonical_relative_module(sub, src, "", 1).as_deref(),
            Some("pkg")
        );
        assert_eq!(
            canonical_relative_module(sub, src, "a.b", 1).as_deref(),
            Some("pkg.a.b")
        );
        // Climbing out of the source tree names nothing.
        assert_eq!(canonical_relative_module(sub, src, "x", 3), None);
    }

    #[test]
    fn resolve_module_to_file_prefers_direct_module_over_package() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join("pkg")).unwrap();
        std::fs::write(src.join("util.ty"), "let x: int = 1\n").unwrap();
        std::fs::write(src.join("pkg").join("__init__.ty"), "let y: int = 2\n").unwrap();

        let direct = resolve_module_to_file(&src, "util").expect("util.ty must resolve");
        assert_eq!(direct.file_name().unwrap(), "util.ty");

        let pkg = resolve_module_to_file(&src, "pkg").expect("pkg/__init__.ty must resolve");
        assert_eq!(pkg.file_name().unwrap(), "__init__.ty");
        assert!(pkg.parent().unwrap().ends_with("pkg"));
    }

    #[test]
    fn project_module_members_surfaces_public_top_level_bindings() {
        // src/utils.ty exposes `helper` (def), `MAX` (let), `_private`
        // (def), and re-exports `path` from `os`. The completion menu
        // for `from utils import <cursor>` should include `helper` and
        // `MAX` only — underscore-prefixed names and import re-exports
        // shouldn't surface.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("utils.ty"),
            "import os\n\
             from os import path\n\
             \n\
             let MAX: int = 10\n\
             \n\
             def helper() -> None:\n    \
                 pass\n\
             \n\
             def _private() -> None:\n    \
                 pass\n",
        )
        .unwrap();

        let items = project_module_members(&src, "utils").expect("utils.ty must resolve");
        let labels: std::collections::HashSet<String> =
            items.iter().map(|i| i.label.clone()).collect();

        assert!(
            labels.contains("helper"),
            "expected `helper`, got {labels:?}"
        );
        assert!(labels.contains("MAX"), "expected `MAX`, got {labels:?}");
        assert!(
            !labels.contains("_private"),
            "underscore-prefixed names must not surface: {labels:?}"
        );
        assert!(
            !labels.contains("os") && !labels.contains("path"),
            "import bindings must not surface as re-exports: {labels:?}"
        );
    }

    #[test]
    fn project_module_members_resolves_package_init_file() {
        // `from pkg import <cursor>` should resolve through
        // `src/pkg/__init__.ty` — same as Python's package model.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join("pkg")).unwrap();
        std::fs::write(
            src.join("pkg").join("__init__.ty"),
            "def greet() -> None:\n    pass\n",
        )
        .unwrap();

        let items = project_module_members(&src, "pkg").expect("pkg/__init__.ty must resolve");
        assert!(
            items.iter().any(|i| i.label == "greet"),
            "expected `greet` from pkg/__init__.ty"
        );
    }

    #[test]
    fn project_module_members_returns_none_for_missing_module() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        assert!(project_module_members(&src, "nope").is_none());
    }

    #[test]
    fn compute_module_path_maps_files_to_dotted_modules() {
        let src = std::path::Path::new("/proj/src");
        assert_eq!(
            compute_module_path(src, std::path::Path::new("/proj/src/utils.ty")).as_deref(),
            Some("utils")
        );
        assert_eq!(
            compute_module_path(src, std::path::Path::new("/proj/src/tools/web_tools.ty"))
                .as_deref(),
            Some("tools.web_tools")
        );
        assert_eq!(
            compute_module_path(src, std::path::Path::new("/proj/src/pkg/__init__.ty")).as_deref(),
            Some("pkg")
        );
        assert_eq!(
            compute_module_path(src, std::path::Path::new("/proj/src/pkg/sub/__init__.ty"))
                .as_deref(),
            Some("pkg.sub")
        );
    }

    #[test]
    fn project_index_indexes_top_level_publics_across_files() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join("tools")).unwrap();
        std::fs::write(src.join("utils.ty"), "def helper() -> None:\n    pass\n").unwrap();
        std::fs::write(
            src.join("tools").join("web_tools.ty"),
            "def web_search() -> None:\n    pass\n\nlet TIMEOUT: int = 30\n",
        )
        .unwrap();

        let mut index = ProjectIndex::default();
        index.refresh(&src);

        // `helper` is exported by `utils`.
        let helper = index.by_name.get("helper").expect("helper indexed");
        assert_eq!(helper.len(), 1);
        assert_eq!(helper[0].module, "utils");
        assert_eq!(helper[0].kind, BindingKind::Function);

        // `web_search` lives in the nested module.
        let web_search = index.by_name.get("web_search").expect("web_search indexed");
        assert_eq!(web_search[0].module, "tools.web_tools");

        // Top-level `let` constants also surface.
        assert!(index.by_name.contains_key("TIMEOUT"));
    }

    #[test]
    fn project_index_drops_stale_entries_on_refresh() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let file = src.join("utils.ty");
        std::fs::write(&file, "def helper() -> None:\n    pass\n").unwrap();

        let mut index = ProjectIndex::default();
        index.refresh(&src);
        assert!(index.by_name.contains_key("helper"));

        std::fs::remove_file(&file).unwrap();
        index.refresh(&src);
        assert!(
            !index.by_name.contains_key("helper"),
            "stale entry should be dropped"
        );
    }

    #[test]
    fn auto_import_text_edit_inserts_after_existing_imports() {
        let src = "import os\nfrom math import pi\n\ndef main() -> None:\n    pass\n";
        let edit = auto_import_text_edit_at(auto_import_insertion_range(src), "utils", "helper");
        // Insert on the line *after* the last import (index 2 = the blank line).
        assert_eq!(edit.range.start.line, 2);
        assert_eq!(edit.range.start.character, 0);
        assert_eq!(edit.new_text, "from utils import helper\n");
    }

    #[test]
    fn auto_import_text_edit_inserts_at_top_when_no_imports() {
        let src = "def main() -> None:\n    pass\n";
        let edit = auto_import_text_edit_at(auto_import_insertion_range(src), "utils", "helper");
        assert_eq!(edit.range.start.line, 0);
        assert_eq!(edit.range.start.character, 0);
    }

    #[test]
    fn auto_import_text_edit_skips_shebang() {
        let src = "#!/usr/bin/env tyc\ndef main() -> None:\n    pass\n";
        let edit = auto_import_text_edit_at(auto_import_insertion_range(src), "utils", "helper");
        // Lands on the line *after* the shebang.
        assert_eq!(edit.range.start.line, 1);
    }

    #[test]
    fn auto_import_text_edit_skips_module_docstring() {
        let src = "\"\"\"Module that does things.\"\"\"\n\ndef main() -> None:\n    pass\n";
        let edit = auto_import_text_edit_at(auto_import_insertion_range(src), "utils", "helper");
        // Inserted on the line right after the (single-line) docstring.
        assert_eq!(edit.range.start.line, 1);
    }

    #[test]
    fn auto_import_text_edit_skips_multiline_docstring() {
        let src =
            "\"\"\"\nLong docstring\nspanning lines.\n\"\"\"\ndef main() -> None:\n    pass\n";
        let edit = auto_import_text_edit_at(auto_import_insertion_range(src), "utils", "helper");
        // The docstring ends on line 3 (0-indexed); insert lands at line 4.
        assert_eq!(edit.range.start.line, 4);
    }

    #[test]
    fn auto_import_text_edit_skips_shebang_then_docstring() {
        let src = "#!/usr/bin/env tyc\n\"\"\"doc\"\"\"\ndef main() -> None:\n    pass\n";
        let edit = auto_import_text_edit_at(auto_import_insertion_range(src), "utils", "helper");
        // Past shebang (line 0) and docstring (line 1) → line 2.
        assert_eq!(edit.range.start.line, 2);
    }

    #[test]
    fn auto_import_text_edit_ignores_nested_imports() {
        // No top-level imports — the indented `import sys` inside the
        // function body must NOT anchor the auto-import (that would
        // drop a top-level statement into the function).
        let src = "def main() -> None:\n    import sys\n    pass\n";
        let edit = auto_import_text_edit_at(auto_import_insertion_range(src), "utils", "helper");
        // Falls through to the no-imports path → line 0.
        assert_eq!(edit.range.start.line, 0);
    }

    #[test]
    fn resolve_module_to_file_returns_none_for_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        assert!(resolve_module_to_file(&src, "missing").is_none());
    }

    #[test]
    fn find_workspace_layout_walks_up_to_typhon_toml() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("typhon.toml"),
            "[project]\nname=\"x\"\nsrc=\"lib\"\n",
        )
        .unwrap();
        let src = tmp.path().join("lib");
        std::fs::create_dir_all(&src).unwrap();
        let file = src.join("main.ty");
        std::fs::write(&file, "let x: int = 1\n").unwrap();

        let (root, src_dir) = find_workspace_layout(&file).expect("layout should be detected");
        assert_eq!(root, tmp.path());
        assert_eq!(src_dir, src);
    }

    #[test]
    fn parse_src_dir_extracts_quoted_value() {
        let tmp = tempfile::tempdir().unwrap();
        let toml = tmp.path().join("typhon.toml");
        std::fs::write(&toml, "[project]\nsrc = \"src\"\n").unwrap();
        assert_eq!(parse_src_dir(&toml).as_deref(), Some("src"));
    }

    #[test]
    fn resolve_module_to_file_falls_back_to_py_sibling() {
        // No `.ty` source — a hand-written `.py` of the same name should
        // still resolve so go-to-definition can land in it.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join("pkg")).unwrap();
        std::fs::write(src.join("legacy.py"), "def f():\n    pass\n").unwrap();
        std::fs::write(src.join("pkg").join("__init__.py"), "y = 2\n").unwrap();

        let direct = resolve_module_to_file(&src, "legacy").expect("legacy.py must resolve");
        assert_eq!(direct.file_name().unwrap(), "legacy.py");

        let pkg = resolve_module_to_file(&src, "pkg").expect("pkg/__init__.py must resolve");
        assert_eq!(pkg.file_name().unwrap(), "__init__.py");
    }

    #[test]
    fn resolve_module_to_file_prefers_ty_over_py() {
        // When both extensions exist, `.ty` wins so a stale generated `.py`
        // never masks the Typhon source.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("util.ty"), "let x: int = 1\n").unwrap();
        std::fs::write(src.join("util.py"), "x = 1\n").unwrap();

        let resolved = resolve_module_to_file(&src, "util").expect("util must resolve");
        assert_eq!(resolved.file_name().unwrap(), "util.ty");
    }

    #[test]
    fn extract_member_access_at_offset_finds_alias_member() {
        // Cursor inside `Bar` of `f.Bar(...)` yields ("f", "Bar").
        let text = "import foo as f\nlet x = f.Bar()\n";
        let bar = text.find("Bar").unwrap() + 1;
        let (recv, member) = extract_member_access_at_offset(text, bar).unwrap();
        assert_eq!(recv, "f");
        assert_eq!(member, "Bar");
    }

    #[test]
    fn extract_member_access_at_offset_handles_dotted_receiver() {
        // `pkg.sub.Thing` → receiver "pkg.sub", member "Thing".
        let text = "x = pkg.sub.Thing\n";
        let off = text.find("Thing").unwrap() + 2;
        let (recv, member) = extract_member_access_at_offset(text, off).unwrap();
        assert_eq!(recv, "pkg.sub");
        assert_eq!(member, "Thing");
    }

    #[test]
    fn extract_member_access_at_offset_none_on_plain_name() {
        // A bare identifier (not an attribute access) yields None.
        let text = "let value = plain\n";
        let off = text.find("plain").unwrap() + 1;
        assert!(extract_member_access_at_offset(text, off).is_none());
    }

    #[test]
    fn extract_member_access_at_offset_none_on_receiver() {
        // Cursor on the receiver `f` (not the member) yields None — that
        // path is handled by the resolver's reference for `f` instead.
        let text = "x = f.Bar\n";
        let off = text.find("f.Bar").unwrap();
        assert!(extract_member_access_at_offset(text, off).is_none());
    }

    /// Send a `textDocument/definition` request and return the parsed
    /// response `result` (the `Location` JSON, or `null`).
    async fn goto_definition_request(
        to: &mut DuplexStream,
        from: &mut DuplexStream,
        id: i64,
        uri: &str,
        line: u32,
        character: u32,
    ) -> serde_json::Value {
        send(
            to,
            serde_json::json!({"jsonrpc":"2.0","id":id,"method":"textDocument/definition","params":{
                "textDocument":{"uri":uri},
                "position":{"line":line,"character":character}}}),
        )
        .await;
        loop {
            let msg = recv(from).await;
            if msg.get("id").and_then(|i| i.as_i64()) == Some(id) {
                return msg
                    .get("result")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn goto_definition_jumps_across_files_for_from_import() {
        // `from utils import Helper` in main.ty → click `Helper` lands on
        // its `class Helper:` declaration in utils.ty.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            tmp.path().join("typhon.toml"),
            "[project]\nname=\"x\"\nsrc=\"src\"\n",
        )
        .unwrap();
        let utils_src = "class Helper:\n    pass\n";
        std::fs::write(src.join("utils.ty"), utils_src).unwrap();
        let main_src = "from utils import Helper\n\nlet h = Helper()\n";
        std::fs::write(src.join("main.ty"), main_src).unwrap();

        let main_uri = format!("file://{}", src.join("main.ty").display());
        let utils_uri = format!("file://{}", src.join("utils.ty").display());
        let root_uri = format!("file://{}", tmp.path().display());

        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, Some(&root_uri)).await;
        did_open(&mut to, &main_uri, main_src).await;

        // `Helper` on the `let h = Helper()` line (line 2). Column of the H.
        let col = main_src.lines().nth(2).unwrap().find("Helper").unwrap() as u32;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            goto_definition_request(&mut to, &mut from, 100, &main_uri, 2, col + 1),
        )
        .await
        .expect("goto_definition timed out");

        assert_eq!(
            result["uri"].as_str(),
            Some(utils_uri.as_str()),
            "definition should land in utils.ty, got {result}"
        );
        // `class Helper:` is on line 0; the binding span starts at the `H`.
        assert_eq!(result["range"]["start"]["line"].as_u64(), Some(0));
        let start_char = result["range"]["start"]["character"].as_u64().unwrap() as usize;
        assert!(
            utils_src[start_char..].starts_with("Helper"),
            "range start should sit on `Helper`, got char {start_char}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn goto_definition_jumps_across_files_for_alias_member() {
        // `import utils as u` then `u.Helper()` → click `Helper` lands on
        // its declaration in utils.ty (the attribute-access path).
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            tmp.path().join("typhon.toml"),
            "[project]\nname=\"x\"\nsrc=\"src\"\n",
        )
        .unwrap();
        let utils_src = "def helper() -> None:\n    pass\n";
        std::fs::write(src.join("utils.ty"), utils_src).unwrap();
        let main_src = "import utils as u\n\nlet _ = u.helper()\n";
        std::fs::write(src.join("main.ty"), main_src).unwrap();

        let main_uri = format!("file://{}", src.join("main.ty").display());
        let utils_uri = format!("file://{}", src.join("utils.ty").display());
        let root_uri = format!("file://{}", tmp.path().display());

        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, Some(&root_uri)).await;
        did_open(&mut to, &main_uri, main_src).await;

        // `helper` within `u.helper()` on line 2.
        let col = main_src.lines().nth(2).unwrap().find("helper").unwrap() as u32;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            goto_definition_request(&mut to, &mut from, 101, &main_uri, 2, col + 1),
        )
        .await
        .expect("goto_definition timed out");

        assert_eq!(
            result["uri"].as_str(),
            Some(utils_uri.as_str()),
            "alias-member definition should land in utils.ty, got {result}"
        );
        assert_eq!(result["range"]["start"]["line"].as_u64(), Some(0));
        let start_char = result["range"]["start"]["character"].as_u64().unwrap() as usize;
        assert!(
            utils_src[start_char..].starts_with("helper"),
            "range start should sit on `helper`, got char {start_char}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn goto_definition_alias_member_not_jumped_when_shadowed_by_param() {
        // `import utils as u` at module scope, then `def f(u): u.helper()`
        // where `u` is the *parameter*, not the module import. Clicking
        // `helper` must NOT jump cross-file into utils.ty — the receiver
        // `u` is the local parameter. The import fast path must respect
        // the shadowing and fall through to the (single-file) symbol
        // lookup, which has no cross-file target for the parameter's
        // attribute, so the response is the local declaration or null —
        // never `utils.ty`.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            tmp.path().join("typhon.toml"),
            "[project]\nname=\"x\"\nsrc=\"src\"\n",
        )
        .unwrap();
        let utils_src = "def helper() -> None:\n    pass\n";
        std::fs::write(src.join("utils.ty"), utils_src).unwrap();
        // `u` is a parameter of `f`, shadowing the module-level import.
        let main_src = "import utils as u\n\ndef f(u: int) -> None:\n    let _ = u.helper()\n";
        std::fs::write(src.join("main.ty"), main_src).unwrap();

        let main_uri = format!("file://{}", src.join("main.ty").display());
        let utils_uri = format!("file://{}", src.join("utils.ty").display());
        let root_uri = format!("file://{}", tmp.path().display());

        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, Some(&root_uri)).await;
        did_open(&mut to, &main_uri, main_src).await;

        // `helper` within `u.helper()` on line 3.
        let col = main_src.lines().nth(3).unwrap().find("helper").unwrap() as u32;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            goto_definition_request(&mut to, &mut from, 103, &main_uri, 3, col + 1),
        )
        .await
        .expect("goto_definition timed out");

        // The crux: must NOT have leapt into utils.ty.
        assert_ne!(
            result["uri"].as_str(),
            Some(utils_uri.as_str()),
            "a parameter `u` shadowing the import must not jump into utils.ty, got {result}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn goto_definition_alias_member_still_jumps_at_module_scope() {
        // Control for the shadowing test: with no local `u` binding, the
        // module-level `import utils as u` + `u.helper()` must still jump
        // cross-file (the existing fast path, unchanged).
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            tmp.path().join("typhon.toml"),
            "[project]\nname=\"x\"\nsrc=\"src\"\n",
        )
        .unwrap();
        let utils_src = "def helper() -> None:\n    pass\n";
        std::fs::write(src.join("utils.ty"), utils_src).unwrap();
        // `f` takes an unrelated param; `u` inside still resolves to the
        // module import (not shadowed in this scope).
        let main_src = "import utils as u\n\ndef f(n: int) -> None:\n    let _ = u.helper()\n";
        std::fs::write(src.join("main.ty"), main_src).unwrap();

        let main_uri = format!("file://{}", src.join("main.ty").display());
        let utils_uri = format!("file://{}", src.join("utils.ty").display());
        let root_uri = format!("file://{}", tmp.path().display());

        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, Some(&root_uri)).await;
        did_open(&mut to, &main_uri, main_src).await;

        let col = main_src.lines().nth(3).unwrap().find("helper").unwrap() as u32;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            goto_definition_request(&mut to, &mut from, 104, &main_uri, 3, col + 1),
        )
        .await
        .expect("goto_definition timed out");

        assert_eq!(
            result["uri"].as_str(),
            Some(utils_uri.as_str()),
            "unshadowed `u.helper()` inside a function must still jump to utils.ty, got {result}"
        );
        assert_eq!(result["range"]["start"]["line"].as_u64(), Some(0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn goto_definition_falls_back_when_member_missing() {
        // `from utils import Missing` where `Missing` isn't a top-level
        // binding in utils.ty → must NOT jump to the top of utils.ty;
        // instead fall back to the local import declaration in main.ty.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            tmp.path().join("typhon.toml"),
            "[project]\nname=\"x\"\nsrc=\"src\"\n",
        )
        .unwrap();
        std::fs::write(src.join("utils.ty"), "class Helper:\n    pass\n").unwrap();
        let main_src = "from utils import Missing\n\nlet x = Missing\n";
        std::fs::write(src.join("main.ty"), main_src).unwrap();

        let main_uri = format!("file://{}", src.join("main.ty").display());
        let root_uri = format!("file://{}", tmp.path().display());

        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, Some(&root_uri)).await;
        did_open(&mut to, &main_uri, main_src).await;

        let col = main_src.lines().nth(2).unwrap().find("Missing").unwrap() as u32;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            goto_definition_request(&mut to, &mut from, 102, &main_uri, 2, col + 1),
        )
        .await
        .expect("goto_definition timed out");

        // Falls back to the local declaration site in main.ty (the import).
        assert_eq!(
            result["uri"].as_str(),
            Some(main_uri.as_str()),
            "missing member must fall back to the local file, got {result}"
        );
        assert_eq!(
            result["range"]["start"]["line"].as_u64(),
            Some(0),
            "fallback should land on the `from utils import Missing` line"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn goto_definition_jumps_for_short_alias_member_after_let() {
        // Regression (E1 P2): `let x = u.f()` where `u` is `import utils as u`.
        // Preprocessing strips the leading `let ` (4 cols) from the line, so
        // the editor column of `f` lands 4 bytes past `f` in the preprocessed
        // buffer. A short member name (`f`) means the shifted offset misses
        // the token entirely, so the cross-file jump silently failed. With the
        // position mapped into preprocessed coordinates the jump must land in
        // utils.ty.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            tmp.path().join("typhon.toml"),
            "[project]\nname=\"x\"\nsrc=\"src\"\n",
        )
        .unwrap();
        let utils_src = "def f() -> None:\n    pass\n";
        std::fs::write(src.join("utils.ty"), utils_src).unwrap();
        let main_src = "import utils as u\n\nlet x = u.f()\n";
        std::fs::write(src.join("main.ty"), main_src).unwrap();

        let main_uri = format!("file://{}", src.join("main.ty").display());
        let utils_uri = format!("file://{}", src.join("utils.ty").display());
        let root_uri = format!("file://{}", tmp.path().display());

        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, Some(&root_uri)).await;
        did_open(&mut to, &main_uri, main_src).await;

        // Column of `f` within `let x = u.f()` on line 2 (original coords).
        let col = main_src.lines().nth(2).unwrap().find("u.f").unwrap() as u32 + 2;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            goto_definition_request(&mut to, &mut from, 110, &main_uri, 2, col),
        )
        .await
        .expect("goto_definition timed out");

        assert_eq!(
            result["uri"].as_str(),
            Some(utils_uri.as_str()),
            "short alias member after `let` must jump to utils.ty, got {result}"
        );
        assert_eq!(result["range"]["start"]["line"].as_u64(), Some(0));
        let start_char = result["range"]["start"]["character"].as_u64().unwrap() as usize;
        assert!(
            utils_src[start_char..].starts_with('f'),
            "range start should sit on `f`, got char {start_char}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn goto_definition_jumps_for_short_alias_member_after_mut() {
        // `mut`-stripped variant of the regression above.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            tmp.path().join("typhon.toml"),
            "[project]\nname=\"x\"\nsrc=\"src\"\n",
        )
        .unwrap();
        let utils_src = "def f() -> None:\n    pass\n";
        std::fs::write(src.join("utils.ty"), utils_src).unwrap();
        let main_src = "import utils as u\n\nmut x = u.f()\n";
        std::fs::write(src.join("main.ty"), main_src).unwrap();

        let main_uri = format!("file://{}", src.join("main.ty").display());
        let utils_uri = format!("file://{}", src.join("utils.ty").display());
        let root_uri = format!("file://{}", tmp.path().display());

        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, Some(&root_uri)).await;
        did_open(&mut to, &main_uri, main_src).await;

        let col = main_src.lines().nth(2).unwrap().find("u.f").unwrap() as u32 + 2;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            goto_definition_request(&mut to, &mut from, 111, &main_uri, 2, col),
        )
        .await
        .expect("goto_definition timed out");

        assert_eq!(
            result["uri"].as_str(),
            Some(utils_uri.as_str()),
            "short alias member after `mut` must jump to utils.ty, got {result}"
        );
        assert_eq!(result["range"]["start"]["line"].as_u64(), Some(0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn goto_definition_jumps_for_short_alias_member_no_let() {
        // Control: same short member but on a non-stripped line (`x = u.f()`,
        // no `let`). This always worked and must keep working.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            tmp.path().join("typhon.toml"),
            "[project]\nname=\"x\"\nsrc=\"src\"\n",
        )
        .unwrap();
        let utils_src = "def f() -> None:\n    pass\n";
        std::fs::write(src.join("utils.ty"), utils_src).unwrap();
        let main_src = "import utils as u\n\nx = u.f()\n";
        std::fs::write(src.join("main.ty"), main_src).unwrap();

        let main_uri = format!("file://{}", src.join("main.ty").display());
        let utils_uri = format!("file://{}", src.join("utils.ty").display());
        let root_uri = format!("file://{}", tmp.path().display());

        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, Some(&root_uri)).await;
        did_open(&mut to, &main_uri, main_src).await;

        let col = main_src.lines().nth(2).unwrap().find("u.f").unwrap() as u32 + 2;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            goto_definition_request(&mut to, &mut from, 112, &main_uri, 2, col),
        )
        .await
        .expect("goto_definition timed out");

        assert_eq!(
            result["uri"].as_str(),
            Some(utils_uri.as_str()),
            "short alias member without `let` must jump to utils.ty, got {result}"
        );
        assert_eq!(result["range"]["start"]["line"].as_u64(), Some(0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn goto_definition_jumps_for_short_alias_member_after_comptime_let() {
        // The literal `let`/`mut` keywords are no longer stripped by the
        // preprocessor (Ruff parses them as soft keywords), but a leading
        // `comptime ` modifier IS stripped — 9 columns. So clicking `f` in
        // `comptime let x = u.f()` lands 9 bytes past `f` in the preprocessed
        // buffer and the member fast path misses the short token, silently
        // dropping the cross-file jump. This is the live instance of the E1
        // position/offset-mapping bug; with the position mapped through the
        // preprocessor's leading-strip shifts it must jump into utils.ty.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            tmp.path().join("typhon.toml"),
            "[project]\nname=\"x\"\nsrc=\"src\"\n",
        )
        .unwrap();
        let utils_src = "def f() -> int:\n    return 1\n";
        std::fs::write(src.join("utils.ty"), utils_src).unwrap();
        let main_src = "import utils as u\n\ncomptime let x = u.f()\n";
        std::fs::write(src.join("main.ty"), main_src).unwrap();

        let main_uri = format!("file://{}", src.join("main.ty").display());
        let utils_uri = format!("file://{}", src.join("utils.ty").display());
        let root_uri = format!("file://{}", tmp.path().display());

        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, Some(&root_uri)).await;
        did_open(&mut to, &main_uri, main_src).await;

        // Column of `f` within `comptime let x = u.f()` (original coords).
        let col = main_src.lines().nth(2).unwrap().find("u.f").unwrap() as u32 + 2;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            goto_definition_request(&mut to, &mut from, 113, &main_uri, 2, col),
        )
        .await
        .expect("goto_definition timed out");

        assert_eq!(
            result["uri"].as_str(),
            Some(utils_uri.as_str()),
            "short alias member after `comptime let` must jump to utils.ty, got {result}"
        );
        assert_eq!(result["range"]["start"]["line"].as_u64(), Some(0));
        let start_char = result["range"]["start"]["character"].as_u64().unwrap() as usize;
        assert!(
            utils_src[start_char..].starts_with('f'),
            "range start should sit on `f`, got char {start_char}"
        );
    }

    /// Send one request and wait for its response's `result`.
    async fn request(
        to: &mut DuplexStream,
        from: &mut DuplexStream,
        id: i64,
        method: &str,
        params: serde_json::Value,
    ) -> serde_json::Value {
        send(
            to,
            serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        )
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                let msg = recv(from).await;
                if msg.get("id").and_then(|i| i.as_i64()) == Some(id) {
                    return msg
                        .get("result")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                }
            }
        })
        .await
        .expect("request timed out")
    }

    async fn hover_text(
        to: &mut DuplexStream,
        from: &mut DuplexStream,
        id: i64,
        uri: &str,
        line: u32,
        character: u32,
    ) -> String {
        let result = request(
            to,
            from,
            id,
            "textDocument/hover",
            serde_json::json!({"textDocument":{"uri":uri},
                "position":{"line":line,"character":character}}),
        )
        .await;
        result["contents"]["value"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    /// The review's repro: a `?` on line 4 expands into four lines.
    const QUESTION_SRC: &str = "def p(s: str) -> Result[int, str]:\n    return Ok(1)\n\ndef g(s: str) -> Result[int, str]:\n    let a: int = p(s)?\n    return Ok(a)\n\nlet y: int = 3\nprint(y)\n";

    /// W4-07: hover below a line-expanding `?` names the identifier under the
    /// cursor, never a desugaring temporary or a neighbouring line's binding.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hover_below_question_mark_names_the_right_symbol() {
        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, None).await;
        let uri = "file:///tmp/tyc_lsp_w407_hover/main.ty";
        did_open(&mut to, uri, QUESTION_SRC).await;
        next_diagnostics(&mut from, uri).await;

        let a = hover_text(&mut to, &mut from, 10, uri, 4, 8).await;
        assert!(a.starts_with("**a**"), "hover on `a`: {a}");
        assert!(!a.contains("__typhon"), "temporary leaked: {a}");
        let p = hover_text(&mut to, &mut from, 11, uri, 4, 17).await;
        assert!(p.contains("**p** — *function*"), "hover on `p`: {p}");
        let a_use = hover_text(&mut to, &mut from, 12, uri, 5, 14).await;
        assert!(a_use.starts_with("**a**"), "hover on `a` use: {a_use}");
        let y = hover_text(&mut to, &mut from, 13, uri, 7, 4).await;
        assert!(y.starts_with("**y**"), "hover on `y`: {y}");
        let y_use = hover_text(&mut to, &mut from, 14, uri, 8, 6).await;
        assert!(y_use.starts_with("**y**"), "hover on `y` use: {y_use}");

        // The hover range is reported in the editor's coordinates.
        let result = request(
            &mut to,
            &mut from,
            15,
            "textDocument/hover",
            serde_json::json!({"textDocument":{"uri":uri},
                "position":{"line":7,"character":4}}),
        )
        .await;
        assert_eq!(result["range"]["start"]["line"].as_u64(), Some(7));
        assert_eq!(result["range"]["start"]["character"].as_u64(), Some(4));
        assert_eq!(result["range"]["end"]["character"].as_u64(), Some(5));
    }

    /// W4-07: go-to-definition below a `?` lands on the declaration's line in
    /// the editor, not on the expanded buffer's line.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn definition_below_question_mark_lands_on_the_declaration() {
        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, None).await;
        let uri = "file:///tmp/tyc_lsp_w407_def/main.ty";
        did_open(&mut to, uri, QUESTION_SRC).await;
        next_diagnostics(&mut from, uri).await;

        let a = goto_definition_request(&mut to, &mut from, 20, uri, 5, 14).await;
        assert_eq!(a["range"]["start"]["line"].as_u64(), Some(4), "{a}");
        assert_eq!(a["range"]["start"]["character"].as_u64(), Some(8), "{a}");
        let y = goto_definition_request(&mut to, &mut from, 21, uri, 8, 6).await;
        assert_eq!(y["range"]["start"]["line"].as_u64(), Some(7), "{y}");
        assert_eq!(y["range"]["start"]["character"].as_u64(), Some(4), "{y}");
    }

    /// W4-07: a constructor call never hovers as the `impl` lowering's class.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hover_on_constructor_hides_impl_lowering() {
        let src = "class Point:\n    x: int\n\nimpl Point:\n    def norm(self) -> int:\n        return self.x\n\nlet q = Point(x=1)\nprint(q.norm())\n";
        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, None).await;
        let uri = "file:///tmp/tyc_lsp_w407_ctor/main.ty";
        did_open(&mut to, uri, src).await;
        next_diagnostics(&mut from, uri).await;
        let h = hover_text(&mut to, &mut from, 30, uri, 7, 9).await;
        assert!(h.starts_with("**Point**"), "hover on `Point`: {h}");
        assert!(!h.contains("__typhon"), "lowering leaked: {h}");
    }

    /// W4-07: member completion after a `?` uses the receiver under the
    /// cursor, and open completion never offers desugaring temporaries.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn completion_below_question_mark_uses_the_cursor_context() {
        let src = "import os\n\ndef p(s: str) -> Result[int, str]:\n    return Ok(1)\n\ndef g(s: str) -> Result[int, str]:\n    let a: int = p(s)?\n    return Ok(a)\n\nlet d = os.\n";
        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, None).await;
        let uri = "file:///tmp/tyc_lsp_w407_completion/main.ty";
        did_open(&mut to, uri, src).await;
        next_diagnostics(&mut from, uri).await;
        let result = request(
            &mut to,
            &mut from,
            40,
            "textDocument/completion",
            serde_json::json!({"textDocument":{"uri":uri},
                "position":{"line":9,"character":11}}),
        )
        .await;
        let labels: Vec<&str> = result
            .as_array()
            .map(|a| a.iter().filter_map(|i| i["label"].as_str()).collect())
            .unwrap_or_default();
        assert!(labels.contains(&"path"), "os members expected: {labels:?}");
        assert!(!labels.contains(&"let"), "generic list leaked: {labels:?}");

        // Open completion inside `g`, below the `?` (in a buffer that parses,
        // so the resolver has scopes).
        let uri = "file:///tmp/tyc_lsp_w407_completion/other.ty";
        did_open(&mut to, uri, QUESTION_SRC).await;
        next_diagnostics(&mut from, uri).await;
        let result = request(
            &mut to,
            &mut from,
            41,
            "textDocument/completion",
            serde_json::json!({"textDocument":{"uri":uri},
                "position":{"line":5,"character":4}}),
        )
        .await;
        let labels: Vec<&str> = result
            .as_array()
            .map(|a| a.iter().filter_map(|i| i["label"].as_str()).collect())
            .unwrap_or_default();
        assert!(labels.contains(&"a"), "`a` in scope: {labels:?}");
        assert!(
            labels.iter().all(|l| !l.starts_with("__typhon")),
            "temporaries offered: {labels:?}"
        );
    }

    fn labels(result: &serde_json::Value) -> Vec<&str> {
        result
            .as_array()
            .map(|a| a.iter().filter_map(|i| i["label"].as_str()).collect())
            .unwrap_or_default()
    }

    /// `p.` on an instance of a project class offers its fields and methods,
    /// for a class declared in the same file and one imported from another
    /// project module (it used to offer nothing). Hover and go-to-definition
    /// on `p.norm` reach the `impl` method.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn instance_members_complete_hover_and_jump() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            tmp.path().join("typhon.toml"),
            "[project]\nname=\"x\"\nsrc=\"src\"\n",
        )
        .unwrap();
        let geom_src = "pub class Point:\n    x: int\n    y: int\n\nimpl Point:\n    def norm(self) -> int:\n        return self.x * self.x + self.y * self.y\n";
        std::fs::write(src.join("geom.ty"), geom_src).unwrap();
        let main_src = "from geom import Point\n\nclass Node:\n    name: str\n    parent: Node?\n\ndef f(p: Point, n: Node) -> int:\n    return p.norm() + len(n.name)\n\ndef g(p: Point) -> int:\n    return p.\n";
        std::fs::write(src.join("main.ty"), main_src).unwrap();
        let main_uri = format!("file://{}", src.join("main.ty").display());
        let geom_uri = format!("file://{}", src.join("geom.ty").display());
        let root_uri = format!("file://{}", tmp.path().display());

        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, Some(&root_uri)).await;
        did_open(&mut to, &main_uri, main_src).await;
        next_diagnostics(&mut from, &main_uri).await;

        // `p.` on the last line: the imported class's members.
        let line = main_src.lines().count() as u32 - 1;
        let col = main_src.lines().last().unwrap().len() as u32;
        let result = request(
            &mut to,
            &mut from,
            50,
            "textDocument/completion",
            serde_json::json!({"textDocument":{"uri":main_uri},
                "position":{"line":line,"character":col}}),
        )
        .await;
        assert_eq!(labels(&result), ["x", "y", "norm"], "{result}");
        let norm = &result.as_array().unwrap()[2];
        assert_eq!(norm["detail"], "def norm(self) -> int");
        assert_eq!(norm["kind"].as_u64(), Some(2), "METHOD: {norm}");

        // `n.` on a local class (with a `T?` field).
        let edited = main_src
            .replace("len(n.name)", "len(n.)")
            .replace("return p.\n", "return 0\n");
        did_change(&mut to, &main_uri, 2, &edited).await;
        let col = edited.lines().nth(7).unwrap().find("n.)").unwrap() as u32 + 2;
        let result = request(
            &mut to,
            &mut from,
            51,
            "textDocument/completion",
            serde_json::json!({"textDocument":{"uri":main_uri},
                "position":{"line":7,"character":col}}),
        )
        .await;
        assert_eq!(labels(&result), ["name", "parent"], "{result}");
        did_change(
            &mut to,
            &main_uri,
            3,
            &main_src.replace("return p.\n", "return 0\n"),
        )
        .await;

        // Hover and definition on `norm` in `p.norm()`.
        let col = main_src.lines().nth(7).unwrap().find("norm").unwrap() as u32 + 1;
        let hover = hover_text(&mut to, &mut from, 52, &main_uri, 7, col).await;
        assert!(
            hover.starts_with("**norm** — *method* of `Point`")
                && hover.contains("def norm(self) -> int"),
            "{hover}"
        );
        let def = goto_definition_request(&mut to, &mut from, 53, &main_uri, 7, col).await;
        assert_eq!(def["uri"].as_str(), Some(geom_uri.as_str()), "{def}");
        assert_eq!(def["range"]["start"]["line"].as_u64(), Some(5), "{def}");
        assert_eq!(
            def["range"]["start"]["character"].as_u64(),
            Some(8),
            "{def}"
        );
    }

    /// `self.` inside an `impl` method offers the class's own members.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn self_members_complete_inside_impl() {
        let src = "class Point:\n    x: int\n\nimpl Point:\n    def norm(self) -> int:\n        return self.\n";
        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, None).await;
        let uri = "file:///tmp/tyc_lsp_self_members/main.ty";
        did_open(&mut to, uri, src).await;
        next_diagnostics(&mut from, uri).await;
        let result = request(
            &mut to,
            &mut from,
            60,
            "textDocument/completion",
            serde_json::json!({"textDocument":{"uri":uri},
                "position":{"line":5,"character":20}}),
        )
        .await;
        assert_eq!(labels(&result), ["x", "norm"], "{result}");
    }

    /// W4-08: a symlink loop in the source tree must not hang the server.
    /// `ln -s . src/a; ln -s . src/b` made the old walk enumerate an
    /// exponential number of paths, so no diagnostics ever arrived.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn symlink_loop_in_src_does_not_hang() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            tmp.path().join("typhon.toml"),
            "[project]\nname=\"x\"\nsrc=\"src\"\n",
        )
        .unwrap();
        std::fs::write(src.join("util.ty"), "def f() -> int:\n    return 1\n").unwrap();
        let main_src = "from util import f\nlet s: str = f()\n";
        std::fs::write(src.join("main.ty"), main_src).unwrap();
        std::os::unix::fs::symlink(".", src.join("a")).unwrap();
        std::os::unix::fs::symlink(".", src.join("b")).unwrap();

        let uri = format!("file://{}", src.join("main.ty").display());
        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, None).await;
        did_open(&mut to, &uri, main_src).await;
        let diags = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            next_diagnostics(&mut from, &uri),
        )
        .await
        .expect("a symlink loop must not stall diagnostics");
        // The project is still checked across modules (once per file).
        assert!(
            diags.iter().any(|d| d["code"]
                .as_str()
                .is_some_and(|c| c.contains("type_mismatch"))),
            "cross-module check expected: {diags:?}"
        );
    }

    /// W4-08: `[project] src` outside the project is rejected, as the CLI
    /// rejects it — the server must not read (or walk) that directory.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn src_outside_the_project_is_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("proj");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("util.ty"), "def f() -> int:\n    return 1\n").unwrap();
        for src_value in [outside.display().to_string(), "../outside".to_owned()] {
            std::fs::write(
                project.join("typhon.toml"),
                format!("[project]\nname=\"x\"\nsrc=\"{src_value}\"\n"),
            )
            .unwrap();
            let main_src = "from util import f\nlet s: str = f()\n";
            let main = project.join("main.ty");
            std::fs::write(&main, main_src).unwrap();
            let uri = format!("file://{}", main.display());
            let (mut to, mut from) = spawn_backend();
            handshake(&mut to, &mut from, None).await;
            did_open(&mut to, &uri, main_src).await;
            let diags = tokio::time::timeout(
                std::time::Duration::from_secs(20),
                next_diagnostics(&mut from, &uri),
            )
            .await
            .expect("diagnostics");
            assert!(
                !diags.iter().any(|d| d["code"]
                    .as_str()
                    .is_some_and(|c| c.contains("type_mismatch"))),
                "src = {src_value:?} must not be read: {diags:?}"
            );
        }
    }

    /// [`spawn_backend`], also handing back the backend's open-document map.
    fn spawn_backend_with_documents() -> (
        DuplexStream,
        DuplexStream,
        Arc<Mutex<HashMap<String, SourceFile>>>,
    ) {
        let mut documents = None;
        let (service, socket) = LspService::new(|client| {
            let backend = Backend::new(
                client,
                LogLevel::Error,
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            );
            documents = Some(Arc::clone(&backend.documents));
            backend
        });
        let (to_server, server_in) = tokio::io::duplex(64 * 1024);
        let (server_out, from_server) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            Server::new(server_in, server_out, socket)
                .serve(service)
                .await
        });
        (to_server, from_server, documents.unwrap())
    }

    /// W4-11: reopening a closed document reuses its Salsa input. Each
    /// `didOpen` after a `didClose` used to allocate a fresh, never-freed
    /// `SourceFile` (300 reopen cycles: 5 MB → 75 MB RSS).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reopening_a_document_reuses_its_input() {
        let (mut to, mut from, documents) = spawn_backend_with_documents();
        handshake(&mut to, &mut from, None).await;
        let uri = "file:///tmp/tyc_lsp_w411_reopen/main.ty";
        // Drain the server's output so its writes never block.
        tokio::spawn(async move {
            loop {
                recv(&mut from).await;
            }
        });
        // Wait until the document is (or is not) in the open set.
        let settle = |want_open: bool| {
            let documents = Arc::clone(&documents);
            async move {
                tokio::time::timeout(std::time::Duration::from_secs(20), async {
                    loop {
                        if let Some(sf) = documents.lock().await.get(uri).copied() {
                            if want_open {
                                return Some(sf);
                            }
                        } else if !want_open {
                            return None;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("document state")
            }
        };
        let mut handles = Vec::new();
        for i in 0..3 {
            did_open(&mut to, uri, &format!("let x: int = {i}\n")).await;
            handles.push(settle(true).await.unwrap());
            send(
                &mut to,
                serde_json::json!({"jsonrpc":"2.0","method":"textDocument/didClose",
                    "params":{"textDocument":{"uri":uri}}}),
            )
            .await;
            settle(false).await;
        }
        assert!(
            handles.windows(2).all(|w| w[0] == w[1]),
            "every reopen must reuse the first input"
        );
    }

    /// W4-11: a `typhon.toml` the CLI rejects is reported on the file itself
    /// (the server used to fall back to defaults in silence), and the report
    /// clears once the file is fixed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn invalid_typhon_toml_is_reported_on_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let toml_path = tmp.path().join("typhon.toml");
        std::fs::write(
            &toml_path,
            "[project]\nname = \"x\"\n\n[strictness]\nnullable-use = \"eror\"\n",
        )
        .unwrap();
        let main_src = "let x: int = 1\n";
        std::fs::write(src.join("main.ty"), main_src).unwrap();
        let main_uri = format!("file://{}", src.join("main.ty").display());
        let toml_uri = format!("file://{}", toml_path.display());

        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, None).await;
        did_open(&mut to, &main_uri, main_src).await;
        let diags = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            next_diagnostics(&mut from, &toml_uri),
        )
        .await
        .expect("typhon.toml diagnostics");
        assert_eq!(diags.len(), 1, "{diags:?}");
        let d = &diags[0];
        assert_eq!(d["severity"].as_i64(), Some(1), "{d}");
        assert!(
            d["message"].as_str().unwrap().contains("nullable-use"),
            "{d}"
        );
        assert_eq!(d["range"]["start"]["line"].as_u64(), Some(4), "{d}");

        // Fix it and tell the server; the report goes away.
        std::fs::write(&toml_path, "[project]\nname = \"x\"\n").unwrap();
        send(
            &mut to,
            serde_json::json!({"jsonrpc":"2.0","method":"workspace/didChangeWatchedFiles",
                "params":{"changes":[{"uri":toml_uri,"type":2}]}}),
        )
        .await;
        let cleared = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            next_diagnostics(&mut from, &toml_uri),
        )
        .await
        .expect("cleared typhon.toml diagnostics");
        assert!(cleared.is_empty(), "{cleared:?}");
    }

    async fn did_change(to: &mut DuplexStream, uri: &str, version: i32, text: &str) {
        send(
            to,
            serde_json::json!({"jsonrpc":"2.0","method":"textDocument/didChange","params":{
                "textDocument":{"uri":uri,"version":version},
                "contentChanges":[{"text":text}]}}),
        )
        .await;
    }

    /// Every `publishDiagnostics` that arrives within `window`, as
    /// `(uri, version, diagnostics)`.
    async fn publishes_within(
        from: &mut DuplexStream,
        window: std::time::Duration,
    ) -> Vec<(String, Option<i64>, Vec<serde_json::Value>)> {
        let mut out = Vec::new();
        let deadline = tokio::time::Instant::now() + window;
        while let Ok(msg) = tokio::time::timeout_at(deadline, recv(from)).await {
            if msg.get("method").and_then(|m| m.as_str()) == Some("textDocument/publishDiagnostics")
            {
                out.push((
                    msg["params"]["uri"].as_str().unwrap_or_default().to_owned(),
                    msg["params"]["version"].as_i64(),
                    msg["params"]["diagnostics"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default(),
                ));
            }
        }
        out
    }

    #[test]
    fn content_changes_apply_in_order() {
        use tower_lsp_server::ls_types::TextDocumentContentChangeEvent as Change;
        let full = |t: &str| Change {
            range: None,
            range_length: None,
            text: t.to_owned(),
        };
        let ranged = |l0, c0, l1, c1, t: &str| Change {
            range: Some(Range::new(Position::new(l0, c0), Position::new(l1, c1))),
            range_length: None,
            text: t.to_owned(),
        };
        // The last full text wins.
        assert_eq!(
            apply_content_changes(String::new(), vec![full("a\n"), full("b\n")]),
            "b\n"
        );
        // Ranged edits splice in UTF-16 columns (the emoji is two units).
        let text = "let s = \"😀\"; x = 1\nend\n".to_owned();
        assert_eq!(
            apply_content_changes(
                text,
                vec![ranged(0, 14, 0, 15, "y"), ranged(1, 0, 1, 3, "fin")]
            ),
            "let s = \"😀\"; y = 1\nfin\n"
        );
        // A ranged edit after a full text edits that text.
        assert_eq!(
            apply_content_changes("old".into(), vec![full("abc"), ranged(0, 1, 0, 2, "X")]),
            "aXc"
        );
    }

    /// A `didChange` carrying several changes applies all of them: the first
    /// full text used to win (a stale buffer), and a ranged edit replaced the
    /// whole document with its fragment.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn did_change_applies_every_content_change() {
        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, None).await;
        let uri = "file:///tmp/tyc_lsp_content_changes/main.ty";
        did_open(&mut to, uri, "let a: int = 1\n").await;
        assert!(next_diagnostics(&mut from, uri).await.is_empty());
        send(
            &mut to,
            serde_json::json!({"jsonrpc":"2.0","method":"textDocument/didChange","params":{
                "textDocument":{"uri":uri,"version":2},
                "contentChanges":[{"text":"let a: int = \"first\"\n"},{"text":"let a: int = 2\n"}]}}),
        )
        .await;
        assert!(next_diagnostics(&mut from, uri).await.is_empty());
        send(
            &mut to,
            serde_json::json!({"jsonrpc":"2.0","method":"textDocument/didChange","params":{
                "textDocument":{"uri":uri,"version":3},
                "contentChanges":[{"range":{"start":{"line":0,"character":13},
                    "end":{"line":0,"character":14}},"text":"\"x\""}]}}),
        )
        .await;
        let diags = next_diagnostics(&mut from, uri).await;
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(diags[0]["code"], "tyc::type_mismatch");
        assert_eq!(diags[0]["range"]["start"]["character"].as_u64(), Some(13));
        assert_eq!(diags[0]["range"]["end"]["character"].as_u64(), Some(16));
    }

    /// W4-10: a burst of edits is checked once, not once per keystroke
    /// (51 full-text changes used to produce 51 checks and publishes).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_burst_of_edits_is_checked_once() {
        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, None).await;
        let uri = "file:///tmp/tyc_lsp_w410_burst/main.ty";
        did_open(&mut to, uri, "let x: int = 0\n").await;
        publishes_within(&mut from, std::time::Duration::from_millis(500)).await;
        for v in 2..=31 {
            did_change(&mut to, uri, v, &format!("let x: int = {v}\n")).await;
        }
        did_change(&mut to, uri, 32, "let x: int = \"oops\"\n").await;
        let published = publishes_within(&mut from, std::time::Duration::from_secs(3)).await;
        let mine: Vec<_> = published.iter().filter(|p| p.0 == uri).collect();
        assert!(
            mine.len() <= 3,
            "31 edits produced {} publishes: {:?}",
            mine.len(),
            mine.iter().map(|p| p.1).collect::<Vec<_>>()
        );
        let last = mine.last().expect("the final version is published");
        assert_eq!(last.1, Some(32));
        assert!(
            last.2.iter().any(|d| d["code"]
                .as_str()
                .is_some_and(|c| c.contains("type_mismatch"))),
            "{:?}",
            last.2
        );
    }

    /// W4-10 (the cost W4-09 introduced): an edit re-checks the open
    /// documents that import the edited module — and only those — and never
    /// checks the edited document twice.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_edit_refreshes_only_importers() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            tmp.path().join("typhon.toml"),
            "[project]\nname=\"x\"\nsrc=\"src\"\n",
        )
        .unwrap();
        let provider = "def value() -> int:\n    return 1\n";
        let consumer = "from provider import value\nlet x: int = value()\n";
        let unrelated = "let y: int = 2\n";
        for (name, text) in [
            ("provider.ty", provider),
            ("consumer.ty", consumer),
            ("unrelated.ty", unrelated),
        ] {
            std::fs::write(src.join(name), text).unwrap();
        }
        let uri = |n: &str| format!("file://{}", src.join(n).display());
        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, None).await;
        for (name, text) in [
            ("provider.ty", provider),
            ("consumer.ty", consumer),
            ("unrelated.ty", unrelated),
        ] {
            did_open(&mut to, &uri(name), text).await;
        }
        publishes_within(&mut from, std::time::Duration::from_secs(2)).await;

        // Change the provider's return type, unsaved.
        did_change(
            &mut to,
            &uri("provider.ty"),
            2,
            "def value() -> str:\n    return \"a\"\n",
        )
        .await;
        let published = publishes_within(&mut from, std::time::Duration::from_secs(3)).await;
        let count = |n: &str| published.iter().filter(|p| p.0 == uri(n)).count();
        assert_eq!(count("provider.ty"), 1, "{published:?}");
        assert_eq!(count("unrelated.ty"), 0, "{published:?}");
        let consumer_diags = published
            .iter()
            .rfind(|p| p.0 == uri("consumer.ty"))
            .expect("the importer is refreshed");
        assert!(
            consumer_diags.2.iter().any(|d| d["code"]
                .as_str()
                .is_some_and(|c| c.contains("type_mismatch"))),
            "{consumer_diags:?}"
        );
    }

    /// W4-09 (kept by W4-10): a dependency changed on disk refreshes the open
    /// consumer once the editor reports the change.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dependency_changed_on_disk_refreshes_its_importer() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            tmp.path().join("typhon.toml"),
            "[project]\nname=\"x\"\nsrc=\"src\"\n",
        )
        .unwrap();
        std::fs::write(
            src.join("provider.ty"),
            "def value() -> int:\n    return 1\n",
        )
        .unwrap();
        let consumer = "from provider import value\nlet x: int = value()\n";
        std::fs::write(src.join("consumer.ty"), consumer).unwrap();
        let consumer_uri = format!("file://{}", src.join("consumer.ty").display());
        let provider_uri = format!("file://{}", src.join("provider.ty").display());

        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, None).await;
        did_open(&mut to, &consumer_uri, consumer).await;
        let first = next_diagnostics(&mut from, &consumer_uri).await;
        assert!(first.is_empty(), "{first:?}");

        std::fs::write(
            src.join("provider.ty"),
            "def value() -> str:\n    return \"a\"\n",
        )
        .unwrap();
        send(
            &mut to,
            serde_json::json!({"jsonrpc":"2.0","method":"workspace/didChangeWatchedFiles",
                "params":{"changes":[{"uri":provider_uri,"type":2}]}}),
        )
        .await;
        let refreshed = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            next_diagnostics(&mut from, &consumer_uri),
        )
        .await
        .expect("the importer is refreshed");
        assert!(
            refreshed.iter().any(|d| d["code"]
                .as_str()
                .is_some_and(|c| c.contains("type_mismatch"))),
            "{refreshed:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn goto_definition_in_symlinked_workspace_root() {
        let tmp = tempfile::tempdir().unwrap();
        let real_root = tmp.path().join("real_project");
        let src = real_root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            real_root.join("typhon.toml"),
            "[project]\nname=\"sym\"\nsrc=\"src\"\n",
        )
        .unwrap();
        let utils_src = "def helper() -> None:\n    pass\n";
        std::fs::write(src.join("utils.ty"), utils_src).unwrap();
        let main_src = "from utils import helper\n\nlet _ = helper()\n";
        std::fs::write(src.join("main.ty"), main_src).unwrap();

        // Create a symlink pointing to the real project directory
        let symlink_root = tmp.path().join("symlink_project");
        std::os::unix::fs::symlink(&real_root, &symlink_root).unwrap();

        // Client opens the workspace through the symlinked path
        let root_uri = format!("file://{}", symlink_root.display());
        let main_uri = format!("file://{}/src/main.ty", symlink_root.display());
        let expected_utils_uri = format!("file://{}/src/utils.ty", symlink_root.display());

        let (mut to, mut from) = spawn_backend();
        handshake(&mut to, &mut from, Some(&root_uri)).await;
        did_open(&mut to, &main_uri, main_src).await;

        let col = main_src.lines().nth(2).unwrap().find("helper").unwrap() as u32;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            goto_definition_request(&mut to, &mut from, 114, &main_uri, 2, col + 1),
        )
        .await
        .expect("goto_definition timed out");

        assert_eq!(
            result["uri"].as_str(),
            Some(expected_utils_uri.as_str()),
            "definition must preserve client's symlinked workspace root URI, got {result}"
        );
        assert_eq!(result["range"]["start"]["line"].as_u64(), Some(0));
    }

    #[test]
    fn percent_round_trip_preserves_spaces() {
        let s = "/tmp/some dir/file.ty";
        let enc = percent_encode(s);
        assert!(enc.contains("%20"), "{enc}");
        assert_eq!(percent_decode(&enc), s);
    }

    // ── resolver integration ─────────────────────────────────────────────

    #[test]
    fn resolver_finds_bindings_in_preprocessed_source() {
        // After preprocessing, `let x` becomes `x: int = 1`.  The resolver
        // should see `x` as a binding at offset 0.
        let preprocessed = "x: int = 1\n";
        let module = tyc_syntax::parse_module(preprocessed)
            .expect("valid source should parse")
            .into_syntax();
        let (resolved, _) = tyc_resolve::resolve_module("<test>".to_owned(), preprocessed, &module);
        let names: Vec<String> = resolved
            .module_scope()
            .bindings
            .iter()
            .map(|b| b.name.clone())
            .collect();
        assert!(
            names.contains(&"x".to_owned()),
            "x should be resolved; got {names:?}"
        );
    }

    #[test]
    fn resolver_parse_error_yields_default_module() {
        // The `resolved_module` Salsa query returns `Arc::new(ResolvedModule::default())`
        // on a parse failure.  Verify that behavior via the db directly.
        let db = TycDatabase::new();
        let file = SourceFile::new(&db, "broken.ty".into(), "def (broken syntax)\n".into());
        let resolved = resolved_module_arc(&db, file);
        // A default ResolvedModule has empty scopes and references — not a panic or None.
        assert!(
            resolved.scopes.is_empty(),
            "default module on parse failure should have no scopes"
        );
        assert!(
            resolved.references.is_empty(),
            "default module on parse failure should have no references"
        );
    }

    // ── Phase 4: completion ──────────────────────────────────────────────

    fn parse_resolved(src: &str) -> (ResolvedModule, String) {
        let prep = tyc_syntax::preprocess::preprocess(src);
        let module = tyc_syntax::parse_module(&prep.python_source)
            .unwrap()
            .into_syntax();
        let (resolved, _) =
            tyc_resolve::resolve_module("<test>".to_owned(), &prep.python_source, &module);
        (resolved, prep.python_source)
    }

    #[test]
    fn completion_includes_visible_bindings_and_keywords() {
        let src = "\
def outer(a):
    def inner(b):
        return a + b
";
        let (resolved, preprocessed) = parse_resolved(src);
        // Position the cursor on the `return` line, at column 8 (inside the
        // statement, after the indent).
        let pos = Position {
            line: 2,
            character: 8,
        };
        let items = compute_completion_items(&resolved, &preprocessed, pos);
        let labels: std::collections::HashSet<String> =
            items.iter().map(|i| i.label.clone()).collect();
        // Bindings from the enclosing scopes are present:
        assert!(labels.contains("a"), "expected `a`: {labels:?}");
        assert!(labels.contains("b"), "expected `b`: {labels:?}");
        assert!(labels.contains("outer"), "expected `outer`: {labels:?}");
        assert!(labels.contains("inner"), "expected `inner`: {labels:?}");
        // Typhon keywords and a representative builtin:
        assert!(labels.contains("let"), "missing let keyword: {labels:?}");
        assert!(
            labels.contains("gather"),
            "missing gather keyword: {labels:?}"
        );
        assert!(
            labels.contains("print"),
            "missing print builtin: {labels:?}"
        );
    }

    #[test]
    fn completion_kinds_distinguish_function_and_value() {
        let src = "\
let name: str = \"hi\"
def greet():
    return name
";
        let (resolved, preprocessed) = parse_resolved(src);
        let pos = Position {
            line: 0,
            character: 0,
        };
        let items = compute_completion_items(&resolved, &preprocessed, pos);
        let greet = items.iter().find(|i| i.label == "greet").expect("greet");
        let name = items.iter().find(|i| i.label == "name").expect("name");
        assert_eq!(greet.kind, Some(CompletionItemKind::FUNCTION));
        // `let` bindings render as CONSTANT to differentiate from `mut`.
        assert_eq!(name.kind, Some(CompletionItemKind::CONSTANT));
    }

    // ── Phase 5: library / module member completion ──────────────────────

    #[test]
    fn extract_receiver_handles_trailing_dot() {
        // Cursor immediately after `os.` — no partial member typed yet.
        let text = "import os\n\ndef f() -> None:\n    os.\n";
        let offset = text.find("os.\n").unwrap() + "os.".len();
        let r = extract_member_access_receiver(text, offset);
        assert_eq!(r.as_deref(), Some("os"));
    }

    #[test]
    fn extract_receiver_handles_partial_member() {
        // Cursor in the middle of typing `os.getc|wd` — must still
        // return `os` as the receiver.
        let text = "import os\n\ndef f() -> None:\n    os.getc";
        let offset = text.len();
        let r = extract_member_access_receiver(text, offset);
        assert_eq!(r.as_deref(), Some("os"));
    }

    #[test]
    fn extract_receiver_handles_dotted_chain() {
        // `os.path.|` — receiver is the full dotted path.
        let text = "import os\n\ndef f() -> None:\n    os.path.";
        let offset = text.len();
        let r = extract_member_access_receiver(text, offset);
        assert_eq!(r.as_deref(), Some("os.path"));
    }

    #[test]
    fn extract_receiver_returns_none_without_dot() {
        // Plain identifier without a trailing dot is not a member access.
        let text = "def f() -> None:\n    print";
        let offset = text.len();
        let r = extract_member_access_receiver(text, offset);
        assert_eq!(r, None);
    }

    #[test]
    fn extract_from_import_module_after_import_keyword() {
        // `from os import |` — cursor right after the space following `import`.
        let text = "from os import ";
        let r = extract_from_import_module(text, text.len());
        assert_eq!(r.as_deref(), Some("os"));
    }

    #[test]
    fn extract_from_import_module_partial_member() {
        // `from os import get|` — cursor mid-typing the first member.
        let text = "from os import get";
        let r = extract_from_import_module(text, text.len());
        assert_eq!(r.as_deref(), Some("os"));
    }

    #[test]
    fn extract_from_import_module_after_comma() {
        // `from os import path, |` — additional member after a comma.
        let text = "from os import path, ";
        let r = extract_from_import_module(text, text.len());
        assert_eq!(r.as_deref(), Some("os"));
    }

    #[test]
    fn extract_from_import_module_dotted_module() {
        // Dotted module names like `urllib.parse` resolve correctly.
        let text = "from urllib.parse import ";
        let r = extract_from_import_module(text, text.len());
        assert_eq!(r.as_deref(), Some("urllib.parse"));
    }

    #[test]
    fn extract_from_import_module_immediately_after_import() {
        // `from os import|` — cursor flush against `import` (no trailing space).
        let text = "from os import";
        let r = extract_from_import_module(text, text.len());
        assert_eq!(r.as_deref(), Some("os"));
    }

    #[test]
    fn extract_from_import_module_returns_none_before_import_keyword() {
        // Cursor still inside the module name; the `import` keyword
        // hasn't been typed yet.
        let text = "from os ";
        let r = extract_from_import_module(text, text.len());
        assert_eq!(r, None);
    }

    #[test]
    fn extract_from_import_module_returns_none_for_plain_import() {
        // `import os` is not a from-import — no member completion to surface.
        let text = "import os";
        let r = extract_from_import_module(text, text.len());
        assert_eq!(r, None);
    }

    #[test]
    fn extract_from_import_module_returns_none_for_relative_import() {
        // `from .foo import …` is a relative import; we can't introspect it.
        let text = "from .foo import ";
        let r = extract_from_import_module(text, text.len());
        assert_eq!(r, None);
    }

    #[test]
    fn extract_from_import_module_returns_none_after_semicolon() {
        // `from os import path; x = <cursor>` — cursor walked past the
        // statement terminator. Open-code completion (not from-import)
        // is the right answer here.
        let text = "from os import path; x = ";
        let r = extract_from_import_module(text, text.len());
        assert_eq!(r, None);
    }

    #[test]
    fn extract_from_import_module_returns_none_inside_comment() {
        // `from os import path  # <cursor>` — cursor inside the
        // trailing comment, not the import list.
        let text = "from os import path  # ";
        let r = extract_from_import_module(text, text.len());
        assert_eq!(r, None);
    }

    #[test]
    fn extract_from_import_module_returns_none_outside_import() {
        // Plain code — cursor isn't inside a from-import.
        let text = "def f() -> None:\n    pass\n";
        let r = extract_from_import_module(text, text.len());
        assert_eq!(r, None);
    }

    #[test]
    fn extract_receiver_rejects_leading_dot() {
        // `.foo` — no receiver to complete against.
        let text = "def f() -> None:\n    .";
        let offset = text.len();
        let r = extract_member_access_receiver(text, offset);
        assert_eq!(r, None);
    }

    #[test]
    fn completion_on_empty_resolved_module_does_not_panic() {
        // When the buffer is mid-edit and doesn't parse, the Salsa
        // `resolved_module_arc` query returns a default `ResolvedModule`
        // with no scopes. Indexing into that vec used to panic, crashing
        // the completion handler and surfacing as a "No suggestions"
        // popup in the editor. The path must now return cleanly — what
        // gets returned depends on the cursor context:
        //
        //   * In open code (no member access, no from-import): keywords
        //     + builtins so the user has something useful to pick from.
        //   * Inside a `from <unknown> import …`: empty, because
        //     suggesting `let` or `print` here would be misleading.
        let empty = tyc_resolve::ResolvedModule::default();
        // Open-code mid-keystroke — still gets keywords + builtins.
        let items = compute_completion_items(
            &empty,
            "def foo() -> \n",
            Position {
                line: 0,
                character: 13,
            },
        );
        let labels: std::collections::HashSet<String> =
            items.iter().map(|i| i.label.clone()).collect();
        assert!(labels.contains("let"), "missing `let` keyword: {labels:?}");
        assert!(
            labels.contains("print"),
            "missing `print` builtin: {labels:?}"
        );

        // In a from-import with no introspection available — empty is
        // correct, the important guarantee is *no panic*.
        let prefix = "from agent_framework import ";
        let src = format!("{prefix}\n");
        let _ = compute_completion_items(
            &empty,
            &src,
            Position {
                line: 0,
                character: prefix.len() as u32,
            },
        );
    }

    // The completion path is fed by the LSP every keystroke — including
    // when the buffer is mid-edit and doesn't parse. The Salsa
    // `resolved_module_arc` query returns an empty `ResolvedModule` on
    // parse failure (verified by `resolver_parse_error_yields_default_module`),
    // so our completion-after-`.` tests need source that parses cleanly.
    // We achieve that by ending the partial member with a real
    // identifier (e.g. `os.getcwd`) and positioning the cursor right
    // after the dot. The receiver-extraction logic uses byte offsets,
    // so the trailing identifier is invisible to the resolution path.

    #[test]
    fn completion_after_import_module_returns_stub_members() {
        // `import os` then `os.<cursor>getcwd()` — placing the cursor
        // immediately after the dot should surface curated stub members
        // (`getcwd`, `listdir`, …) and *only* those.
        let src = "\
import os

def f() -> None:
    let _x: str = os.getcwd()
";
        let (resolved, preprocessed) = parse_resolved(src);
        let needle = "os.getcwd()";
        let offset = preprocessed.find(needle).unwrap() + "os.".len();
        let position = byte_to_position(&preprocessed, offset);
        let items = compute_completion_items(&resolved, &preprocessed, position);
        let labels: std::collections::HashSet<String> =
            items.iter().map(|i| i.label.clone()).collect();
        assert!(labels.contains("getcwd"), "expected `getcwd`: {labels:?}");
        assert!(labels.contains("listdir"), "expected `listdir`: {labels:?}");
        assert!(labels.contains("path"), "expected `path`: {labels:?}");
        // Make sure we did NOT return the open-completion grab-bag — the
        // function `f`, the keyword `let`, and the builtin `print` should
        // all be absent because we're in a member-access context.
        assert!(!labels.contains("f"), "scope binding leaked: {labels:?}");
        assert!(!labels.contains("let"), "keyword leaked: {labels:?}");
        assert!(!labels.contains("print"), "builtin leaked: {labels:?}");
    }

    #[test]
    fn completion_after_alias_resolves_through_import_info() {
        // `import collections as c` then `c.deque(...)` — the alias `c`
        // must resolve back to the `collections` module so the popup
        // surfaces `deque`, `Counter`, etc.
        let src = "\
import collections as c

def f() -> None:
    let _q = c.deque()
";
        let (resolved, preprocessed) = parse_resolved(src);
        let needle = "c.deque()";
        let offset = preprocessed.find(needle).unwrap() + "c.".len();
        let position = byte_to_position(&preprocessed, offset);
        let items = compute_completion_items(&resolved, &preprocessed, position);
        let labels: std::collections::HashSet<String> =
            items.iter().map(|i| i.label.clone()).collect();
        assert!(labels.contains("deque"), "expected `deque`: {labels:?}");
        assert!(labels.contains("Counter"), "expected `Counter`: {labels:?}");
    }

    #[test]
    fn completion_after_submodule_dot_resolves_combined_path() {
        // `import os` then `os.path.join(...)` — joining the import root
        // with the dotted tail must look up `os.path` in the stub
        // registry and return *its* members.
        let src = "\
import os

def f() -> None:
    let _p: str = os.path.join(\"a\", \"b\")
";
        let (resolved, preprocessed) = parse_resolved(src);
        let needle = "os.path.join";
        let offset = preprocessed.find(needle).unwrap() + "os.path.".len();
        let position = byte_to_position(&preprocessed, offset);
        let items = compute_completion_items(&resolved, &preprocessed, position);
        let labels: std::collections::HashSet<String> =
            items.iter().map(|i| i.label.clone()).collect();
        assert!(labels.contains("join"), "expected `join`: {labels:?}");
        assert!(labels.contains("exists"), "expected `exists`: {labels:?}");
        // Crucially the parent module's members must NOT leak in.
        assert!(
            !labels.contains("getcwd"),
            "os leaked into os.path: {labels:?}"
        );
    }

    #[test]
    fn completion_after_unknown_receiver_returns_empty() {
        // `randomname.foo` where `randomname` isn't a known binding —
        // we return an empty list rather than the open-completion menu.
        // Emitting `let`, `print`, etc. as member completions after a
        // dot would be misleading.
        let src = "\
def f() -> None:
    let _x = randomname.foo()
";
        let (resolved, preprocessed) = parse_resolved(src);
        let needle = "randomname.foo";
        let offset = preprocessed.find(needle).unwrap() + "randomname.".len();
        let position = byte_to_position(&preprocessed, offset);
        let items = compute_completion_items(&resolved, &preprocessed, position);
        assert!(
            items.is_empty(),
            "expected empty completion, got: {labels:?}",
            labels = items.iter().map(|i| &i.label).collect::<Vec<_>>()
        );
    }

    #[test]
    fn completion_inside_from_import_surfaces_module_members() {
        // `from os import <cursor>` should surface `os`'s members
        // (e.g. `getcwd`) — exactly the case the user reported with
        // `from agent_framework import <cursor>`. Mid-edit the source
        // doesn't parse (Python's grammar requires at least one
        // imported name), so the LSP receives a default
        // `ResolvedModule` — the from-import detector reads from the
        // raw preprocessed text, not the AST, so it still fires.
        // Introspect is `None` here, so completion falls back to the
        // curated stdlib stubs (which include `os`).
        let preprocessed = "from os import \n";
        let resolved = tyc_resolve::ResolvedModule::default();
        let prefix = "from os import ";
        let pos = Position {
            line: 0,
            character: prefix.len() as u32,
        };
        let items = compute_completion_items(&resolved, preprocessed, pos);
        let labels: std::collections::HashSet<String> =
            items.iter().map(|i| i.label.clone()).collect();
        assert!(
            labels.contains("getcwd"),
            "from-import completion should surface `getcwd` from `os` stubs; got {labels:?}"
        );
        // Keywords / builtins must NOT leak into the import list —
        // they aren't valid imports.
        assert!(
            !labels.contains("let"),
            "Typhon keyword `let` should not appear in a from-import list"
        );
        assert!(
            !labels.contains("print"),
            "builtin `print` should not appear in a from-import list"
        );
    }

    #[test]
    fn fixup_resolves_source_with_trailing_dot() {
        // Simulates the mid-keystroke state: the file ends in `os.` and
        // doesn't parse cleanly. `try_fixup_and_resolve` should insert a
        // placeholder and re-resolve, exposing the `import os` binding.
        let src = "\
import os

def f() -> None:
    os.
";
        let prep = tyc_syntax::preprocess::preprocess(src);
        let offset = prep.python_source.find("    os.").unwrap() + "    os.".len();
        let position = byte_to_position(&prep.python_source, offset);
        let (patched, resolved) = try_fixup_and_resolve(&prep.python_source, position)
            .expect("fixup should succeed for `os.<cursor>`");
        assert!(
            !resolved.scopes.is_empty(),
            "expected non-empty scopes after fixup"
        );
        // Sanity: the placeholder is at the cursor position, not before.
        let cursor_in_patched = position_to_byte(&patched, position);
        assert_eq!(
            &patched[cursor_in_patched..cursor_in_patched + 1],
            "X",
            "placeholder should sit at the cursor offset"
        );
        // Running completion on the patched source should now surface the
        // stub members — `os` is visible through resolution.
        let items = compute_completion_items(&resolved, &patched, position);
        let labels: std::collections::HashSet<String> =
            items.iter().map(|i| i.label.clone()).collect();
        assert!(labels.contains("getcwd"), "expected `getcwd`: {labels:?}");
    }

    #[test]
    fn fixup_returns_none_when_not_after_dot() {
        // No trailing `.` at the cursor → no fix-up worth attempting.
        let src = "let _ = 1\n";
        let prep = tyc_syntax::preprocess::preprocess(src);
        let position = byte_to_position(&prep.python_source, prep.python_source.len());
        assert!(try_fixup_and_resolve(&prep.python_source, position).is_none());
    }

    #[test]
    fn introspection_takes_precedence_over_curated_stubs() {
        // When a venv-introspection callback is supplied, its result
        // wins over the curated stub registry. Verify by handing in a
        // fake callback that returns a single member with a distinctive
        // name and confirming it surfaces (instead of the curated `os`
        // member list).
        let src = "\
import os

def f() -> None:
    let _x = os.getcwd()
";
        let (resolved, preprocessed) = parse_resolved(src);
        let offset = preprocessed.find("os.getcwd").unwrap() + "os.".len();
        let position = byte_to_position(&preprocessed, offset);

        // Sanity: with no callback we hit the curated stubs path.
        let baseline = compute_completion_items(&resolved, &preprocessed, position);
        assert!(
            baseline.iter().any(|i| i.label == "getcwd"),
            "curated baseline should include getcwd"
        );

        // Now provide a callback that ignores the curated table and
        // returns a synthetic member.
        let stubbed = |module: &str| -> Option<Vec<CompletionItem>> {
            assert_eq!(module, "os", "callback should see resolved module path");
            Some(vec![CompletionItem {
                label: "from_introspection".to_owned(),
                kind: Some(CompletionItemKind::FUNCTION),
                detail: Some("synthetic() -> None".to_owned()),
                ..Default::default()
            }])
        };
        let items = compute_completion_items_with_introspection(
            &resolved,
            &preprocessed,
            position,
            Some(&stubbed),
        );
        let labels: std::collections::HashSet<String> =
            items.iter().map(|i| i.label.clone()).collect();
        assert!(
            labels.contains("from_introspection"),
            "expected introspection result: {labels:?}"
        );
        // Curated `getcwd` must NOT appear when introspection succeeded —
        // we don't want to mix the two sources or surface stale entries.
        assert!(
            !labels.contains("getcwd"),
            "introspection should suppress curated stub: {labels:?}"
        );
    }

    #[test]
    fn introspection_failure_falls_back_to_curated_stubs() {
        // If the introspection callback returns None (module not in
        // the venv, subprocess failure, etc.), we drop to the curated
        // stub table so the user still gets useful suggestions.
        let src = "\
import os

def f() -> None:
    let _x = os.getcwd()
";
        let (resolved, preprocessed) = parse_resolved(src);
        let offset = preprocessed.find("os.getcwd").unwrap() + "os.".len();
        let position = byte_to_position(&preprocessed, offset);

        let always_none = |_module: &str| -> Option<Vec<CompletionItem>> { None };
        let items = compute_completion_items_with_introspection(
            &resolved,
            &preprocessed,
            position,
            Some(&always_none),
        );
        let labels: std::collections::HashSet<String> =
            items.iter().map(|i| i.label.clone()).collect();
        assert!(
            labels.contains("getcwd"),
            "expected curated fallback: {labels:?}"
        );
    }

    #[test]
    fn completion_member_items_carry_signature_detail() {
        // The curated `detail` line from the stub should flow through as
        // the LSP `CompletionItem.detail` field — that's what the editor
        // renders next to the member name in the popup.
        let src = "\
import json

def f() -> None:
    let _v = json.loads(\"{}\")
";
        let (resolved, preprocessed) = parse_resolved(src);
        let needle = "json.loads";
        let offset = preprocessed.find(needle).unwrap() + "json.".len();
        let position = byte_to_position(&preprocessed, offset);
        let items = compute_completion_items(&resolved, &preprocessed, position);
        let loads = items
            .iter()
            .find(|i| i.label == "loads")
            .expect("loads completion present");
        let detail = loads.detail.as_deref().expect("loads has a signature");
        assert!(
            detail.contains("loads(s: str)"),
            "expected loads signature, got: {detail}"
        );
    }

    // ── Phase 4: code actions ────────────────────────────────────────────

    fn uri(s: &str) -> Uri {
        s.parse().unwrap()
    }

    fn unused_import_diag(line: u32, character: u32, length: u32) -> Diagnostic {
        Diagnostic {
            range: Range {
                start: Position { line, character },
                end: Position {
                    line,
                    character: character + length,
                },
            },
            severity: Some(DiagnosticSeverity::WARNING),
            code: Some(NumberOrString::String("tyc::unused_import".to_string())),
            code_description: None,
            source: Some("tyc".into()),
            // The real `tyc::unused_import` text. The fixture used to say
            // "unused import `os`", which no diagnostic ever produced — so the
            // code-action tests were exercising a message shape that does not
            // exist.
            message: "imported name 'os' is never used".to_string(),
            related_information: None,
            tags: None,
            data: None,
        }
    }

    #[test]
    fn code_action_offers_remove_for_unused_import() {
        let u = uri("file:///tmp/foo.ty");
        let text = "import os\nlet x: int = 1\n";
        let diag = unused_import_diag(0, 7, 2);
        let actions = compute_code_actions(&u, text, &[diag]);
        assert_eq!(actions.len(), 1, "expected one action");
        let CodeActionOrCommand::CodeAction(action) = &actions[0] else {
            panic!("expected CodeAction variant");
        };
        assert_eq!(action.title, "Remove unused import");
        assert_eq!(action.kind, Some(CodeActionKind::QUICKFIX));
        assert_eq!(action.is_preferred, Some(true));

        let edit = action.edit.as_ref().expect("edit set");
        let changes = edit.changes.as_ref().expect("changes set");
        let edits = changes.get(&u).expect("edits for our uri");
        assert_eq!(edits.len(), 1);
        // The edit must span the entire `import os\n` line so deleting it
        // removes the trailing newline too.
        assert_eq!(edits[0].new_text, "");
        assert_eq!(edits[0].range.start.line, 0);
        assert_eq!(edits[0].range.start.character, 0);
        assert_eq!(edits[0].range.end.line, 1);
        assert_eq!(edits[0].range.end.character, 0);
    }

    #[test]
    fn code_action_skips_multi_import_line() {
        // Regression for the Copilot/gemini review: `import os, sys`
        // with only `os` flagged must NOT produce a whole-line delete
        // — that would also drop the still-used `sys` import.
        let u = uri("file:///tmp/foo.ty");
        let text = "import os, sys\nlet x: int = 1\n";
        let diag = unused_import_diag(0, 7, 2);
        let actions = compute_code_actions(&u, text, &[diag]);
        assert!(
            actions.is_empty(),
            "multi-import line must NOT produce a whole-line quick-fix"
        );
    }

    #[test]
    fn code_action_skips_chained_statement_line() {
        // Regression for the gemini review: a line that chains a second
        // statement via `;` would have its second statement deleted
        // along with the import. Skip the quick-fix to stay safe.
        let u = uri("file:///tmp/foo.ty");
        let text = "import os; x = 1\n";
        let diag = unused_import_diag(0, 7, 2);
        let actions = compute_code_actions(&u, text, &[diag]);
        assert!(
            actions.is_empty(),
            "chained-statement line must NOT produce a whole-line quick-fix"
        );
    }

    #[test]
    fn code_action_offers_fix_for_simple_import_with_comment() {
        // Trailing `# comment` on the import line is OK to drop along
        // with the import — the comment was documenting the now-gone
        // import.
        let u = uri("file:///tmp/foo.ty");
        let text = "import os  # legacy\nlet x: int = 1\n";
        let diag = unused_import_diag(0, 7, 2);
        let actions = compute_code_actions(&u, text, &[diag]);
        assert_eq!(actions.len(), 1, "simple import + comment should fix");
    }

    #[test]
    fn quick_fix_never_deletes_a_line_that_is_not_the_named_import() {
        // The diagnostic's line indexes the *preprocessed* buffer while the
        // edit lands in the editor buffer, so any line-count change above the
        // import makes them disagree — and the quick-fix used to delete
        // whatever happened to be at that index. Silently removing a *used*
        // import is the worst thing a "safe" quick-fix can do.
        let text = "import os\nimport json\n\ndef main() -> None:\n    print(os.name)\n";

        // Diagnostic points at line 0 (`import os`) but names `json`: the
        // hint is stale, so the edit must target the real `import json` line.
        assert_eq!(resolve_unused_import_line(text, 0, "json"), Some(1));
        // A correct hint is used as-is.
        assert_eq!(resolve_unused_import_line(text, 1, "json"), Some(1));
        // A name that is not imported anywhere yields no edit at all.
        assert_eq!(resolve_unused_import_line(text, 0, "sys"), None);
        // Ambiguity yields no edit rather than a guess.
        let dupes = "import json\nimport json\n";
        assert_eq!(resolve_unused_import_line(dupes, 5, "json"), None);
    }

    #[test]
    fn import_line_binding_names() {
        assert!(import_line_binds("import os", "os"));
        assert!(import_line_binds("import os as o", "o"));
        assert!(!import_line_binds("import os as o", "os"));
        // `import a.b.c` binds the root name.
        assert!(import_line_binds("import a.b.c", "a"));
        assert!(!import_line_binds("import a.b.c", "c"));
        assert!(import_line_binds("from typing import Callable", "Callable"));
        assert!(import_line_binds("from typing import Callable as C", "C"));
        assert!(!import_line_binds("print(os)", "os"));
    }

    #[test]
    fn unused_import_name_is_read_from_the_message() {
        let diag = Diagnostic {
            message: "imported name 'json' is never used".to_string(),
            ..Default::default()
        };
        assert_eq!(unused_import_name(&diag).as_deref(), Some("json"));
        let other = Diagnostic {
            message: "something else entirely".to_string(),
            ..Default::default()
        };
        assert_eq!(unused_import_name(&other), None);
    }

    #[test]
    fn is_safe_single_import_line_classifications() {
        assert!(is_safe_single_import_line("import os"));
        assert!(is_safe_single_import_line("import os as o"));
        assert!(is_safe_single_import_line("from m import x"));
        assert!(is_safe_single_import_line("from m import x as y"));
        assert!(is_safe_single_import_line("  import os  "));
        assert!(is_safe_single_import_line("import os  # legacy"));
        // Unsafe shapes:
        assert!(!is_safe_single_import_line("import os, sys"));
        assert!(!is_safe_single_import_line("from m import x, y"));
        assert!(!is_safe_single_import_line("import os; x = 1"));
        assert!(!is_safe_single_import_line(""));
        assert!(!is_safe_single_import_line("x = 1"));
    }

    #[test]
    fn nth_line_content_handles_last_line_no_newline() {
        let text = "first\nsecond";
        assert_eq!(nth_line_content(text, 0), "first");
        assert_eq!(nth_line_content(text, 1), "second");
        assert_eq!(nth_line_content(text, 5), "");
    }

    #[test]
    fn code_action_ignores_unrelated_diagnostics() {
        let u = uri("file:///tmp/foo.ty");
        let text = "let x: int = 1\n";
        let mut diag = unused_import_diag(0, 0, 3);
        diag.code = Some(NumberOrString::String("tyc::type_mismatch".to_string()));
        let actions = compute_code_actions(&u, text, &[diag]);
        assert!(
            actions.is_empty(),
            "non-matching code must not produce actions"
        );
    }

    #[test]
    fn whole_line_range_handles_last_line_without_newline() {
        let text = "first\nsecond";
        let range = whole_line_range(text, 1);
        assert_eq!(range.start.line, 1);
        assert_eq!(range.start.character, 0);
        // Without a trailing newline the end position must clamp to the last
        // character on the line rather than overshooting to the next line.
        assert_eq!(range.end.line, 1);
        assert_eq!(range.end.character, 6);
    }

    #[test]
    fn render_hover_handles_unresolved_symbol() {
        let symbol = SymbolAtOffset {
            name: "mystery".to_owned(),
            span: (0, 7),
            definition: None,
            is_definition: false,
        };
        let body = render_hover(&symbol);
        assert!(body.contains("unresolved"), "got: {body}");
    }

    // ── diagnostic_source selection ───────────────────────────────────────────

    #[test]
    fn diagnostic_source_returns_original_for_invalid_question_op() {
        let original = "let x = y?";
        let preprocessed = "x = y_result";
        let err = TycError::invalid_question_op("bad use of ?", "f.ty", original, 8, 2);
        assert_eq!(
            diagnostic_source(&err, original, preprocessed),
            original,
            "InvalidQuestionOp diagnostics are anchored to the original Typhon source"
        );
    }

    #[test]
    fn diagnostic_source_returns_preprocessed_for_type_mismatch() {
        let original = "let x: int = \"hi\"";
        let preprocessed = "x: int = \"hi\"";
        let err = TycError::type_mismatch("int", "str", "f.ty", preprocessed, 0, 1);
        assert_eq!(
            diagnostic_source(&err, original, preprocessed),
            preprocessed,
            "TypeMismatch diagnostics are anchored to the preprocessed source"
        );
    }

    #[test]
    fn diagnostic_source_returns_preprocessed_for_unknown_name() {
        let original = "let y: str = z";
        let preprocessed = "y: str = z";
        let err = TycError::unknown_name("z", "f.ty", preprocessed, 9, 1);
        assert_eq!(
            diagnostic_source(&err, original, preprocessed),
            preprocessed,
            "UnknownName diagnostics are anchored to the preprocessed source"
        );
    }

    #[test]
    fn diagnostic_source_returns_original_for_lazy_usage() {
        // validate_lazy_usage runs against the raw Typhon source before any
        // sugar expansion, so its byte offsets refer to the editor buffer.
        let original = "lazy from os import path";
        let preprocessed = "from os import path";
        let err = TycError::lazy_usage("unsupported lazy form", "f.ty", original, 0, 24);
        assert_eq!(
            diagnostic_source(&err, original, preprocessed),
            original,
            "LazyUsage diagnostics are anchored to the original (pre-expansion) source"
        );
    }

    // ── tyc_error_to_lsp conversion ───────────────────────────────────────────

    #[test]
    fn tyc_error_to_lsp_returns_none_for_span_less_io_error() {
        let err = TycError::io("f.ty", &std::io::Error::other("disk full"));
        let result = tyc_error_to_lsp(&err, "source text", DiagnosticSeverity::ERROR);
        assert!(
            result.is_none(),
            "I/O errors have no source span so conversion should return None"
        );
    }

    #[test]
    fn tyc_error_to_lsp_returns_none_for_span_less_comptime_error() {
        let err = TycError::comptime("PORT", "missing env var");
        let result = tyc_error_to_lsp(&err, "source text", DiagnosticSeverity::ERROR);
        assert!(
            result.is_none(),
            "Comptime errors have no source span so conversion should return None"
        );
    }

    #[test]
    fn tyc_error_to_lsp_converts_type_mismatch_to_diagnostic() {
        let src = "let x: int = \"hi\"";
        let err = TycError::type_mismatch("int", "str", "f.ty", src, 0, 3);
        let result = tyc_error_to_lsp(&err, src, DiagnosticSeverity::ERROR);
        assert!(
            result.is_some(),
            "TypeMismatch should produce an LSP diagnostic"
        );
        let d = result.unwrap();
        assert_eq!(d.range.start.line, 0, "span starts on line 0");
        assert_eq!(d.range.start.character, 0, "span starts at column 0");
        assert_eq!(d.range.end.character, 3, "span end reflects length 3");
        assert!(
            d.message.contains("int") && d.message.contains("str"),
            "diagnostic message should mention both types"
        );
    }

    #[test]
    fn tyc_error_to_lsp_preserves_error_code() {
        let src = "let x: int = \"hi\"";
        let err = TycError::type_mismatch("int", "str", "f.ty", src, 0, 1);
        let d = tyc_error_to_lsp(&err, src, DiagnosticSeverity::ERROR).unwrap();
        assert!(
            matches!(&d.code, Some(NumberOrString::String(s)) if s == "tyc::type_mismatch"),
            "LSP diagnostic should carry the tyc::type_mismatch error code"
        );
    }

    #[test]
    fn tyc_error_to_lsp_sets_source_field() {
        let src = "let x: int = \"hi\"";
        let err = TycError::type_mismatch("int", "str", "f.ty", src, 0, 1);
        let d = tyc_error_to_lsp(&err, src, DiagnosticSeverity::WARNING).unwrap();
        assert_eq!(
            d.source.as_deref(),
            Some("tyc"),
            "LSP diagnostic source should be 'tyc'"
        );
    }

    #[test]
    fn tyc_error_to_lsp_multiline_span_maps_correctly() {
        // Span that starts at byte 4 (second line) in a two-line source.
        let src = "abc\ndef";
        let err = TycError::unknown_name("def", "f.ty", src, 4, 3);
        let d = tyc_error_to_lsp(&err, src, DiagnosticSeverity::ERROR).unwrap();
        assert_eq!(
            d.range.start.line, 1,
            "span should start on line 1 (second line)"
        );
        assert_eq!(d.range.start.character, 0, "span should start at column 0");
    }

    // ── resolved_module Salsa query ───────────────────────────────────────────

    #[test]
    fn resolved_module_query_exposes_bindings() {
        // `resolved_module_arc` must return a module with the declared binding.
        let db = TycDatabase::new();
        let file = SourceFile::new(&db, "test.ty".into(), "let x: int = 1\n".into());
        let resolved = resolved_module_arc(&db, file);
        let names: Vec<String> = resolved
            .module_scope()
            .bindings
            .iter()
            .map(|b| b.name.clone())
            .collect();
        assert!(
            names.contains(&"x".to_owned()),
            "resolved_module should expose the let binding; got {names:?}"
        );
    }

    #[test]
    fn resolved_module_query_unchanged_text_is_cached() {
        // After the first call, a second call with unchanged text must return
        // the same Arc (Salsa cache hit → pointer equality).
        let db = TycDatabase::new();
        let file = SourceFile::new(&db, "test.ty".into(), "let x: int = 1\n".into());
        let first = resolved_module_arc(&db, file);
        let second = resolved_module_arc(&db, file);
        assert!(
            Arc::ptr_eq(&first, &second),
            "unchanged file should return the same Arc from the Salsa cache"
        );
    }

    // ── Cross-module shape registry (F56 / F57) ──────────────────────────────

    /// Lay down a two-module project on disk and return `(tmpdir, src_dir)`.
    fn two_module_project() -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("thing.ty"), "pub class Thing:\n    a: int\n").unwrap();
        std::fs::write(
            src.join("main.ty"),
            "from thing import Thing\n\ndef main() -> None:\n    let t: Thing = Thing(a=1)\n    print(t.a)\n",
        )
        .unwrap();
        (tmp, src)
    }

    /// F57 — a sibling module that the client has open must be read from its
    /// live buffer, not from the (stale) bytes on disk. Before the fix, only
    /// the document currently being checked used its buffer; every other open
    /// document was overwritten with disk text, so an unsaved edit in module A
    /// produced phantom errors in module B.
    #[test]
    fn project_shapes_read_open_documents_not_disk() {
        let (_tmp, src) = two_module_project();
        let thing_path = src.join("thing.ty");

        let mut db = TycDatabase::new();
        let project_files: Arc<Mutex<HashMap<std::path::PathBuf, HashMap<String, SourceFile>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        // Control: nothing open → disk text, one field.
        let shapes = build_project_shapes_salsa(
            &mut db,
            &project_files,
            &src,
            &walk_of(&src),
            "src",
            "",
            "",
            &HashMap::new(),
        );
        let disk = &shapes["thing"].class_shapes["Thing"];
        assert!(disk.fields.contains_key("a"));
        assert!(
            !disk.fields.contains_key("b"),
            "disk copy of thing.ty has no `b` field"
        );

        // Now open `thing.ty` in the editor and add a field WITHOUT saving.
        let buffer = "pub class Thing:\n    a: int\n    b: int\n";
        let doc = SourceFile::new(
            &db,
            format!("file://{}", thing_path.display()),
            buffer.to_owned(),
        );
        let mut open_docs = HashMap::new();
        open_docs.insert(path_lookup_key(&thing_path), doc);

        let shapes = build_project_shapes_salsa(
            &mut db,
            &project_files,
            &src,
            &walk_of(&src),
            "src",
            "",
            "",
            &open_docs,
        );
        let live = &shapes["thing"].class_shapes["Thing"];
        assert!(
            live.fields.contains_key("b"),
            "the unsaved buffer's new field must reach the registry; got {:?}",
            live.field_order
        );
    }

    /// F56 — re-running the registry build with nothing changed must not
    /// invalidate `module_shapes_query`. Salsa's raw `set_text` is not
    /// value-comparing, so the unguarded re-upload this used to perform
    /// re-parsed every project file on every keystroke.
    #[test]
    fn project_shapes_rebuild_reuses_the_salsa_memo() {
        let (_tmp, src) = two_module_project();
        let mut db = TycDatabase::new();
        let project_files: Arc<Mutex<HashMap<std::path::PathBuf, HashMap<String, SourceFile>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let _ = build_project_shapes_salsa(
            &mut db,
            &project_files,
            &src,
            &walk_of(&src),
            "src",
            "",
            "",
            &HashMap::new(),
        );
        // Grab the handle the first pass registered, and the memo it produced.
        let handle = {
            let per_project = project_files.blocking_lock();
            per_project
                .values()
                .next()
                .expect("one project root registered")["thing"]
        };
        let before = module_shapes_query(&db, handle);

        // Second pass, identical on-disk text.
        let _ = build_project_shapes_salsa(
            &mut db,
            &project_files,
            &src,
            &walk_of(&src),
            "src",
            "",
            "",
            &HashMap::new(),
        );
        let after = module_shapes_query(&db, handle);
        assert!(
            Arc::ptr_eq(&before.0, &after.0),
            "an unchanged sibling module must stay a Salsa cache hit across \
             registry rebuilds"
        );

        // A genuine on-disk edit must still invalidate.
        std::fs::write(
            src.join("thing.ty"),
            "pub class Thing:\n    a: int\n    b: int\n",
        )
        .unwrap();
        let _ = build_project_shapes_salsa(
            &mut db,
            &project_files,
            &src,
            &walk_of(&src),
            "src",
            "",
            "",
            &HashMap::new(),
        );
        let edited = module_shapes_query(&db, handle);
        assert!(
            !Arc::ptr_eq(&before.0, &edited.0),
            "a real edit must invalidate the memo"
        );
        assert!(
            edited.class_shapes["Thing"].fields.contains_key("b"),
            "the re-run must observe the edited file"
        );
    }
}
