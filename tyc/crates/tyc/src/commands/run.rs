//! `tyc run` — execute a Typhon program.
//!
//! Default mode: the in-process tree-walking VM from `tyc-vm`. No `.py` is
//! ever written; the runtime is the same Rust binary that hosts the
//! compiler. This is the path you want for scripts, tests, and any program
//! that stays inside Typhon's native semantics.
//!
//! `--compile` mode: the legacy "build then exec CPython" path. Use this
//! when the program reaches into CPython libraries (`numpy`, `requests`,
//! `pydantic`, …) that the VM cannot evaluate natively, or when you want
//! the exact output `tyc build` would produce.
//!
//! When `--compile` is passed:
//!
//! * **Persistent (default).** Builds into the configured `out` dir
//!   (default `build/`).  Subsequent runs hit the incremental Salsa
//!   cache, and `.py.map` sidecars stay on disk so a post-crash
//!   `tyc trace` can map frames back to `.ty`.
//! * **`--temp` (`-t`).** Builds into a fresh `tempfile::tempdir()` that
//!   is removed when the process exits.  The "tyx in-memory" mode — no
//!   project pollution, ideal for quick one-shot iteration.  Trades the
//!   incremental cache and on-disk source map for a clean tree.
//!
//! Exit-code semantics: `tyc run` exits with the program's own exit code
//! (via `process::exit`) so shell pipelines see the child's status verbatim.
//! Build failures, parse errors, and spawn failures surface as normal miette
//! errors with exit code 1.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Args;
use miette::{miette, Result};
use tempfile::TempDir;

use crate::commands::build::{self, BuildArgs};
use crate::commands::check::{self, CheckArgs};
use crate::config::TyphonConfig;

/// The `--python` default. Recognised as "not explicitly chosen" by
/// [`resolve_interpreter`], which then prefers the project's own venv or a
/// `python3.<minor>` matching `[python] target`.
const DEFAULT_PYTHON: &str = "python3";

/// Arguments for `tyc run`.
#[derive(Args, Debug)]
pub struct RunArgs {
    /// Project directory or a single `.ty` source file. A file under the
    /// configured source tree uses its enclosing project's settings.
    #[arg(value_name = "PATH", default_value = ".")]
    pub path: PathBuf,

    /// Build then exec CPython instead of running the in-process VM.
    /// Use this when your program imports CPython libraries the VM
    /// doesn't speak natively (numpy, requests, …).
    #[arg(long, alias = "no-vm")]
    pub compile: bool,

    /// Entry-point `.py` (relative to the build dir) for `--compile` mode.
    /// Defaults to `main.py`. Requires `--compile`.
    #[arg(
        long,
        value_name = "FILE",
        default_value = "main.py",
        requires = "compile"
    )]
    pub entry: PathBuf,

    /// Python interpreter to use for the compiled path (defaults to the
    /// project's `.venv`, else `python3.<minor>` for `[python] target`,
    /// else `python3`). Applies to `--compile` and to the automatic
    /// fallback the VM takes for an unmodelled import.
    /// `None` when the flag was not given: `--python python3` has to mean
    /// *that* interpreter, not "fall back to the venv", so the default
    /// cannot be baked in as a string.
    #[arg(long, value_name = "PATH")]
    pub python: Option<String>,

    /// Build into a temporary directory that is deleted when the process
    /// exits, instead of the configured `out` dir. No build artifacts
    /// persist on disk — the "tyx in-memory" mode. Implies a fresh build
    /// every invocation. Requires `--compile`.
    #[arg(long, short = 't', conflicts_with = "no_build", requires = "compile")]
    pub temp: bool,

    /// Skip rebuilding; assume the `build/` directory is already current.
    /// Incompatible with `--temp`. Requires `--compile`.
    #[arg(long, requires = "compile")]
    pub no_build: bool,

    /// Require the VM. Pydantic validation and template strings fail
    /// before execution. Unsupported imports surface the VM's own error.
    #[arg(long, conflicts_with = "compile")]
    pub no_fallback: bool,

    /// Extra arguments forwarded to the program after `--`.
    #[arg(last = true, value_name = "ARGS")]
    pub script_args: Vec<String>,
}

pub fn run(args: RunArgs) -> Result<()> {
    if !args.compile {
        return run_vm(args);
    }
    let mut args = args;
    // An entry under [project] src belongs to that project even when the
    // caller supplied a file (including an automatic fallback). Compile its
    // full import graph with its own target, venv and configuration.
    let mut scaffold_guard: Option<TempDir> = None;
    let mut source_label = None;
    if args.path.is_file() {
        if args.path.extension().is_none_or(|ext| ext != "ty") {
            return Err(miette!(
                "expected a .ty script, got '{}'",
                args.path.display()
            ));
        }
        if args.no_build {
            return Err(miette!(
                "--no-build needs an existing project build directory and \
                 cannot be combined with a single-file path; drop --no-build \
                 (or run inside a `tyc init` project)."
            ));
        }
        let src_file = args
            .path
            .canonicalize()
            .map_err(|e| miette!("cannot resolve path '{}': {}", args.path.display(), e))?;
        let parent = src_file
            .parent()
            .ok_or_else(|| miette!("missing source directory"))?;
        let project = TyphonConfig::load(parent)
            .map_err(|e| miette!("{e}"))?
            .and_then(|(toml, config)| {
                let root = toml.parent()?;
                let src = root.join(config.project.src).canonicalize().ok()?;
                let rel = src_file.strip_prefix(src).ok()?;
                Some((root.to_owned(), rel.with_extension("py")))
            });
        args.temp = true;
        if let Some((root, entry)) = project {
            args.path = root;
            if args.entry == Path::new("main.py") {
                args.entry = entry;
            }
        } else {
            // A standalone file gets a disposable project. Keep its own name:
            // a script that imports `main` must never be overwritten by main.ty.
            let file_name = src_file
                .file_name()
                .ok_or_else(|| miette!("missing script name"))?;
            if args.entry == Path::new("main.py") {
                args.entry = PathBuf::from(file_name).with_extension("py");
            }
            let (scaffold, mut labels) = stage_script(&src_file)?;
            // Diagnostics from the build must name the file the user ran, not
            // the staged copy inside the scaffold.
            labels.insert(PathBuf::from(file_name), args.path.clone());
            source_label = Some(labels);
            args.path = scaffold.path().to_path_buf();
            scaffold_guard = Some(scaffold);
        }
    }
    let scaffold_no_sync = scaffold_guard.is_some();
    // 1. Keep temporary builds alive across the child process. A standalone
    // script's scaffold already provides its own private output parent.
    let (out_dir, _tmp_guard, project_root_for_python): (PathBuf, Option<TempDir>, PathBuf) =
        if scaffold_no_sync {
            (args.path.join("build"), None, args.path.clone())
        } else if args.temp {
            let tmp = tempfile::Builder::new()
                .prefix("tyc-run-")
                .tempdir()
                .map_err(|e| miette!("cannot create temp directory: {e}"))?;
            let root = args
                .path
                .canonicalize()
                .unwrap_or_else(|_| args.path.clone());
            let (root, config) = match TyphonConfig::load(&root).map_err(|e| miette!("{e}"))? {
                Some((toml_path, cfg)) => {
                    (toml_path.parent().map(Path::to_owned).unwrap_or(root), cfg)
                }
                None => (root, TyphonConfig::default()),
            };
            // A package needs its parent on sys.path. Give the temporary
            // build a private parent instead of exposing the shared temp
            // directory and every other project in it.
            (
                build::temporary_output(tmp.path(), &root, &config),
                Some(tmp),
                root,
            )
        } else {
            // Resolve the persistent `out` dir the same way `tyc build` does
            // so the entry-point lookup matches what was just emitted.
            let invocation_root = args
                .path
                .canonicalize()
                .map_err(|e| miette!("cannot resolve path '{}': {}", args.path.display(), e))?;
            let (config_dir, config) = match TyphonConfig::load(&invocation_root) {
                Ok(Some((toml_path, cfg))) => {
                    let dir = toml_path
                        .parent()
                        .map(|p| p.to_path_buf())
                        .unwrap_or_else(|| invocation_root.clone());
                    (dir, cfg)
                }
                Ok(None) => (invocation_root.clone(), TyphonConfig::default()),
                Err(e) => return Err(miette!("{e}")),
            };
            let out = config_dir.join(&config.project.out);
            (out, None, config_dir)
        };

    // 2. Build the project unless --no-build was passed.  When --temp is
    //    set we always build (clap's conflicts_with already rejected
    //    --no-build + --temp).  Pass an explicit `out` only for --temp;
    //    leaving it None lets `tyc build` pick its own configured dir.
    if !args.no_build {
        let build_args = BuildArgs {
            path: args.path.clone(),
            out: if args.temp {
                Some(out_dir.clone())
            } else {
                None
            },
            no_format: false,
            check: false,
            no_sync: args.temp,
            with_ty: false,
            optimise: false,
            source_label,
        };
        // --no-sync alone still merges pyproject.toml. A file run or
        // --temp uses existing project settings and the interpreter without
        // writing manifests, refreshing locks or provisioning a new venv.
        if args.temp {
            build::run_scratch(build_args)?;
        } else {
            build::run(build_args)?;
        }
    }

    let entry = out_dir.join(&args.entry);
    if !entry.exists() {
        return Err(miette!(
            "entry-point '{}' does not exist; pass --entry or drop --no-build",
            entry.display()
        ));
    }

    // 3. Spawn the entry as a script or a package module.
    let interpreter = resolve_interpreter(&args, &project_root_for_python);
    let executable = Path::new(&interpreter);
    let mut cmd = if executable.is_relative() && executable.components().count() > 1 {
        // Resolve a relative --python from the caller's cwd before changing
        // it for the child. Do not canonicalise a venv's interpreter symlink.
        Command::new(std::path::absolute(executable).map_err(|e| miette!("{e}"))?)
    } else {
        Command::new(executable)
    };
    apply_runtime_env(&mut cmd, &project_root_for_python);
    if !scaffold_no_sync {
        cmd.current_dir(&project_root_for_python);
    }
    // A namespace directory between the package and the entry needs no
    // __init__.py. Stop at the output boundary, never at a package that
    // happens to contain the project on disk.
    let in_package = entry
        .ancestors()
        .skip(1)
        .take_while(|dir| dir.starts_with(&out_dir))
        .any(|dir| dir.join("__init__.py").is_file());
    if in_package {
        cmd.args(["-c", RUN_PACKAGE_ENTRY])
            .arg(&entry)
            .arg(&out_dir);
    } else {
        if entry.parent() != Some(out_dir.as_path()) {
            // A nested script gets its own directory on sys.path from
            // CPython, but imports helpers and the runtime from the root.
            let existing = std::env::var_os("PYTHONPATH");
            let paths = std::iter::once(out_dir.clone())
                .chain(existing.iter().flat_map(std::env::split_paths));
            cmd.env(
                "PYTHONPATH",
                std::env::join_paths(paths).map_err(|e| miette!("invalid PYTHONPATH: {e}"))?,
            );
        }
        cmd.arg(&entry);
    }
    cmd.args(&args.script_args);

    let status = cmd
        .status()
        .map_err(|e| miette!("cannot spawn '{}': {e}", interpreter))?;

    // 4. Propagate the child's exit code verbatim, but drop the TempDir
    //    guard first so its Drop runs — process::exit skips destructors.
    let code = status.code().unwrap_or(1);
    drop(_tmp_guard);
    // `process::exit` skips destructors — release the single-file
    // scaffold explicitly too, or every `tyc run --compile script.ty`
    // leaks a temp directory.
    drop(scaffold_guard);
    std::process::exit(code);
}

/// Run the chosen file with a module's import context. `python -m` resolves
/// the name again: foo.bar.py can select foo/bar.py, foo.py can select
/// foo/__main__.py, and selecting __init__.py can execute it twice.
/// Paths and arguments travel through argv, never through Python source.
const RUN_PACKAGE_ENTRY: &str = r#"
import importlib.machinery, importlib.util, os, sys

entry, root = sys.argv[1:3]
sys.argv[:3] = [entry]
root = os.path.abspath(root)
base = root
if os.path.isfile(os.path.join(root, "__init__.py")):
    base = os.path.dirname(root)
sys.path[:0] = [root] if root == base else [base, root]
if root != base:
    # Handwritten Python helpers are copied verbatim. Resolve their bare
    # local imports through the package too, on first use. In particular,
    # typhon_runtime.Ok and app.typhon_runtime.Ok must be the same class.
    owner = os.path.basename(root)
    local, namespaces = set(), set()
    for item in os.scandir(root):
        if item.is_file() and item.name.endswith(".py"):
            local.add(item.name[:-3])
        elif item.is_dir():
            if os.path.isfile(os.path.join(item.path, "__init__.py")):
                local.add(item.name)
            else:
                namespaces.add(item.name)
    local.discard(owner)
    namespaces.discard(owner)
    class PackageSource:
        def __init__(self, loader, alias):
            self.loader = loader
            self.alias = alias
        def __getattr__(self, name):
            # Discovery tools such as runpy may request get_code directly.
            return getattr(self.loader, name)
        def create_module(self, spec):
            return self.loader.create_module(spec)
        def exec_module(self, module):
            # Publish the real, partially initialized module before running
            # its body. A sibling in a cycle can already read earlier names.
            module.__loader__ = module.__spec__.loader = self.loader
            alias = self.alias
            if getattr(sys.modules.get(alias), "__loader__", None) is aliases:
                sys.modules[alias] = module
            try:
                self.loader.exec_module(module)
            except BaseException:
                # The cycle may also have started with a qualified import,
                # creating a bare alias partway through execution.
                if sys.modules.get(alias) is module:
                    del sys.modules[alias]
                raise
    class PackageAliases:
        def find_spec(self, fullname, path=None, target=None):
            if target is None and path is not None and fullname.startswith(owner + "."):
                found = importlib.machinery.PathFinder.find_spec(fullname, path)
                if (found and isinstance(found.loader, importlib.machinery.SourceFileLoader)
                        and found.origin and found.origin.startswith(root + os.sep)):
                    found.loader = PackageSource(found.loader, fullname[len(owner) + 1:])
                    return found
                return None
            head = fullname.partition(".")[0]
            if head in local:
                return importlib.util.spec_from_loader(fullname, self)
            # Leave the namespace itself to Python: another sys.path entry
            # can provide a regular package or additional namespace portions.
            # Only rebind a child that would load Python from this output.
            if path is not None and head in namespaces:
                found = importlib.machinery.PathFinder.find_spec(fullname, path)
                if (found and found.origin and found.origin.startswith(root + os.sep)
                        and found.origin.endswith(".py")):
                    return importlib.util.spec_from_loader(fullname, self)
        def create_module(self, spec):
            return None
        def exec_module(self, module):
            name = module.__name__
            sys.modules[name] = importlib.import_module(owner + "." + name)
    aliases = PackageAliases()
    sys.meta_path.insert(0, aliases)
