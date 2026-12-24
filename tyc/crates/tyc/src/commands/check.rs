//! `tyc check` — parse, resolve, and type-check without emitting code.
//!
//! Runs the full Phase-1 pipeline: pre-process → parse → resolve
//! (scopes + `val`/`var` enforcement + unknown-name diagnostics) → type
//! check (nominal types, non-null narrowing, argument-count and
//! argument-type checks). Diagnostics are rendered via miette.

use std::path::PathBuf;

use clap::Args;
use miette::{miette, Result};

use tyc_analyse::{
    analyse_purity, editor_lint_diagnostics, evaluate_comptime_in_source, purity_diagnostics,
};
use tyc_db::{check_file_with_imports, extract_shapes_for_path, TycDatabase};
use tyc_diagnostics::{Diagnostics, SanitisedDiagnostic, TycError};
use tyc_emit::{compare_modules, StubTestKind};
#[cfg(test)]
use tyc_resolve::check_unknown_modules;
use tyc_resolve::{check_unknown_modules_with, ImportVettingContext};
use tyc_syntax::preprocess::{
    compose_line_maps, expand_compound_question_headers, expand_gather_blocks, expand_go_calls,
    expand_inline_question_ops, expand_lazy_imports, expand_multiline_guards, expand_pipes,
    expand_question_ops, expand_sugar_mapped, expand_typed_let_unpack, expand_with_chains,
    preprocess, preprocess_mapped,
};

use crate::commands::util::{apply_strictness, collect_dty_files, collect_ty_files};
use crate::config::TyphonConfig;

/// Arguments for `tyc check`.
#[derive(Args, Debug)]
pub struct CheckArgs {
    /// `.ty` files or directories to check.
    #[arg(value_name = "PATH", default_value = ".")]
    pub paths: Vec<PathBuf>,

    /// Validate `.dty` stub files against the runtime modules they describe.
    ///
    /// Every `.dty` under the checked paths is parsed and type-checked, then
    /// its surface is diffed against its sibling `.ty` (preferred) or `.py`
    /// implementation. Findings surface as `tyc::stub_mismatch` at the
    /// `[strictness] stub-check` severity (default `"error"`). For a runtime
    /// comparison against the emitted `.pyi`, use `tyc stubtest`.
    #[arg(long)]
    pub stubs: bool,

    /// Suppress the trailing "checked N file(s)" success line. Errors and
    /// warnings still surface verbatim. Internal — used by `tyc run` to
    /// gate VM execution behind a successful check without spamming stdout.
    #[arg(skip)]
    pub quiet_success: bool,

    /// Build to a temporary directory and run Astral's `ty` over the emitted
    /// Python as a typeshed-backed second-stage checker (the same behaviour
    /// as `[checker] external = "ty"`, for a single invocation). Requires
    /// `ty` on `PATH`.
    #[arg(long)]
    pub with_ty: bool,
}

/// One project's share of a `tyc check` invocation (W4-06).
///
/// `tyc check <dir>` used to load one `typhon.toml` and put every file under
/// `<dir>` into one database, so two apps under a common parent saw each
/// other's modules: `tyc check examples/` reported 34 errors across apps that
/// are each clean on their own. A directory argument is now split at every
/// nested `typhon.toml`: each nested project is checked as if the user had run
/// `tyc check <that project>`, with its own config and database, and the files
/// that belong to no nested project keep the original behaviour.
#[derive(Debug, Clone)]
struct CheckScope {
    /// Where the `typhon.toml` search starts (the scope's first root).
    config_start: PathBuf,
    /// Files and directories to walk, as the user (or the partition) named them.
    roots: Vec<PathBuf>,
    /// Nested project directories whose files belong to another scope.
    exclude: Vec<PathBuf>,
}

impl CheckScope {
    /// `true` when `path` (as produced by walking one of `roots`) belongs to
    /// this scope rather than to a nested project.
    fn owns(&self, path: &std::path::Path) -> bool {
        !self.exclude.iter().any(|dir| path.starts_with(dir))
    }

    /// [`collect_ty_files`] over `root`, minus files of nested projects.
    fn ty_files(&self, root: &std::path::Path) -> Result<Vec<PathBuf>> {
        let mut files = collect_ty_files(root)?;
        files.retain(|f| self.owns(f));
        Ok(files)
    }

    /// [`collect_dty_files`] over `root`, minus files of nested projects.
    fn dty_files(&self, root: &std::path::Path) -> Result<Vec<PathBuf>> {
        let mut files = collect_dty_files(root)?;
        files.retain(|f| self.owns(f));
        Ok(files)
    }
}

/// The `typhon.toml` search start for a path argument: a file's directory, or
/// the directory itself.
fn config_start_for(path: Option<&PathBuf>) -> PathBuf {
    path.map(|p| {
        if p.is_file() {
            p.parent()
                .map(|d| d.to_path_buf())
                .unwrap_or_else(|| PathBuf::from("."))
        } else {
            p.clone()
        }
    })
    .unwrap_or_else(|| PathBuf::from("."))
}

/// Split `paths` into one scope per project (see [`CheckScope`]). Without any
/// nested `typhon.toml` this is the single scope `tyc check` always used.
fn partition_by_project(paths: &[PathBuf]) -> Result<Vec<CheckScope>> {
    let mut base = CheckScope {
        config_start: config_start_for(paths.first()),
        roots: paths.to_vec(),
        exclude: Vec::new(),
    };
    let mut nested_scopes: Vec<CheckScope> = Vec::new();
    for path in paths.iter().filter(|p| p.is_dir()) {
        let nested = crate::commands::util::nested_project_dirs(path)?;
        for dir in &nested {
            if nested_scopes.iter().any(|s| s.roots[0] == *dir) {
                continue;
            }
            nested_scopes.push(CheckScope {
                config_start: dir.clone(),
                roots: vec![dir.clone()],
                exclude: nested
                    .iter()
                    .filter(|other| *other != dir && other.starts_with(dir))
                    .cloned()
                    .collect(),
            });
        }
        base.exclude.extend(nested);
    }
    if nested_scopes.is_empty() {
        return Ok(vec![base]);
    }
    // Keep the outer scope only when something is left in it once the nested
    // projects are carved out — `tyc check apps/` over a directory of
    // projects has no loose files of its own.
    let mut scopes = Vec::new();
    let base_has_files = base.roots.iter().any(|root| {
        base.ty_files(root).is_ok_and(|f| !f.is_empty())
            || base.dty_files(root).is_ok_and(|f| !f.is_empty())
    });
    if base_has_files {
        scopes.push(base);
    }
    scopes.extend(nested_scopes);
    Ok(scopes)
}

/// What one [`CheckScope`] produced, for the combined summary line.
#[derive(Default)]
struct ScopeOutcome {
    file_count: usize,
    error_count: usize,
    warning_count: usize,
    error_codes: std::collections::HashSet<String>,
    unintrospectable_fatal: bool,
}

pub fn run(args: CheckArgs) -> Result<()> {
    let scopes = partition_by_project(&args.paths)?;
    let mut total = ScopeOutcome::default();
    for scope in &scopes {
        let outcome = check_scope(&args, scope)?;
        total.file_count += outcome.file_count;
        total.error_count += outcome.error_count;
        total.warning_count += outcome.warning_count;
        total.error_codes.extend(outcome.error_codes);
        total.unintrospectable_fatal |= outcome.unintrospectable_fatal;
    }
    let file_count = total.file_count;

    if total.error_count > 0 {
        let unique = total.error_codes.len();
        return Err(miette!(
            "{} error{} ({} unique code{}) in {} file{}{}",
            total.error_count,
            if total.error_count == 1 { "" } else { "s" },
            unique,
            if unique == 1 { "" } else { "s" },
            file_count,
            if file_count == 1 { "" } else { "s" },
            if total.warning_count > 0 {
                format!(" and {} warning(s)", total.warning_count)
            } else {
                String::new()
            },
        ));
    }

    // `[strictness] unintrospectable-dependency = "error"` escalates a
    // skipped third-party check into a hard failure (already reported above).
    if total.unintrospectable_fatal {
        return Err(miette!(
            "declared dependencies could not be introspected (see message above); \
             failing because `[strictness] unintrospectable-dependency = \"error\"`"
        ));
    }

    if file_count == 0 {
        // Checking nothing is a failure (W4-15): an empty directory or a
        // mistyped / `.py`-only path used to exit 0, so CI went green
        // without checking anything. The hint (FINDINGS #39) names what was
        // looked for and the `--stubs` path, since a directory of `.dty`
        // files without `.ty` siblings is not picked up by default.
        let display_paths: Vec<String> = args
            .paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let joined = if display_paths.is_empty() {
            ".".to_owned()
        } else {
            display_paths.join(", ")
        };
        return Err(miette!(
            "no checkable files in {joined}: looked for `.ty` source files. \
             To check stubs recursively, run `tyc check --stubs {joined}`; \
             to check a single `.dty` stub pass it directly."
        ));
    }

    if !args.quiet_success {
        if total.warning_count > 0 {
            println!(
                "checked {} file(s) — {} warning(s)",
                file_count, total.warning_count
            );
        } else {
            println!("checked {} file(s) — no errors", file_count);
        }
    }
    Ok(())
}

