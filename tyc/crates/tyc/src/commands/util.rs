//! Shared helpers used by multiple `tyc` subcommands.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use miette::{miette, Result};
use tyc_db::ModuleShapes;
use tyc_diagnostics::Diagnostics;
/// Tell the comptime evaluator which credential-named environment variables
/// this project's `typhon.toml` lets `env(...)` read (see
/// [`tyc_analyse::ComptimeEnvPolicy`]). Called by every command that
/// evaluates `comptime`, as soon as the config is loaded.
pub fn apply_comptime_env_policy(config: &crate::config::TyphonConfig) {
    let mut allowed = config.env.allow.clone();
    allowed.extend(config.env.required.iter().cloned());
    tyc_analyse::set_comptime_env_policy(tyc_analyse::ComptimeEnvPolicy {
        allow_credentials: config.strictness.allow_secret_comptime,
        allowed,
        strict: config.env.strict,
    });
}

/// A Python script written for one run of an interpreter, in a directory of
/// its own.
///
/// CPython puts the *directory of the script it is given* first on
/// `sys.path`. A script dropped straight into the shared temp directory
/// therefore imports from that directory before the standard library: any
/// other local user who leaves a `json.py` in `/tmp` gets it executed by
/// `python /tmp/tyc-xxxx.py`. The script instead lives in a fresh directory
/// only this user can read or write (`tempfile::tempdir` creates it `0700`
/// with an unpredictable name); both are removed when this value is dropped.
pub struct PrivateScript {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl PrivateScript {
    pub fn create(prefix: &str, file_name: &str, body: &str) -> std::io::Result<Self> {
        let dir = tempfile::Builder::new().prefix(prefix).tempdir()?;
        let path = dir.path().join(file_name);
        std::fs::write(&path, body)?;
        Ok(Self { _dir: dir, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
use tyc_diagnostics::TycError;
use tyc_syntax::preprocess::preprocess;

use crate::config::TyphonConfig;
use tyc_venv::walk::{DirFilter, Walk};

/// Re-classify warnings according to the `[strictness]` config section.
///
/// Currently handles:
/// - `unused-import`:
///   - `"warn"` (default): `UnusedImport` diagnostics remain warnings.
///     (FINDINGS v0.7.1 #41 — was promoted to error by default in pre-0.7.1
///     builds; almost every test required a cleanup pass, so the default
///     was relaxed.)
///   - `"error"`: `UnusedImport` diagnostics are promoted to errors so CI
///     breaks on stale imports.
/// - `methods-in-class-body`:
///   - `"warn"` (default): `MethodInClassBody` stays a warning.
///   - `"error"`: `MethodInClassBody` is promoted to an error so CI breaks
///     on Rule-4 violations (methods belong in `impl Name:`, not the
///     class body).
///   - `"off"`: `MethodInClassBody` is dropped entirely — useful for
///     codebases still mid-migration to the `impl`-only form.
/// - `stub-check`:
///   - `"error"` (default): `StubMismatch` diagnostics are promoted to errors.
///   - `"warn"`: `StubMismatch` diagnostics remain warnings.
///   - `"off"`: `StubMismatch` diagnostics are dropped entirely.
///
/// All other warnings are passed through unchanged. The function consumes the
/// input `Diagnostics` to avoid cloning individual diagnostics.
pub fn apply_strictness(diags: Diagnostics, config: &TyphonConfig) -> Diagnostics {
    // The rules themselves live in `tyc-diagnostics` so `tyc lsp` applies the
    // identical ones — the editor used to ignore every knob here, and squiggled
    // diagnostics a project had turned off in its `typhon.toml`.
    tyc_diagnostics::apply_severity_overrides(diags, &severity_overrides(config))
}

/// Project the `[strictness]` severity knobs out of a loaded config.
pub fn severity_overrides(config: &TyphonConfig) -> tyc_diagnostics::SeverityOverrides {
    tyc_diagnostics::SeverityOverrides {
        unused_import: config.strictness.unused_import.clone(),
        methods_in_class_body: config.strictness.methods_in_class_body.clone(),
        nullable_use: config.strictness.nullable_use.clone(),
        require_with: config.strictness.require_with.clone(),
        blocking_in_async: config.strictness.blocking_in_async.clone(),
        stub_check: config.strictness.stub_check.clone(),
        exhaustive_match: config.strictness.exhaustive_match.clone(),
    }
}

/// Map a project-relative source file path to its dotted Python
/// module name (e.g. `src/foo/bar.ty` with `src_root = "src"` →
/// `foo.bar`). Used by the cross-module shape registry and by the
/// unknown-import vetting pass so both keys match the resolver's
/// `ImportInfo::module` value.
pub fn path_to_dotted(path: &Path, src_root: &str) -> String {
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

/// Recursively collect all `.ty` files under `root` in sorted order.
///
/// Returns an error if `root` does not exist or cannot be read. Non-`.ty`
/// files are silently skipped, but I/O problems and unreadable directory
/// entries are always reported so the caller never silently does nothing.
pub fn collect_ty_files(root: &Path) -> Result<Vec<PathBuf>> {
    if !root.exists() {
        return Err(miette!("path does not exist: {}", root.display()));
    }
    let mut acc = Vec::new();
    collect_with_ext(root, "ty", &mut acc)?;
    Ok(acc)
}

/// Recursively collect all `.dty` stub files under `root` in sorted order.
/// Same contract as [`collect_ty_files`] but matches the `.dty` extension.
pub fn collect_dty_files(root: &Path) -> Result<Vec<PathBuf>> {
    if !root.exists() {
        return Ok(Vec::new()); // optional — no stubs is fine
    }
    let mut acc = Vec::new();
    collect_with_ext(root, "dty", &mut acc)?;
    Ok(acc)
}

/// Every file with extension `ext` under `root`, by the same symlink-safe
/// walk, with no directory filtering. `Ok(vec![])` when `root` is missing.
pub fn walk_files(root: &Path, ext: &str) -> Result<Vec<PathBuf>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut acc = Vec::new();
    walk_into(root, ext, DirFilter::None, false, &mut acc)?;
    Ok(acc)
}

/// Recursively collect all `.py` files under `root` in sorted order.
///
/// Mirrors [`collect_ty_files`] but matches the `.py` extension. Skips
/// `__pycache__/`, `tests/`, `.venv/`, and any hidden directory whose
/// name starts with `.` — these are never part of the user-authored
/// source tree that should be copied verbatim into the build output.
///
/// Returns `Ok(vec![])` (not an error) when `root` does not exist —
/// `.py` files alongside `.ty` files are optional.
pub fn collect_py_files(root: &Path) -> Result<Vec<PathBuf>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut acc = Vec::new();
    collect_with_ext_filtered(root, "py", &mut acc)?;
    Ok(acc)
}

/// Every `.py` file `tyc migrate` converts under `root` (or `root` itself):
/// the whole tree, tests included, minus what nobody writes by hand —
/// virtual environments, VCS metadata, caches, `node_modules/` and
/// `build/` ([`DirFilter::Generated`]). Same symlink-safe walk as
/// [`collect_py_files`].
pub fn collect_migration_sources(root: &Path) -> Result<Vec<PathBuf>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut acc = Vec::new();
    walk_into(root, "py", DirFilter::Generated, true, &mut acc)?;
    Ok(acc)
}

/// Variant of [`collect_with_ext`] that skips conventional non-source
/// directories: `__pycache__/`, `tests/`, `.venv/`, `build/`, and any hidden
/// `.X` directory. Files are still matched by extension.
pub fn collect_with_ext_filtered(root: &Path, ext: &str, acc: &mut Vec<PathBuf>) -> Result<()> {
    walk_into(root, ext, DirFilter::NonSource, true, acc)
}

fn collect_with_ext(root: &Path, ext: &str, acc: &mut Vec<PathBuf>) -> Result<()> {
    walk_into(root, ext, DirFilter::None, true, acc)
}

/// The shared symlink-safe walk (`tyc_venv::walk`, also used by `tyc lsp`):
/// terminates on symlink cycles, skips links that leave the tree (with a
/// warning when `warn`), and visits entries in sorted order.
fn walk_into(
    root: &Path,
    ext: &str,
    filter: DirFilter,
    warn: bool,
    acc: &mut Vec<PathBuf>,
) -> Result<()> {
    let walk = Walk {
        ext,
        filter,
        strict: true,
    };
    let files = walk
        .collect(root, &mut |link| {
            if warn {
                eprintln!(
                    "warning: skipping '{}': symlink resolves outside the source tree",
                    link.display()
                );
            }
        })
        .map_err(|e| miette!("{e}"))?;
    acc.extend(files);
    Ok(())
}

/// Every directory strictly below `root` that holds its own `typhon.toml`,
/// in sorted order, found by the same symlink-safe walk `tyc check` uses for
/// sources (so a nested project is recognised exactly when its files would be
/// collected). `tyc check <dir>` checks each one as a separate project.
pub fn nested_project_dirs(root: &Path) -> Result<Vec<PathBuf>> {
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut manifests = Vec::new();
    // Quiet: the source walks that follow report any skipped symlink once.
    walk_into(root, "toml", DirFilter::None, false, &mut manifests)?;
    let mut dirs: Vec<PathBuf> = manifests
        .into_iter()
        .filter(|p| p.file_name().is_some_and(|n| n == "typhon.toml"))
        .filter_map(|p| p.parent().map(Path::to_path_buf))
        .filter(|dir| dir != root)
        .collect();
    dirs.sort();
    dirs.dedup();
    Ok(dirs)
}

/// Aggregate `pub *` package-facade shapes after `collect_project_shapes`.
///
/// When `<pkg>/__init__.ty` contains a `pub *` marker, the build pipeline
/// synthesises `from .sibling import name1, name2, …` lines so the
/// emitted Python re-exports every sibling module's `pub` surface. The
/// check pipeline never emits Python, so the synthetic imports never run
/// — and a downstream `from pkg import SomeClass` ends up looking for
/// `SomeClass` on `<pkg>/__init__`'s shape (which is empty by
/// construction). This function performs the equivalent aggregation at
/// the SHAPE level: for every `__init__.ty` carrying `pub *`, every
/// `pub`-marked name in every direct sibling module is merged into the
/// package's shape entry, plus every `pub`-aggregated name from each
/// direct sub-package's effective surface.
///
/// Without this, cross-module import flow that uses a `pub *` facade
/// silently loses sealed-union variants, interface shapes, function
/// signatures, and class fields — surfacing as misleading downstream
/// diagnostics (e.g. `tyc::missing_return` on a match the
/// exhaustiveness checker accepted, because the reachability pass
/// can't see the union's variant list). (Bug 2 from the v0.9.0 stress
/// pass on a multi-package app.)
///
/// Aggregation processes packages in deepest-first order so a parent
/// `pub *` __init__ picks up its sub-packages' already-aggregated
/// surface. Cross-sibling collisions are silently resolved by
/// first-write-wins — the build pipeline raises
/// `tyc::pub_name_collision` separately via `detect_pub_star_diagnostics`,
/// which both `tyc check` and `tyc build` already call.
pub fn aggregate_pub_star_shapes(
    shape_map: &mut HashMap<String, ModuleShapes>,
    paths: &[PathBuf],
    src_root: &str,
) {
    use std::collections::HashSet;

    // First pass (only __init__ files): identify packages with `pub *`,
    // and record the `pub_names` of every __init__ regardless of `pub *`
    // status. Reading non-init siblings is deferred to the second pass
    // so projects without any facade pay almost nothing here.
    let mut pub_star_dirs: HashSet<PathBuf> = HashSet::new();
    let mut pub_star_packages: Vec<(PathBuf, PathBuf)> = Vec::new(); // (pkg_dir, init_path)
    let mut init_pub_names: HashMap<PathBuf, Vec<String>> = HashMap::new();
    let mut init_has_pub_star: HashSet<PathBuf> = HashSet::new();
    for path in paths {
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem != "__init__" {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let prep = preprocess(&text);
        init_pub_names.insert(path.clone(), prep.pub_names);
        if !prep.pub_star_lines.is_empty() {
            init_has_pub_star.insert(path.clone());
            if let Some(dir) = path.parent() {
                pub_star_dirs.insert(dir.to_path_buf());
                pub_star_packages.push((dir.to_path_buf(), path.clone()));
            }
        }
    }
    if pub_star_packages.is_empty() {
        return;
    }
    // Second pass: only read non-init files whose parent dir is itself a
    // `pub *` package (the only files whose `pub_names` participate in
    // the merge). Skips most of the project tree.
    let mut module_pub_names: HashMap<PathBuf, Vec<String>> = HashMap::new();
    for path in paths {
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem == "__init__" {
            continue;
        }
        let Some(parent) = path.parent() else {
            continue;
        };
        if !pub_star_dirs.contains(parent) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let prep = preprocess(&text);
        module_pub_names.insert(path.clone(), prep.pub_names);
    }
    // Deepest-first ordering so a parent package picks up an already-
    // aggregated sub-package shape. Sorts by component count descending,
    // then lexicographic for determinism. Stable sort across runs.
    pub_star_packages.sort_by(|a, b| {
        let depth = |p: &Path| p.components().count();
        depth(&b.0).cmp(&depth(&a.0)).then(a.0.cmp(&b.0))
    });
    for (pkg_dir, init_path) in &pub_star_packages {
        let pkg_dotted = path_to_dotted(init_path, src_root);
        let mut merged = shape_map.remove(&pkg_dotted).unwrap_or_default();
        // Direct sibling .ty / .dty modules.
        for path in paths {
            let Some(parent) = path.parent() else {
                continue;
            };
            if parent != pkg_dir.as_path() {
                continue;
            }
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if stem == "__init__" {
                continue;
            }
            // Skip siblings whose `pub_names` couldn't be loaded (a
            // missing entry means the file failed to read in the second
            // pass — without a visibility filter, the `None` branch in
            // `merge_pub_visible` would leak every shape from that
            // module, including private ones). Surface a quiet skip
            // instead. (Gemini PR review #1.)
            let Some(visible_names) = module_pub_names.get(path) else {
                continue;
            };
            let sibling_dotted = path_to_dotted(path, src_root);
            let Some(sibling_shape) = shape_map.get(&sibling_dotted) else {
                continue;
            };
            let visible_set: HashSet<&str> = visible_names.iter().map(|s| s.as_str()).collect();
            // `extend Class:` sentinels name their class relative to the
            // sibling; make them absolute before they move to the package key.
            let sibling_shape =
                tyc_db::absolutise_extension_sentinels(sibling_shape, &sibling_dotted, false);
            merge_pub_visible(
                &mut merged,
                &sibling_shape,
                &sibling_dotted,
                Some(&visible_set),
            );
        }
        // Direct sub-packages: any __init__ whose parent.parent == pkg_dir.
        // Filter the merge through the sub-package's effective public
        // surface so `pub *` doesn't accidentally re-export a private
        // declaration from the sub-package's __init__. Matches the
        // build pipeline's `effective_package_surface`.
        // (Codex / Copilot PR review #3 / #4.)
        for path in paths {
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if stem != "__init__" {
                continue;
            }
            let Some(sub_dir) = path.parent() else {
                continue;
            };
            if sub_dir == pkg_dir.as_path() {
                continue;
            }
            if sub_dir.parent() != Some(pkg_dir.as_path()) {
                continue;
            }
            let sub_dotted = path_to_dotted(path, src_root);
            let Some(sub_shape) = shape_map.get(&sub_dotted) else {
                continue;
            };
            let mut visited: HashSet<PathBuf> = HashSet::new();
            let surface = effective_pub_surface(
                sub_dir,
                paths,
                &init_pub_names,
                &init_has_pub_star,
                &module_pub_names,
                &mut visited,
            );
            let visible_set: HashSet<&str> = surface.iter().map(|s| s.as_str()).collect();
            let sub_shape = tyc_db::absolutise_extension_sentinels(sub_shape, &sub_dotted, true);
            merge_pub_visible(&mut merged, &sub_shape, &sub_dotted, Some(&visible_set));
        }
        shape_map.insert(pkg_dotted, merged);
    }
}

/// Compute the effective public surface name set for `pkg_dir`,
/// mirroring `tyc::commands::build::effective_package_surface`.
/// Returns the set of top-level names this package re-exports through
/// its `pub *` facade — or just its top-level `pub` names if no
/// `pub *`. Cycle-safe via the `visited` set. Used by
/// [`aggregate_pub_star_shapes`] to filter sub-package merges so a
/// parent `pub *` only re-exports its sub-packages' intended exports.
fn effective_pub_surface(
    pkg_dir: &Path,
    paths: &[PathBuf],
    init_pub_names: &HashMap<PathBuf, Vec<String>>,
    init_has_pub_star: &std::collections::HashSet<PathBuf>,
    module_pub_names: &HashMap<PathBuf, Vec<String>>,
    visited: &mut std::collections::HashSet<PathBuf>,
) -> std::collections::HashSet<String> {
    let mut out: std::collections::HashSet<String> = std::collections::HashSet::new();
    if !visited.insert(pkg_dir.to_path_buf()) {
        return out;
    }
    // Locate this package's __init__ (.ty or .dty) in `paths`.
    let init_path = paths.iter().find(|p| {
        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        stem == "__init__" && p.parent() == Some(pkg_dir)
    });
    let Some(init_path) = init_path else {
        return out;
    };
    if let Some(names) = init_pub_names.get(init_path) {
        for n in names {
            out.insert(n.clone());
        }
    }
    if !init_has_pub_star.contains(init_path) {
        return out;
    }
    // Aggregate one level deeper.
    let mut sub_seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for sib_path in paths {
        let Some(sib_parent) = sib_path.parent() else {
            continue;
        };
        let stem = sib_path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if sib_parent == pkg_dir {
            if stem == "__init__" {
                continue;
            }
            if let Some(pubs) = module_pub_names.get(sib_path) {
                for n in pubs {
                    out.insert(n.clone());
                }
            }
            continue;
        }
        if sib_parent.parent() == Some(pkg_dir) && sub_seen.insert(sib_parent.to_path_buf()) {
            for name in effective_pub_surface(
                sib_parent,
                paths,
                init_pub_names,
                init_has_pub_star,
                module_pub_names,
                visited,
            ) {
                out.insert(name);
            }
        }
    }
    out
}

/// Merge `src` into `dst`, keeping only names present in `visible`
/// (when `Some`). `None` re-exports every name in `src` — only safe
/// when the caller already filtered. First-write-wins on collisions so
/// the caller's pre-existing entries dominate. Mirrors the per-entry
/// merge done in `tyc-types::check_module_with_imports`.
fn merge_pub_visible(
    dst: &mut ModuleShapes,
    src: &ModuleShapes,
    source_module: &str,
    visible: Option<&std::collections::HashSet<&str>>,
) {
    let include = |name: &str| -> bool {
        match visible {
            Some(set) => set.contains(name),
            None => true,
        }
    };
    for (name, shape) in &src.class_shapes {
        if name.starts_with("__typhon_builtin_ext_")
            || name.starts_with(tyc_types::EXTENSION_SENTINEL_PREFIX)
        {
            // An `extend BUILTIN:` block's methods (the sentinel class
            // shape) travel through the facade whatever the visibility
            // filter: importing from a module brings its extensions into
            // scope, so importing from a facade brings those of every
            // module it aggregates (review 2026-10-03, W3-02). Methods are
            // merged first-write-wins, like the checker's import merge.
            let entry = dst
                .class_shapes
                .entry(name.clone())
                .or_insert_with(|| shape.clone());
            for (method, sig) in &shape.methods {
                entry
                    .methods
                    .entry(method.clone())
                    .or_insert_with(|| sig.clone());
            }
            continue;
        }
        if include(name) {
            dst.class_shapes.entry(name.clone()).or_insert_with(|| {
                let mut exported = shape.clone();
                // Preserve the leaf declaration across nested facades.
                exported
                    .reexported_from
                    .get_or_insert_with(|| source_module.to_owned());
                exported
            });
        }
    }
    for (name, tps) in &src.class_type_params {
        if include(name) {
            dst.class_type_params
                .entry(name.clone())
                .or_insert_with(|| tps.clone());
        }
    }
    for (name, arity) in &src.function_arities {
        if include(name) {
            dst.function_arities
                .entry(name.clone())
                .or_insert_with(|| arity.clone());
        }
    }
    for (name, variants) in &src.sealed_unions {
        if include(name) {
            dst.sealed_unions
                .entry(name.clone())
                .or_insert_with(|| variants.clone());
        }
    }
    for (name, runtime_checkable) in &src.interfaces {
        if include(name) {
            dst.interfaces
                .entry(name.clone())
                .or_insert(*runtime_checkable);
        }
    }
    // The remaining tables were not carried through the facade before
    // the 2026-09-30 review (§4.2 / §4.6): a `newtype` re-exported by
    // `pub *` did not widen to its base, and a write to a field of a
    // re-exported `frozen` class was not rejected. Every table
    // `ModuleShapes` publishes is merged, under the same visibility
    // filter and first-write-wins rule.
    for (name, base) in &src.newtypes {
        if include(name) {
            dst.newtypes
                .entry(name.clone())
                .or_insert_with(|| base.clone());
        }
    }
    for (name, alias) in &src.type_aliases {
        if include(name) {
            dst.type_aliases
                .entry(name.clone())
                .or_insert_with(|| alias.clone());
        }
    }
    for (name, members) in &src.enums {
        if include(name) {
            dst.enums
                .entry(name.clone())
                .or_insert_with(|| members.clone());
        }
    }
    for name in &src.frozen_classes {
        if include(name) {
            dst.frozen_classes.insert(name.clone());
        }
    }
    for name in &src.gatherable_async_fns {
        if include(name) {
            dst.gatherable_async_fns.insert(name.clone());
        }
    }
    for (name, variances) in &src.class_param_variance {
        if include(name) {
            dst.class_param_variance
                .entry(name.clone())
                .or_insert_with(|| variances.clone());
        }
    }
    // HKT constructor-variable names (`F` in `class Functor[F[_]]`) are
    // type-parameter identifiers, never exported names, so the visibility
    // filter does not apply — same as the checker's own import merge.
    for name in &src.hkt_param_names {
        dst.hkt_param_names.insert(name.clone());
    }
}

#[cfg(test)]
mod tests {
    /// A symlink under `src/` that resolves outside the tree is skipped (so
    /// `tyc fmt src/` cannot rewrite a file outside the project and
    /// `tyc check src/` cannot be pointed at `/usr`), while a link that
    /// stays inside the tree is still followed.
    #[cfg(unix)]
    #[test]
    fn collector_skips_symlinks_that_leave_the_tree() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("ext.ty"), "let x: int = 1\n").unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join("inner")).unwrap();
        std::fs::write(src.join("inner").join("real.ty"), "let y: int = 2\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), src.join("linkdir")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("ext.ty"), src.join("linkfile.ty")).unwrap();
        std::os::unix::fs::symlink(src.join("inner"), src.join("alias")).unwrap();
        let files = super::collect_ty_files(&src).unwrap();
        let names: Vec<String> = files
            .iter()
            .map(|p| p.strip_prefix(&src).unwrap().to_string_lossy().into_owned())
            .collect();
        // Whichever path reached `real.ty` first (`alias/` sorts before
        // `inner/`) is the one listed; the point is that it is listed once.
        assert!(names.iter().any(|n| n.ends_with("real.ty")), "{names:?}");
        assert!(
            !names
                .iter()
                .any(|n| n.starts_with("linkdir") || n == "linkfile.ty"),
            "escaping links must be skipped: {names:?}"
        );
        // The in-tree alias resolves to a directory already visited, so it
        // is deduplicated rather than listed twice — but never rejected.
        assert_eq!(names.iter().filter(|n| n.ends_with("real.ty")).count(), 1);
    }

    use super::*;
    use crate::config::TyphonConfig;

    #[test]
    fn nested_facades_preserve_the_factory_class_owner() {
        let src = tyc_db::extract_shapes_for_path(
            "pkg/models/user.ty",
            "pub class User:\n    id: int\n\npub def make_user() -> User:\n    return User(1)\n",
        );
        let mut models = ModuleShapes::default();
        let mut pkg = ModuleShapes::default();
        merge_pub_visible(&mut models, &src, "pkg.models.user", None);
        merge_pub_visible(&mut pkg, &models, "pkg.models", None);
        assert_eq!(
            pkg.imported_function("pkg", "make_user")
                .unwrap()
                .return_type,
            tyc_types::Type::Class("pkg.models.user.User".to_owned())
        );
    }

    /// A `pub *` facade must carry every shape table the consumer's checker
    /// reads, not just classes and functions: without `newtypes` a
    /// re-exported `newtype UserId = int` behaved as a plain class at the
    /// facade's call sites, and without `frozen_classes` a write to a
    /// re-exported frozen class's field passed unnoticed (review
    /// 2026-09-30 §4.6).
    #[test]
    fn merge_pub_visible_carries_every_shape_table_for_visible_names() {
        let mut src = ModuleShapes::default();
        src.newtypes
            .insert("UserId".to_owned(), tyc_types::Type::Int);
        src.frozen_classes.insert("Point".to_owned());
        src.enums.insert("Color".to_owned(), vec!["RED".to_owned()]);
        src.type_aliases
            .insert("Pair".to_owned(), (Vec::new(), tyc_types::Type::Int));
        src.class_param_variance
            .insert("Box".to_owned(), vec![tyc_types::Variance::Covariant]);
        src.gatherable_async_fns.insert("fetch".to_owned());
        src.hkt_param_names.insert("F".to_owned());

        let mut dst = ModuleShapes::default();
        let visible: std::collections::HashSet<&str> =
            ["UserId", "Point", "Color", "Pair", "Box", "fetch"]
                .into_iter()
                .collect();
        merge_pub_visible(&mut dst, &src, "pkg.models", Some(&visible));
        assert!(dst.newtypes.contains_key("UserId"));
        assert!(dst.frozen_classes.contains("Point"));
        assert!(dst.enums.contains_key("Color"));
        assert!(dst.type_aliases.contains_key("Pair"));
        assert!(dst.class_param_variance.contains_key("Box"));
        assert!(dst.gatherable_async_fns.contains("fetch"));
        assert!(
            dst.hkt_param_names.contains("F"),
            "HKT names are not name-scoped"
        );

        // Names outside the visible set stay out.
        let mut narrow = ModuleShapes::default();
        let only: std::collections::HashSet<&str> = ["UserId"].into_iter().collect();
        merge_pub_visible(&mut narrow, &src, "pkg.models", Some(&only));
        assert!(narrow.newtypes.contains_key("UserId"));
        assert!(!narrow.frozen_classes.contains("Point"));
        assert!(!narrow.enums.contains_key("Color"));
    }

    /// `extend BUILTIN:` methods are a module's extension surface, not a
    /// name it exports: they travel through a `pub *` facade whatever the
    /// visibility filter, merged method by method first-write-wins
    /// (review 2026-10-03, W3-02).
    #[test]
    fn merge_pub_visible_carries_builtin_extensions() {
        let shapes = |src: &str| {
            let prep = preprocess(src);
            let module = tyc_syntax::parse_module(&prep.python_source)
                .expect("parse failed")
                .into_syntax();
            tyc_types::extract_module_shapes(&module)
        };
        let a = shapes("extend str:\n    def slug(self) -> str:\n        return self\n");
        let b = shapes(
            "extend str:\n    def shout(self) -> str:\n        return self\n\n\
             class Private:\n    x: int\n",
        );
        assert!(a.class_shapes.contains_key("__typhon_builtin_ext_str"));
        let mut dst = ModuleShapes::default();
        let none: std::collections::HashSet<&str> = std::collections::HashSet::new();
        merge_pub_visible(&mut dst, &a, "pkg.a", Some(&none));
        merge_pub_visible(&mut dst, &b, "pkg.b", Some(&none));
        let merged = &dst.class_shapes["__typhon_builtin_ext_str"];
        assert!(merged.methods.contains_key("slug"));
        assert!(merged.methods.contains_key("shout"));
        assert!(!dst.class_shapes.contains_key("Private"));
    }

    fn config_with_methods_in_class_body(severity: &str) -> TyphonConfig {
        let mut c = TyphonConfig::default();
        c.strictness.methods_in_class_body = severity.into();
        c
    }

    fn method_in_class_body_warning() -> TycError {
        TycError::method_in_class_body("Button", "draw", "<test>", "x", 0, 1)
    }

    #[test]
    fn methods_in_class_body_warn_keeps_as_warning() {
        let mut diags = Diagnostics::new();
        diags.push_warning(method_in_class_body_warning());
        let out = apply_strictness(diags, &config_with_methods_in_class_body("warn"));
        assert_eq!(out.errors().len(), 0);
        assert_eq!(out.warning_count(), 1);
    }

    #[test]
    fn methods_in_class_body_error_promotes_to_error() {
        let mut diags = Diagnostics::new();
        diags.push_warning(method_in_class_body_warning());
        let out = apply_strictness(diags, &config_with_methods_in_class_body("error"));
        assert_eq!(out.errors().len(), 1);
        assert_eq!(out.warning_count(), 0);
    }

    #[test]
    fn methods_in_class_body_off_drops_the_diagnostic() {
        let mut diags = Diagnostics::new();
        diags.push_warning(method_in_class_body_warning());
        let out = apply_strictness(diags, &config_with_methods_in_class_body("off"));
        assert_eq!(out.errors().len(), 0);
        assert_eq!(out.warning_count(), 0);
    }

    #[test]
    fn collect_py_files_picks_up_top_level_py_files() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.py"), "x = 1").unwrap();
        std::fs::write(tmp.path().join("b.py"), "x = 2").unwrap();
        std::fs::write(tmp.path().join("c.ty"), "let x: int = 3").unwrap();
        let files = collect_py_files(tmp.path()).unwrap();
        assert_eq!(files.len(), 2);
        let names: Vec<String> = files
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"a.py".to_string()));
        assert!(names.contains(&"b.py".to_string()));
    }

    #[test]
    fn collect_py_files_recurses_into_subdirectories() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("pkg");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("nested.py"), "x = 1").unwrap();
        let files = collect_py_files(tmp.path()).unwrap();
        assert_eq!(files.len(), 1);
        assert!(files[0].ends_with("pkg/nested.py"));
    }

    #[test]
    fn collect_py_files_skips_excluded_directories() {
        let tmp = tempfile::tempdir().unwrap();
        for dirname in ["__pycache__", "tests", ".venv", "build", ".hidden"] {
            let d = tmp.path().join(dirname);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("skip.py"), "x = 1").unwrap();
        }
        std::fs::write(tmp.path().join("keep.py"), "x = 1").unwrap();
        let files = collect_py_files(tmp.path()).unwrap();
        assert_eq!(files.len(), 1, "only keep.py should be returned: {files:?}");
        assert!(files[0].ends_with("keep.py"));
    }

    #[test]
    fn collect_py_files_missing_root_returns_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("nope");
        let files = collect_py_files(&missing).unwrap();
        assert!(files.is_empty());
    }

    #[test]
    fn methods_in_class_body_does_not_affect_other_warnings() {
        // Promoting MethodInClassBody to error must not also promote other
        // warnings (e.g. UnusedImport, which has its own knob).
        let mut diags = Diagnostics::new();
        diags.push_warning(method_in_class_body_warning());
        diags.push_warning(TycError::unused_import("os", "<test>", "import os", 0, 9));
        let mut config = TyphonConfig::default();
        config.strictness.unused_import = "warn".into();
        config.strictness.methods_in_class_body = "error".into();
        let out = apply_strictness(diags, &config);
        // MethodInClassBody promoted, UnusedImport stays a warning.
        assert_eq!(out.errors().len(), 1);
        assert_eq!(out.warning_count(), 1);
        assert!(matches!(
            out.errors()[0],
            TycError::MethodInClassBody { .. }
        ));
    }

    // ── stub-check tests ──────────────────────────────────────────────────

    fn stub_mismatch_warning() -> TycError {
        TycError::stub_mismatch(
            "missing in implementation: foo",
            "<test>",
            "stub content",
            0,
            1,
        )
    }

    #[test]
    fn stub_check_error_promotes_stub_mismatch_to_error() {
        // Default: stub-check = "error" → StubMismatch promoted to error.
        let mut diags = Diagnostics::new();
        diags.push_warning(stub_mismatch_warning());
        let config = TyphonConfig::default(); // stub_check defaults to "error"
        let out = apply_strictness(diags, &config);
        assert_eq!(
            out.errors().len(),
            1,
            "StubMismatch must be an error with stub-check=error"
        );
        assert_eq!(out.warning_count(), 0);
        assert!(matches!(out.errors()[0], TycError::StubMismatch { .. }));
    }

    #[test]
    fn stub_check_warn_keeps_stub_mismatch_as_warning() {
        let mut diags = Diagnostics::new();
        diags.push_warning(stub_mismatch_warning());
        let mut config = TyphonConfig::default();
        config.strictness.stub_check = "warn".into();
        let out = apply_strictness(diags, &config);
        assert_eq!(
            out.errors().len(),
            0,
            "StubMismatch must stay warning with stub-check=warn"
        );
        assert_eq!(out.warning_count(), 1);
        assert!(matches!(out.warnings()[0], TycError::StubMismatch { .. }));
    }

    #[test]
    fn stub_check_off_drops_stub_mismatch() {
        let mut diags = Diagnostics::new();
        diags.push_warning(stub_mismatch_warning());
        let mut config = TyphonConfig::default();
        config.strictness.stub_check = "off".into();
        let out = apply_strictness(diags, &config);
        assert_eq!(
            out.errors().len(),
            0,
            "StubMismatch must be dropped with stub-check=off"
        );
        assert_eq!(out.warning_count(), 0);
    }

    #[test]
    fn stub_check_does_not_affect_other_warnings() {
        // stub-check = "off" must not drop unrelated warnings.
        let mut diags = Diagnostics::new();
        diags.push_warning(stub_mismatch_warning());
        diags.push_warning(method_in_class_body_warning());
        let mut config = TyphonConfig::default();
        config.strictness.stub_check = "off".into();
        let out = apply_strictness(diags, &config);
        // StubMismatch dropped; MethodInClassBody is warn by default → kept
        // (stub-check=error is the default so we also need to neutralise the
        // normal stub promotion; with stub-check=off the stub is gone; the
        // method warning stays as warning because methods-in-class-body="warn").
        assert_eq!(out.errors().len(), 0);
        assert_eq!(
            out.warning_count(),
            1,
            "MethodInClassBody warning must survive stub-check=off"
        );
        assert!(matches!(
            out.warnings()[0],
            TycError::MethodInClassBody { .. }
        ));
    }
}