package = os.path.relpath(os.path.dirname(entry), base).replace(os.sep, ".")
stem = os.path.splitext(os.path.basename(entry))[0]
if stem == "__init__":
    name = package
else:
    # A dot in the filename is not a package separator.
    name = package + "." + ("__main__" if "." in stem else stem)
parent = name.rpartition(".")[0]
if parent:
    importlib.import_module(parent)
spec = importlib.util.spec_from_file_location(name, entry)
module = importlib.util.module_from_spec(spec)
module.__name__ = "__main__"
sys.modules["__main__"] = module
if stem == "__init__":
    sys.modules[name] = module
with open(entry, "rb") as source:
    code = compile(source.read(), entry, "exec")
exec(code, module.__dict__)
"#;

/// The interpreter to exec the built program with.
///
/// An explicit `--python` always wins. Otherwise the default `python3` is
/// only a last resort: a project targeting 3.13+ must not be run by
/// whatever `python3` happens to be first on `PATH` (3.11 on many
/// systems), because the emitted code uses PEP 695 syntax that older
/// interpreters reject with a `SyntaxError`. Prefer, in order, the
/// project's own `.venv` (which `uv sync` provisions for the configured
/// target), then `python3.<minor>` for that target, then `python3`.
fn resolve_interpreter(args: &RunArgs, project_root: &std::path::Path) -> String {
    project_interpreter(args.python.as_deref(), project_root)
}

/// [`resolve_interpreter`] without the `RunArgs`, for `tyc profile`.
pub(crate) fn project_interpreter(
    explicit: Option<&str>,
    project_root: &std::path::Path,
) -> String {
    if let Some(explicit) = explicit {
        return explicit.to_owned();
    }
    // The project's venv (`.venv`, `$UV_PROJECT_ENVIRONMENT`, a workspace
    // `.venv` in an ancestor, or `$VIRTUAL_ENV`) — the same discovery the
    // type checker's introspection uses, so the program runs on the
    // interpreter its third-party calls were checked against.
    if let Some(python) =
        tyc_venv::find_venv(project_root).and_then(|v| tyc_venv::dists::venv_python(&v))
    {
        return python.to_string_lossy().into_owned();
    }
    let target = TyphonConfig::load(project_root)
        .ok()
        .flatten()
        .map(|(_, cfg)| cfg.python.target)
        .unwrap_or_default();
    // `3.13` / `3.14t` → `python3.13` / `python3.14`.
    let minor: String = target
        .split('.')
        .nth(1)
        .unwrap_or_default()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    if !minor.is_empty() {
        let versioned = format!("python3.{minor}");
        if which_on_path(&versioned) {
            return versioned;
        }
    }
    DEFAULT_PYTHON.to_owned()
}

/// How to spawn the built entry point: `Some((cwd, "pkg.sub.main"))` for
/// module mode (`python -m …`) when the entry sits inside a package, `None`
/// for script mode (`python build/main.py`). Used by the sampling profiler,
/// which accepts a module name or script instead of a Python launcher.
pub(crate) fn module_invocation(entry: &std::path::Path) -> Option<(std::path::PathBuf, String)> {
    entry
        .parent()
        .filter(|p| p.join("__init__.py").exists())
        .map(|entry_parent| {
            let mut segments: Vec<String> = vec![entry
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("main")
                .to_owned()];
            let mut current: Option<&std::path::Path> = Some(entry_parent);
            while let Some(dir) = current {
                if !dir.join("__init__.py").exists() {
                    break;
                }
                let name = match dir.file_name().and_then(|s| s.to_str()) {
                    Some(n) => n.to_owned(),
                    None => break,
                };
                segments.push(name);
                current = dir.parent();
            }
            // `segments` was built leaf → root; the cwd must sit
            // immediately above the topmost package so `-m pkg.sub.x`
            // resolves it.
            let workdir = current
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
            segments.reverse();
            (workdir, segments.join("."))
        })
}

/// Whether `name` resolves to an executable on `PATH`.
fn which_on_path(name: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    // On Windows an executable is only found with one of `PATHEXT`'s
    // suffixes appended: `python3.13` never matches `python3.13.exe`.
    let mut names: Vec<String> = vec![name.to_owned()];
    if cfg!(windows) {
        let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
        for ext in exts.split(';').filter(|e| !e.is_empty()) {
            names.push(format!("{name}{ext}"));
        }
    }
    std::env::split_paths(&paths).any(|dir| names.iter().any(|n| dir.join(n).is_file()))
}

/// Default execution path — the in-process tree-walking VM. Resolves the
/// entry-point source file from `args.path` (a `.ty` file directly, or the
/// project root containing `src/main.ty`), then evaluates it. The script's
/// `sys.argv` is populated from `args.script_args`, with `argv[0]` set to
/// the entry-point path.
///
/// Before stepping the VM we run the same static checker `tyc check`
/// would run, so Typhon-specific diagnostics (`unknown_name`,
/// `pattern_shadows_outer`, `unsafe_value_leak`, `blocking_in_async`, …)
/// surface consistently with `tyc build` instead of crashing the VM
/// with a runtime `NameError` later. The `TYC_SKIP_CHECK=1` env var
/// disables this for the rare case where you want the legacy
/// run-only-the-VM behaviour (mostly: probing the VM against
/// deliberately-broken inputs in stress harnesses).
fn run_vm(args: RunArgs) -> Result<()> {
    let entry = resolve_vm_entry(&args.path)?;
    // `tyc run` is contractually a drop-in for `tyc build` + CPython, and
    // the VM models a documented subset of the stdlib. Rather than dying
    // with `ModuleNotFoundError` on a program the compiled path runs fine,
    // take that path automatically. The decision is made *before* the
    // pre-run check and before any user code runs, so a program never
    // half-executes and then restarts, and its diagnostics are reported
    // once (by the build) rather than by both paths.
    // Set the target first: the fallback scan below asks the VM which
    // exports each module has, and some depend on it (`re.prefixmatch`).
    if let Some((major, minor)) = vm_python_target(&entry) {
        tyc_vm::set_python_target(major, minor);
    }
    // The VM inlines `comptime` values itself; give it the project's
    // `[env] allow` list (the default refuses credential-named variables).
    if let Some((_, cfg)) = entry
        .canonicalize()
        .ok()
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
        .and_then(|dir| TyphonConfig::load(&dir).ok().flatten())
    {
        crate::commands::util::apply_comptime_env_policy(&cfg);
    }
    let mut missing = unmodelled_references(&args.path, &entry);
    if args.no_fallback {
        // These operations would either bypass real model validation or
        // fail after earlier statements have already had side effects.
        if let Some(reason) = missing.as_ref().and_then(|items| {
            items
                .iter()
                .find(|item| matches!(item.as_str(), MODEL_VALIDATION | TEMPLATE_STRINGS))
        }) {
            return Err(miette!(
                "the VM cannot run {reason}. Remove --no-fallback or use --compile"
            ));
        }
    } else {
        // PEP 810's global mode changes *when* every import runs; the VM
        // imports eagerly.
        if vm_lazy_imports_all(&entry) {
            missing
                .get_or_insert_with(Vec::new)
                .push("`[optimise] lazy-imports = \"all\"`".to_owned());
        }
        if let Some(missing) = missing {
            eprintln!(
                "note: `{}` {} not modelled by the in-process VM — running via \
                 `--compile` (build + CPython) so the program behaves as it \
                 does after `tyc build`. Pass `--no-fallback` to require the VM.",
                missing.join("`, `"),
                if missing.len() == 1 { "is" } else { "are" },
            );
            let mut compiled = args;
            compiled.compile = true;
            return run(compiled);
        }
    }
    if std::env::var_os("TYC_SKIP_CHECK").is_none() {
        check::run(CheckArgs {
            paths: vm_check_scope(&args.path, &entry),
            stubs: false,
            quiet_success: true,
            with_ty: false,
        })?;
    }
    let code = tyc_vm::run_file(&entry, &args.script_args).map_err(|e| miette!("{e}"))?;
    std::process::exit(code);
}

const MODEL_VALIDATION: &str = "Pydantic model validation";
const TEMPLATE_STRINGS: &str = "template strings";

/// Modules the program imports, and `module.attr` names it reads, that the
/// VM cannot serve — or `None` when every import is either VM-modelled or a
/// module of this project, and every attribute read on a modelled module is
/// one its VM model exports (or one the program assigns itself).
///
/// Scans the same file set the pre-run check covers, so an unmodelled
/// import in a sibling module is caught before the entry starts running.
/// The attribute half closes the gap the import scan leaves: a missing
/// *attribute* of a modelled module (`math.nextafter` before the VM had
/// it) is otherwise a silent-until-runtime `AttributeError` on a program
/// the compiled path runs fine.
fn unmodelled_references(path: &std::path::Path, entry: &std::path::Path) -> Option<Vec<String>> {
    let scope = vm_check_scope(path, entry);
    let mut files: Vec<PathBuf> = Vec::new();
    for p in scope {
        if p.is_dir() {
            files.extend(crate::commands::util::collect_ty_files(&p).unwrap_or_default());
        } else {
            files.push(p);
        }
    }
    // A bare file outside a project has only itself in scope, but the VM
    // still loads `.ty` modules sitting beside it. Include them here so
    // a local `from helper import …` can stay on the VM path.
    let siblings = match sibling_sources(entry, false) {
        Ok(siblings) => siblings,
        Err(error) => return Some(vec![error.to_string()]),
    };
    for sibling in siblings.modules {
        if !files.contains(&sibling) {
            files.push(sibling);
        }
    }
    // A sibling `.ty` is a module of this project, not an external import.
    let project_roots: std::collections::HashSet<String> = files
        .iter()
        .filter_map(|f| f.file_stem().and_then(|s| s.to_str()).map(str::to_owned))
        .collect();
    // An adjacent *package* is local too, but the VM will load every module
    // in it — so its files are scanned as well. They are added after
    // `project_roots` is computed, so a submodule's name does not start
    // standing in for a top-level import.
    for package in siblings.packages {
        for file in crate::commands::util::collect_ty_files(&package).unwrap_or_default() {
            if !files.contains(&file) {
                files.push(file);
            }
        }
    }
    let mut missing: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut exports = ModelledExports::default();
    // Builtin aliases any project module binds (`Alias = list`), so a class
    // over one imported from a sibling falls back too.
    // Re-exports chain (`Alias2 = Alias` over a third module's
    // `Alias = list`), so collect until nothing new appears.
    let mut modules = Vec::new();
    for file in &files {
        let Some((module, declares_model)) = parse_for_scan(file) else {
            // Let the build report the parse failure before user code runs.
            missing.insert(format!("<unparsed {}>", file.display()));
            continue;
        };
        if declares_model {
            missing.insert(MODEL_VALIDATION.to_owned());
        }
        modules.push(module);
    }
    let mut project_aliases: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    loop {
        let mut changed = false;
        for module in &modules {
            let found = tyc_vm::module_builtin_aliases(module, &project_aliases);
            changed |= tyc_vm::merge_builtin_aliases(&mut project_aliases, found);
        }
        if !changed {
            break;
        }
    }
    for module in modules {
        missing.extend(unmodelled_attribute_references(&module, &mut exports));
        if let Some(reason) = tyc_vm::module_subclassed_builtin(&module, &project_aliases) {
            missing.insert(reason);
        }
        if tyc_vm::module_has_eager_generator(&module) {
            missing.insert("a generator whose yield the VM cannot suspend".into());
        }
        // The VM reads and writes text files as UTF-8. So does CPython 3.15
        // everywhere, but 3.13 / 3.14 use the locale's encoding.
        if tyc_vm::module_opens_text_without_encoding(&module)
            && !tyc_vm::host_text_encoding_is_utf8()
        {
            missing.insert("open() without `encoding=` on a non-UTF-8 locale".into());
        }
        for root in tyc_resolve::collect_imported_roots(&module) {
            if root == "re" {
                missing.insert("re (Python regular-expression semantics)".into());
                continue;
            }
            if tyc_vm::models_module(&root) || project_roots.contains(&root) {
                continue;
            }
            // A directory next to the entry is a project package.
            if entry
                .parent()
                .is_some_and(|dir| dir.join(&root).join("__init__.ty").exists())
            {
                continue;
            }
            missing.insert(root);
        }
    }
    if missing.is_empty() {
        None
    } else {
        Some(missing.into_iter().collect())
    }
}

#[derive(Default)]
struct Siblings {
    modules: std::collections::BTreeSet<PathBuf>,
    packages: std::collections::BTreeSet<PathBuf>,
}