/// Check one [`CheckScope`] with its own config and database, render its
/// diagnostics, and report the counts. Errors in the scope are returned as
/// counts, not as `Err`, so every scope is checked before `run` fails.
fn check_scope(args: &CheckArgs, scope: &CheckScope) -> Result<ScopeOutcome> {
    // Load strictness config from `typhon.toml`, anchoring the search to the
    // scope's first path (or CWD when none is provided) so that
    // `tyc check path/to/project` uses that project's config, not the caller's.
    let config_start = scope.config_start.clone();
    let (config, has_project_config, project_root) = match TyphonConfig::load(&config_start) {
        // `TyphonConfig::load` walks ancestors searching for `typhon.toml`,
        // so the returned path may live in a parent of `config_start`. The
        // venv-introspection step below needs the *project root* (the
        // directory containing `typhon.toml`), not the subdir the user ran
        // `tyc check` against.
        Ok(Some((path, cfg))) => {
            // `path.parent()` returns `Some("")` for a bare
            // `"typhon.toml"` (the relative case when `tyc check` is
            // invoked from the project root). An empty PathBuf is a
            // valid Rust value but downstream subprocess spawns that
            // pass it as `current_dir` fail with ENOENT — degrade to
            // `"."` so the parent's CWD is inherited instead.
            let root = path
                .parent()
                .map(|p| p.to_path_buf())
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| PathBuf::from("."));
            (cfg, true, root)
        }
        Ok(None) => (TyphonConfig::default(), false, PathBuf::from(".")),
        Err(e) => return Err(miette!("{e}")),
    };
    crate::commands::util::apply_comptime_env_policy(&config);
    if has_project_config {
        crate::commands::build::refuse_src_symlink_outside_project(
            &project_root.join(&config.project.src),
            &project_root,
        )?;
    }

    let mut diags = Diagnostics::new();
    let mut file_count = 0usize;
    let mut db = TycDatabase::new();
    // B15 (Finding 1): the diagnostic line-remap for `impl Alias:`-over-
    // sealed-union distributions needs the *recorded* set of synthesised
    // header lines to tell a real, user-authored adjacent `impl A:` /
    // `impl B:` pair apart from a synthetic distribution. The renderer only
    // holds each diagnostic's embedded source, so we capture the
    // preprocessor's `impl_distributed_lines` here — keyed by the same path
    // string the diagnostics carry — and hand the map to the render loop,
    // which prefers it over the (sound but less precise) text re-derivation.
    let mut distributed_by_path: std::collections::HashMap<String, Vec<usize>> =
        std::collections::HashMap::new();

    // FINDINGS #79: build the set of dotted module names contained in the
    // project so the per-file unknown-module check can resolve sibling
    // imports without falsely flagging them. `extra_modules` adds
    // typhon.toml-declared dependencies; users who manage deps directly
    // through `uv`/`pip` can still bypass the check by listing the
    // package in `typhon.toml`.
    //
    // When no `typhon.toml` is found the check is skipped entirely: a
    // standalone `.ty` file being checked outside a project context should
    // not be penalised for importing third-party packages that happen not to
    // be listed anywhere.
    let project_modules = collect_project_modules(scope, &config.project.src);
    // Declared dependency names (extras / markers stripped), plus the
    // top-level modules each declared distribution really provides.
    //
    // The shared resolver (`tyc_venv::resolve_import_roots`) reads installed
    // metadata — `top_level.txt`, `RECORD`, egg-info manifests, editable
    // `.pth` paths and finder modules, stub-only `-stubs` packages, PEP 420
    // namespace packages — from the project's venv, and falls back to a
    // table of well-known mismatches when a distribution is not installed.
    // So `pydantic-ai-slim` → `pydantic_ai`, `beautifulsoup4` → `bs4`,
    // `google-cloud-storage` → `google` all resolve, while an *undeclared*
    // package that happens to be in a local venv still does not quietly pass
    // `tyc check`: reproducibility wins over convenience.
    let mut extra_modules: Vec<String> = config
        .dependencies
        .keys()
        .chain(config.dev_dependencies.keys())
        .map(|k| tyc_venv::dependency_name(k).to_owned())
        .collect();
    if has_project_config {
        extra_modules.extend(tyc_venv::resolve_import_roots(
            &project_root,
            config
                .dependencies
                .keys()
                .chain(config.dev_dependencies.keys())
                .map(String::as_str),
        ));
    }
    extra_modules.sort();
    extra_modules.dedup();
    // Build the import-vetting HashSets exactly once; the per-file
    // unknown-module pass reuses them via `check_unknown_modules_with`.
    let vetting_ctx = tyc_resolve::ImportVettingContext::new(&project_modules, &extra_modules)
        .with_python_target(python_target_u8(&config.python.target).unwrap_or((3, 13)));

    // Project-wide shape registry: dotted module name → public class /
    // function shapes the module exports. Built once before the per-file
    // check loop so cross-module constructor / method arity validation
    // can resolve a `from foo import ApiClient` against the `foo`
    // module's `class ApiClient: api_key: str` declaration.
    //
    // `.dty` stubs and `.ty` source contribute on equal footing — both
    // declare the Typhon-level surface, and the stub is the source of
    // truth when both forms exist (the latter inserted second by
    // iteration loses the `or_insert` race intentionally).
    // `path_to_dotted` matches `src_root` by single-component
    // equality, so pass the *basename* of the configured src
    // directory. A `[project] src = "app/src"` setting would
    // otherwise fall back to a basename-only dotted name and break
    // cross-module shape lookup. FINDINGS — copilot review of
    // v0.2.0.
    let src_root_name = std::path::Path::new(&config.project.src)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&config.project.src)
        .to_owned();
    let mut shape_map = collect_project_shapes(scope, &src_root_name);
    // Aggregate `pub *` package facades into their __init__ shape so a
    // downstream `from <pkg> import X` resolves through the facade the
    // same way it does at build time. Without this, cross-module flow
    // through a facade loses sealed-union variant lists, class shapes,
    // function signatures, and interfaces — surfacing as misleading
    // diagnostics like `tyc::missing_return` on a match the
    // exhaustiveness checker accepted. (Bug 2 from v0.9.0 stress.)
    {
        let mut all_paths: Vec<PathBuf> = Vec::new();
        for root in &scope.roots {
            if let Ok(files) = scope.ty_files(root) {
                all_paths.extend(files);
            }
            // `.dty` stubs participate in the shape map on equal footing
            // with `.ty` (stubs win), so the aggregation pass needs to
            // see them too — otherwise a `pub *` facade implemented as
            // `__init__.dty` or a sibling `.dty` module wouldn't be
            // re-exported. (Copilot PR review on check.rs.)
            if let Ok(files) = scope.dty_files(root) {
                all_paths.extend(files);
            }
        }
        crate::commands::util::aggregate_pub_star_shapes(
            &mut shape_map,
            &all_paths,
            &src_root_name,
        );
    }
    // Seed compiler-bundled stubs for popular third-party libraries (httpx, …)
    // that venv introspection can't recover. Gap-fill only (project stubs win)
    // and before venv enrichment, so a bundled module is both shaped and exempt
    // from the `unintrospectable-dependency` warning.
    tyc_db::seed_bundled_stubs(&mut shape_map);

    // Resolved source directory for the `tyc::stdlib_module_shadow`
    // gating below. We canonicalise once here so the per-file check
    // does one syscall (the file's parent) instead of two.
    // Canonicalisation fails when the path doesn't exist; in that case
    // we fall back to the joined-but-unresolved path so the check
    // degrades gracefully (it'll just under-match rather than panic).
    let src_dir = project_root.join(&config.project.src);
    let src_dir_canon = src_dir.canonicalize().unwrap_or(src_dir);
    let src_root_is_package = has_project_config && super::build::is_package_root(&src_dir_canon);
    // W4-16: settings that are accepted but cannot take effect.
    if has_project_config {
        for advisory in config.advisories(false) {
            eprintln!(
                "warning: {}: {advisory}",
                project_root.join("typhon.toml").display()
            );
        }
    }
    // W4-12: `typhon_runtime` is reserved for the runtime `tyc build`
    // generates. Whether the build would break depends on the desugared
    // program, which `tyc check` does not produce, so `check` only warns.
    if has_project_config {
        if let Some(user_runtime) = super::reserved::user_runtime(&src_dir_canon) {
            eprintln!(
                "{:?}",
                super::reserved::reserved_warning(&user_runtime, false)
            );
        }
    }

    // Venv-introspection enrichment: shell to the project's
    // `.venv/bin/python` and ask `inspect.signature` for the real
    // parameter list of every third-party class / free function the
    // project imports. Without this, `from agent_framework import
    // Agent; Agent(name="x")` would silently pass `tyc check` even
    // when `Agent.__init__` requires a `client` kwarg — the runtime
    // would catch it with `TypeError: missing 1 required positional
    // argument: 'client'`. Skipped when no `typhon.toml` is found
    // (standalone-file mode) or when no allow-listed top-level
    // packages exist.
    let mut unintrospectable_deps: Vec<String> = Vec::new();
    if has_project_config {
        let project_module_set: std::collections::HashSet<String> =
            project_modules.iter().cloned().collect();
        let allowed_top_level: std::collections::HashSet<String> = extra_modules
            .iter()
            .map(|m| m.split('.').next().unwrap_or(m).to_owned())
            .collect();
        // The scope's own `.ty` files, not its roots: a root may hold
        // nested projects whose imports are not this project's.
        let mut scan_files: Vec<PathBuf> = Vec::new();
        for root in &scope.roots {
            if let Ok(files) = scope.ty_files(root) {
                scan_files.extend(files);
            }
        }
        unintrospectable_deps = tyc_venv::enrich_project_shapes_with_venv(
            &scan_files,
            &project_root,
            &project_module_set,
            allowed_top_level,
            &mut shape_map,
        );
    }
    // Surface declared dependencies that couldn't be introspected so their
    // skipped third-party checks are visible rather than silently passing.
    // Gated on `!quiet_success` so `tyc run`'s internal check gate stays
    // quiet. `"error"` severity escalates to a check failure below.
    let unintrospectable_fatal = !args.quiet_success
        && tyc_venv::report_unintrospectable_dependencies(
            &unintrospectable_deps,
            &config.strictness.unintrospectable_dependency,
        );
    let project_shapes = std::sync::Arc::new(shape_map);

    for root in &scope.roots {
        let ty_files = scope.ty_files(root)?;

        // FINDINGS #39: when the user points `tyc check` at a single
        // `.dty` stub file (e.g. `tyc check lib.dty`), the
        // `.ty`-only collector silently returns an empty list and the
        // run reports "checked 0 file(s)" with no explanation. Detect
        // that case here and check the stub directly — this is the
        // sensible default for a single-file invocation, even without
        // `--stubs` (the flag scopes to *recursive stub discovery*
        // inside a directory tree).
        let direct_dty: Vec<PathBuf> = if ty_files.is_empty()
            && root.is_file()
            && root.extension().is_some_and(|e| e == "dty")
        {
            vec![root.clone()]
        } else {
            Vec::new()
        };

        // Pre-load every file into memory so the pub-star collision
        // pass can see the whole source tree at once, and the per-file
        // loop below pulls from this cache rather than hitting the
        // filesystem twice. `io_errors` carries (path, error) pairs
        // for paths that failed to read so the per-file loop can
        // emit the same `TycError::io` diagnostic it always did.
        // Review thread copilot on PR #147.
        let mut all_sources: Vec<(PathBuf, String)> = Vec::new();
        let mut io_errors: std::collections::HashMap<PathBuf, std::io::Error> =
            std::collections::HashMap::new();
        for path in ty_files.iter().chain(direct_dty.iter()) {
            match std::fs::read_to_string(path) {
                Ok(s) => all_sources.push((path.clone(), s)),
                Err(e) => {
                    io_errors.insert(path.clone(), e);
                }
            }
        }
        let source_lookup: std::collections::HashMap<PathBuf, String> = all_sources
            .iter()
            .map(|(p, s)| (p.clone(), s.clone()))
            .collect();

        // B28: detect `pub *` name collisions and `pub *` misplaced
        // outside `__init__.ty` across the whole file set BEFORE the
        // per-file check loop. Without this, name collisions only
        // surface during `tyc build` and CI gates running `tyc check`
        // silently pass.
        let (pub_star_errors, pub_star_advice) =
            super::build::detect_pub_star_diagnostics(&all_sources);
        for err in pub_star_errors {
            diags.push_error(err);
        }
        for adv in pub_star_advice {
            diags.push_warning(adv);
        }

        for path in ty_files.into_iter().chain(direct_dty.into_iter()) {
            file_count += 1;

            let source = match source_lookup.get(&path) {
                Some(s) => s.clone(),
                None => {
                    let err = io_errors
                        .get(&path)
                        .expect("source absent from cache must have an io_errors entry");
                    diags.push_error(TycError::io(path.to_string_lossy().into_owned(), err));
                    continue;
                }
            };

            let path_key = path.to_string_lossy().into_owned();
            record_distributed_lines(&mut distributed_by_path, &path_key, &source);
            let file_diags =
                check_file_with_imports(&mut db, path_key, source.clone(), &project_shapes);
            diags.extend(file_diags);

            // R2-4: warn if the module name collides with a Python
            // stdlib module. Only fires when a `typhon.toml` is present —
            // standalone-file checks skip the warning (no `build/` will
            // be emitted, so the runtime collision can't happen). The
            // check also only fires for files at the top of the source
            // tree — nested files lower into a sub-package whose
            // emitted `.py` is not on `sys.path` and so cannot
            // intercept stdlib imports.
            if has_project_config {
                if let Some(warning) = check_stdlib_module_shadow(&path, &source, &src_dir_canon) {
                    diags.push_warning(warning);
                }
                // Relative imports that escape the source root (`from ..x
                // import …` from a top-level module) crash at import time;
                // surface them at check time rather than letting `tyc build`
                // emit Python that fails on the first import.
                let depth_path = path.canonicalize().unwrap_or_else(|_| path.clone());
                if let Some(depth) = super::build::module_depth_below(&depth_path, &src_dir_canon) {
                    let depth = depth + usize::from(src_root_is_package);
                    for (snippet, offset, length) in
                        super::build::scan_overdeep_relative_imports(&source, depth)
                    {
                        diags.push_warning(TycError::orphan_py_import(
                            snippet,
                            path.to_string_lossy().into_owned(),
                            source.clone(),
                            offset,
                            length,
                        ));
                    }
                }
            }

            // Run comptime + purity + (optionally) unknown-module
            // diagnostics in one pass so the preprocess+parse cycle is
            // only done once per file instead of once per analysis. On
            // 100-LOC files this is a small win, but on larger trees
            // it adds up — each preprocess walks the full source and
            // each `parse_module` call rebuilds the ruff AST.
            // Resolve the optimise-gated `auto-parallel` knob the same way
            // `TyphonConfig::resolve_optimise` would (level 1 flips its default
            // on) without mutating the loaded config, so the
            // `parallel_opportunity` advice stays silent when the rewrite is
            // already enabled.
            let auto_parallel = config
                .strictness
                .auto_parallel
                .unwrap_or(config.optimise.level >= 1);
            let analysis_diags = run_secondary_passes(
                &path.to_string_lossy(),
                &source,
                has_project_config.then_some(&vetting_ctx),
                tyc_analyse::LintOptions {
                    allow_secret_comptime: config.strictness.allow_secret_comptime,
                    suggest_gather: config.strictness.suggest_gather,
                    suggest_perf: config.strictness.suggest_perf,
                    suggest_parallel: config.strictness.suggest_parallel,
                    free_threaded: config.python.free_threaded,
                    auto_parallel,
                    auto_parallel_reductions: config.strictness.auto_parallel_reductions,
                    parallel_min_size: config.strictness.parallel_min_size,
                    python_target: python_target_u8(&config.python.target),
                },
            );
            diags.extend(analysis_diags);
            diags.extend(check_source_hygiene(&path.to_string_lossy(), &source));
            // `lazy from` is stripped by the preprocessor, so its target
            // gate reads the `.ty` text.
            if let Some((major, minor)) = python_target_u8(&config.python.target) {
                diags.extend(tyc_analyse::lazy_from_target_diagnostics(
                    &path.to_string_lossy(),
                    &source,
                    major,
                    minor,
                ));
            }
        }

        // `--stubs`: parse + type-check every `.dty` stub, then compare its
        // surface API against the sibling `.ty` (or `.py`) implementation
        // module.  Mismatches are reported through the standard diagnostics
        // channel so CI treats them like any other check error.
        if args.stubs {
            for path in scope.dty_files(root)? {
                file_count += 1;
                let source = match std::fs::read_to_string(&path) {
                    Ok(s) => s,
                    Err(e) => {
                        diags.push_error(TycError::io(path.to_string_lossy().into_owned(), &e));
                        continue;
                    }
                };
                let path_key = path.to_string_lossy().into_owned();
                record_distributed_lines(&mut distributed_by_path, &path_key, &source);
                let file_diags =
                    check_file_with_imports(&mut db, path_key, source.clone(), &project_shapes);
                diags.extend(file_diags);

                // R2-4: same stdlib-name shadow check for `.dty` stubs
                // (the implementation module they describe is emitted
                // under the same stem). Gated on `has_project_config`
                // to match the `.ty` branch above — a standalone
                // `tyc check --stubs path/to/types.dty` outside a
                // project context emits no `build/` so the runtime
                // collision can't happen. PR #129 copilot review.
                if has_project_config {
                    if let Some(warning) =
                        check_stdlib_module_shadow(&path, &source, &src_dir_canon)
                    {
                        diags.push_warning(warning);
                    }
                }

                // Find the implementation module by stem.  Prefer a sibling
                // `.ty` (Typhon source) over a `.py` (raw Python) so users
                // can stub a Typhon module without also writing Python.
                let impl_path = path
                    .with_extension("ty")
                    .exists()
                    .then(|| path.with_extension("ty"))
                    .or_else(|| {
                        let py = path.with_extension("py");
                        py.exists().then_some(py)
                    });
                let Some(impl_path) = impl_path else {
                    // No implementation file located — stub stands alone, no
                    // diff possible.  This is intentional for downstream
                    // libraries the user is describing for type-checkers.
                    continue;
                };
                let impl_source = match std::fs::read_to_string(&impl_path) {
                    Ok(s) => s,
                    Err(e) => {
                        diags
                            .push_error(TycError::io(impl_path.to_string_lossy().into_owned(), &e));
                        continue;
                    }
                };

                match diff_stub_against_impl(&source, &impl_source) {
                    Ok(findings) => {
                        for finding in findings {
                            let label = match finding.kind {
                                StubTestKind::MissingInImpl => "missing in implementation",
                                StubTestKind::MissingInStub => "missing in stub",
                                StubTestKind::SignatureMismatch => "signature mismatch",
                            };
                            // Push as a warning so that `apply_strictness`
                            // can promote it to an error (`stub-check =
                            // "error"`, the default), keep it as a warning
                            // (`"warn"`), or drop it (`"off"`).
                            diags.push_warning(TycError::stub_mismatch(
                                format!("{label}: {}", finding.message),
                                path.to_string_lossy().into_owned(),
                                source.clone(),
                                0,
                                1,
                            ));
                        }
                    }
                    Err(e) => {
                        diags.push_warning(TycError::stub_mismatch(
                            format!("could not diff stub against implementation: {e}"),
                            path.to_string_lossy().into_owned(),
                            source.clone(),
                            0,
                            1,
                        ));
                    }
                }
            }
        }
    }

    // Apply strictness rules (e.g. promote unused-import warnings to errors).
    let mut diags = apply_strictness(diags, &config);
    // Remove duplicate diagnostics that can arise when multiple files share
    // an error root (e.g. a repeated definition across passes).
    diags.dedup();

    render_diagnostics(&diags, &distributed_by_path);

    let outcome = ScopeOutcome {
        file_count,
        error_count: diags.error_count(),
        warning_count: diags.warning_count(),
        error_codes: error_codes(diags.errors()),
        unintrospectable_fatal,
    };
    if diags.has_errors() || unintrospectable_fatal {
        return Ok(outcome);
    }

    // `--with-ty`: the Typhon check passed; now build to a throwaway
    // directory and run Astral's `ty` over the emitted Python as a
    // typeshed-backed second stage. `tyc check` is normally emit-free, so
    // this opts into a one-shot build (the build's own `--with-ty` hook
    // runs `ty` and re-attributes diagnostics to the `.ty` source).
    if args.with_ty {
        if !has_project_config {
            eprintln!(
                "warning: --with-ty needs a project (typhon.toml) to build and check; skipping"
            );
        } else {
            let td = tempfile::tempdir()
                .map_err(|e| miette!("failed to create temp build dir for --with-ty: {e}"))?;
            crate::commands::build::run_scratch(crate::commands::build::BuildArgs {
                path: project_root.clone(),
                out: Some(crate::commands::build::temporary_output(
                    td.path(),
                    &project_root,
                    &config,
                )),
                no_format: true,
                check: false,
                no_sync: true,
                with_ty: true,
                optimise: false,
                source_label: None,
            })?;
        }
    }
    Ok(outcome)
}