/// Find local imports reachable from a standalone entry. The VM only
/// recognises .ty modules. Compiled scripts also need hand-written Python
/// modules, but should not inherit unrelated files on Python's search path.
fn sibling_sources(entry: &Path, include_python: bool) -> Result<Siblings> {
    let mut found = Siblings::default();
    let Some(dir) = entry.parent() else {
        return Ok(found);
    };
    let mut queue = vec![entry.to_owned()];
    let mut visited_roots = std::collections::BTreeSet::new();
    while let Some(file) = queue.pop() {
        let Some((mut module, _)) = parse_for_scan(&file) else {
            continue;
        };
        if file.parent() == Some(dir) {
            build::flatten_root_relative_imports(&mut module.body);
        }
        for root in tyc_resolve::collect_imported_roots(&module) {
            if !visited_roots.insert(root.clone()) {
                continue;
            }
            let package = dir.join(&root);
            if package.join("__init__.ty").is_file()
                || include_python && package.join("__init__.py").is_file()
            {
                queue.extend(crate::commands::util::collect_ty_files(&package)?);
                if include_python {
                    queue.extend(crate::commands::util::collect_py_files(&package)?);
                }
                found.packages.insert(package);
                continue;
            }
            let mut module = dir.join(format!("{root}.ty"));
            if include_python && !module.is_file() {
                module.set_extension("py");
            }
            if module != entry && module.is_file() && found.modules.insert(module.clone()) {
                queue.push(module);
            }
        }
    }
    Ok(found)
}

/// Parse once for preflight and retain the model declaration marker.
/// The expanded AST alone cannot distinguish a Typhon model from a class
/// inheriting a user-defined type that happens to be called BaseModel.
///
/// Runs the same expansion chain the VM's entry point does, so a file using
/// `?`, `|>` or `gather:` is read rather than silently skipped.
fn parse_for_scan(file: &std::path::Path) -> Option<(ruff_python_ast::ModModule, bool)> {
    let text = std::fs::read_to_string(file).ok()?;
    let expanded = tyc_syntax::preprocess::expand_all(&text);
    let prep = tyc_syntax::preprocess::preprocess(&expanded);
    let parsed = tyc_syntax::parse_module(&prep.python_source).ok()?;
    let declares_model = prep
        .stripped
        .iter()
        .any(|kw| matches!(kw.keyword, tyc_syntax::lexer::TyphonKeyword::Model));
    Some((parsed.into_syntax(), declares_model))
}

/// What each VM-modelled module exports, asked of the VM itself and cached
/// for one scan (instantiating a shim module is not free).
#[derive(Default)]
struct ModelledExports {
    probe: Option<tyc_vm::Interpreter>,
    cache: std::collections::HashMap<String, Option<std::collections::BTreeSet<String>>>,
}

impl ModelledExports {
    /// The names `module` (possibly dotted) exports under the VM, or `None`
    /// when the VM does not serve it as a module.
    fn names(&mut self, module: &str) -> Option<&std::collections::BTreeSet<String>> {
        if !self.cache.contains_key(module) {
            let probe = self.probe.get_or_insert_with(tyc_vm::Interpreter::new);
            let names = tyc_vm::modelled_module_exports(probe, module);
            self.cache.insert(module.to_owned(), names);
        }
        self.cache.get(module).and_then(|names| names.as_ref())
    }
}

/// `module.attr` reads in `module` whose target the VM does not export,
/// spelled `module.attr` (with the real module name, whatever the program
/// bound it to).
///
/// Deliberately conservative — a false positive only costs the VM's fast
/// path, but a program must never be sent down the compiled path for an
/// attribute that would have worked, and never kept in the VM for one that
/// would not:
///
/// * only a *bare name* receiver counts, and only one bound by `import mod`
///   / `import mod as alias` to a VM-modelled module. A name that anything
///   else binds anywhere in the file (a `from` import, a parameter, a
///   `let`, a `for` target, a `def`, an `except … as`, a match capture) is
///   left alone: it may not be the module where it is read.
/// * dotted reads walk down through submodules the VM also serves
///   (`os.path.join`), and stop at the first non-module (`datetime.datetime`
///   is a class the VM cannot enumerate this way).
/// * an attribute the program itself assigns or `setattr`s on the module is
///   the program's, not the VM's to export.
fn unmodelled_attribute_references(
    module: &ruff_python_ast::ModModule,
    exports: &mut ModelledExports,
) -> std::collections::BTreeSet<String> {
    use ruff_python_ast::visitor::Visitor;

    let mut scan = AttributeScan::default();
    for stmt in &module.body {
        scan.visit_stmt(stmt);
    }
    let mut missing = std::collections::BTreeSet::new();
    for (root, chain, read_at) in &scan.loads {
        if scan.shadowed.contains(root) {
            continue;
        }
        let Some(target) = scan.aliases.get(root) else {
            continue;
        };
        let mut module_name = target.clone();
        let mut owned = root.clone();
        for attr in chain {
            owned.push('.');
            owned.push_str(attr);
            // The program's own store exempts a read only when it comes
            // first in the file: `print(re.purge); re.purge = …` still
            // reads the VM's `re` before the program has defined anything.
            if scan
                .program_defined
                .get(&owned)
                .is_some_and(|defined_at| defined_at < read_at)
            {
                break;
            }
            let Some(names) = exports.names(&module_name) else {
                break;
            };
            if !names.contains(attr) {
                missing.insert(format!("{module_name}.{attr}"));
                break;
            }
            module_name.push('.');
            module_name.push_str(attr);
        }
    }
    // CPython builtins the VM lacks (`exec`, `memoryview`, `globals`), read
    // as a bare name the program does not bind itself.
    {
        let probe = exports.probe.get_or_insert_with(tyc_vm::Interpreter::new);
        for name in &scan.name_loads {
            if !scan.shadowed.contains(name) && tyc_vm::unmodelled_builtin(probe, name) {
                missing.insert(format!("builtin {name}"));
            }
        }
    }
    missing.extend(scan.unsupported_features.iter().cloned());
    // Unbound BaseModel is a Typhon prelude import. Qualified names
    // count only through a Pydantic import. A user-defined model_validate
    // method, or a local named BaseModel, is ordinary VM code.
    if (scan.name_loads.contains("BaseModel") && !scan.shadowed.contains("BaseModel"))
        || scan.loads.iter().any(|(root, attrs, _)| {
            scan.aliases
                .get(root)
                .is_some_and(|module| module == "pydantic")
                && attrs.iter().any(|name| name == "BaseModel")
        })
    {
        missing.insert(MODEL_VALIDATION.to_owned());
    }
    // `C.__del__ = f` / `setattr(C, "__del__", f)` installs a finaliser
    // after the class exists.
    if scan.stored_attributes.contains("__del__") {
        missing.insert("a `__del__` finaliser".to_owned());
    }
    if scan
        .metaclass_roots
        .iter()
        .any(|root| scan.program_bound.contains(root))
        || scan.metaclass_attrs.iter().any(|attr| {
            scan.stored_attributes.contains(attr) || scan.stored_attributes.contains("*")
        })
        || scan
            .metaclass_bare_names
            .iter()
            .any(|name| scan.abc_module_names.contains(name))
        // A dotted metaclass is trusted only through a name `import abc`
        // bound (`from abc import *` binds `ABCMeta`, not `abc`).
        || scan
            .metaclass_dotted_roots
            .iter()
            .any(|root| !scan.abc_module_names.contains(root))
        || (scan.star_imported && !scan.metaclass_bare_names.is_empty())
        // A bare `ABCMeta` has to have been imported from `abc` under that
        // name; otherwise CPython raises `NameError`.
        || scan
            .metaclass_bare_names
            .iter()
            .any(|name| name == "ABCMeta" && !scan.abc_meta_names.contains(name))
    {
        missing.insert("a custom metaclass".to_owned());
    }
    for attr in UNMODELLED_ATTRIBUTES {
        // Falling back is always safe, so no binding elsewhere in the
        // program exempts the attribute: the scan cannot tell which
        // receiver a same-named definition belongs to.
        if scan.attribute_names.contains(*attr) {
            missing.insert(format!(".{attr}"));
        }
    }
    // Keyword arguments the VM's builtin, module function or builtin-type
    // method would reject (or silently ignore) where CPython accepts them.
    for (callee, keywords) in &scan.keyword_calls {
        let (module, function): (Option<String>, &str) = match callee {
            KeywordCallee::Name(name) => {
                if let Some((module, member)) = scan.from_bound.get(name) {
                    (Some(module.clone()), member.as_str())
                } else if scan.shadowed.contains(name) {
                    continue;
                } else {
                    (None, name.as_str())
                }
            }
            KeywordCallee::Chain(root, chain) => {
                let last = chain.last().map(String::as_str).unwrap_or_default();
                let module = (!scan.shadowed.contains(root))
                    .then(|| scan.aliases.get(root))
                    .flatten()
                    .map(|target| {
                        let mut path = target.clone();
                        for attr in &chain[..chain.len() - 1] {
                            path.push('.');
                            path.push_str(attr);
                        }
                        path
                    })
                    .filter(|path| exports.names(path).is_some());
                match module {
                    Some(path) => (Some(path), last),
                    // A method call: a builtin-type method binds keywords to
                    // its CPython signature in the VM, and anything else
                    // binds them to its own parameters.
                    None => continue,
                }
            }
        };
        let probe = exports.probe.get_or_insert_with(tyc_vm::Interpreter::new);
        for kw in keywords {
            if tyc_vm::call_accepts_keyword(probe, module.as_deref(), function, kw) == Some(false) {
                let callee = match &module {
                    Some(m) => format!("{m}.{function}"),
                    None => function.to_owned(),
                };
                missing.insert(format!("{callee}({kw}=…)"));
            }
        }
    }
    // `from re import purge` would fail at the import itself: a member a
    // modelled module does not export is the same gap as `re.purge`, unless
    // it is a submodule the VM also serves (`from os import path`).
    for (module, member) in &scan.from_imports {
        let present = exports.names(module).map(|names| names.contains(member));
        match present {
            None | Some(true) => continue,
            Some(false) => {}
        }
        if exports.names(&format!("{module}.{member}")).is_some() {
            continue;
        }
        missing.insert(format!("{module}.{member}"));
    }
    // Task scheduling (see `ASYNC_SCHEDULING`). `go` and `gather:` arrive
    // here already expanded, to `typhon_runtime.tasks.spawn(…)` and an
    // `asyncio.TaskGroup` (or `asyncio.gather`).
    for (root, chain, _) in &scan.loads {
        if root == "typhon_runtime"
            && chain.len() == 2
            && chain[0] == "tasks"
            && chain[1] == "spawn"
        {
            missing.insert("go (CPython task scheduling)".into());
            continue;
        }
        let Some(first) = chain.first() else {
            continue;
        };
        if !scan.shadowed.contains(root)
            && scan.aliases.get(root).is_some_and(|m| m == "asyncio")
            && ASYNC_SCHEDULING.contains(&first.as_str())
        {
            missing.insert(format!("asyncio.{first} (CPython task scheduling)"));
        }
    }
    for (module, member) in &scan.from_imports {
        if module == "asyncio" && ASYNC_SCHEDULING.contains(&member.as_str()) {
            missing.insert(format!("asyncio.{member} (CPython task scheduling)"));
        }
    }
    missing
}

/// One file's import aliases, bare-name attribute chains, and everything
/// that disqualifies a name from being read as a module.
#[derive(Default)]
struct AttributeScan {
    /// Bound name → the module it names, for `import mod` / `import mod as
    /// alias` on VM-modelled modules.
    aliases: std::collections::HashMap<String, String>,
    /// Names bound by anything other than one consistent `import` — never
    /// trusted as module receivers.
    shadowed: std::collections::HashSet<String>,
    /// `(root name, attribute chain, byte offset)` for every `root.a.b`
    /// read.
    loads: Vec<(String, Vec<String>, usize)>,
    /// Dotted paths (`root.a`, `root.a.b`) the program assigns, deletes or
    /// `setattr`s itself, with the byte offset of the first such store.
    program_defined: std::collections::HashMap<String, usize>,
    /// `(module, member)` for every `from module import member` where the
    /// module is one the VM models.
    from_imports: Vec<(String, String)>,
    /// Bound name → `(module, member)` for those from-imports, so a keyword
    /// call through the bare name (`field(repr=False)`) is checked against
    /// the module function. A later rebinding is not tracked: a false match
    /// only sends the program to CPython, which is always safe.
    from_bound: std::collections::HashMap<String, (String, String)>,
    /// Every bare name read — checked against the CPython builtins the VM
    /// lacks.
    name_loads: std::collections::BTreeSet<String>,
    /// Every attribute name read or called, on any receiver.
    attribute_names: std::collections::BTreeSet<String>,
    /// Calls passing keyword arguments: the callee and the keyword names.
    keyword_calls: Vec<(KeywordCallee, Vec<String>)>,
    /// Features the VM cannot execute, including template strings,
    /// custom metaclasses and finalisers.
    unsupported_features: std::collections::BTreeSet<String>,
    /// Names bound to something other than the builtin `type`, the `abc`
    /// module or `abc.ABCMeta`: by `def`, `class`, assignment, or an import
    /// from anywhere else.
    program_bound: std::collections::HashSet<String>,
    /// The root name of each `metaclass=ABCMeta` / `metaclass=type`
    /// spelling (`abc` for `abc.ABCMeta`): modelled only while the program
    /// does not bind that name itself.
    metaclass_roots: Vec<String>,
    /// The attribute each dotted metaclass spelling selects (`ABCMeta` for
    /// `abc.ABCMeta`): modelled only while no attribute of that name is
    /// ever stored or deleted (`abc.ABCMeta = Custom`).
    metaclass_attrs: Vec<String>,
    /// Names bound to the `abc` module itself (`import abc as ABCMeta`).
    abc_module_names: std::collections::HashSet<String>,
    /// Each bare-name metaclass spelling (`metaclass=ABCMeta`): not the real
    /// class when that name is the `abc` module.
    metaclass_bare_names: Vec<String>,
    /// The root of each dotted metaclass spelling (`abc` for `abc.ABCMeta`).
    metaclass_dotted_roots: Vec<String>,
    /// Names `from abc import ABCMeta` (or `from abc import *`) bound to
    /// the real `ABCMeta`; a bare `metaclass=ABCMeta` must be one of them.
    abc_meta_names: std::collections::HashSet<String>,
    /// Whether a `from m import *` (other than from `abc`) could rebind a
    /// bare metaclass name.
    star_imported: bool,
    /// How many `def` / `class` bodies enclose the statement being visited.
    /// Only a module-level `import abc` / `from abc import ABCMeta` binds a
    /// name a module-level class header can see.
    scope_depth: usize,
    /// Every attribute name the program stores or deletes, directly or by
    /// `setattr` / `delattr` (`*` when the name is not a literal).
    stored_attributes: std::collections::HashSet<String>,
}

/// What a keyword-passing call calls, as far as the syntax tells.
enum KeywordCallee {
    /// `f(k=…)`.
    Name(String),
    /// `root.a.f(k=…)`: a module function when `root` names a module, else
    /// a method `f` of whatever `root.a` is (left to the VM, which binds a
    /// builtin-type method's keywords to its CPython signature).
    Chain(String, Vec<String>),
}

/// Attributes of builtin values the VM does not model, which a program
/// reaches only by name (`e.add_note(…)`, `e.__notes__`, an
/// `lru_cache` wrapper's `f.cache_info()`, an `re.Match`'s `m.lastindex`).
const UNMODELLED_ATTRIBUTES: &[&str] = &[
    // An instance's live `__dict__`: the VM has only the `vars()` snapshot.
    "__dict__",
    "add_note",
    "__notes__",
    "with_traceback",
    "__traceback__",
    "cache_info",
    "cache_clear",
    "cache_parameters",
    "lastindex",
    "lastgroup",
];

/// The last segment of a name or dotted attribute (`abc.ABCMeta` →
/// `ABCMeta`).
fn base_last_segment(expr: &ruff_python_ast::Expr) -> Option<&str> {
    match expr {
        ruff_python_ast::Expr::Name(n) => Some(n.id.as_str()),
        ruff_python_ast::Expr::Attribute(a) => Some(a.attr.as_str()),
        _ => None,
    }
}

/// Finds any binding of `__del__` in one class body — `def`, assignment,
/// loop or `with` target, import alias — without entering nested function
/// or class scopes.
#[derive(Default)]
struct DelBinding {
    found: bool,
}

impl<'a> ruff_python_ast::visitor::Visitor<'a> for DelBinding {
    fn visit_stmt(&mut self, stmt: &'a ruff_python_ast::Stmt) {
        use ruff_python_ast::Stmt;
        match stmt {
            // A nested `def` or `class` body is its own scope, but its
            // header (decorators, defaults, annotations, bases) runs here.
            Stmt::FunctionDef(f) => {
                self.found |= f.name.as_str() == "__del__";
                for d in &f.decorator_list {
                    self.visit_decorator(d);
                }
                if let Some(tp) = &f.type_params {
                    self.visit_type_params(tp);
                }
                self.visit_parameters(&f.parameters);
                if let Some(r) = &f.returns {
                    self.visit_annotation(r);
                }
            }
            Stmt::ClassDef(c) => {
                self.found |= c.name.as_str() == "__del__";
                for d in &c.decorator_list {
                    self.visit_decorator(d);
                }
                if let Some(args) = &c.arguments {
                    self.visit_arguments(args);
                }
            }
            Stmt::Import(imp) => {
                self.found |= imp
                    .names
                    .iter()
                    .any(|a| a.asname.as_ref().map_or(a.name.as_str(), |n| n.as_str()) == "__del__")
            }
            Stmt::ImportFrom(imp) => {
                self.found |= imp
                    .names
                    .iter()
                    .any(|a| a.asname.as_ref().map_or(a.name.as_str(), |n| n.as_str()) == "__del__")
            }
            _ => ruff_python_ast::visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a ruff_python_ast::Expr) {
        use ruff_python_ast::{Expr, ExprContext};
        match expr {
            Expr::Name(n) if matches!(n.ctx, ExprContext::Store) => {
                self.found |= n.id.as_str() == "__del__"
            }
            // A lambda body is its own scope; its defaults run here.
            Expr::Lambda(l) => {
                if let Some(params) = &l.parameters {
                    for p in params.iter_non_variadic_params() {
                        if let Some(d) = p.default() {
                            self.visit_expr(d);
                        }
                    }
                }
            }
            _ => ruff_python_ast::visitor::walk_expr(self, expr),
        }
    }

    fn visit_pattern(&mut self, pattern: &'a ruff_python_ast::Pattern) {
        use ruff_python_ast::Pattern;
        let captured = match pattern {
            Pattern::MatchAs(p) => p.name.as_ref(),
            Pattern::MatchStar(p) => p.name.as_ref(),
            Pattern::MatchMapping(p) => p.rest.as_ref(),
            _ => None,
        };
        self.found |= captured.is_some_and(|n| n.as_str() == "__del__");
        ruff_python_ast::visitor::walk_pattern(self, pattern);
    }
}

/// The leftmost name of a name or dotted attribute (`abc.ABCMeta` → `abc`).
fn expr_root_name(expr: &ruff_python_ast::Expr) -> Option<&str> {
    match expr {
        ruff_python_ast::Expr::Name(n) => Some(n.id.as_str()),
        ruff_python_ast::Expr::Attribute(a) => expr_root_name(&a.value),
        _ => None,
    }
}

/// `asyncio` members whose effect depends on CPython's event-loop
/// scheduling. The VM runs a coroutine to completion as soon as it is
/// created, so a program that creates tasks, waits on several, or bounds
/// an await in time interleaves (and times out) differently: a task body
/// printed before `create_task` returned, `wait_for` ignored its timeout.
const ASYNC_SCHEDULING: &[&str] = &[
    "Barrier",
    "BoundedSemaphore",
    "Condition",
    "Event",
    "LifoQueue",
    "Lock",
    "PriorityQueue",
    "Queue",
    "Runner",
    "Semaphore",
    "TaskGroup",
    "all_tasks",
    "as_completed",
    "create_task",
    "current_task",
    "ensure_future",
    "gather",
    "get_event_loop",
    "get_running_loop",
    "new_event_loop",
    "run_coroutine_threadsafe",
    "shield",
    "timeout",
    "timeout_at",
    "to_thread",
    "wait",
    "wait_for",
];

impl AttributeScan {
    fn define(&mut self, path: String, at: usize) {
        self.program_defined
            .entry(path)
            .and_modify(|first| *first = (*first).min(at))
            .or_insert(at);
    }

    fn bind_import(&mut self, bound: &str, module: &str) {
        match self.aliases.get(bound) {
            Some(existing) if existing != module => {
                self.shadowed.insert(bound.to_owned());
            }
            Some(_) => {}
            None => {
                if tyc_vm::models_module(module) {
                    self.aliases.insert(bound.to_owned(), module.to_owned());
                } else {
                    // An unmodelled module is the import scan's business; a
                    // project module's attributes are its own.
                    self.shadowed.insert(bound.to_owned());
                }
            }
        }
    }
}

/// `root.a.b` as `(root, [a, b])` when the receiver chain bottoms out in a
/// bare name; `None` for `f().x`, `xs[0].y` and the like.
fn attribute_chain(attr: &ruff_python_ast::ExprAttribute) -> Option<(String, Vec<String>)> {
    use ruff_python_ast::Expr;
    let mut chain = vec![attr.attr.as_str().to_owned()];
    let mut value = attr.value.as_ref();
    loop {
        match value {
            Expr::Attribute(inner) => {
                chain.push(inner.attr.as_str().to_owned());
                value = inner.value.as_ref();
            }
            Expr::Name(name) => {
                chain.reverse();
                return Some((name.id.as_str().to_owned(), chain));
            }
            _ => return None,
        }
    }
}

impl AttributeScan {
    /// A parameter, `except … as`, or pattern capture: shadows the name and
    /// rebinds it away from any builtin metaclass.
    fn bind_local(&mut self, name: String) {
        self.program_bound.insert(name.clone());
        self.shadowed.insert(name);
    }
}

impl<'a> ruff_python_ast::visitor::Visitor<'a> for AttributeScan {
    fn visit_stmt(&mut self, stmt: &'a ruff_python_ast::Stmt) {
        use ruff_python_ast::Stmt;
        match stmt {
            Stmt::Import(imp) => {
                for alias in &imp.names {
                    let module = alias.name.as_str();
                    match &alias.asname {
                        Some(asname) => {
                            if module != "abc" {
                                self.program_bound.insert(asname.as_str().to_owned());
                            } else if self.scope_depth == 0 {
                                self.abc_module_names.insert(asname.as_str().to_owned());
                            }
                            self.bind_import(asname.as_str(), module)
                        }
                        // `import a.b.c` binds `a`, to the package `a`.
                        None => {
                            let root = module.split('.').next().unwrap_or(module);
                            if root != "abc" {
                                self.program_bound.insert(root.to_owned());
                            } else if self.scope_depth == 0 {
                                self.abc_module_names.insert(root.to_owned());
                            }
                            self.bind_import(root, root);
                        }
                    }
                }
            }
            Stmt::ImportFrom(imp) => {
                if imp.level == 0
                    && imp
                        .module
                        .as_ref()
                        .is_some_and(|m| m.as_str() == "pydantic")
                    && imp
                        .names
                        .iter()
                        .any(|alias| matches!(alias.name.as_str(), "BaseModel" | "*"))
                {
                    self.unsupported_features
                        .insert(MODEL_VALIDATION.to_owned());
                }
                let modelled_source = match (&imp.module, imp.level) {
                    (Some(module), 0) if tyc_vm::models_module(module.as_str()) => {
                        Some(module.as_str().to_owned())
                    }
                    _ => None,
                };
                for alias in &imp.names {
                    let bound = alias
                        .asname
                        .as_ref()
                        .map(|a| a.as_str())
                        .unwrap_or(alias.name.as_str());
                    self.shadowed.insert(bound.to_owned());
                    let from_abc =
                        imp.level == 0 && imp.module.as_ref().is_some_and(|m| m.as_str() == "abc");
                    let is_abc_meta = from_abc && alias.name.as_str() == "ABCMeta";
                    // `from m import *` can bind any name, `ABCMeta` and
                    // `type` included.
                    if alias.name.as_str() == "*" && !from_abc {
                        self.star_imported = true;
                    }
                    let module_level = self.scope_depth == 0;
                    if is_abc_meta {
                        if module_level {
                            self.abc_meta_names.insert(bound.to_owned());
                        }
                    } else if from_abc && alias.name.as_str() == "*" {
                        if module_level {
                            self.abc_meta_names.insert("ABCMeta".to_owned());
                        }
                    } else {
                        self.program_bound.insert(bound.to_owned());
                    }
                    if let Some(module) = &modelled_source {
                        if alias.name.as_str() != "*" {
                            self.from_imports
                                .push((module.clone(), alias.name.as_str().to_owned()));
                            self.from_bound.insert(
                                bound.to_owned(),
                                (module.clone(), alias.name.as_str().to_owned()),
                            );
                        }
                    }
                }
            }
            Stmt::FunctionDef(f) => {
                self.shadowed.insert(f.name.as_str().to_owned());
                self.program_bound.insert(f.name.as_str().to_owned());
            }
            Stmt::ClassDef(c) => {
                self.shadowed.insert(c.name.as_str().to_owned());
                self.program_bound.insert(c.name.as_str().to_owned());
                // The VM honours only `ABCMeta` (and the default `type`); any
                // other metaclass's `__call__` / `__new__` is never consulted.
                // A program-defined class spelt `ABCMeta` is checked once
                // the whole module has been scanned.
                let mut custom_metaclass = false;
                for kw in c.keywords() {
                    // `**kwargs` in a class header can carry `metaclass=`.
                    if kw.arg.is_none() {
                        custom_metaclass = true;
                        continue;
                    }
                    if kw.arg.as_ref().is_none_or(|a| a.as_str() != "metaclass") {
                        continue;
                    }
                    if matches!(base_last_segment(&kw.value), Some("ABCMeta") | Some("type")) {
                        // Only a bare name or `module.ABCMeta` is trusted:
                        // `get_holder().ABCMeta` or `abc.ABC.ABCMeta` could
                        // be anything.
                        let exact = match &kw.value {
                            ruff_python_ast::Expr::Name(_) => true,
                            ruff_python_ast::Expr::Attribute(a) => {
                                matches!(a.value.as_ref(), ruff_python_ast::Expr::Name(_))
                            }
                            _ => false,
                        };
                        match expr_root_name(&kw.value).filter(|_| exact) {
                            Some(root) => self.metaclass_roots.push(root.to_owned()),
                            None => custom_metaclass = true,
                        }
                        match &kw.value {
                            ruff_python_ast::Expr::Attribute(a) => {
                                self.metaclass_attrs.push(a.attr.as_str().to_owned());
                                if let Some(root) = expr_root_name(&kw.value) {
                                    self.metaclass_dotted_roots.push(root.to_owned());
                                }
                            }
                            ruff_python_ast::Expr::Name(n) => {
                                self.metaclass_bare_names.push(n.id.as_str().to_owned())
                            }
                            _ => {}
                        }
                    } else {
                        custom_metaclass = true;
                    }
                }
                if custom_metaclass {
                    self.unsupported_features
                        .insert("a custom metaclass".to_owned());
                }
                // The VM never runs finalisers: any binding of `__del__` in
                // the class body counts.
                let mut del = DelBinding::default();
                for st in &c.body {
                    del.visit_stmt(st);
                }
                if del.found {
                    self.unsupported_features
                        .insert("a `__del__` finaliser".to_owned());
                }
            }
            Stmt::TypeAlias(t) => {
                if let ruff_python_ast::Expr::Name(n) = t.name.as_ref() {
                    self.shadowed.insert(n.id.as_str().to_owned());
                }
            }
            _ => {}
        }
        let nested = matches!(stmt, Stmt::FunctionDef(_) | Stmt::ClassDef(_));
        self.scope_depth += usize::from(nested);
        ruff_python_ast::visitor::walk_stmt(self, stmt);
        self.scope_depth -= usize::from(nested);
    }