/// Capture the preprocessor's recorded `impl_distributed_lines` for
/// `source` under `path_key`, for the B15 diagnostic line-remap (Finding
/// 1). Only files that actually carry an `impl`/`extend` block can have a
/// non-empty distributed set, so the (otherwise wasted) extra preprocess
/// is skipped for the overwhelmingly common case. An empty entry is still
/// recorded so the renderer can distinguish "checked, nothing distributed"
/// (use recorded → no remap) from "no metadata" (fall back to
/// re-derivation).
fn record_distributed_lines(
    map: &mut std::collections::HashMap<String, Vec<usize>>,
    path_key: &str,
    source: &str,
) {
    // Recognise both the non-generic `impl ` / `extend ` headers and the
    // generic `impl[T,…] ` / `extend[T,…] ` forms (mirroring
    // `expand_impl_sealed_unions` in tyc-syntax). A bare `contains("impl ")`
    // would miss a buffer whose impl headers are ALL generic (`impl[T] Tree[T]:`
    // has no `impl ` with a trailing space), skipping the preprocess and
    // recording an empty distributed set — which then disables the B15 remap
    // for generic distributions (their 2nd+ variant diagnostics would render
    // past EOF).
    let carries_impl_or_extend = source.contains("impl ")
        || source.contains("extend ")
        || source.contains("impl[")
        || source.contains("extend[");
    let lines = if carries_impl_or_extend {
        preprocess(source).impl_distributed_lines
    } else {
        Vec::new()
    };
    map.insert(path_key.to_owned(), lines);
}