    fn visit_expr(&mut self, expr: &'a ruff_python_ast::Expr) {
        use ruff_python_ast::{Expr, ExprContext};
        match expr {
            Expr::TString(_) => {
                self.unsupported_features
                    .insert(TEMPLATE_STRINGS.to_owned());
            }
            // A store or delete of the bare name rebinds it.
            Expr::Name(n) if !matches!(n.ctx, ExprContext::Load) => {
                self.shadowed.insert(n.id.as_str().to_owned());
                self.program_bound.insert(n.id.as_str().to_owned());
            }
            Expr::Attribute(a) => {
                self.attribute_names.insert(a.attr.as_str().to_owned());
                if let Some((root, chain)) = attribute_chain(a) {
                    let at = a.range.start().to_usize();
                    if matches!(a.ctx, ExprContext::Load) {
                        self.loads.push((root, chain, at));
                    } else {
                        self.stored_attributes.insert(a.attr.as_str().to_owned());
                        // `mod.x = …` / `del mod.x`: every prefix the store
                        // touches is the program's own.
                        let mut path = root;
                        for attr in &chain {
                            path.push('.');
                            path.push_str(attr);
                        }
                        self.define(path, at);
                    }
                    // The chain is names and attributes only: nothing left
                    // to walk.
                    return;
                }
            }
            Expr::Name(n) => {
                self.name_loads.insert(n.id.as_str().to_owned());
            }
            // `setattr(mod, "x", …)` / `delattr(mod, "x")` with a literal
            // name — the dynamic spelling of the store above.
            Expr::Call(call) => {
                let keywords: Vec<String> = call
                    .arguments
                    .keywords
                    .iter()
                    .filter_map(|k| k.arg.as_ref().map(|a| a.as_str().to_owned()))
                    .collect();
                // A `**mapping` splat names keywords the scan cannot see.
                let splat = call.arguments.keywords.iter().any(|k| k.arg.is_none());
                if !keywords.is_empty() && !splat {
                    let callee = match call.func.as_ref() {
                        Expr::Name(n) => Some(KeywordCallee::Name(n.id.as_str().to_owned())),
                        Expr::Attribute(a) => attribute_chain(a)
                            .map(|(root, chain)| KeywordCallee::Chain(root, chain)),
                        _ => None,
                    };
                    if let Some(callee) = callee {
                        self.keyword_calls.push((callee, keywords));
                    }
                }
                if let Expr::Name(func) = call.func.as_ref() {
                    if matches!(func.id.as_str(), "setattr" | "delattr") {
                        // A dynamic name could be any attribute: `*` stands
                        // for all of them.
                        match call.arguments.args.get(1) {
                            Some(Expr::StringLiteral(name)) => self
                                .stored_attributes
                                .insert(name.value.to_str().to_owned()),
                            _ => self.stored_attributes.insert("*".to_owned()),
                        };
                        if let [Expr::Name(target), Expr::StringLiteral(name), ..] =
                            call.arguments.args.as_ref()
                        {
                            self.define(
                                format!("{}.{}", target.id.as_str(), name.value.to_str()),
                                call.range.start().to_usize(),
                            );
                        }
                    }
                }
            }
            _ => {}
        }
        ruff_python_ast::visitor::walk_expr(self, expr);
    }

    fn visit_parameters(&mut self, parameters: &'a ruff_python_ast::Parameters) {
        for param in parameters.iter() {
            self.bind_local(param.name().as_str().to_owned());
        }
        ruff_python_ast::visitor::walk_parameters(self, parameters);
    }

    fn visit_except_handler(&mut self, handler: &'a ruff_python_ast::ExceptHandler) {
        let ruff_python_ast::ExceptHandler::ExceptHandler(h) = handler;
        if let Some(name) = &h.name {
            self.bind_local(name.as_str().to_owned());
        }
        ruff_python_ast::visitor::walk_except_handler(self, handler);
    }

    fn visit_pattern(&mut self, pattern: &'a ruff_python_ast::Pattern) {
        use ruff_python_ast::Pattern;
        match pattern {
            Pattern::MatchAs(p) => {
                if let Some(name) = &p.name {
                    self.bind_local(name.as_str().to_owned());
                }
            }
            Pattern::MatchStar(p) => {
                if let Some(name) = &p.name {
                    self.bind_local(name.as_str().to_owned());
                }
            }
            Pattern::MatchMapping(p) => {
                if let Some(rest) = &p.rest {
                    self.bind_local(rest.as_str().to_owned());
                }
            }
            _ => {}
        }
        ruff_python_ast::visitor::walk_pattern(self, pattern);
    }
}

/// Bundle a standalone entry and its reachable modules into a temporary
/// project without overwriting the entry or adding its parent to PYTHONPATH.
fn stage_script(entry: &Path) -> Result<(TempDir, HashMap<PathBuf, PathBuf>)> {
    let parent = entry
        .parent()
        .ok_or_else(|| miette!("missing script directory"))?;
    let scaffold = tempfile::Builder::new()
        .prefix("tyc-script-")
        .tempdir()
        .map_err(|e| miette!("cannot create temp scaffold: {e}"))?;
    let src = scaffold.path().join("src");
    std::fs::create_dir(&src).map_err(|e| miette!("cannot create temp scaffold src/: {e}"))?;
    let siblings = sibling_sources(entry, true)?;
    let mut files = siblings.modules;
    files.insert(entry.to_owned());
    for package in siblings.packages {
        for ext in ["ty", "py", "dty"] {
            files.extend(crate::commands::util::walk_files(&package, ext)?);
        }
    }
    let mut labels = HashMap::new();
    for file in files {
        let rel = file
            .strip_prefix(parent)
            .map_err(|e| miette!("cannot stage '{}': {e}", file.display()))?;
        let target = src.join(rel);
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| miette!("cannot create '{}': {e}", dir.display()))?;
        }
        std::fs::copy(&file, target)
            .map_err(|e| miette!("cannot stage '{}': {e}", file.display()))?;
        labels.insert(rel.to_owned(), file);
    }
    // A disposable build has no output to inspect after a traceback.
    std::fs::write(
        scaffold.path().join("typhon.toml"),
        "[project]\nname = \"script\"\nversion = \"0.0.0\"\nsrc = \"src\"\nout = \"build\"\n\n\
         [python]\ntarget = \"3.13\"\n\n[emit]\ntraceback-remap = true\n",
    )
    .map_err(|e| miette!("cannot write temp typhon.toml: {e}"))?;
    Ok((scaffold, labels))
}

/// Decide which path(s) the pre-run `tyc check` should cover.
///
/// The VM loads sibling modules from the project source root, so the
/// gating check must resolve the *same* module graph the VM will execute.
/// Checking the entry file in isolation made every `from sibling import …`
/// trip `tyc::unknown_module`, and the unresolved imports cascaded into
/// false errors that blocked execution (e.g. an exhaustive `match` over an
/// imported sealed union degrading to `tyc::missing_return`) — even when
/// `tyc check src/` was green.
///
/// When the entry lives inside the configured `[project] src` tree we check
/// that whole tree (matching `tyc check src/`). For a bare single-file
/// invocation with no surrounding project — or an entry outside the src
/// tree — we keep checking just the entry file.
/// The `[python] target` of the project `entry` belongs to, if any.
fn vm_python_target(entry: &std::path::Path) -> Option<(u8, u8)> {
    let dir = entry.canonicalize().ok()?.parent()?.to_path_buf();
    let (_, cfg) = TyphonConfig::load(&dir).ok().flatten()?;
    check::python_target_u8(&cfg.python.target)
}

fn vm_lazy_imports_all(entry: &std::path::Path) -> bool {
    entry
        .canonicalize()
        .ok()
        .and_then(|e| e.parent().map(|d| d.to_path_buf()))
        .and_then(|dir| TyphonConfig::load(&dir).ok().flatten())
        .is_some_and(|(_, cfg)| cfg.optimise.lazy_imports_all())
}

/// Environment for a CPython child that runs the built program: with
/// `[optimise] jit = true`, `PYTHON_JIT=1` turns on CPython's JIT, unless the
/// caller's environment already sets `PYTHON_JIT` either way. Shared with
/// `tyc profile`.
pub(crate) fn apply_runtime_env(cmd: &mut Command, project_root: &std::path::Path) {
    let jit = TyphonConfig::load(project_root)
        .ok()
        .flatten()
        .is_some_and(|(_, cfg)| cfg.optimise.jit);
    if jit && std::env::var_os("PYTHON_JIT").is_none() {
        cmd.env("PYTHON_JIT", "1");
    }
}

fn vm_check_scope(path: &std::path::Path, entry: &std::path::Path) -> Vec<PathBuf> {
    let probe = if path.is_dir() {
        path.canonicalize().ok()
    } else {
        path.canonicalize()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
    };
    if let Some(dir) = probe {
        if let Ok(Some((toml_path, cfg))) = TyphonConfig::load(&dir) {
            if let Some(root) = toml_path.parent() {
                let src = root.join(&cfg.project.src);
                // Only widen to the src tree when the entry is genuinely
                // inside it; otherwise the entry's own diagnostics would
                // be skipped entirely.
                if let (Ok(src_c), Ok(entry_c)) = (src.canonicalize(), entry.canonicalize()) {
                    if entry_c.starts_with(&src_c) {
                        return vec![src_c];
                    }
                }
            }
        }
    }
    vec![entry.to_path_buf()]
}

/// Resolve a Typhon entry point from a user-supplied path. If the path is a
/// file, use it directly. Otherwise treat it as a project directory and look
/// up `[project] src` in `typhon.toml` (defaulting to `src/`) to find
/// `main.ty`. `.dty` files are stubs, not runnable code, so we never pick one.
fn resolve_vm_entry(path: &std::path::Path) -> Result<PathBuf> {
    if path.is_file() {
        return Ok(path.to_path_buf());
    }
    // Consult typhon.toml to honour a custom `[project] src` directory.
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let src_dir = match TyphonConfig::load(&canonical) {
        Ok(Some((toml_path, cfg))) => {
            let project_root = toml_path
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| canonical.clone());
            project_root.join(&cfg.project.src)
        }
        _ => canonical.join("src"),
    };
    let candidates = [src_dir.join("main.ty"), path.join("main.ty")];
    for c in &candidates {
        if c.exists() {
            return Ok(c.clone());
        }
    }
    Err(miette!(
        "no Typhon entry point found under '{}': pass a .ty file directly, \
         or run inside a project whose [project] src directory contains main.ty",
        path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(clap::Parser, Debug)]
    struct WrapRun {
        #[command(flatten)]
        args: RunArgs,
    }

    #[test]
    fn vm_check_scope_widens_to_project_src_tree() {
        // A project-directory invocation must check the whole `src` tree so
        // sibling imports resolve (the bug: checking `main.ty` alone fired a
        // false `unknown_module` + knock-on errors that blocked `tyc run`).
        let project = tempfile::tempdir().unwrap();
        let src = project.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            project.path().join("typhon.toml"),
            "[project]\nname = \"u\"\nversion = \"0.1.0\"\nsrc = \"src\"\nout = \"build\"\n\
             [python]\ntarget = \"3.13\"\n",
        )
        .unwrap();
        std::fs::write(src.join("main.ty"), "def main() -> None:\n    pass\n").unwrap();
        let entry = src.join("main.ty");

        // Directory invocation → check the src tree.
        let scope = vm_check_scope(project.path(), &entry);
        assert_eq!(scope, vec![src.canonicalize().unwrap()]);

        // Passing the entry file (inside the project) widens too.
        let scope = vm_check_scope(&entry, &entry);
        assert_eq!(scope, vec![src.canonicalize().unwrap()]);
    }

    #[test]
    fn vm_check_scope_falls_back_to_entry_for_bare_file() {
        // A single `.ty` with no surrounding project must check just itself
        // (no regression from the old behaviour).
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("scratch.ty");
        std::fs::write(&entry, "let x: int = 1\n").unwrap();
        let scope = vm_check_scope(&entry, &entry);
        assert_eq!(scope, vec![entry.clone()]);
    }

    /// Write `source` as a lone `.ty` file and run the pre-run scan on it.
    fn scan_source(source: &str) -> Option<Vec<String>> {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("probe.ty");
        std::fs::write(&entry, source).unwrap();
        unmodelled_references(&entry, &entry)
    }

    #[test]
    fn model_preflight_distinguishes_user_names_from_pydantic() {
        for src in [
            "let BaseModel: int = 42\nprint(BaseModel)\n",
            "plain class Local:\n    def model_validate(self): return 42\nprint(Local().model_validate())\n",
            "print('model Person:')\n",
        ] {
            assert_eq!(scan_source(src), None, "{src}");
        }
        for src in [
            "model User:\n    name: str\n",
            "pub model User:\n    name: str\n",
            "class User(BaseModel):\n    name: str\n",
            "from pydantic import BaseModel as Base\nclass User(Base):\n    name: str\n",
            "import pydantic as pd\nclass User(pd.BaseModel):\n    name: str\n",
        ] {
            assert!(
                scan_source(src)
                    .unwrap_or_default()
                    .iter()
                    .any(|s| s == MODEL_VALIDATION),
                "{src}"
            );
        }
    }

    #[test]
    fn scan_routes_unmodelled_builtins_and_keywords() {
        let got = scan_source("exec(\"x = 1\")\nprint(memoryview(b\"a\"))\n").unwrap_or_default();
        assert!(got.contains(&"builtin exec".to_owned()), "{got:?}");
        assert!(got.contains(&"builtin memoryview".to_owned()), "{got:?}");
        // A name the program binds itself is its own.
        assert_eq!(
            scan_source("def exec(s: str) -> None:\n    pass\nexec(\"x\")\n"),
            None
        );
        let got =
            scan_source("import json\nprint(json.dumps({}, default=str))\n").unwrap_or_default();
        assert!(got.contains(&"json.dumps(default=…)".to_owned()), "{got:?}");
        // The same check through a from-imported bare name.
        let got = scan_source(
            "from dataclasses import dataclass, field\n@dataclass\nclass C:\n    n: int = field(default=0, repr=False)\nprint(C())\n",
        )
        .unwrap_or_default();
        assert_eq!(got, vec!["dataclasses.field(repr=…)".to_owned()]);
        assert_eq!(
            scan_source("from json import dumps as d\nprint(d({}, indent=2))\n"),
            None
        );
        let got = scan_source("e = ValueError(\"v\")\ne.add_note(\"n\")\n").unwrap_or_default();
        assert!(got.contains(&".add_note".to_owned()), "{got:?}");
        let got = scan_source(
            "from functools import lru_cache\n@lru_cache\ndef f(n: int) -> int:\n    return n\nf(1)\nprint(f.cache_info())\n",
        )
        .unwrap_or_default();
        assert!(got.contains(&".cache_info".to_owned()), "{got:?}");
        let got = scan_source("import re\nm = re.match(\"(a)\", \"a\")\nprint(m.lastindex)\n")
            .unwrap_or_default();
        assert!(got.contains(&".lastindex".to_owned()), "{got:?}");
        let got =
            scan_source("class P:\n    pass\np = P()\nprint(p.__dict__)\n").unwrap_or_default();
        assert!(got.contains(&".__dict__".to_owned()), "{got:?}");
        // `copy` is modelled, so importing it stays on the VM.
        assert_eq!(
            scan_source("import copy\nprint(copy.deepcopy([1]))\n"),
            None
        );
        // Keywords the VM binds stay on the VM.
        assert_eq!(
            scan_source("import json\nimport math\nprint(round(2.5, ndigits=0), int(\"ff\", base=16), math.prod([2], start=3), json.loads(\"{}\", object_hook=dict), \"a b\".split(maxsplit=1))\n"),
            None
        );
    }

    #[test]
    fn scan_routes_builtin_subclasses_to_cpython() {
        // The VM models `list` / `int` / `str` as values, not classes, so a
        // subclass of one runs on CPython.
        for base in [
            "list",
            "int",
            "str",
            "dict",
            "tuple",
            "float",
            "bytearray",
            "enumerate",
            "property",
            // CPython rejects these as bases.
            "bool",
            "range",
            "slice",
            // Python 3.15 builtins the VM shims.
            "frozendict",
        ] {
            let src = format!("plain class X({base}):\n    pass\nprint(X())\n");
            assert_eq!(
                scan_source(&src),
                Some(vec![format!("a subclass of the builtin {base}")]),
                "{src}"
            );
        }
        // A base computed at runtime may be a builtin, directly or
        // through a name.
        for src in [
            "def choose() -> type:\n    return list\nplain class L(choose()):\n    pass\nprint(L([1]))\n",
            "def choose() -> type:\n    return list\nBase = choose()\nplain class L(Base):\n    pass\nprint(L([1]))\n",
            "def choose() -> type:\n    return list\nBase = choose()\nAlias = Base\nplain class L(Alias):\n    pass\nprint(L([1]))\n",
            "def choose() -> type:\n    return list\nlet Base: type = choose()\nplain class L(Base):\n    pass\nprint(L([1]))\n",
            "bases: list[type] = [list]\nBase = bases[0]\nplain class L(Base):\n    pass\nprint(L([1]))\n",
            "bases: list[type] = [list]\nplain class L(bases[0]):\n    pass\nprint(L([1]))\n",
            "for Base in (list, dict):\n    plain class L(Base):\n        pass\n    print(L())\n",
            "First, Second = list, dict\nplain class L(First):\n    pass\nprint(L())\n",
            "def choose() -> type:\n    return list\nif (Base := choose()):\n    pass\nplain class L(Base):\n    pass\nprint(L([1]))\n",
            "bases: list[type] = [list]\nmatch bases:\n    case [Base]:\n        plain class L(Base):\n            pass\n        print(L([1]))\n",
            "plain class Holder:\n    def __init__(self, base: type) -> None:\n        self.base = base\nh = Holder(list)\nBase = h.base\nplain class L(Base):\n    pass\nprint(L([1]))\n",
            "plain class L(Base):\n    pass\nBase = list if True else dict\n",
            "plain class Holder:\n    def __init__(self, base: type) -> None:\n        self.base = base\nh = Holder(list)\nplain class L(h.base):\n    pass\nprint(L([1]))\n",
            "def make(cfg: object) -> None:\n    plain class L(cfg.base):\n        pass\n    print(L([1]))\n",
            "def make(bases: list[type]) -> None:\n    let Base = bases[0]\n    plain class L(Base):\n        pass\n    print(L([1]))\nmake([list])\n",
        ] {
            let found = scan_source(src).expect(src);
            assert!(found[0].contains("computed at runtime"), "{src}: {found:?}");
        }
        // An attribute of a module or a class is trusted.
        for src in [
            "import enum\nclass Colour(enum.Enum):\n    RED = 1\nprint(Colour.RED)\n",
            "plain class Outer:\n    plain class Inner:\n        pass\nplain class L(Outer.Inner):\n    pass\nprint(L())\n",
            "import collections.abc\nplain class L(collections.abc.Iterable):\n    pass\nprint(L)\n",
            "import enum\nE = enum.Enum\nclass Colour(E):\n    RED = 1\nprint(Colour.RED)\n",
            "plain class Parent:\n    pass\nAlias = Parent\nplain class L(Alias):\n    pass\nprint(L())\n",
        ] {
            assert_eq!(scan_source(src), None, "{src}");
        }
        // Nested classes are found too.
        let nested =
            "def f() -> None:\n    plain class L(list):\n        pass\n    print(L())\nf()\n";
        assert!(scan_source(nested).is_some());
        // A value-mixin enum and an exception subclass are modelled.
        let mixin =
            "from enum import Enum\nclass Colour(str, Enum):\n    RED = \"r\"\nprint(Colour.RED)\n";
        assert_eq!(scan_source(mixin), None);
        let exc = "plain class E(ValueError):\n    pass\nprint(E())\n";
        assert_eq!(scan_source(exc), None);
        let typhon_enum = "enum Colour(str):\n    RED = \"r\"\nprint(Colour.RED)\n";
        assert_eq!(scan_source(typhon_enum), None);
        let enum_module =
            "import enum as e\nclass Level(int, e.IntEnum):\n    LOW = 1\nprint(Level.LOW)\n";
        assert_eq!(scan_source(enum_module), None);
        let enum_base = "from enum import Enum\nclass Base(Enum):\n    pass\nclass Colour(str, Base):\n    RED = \"r\"\nprint(Colour.RED)\n";
        assert_eq!(scan_source(enum_base), None);
        // Only a real enum base exempts the class: a class merely named
        // like one does not.
        let not_enum = "plain class FakeEnum:\n    pass\nplain class L(list, FakeEnum):\n    pass\nprint(L())\n";
        assert!(scan_source(not_enum).is_some());
        // A parameterised base is its origin.
        let generic = "plain class L(list[int]):\n    pass\nprint(L([1]))\n";
        assert_eq!(
            scan_source(generic),
            Some(vec!["a subclass of the builtin list".to_owned()])
        );
        // `builtins.list`, and through an alias of the module.
        for src in [
            "import builtins\nplain class L(builtins.list):\n    pass\nprint(L())\n",
            "import builtins as b\nplain class L(b.list):\n    pass\nprint(L())\n",
            "plain class S(super):\n    pass\nprint(S)\n",
        ] {
            assert!(scan_source(src).is_some(), "{src}");
        }
        // An alias of a builtin is the builtin.
        let alias = "Alias = list\nplain class L(Alias):\n    pass\nprint(L())\n";
        assert_eq!(
            scan_source(alias),
            Some(vec!["a subclass of the builtin list".to_owned()])
        );
        let annotated = "Alias: type = list\nplain class L(Alias):\n    pass\nprint(L())\n";
        assert!(scan_source(annotated).is_some());
        let generic_alias = "Alias = list[int]\nplain class L(Alias):\n    pass\nprint(L())\n";
        assert!(scan_source(generic_alias).is_some());
        // A builtin alias holds in any scope and through a branch that may
        // not rebind it; a conditional enum import exempts nothing.
        for src in [
            "def f() -> None:\n    let Alias = list\n    plain class L(Alias):\n        pass\n    print(L())\nf()\n",
            "mut Alias: object = list\nif False:\n    Alias = object\nplain class L(Alias):\n    pass\nprint(L())\n",
            "import sys\nif sys.argv:\n    from enum import Enum\nplain class L(list, Enum):\n    pass\nprint(L())\n",
        ] {
            assert!(scan_source(src).is_some(), "{src}");
        }
        let imported = "from builtins import dict as D\nplain class M(D):\n    pass\nprint(M())\n";
        assert!(scan_source(imported).is_some());
        // An enum mixin the VM does not model still falls back.
        let list_enum = "from enum import Enum\nclass E(list, Enum):\n    A = [1]\nprint(E.A)\n";
        assert_eq!(
            scan_source(list_enum),
            Some(vec!["a subclass of the builtin list".to_owned()])
        );
        // Only a module-scope binding names an enum base, and a later
        // rebinding drops it.
        for src in [
            "def f() -> None:\n    from enum import Enum\nplain class Enum:\n    pass\nplain class L(list, Enum):\n    pass\nprint(L())\n",
            "from enum import Enum\nplain class Enum:\n    pass\nplain class L(list, Enum):\n    pass\nprint(L())\n",
            "from enum import Enum\nEnum = object\nplain class L(list, Enum):\n    pass\nprint(L())\n",
        ] {
            assert!(scan_source(src).is_some(), "{src}");
        }
        // A class factory's base may be handed a builtin.
        let factory = "def make(Base: type) -> type:\n    plain class L(Base):\n        pass\n    return L\nprint(make(list))\n";
        assert_eq!(
            scan_source(factory),
            Some(vec!["a class whose base is the parameter Base".to_owned()])
        );
        let local_alias = "def make(Base: type) -> type:\n    let Alias = Base\n    plain class L(Alias):\n        pass\n    return L\nprint(make(list))\n";
        assert!(scan_source(local_alias).is_some());
        // `defaultdict` is a native constructor too, and `functools`'
        // classes natives, however they are spelt.
        for (src, base) in [
            ("from collections import defaultdict\nplain class D(defaultdict):\n    pass\nprint(D(list))\n", "defaultdict"),
            ("import collections\nplain class D(collections.defaultdict):\n    pass\nprint(D(list))\n", "defaultdict"),
            ("from functools import partial\nplain class P(partial):\n    pass\n", "partial"),
            ("from functools import partial as Part\nplain class P(Part):\n    pass\n", "partial"),
            ("import functools\nplain class P(functools.partial):\n    pass\n", "partial"),
            ("import functools as ft\nplain class C(ft.cached_property):\n    pass\n", "cached_property"),
            ("from functools import cached_property\nplain class C(cached_property):\n    pass\n", "cached_property"),
            ("from enum import auto\nplain class X(auto):\n    pass\n", "auto"),
            ("import enum\nplain class X(enum.auto):\n    pass\n", "auto"),
            ("from typing import NewType\nplain class N(NewType):\n    pass\n", "NewType"),
            ("import typing as t\nplain class N(t.NewType):\n    pass\n", "NewType"),
            // Shim classes whose subclasses take CPython's dataclass methods.
            ("from collections import Counter\nclass C(Counter):\n    pass\nprint(C())\n", "Counter"),
            ("import collections\nclass D(collections.deque):\n    pass\nprint(D())\n", "deque"),
            ("import datetime\nclass Day(datetime.date):\n    pass\n", "date"),
            ("from datetime import tzinfo\nplain class Tz(tzinfo):\n    pass\n", "tzinfo"),
            ("from io import StringIO\nclass Buf(StringIO):\n    pass\n", "StringIO"),
            ("from collections import *\nclass C(Counter):\n    pass\n", "Counter"),
        ] {
            assert_eq!(
                scan_source(src),
                Some(vec![format!("a subclass of the builtin {base}")]),
                "{src}"
            );
        }
        // Another `functools` name is a plain function, not a base.
        assert_eq!(
            scan_source("import functools\nplain class W(functools.total_ordering):\n    pass\n"),
            None
        );
        // An alias a sibling module exports, imported or reached through it.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("helper.ty"), "Alias = list\n").unwrap();
        std::fs::write(
            dir.path().join("middle.ty"),
            "from helper import Alias\nAlias2 = Alias\n",
        )
        .unwrap();
        let entry = dir.path().join("main.ty");
        std::fs::write(
            &entry,
            "from middle import Alias2\nplain class L(Alias2):\n    pass\nprint(L())\n",
        )
        .unwrap();
        assert!(
            unmodelled_references(&entry, &entry).is_some(),
            "alias chain"
        );
        for main in [
            "from helper import Alias\nplain class L(Alias):\n    pass\nprint(L())\n",
            "import helper\nplain class L(helper.Alias):\n    pass\nprint(L())\n",
            "from helper import Alias\nAlias2 = Alias\nplain class L(Alias2):\n    pass\nprint(L())\n",
            "from helper import Alias as Alias2\nplain class L(Alias2):\n    pass\nprint(L())\n",
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("helper.ty"), "Alias = list\n").unwrap();
            let entry = dir.path().join("main.ty");
            std::fs::write(&entry, main).unwrap();
            assert!(
                unmodelled_references(&entry, &entry)
                    .unwrap_or_default()
                    .contains(&"a subclass of the builtin list".to_owned()),
                "{main}"
            );
        }
        // A sibling's computed alias, reached through the module.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("helper.ty"),
            "Alias = list if True else dict\n",
        )
        .unwrap();
        for main in [
            "import helper\nplain class L(helper.Alias):\n    pass\nprint(L([1]))\n",
            "from helper import Alias\nplain class L(Alias):\n    pass\nprint(L([1]))\n",
        ] {
            let entry = dir.path().join("main.ty");
            std::fs::write(&entry, main).unwrap();
            assert!(
                unmodelled_references(&entry, &entry)
                    .unwrap_or_default()
                    .iter()
                    .any(|r| r.contains("computed at runtime")),
                "{main}"
            );
        }
        // A decorator may replace the class; the standard ones keep it.
        assert!(scan_source(
            "def make_list(c: type) -> type:\n    return list\n@make_list\nplain class Holder:\n    pass\nplain class L(Holder):\n    pass\nprint(L())\n"
        )
        .unwrap_or_default()
        .iter()
        .any(|r| r.contains("computed at runtime")));
        assert_eq!(
            scan_source("from dataclasses import dataclass\n@dataclass(frozen=True)\nplain class Base:\n    x: int = 0\nplain class L(Base):\n    pass\nprint(L())\n"),
            None
        );
        // A nested class below a class is trusted.
        assert_eq!(
            scan_source("plain class Outer:\n    plain class Mid:\n        plain class Inner:\n            pass\nplain class L(Outer.Mid.Inner):\n    pass\nprint(L())\n"),
            None
        );
        // An attribute of a namespace the module mutates is a runtime value.
        for src in [
            "plain class Holder:\n    Base: type = object\nHolder.Base = list\nplain class L(Holder.Base):\n    pass\nprint(L([1]))\n",
            "plain class Holder:\n    Base: type = object\nsetattr(Holder, \"Base\", list)\nplain class L(Holder.Base):\n    pass\nprint(L([1]))\n",
            "plain class Holder:\n    Base: type = object\nHolder.Base = list\nAlias = Holder.Base\nplain class L(Alias):\n    pass\nprint(L([1]))\n",
            // A data attribute below a class, set up at runtime.
            "plain class Box:\n    def __init__(self) -> None:\n        self.Base = list\nplain class Holder:\n    box: Box = Box()\nplain class L(Holder.box.Base):\n    pass\nprint(L([1]))\n",
            // A class attribute computed at runtime.
            "def choose() -> type:\n    return list\nplain class Holder:\n    Base: type = choose()\nplain class L(Holder.Base):\n    pass\nprint(L([1]))\n",
            "def choose() -> type:\n    return list\nplain class Holder:\n    Base: type = choose()\nAlias = Holder.Base\nplain class L(Alias):\n    pass\nprint(L([1]))\n",
            // Through an alias of the class.
            "plain class Holder:\n    Base: type = object\nAlias = Holder\nAlias.Base = list\nplain class L(Holder.Base):\n    pass\nprint(L([1]))\n",
            // A data attribute below a class (the `Base: type = list` alias
            // alone already falls back; this checks the chain too).
            "plain class Box:\n    Base: type = list\nplain class Holder:\n    box: Box = Box()\nplain class L(Holder.box.Base):\n    pass\nprint(L([1]))\n",
            "plain class Box:\n    Base: type = list\nplain class Holder:\n    box: Box = Box()\nAlias = Holder.box.Base\nplain class L(Alias):\n    pass\nprint(L([1]))\n",
        ] {
            assert!(scan_source(src).is_some(), "{src}");
        }
        // A sibling's name bound in a definition header (which runs at
        // module scope) or through `global` is exported too.
        for helper in [
            "def f(x: object = (Alias := list)) -> None:\n    pass\n",
            "def g() -> None:\n    global Alias\n    Alias = list if True else dict\n\ng()\n",
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("helper.ty"), helper).unwrap();
            let entry = dir.path().join("main.ty");
            std::fs::write(
                &entry,
                "from helper import Alias\nplain class L(Alias):\n    pass\nprint(L([1]))\n",
            )
            .unwrap();
            assert!(
                unmodelled_references(&entry, &entry)
                    .unwrap_or_default()
                    .iter()
                    .any(|r| r.contains("computed at runtime")),
                "{helper}"
            );
        }
        // A project module's data below its namespace is a runtime value.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("helper.ty"),
            "plain class Box:\n    def __init__(self, base: type) -> None:\n        self.Base = base\n\nbox = Box(list)\n",
        )
        .unwrap();
        for main in [
            "import helper\nplain class L(helper.box.Base):\n    pass\nprint(L([1]))\n",
            "import helper as h\nAlias = h.box.Base\nplain class L(Alias):\n    pass\nprint(L([1]))\n",
            "from helper import box\nplain class L(box.Base):\n    pass\nprint(L([1]))\n",
        ] {
            let entry = dir.path().join("main.ty");
            std::fs::write(&entry, main).unwrap();
            assert!(
                unmodelled_references(&entry, &entry)
                    .unwrap_or_default()
                    .iter()
                    .any(|r| r.contains("computed at runtime")),
                "{main}"
            );
        }
        // Two modules exporting one name for different builtins: the scan
        // keeps the one that is not an enum mixin.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.ty"), "Alias = list\n").unwrap();
        std::fs::write(dir.path().join("z.ty"), "Alias = str\n").unwrap();
        let entry = dir.path().join("main.ty");
        std::fs::write(
            &entry,
            "from a import Alias\nimport z\nfrom enum import Enum\nclass E(Alias, Enum):\n    A = 1\nprint(E.A)\n",
        )
        .unwrap();
        assert!(
            unmodelled_references(&entry, &entry)
                .unwrap_or_default()
                .contains(&"a subclass of the builtin list".to_owned()),
            "conflicting exports"
        );
        // An alias of an enum base is one.
        let enum_alias =
            "from enum import Enum\nE = Enum\nclass C(str, E):\n    A = \"a\"\nprint(C.A)\n";
        assert_eq!(scan_source(enum_alias), None);
    }

    #[test]
    fn scan_routes_eager_generators_to_cpython() {
        // Two yields in one expression: the VM would run the body eagerly.
        let eager =
            "def g() -> object:\n    print(\"start\")\n    yield (yield 1)\nprint(list(g()))\n";
        assert_eq!(
            scan_source(eager),
            Some(vec![
                "a generator whose yield the VM cannot suspend".to_owned()
            ])
        );
        // The same check reaches methods and nested functions.
        let method = "plain class C:\n    def g(self) -> object:\n        def inner() -> object:\n            yield (yield 1)\n        return inner()\nprint(C())\n";
        assert!(scan_source(method).is_some());
        // A lambda is its own generator scope.
        let lam = "let g = lambda: (yield (yield 1))\nprint(list(g()))\n";
        assert!(scan_source(lam).is_some());
        // A yield in any statement's expression makes the function a
        // generator, wherever it sits (an `assert` test, an `elif` test, a
        // nested `def`'s default).
        for body in [
            "    assert (yield 1)",
            "    if False:\n        pass\n    elif (yield 1):\n        pass",
            "    def inner(x: object = (yield 1)) -> None:\n        pass",
            "    def inner(x: (yield 1)) -> None:\n        pass",
            "    def inner() -> (yield 1):\n        pass",
        ] {
            let src = format!("def g() -> object:\n{body}\nprint(list(g()))\n");
            assert!(scan_source(&src).is_some(), "{src}");
        }
        // A lambda default runs before the yield in the same expression.
        let lambda_default = "def side() -> int:\n    return 1\ndef g() -> object:\n    show = ((lambda y=side(): y), (yield 1))\nprint(list(g()))\n";
        assert!(scan_source(lambda_default).is_some());
        // An ordinary generator runs lazily and stays on the VM.
        let lazy = "def g() -> object:\n    mut n = 0\n    while True:\n        yield n\n        n += 1\nprint(next(g()))\n";
        assert_eq!(scan_source(lazy), None);
    }

    #[test]
    fn scan_routes_metaclasses_finalisers_and_tracebacks() {
        let meta =
            "plain class M(type):\n    pass\nplain class W(metaclass=M):\n    pass\nprint(W())\n";
        assert_eq!(
            scan_source(meta),
            Some(vec![
                "a custom metaclass".to_owned(),
                "a subclass of the builtin type".to_owned()
            ])
        );
        // `ABCMeta` is modelled.
        let abc = "import abc\nplain class A(metaclass=abc.ABCMeta):\n    pass\nprint(A)\n";
        assert_eq!(scan_source(abc), None);
        let from_abc =
            "from abc import ABCMeta\nplain class A(metaclass=ABCMeta):\n    pass\nprint(A)\n";
        assert_eq!(scan_source(from_abc), None);
        let star_abc = "from abc import *\nplain class A(metaclass=ABCMeta):\n    pass\nprint(A)\n";
        assert_eq!(scan_source(star_abc), None);
        // An import inside a function binds nothing a module-level header
        // can see.
        let nested_import = "def hidden() -> None:\n    from abc import ABCMeta\nplain class W(metaclass=ABCMeta):\n    pass\nprint(W())\n";
        assert!(scan_source(nested_import)
            .unwrap_or_default()
            .contains(&"a custom metaclass".to_owned()));
        // A bare `ABCMeta` nothing bound is CPython's `NameError`.
        for unbound in [
            "import abc\nplain class W(metaclass=ABCMeta):\n    pass\nprint(W())\n",
            "from abc import ABCMeta as AM\nplain class W(metaclass=ABCMeta):\n    pass\nprint(W())\n",
        ] {
            assert!(scan_source(unbound)
                .unwrap_or_default()
                .contains(&"a custom metaclass".to_owned()));
        }
        // A program's own class spelt `ABCMeta` is not, nor one imported
        // from elsewhere.
        let foreign =
            "from custom import ABCMeta\nplain class W(metaclass=ABCMeta):\n    pass\nprint(W())\n";
        assert!(scan_source(foreign)
            .unwrap_or_default()
            .contains(&"a custom metaclass".to_owned()));
        let aliased =
            "import custom as abc\nplain class W(metaclass=abc.ABCMeta):\n    pass\nprint(W())\n";
        assert!(scan_source(aliased)
            .unwrap_or_default()
            .contains(&"a custom metaclass".to_owned()));
        let param = "def make(ABCMeta: object) -> object:\n    plain class W(metaclass=ABCMeta):\n        pass\n    return W\nprint(make(type))\n";
        assert_eq!(
            scan_source(param),
            Some(vec!["a custom metaclass".to_owned()])
        );
        let own = "plain class ABCMeta(type):\n    pass\nplain class W(metaclass=ABCMeta):\n    pass\nprint(W())\n";
        assert_eq!(
            scan_source(own),
            Some(vec![
                "a custom metaclass".to_owned(),
                "a subclass of the builtin type".to_owned()
            ])
        );
        let patched = "import abc\nplain class Custom(type):\n    pass\nabc.ABCMeta = Custom\nplain class W(metaclass=abc.ABCMeta):\n    pass\nprint(W())\n";
        assert!(scan_source(patched)
            .unwrap_or_default()
            .contains(&"a custom metaclass".to_owned()));
        for set in [
            "setattr(abc, \"ABCMeta\", Custom)",
            "setattr(abc, \"ABC\" + \"Meta\", Custom)",
        ] {
            let src = format!("import abc\nplain class Custom(type):\n    pass\n{set}\nplain class W(metaclass=abc.ABCMeta):\n    pass\nprint(W())\n");
            assert!(scan_source(&src)
                .unwrap_or_default()
                .contains(&"a custom metaclass".to_owned()));
        }
        let deep = "import abc\nplain class W(metaclass=abc.ABC.ABCMeta):\n    pass\nprint(W())\n";
        assert!(scan_source(deep)
            .unwrap_or_default()
            .contains(&"a custom metaclass".to_owned()));
        let module_alias =
            "import abc as ABCMeta\nplain class W(metaclass=ABCMeta):\n    pass\nprint(W())\n";
        assert!(scan_source(module_alias)
            .unwrap_or_default()
            .contains(&"a custom metaclass".to_owned()));
        // `from abc import *` binds `ABCMeta`, not the module name `abc`.
        let unbound_root =
            "from abc import *\nplain class W(metaclass=abc.ABCMeta):\n    pass\nprint(W)\n";
        assert!(scan_source(unbound_root)
            .unwrap_or_default()
            .contains(&"a custom metaclass".to_owned()));
        // A star import could bind `ABCMeta` to anything; `abc`'s own is real.
        let star = "from helper import *\nfrom abc import ABCMeta\nplain class W(metaclass=ABCMeta):\n    pass\nprint(W())\n";
        assert!(scan_source(star)
            .unwrap_or_default()
            .contains(&"a custom metaclass".to_owned()));
        let abc_star = "from abc import *\nplain class W(metaclass=ABCMeta):\n    pass\nprint(W)\n";
        assert!(!scan_source(abc_star)
            .unwrap_or_default()
            .contains(&"a custom metaclass".to_owned()));
        // `ABCMeta` imported under the module's name is not `abc.ABCMeta`.
        let meta_alias = "from abc import ABCMeta as abc\nplain class W(metaclass=abc.ABCMeta):\n    pass\nprint(W())\n";
        assert!(scan_source(meta_alias)
            .unwrap_or_default()
            .contains(&"a custom metaclass".to_owned()));
        let computed = "import abc\ndef holder() -> object:\n    return abc\nplain class W(metaclass=holder().ABCMeta):\n    pass\nprint(W())\n";
        assert!(scan_source(computed)
            .unwrap_or_default()
            .contains(&"a custom metaclass".to_owned()));
        let header = "def cleanup(self: object) -> None:\n    print(\"bye\")\nplain class D:\n    def f(self, x: object = (__del__ := cleanup)) -> None:\n        pass\nprint(D())\n";
        assert!(scan_source(header)
            .unwrap_or_default()
            .contains(&"a `__del__` finaliser".to_owned()));
        for installed in [
            "def cleanup(self: object) -> None:\n    print(\"bye\")\nplain class C:\n    pass\nsetattr(C, \"__del__\", cleanup)\nprint(C())\n",
            "def cleanup(self: object) -> None:\n    print(\"bye\")\nplain class C:\n    pass\nC.__del__ = cleanup\nprint(C())\n",
        ] {
            assert!(scan_source(installed)
                .unwrap_or_default()
                .contains(&"a `__del__` finaliser".to_owned()));
        }
        let lambda_default = "def cleanup(self: object) -> None:\n    print(\"bye\")\nplain class D:\n    f = lambda x=(__del__ := cleanup): None\nprint(D())\n";
        assert!(scan_source(lambda_default)
            .unwrap_or_default()
            .contains(&"a `__del__` finaliser".to_owned()));
        let captured =
            "plain class D:\n    match 1:\n        case __del__:\n            pass\nprint(D())\n";
        assert!(scan_source(captured)
            .unwrap_or_default()
            .contains(&"a `__del__` finaliser".to_owned()));
        let fin =
            "plain class D:\n    def __del__(self) -> None:\n        print(\"bye\")\nprint(D())\n";
        assert_eq!(
            scan_source(fin),
            Some(vec!["a `__del__` finaliser".to_owned()])
        );
        let looped = "def bye(self: object) -> None:\n    print(\"bye\")\nplain class G:\n    for __del__ in [bye]:\n        pass\nprint(G())\n";
        assert_eq!(
            scan_source(looped),
            Some(vec!["a `__del__` finaliser".to_owned()])
        );
        let imported = "plain class H:\n    from os import getcwd as __del__\nprint(H())\n";
        assert!(scan_source(imported)
            .unwrap_or_default()
            .contains(&"a `__del__` finaliser".to_owned()));
        let unpacked = "plain class M(type):\n    pass\nlet opts = {\"metaclass\": M}\nplain class W(**opts):\n    pass\nprint(W())\n";
        assert!(scan_source(unpacked)
            .unwrap_or_default()
            .contains(&"a custom metaclass".to_owned()));
        let destructured = "def bye(self: object) -> None:\n    print(\"bye\")\nplain class F:\n    __del__, marker = (bye, 1)\nprint(F())\n";
        assert_eq!(
            scan_source(destructured),
            Some(vec!["a `__del__` finaliser".to_owned()])
        );
        let assigned = "def bye(self: object) -> None:\n    print(\"bye\")\nplain class E:\n    __del__ = bye\nprint(E())\n";
        assert_eq!(
            scan_source(assigned),
            Some(vec!["a `__del__` finaliser".to_owned()])
        );
        let tb = "try:\n    raise ValueError(\"x\")\nexcept ValueError as e:\n    print(e.__traceback__)\n";
        assert_eq!(scan_source(tb), Some(vec![".__traceback__".to_owned()]));
        // A bare name does not hide the attribute.
        let bare = "let __traceback__ = 1\ntry:\n    raise ValueError(\"x\")\nexcept ValueError as e:\n    print(e.__traceback__, __traceback__)\n";
        assert_eq!(scan_source(bare), Some(vec![".__traceback__".to_owned()]));
    }

    #[test]
    fn scan_routes_task_scheduling_to_cpython() {
        let task = "import asyncio\nasync def w() -> None:\n    await asyncio.sleep(0)\nasync def main() -> None:\n    let t = asyncio.create_task(w())\n    print(\"created\")\n    await t\nasyncio.run(main())\n";
        let got = scan_source(task).unwrap_or_default();
        assert!(
            got.contains(&"asyncio.create_task (CPython task scheduling)".to_owned()),
            "{got:?}"
        );
        let from = "from asyncio import wait_for\nimport asyncio\nasync def w() -> int:\n    await asyncio.sleep(0)\n    return 1\nasync def main() -> None:\n    print(await wait_for(w(), 0.5))\nasyncio.run(main())\n";
        let got = scan_source(from).unwrap_or_default();
        assert!(
            got.contains(&"asyncio.wait_for (CPython task scheduling)".to_owned()),
            "{got:?}"
        );
        let go = "import asyncio\nasync def w() -> None:\n    await asyncio.sleep(0)\nasync def main() -> None:\n    go w()\n    await asyncio.sleep(0)\nasyncio.run(main())\n";
        let got = scan_source(go).unwrap_or_default();
        assert!(
            got.contains(&"go (CPython task scheduling)".to_owned()),
            "{got:?}"
        );
        let gather = "import asyncio\nasync def w(n: int) -> int:\n    await asyncio.sleep(0)\n    return n\nasync def main() -> None:\n    gather:\n        a = w(1)\n        b = w(2)\n    print(a, b)\nasyncio.run(main())\n";
        let got = scan_source(gather).unwrap_or_default();
        assert!(
            got.contains(&"asyncio.TaskGroup (CPython task scheduling)".to_owned()),
            "{got:?}"
        );
        // Plain sequential awaits schedule nothing: they stay on the VM.
        let sequential = "import asyncio\nasync def w() -> int:\n    await asyncio.sleep(0)\n    return 1\nasync def main() -> None:\n    let v = await w()\n    print(v)\nasyncio.run(main())\n";
        assert_eq!(scan_source(sequential), None);
    }

    #[test]
    fn attribute_scan_reports_a_missing_attribute_of_a_modelled_module() {
        // The module is modelled, the attribute is not: the program would
        // die with `AttributeError` in the VM, so it takes the compiled path,
        // and the note names `module.attr`.
        let missing = scan_source("import math\n\nprint(math.no_such_function(1.0))\n");
        assert_eq!(missing, Some(vec!["math.no_such_function".to_owned()]));
        // The real module name is reported, not the alias.
        let missing = scan_source("import math as m\n\nprint(m.no_such_function(1.0))\n");
        assert_eq!(missing, Some(vec!["math.no_such_function".to_owned()]));
    }

    #[test]
    fn attribute_scan_walks_dotted_submodules() {
        assert_eq!(
            scan_source("import os\n\nprint(os.path.join(\"a\", \"b\"))\n"),
            None
        );
        assert_eq!(
            scan_source("import os.path as p\n\nprint(p.join(\"a\", \"b\"))\n"),
            None
        );
        assert_eq!(
            scan_source("import os\n\nprint(os.path.no_such_helper(\"a\"))\n"),
            Some(vec!["os.path.no_such_helper".to_owned()])
        );
        // A non-module member ends the walk: the VM cannot enumerate a class
        // this way, so nothing below it is judged.
        assert_eq!(
            scan_source("import datetime\n\nprint(datetime.datetime.now().year)\n"),
            None
        );
    }

    #[test]
    fn attribute_scan_never_false_positives_on_modelled_names() {
        // Every name the VM's model exports passes, including one that only
        // exists through the live namespace of a shim module.
        assert_eq!(
            scan_source(
                "import math\nimport sys\nimport json\n\n\
                 print(math.isclose(1.0, 1.0), sys.modules is not None, json.dumps([1]))\n"
            ),
            None
        );
    }

    #[test]
    fn attribute_scan_checks_from_imported_members_of_modelled_modules() {
        // `from json import detect_encoding` fails at the import under the
        // VM exactly as `json.detect_encoding` would at the read, so it takes
        // the compiled path too. (`re` is no example: any `re` import now
        // takes the compiled path, see `importing_re_takes_the_compiled_path`.)
        assert_eq!(
            scan_source("from json import detect_encoding\n\nprint(detect_encoding)\n"),
            Some(vec!["json.detect_encoding".to_owned()])
        );
        // A member the VM has, and a submodule the VM serves, are fine.
        assert_eq!(
            scan_source("from math import isclose\n\nprint(isclose(1.0, 1.0))\n"),
            None
        );
        assert_eq!(
            scan_source("from os import path\n\nprint(path.join(\"a\", \"b\"))\n"),
            None
        );
        // A project module is the import scan's business, not this one's.
        assert_eq!(
            scan_source("from .sibling import thing\n\nprint(thing)\n"),
            None
        );
    }

    #[test]
    fn attribute_scan_knows_module_dunder_name() {
        // Every module answers `__name__`, so reading it stays on the VM.
        assert_eq!(
            scan_source("import json\nimport os.path\nprint(json.__name__, os.path.__name__)\n"),
            None
        );
    }

    #[test]
    fn attribute_scan_exempts_a_program_defined_attribute_only_after_its_store() {
        // The store comes first: the read is the program's own attribute.
        assert_eq!(
            scan_source("import json\n\njson.detect_encoding = 1\nprint(json.detect_encoding)\n"),
            None
        );
        // The read comes first: it still reaches the VM's `json`, which has
        // no `detect_encoding`, so the program takes the compiled path.
        assert_eq!(
            scan_source("import json\n\nprint(json.detect_encoding)\njson.detect_encoding = 1\n"),
            Some(vec!["json.detect_encoding".to_owned()])
        );
    }

    #[test]
    fn attribute_scan_ignores_from_imports_and_program_defined_attributes() {
        // A name a `from` import binds is never read as a module.
        assert_eq!(
            scan_source("from math import isclose\n\nprint(isclose(1.0, 1.0))\n"),
            None
        );
        // An attribute the program sets on the module is the program's.
        assert_eq!(
            scan_source("import sys\n\nsys.custom_flag = 1\nprint(sys.custom_flag)\n"),
            None
        );
        assert_eq!(
            scan_source("import sys\n\nsetattr(sys, \"custom_flag\", 1)\nprint(sys.custom_flag)\n"),
            None
        );
    }

    #[test]
    fn importing_re_takes_the_compiled_path() {
        // The VM's `re` runs on Rust's regex engine, whose `$`, empty-match,
        // lookaround and flag semantics differ from Python's (W5-13), so a
        // program that imports `re` runs on CPython under plain `tyc run`.
        assert_eq!(
            scan_source("import re\n\nprint(re.fullmatch(\"a\", \"a\") is not None)\n"),
            Some(vec!["re (Python regular-expression semantics)".to_owned()])
        );
    }

    #[test]
    fn attribute_scan_leaves_a_rebound_alias_alone() {
        // The alias is a parameter (or any other binding) somewhere in the
        // file: a read through it may not be the module, so it is not judged.
        assert_eq!(
            scan_source(
                "import json\n\ndef f(json: int) -> int:\n    return json.no_such_method()\n\n\
                 print(f(1))\n"
            ),
            None
        );
        assert_eq!(
            scan_source("import math\n\nfor math in [1, 2]:\n    print(math.no_such)\n"),
            None
        );
        // A project module's attributes are its own, never judged either.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("helper.ty"), "pub let value: int = 1\n").unwrap();
        let entry = dir.path().join("probe.ty");
        std::fs::write(
            &entry,
            "import helper\n\nprint(helper.value, helper.missing)\n",
        )
        .unwrap();
        assert_eq!(unmodelled_references(&entry, &entry), None);
    }

    #[test]
    fn args_default_to_python3_and_main_py() {
        let parsed = <WrapRun as clap::Parser>::try_parse_from(["run"]).unwrap();
        assert_eq!(parsed.args.python, None);
        assert_eq!(
            <WrapRun as clap::Parser>::try_parse_from(["run", "--python", "python3"])
                .unwrap()
                .args
                .python
                .as_deref(),
            Some("python3")
        );
        assert_eq!(parsed.args.entry, PathBuf::from("main.py"));
        assert_eq!(parsed.args.path, PathBuf::from("."));
        assert!(parsed.args.script_args.is_empty());
        assert!(!parsed.args.no_build);
        assert!(!parsed.args.temp);
    }

    #[test]
    fn script_args_pass_through_after_double_dash() {
        let parsed = <WrapRun as clap::Parser>::try_parse_from([
            "run",
            "--",
            "--flag",
            "value",
            "positional",
        ])
        .unwrap();
        assert_eq!(
            parsed.args.script_args,
            vec!["--flag".to_string(), "value".into(), "positional".into()]
        );
    }

    #[test]
    fn temp_flag_parses_with_short_alias() {
        // --temp is a compile-mode flag and requires --compile.
        let parsed = <WrapRun as clap::Parser>::try_parse_from(["run", "--compile", "-t"]).unwrap();
        assert!(parsed.args.temp);

        let parsed =
            <WrapRun as clap::Parser>::try_parse_from(["run", "--compile", "--temp"]).unwrap();
        assert!(parsed.args.temp);
    }

    #[test]
    fn temp_requires_compile() {
        let err = <WrapRun as clap::Parser>::try_parse_from(["run", "--temp"])
            .expect_err("--temp without --compile must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("requires") || msg.contains("required"),
            "expected a 'requires' error, got: {msg}"
        );
    }

    #[test]
    fn temp_and_no_build_are_mutually_exclusive() {
        let err =
            <WrapRun as clap::Parser>::try_parse_from(["run", "--compile", "--temp", "--no-build"])
                .expect_err("--temp + --no-build must be rejected");
        let msg = err.to_string();
        assert!(
            msg.contains("cannot be used with") || msg.contains("conflicts"),
            "expected a conflict error, got: {msg}"
        );
    }

    #[test]
    fn compile_mode_single_file_with_no_build_is_rejected() {
        // `tyc run --compile script.ty` now scaffolds a throwaway project
        // (the scripting flow), but `--no-build` makes no sense against a
        // fresh scaffold — verify the combination still fails with an
        // actionable message (and not the old 'foo.ty/src' build error).
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("foo.ty");
        std::fs::write(&file, "let x: int = 1\n").unwrap();
        let args = RunArgs {
            path: file,
            compile: true,
            entry: PathBuf::from("main.py"),
            python: None,
            temp: false,
            no_build: true,
            no_fallback: false,
            script_args: vec![],
        };
        let err = run(args).expect_err("--compile --no-build on a single file must fail");
        let msg = format!("{err:?}");
        assert!(
            msg.contains("--no-build"),
            "error should mention --no-build, got: {msg}"
        );
        assert!(
            !msg.contains("source directory"),
            "old build-side message should no longer appear: {msg}"
        );
    }

    #[test]
    fn missing_entry_returns_error_when_no_build() {
        let tmp = tempfile::tempdir().unwrap();
        let args = RunArgs {
            path: tmp.path().to_path_buf(),
            compile: true,
            entry: PathBuf::from("main.py"),
            python: None,
            temp: false,
            no_build: true,
            no_fallback: false,
            script_args: vec![],
        };
        let err = run(args).expect_err("missing entry must fail");
        let msg = err.to_string();
        assert!(
            msg.contains("does not exist"),
            "expected 'does not exist' error, got: {msg}"
        );
    }
}