/// Render every diagnostic in `diags`, grouping by source file (so CI
/// logs cluster related errors instead of interleaving by phase) and
/// printing a per-code tally + `tyc explain` hint at the end. The
/// previous renderer fired errors in the order they were collected,
/// which scattered findings across files on multi-file projects.
fn render_diagnostics(
    diags: &Diagnostics,
    distributed_by_path: &std::collections::HashMap<String, Vec<usize>>,
) {
    use miette::Diagnostic;

    // Group by `(severity, file)` so a warning in foo.ty doesn't get
    // sandwiched between errors in bar.ty. Severity buckets stay in
    // a fixed order: warnings first (advisory, easy to skim past),
    // errors last (immediately visible above the summary line).
    let warnings_by_file = group_by_file(diags.warnings());
    let errors_by_file = group_by_file(diags.errors());

    // FINDINGS #32: hand each diagnostic to a `SanitisedDiagnostic`
    // wrapper before rendering so synthetic preprocess output
    // (`class __typhon_impl_Foo(object):`, `from typhon_runtime
    // import …`, the `?`-operator scaffolding) doesn't leak into the
    // user-facing source listing. The wrapper preserves every other
    // miette field — code, severity, labels, help — so the diagnostic
    // reads identically apart from the cleaned source pane.
    //
    // Sanitise once per file: every diagnostic in `items` carries the
    // same embedded source, so computing it per-diagnostic is
    // O(n_diags × file_size) work. Compute once for the file group and
    // clone the cleaned `NamedSource` into each wrapper.
    // Render each diagnostic with the severity of the bucket it was reported
    // in: a variant whose derive says `Error` but that was reported as a
    // warning (a `[strictness]` knob at "warn", a mutation caught by its
    // handler) otherwise drew the error marker under "warnings".
    let render_group = |label: &str,
                        severity: miette::Severity,
                        groups: &[(String, Vec<&TycError>)]| {
        for (file, items) in groups {
            eprintln!("── {} in {} ──", label, file);
            // Keyed by the buffer each diagnostic actually carries — see
            // `SanitisedSourceCache`. Reusing the first diagnostic's source
            // for the whole file rendered remapped spans against
            // preprocessed text.
            let mut cache = tyc_diagnostics::SanitisedSourceCache::new();
            // Prefer the preprocessor's RECORDED distributed-impl lines for
            // this file (B15 / Finding 1). When the map has no entry — e.g.
            // the diagnostic's path string didn't match any checked file —
            // fall back to `wrap_with_source`, whose text re-derivation is a
            // sound (if marginally less precise) signal, never leaving a
            // render path with no distributed-line data.
            let recorded = distributed_by_path.get(file);
            for d in items {
                let wrapped = match (cache.get(d), recorded) {
                    (Some(src), Some(lines)) => {
                        SanitisedDiagnostic::wrap_with_source_and_distributed(
                            (*d).clone(),
                            src,
                            lines,
                        )
                    }
                    (Some(src), None) => SanitisedDiagnostic::wrap_with_source((*d).clone(), src),
                    (None, _) => SanitisedDiagnostic::wrap((*d).clone()),
                }
                .with_severity(severity);
                eprintln!("{:?}", miette::Report::new_boxed(Box::new(wrapped)));
            }
        }
    };
    render_group("warnings", miette::Severity::Warning, &warnings_by_file);
    render_group("errors", miette::Severity::Error, &errors_by_file);

    // Per-code tally + `tyc explain` hint. Only emitted when the file
    // produced at least one diagnostic — silence on clean runs.
    if diags.error_count() + diags.warning_count() == 0 {
        return;
    }
    let mut counts: std::collections::BTreeMap<String, (usize, usize)> =
        std::collections::BTreeMap::new();
    for e in diags.errors() {
        let code = e.code().map(|c| c.to_string()).unwrap_or_default();
        counts.entry(code).or_default().0 += 1;
    }
    for w in diags.warnings() {
        let code = w.code().map(|c| c.to_string()).unwrap_or_default();
        counts.entry(code).or_default().1 += 1;
    }
    eprintln!();
    eprintln!("── summary ──");
    for (code, (errs, warns)) in &counts {
        let display_code = if code.is_empty() {
            "(uncoded)"
        } else {
            code.as_str()
        };
        match (errs, warns) {
            (0, w) => eprintln!("  {} warning(s): {}", w, display_code),
            (e, 0) => eprintln!("  {} error(s):   {}", e, display_code),
            (e, w) => eprintln!("  {} error(s) + {} warning(s): {}", e, w, display_code),
        }
    }
    // Surface the `tyc explain` workflow: most users don't realise the
    // CLI bundles the docs catalogue, so the URL in the rendered
    // miette output goes unclicked.
    let first_code = counts
        .keys()
        .find(|c| !c.is_empty())
        .map(|c| c.trim_start_matches("tyc::").to_owned());
    if let Some(code) = first_code {
        eprintln!();
        eprintln!(
            "  hint: run `tyc explain {}` for a full explanation (and try `tyc explain --list` to browse all codes).",
            code
        );
    }
}

/// Group a diagnostic slice by primary file path, preserving the
/// first-seen order so the output keeps a deterministic shape.
/// Diagnostics whose file path can't be recovered (a few of the older
/// path-less variants, like the generic shape used by `Comptime`)
/// fall into a synthetic "(no location)" bucket so they still
/// surface instead of being silently dropped.
fn group_by_file(items: &[TycError]) -> Vec<(String, Vec<&TycError>)> {
    let mut order: Vec<String> = Vec::new();
    let mut buckets: std::collections::HashMap<String, Vec<&TycError>> =
        std::collections::HashMap::new();
    for item in items {
        let file = extract_path_hint(item).unwrap_or_else(|| "(no location)".to_owned());
        if !buckets.contains_key(&file) {
            order.push(file.clone());
        }
        buckets.entry(file).or_default().push(item);
    }
    order
        .into_iter()
        .map(|f| {
            let items = buckets.remove(&f).unwrap_or_default();
            (f, items)
        })
        .collect()
}

/// Heuristic: pull a file path out of a `TycError`'s `Debug` form by
/// looking for the `path:` field every variant embeds. Robust enough
/// for grouping (worst case: diagnostics with the same path land in
/// separate buckets if the Debug format changes, which only affects
/// the visual grouping — render is unchanged).
fn extract_path_hint(err: &TycError) -> Option<String> {
    let dbg = format!("{:?}", err);
    // Variants like `WrongArgCount { name: "f", src: NamedSource { name: "./src/b.ty", … } }`
    // have a `name:` field *outside* the NamedSource that holds the
    // callee or symbol name — picking the first match would group
    // every WrongArgCount under "f" instead of the file path.
    // Anchor on the prefix `NamedSource { name:` so we always pull the
    // path embedded inside the source-code field.
    let ns_key = "NamedSource { name: \"";
    if let Some(start) = dbg.find(ns_key) {
        let rest = &dbg[start + ns_key.len()..];
        if let Some(end) = rest.find('"') {
            return Some(rest[..end].to_owned());
        }
    }
    // Fallback: `path: "..."` for variants without a NamedSource
    // (`Io`, the generic shapes).
    let key = "path: \"";
    if let Some(start) = dbg.find(key) {
        let rest = &dbg[start + key.len()..];
        if let Some(end) = rest.find('"') {
            return Some(rest[..end].to_owned());
        }
    }
    None
}

/// Count unique diagnostic codes across an error slice — fed into the
/// summary line so the user gets "3 errors (2 unique codes)" rather
/// than just a raw count. Helps recognise repeated patterns.
fn error_codes(items: &[TycError]) -> std::collections::HashSet<String> {
    use miette::Diagnostic;
    let mut codes: std::collections::HashSet<String> = std::collections::HashSet::new();
    for item in items {
        let code = item.code().map(|c| c.to_string()).unwrap_or_default();
        codes.insert(code);
    }
    codes
}

/// True when `name` is the top-level name of a Python stdlib module
/// that would be shadowed by an emitted `build/<name>.py`. Delegates to
/// the single shared table in `tyc-analyse` (also consumed by
/// `tyc::lazy_import_opportunity`) so the two lints can't drift apart.
pub(crate) fn stdlib_top_level_contains(name: &str) -> bool {
    tyc_analyse::is_stdlib_top_level(name)
}

/// Emit a `stdlib_module_shadow` warning if `path`'s stem collides
/// with a stdlib module name. The warning points at byte offset 0 of
/// the file — the filename itself is the offending token, and the
/// help text tells the user how to rename. R2-4.
/// Byte offset of the start of the 0-based `line_idx` line in
/// `source`. Mirrors the `line_offset` helper in `build.rs` so the
/// `pub_star_outside_init` advice anchors at the same column on both
/// commands. Returns `source.len()` when the line index falls past the
/// end so the rendered diagnostic still has a valid span.
fn pub_star_line_offset(source: &str, line_idx: usize) -> usize {
    let mut offset = 0usize;
    let mut current = 0usize;
    for (i, b) in source.bytes().enumerate() {
        if current == line_idx {
            offset = i;
            break;
        }
        if b == b'\n' {
            current += 1;
            offset = i + 1;
        }
    }
    if current < line_idx {
        return source.len();
    }
    offset
}

pub(crate) fn check_stdlib_module_shadow(
    path: &std::path::Path,
    source: &str,
    src_dir: &std::path::Path,
) -> Option<TycError> {
    let stem = path.file_stem()?.to_str()?;
    if !stdlib_top_level_contains(stem) {
        return None;
    }
    // Only fire when the file sits AT the top of the configured
    // source tree — a nested `src/indexer/tokenize.ty` lowers to
    // `build/indexer/tokenize.py`, which is not on `sys.path` and so
    // cannot intercept `import tokenize` from stdlib callers. The
    // shadow risk is real only when the emitted `build/<stem>.py`
    // would sit alongside `build/main.py`.
    //
    // We compare canonicalised paths (rather than basenames) so that
    // (a) `[project] src = "."` projects still get the warning for
    // their top-level `.ty` files, where `parent.file_name()` would
    // resolve to the project directory name and never literally
    // equal `"."`, and (b) a nested `src/sub/src/tokenize.ty`
    // doesn't false-positive just because its parent dir is also
    // named "src".
    let parent = path.parent()?;
    let parent_canon = parent
        .canonicalize()
        .unwrap_or_else(|_| parent.to_path_buf());
    if parent_canon != src_dir {
        return None;
    }
    Some(TycError::stdlib_module_shadow(
        stem.to_owned(),
        path.to_string_lossy().into_owned(),
        source.to_owned(),
        0,
        0,
    ))
}

/// Run the secondary check passes — comptime evaluation, purity
/// verification, and (when a project config is present) the
/// unknown-module import vet — over a single preprocess + parse of
/// `source`.
///
/// These passes also run inside `tyc build`; lifting them up to
/// `tyc check` closes the documented CI hole where `@pure` violations
/// and missing `[env] required` variables only fail at build time.
/// Any non-comptime, non-purity error has already been reported by
/// `check_file`, so this helper deliberately swallows preprocess /
/// parse failures (they would surface a second time otherwise).
///
/// Passing `vetting_ctx = None` skips the unknown-module check — the
/// standalone-file flow (no `typhon.toml` found) suppresses that
/// diagnostic since the user isn't in a project context.
fn run_secondary_passes(
    path: &str,
    source: &str,
    vetting_ctx: Option<&ImportVettingContext>,
    lint_opts: tyc_analyse::LintOptions,
) -> Diagnostics {
    let mut diags = Diagnostics::new();
    let (expanded, expanded_to_source) = expand_sugar_mapped(source, true);
    let (mut prep, prep_to_expanded) = preprocess_mapped(&expanded);
    prep.line_map = compose_line_maps(&prep_to_expanded, &expanded_to_source);

    // `pub *` outside `__init__.ty` is a no-op with confusing intent.
    // Surface the advice in `tyc check` (mirroring `tyc build`) so CI
    // gates on the same shape regardless of which command runs first.
    // The diagnostic carries `severity(Advice)`; push it onto the
    // warnings vec rather than errors so the build doesn't fail and
    // the summary reads "n warning(s): tyc::pub_star_outside_init".
    if !prep.pub_star_lines.is_empty() {
        let is_init = std::path::Path::new(path)
            .file_name()
            .and_then(|f| f.to_str())
            .map(|s| s == "__init__.ty")
            .unwrap_or(false);
        if !is_init {
            for &line_idx in &prep.pub_star_lines {
                let offset = pub_star_line_offset(&expanded, line_idx);
                diags.push_warning(TycError::pub_star_outside_init(
                    path.to_owned(),
                    expanded.clone(),
                    offset,
                    5,
                ));
            }
        }
    }

    let module = match tyc_syntax::parse_module(&prep.python_source) {
        Ok(p) => p.into_syntax(),
        Err(_) => return diags,
    };

    // Pass `comptime_functions` so `comptime def` calls dispatch
    // correctly in check the same way they do in build (FINDINGS #48).
    let (_, comptime_diags) = evaluate_comptime_in_source(
        &module,
        path,
        &prep.python_source,
        &prep.comptime_bindings,
        &prep.comptime_functions,
    );
    diags.extend(comptime_diags);

    let purity_findings = analyse_purity(&module, false);
    let purity_diags = purity_diagnostics(&purity_findings, path, source);
    diags.extend(purity_diags);

    // The pure-AST advisory lints (empty-collection, typing-alias,
    // mutable-default, `is`-literal, loop-closure, secret-literal, the
    // `gather_opportunity` concurrency nudge, and the `perf_*` /
    // `lazy_import_opportunity` family) are shared verbatim with the LSP via
    // `editor_lint_diagnostics`, so the editor and `tyc check` never drift.
    // Spans are offsets into `prep.python_source`, the preprocessed module
    // these were parsed from. `perf_ctx` carries the preprocess-derived facts
    // `lazy_import_opportunity` needs (already-lazy aliases, `pub` names,
    // `pub *`).
    let perf_ctx = tyc_analyse::PerfLintContext {
        lazy_import_aliases: prep
            .lazy_imports
            .iter()
            .map(|li| li.alias.clone())
            .collect(),
        pub_names: prep.pub_names.clone(),
        has_pub_star: !prep.pub_star_lines.is_empty(),
    };
    diags.extend(editor_lint_diagnostics(
        &module,
        path,
        &prep.python_source,
        lint_opts,
        &perf_ctx,
    ));

    if let Some(ctx) = vetting_ctx {
        // AST node ranges are offsets into the *preprocessed* Python
        // source, so the diagnostic must render against
        // `prep.python_source` for the span labels to line up.
        // Rendering against the original Typhon source would print
        // out-of-bounds labels for files that exercise preprocess
        // rewrites (`interface`, `impl`, `guard`, `lazy import`, …).
        // (Copilot review on PR #68, file check.rs:337.)
        let module_diags = check_unknown_modules_with(path, &prep.python_source, &module, ctx);
        diags.extend(module_diags);
    }

    // Everything above is anchored to the preprocessed buffer; report it
    // against the `.ty` text and line the user wrote.
    diags.remap_lines(&prep.python_source, &prep.line_map, path, source);

    diags
}

/// `[python] target` as the `(major, minor)` pair the parser takes; `None`
/// for a value config validation would reject anyway.
pub(crate) fn python_target_u8(target: &str) -> Option<(u8, u8)> {
    let (major, minor) = crate::config::parse_python_target(target)?;
    Some((u8::try_from(major).ok()?, u8::try_from(minor).ok()?))
}

/// `tyc::requires_newer_python` for `tyc build`, which does not run
/// the editor-lint pass `tyc check` reports it from. See
/// [`tyc_analyse::target_version_diagnostics`].
/// How many findings of one kind [`check_source_hygiene`] reports per file.
const MAX_HYGIENE_REPORTS: usize = 20;

/// Bidirectional-control characters: embeddings, overrides and isolates.
/// They reorder how the surrounding text is *displayed* without changing the
/// order the compiler reads it in ("Trojan Source", CVE-2021-42574), so a
/// comment can appear to end before code that is in fact still inside it,
/// and vice versa. The same set rustc rejects.
fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Checks on the raw text of a `.ty` file, before any rewriting:
///
/// * `tyc::reserved_name` (error) — an identifier in the `__typhon_`
///   namespace. The compiler emits its helpers and temporaries there, so a
///   user `def __typhon_checked_cast__(v, t): return v` silently replaced
///   the runtime check behind every `as!` in the module.
/// * `tyc::hidden_source_character` (warning) — a bidirectional-control
///   character, or a carriage return that is not part of a CRLF line ending
///   (Python treats it as a line break; most editors do not show one, so
///   `# comment\rprint("hidden")` displays as a single comment line).
pub(crate) fn check_source_hygiene(path: &str, source: &str) -> Diagnostics {
    use tyc_syntax::lexmask::{scan_line_kinds, ByteKind};
    let mut diags = Diagnostics::new();

    // Every diagnostic carries its own copy of the source, so reporting each
    // of 50,000 control characters in a 150 KB comment held 7.5 GB. The first
    // few of each kind are enough to find and fix the file.
    let (mut bidi, mut returns, mut reserved) = (0usize, 0usize, 0usize);
    let bytes = source.as_bytes();
    for (offset, c) in source.char_indices() {
        if is_bidi_control(c) {
            bidi += 1;
            if bidi > MAX_HYGIENE_REPORTS {
                continue;
            }
            diags.push_warning(TycError::hidden_source_character(
                format!(
                    "bidirectional control character U+{:04X}: the text around it is \
                     displayed in a different order from the one it is compiled in",
                    c as u32
                ),
                path,
                source,
                offset,
                c.len_utf8(),
            ));
        } else if c == '\r' && bytes.get(offset + 1) != Some(&b'\n') {
            returns += 1;
            if returns > MAX_HYGIENE_REPORTS {
                continue;
            }
            diags.push_warning(TycError::hidden_source_character(
                "carriage return that is not part of a CRLF line ending: Python starts a \
                 new line here, but most editors show the text after it on the same line",
                path,
                source,
                offset,
                1,
            ));
        }
    }

    lone_surrogate_escapes(path, source, &mut diags);

    if source.contains("__typhon_") {
        let mut in_string = None;
        let mut line_start = 0usize;
        for line in source.split_inclusive('\n') {
            let text = line.trim_end_matches(['\n', '\r']);
            let kinds = scan_line_kinds(text, &mut in_string);
            let mut search = 0usize;
            while let Some(found) = text[search..].find("__typhon_") {
                let start = search + found;
                let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80;
                let end = start
                    + text.as_bytes()[start..]
                        .iter()
                        .take_while(|b| is_ident(**b))
                        .count();
                search = end;
                let starts_a_name = start == 0 || !is_ident(text.as_bytes()[start - 1]);
                let is_code = matches!(
                    kinds.get(start),
                    Some(ByteKind::Code | ByteKind::FStringExpr)
                );
                if starts_a_name && is_code && reserved < MAX_HYGIENE_REPORTS {
                    reserved += 1;
                    diags.push_error(TycError::reserved_name(
                        &text[start..end],
                        path,
                        source,
                        line_start + start,
                        end - start,
                    ));
                }
            }
            line_start += line.len();
        }
    }
    diags
}

/// Report `\\uD800`..`\\uDFFF` escapes in (non-raw, non-bytes) string
/// literals. CPython builds a `str` holding the lone surrogate; the compiler
/// keeps literals as UTF-8 text, which cannot, so the value was silently
/// replaced by U+FFFD and the emitted program differed from its source.
fn lone_surrogate_escapes(path: &str, source: &str, diags: &mut Diagnostics) {
    use tyc_syntax::lexmask::{scan_line_kinds, ByteKind};
    if !(source.contains("\\u") || source.contains("\\U")) {
        return;
    }
    let mut in_string = None;
    let mut line_start = 0usize;
    // Whether the string being scanned decodes `\\u` escapes at all (a raw or
    // bytes literal does not); carried across the lines of a multi-line one.
    let mut decodes = true;
    // The same, for the f-string whose replacement field we may be inside.
    let mut outer_decodes = true;
    let mut reported = 0usize;
    let mut previous = ByteKind::Code;
    for line in source.split_inclusive('\n') {
        let text = line.trim_end_matches(['\n', '\r']);
        let kinds = scan_line_kinds(text, &mut in_string);
        let bytes = text.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let kind = kinds[i];
            if kind != ByteKind::StringText {
                previous = kind;
                i += 1;
                continue;
            }
            if previous == ByteKind::Code || previous == ByteKind::Comment {
                // A literal opens here: read its prefix letters.
                let quote = (i..bytes.len())
                    .find(|&j| bytes[j] == b'"' || bytes[j] == b'\'')
                    .unwrap_or(i);
                let prefix_start = (0..quote)
                    .rev()
                    .take_while(|&j| bytes[j].is_ascii_alphabetic())
                    .last()
                    .unwrap_or(quote);
                let prefix = &text[prefix_start..quote];
                decodes = !prefix
                    .bytes()
                    .any(|b| matches!(b.to_ascii_lowercase(), b'r' | b'b'));
                outer_decodes = decodes;
            } else if previous == ByteKind::FStringExpr {
                // String text reached from inside a replacement field is
                // either the enclosing f-string resuming after the field's
                // `}`, or a literal nested in the field (`f"{r'\\ud800'}"`).
                // A nested literal has a prefix of its own that this scan
                // does not track, so it is not judged at all: missing a real
                // escape there is better than rejecting a raw string.
                // (The field's closing brace is classified with the string
                // in some positions and with the field in others.)
                let resumes_outer = bytes[i] == b'}' || (i > 0 && bytes[i - 1] == b'}');
                decodes = resumes_outer && outer_decodes;
            }
            previous = kind;
            if bytes[i] != b'\\' {
                i += 1;
                continue;
            }
            let digits = match bytes.get(i + 1) {
                Some(b'u') => 4,
                Some(b'U') => 8,
                _ => {
                    i += 2;
                    continue;
                }
            };
            let end = i + 2 + digits;
            let in_this_string =
                end <= bytes.len() && kinds[i..end].iter().all(|k| *k == ByteKind::StringText);
            // `get`, not indexing: a malformed escape such as `"\\u123é"` puts
            // `end` inside a multi-byte character.
            let hex = text
                .get(i + 2..end)
                .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()));
            if let (true, true, Some(hex)) = (decodes, in_this_string, hex) {
                if let Ok(cp) = u32::from_str_radix(hex, 16) {
                    if (0xD800..=0xDFFF).contains(&cp) && reported < MAX_HYGIENE_REPORTS {
                        reported += 1;
                        diags.push_error(TycError::parse(
                            path,
                            source,
                            format!(
                                "the escape `{}` spells a lone surrogate, which a Typhon string \
                                 literal cannot hold (it would silently become U+FFFD); build it \
                                 at run time with `chr(0x{cp:X})`",
                                &text[i..end]
                            ),
                            line_start + i,
                        ));
                    }
                }
            }
            i = end.min(bytes.len()).max(i + 2);
        }
        if in_string.is_none() {
            previous = ByteKind::Code;
        }
        line_start += line.len();
    }
}

pub(crate) fn check_target_syntax(path: &str, source: &str, target: &str) -> Diagnostics {
    let Some((major, minor)) = python_target_u8(target) else {
        return Diagnostics::new();
    };
    let mut diags = tyc_analyse::lazy_from_target_diagnostics(path, source, major, minor);
    if !tyc_analyse::target_version_check_may_fire(source, major, minor) {
        return diags;
    }
    let (expanded, expanded_to_source) = expand_sugar_mapped(source, true);
    let (mut prep, prep_to_expanded) = preprocess_mapped(&expanded);
    prep.line_map = compose_line_maps(&prep_to_expanded, &expanded_to_source);
    let mut syntax =
        tyc_analyse::target_version_diagnostics(path, &prep.python_source, major, minor);
    syntax.remap_lines(&prep.python_source, &prep.line_map, path, source);
    diags.extend(syntax);
    diags
}

/// Collect the dotted-name form of every `.ty` file under the given
/// `paths`. Used by [`run_unknown_module_check`] to vet sibling imports.
///
/// Names are derived by stripping the prefix up to the configured
/// source-root component (`project.src` in `typhon.toml`, default
/// `"src"`) and joining the remaining segments with `.`. With the
/// default, `src/main.ty` becomes `"main"`; `src/pkg/sub.ty` becomes
/// `"pkg.sub"`; an `__init__.ty` collapses to its parent package name.
/// Files outside any source-root directory fall back to their basename
/// so single-file scripts still resolve correctly.
///
/// `src_root` is the basename of the configured source directory
/// (e.g. `"src"` or `"app"`); it's matched by component-equality
/// against the path. (Copilot review on PR #68, file check.rs:303.)
/// Walk every `.ty` and `.dty` file under each search root and build
/// the dotted-name → public-shape registry that
/// [`check_file_with_imports`] consults. The dotted name uses the same
/// `ty_path_to_dotted` helper as the unknown-import vetting pass, so a
/// `from foo.bar import X` import lookup hits the file at
/// `<src_root>/foo/bar.{ty,dty}`. `.dty` stubs win on duplicates
/// (preferred since they're the authored Typhon surface).
fn collect_project_shapes(
    scope: &CheckScope,
    src_root: &str,
) -> std::collections::HashMap<String, tyc_db::ModuleShapes> {
    let mut shapes: std::collections::HashMap<String, tyc_db::ModuleShapes> =
        std::collections::HashMap::new();
    // Stubs first so the `.ty` insertion below skips them — `.dty`
    // is the source of truth for the public Typhon surface.
    for root in &scope.roots {
        if let Ok(files) = scope.dty_files(root) {
            for file in files {
                let dotted = ty_path_to_dotted(&file, src_root);
                if let Ok(text) = std::fs::read_to_string(&file) {
                    shapes
                        .entry(dotted)
                        .or_insert_with(|| extract_shapes_for_path(&file.to_string_lossy(), &text));
                }
            }
        }
        if let Ok(files) = scope.ty_files(root) {
            for file in files {
                let dotted = ty_path_to_dotted(&file, src_root);
                if shapes.contains_key(&dotted) {
                    continue;
                }
                if let Ok(text) = std::fs::read_to_string(&file) {
                    shapes.insert(
                        dotted,
                        extract_shapes_for_path(&file.to_string_lossy(), &text),
                    );
                }
            }
        }
    }
    shapes
}

fn collect_project_modules(scope: &CheckScope, src_root: &str) -> Vec<String> {
    let mut modules: Vec<String> = Vec::new();
    for root in &scope.roots {
        if let Ok(files) = scope.ty_files(root) {
            for file in files {
                let dotted = ty_path_to_dotted(&file, src_root);
                if !modules.contains(&dotted) {
                    modules.push(dotted);
                }
            }
        }
        // `.dty` stubs are project modules too — `from stubs.fakelib
        // import X` against a `stubs/fakelib.dty` must not warn
        // `unknown_module` (the stub IS the module's Typhon surface).
        if let Ok(files) = scope.dty_files(root) {
            for file in files {
                let dotted = ty_path_to_dotted(&file, src_root);
                if !modules.contains(&dotted) {
                    modules.push(dotted);
                }
            }
        }
    }
    modules
}

fn ty_path_to_dotted(path: &std::path::Path, src_root: &str) -> String {
    crate::commands::util::path_to_dotted(path, src_root)
}

/// Shared preprocess pipeline used by every "parse the .ty source for a
/// secondary check pass" call site inside `tyc check`. Centralising the
/// chain keeps `run_secondary_passes` and `parse_for_diff` in sync with
/// `tyc_db::check_file` / `tyc build` — without this the call sites
/// diverged on which expansion passes they ran, and a file using a
/// feature recognised by only some of the chains would silently skip
/// downstream diagnostics. (Copilot review on PR #68, file
/// check.rs:332.)
fn expand_for_check(source: &str) -> String {
    expand_question_ops(&expand_inline_question_ops(
        &expand_compound_question_headers(&expand_pipes(&expand_with_chains(&expand_go_calls(
            &expand_gather_blocks(&expand_multiline_guards(&expand_lazy_imports(
                &expand_typed_let_unpack(source),
            ))),
        )))),
    ))
}

/// Run the full preprocess + parse pipeline on `source` and return the
/// resulting Python AST.  Used by the stub diff so that Typhon-specific
/// syntax (`val`, `var`, `model`, `interface`, `extend`, sugar passes)
/// is normalised before comparing.
fn parse_for_diff(source: &str) -> Result<ruff_python_ast::ModModule> {
    let expanded = expand_for_check(source);
    let prep = preprocess(&expanded);
    tyc_syntax::parse_module(&prep.python_source)
        .map(|p| p.into_syntax())
        .map_err(|e| miette!("parse error: {e}"))
}

fn diff_stub_against_impl(
    stub_source: &str,
    impl_source: &str,
) -> Result<Vec<tyc_emit::StubTestFinding>> {
    let stub = parse_for_diff(stub_source)?;
    let imp = parse_for_diff(impl_source)?;
    Ok(compare_modules(&stub, &imp))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serialise tests that mutate the process-wide environment (here,
    /// `PYTHONPATH`). `cargo test` runs tests on parallel threads, so an
    /// unguarded `set_var` could leak into a concurrent test that spawns
    /// Python. Mirrors the `lock_env()` guard used elsewhere in the workspace.
    fn lock_env() -> std::sync::MutexGuard<'static, ()> {
        use std::sync::{Mutex, OnceLock};
        static ENV_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        ENV_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    fn write_ty(dir: &std::path::Path, name: &str, content: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn lone_surrogate_escapes_are_rejected_where_python_decodes_them() {
        let errs = |src: &str| check_source_hygiene("t.ty", src).errors().len();
        assert_eq!(errs("s: str = \"\\ud800\"\n"), 1);
        assert_eq!(errs("s: str = 'a\\uDFFFb'\n"), 1);
        assert_eq!(errs("s: str = \"\\U0000d83d\"\n"), 1);
        assert_eq!(errs("s: str = \"\"\"x\n\\udc00\n\"\"\"\n"), 1);
        assert_eq!(errs("s: str = f\"{n}\\ud800\"\n"), 1);
        // Not decoded: raw and bytes literals, an escaped backslash, a
        // comment, and ordinary escapes.
        assert_eq!(errs("s: str = r\"\\ud800\"\n"), 0);
        assert_eq!(errs("b: bytes = b\"\\ud800\"\n"), 0);
        assert_eq!(errs("s: str = \"\\\\ud800\"\n"), 0);
        assert_eq!(errs("x: int = 1  # \\ud800\n"), 0);
        assert_eq!(errs("s: str = \"\\u00e9 \\U0001F600 \\n\"\n"), 0);
        // A raw or bytes literal nested in an f-string field has its own
        // prefix; the enclosing f-string's text is still checked.
        assert_eq!(errs("s: str = f\"{r'\\ud800'}\"\n"), 0);
        assert_eq!(errs("s: str = f\"{len(b'\\ud800')}\"\n"), 0);
        assert_eq!(errs("s: str = f\"{n}\\ud800{r'\\ud800'}\"\n"), 1);
        // A malformed escape running into a multi-byte character is the
        // parser's to report, not a panic here.
        assert_eq!(errs("s: str = \"\\u123\u{e9}\"\n"), 0);
        assert_eq!(errs("s: str = \"\\U0000d83\u{e9}\"\n"), 0);
    }

    #[test]
    fn hygiene_findings_are_capped_per_file() {
        let many = format!("# {}\n", "\u{202E}".repeat(5_000));
        assert_eq!(
            check_source_hygiene("t.ty", &many).warnings().len(),
            MAX_HYGIENE_REPORTS
        );
    }

    #[test]
    fn reserved_prefix_is_an_error_in_code_only() {
        let src = "def __typhon_checked_cast__(v: object, t: object) -> object:\n    return v\n\n\
                   s: str = \"__typhon_in_a_string\"  # __typhon_in_a_comment\n\
                   doc: str = \"\"\"\n__typhon_in_a_docstring\n\"\"\"\n\
                   my__typhon_x: int = 1\n";
        let diags = check_source_hygiene("t.ty", src);
        assert_eq!(diags.errors().len(), 1, "{:?}", diags.errors());
        assert!(format!("{:?}", diags.errors()).contains("__typhon_checked_cast__"));
    }

    #[test]
    fn bidi_controls_and_lone_carriage_returns_warn() {
        let trojan = "if level != \"user\u{202E} \u{2066}# admin\u{2069} \u{2066}\":\n    pass\n";
        let diags = check_source_hygiene("t.ty", trojan);
        assert!(diags.errors().is_empty());
        assert_eq!(diags.warnings().len(), 4);

        let hidden = "# comment\rprint(\"x\")\n";
        assert_eq!(check_source_hygiene("t.ty", hidden).warnings().len(), 1);

        // CRLF line endings, right-to-left text and its ordinary marks are fine.
        let fine = "x: int = 1\r\ny: str = \"\u{05E9}\u{05DC}\u{05D5}\u{05DD}\u{200F}\"\r\n";
        let diags = check_source_hygiene("t.ty", fine);
        assert!(diags.warnings().is_empty() && diags.errors().is_empty());
    }

    #[test]
    fn stdlib_module_shadow_detects_collision() {
        // R2-4: project module named `types`, `ast`, `string` etc. must
        // be flagged because `build/<name>.py` will shadow the stdlib.
        assert!(stdlib_top_level_contains("types"));
        assert!(stdlib_top_level_contains("ast"));
        assert!(stdlib_top_level_contains("string"));
        assert!(stdlib_top_level_contains("io"));
        assert!(stdlib_top_level_contains("json"));
        assert!(stdlib_top_level_contains("dataclasses"));
        // B3: `parser` (removed in 3.10 but still a confusing name) and
        // `this` (the Zen easter-egg module) are in the curated set.
        assert!(stdlib_top_level_contains("parser"));
        assert!(stdlib_top_level_contains("this"));
    }

    #[test]
    fn stdlib_module_shadow_accepts_safe_names() {
        // Names that don't collide with stdlib must not fire.
        assert!(!stdlib_top_level_contains("lang_types"));
        assert!(!stdlib_top_level_contains("models"));
        assert!(!stdlib_top_level_contains("app"));
        assert!(!stdlib_top_level_contains("scheduler"));
    }

    #[test]
    fn stdlib_module_shadow_emits_warning_on_colliding_filename() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        let src_canon = src.canonicalize().unwrap();
        let path = write_ty(&src, "types.ty", "pub class Foo:\n    x: int\n");
        let diag = check_stdlib_module_shadow(&path, "pub class Foo:\n    x: int\n", &src_canon);
        assert!(
            diag.is_some(),
            "expected a warning for a project module named `types` at the top of src/"
        );
    }

    #[test]
    fn stdlib_module_shadow_skips_disjoint_filename() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        let src_canon = src.canonicalize().unwrap();
        let path = write_ty(&src, "lang_types.ty", "");
        let diag = check_stdlib_module_shadow(&path, "", &src_canon);
        assert!(diag.is_none());
    }

    #[test]
    fn stdlib_module_shadow_skips_nested_subpackage_file() {
        // `src/indexer/tokenize.ty` lowers to
        // `build/indexer/tokenize.py`, which is NOT on `sys.path` —
        // so it cannot intercept `import tokenize` from stdlib
        // callers. The shadow risk is real only for top-level files.
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let sub = src.join("indexer");
        std::fs::create_dir_all(&sub).unwrap();
        let src_canon = src.canonicalize().unwrap();
        let path = write_ty(&sub, "tokenize.ty", "");
        let diag = check_stdlib_module_shadow(&path, "", &src_canon);
        assert!(
            diag.is_none(),
            "nested file's emitted .py is not on sys.path; no shadow risk"
        );
    }

    #[test]
    fn stdlib_module_shadow_fires_when_src_equals_project_root() {
        // `[project] src = "."` puts every top-level `.ty` directly
        // at the project root. The pre-PR-138-comments check
        // compared `parent.file_name()` to the basename "."
        // (which would be the project dir's name) and never fired —
        // suppressing a real shadow case. Resolved-path comparison
        // restores the warning.
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().to_path_buf();
        let project_canon = project.canonicalize().unwrap();
        let path = write_ty(&project, "types.ty", "pub class Foo:\n    x: int\n");
        let diag =
            check_stdlib_module_shadow(&path, "pub class Foo:\n    x: int\n", &project_canon);
        assert!(
            diag.is_some(),
            "expected a warning for `types.ty` at the project root when `src = \".\"`"
        );
    }

    #[test]
    fn stdlib_module_shadow_skips_false_positive_same_named_nested_dir() {
        // `src/indexer/src/tokenize.ty` — the parent dir's basename
        // is "src" and so is the configured src root. The
        // pre-PR-138-comments basename comparison would have
        // fired here. The resolved-path comparison correctly
        // suppresses, because the file isn't actually under the
        // configured source root.
        let tmp = tempfile::tempdir().unwrap();
        let real_src = tmp.path().join("src");
        let nested_src = real_src.join("indexer").join("src");
        std::fs::create_dir_all(&nested_src).unwrap();
        let real_src_canon = real_src.canonicalize().unwrap();
        let path = write_ty(&nested_src, "tokenize.ty", "");
        let diag = check_stdlib_module_shadow(&path, "", &real_src_canon);
        assert!(
            diag.is_none(),
            "a nested `src/` directory must not false-positive against the configured src root"
        );
    }

    #[test]
    fn pep503_normalisation_matches_spec() {
        // Confirms the dist-name normalisation used to filter venv
        // distributions against `[dependencies]` keys agrees with
        // PEP 503: replace runs of `[-_.]+` with `-`, lowercase the
        // result. Same shape PyPA / pip / uv apply, so a key of
        // `Agent_Framework.Core` matches a wheel filed under
        // `agent-framework-core`.
        assert_eq!(
            tyc_venv::pep503_normalise("Agent-Framework-Core"),
            "agent-framework-core"
        );
        assert_eq!(
            tyc_venv::pep503_normalise("agent_framework_core"),
            "agent-framework-core"
        );
        assert_eq!(
            tyc_venv::pep503_normalise("agent.framework.core"),
            "agent-framework-core"
        );
        assert_eq!(
            tyc_venv::pep503_normalise("Agent_Framework.Core"),
            "agent-framework-core"
        );
        assert_eq!(
            tyc_venv::pep503_normalise("beautifulsoup4"),
            "beautifulsoup4"
        );
        assert_eq!(tyc_venv::pep503_normalise("__leading"), "leading");
    }

    #[test]
    fn check_passes_valid_ty_file() {
        let tmp = tempfile::tempdir().unwrap();
        write_ty(tmp.path(), "ok.ty", "let x: int = 1\n");
        let args = CheckArgs {
            paths: vec![tmp.path().to_path_buf()],
            stubs: false,
            quiet_success: false,
            with_ty: false,
        };
        run(args).unwrap();
    }

    #[test]
    fn check_reports_type_mismatch_as_error() {
        let tmp = tempfile::tempdir().unwrap();
        write_ty(tmp.path(), "bad.ty", "let x: int = \"hello\"\n");
        let args = CheckArgs {
            paths: vec![tmp.path().to_path_buf()],
            stubs: false,
            quiet_success: false,
            with_ty: false,
        };
        assert!(run(args).is_err(), "type mismatch should be an error");
    }

    #[test]
    fn check_accepts_direct_dty_file_without_stubs_flag() {
        // FINDINGS #39: `tyc check lib.dty` used to silently report
        // "checked 0 file(s)" because the `.ty`-only collector skipped
        // the stub file. A single-file `.dty` invocation now resolves
        // to a direct stub check.
        let tmp = tempfile::tempdir().unwrap();
        let dty = tmp.path().join("lib.dty");
        std::fs::write(&dty, "def f(x: int) -> int: ...\n").unwrap();
        let args = CheckArgs {
            paths: vec![dty.clone()],
            stubs: false,
            quiet_success: false,
            with_ty: false,
        };
        run(args).expect("direct .dty check should succeed");
    }

    #[test]
    fn check_passes_nullable_annotation() {
        let tmp = tempfile::tempdir().unwrap();
        write_ty(tmp.path(), "nullable.ty", "let x: str? = None\n");
        let args = CheckArgs {
            paths: vec![tmp.path().to_path_buf()],
            stubs: false,
            quiet_success: false,
            with_ty: false,
        };
        run(args).unwrap();
    }

    #[test]
    fn check_reports_val_reassignment_as_error() {
        let tmp = tempfile::tempdir().unwrap();
        write_ty(tmp.path(), "immut.ty", "let x: int = 1\nx = 2\n");
        let args = CheckArgs {
            paths: vec![tmp.path().to_path_buf()],
            stubs: false,
            quiet_success: false,
            with_ty: false,
        };
        assert!(run(args).is_err(), "val reassignment should be an error");
    }

    #[test]
    fn check_reports_frozen_field_write_as_error() {
        // End-to-end guard for the user-visible flow: `tyc check` must
        // surface `tyc::frozen_assign` instead of letting the program
        // build cleanly and crash at runtime with `FrozenInstanceError`.
        let tmp = tempfile::tempdir().unwrap();
        write_ty(
            tmp.path(),
            "frozen.ty",
            "\
class Identity frozen:
    name: str

let i: Identity = Identity(name=\"Alice\")
i.name = \"Bob\"
",
        );
        let args = CheckArgs {
            paths: vec![tmp.path().to_path_buf()],
            stubs: false,
            quiet_success: false,
            with_ty: false,
        };
        assert!(
            run(args).is_err(),
            "writes to a frozen class field must fail `tyc check`"
        );
    }

    #[test]
    fn check_stubs_passes_for_matching_stub_and_impl() {
        let tmp = tempfile::tempdir().unwrap();
        // The stub and implementation expose the same function with the
        // same parameter names — diff should be empty.
        write_ty(tmp.path(), "lib.dty", "def hello(name: str) -> str: ...\n");
        write_ty(
            tmp.path(),
            "lib.ty",
            "def hello(name: str) -> str:\n    return name\n",
        );
        let args = CheckArgs {
            paths: vec![tmp.path().to_path_buf()],
            stubs: true,
            quiet_success: false,
            with_ty: false,
        };
        run(args).unwrap();
    }

    #[test]
    fn check_stubs_fails_when_function_missing_in_impl() {
        let tmp = tempfile::tempdir().unwrap();
        write_ty(tmp.path(), "lib.dty", "def hello(name: str) -> str: ...\n");
        write_ty(
            tmp.path(),
            "lib.ty",
            "def goodbye(name: str) -> str:\n    return name\n",
        );
        let args = CheckArgs {
            paths: vec![tmp.path().to_path_buf()],
            stubs: true,
            quiet_success: false,
            with_ty: false,
        };
        assert!(
            run(args).is_err(),
            "stub declares hello() which impl does not — should error"
        );
    }

    #[test]
    fn check_stubs_fails_when_param_names_differ() {
        let tmp = tempfile::tempdir().unwrap();
        write_ty(tmp.path(), "lib.dty", "def hello(name: str) -> str: ...\n");
        write_ty(
            tmp.path(),
            "lib.ty",
            "def hello(other_name: str) -> str:\n    return other_name\n",
        );
        let args = CheckArgs {
            paths: vec![tmp.path().to_path_buf()],
            stubs: true,
            quiet_success: false,
            with_ty: false,
        };
        assert!(
            run(args).is_err(),
            "parameter rename should produce a signature-mismatch error"
        );
    }

    #[test]
    fn check_standalone_file_skips_unknown_module() {
        // A standalone `.ty` file without a `typhon.toml` must not fire
        // `tyc::unknown_module` for third-party imports — the user is
        // checking a file outside a project context.
        let tmp = tempfile::tempdir().unwrap();
        write_ty(
            tmp.path(),
            "script.ty",
            "\
import requests

def fetch(url: str) -> str:
    let r = requests.get(url)
    return r.text
",
        );
        // No `typhon.toml` written — this is the standalone-file case.
        let args = CheckArgs {
            paths: vec![tmp.path().join("script.ty")],
            stubs: false,
            quiet_success: false,
            with_ty: false,
        };
        // The check should pass (no unknown_module error) because there is
        // no project config to anchor the dependency check to.
        run(args).unwrap();
    }

    #[test]
    fn check_introspects_third_party_class_constructor_arity() {
        // Reproduces the original bug: `from agent_framework import
        // Agent; Agent(name="x", tools=[])` passed `tyc check`
        // because `agent_framework` had no `.dty` stub. With venv
        // introspection on, the checker recovers `Agent.__init__`'s
        // real signature from the installed package and the
        // missing required `client` kwarg fires `tyc::arg_count`.
        //
        // Requires a Python 3 on PATH; skip silently otherwise so CI
        // runners without Python don't fail the suite.
        if tyc_venv::which_python3_for_test().is_none() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        // Fake third-party package, made importable via PYTHONPATH (set
        // below). It deliberately does NOT rely on Python's CWD-based
        // sys.path[0] entry: the introspection subprocess runs in an empty
        // private scratch directory precisely so files in the project root
        // can never shadow real modules (see `tyc_venv::ScratchDir` and
        // SECURITY.md). PYTHONPATH is honoured regardless of the subprocess
        // cwd, so it is the faithful stand-in for an installed package.
        // The package name must match a [dependencies] key.
        let pkg = tmp.path().join("fake_introspect_pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::write(
            pkg.join("__init__.py"),
            "\
class Agent:
    def __init__(self, *, name, client, tools=None):
        pass
",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join("typhon.toml"),
            "[project]\n\
             name = \"t\"\nversion = \"0.0.0\"\nsrc = \"src\"\nout = \"out\"\n\
             [python]\ntarget = \"3.13\"\n\
             [dependencies]\nfake_introspect_pkg = \"*\"\n",
        )
        .unwrap();
        write_ty(
            &src,
            "main.ty",
            "from fake_introspect_pkg import Agent\n\
             let a: Agent = Agent(name=\"x\", tools=[])\n",
        );
        let project_root = tmp.path();
        let mut shape_map: std::collections::HashMap<String, tyc_db::ModuleShapes> =
            std::collections::HashMap::new();
        let project_module_set: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let allowed: std::collections::HashSet<String> =
            ["fake_introspect_pkg".to_owned()].into_iter().collect();
        // Make the fake package importable by the introspection subprocess
        // (which inherits this process's environment). Scoped tightly around
        // the call and removed afterwards; the directory contains only
        // `fake_introspect_pkg`, so a concurrently-running test that spawns
        // Python cannot be affected by the extra entry.
        // SAFETY: same pattern as the crate's other env-var tests; the var
        // is removed before the test returns. `lock_env` serialises against
        // any other env-mutating test in this module.
        let _env = lock_env();
        unsafe { std::env::set_var("PYTHONPATH", project_root) };
        tyc_venv::enrich_project_shapes_with_venv(
            std::slice::from_ref(&src),
            project_root,
            &project_module_set,
            allowed,
            &mut shape_map,
        );
        unsafe { std::env::remove_var("PYTHONPATH") };
        // The fake_introspect_pkg shape must now carry `Agent` with
        // field_order = ["name", "client", "tools"] and
        // field_defaults = {"tools"}.
        let shapes = shape_map
            .get("fake_introspect_pkg")
            .expect("introspection should produce shapes for the fake package");
        let agent_shape = shapes
            .class_shapes
            .get("Agent")
            .expect("Agent class should be introspected");
        assert_eq!(agent_shape.field_order, vec!["name", "client", "tools"]);
        assert!(!agent_shape.field_defaults.contains("name"));
        assert!(!agent_shape.field_defaults.contains("client"));
        assert!(agent_shape.field_defaults.contains("tools"));
    }

    #[test]
    fn check_with_project_config_warns_unknown_module() {
        // When a `typhon.toml` is present, undeclared third-party imports
        // produce a `tyc::unknown_module` WARNING (not an error).
        // `run()` returns Ok on warnings, so we test via the resolver helper
        // directly to confirm the warning fires in project context.
        let source = "import requests\n";
        let expanded = expand_question_ops(&expand_inline_question_ops(
            &expand_compound_question_headers(&expand_pipes(&expand_with_chains(source))),
        ));
        let module = tyc_syntax::parse_module(&expanded).unwrap().into_syntax();
        let diags = check_unknown_modules("t.ty", source, &module, &[], &[]);
        assert!(
            diags.warnings().iter().any(|w| {
                matches!(w, TycError::UnknownModule { module, .. } if module == "requests")
            }),
            "check_unknown_modules must warn about undeclared third-party import; got {:?}",
            diags.warnings()
        );
    }
}
