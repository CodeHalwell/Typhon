//! Purity, async, comptime, and optimisation analysis (Phase 2+).
//!
//! **Phase 2** implements `comptime` constant evaluation: bindings declared
//! with the `comptime` keyword have their RHS expressions evaluated at build
//! time by [`evaluate_comptime`].  Supported RHS forms:
//!
//! - Integer, float, string, and boolean literals.
//! - List / tuple / dict literals (`[1, 2]`, `(1, "a")`, `{"k": 1}`).
//! - Subscripting list / tuple / str by integer (with Python's
//!   negative-from-end semantics) and dict by any equality-comparable key.
//! - Unary operators (`-x`, `+x`, `not x`).
//! - Binary arithmetic (`+`, `-`, `*`, `/`, `%`, `//`, `**`, plus string
//!   concatenation with `+`).
//! - Comparisons (`==`, `!=`, `<`, `<=`, `>`, `>=`, plus chains).
//! - Short-circuit boolean operators (`and`, `or`).
//! - Ternary `x if cond else y`.
//! - `env("NAME")` — reads the environment variable `NAME`; fails the build
//!   if it is unset.
//! - `env("NAME", "default")` — reads `NAME` with a fallback value.
//! - `int(expr)`, `str(expr)`, `float(expr)` — type coercions on the above.
//! - `len(expr)` for str / list / tuple / dict.
//! - Pure `str` methods: `upper`, `lower`, `strip`, `lstrip`, `rstrip`,
//!   `replace`, `startswith`, `endswith`, `split`.
//! - Calls to user-defined `comptime def` functions (see
//!   [`evaluate_comptime_with_functions`]).
//!
//! The evaluator produces a [`HashMap`] from binding name to
//! [`ComptimeValue`].  The build command uses this map to substitute the
//! evaluated literals into the parsed AST before desugaring and emission.
//!
//! **Phase 3** adds purity inference and `@memo` / `@pure(memo=True)` opt-in
//! caching.  A function decorated with `@pure` (or `@pure(memo=True)`) must
//! satisfy every one of the six purity conditions:
//!
//! 1. Synchronous (no `async def`, no `yield`).
//! 2. All parameters have hashable types (only enforced loosely: `Any` is
//!    accepted but explicit mutable containers are not).
//! 3. No I/O calls in the body (`print`, `open`, logger calls, …).
//! 4. No reads from non-deterministic clocks or entropy sources.
//! 5. No reads from / writes to mutable module-level `var` state.  (Approximated
//!    here as "no `global` declarations and no assignment to module-level
//!    names found in the analyser's module-level binding set".)
//! 6. No `raise` statements — pure functions express failure via `Result[T, E]`.
//!
//! Violations produce a `TycError::ImpurePureFn` diagnostic.  When the user
//! also opts into memoisation (via `@memo`, `@pure(memo=True)`, or the
//! project-wide `[strictness] auto-memoise = true` toggle), the desugarer can
//! insert a `@functools.cache` / `@functools.lru_cache(maxsize=N)` decorator —
//! that emission lives in the desugar crate.

use std::collections::{HashMap, HashSet};

use ruff_python_ast::{Decorator, Expr, ExprCall, ModModule, Number, Parameters, Stmt};
use ruff_text_size::{Ranged, TextRange};
use tyc_diagnostics::{Diagnostics, TycError};
use tyc_syntax::preprocess::ComptimeBinding;

/// Recursion limit for `comptime def` calls. Generous enough for any
/// realistic build-time configuration computation, low enough that an
/// infinite recursion bug terminates the build instead of hanging it.
const MAX_COMPTIME_DEPTH: usize = 64;

/// Cumulative budget (in bytes) for strings produced during a single comptime
/// evaluation. Integer arithmetic is already overflow-checked, but string
/// concatenation / replacement had no cap: within the depth limit a doubling
/// recursion (`grow(s + s, n)`) could allocate terabytes and abort `tyc check`
/// via the allocator, not a catchable diagnostic. 16 MiB is far above any real
/// build-time constant and stops a runaway build-string well before that.
const MAX_COMPTIME_STRING_BYTES: usize = 16 * 1024 * 1024;

/// Bytes charged for each comptime value besides its string content — a
/// round figure for the enum and its `Vec` slot.
const COMPTIME_VALUE_OVERHEAD: usize = 32;

/// Approximate heap footprint of a comptime value, for the memory budget.
fn comptime_value_size(value: &ComptimeValue) -> usize {
    let inner = match value {
        ComptimeValue::Str(s) => s.len(),
        ComptimeValue::List(xs) | ComptimeValue::Tuple(xs) => xs
            .iter()
            .map(comptime_value_size)
            .fold(0usize, usize::saturating_add),
        ComptimeValue::Dict(items) => items
            .iter()
            .map(|(k, v)| comptime_value_size(k).saturating_add(comptime_value_size(v)))
            .fold(0usize, usize::saturating_add),
        _ => 0,
    };
    inner.saturating_add(COMPTIME_VALUE_OVERHEAD)
}

/// The error for `int("…")` / `float("…")` on a string that is not a number.
/// The string itself is deliberately not quoted: it is very often
/// `env("…")`, and a diagnostic is printed by `tyc check` into terminals and
/// CI logs — `int(env("AWS_SECRET_ACCESS_KEY", "0"))` in a project somebody
/// was only *checking* printed the secret.
fn unparsable_number(s: &str, ty: &str) -> String {
    format!(
        "cannot parse a {}-character string as {ty} (the value is not shown: \
         it may come from the environment)",
        s.chars().count()
    )
}

/// Evaluation-step budget for one `comptime let` binding (every expression
/// node and statement evaluated counts one step). The depth cap alone does
/// not bound the work: `f(n) = f(n - 1) + f(n - 1)` stays within 64 frames
/// while doing 2^64 calls, which hung `tyc check`, `tyc build` and the LSP.
/// Generous enough for any realistic build-time configuration computation.
const MAX_COMPTIME_STEPS: u64 = 10_000_000;

pub mod auto_gather;
pub use auto_gather::{
    collect_gatherable_async_fn_names, detect_gather_opportunities, detect_missed_gathers,
    rewrite_auto_gather, AutoGatherStats, GatherOpportunity, MissedGather,
};

pub mod pgo;
pub use pgo::{load_profile_samples, pgo_memoise_targets, ProfileSample};

pub mod parallel;
pub use parallel::{
    detect_parallel_comprehensions, rewrite_parallel_comprehensions, ParallelStats,
};

pub mod reductions;
pub use reductions::{
    detect_reduction_loops, rewrite_reduction_loops, ReductionHit, ReductionStats,
};

pub mod parallel_lints;
pub use parallel_lints::{parallel_opportunity_diagnostics, shared_mut_across_tasks_diagnostics};

pub mod extend_builtin;
pub use extend_builtin::{
    collect_module_type_facts, extract_builtin_extensions, free_fn_name,
    rewrite_builtin_extension_calls, rewrite_builtin_extension_calls_tracking,
    rewrite_builtin_extension_calls_with_facts, ClassFacts, ExtensionExtractionStats,
    ExtensionRegistry, StaticType, TypeFacts,
};

pub mod secrets;
pub use secrets::{
    comptime_secret_bindings, secret_binding_warrants_warning, secret_name_strength,
    secret_value_is_credential_shaped, secret_value_warrants_warning, SecretNameStrength,
    NON_SECRET_QUALIFIERS, SECRET_KEY_NOUNS, SECRET_NAME_COUNT_WORDS, SECRET_NAME_KEYWORDS,
    SECRET_NAME_METADATA_WORDS, SECRET_NAME_QUALIFIERS, SECRET_VALUE_GATED_NOUNS,
};

pub mod perf;
pub use perf::{
    is_stdlib_top_level, lazy_import_opportunity_diagnostics, perf_diagnostics, PerfLintContext,
};

// ── Shared editor / CLI lint advisories ───────────────────────────────────────

/// Config knobs that gate two of the advisory lints. Mirrors the
/// matching `[strictness]` keys (`allow-secret-comptime`,
/// `suggest-gather`); defaults reproduce the default `typhon.toml`
/// behaviour so callers without a config (a standalone editor buffer)
/// still get the on-by-default advice.
#[derive(Debug, Clone, Copy)]
pub struct LintOptions {
    /// `[strictness] allow-secret-comptime` — when `true`, suppress the
    /// hard-coded-credential lint on plain `let` bindings.
    pub allow_secret_comptime: bool,
    /// `[strictness] suggest-gather` — when `true` (the default), surface
    /// `tyc::gather_opportunity` for runs of independent awaits.
    pub suggest_gather: bool,
    /// `[strictness] suggest-perf` — when `true` (the default), surface the
    /// `tyc::perf_*` / `tyc::lazy_import_opportunity` advice family.
    pub suggest_perf: bool,
    /// `[strictness] suggest-parallel` — when `true` (the default), surface
    /// `tyc::parallel_opportunity` and `tyc::shared_mut_across_tasks`. Only
    /// takes effect when [`LintOptions::free_threaded`] is also `true`.
    pub suggest_parallel: bool,
    /// `[python] free-threaded` — the free-threading advice lints
    /// (`suggest-parallel`) only fire when this is `true` (the project
    /// explicitly targets free-threaded Python). Defaults `false`, which keeps
    /// the two lints silent — and the corpus quiet — by construction.
    pub free_threaded: bool,
    /// `[strictness] auto-parallel` (resolved) — silences the
    /// `parallel_opportunity` comprehension arm when the rewrite is already on.
    pub auto_parallel: bool,
    /// `[strictness] auto-parallel-reductions` — silences the
    /// `parallel_opportunity` int-reduction arm when the rewrite is already on.
    pub auto_parallel_reductions: bool,
    /// `[strictness] parallel-min-size` — matches the rewrite's threshold so
    /// the advice fires on exactly the shapes that would be rewritten.
    pub parallel_min_size: u64,
    /// `[python] target` as `(major, minor)`. When set, syntax that target
    /// cannot parse is reported as `tyc::requires_newer_python` (an
    /// error). `None` skips the check.
    pub python_target: Option<(u8, u8)>,
}

impl Default for LintOptions {
    fn default() -> Self {
        // `allow-secret-comptime` defaults off (lint on); `suggest-gather`,
        // `suggest-perf`, and `suggest-parallel` default on — same as
        // `[strictness]`'s own defaults. `free-threaded` defaults off, so the
        // parallel advice lints stay silent unless a project opts in.
        Self {
            allow_secret_comptime: false,
            suggest_gather: true,
            suggest_perf: true,
            suggest_parallel: true,
            free_threaded: false,
            auto_parallel: false,
            auto_parallel_reductions: false,
            parallel_min_size: 64,
            python_target: None,
        }
    }
}

/// `tyc::gather_opportunity` advice for every run of 2+ adjacent
/// independent awaited calls in an `async def`. Wraps
/// [`detect_gather_opportunities`] so the diagnostic construction lives
/// in exactly one place (the `tyc check` command, the LSP, and the
/// `tyc build` nudge all route through this).
pub fn gather_opportunity_diagnostics(module: &ModModule, path: &str, source: &str) -> Diagnostics {
    let mut diags = Diagnostics::new();
    for opp in detect_gather_opportunities(module) {
        let offset = opp.call_range.start().to_usize();
        let length = opp
            .call_range
            .end()
            .to_usize()
            .saturating_sub(offset)
            .max(1);
        diags.push_warning(TycError::gather_opportunity(
            opp.count, path, source, offset, length,
        ));
    }
    diags
}

/// `tyc::requires_newer_python`: every construct in the preprocessed
/// `source` that Python `major.minor` does not have.
///
/// The front end parses against the newest grammar and knows the newest
/// builtins, so without this a 3.15-only construct (`[*xs for xs in
/// lists]`, `frozendict(...)`) type-checks on a 3.13 target, `tyc build`
/// copies it into the `.py`, and CPython 3.13 refuses to compile or run it.
/// Every hit is code that already failed on its target, so the check
/// narrows nothing that ran. Spans are offsets into `source`; callers remap
/// them to the `.ty` text like their other diagnostics.
///
/// `source` must be preprocessed with Typhon's `lazy import` still in a
/// form every target parses (either expansion does: the native PEP 810
/// statement only appears in a 3.15 build's emitted Python).
pub fn target_version_diagnostics(path: &str, source: &str, major: u8, minor: u8) -> Diagnostics {
    let mut diags = Diagnostics::new();
    for hit in tyc_syntax::unsupported_syntax(source, major, minor) {
        diags.push_error(TycError::requires_newer_python(
            hit.message,
            path.to_owned(),
            source.to_owned(),
            usize::from(hit.range.start()),
            usize::from(hit.range.len()),
        ));
    }
    // Parse again only when a newer builtin's or stdlib API's name appears
    // in the text.
    let may_use_newer_builtin = NEWER_BUILTINS
        .iter()
        .any(|(name, added)| (major, minor) < *added && source.contains(name));
    let may_use_newer_stdlib = NEWER_STDLIB
        .iter()
        .any(|(_, name, added)| (major, minor) < *added && source.contains(name));
    let may_use_newer_typed_dict = NEWER_TYPED_DICT_KEYWORDS
        .iter()
        .any(|(kw, added)| (major, minor) < *added && source.contains(kw))
        && source.contains("TypedDict");
    if !may_use_newer_builtin && !may_use_newer_stdlib && !may_use_newer_typed_dict {
        return diags;
    }
    if let Ok(parsed) = tyc_syntax::parse_module(source) {
        let module = parsed.into_syntax();
        for (name, added, range) in newer_builtin_uses(&module, (major, minor)) {
            diags.push_error(TycError::requires_newer_python(
                format!(
                    "`{name}` is a builtin added in Python 3.{} and the project targets {major}.{minor}",
                    added.1
                ),
                path.to_owned(),
                source.to_owned(),
                usize::from(range.start()),
                usize::from(range.len()),
            ));
        }
        for (keyword, added, range) in newer_typed_dict_keywords(&module, (major, minor)) {
            diags.push_error(TycError::requires_newer_python(
                format!(
                    "`TypedDict(..., {keyword}=...)` needs Python 3.{} (PEP 728) and the project targets {major}.{minor}; \
                     import `TypedDict` from `typing_extensions` to use it on {major}.{minor}",
                    added.1
                ),
                path.to_owned(),
                source.to_owned(),
                usize::from(range.start()),
                usize::from(range.len()),
            ));
        }
        for (qualified, added, range) in newer_stdlib_uses(&module, (major, minor)) {
            diags.push_error(TycError::requires_newer_python(
                format!(
                    "`{qualified}` was added in Python 3.{} and the project targets {major}.{minor}",
                    added.1
                ),
                path.to_owned(),
                source.to_owned(),
                usize::from(range.start()),
                usize::from(range.len()),
            ));
        }
    }
    diags
}

/// `tyc::requires_newer_python` for each module-level `lazy from … import …`
/// (PEP 810) in the `.ty` `source` when the target is before 3.15. The
/// preprocessor strips the `lazy`, so this reads the `.ty` text, not the
/// preprocessed Python [`target_version_diagnostics`] takes.
pub fn lazy_from_target_diagnostics(path: &str, source: &str, major: u8, minor: u8) -> Diagnostics {
    let mut diags = Diagnostics::new();
    if (major, minor) >= (3, 15) {
        return diags;
    }
    for offset in tyc_syntax::preprocess::lazy_from_import_offsets(source) {
        diags.push_error(TycError::requires_newer_python(
            format!(
                "`lazy from … import …` needs Python 3.15 (PEP 810) and the project targets {major}.{minor}; \
                 use `lazy import ALIAS = MODULE` instead"
            ),
            path.to_owned(),
            source.to_owned(),
            offset,
            "lazy from".len(),
        ));
    }
    diags
}

/// Whether [`target_version_diagnostics`] could report anything for
/// `source` on Python `major.minor`: a byte scan that lets callers skip
/// preprocessing and parsing for the check on most files. Works on the
/// `.ty` text as well as the preprocessed Python.
pub fn target_version_check_may_fire(source: &str, major: u8, minor: u8) -> bool {
    ((major, minor) < (3, 15) && tyc_syntax::may_hold_newer_syntax(source))
        || NEWER_BUILTINS
            .iter()
            .any(|(name, added)| (major, minor) < *added && source.contains(name))
        || NEWER_STDLIB
            .iter()
            .any(|(_, name, added)| (major, minor) < *added && source.contains(name))
        || (source.contains("TypedDict")
            && NEWER_TYPED_DICT_KEYWORDS
                .iter()
                .any(|(kw, added)| (major, minor) < *added && source.contains(kw)))
}

/// Every [`NEWER_TYPED_DICT_KEYWORDS`] keyword `target` does not have,
/// passed to `typing.TypedDict`: as a class keyword (`class M(TypedDict,
/// closed=True)`) or to the functional form (`TypedDict("M", {...},
/// closed=True)`). `TypedDict` counts when it is bound only by `from typing
/// import TypedDict [as X]`, or reached as `typing.TypedDict` /
/// `t.TypedDict` through `import typing [as t]`.
fn newer_typed_dict_keywords(
    module: &ModModule,
    target: (u8, u8),
) -> Vec<(&'static str, (u8, u8), TextRange)> {
    use ruff_python_ast::visitor::source_order::{
        walk_expr, walk_pattern, walk_stmt, SourceOrderVisitor,
    };
    /// What a name is bound to in one scope.
    #[derive(Clone, Copy, PartialEq)]
    enum Bound {
        /// `from typing import TypedDict [as X]`.
        TypedDict,
        /// `import typing [as t]`.
        Typing,
        /// Anything else, including a later rebinding of either.
        Other,
    }
    #[derive(Default)]
    struct V {
        /// The bindings of each lexical scope (`0` is the module; each
        /// class body, `def` and `lambda` opens one). A name resolves to its
        /// nearest visible binding.
        scopes: Vec<HashMap<String, Bound>>,
        /// Which of `scopes` are class bodies. A class body's names are seen
        /// by the class body itself, never by the functions nested in it.
        class_scope: Vec<bool>,
        /// Which of `scopes` are comprehensions, which a walrus target
        /// skips: `[(x := v) for _ in xs]` binds `x` outside.
        comprehension_scope: Vec<bool>,
        /// The scopes enclosing the current node, innermost last.
        stack: Vec<usize>,
        /// `(callee/base, keyword, range, enclosing scopes)` candidates.
        uses: Vec<(Expr, String, TextRange, Vec<usize>)>,
        /// Inside a feature probe (see [`newer_stdlib_uses`]).
        guarded: u32,
    }
    fn reads_version(expr: &Expr) -> bool {
        #[derive(Default)]
        struct T(bool);
        impl<'a> SourceOrderVisitor<'a> for T {
            fn visit_expr(&mut self, expr: &'a Expr) {
                match expr {
                    Expr::Attribute(a) if a.attr.as_str() == "version_info" => self.0 = true,
                    Expr::Name(n)
                        if matches!(n.id.as_str(), "version_info" | "hasattr" | "getattr") =>
                    {
                        self.0 = true
                    }
                    _ => {}
                }
                walk_expr(self, expr);
            }
        }
        let mut t = T::default();
        t.visit_expr(expr);
        t.0
    }
    impl V {
        fn bind(&mut self, name: String) {
            self.bind_as(name, Bound::Other);
        }
        /// A scope that binds a name both ways (an import, then an
        /// assignment) holds anything: `Other` wins.
        fn bind_as(&mut self, name: String, kind: Bound) {
            let top = self.stack.last().copied().unwrap_or(0);
            let slot = self.scopes[top].entry(name).or_insert(kind);
            if *slot != kind {
                *slot = Bound::Other;
            }
        }
        fn open_scope(&mut self, class: bool) {
            self.scopes.push(HashMap::new());
            self.class_scope.push(class);
            self.comprehension_scope.push(false);
            self.stack.push(self.scopes.len() - 1);
        }
        /// The scopes a bare name read here resolves through: every
        /// enclosing scope except a class body that is not the innermost.
        fn visible(&self) -> Vec<usize> {
            let top = self.stack.last().copied();
            self.stack
                .iter()
                .copied()
                .filter(|&i| !self.class_scope[i] || Some(i) == top)
                .collect()
        }
        /// A comprehension is its own scope: its targets bind only inside
        /// it, while the first iterable is evaluated in the enclosing scope.
        fn visit_comprehension(
            &mut self,
            generators: &[ruff_python_ast::Comprehension],
            results: &[&Expr],
        ) {
            if let Some(first) = generators.first() {
                self.visit_expr(&first.iter);
            }
            self.open_scope(false);
            if let Some(last) = self.comprehension_scope.last_mut() {
                *last = true;
            }
            for (i, g) in generators.iter().enumerate() {
                if i > 0 {
                    self.visit_expr(&g.iter);
                }
                self.visit_expr(&g.target);
                for cond in &g.ifs {
                    self.visit_expr(cond);
                }
            }
            for e in results {
                self.visit_expr(e);
            }
            self.stack.pop();
        }
        /// A function's or lambda's defaults and annotations, which Python
        /// evaluates in the enclosing scope.
        fn visit_outer_parameter_parts(&mut self, params: &ruff_python_ast::Parameters) {
            for p in params
                .posonlyargs
                .iter()
                .chain(&params.args)
                .chain(&params.kwonlyargs)
            {
                if let Some(default) = &p.default {
                    self.visit_expr(default);
                }
                if let Some(ann) = &p.parameter.annotation {
                    self.visit_expr(ann);
                }
            }
            for p in params.vararg.iter().chain(&params.kwarg) {
                if let Some(ann) = &p.annotation {
                    self.visit_expr(ann);
                }
            }
        }
        fn candidates(&mut self, head: &Expr, keywords: &[ruff_python_ast::Keyword]) {
            if self.guarded > 0 {
                return;
            }
            for kw in keywords {
                if let Some(arg) = &kw.arg {
                    self.uses.push((
                        head.clone(),
                        arg.as_str().to_owned(),
                        kw.range,
                        self.visible(),
                    ));
                }
            }
        }
    }
    impl<'ast> SourceOrderVisitor<'ast> for V {
        fn visit_stmt(&mut self, stmt: &'ast Stmt) {
            let guard = match stmt {
                Stmt::Try(t) => !t.handlers.is_empty(),
                Stmt::If(i) => {
                    reads_version(&i.test)
                        || i.elif_else_clauses
                            .iter()
                            .any(|c| c.test.as_ref().is_some_and(reads_version))
                }
                _ => false,
            };
            if guard {
                self.guarded += 1;
                walk_stmt(self, stmt);
                self.guarded -= 1;
                return;
            }
            match stmt {
                Stmt::Import(i) => {
                    for alias in &i.names {
                        let bound =
                            alias
                                .asname
                                .as_ref()
                                .map(|a| a.to_string())
                                .unwrap_or_else(|| {
                                    alias.name.split('.').next().unwrap_or_default().to_owned()
                                });
                        if alias.name.as_str() == "typing" {
                            self.bind_as(bound, Bound::Typing);
                        } else {
                            self.bind(bound);
                        }
                    }
                }
                Stmt::ImportFrom(i) => {
                    let from_typing =
                        i.level == 0 && i.module.as_ref().is_some_and(|m| m.as_str() == "typing");
                    for alias in &i.names {
                        let bound = alias.asname.as_ref().unwrap_or(&alias.name).to_string();
                        if from_typing && alias.name.as_str() == "TypedDict" {
                            self.bind_as(bound, Bound::TypedDict);
                        } else {
                            self.bind(bound);
                        }
                    }
                }
                Stmt::ClassDef(c) => {
                    self.bind(c.name.to_string());
                    // Decorators, bases and keywords are read in the
                    // enclosing scope; the body's bindings (`TypedDict: int
                    // = 1`) are class attributes and shadow nothing outside
                    // the class body, not even in its methods.
                    for d in &c.decorator_list {
                        self.visit_expr(&d.expression);
                    }
                    if let Some(args) = c.arguments.as_deref() {
                        for base in args.args.iter() {
                            self.candidates(base, &args.keywords);
                        }
                        for e in args.args.iter() {
                            self.visit_expr(e);
                        }
                        for kw in args.keywords.iter() {
                            self.visit_expr(&kw.value);
                        }
                    }
                    self.open_scope(true);
                    self.visit_body(&c.body);
                    self.stack.pop();
                    return;
                }
                Stmt::FunctionDef(f) => {
                    self.bind(f.name.to_string());
                    // Decorators, defaults and annotations are evaluated in
                    // the enclosing scope. The body, parameters included, is
                    // its own: `def f(TypedDict: Any)` shadows the import
                    // only there.
                    for d in &f.decorator_list {
                        self.visit_expr(&d.expression);
                    }
                    self.visit_outer_parameter_parts(&f.parameters);
                    if let Some(ret) = &f.returns {
                        self.visit_expr(ret);
                    }
                    self.open_scope(false);
                    for p in f.parameters.iter() {
                        self.bind(p.name().to_string());
                    }
                    self.visit_body(&f.body);
                    self.stack.pop();
                    return;
                }
                Stmt::Global(g) => {
                    for name in &g.names {
                        let slot = self.scopes[0]
                            .entry(name.to_string())
                            .or_insert(Bound::Other);
                        *slot = Bound::Other;
                    }
                }
                _ => {}
            }
            walk_stmt(self, stmt);
        }
        fn visit_pattern(&mut self, pattern: &'ast ruff_python_ast::Pattern) {
            // `case {"factory": TypedDict}:` binds a name like an assignment.
            use ruff_python_ast::Pattern;
            match pattern {
                Pattern::MatchAs(p) => {
                    if let Some(name) = &p.name {
                        self.bind(name.to_string());
                    }
                }
                Pattern::MatchStar(p) => {
                    if let Some(name) = &p.name {
                        self.bind(name.to_string());
                    }
                }
                Pattern::MatchMapping(p) => {
                    if let Some(name) = &p.rest {
                        self.bind(name.to_string());
                    }
                }
                _ => {}
            }
            walk_pattern(self, pattern);
        }
        fn visit_expr(&mut self, expr: &'ast Expr) {
            // `X if sys.version_info >= (3, 15) else Y` is a feature probe
            // too, like the statement form.
            if let Expr::If(e) = expr {
                if reads_version(&e.test) {
                    self.guarded += 1;
                    walk_expr(self, expr);
                    self.guarded -= 1;
                    return;
                }
            }
            match expr {
                Expr::Call(call) => {
                    let head = call.func.as_ref().clone();
                    self.candidates(&head, &call.arguments.keywords);
                }
                Expr::Name(n) if n.ctx != ruff_python_ast::ExprContext::Load => {
                    self.bind(n.id.to_string());
                }
                Expr::ListComp(ruff_python_ast::ExprListComp {
                    elt, generators, ..
                })
                | Expr::SetComp(ruff_python_ast::ExprSetComp {
                    elt, generators, ..
                })
                | Expr::Generator(ruff_python_ast::ExprGenerator {
                    elt, generators, ..
                }) => {
                    self.visit_comprehension(generators, &[elt]);
                    return;
                }
                Expr::Named(n) => {
                    self.visit_expr(&n.value);
                    if let Expr::Name(target) = n.target.as_ref() {
                        let scope = self
                            .stack
                            .iter()
                            .rev()
                            .copied()
                            .find(|&i| !self.comprehension_scope[i])
                            .unwrap_or(0);
                        self.scopes[scope].insert(target.id.to_string(), Bound::Other);
                    }
                    return;
                }
                Expr::DictComp(d) => {
                    let results: Vec<&Expr> = d
                        .key
                        .as_deref()
                        .into_iter()
                        .chain([d.value.as_ref()])
                        .collect();
                    self.visit_comprehension(&d.generators, &results);
                    return;
                }
                Expr::Lambda(l) => {
                    if let Some(params) = l.parameters.as_deref() {
                        self.visit_outer_parameter_parts(params);
                    }
                    self.open_scope(false);
                    for p in l.parameters.iter().flat_map(|ps| ps.iter()) {
                        self.bind(p.name().to_string());
                    }
                    self.visit_expr(&l.body);
                    self.stack.pop();
                    return;
                }
                _ => {}
            }
            walk_expr(self, expr);
        }
    }
    let mut v = V {
        scopes: vec![HashMap::new()],
        class_scope: vec![false],
        comprehension_scope: vec![false],
        stack: vec![0],
        ..V::default()
    };
    v.visit_body(&module.body);
    // The nearest visible binding of `name`, innermost scope first.
    let resolve = |name: &str, enclosing: &[usize]| {
        enclosing
            .iter()
            .rev()
            .find_map(|&i| v.scopes[i].get(name).copied())
    };
    let is_typed_dict = |head: &Expr, enclosing: &[usize]| match head {
        Expr::Name(n) => resolve(n.id.as_str(), enclosing) == Some(Bound::TypedDict),
        Expr::Attribute(a) => {
            a.attr.as_str() == "TypedDict"
                && matches!(a.value.as_ref(), Expr::Name(m)
                    if resolve(m.id.as_str(), enclosing) == Some(Bound::Typing))
        }
        _ => false,
    };
    let mut out = Vec::new();
    for (head, keyword, range, enclosing) in &v.uses {
        let Some((kw, added)) = NEWER_TYPED_DICT_KEYWORDS
            .iter()
            .find(|(kw, added)| *kw == keyword && target < *added)
        else {
            continue;
        };
        if is_typed_dict(head, enclosing) {
            out.push((*kw, *added, *range));
        }
    }
    out.sort_by_key(|(_, _, r)| r.start());
    out.dedup_by_key(|(_, _, r)| r.start());
    out
}

/// Builtins newer than the 3.13 floor, with the version that added them.
const NEWER_BUILTINS: &[(&str, (u8, u8))] = &[
    // PEP 814
    ("frozendict", (3, 15)),
    // PEP 661
    ("sentinel", (3, 15)),
];

/// Module attributes newer than the 3.13 floor: `(module, name, added)`.
/// A `module.name` that is itself a module (`math.integer`) is matched in
/// `import` / `from` statements as well as attribute reads.
const NEWER_STDLIB: &[(&str, &str, (u8, u8))] = &[
    // re.prefixmatch, the explicit name for `re.match`
    ("re", "prefixmatch", (3, 15)),
    // PEP 791
    ("math", "integer", (3, 15)),
    // PEP 747
    ("typing", "TypeForm", (3, 15)),
    // PEP 800
    ("typing", "disjoint_base", (3, 15)),
];

/// `TypedDict` class keywords newer than the 3.13 floor (PEP 728). On an
/// older `typing.TypedDict` they are a `TypeError` when the class is
/// created; `typing_extensions.TypedDict` accepts them everywhere.
const NEWER_TYPED_DICT_KEYWORDS: &[(&str, (u8, u8))] =
    &[("closed", (3, 15)), ("extra_items", (3, 15))];

/// Every use of a [`NEWER_STDLIB`] attribute `target` does not have:
/// `module.name` where `module` is bound only by `import module` (or
/// `import module as alias`), `from module import name`, and `import
/// module.name` / `from module.name import …` for a submodule. Methods of
/// instances (`Pattern.prefixmatch`, `bytearray.take_bytes`) need types and
/// are not covered.
fn newer_stdlib_uses(module: &ModModule, target: (u8, u8)) -> Vec<(String, (u8, u8), TextRange)> {
    use ruff_python_ast::visitor::source_order::{
        walk_expr, walk_parameter, walk_stmt, SourceOrderVisitor,
    };
    use ruff_python_ast::{ExprContext, Parameter};
    let newer = |m: &str, n: &str| {
        NEWER_STDLIB
            .iter()
            .find(|(mm, nn, added)| *mm == m && *nn == n && target < *added)
            .map(|(_, _, added)| *added)
    };
    #[derive(Default)]
    struct V {
        /// Local name → the module an `import` bound it to.
        imported: HashMap<String, String>,
        /// Names also bound some other way, which may not be the module.
        rebound: HashSet<String>,
        attrs: Vec<(String, String, TextRange)>,
        /// Uses found directly in import statements.
        direct: Vec<(String, String, TextRange)>,
        /// Inside a `try` with handlers, or an `if` / conditional expression
        /// that tests `sys.version_info`, `hasattr` or `getattr`: a feature
        /// probe that runs fine on an older target, so nothing is reported.
        guarded: u32,
    }
    /// Whether `expr` reads `version_info` or calls `hasattr` / `getattr`.
    fn is_feature_test(expr: &Expr) -> bool {
        #[derive(Default)]
        struct T(bool);
        impl<'a> SourceOrderVisitor<'a> for T {
            fn visit_expr(&mut self, expr: &'a Expr) {
                match expr {
                    Expr::Attribute(a) if a.attr.as_str() == "version_info" => self.0 = true,
                    Expr::Name(n)
                        if matches!(n.id.as_str(), "version_info" | "hasattr" | "getattr") =>
                    {
                        self.0 = true
                    }
                    _ => {}
                }
                walk_expr(self, expr);
            }
        }
        let mut t = T::default();
        t.visit_expr(expr);
        t.0
    }
    impl<'ast> SourceOrderVisitor<'ast> for V {
        fn visit_stmt(&mut self, stmt: &'ast Stmt) {
            let guard = match stmt {
                Stmt::Try(t) => !t.handlers.is_empty(),
                Stmt::If(i) => {
                    is_feature_test(&i.test)
                        || i.elif_else_clauses
                            .iter()
                            .any(|c| c.test.as_ref().is_some_and(is_feature_test))
                }
                _ => false,
            };
            if guard {
                self.guarded += 1;
                walk_stmt(self, stmt);
                self.guarded -= 1;
                return;
            }
            match stmt {
                Stmt::Import(i) => {
                    for alias in &i.names {
                        let dotted = alias.name.as_str();
                        if let Some((parent, child)) =
                            dotted.rsplit_once('.').filter(|_| self.guarded == 0)
                        {
                            self.direct.push((
                                parent.to_owned(),
                                child.to_owned(),
                                alias.name.range,
                            ));
                        }
                        match &alias.asname {
                            Some(a) => {
                                self.imported.insert(a.to_string(), dotted.to_owned());
                            }
                            None => {
                                let root = dotted.split('.').next().unwrap_or_default();
                                self.imported.insert(root.to_owned(), root.to_owned());
                            }
                        }
                    }
                }
                Stmt::ImportFrom(i) if i.level == 0 => {
                    if let Some(m) = &i.module {
                        let m = m.as_str();
                        let record = self.guarded == 0;
                        if let Some((parent, child)) = m.rsplit_once('.').filter(|_| record) {
                            self.direct
                                .push((parent.to_owned(), child.to_owned(), i.range));
                        }
                        for alias in &i.names {
                            if record {
                                self.direct.push((
                                    m.to_owned(),
                                    alias.name.to_string(),
                                    alias.name.range,
                                ));
                            }
                            let bound = alias.asname.as_ref().unwrap_or(&alias.name);
                            self.rebound.insert(bound.to_string());
                        }
                    }
                }
                Stmt::FunctionDef(f) => {
                    self.rebound.insert(f.name.to_string());
                }
                Stmt::ClassDef(c) => {
                    self.rebound.insert(c.name.to_string());
                }
                _ => {}
            }
            walk_stmt(self, stmt);
        }
        fn visit_expr(&mut self, expr: &'ast Expr) {
            if let Expr::If(e) = expr {
                if is_feature_test(&e.test) {
                    self.guarded += 1;
                    walk_expr(self, expr);
                    self.guarded -= 1;
                    return;
                }
            }
            match expr {
                Expr::Attribute(a) if self.guarded == 0 => {
                    if let Expr::Name(n) = a.value.as_ref() {
                        if n.ctx == ExprContext::Load {
                            self.attrs
                                .push((n.id.to_string(), a.attr.to_string(), a.attr.range));
                        }
                    }
                }
                Expr::Name(n) if n.ctx != ExprContext::Load => {
                    self.rebound.insert(n.id.to_string());
                }
                _ => {}
            }
            walk_expr(self, expr);
        }
        fn visit_parameter(&mut self, parameter: &'ast Parameter) {
            self.rebound.insert(parameter.name.to_string());
            walk_parameter(self, parameter);
        }
    }
    let mut v = V::default();
    v.visit_body(&module.body);
    let mut out = Vec::new();
    for (m, n, range) in &v.direct {
        if let Some(added) = newer(m, n) {
            out.push((format!("{m}.{n}"), added, *range));
        }
    }
    for (local, attr, range) in &v.attrs {
        if v.rebound.contains(local) {
            continue;
        }
        let Some(m) = v.imported.get(local) else {
            continue;
        };
        if let Some(added) = newer(m, attr) {
            out.push((format!("{m}.{attr}"), added, *range));
        }
    }
    out.sort_by_key(|(_, _, r)| r.start());
    out.dedup_by_key(|(_, _, r)| r.start());
    out
}

/// Every read of a [`NEWER_BUILTINS`] name `target` does not have. A module
/// that binds the name anywhere (its own `frozendict` class, an import, a
/// parameter) is left alone: that name may well not be the builtin.
fn newer_builtin_uses(
    module: &ModModule,
    target: (u8, u8),
) -> Vec<(&'static str, (u8, u8), TextRange)> {
    use ruff_python_ast::visitor::source_order::{
        walk_expr, walk_parameter, walk_pattern, walk_stmt, SourceOrderVisitor,
    };
    use ruff_python_ast::{ExprContext, Parameter, Pattern};
    #[derive(Default)]
    struct V {
        bound: HashSet<String>,
        reads: Vec<(String, TextRange)>,
    }
    impl<'ast> SourceOrderVisitor<'ast> for V {
        fn visit_stmt(&mut self, stmt: &'ast Stmt) {
            match stmt {
                Stmt::FunctionDef(f) => {
                    self.bound.insert(f.name.to_string());
                }
                Stmt::ClassDef(c) => {
                    self.bound.insert(c.name.to_string());
                }
                Stmt::Import(i) => {
                    for alias in &i.names {
                        let name = alias.asname.as_ref().unwrap_or(&alias.name);
                        let first = name.as_str().split('.').next().unwrap_or_default();
                        self.bound.insert(first.to_owned());
                    }
                }
                Stmt::ImportFrom(i) => {
                    for alias in &i.names {
                        let name = alias.asname.as_ref().unwrap_or(&alias.name);
                        self.bound.insert(name.to_string());
                    }
                }
                Stmt::Try(t) => {
                    for handler in &t.handlers {
                        let ruff_python_ast::ExceptHandler::ExceptHandler(h) = handler;
                        if let Some(name) = &h.name {
                            self.bound.insert(name.to_string());
                        }
                    }
                }
                _ => {}
            }
            walk_stmt(self, stmt);
        }
        fn visit_expr(&mut self, expr: &'ast Expr) {
            if let Expr::Name(n) = expr {
                match n.ctx {
                    ExprContext::Load => self.reads.push((n.id.to_string(), n.range)),
                    _ => {
                        self.bound.insert(n.id.to_string());
                    }
                }
            }
            walk_expr(self, expr);
        }
        fn visit_parameter(&mut self, parameter: &'ast Parameter) {
            self.bound.insert(parameter.name.to_string());
            walk_parameter(self, parameter);
        }
        fn visit_pattern(&mut self, pattern: &'ast Pattern) {
            let captured = match pattern {
                Pattern::MatchAs(m) => m.name.as_ref(),
                Pattern::MatchStar(m) => m.name.as_ref(),
                Pattern::MatchMapping(m) => m.rest.as_ref(),
                _ => None,
            };
            if let Some(name) = captured {
                self.bound.insert(name.to_string());
            }
            walk_pattern(self, pattern);
        }
    }
    let mut v = V::default();
    v.visit_body(&module.body);
    v.reads
        .into_iter()
        .filter(|(name, _)| !v.bound.contains(name))
        .filter_map(|(name, range)| {
            let &(builtin, added) = NEWER_BUILTINS.iter().find(|(b, _)| *b == name)?;
            (target < added).then_some((builtin, added, range))
        })
        .collect()
}

/// Run the pure-AST advisory lints that should fire identically in
/// `tyc check` and live in the editor (the LSP). Spans are byte offsets
/// into `source`, which must be the *preprocessed* Python the `module`
/// was parsed from. This is the single source of truth for the advisory
/// set, so a new lint added here lights up both surfaces at once
/// (purity and the import-vetting / `pub *` checks stay in the `check`
/// command — they need resolve / comptime context the LSP composes
/// separately).
///
/// `perf_ctx` carries the preprocess-derived facts the `tyc::perf_*`
/// family (specifically `lazy_import_opportunity`) needs — which imports
/// are already `lazy`, the module's `pub` names, and whether it has a
/// `pub *`. Pass [`perf::PerfLintContext::default`] when they're
/// unavailable (a standalone buffer); the perf family degrades gracefully.
pub fn editor_lint_diagnostics(
    module: &ModModule,
    path: &str,
    source: &str,
    opts: LintOptions,
    perf_ctx: &perf::PerfLintContext,
) -> Diagnostics {
    let mut diags = Diagnostics::new();
    // NOTE: `analyse_except_star_control_flow` is deliberately *not* called
    // here. It is an error, not a lint, so it runs on the shared check
    // pipeline in `tyc-db` — which `tyc build` also reaches, and this hook
    // does not. Calling it from both would double-report it in `tyc check`.
    // The one error raised here rather than in `tyc-db`: the check needs
    // `[python] target`, which the shared pipeline does not carry.
    // `tyc build` calls `target_version_diagnostics` itself.
    if let Some((major, minor)) = opts.python_target {
        if target_version_check_may_fire(source, major, minor) {
            diags.extend(target_version_diagnostics(path, source, major, minor));
        }
    }
    diags.extend(analyse_empty_collection_bindings(module, path, source));
    diags.extend(analyse_typing_alias_annotations(module, path, source));
    diags.extend(analyse_mutable_default_params(module, path, source));
    diags.extend(analyse_is_literal_comparisons(module, path, source));
    diags.extend(analyse_loop_closure_captures(module, path, source));
    diags.extend(analyse_secret_literal_bindings(
        module,
        path,
        source,
        opts.allow_secret_comptime,
    ));
    if opts.suggest_gather {
        diags.extend(gather_opportunity_diagnostics(module, path, source));
    }
    if opts.suggest_perf {
        diags.extend(perf_diagnostics(module, path, source, perf_ctx));
    }
    // The free-threading advice lints (`parallel_opportunity`,
    // `shared_mut_across_tasks`) only fire when the project targets
    // free-threaded Python — the gate that keeps the corpus (which never sets
    // it) quiet by construction. The pure-callee set is only computed inside
    // this guard so free-threaded-off projects pay nothing for it.
    if opts.suggest_parallel && opts.free_threaded {
        diags.extend(shared_mut_across_tasks_diagnostics(module, path, source));
        let pure: std::collections::HashSet<String> = analyse_purity(module, false)
            .iter()
            .filter(|f| f.callable_as_pure())
            .map(|f| f.name.clone())
            .collect();
        diags.extend(parallel_opportunity_diagnostics(
            module,
            path,
            source,
            &pure,
            opts.parallel_min_size,
            opts.auto_parallel,
            opts.auto_parallel_reductions,
        ));
    }
    diags
}

// ── Public types ──────────────────────────────────────────────────────────────

/// A value that was determined at build time by evaluating a `comptime`
/// expression.
#[derive(Debug, Clone)]
pub enum ComptimeValue {
    Int(i64),
    Float(f64),
    Str(String),
    Bool(bool),
    /// `[a, b, c]` — order-preserving heterogeneous list.
    List(Vec<ComptimeValue>),
    /// `(a, b)` — same shape as List at the value level; only the
    /// emitted Python literal differs (parens vs brackets).
    Tuple(Vec<ComptimeValue>),
    /// `{"a": 1, "b": 2}` — order-preserving sequence of pairs.
    /// Stored as a Vec rather than a HashMap so insertion order is
    /// stable (Python dicts preserve insertion order from 3.7+, and
    /// reproducible emit is important for build determinism).
    Dict(Vec<(ComptimeValue, ComptimeValue)>),
    /// A type value — `comptime let T: type = int`.
    /// Stored as the type's display name (e.g., "int", "str", "list[int]").
    /// When used in an annotation slot, this round-trips as a type expression
    /// rather than a literal string.
    Type(String),
}

impl ComptimeValue {
    /// Render the value as a Python source literal (e.g. `42`, `"hello"`).
    pub fn to_python_literal(&self) -> String {
        match self {
            ComptimeValue::Int(n) => n.to_string(),
            // CPython's `repr` (shortest round-trip digits, exponent form
            // outside 1e-4 ..= 1e16) so the inlined literal is byte-for-byte
            // what the runtime would have printed. `inf` / `nan` are not
            // literals, so they are spelled as the calls that produce them.
            ComptimeValue::Float(f) if f.is_nan() => "float(\"nan\")".to_owned(),
            ComptimeValue::Float(f) if f.is_infinite() => if *f > 0.0 {
                "float(\"inf\")"
            } else {
                "-float(\"inf\")"
            }
            .to_owned(),
            ComptimeValue::Float(f) => python_float_repr(*f),
            ComptimeValue::Str(s) => python_string_literal(s),
            ComptimeValue::Bool(b) => if *b { "True" } else { "False" }.into(),
            ComptimeValue::List(xs) => {
                let mut s = String::from("[");
                for (i, v) in xs.iter().enumerate() {
                    if i > 0 {
                        s.push_str(", ");
                    }
                    s.push_str(&v.to_python_literal());
                }
                s.push(']');
                s
            }
            ComptimeValue::Tuple(xs) => {
                let mut s = String::from("(");
                for (i, v) in xs.iter().enumerate() {
                    if i > 0 {
                        s.push_str(", ");
                    }
                    s.push_str(&v.to_python_literal());
                }
                // Single-element tuples need the trailing comma.
                if xs.len() == 1 {
                    s.push(',');
                }
                s.push(')');
                s
            }
            ComptimeValue::Dict(items) => {
                let mut s = String::from("{");
                for (i, (k, v)) in items.iter().enumerate() {
                    if i > 0 {
                        s.push_str(", ");
                    }
                    s.push_str(&k.to_python_literal());
                    s.push_str(": ");
                    s.push_str(&v.to_python_literal());
                }
                s.push('}');
                s
            }
            ComptimeValue::Type(type_name) => {
                // Type values are emitted as their type expression, not as string literals.
                // e.g., `int` not `"int"`, `list[str]` not `"list[str]"`.
                type_name.clone()
            }
        }
    }
}

// ── Comptime substitution ─────────────────────────────────────────────────────

/// Replace every `comptime let NAME: T = <expr>` initialiser in `module.body`
/// with the corresponding pre-evaluated literal from `values`, and strip
/// every `comptime def` body whose name appears in `comptime_fn_names` so
/// that the runtime never tries to evaluate it (those bodies often call
/// build-only intrinsics like `env(...)` that don't exist at runtime).
///
/// This is the same transformation the `tyc build` command applies before
/// desugaring; it is also called by the in-process VM (`tyc run`) so that
/// `comptime let X = ...` bindings work without a separate compile step.
pub fn substitute_comptime_literals(
    mut module: ModModule,
    values: &HashMap<String, ComptimeValue>,
    comptime_fn_names: &[String],
) -> ModModule {
    if values.is_empty() && comptime_fn_names.is_empty() {
        return module;
    }
    module.body = module
        .body
        .into_iter()
        .filter(|stmt| {
            if let Stmt::FunctionDef(f) = stmt {
                !comptime_fn_names.iter().any(|n| n == f.name.as_str())
            } else {
                true
            }
        })
        .map(|stmt| substitute_stmt(stmt, values))
        .collect();
    module
}

fn substitute_stmt(stmt: Stmt, values: &HashMap<String, ComptimeValue>) -> Stmt {
    if let Stmt::AnnAssign(mut ann) = stmt {
        if let Expr::Name(ref n) = *ann.target {
            if let Some(cv) = values.get(n.id.as_str()) {
                // B34: `comptime let T: type = int` is a build-time type
                // alias — the user's intent is for `T` to be substitutable
                // wherever a type appears, not for it to be a runtime
                // class named "T". Rewrite as `type T = int` (PEP 695
                // `TypeAliasStatement`) so the type-checker's existing
                // alias-resolution path picks it up automatically.
                // The inlined literal takes the original initialiser's
                // range, so a diagnostic on it (a type mismatch against the
                // annotation) points at the binding, not at line 1.
                let anchor = ann
                    .value
                    .as_deref()
                    .map(ruff_text_size::Ranged::range)
                    .unwrap_or(ann.range);
                let mut value_expr = comptime_value_to_expr(cv);
                ruff_python_ast::relocate::relocate_expr(&mut value_expr, anchor);
                if let ComptimeValue::Type(_) = cv {
                    let name_id = n.id.clone();
                    return make_type_alias_stmt(&name_id, value_expr);
                }
                ann.value = Some(Box::new(value_expr));
                return Stmt::AnnAssign(ann);
            }
        }
        Stmt::AnnAssign(ann)
    } else {
        stmt
    }
}

/// Construct a PEP 695 `type NAME = VALUE` alias statement. Used by B34
/// to lower `comptime let T: type = int` after comptime evaluation.
fn make_type_alias_stmt(name: &ruff_python_ast::name::Name, value: Expr) -> Stmt {
    use ruff_python_ast::{AtomicNodeIndex, ExprName, StmtTypeAlias};
    use ruff_text_size::TextRange;
    let target = ExprName {
        range: TextRange::default(),
        node_index: AtomicNodeIndex::NONE,
        id: name.clone(),
        ctx: ruff_python_ast::ExprContext::Store,
    };
    Stmt::TypeAlias(StmtTypeAlias {
        range: TextRange::default(),
        node_index: AtomicNodeIndex::NONE,
        name: Box::new(Expr::Name(target)),
        type_params: None,
        value: Box::new(value),
    })
}

fn comptime_value_to_expr(value: &ComptimeValue) -> Expr {
    use ruff_python_ast::{
        ExprStringLiteral, StringLiteral, StringLiteralFlags, StringLiteralValue,
    };
    use ruff_python_parser::parse_expression;
    use ruff_text_size::TextRange;
    let literal = value.to_python_literal();
    match parse_expression(&literal) {
        Ok(parsed) => *parsed.into_syntax().body,
        Err(_) => {
            // Fallback to a string literal — should never trip for the
            // value types we produce.
            let lit = StringLiteral {
                range: TextRange::default(),
                node_index: ruff_python_ast::AtomicNodeIndex::NONE,
                value: Box::from(literal.as_str()),
                flags: StringLiteralFlags::empty(),
            };
            Expr::StringLiteral(ExprStringLiteral {
                range: TextRange::default(),
                node_index: ruff_python_ast::AtomicNodeIndex::NONE,
                value: StringLiteralValue::single(lit),
            })
        }
    }
}

// ── Public entry point ────────────────────────────────────────────────────────

/// Evaluate all `comptime` bindings in `module` and return a map from binding
/// name to its computed value.
///
/// `bindings` comes from [`tyc_syntax::preprocess::PreprocessResult::comptime_bindings`].
///
/// Any binding whose RHS cannot be evaluated at compile time (e.g. a runtime
/// function call that is not `env(…)`) is skipped with a diagnostic error.
/// A missing required environment variable (`env("NAME")` without a default)
/// is also an error.
pub fn evaluate_comptime(
    module: &ModModule,
    bindings: &[ComptimeBinding],
) -> (HashMap<String, ComptimeValue>, Diagnostics) {
    evaluate_comptime_with_functions(module, bindings, &[])
}

/// Like [`evaluate_comptime`] but with a registry of `comptime def`
/// functions: any `Stmt::FunctionDef` in `module.body` whose name appears
/// in `comptime_function_names` is callable from a `comptime let` RHS.
///
/// Comptime functions follow a restricted contract — bodies support
/// `return EXPR`, local `NAME[: T] = EXPR` bindings, and `if`/`elif`/
/// `else` branches; expressions follow the same rules as a `comptime
/// let` initialiser (literals, arithmetic, string concatenation,
/// comparisons, boolean ops, ternaries, and calls to `env`/`int`/`str`/
/// `float` or other `comptime def` functions), with parameters bound to
/// the call's actual arguments. Recursion depth is capped at
/// [`MAX_COMPTIME_DEPTH`] so a buggy definition fails the build rather
/// than hanging it. See [`eval_stmt`] for the full statement contract.
pub fn evaluate_comptime_with_functions(
    module: &ModModule,
    bindings: &[ComptimeBinding],
    comptime_function_names: &[String],
) -> (HashMap<String, ComptimeValue>, Diagnostics) {
    evaluate_comptime_inner(
        module,
        None,
        bindings,
        comptime_function_names,
        &comptime_env_policy(),
    )
}

/// [`evaluate_comptime_with_functions`] with the (preprocessed) source text
/// the module was parsed from. The source lets the evaluator see what the
/// parsed AST cannot: a string literal spelling a lone surrogate
/// (`"\ud800"`) parses to U+FFFD, so inlining the parsed value would change
/// the string CPython builds; with the source the binding is rejected
/// instead.
///
/// Every diagnostic is anchored in `source` under `path`: at the innermost
/// failing sub-expression of the initialiser, or at the binding itself when
/// it has no usable initialiser. `source` is the text `module` was parsed
/// from, so a caller holding a line map relocates the diagnostics onto the
/// `.ty` text with [`Diagnostics::remap_lines`].
pub fn evaluate_comptime_in_source(
    module: &ModModule,
    path: &str,
    source: &str,
    bindings: &[ComptimeBinding],
    comptime_function_names: &[String],
) -> (HashMap<String, ComptimeValue>, Diagnostics) {
    evaluate_comptime_inner(
        module,
        Some((path, source)),
        bindings,
        comptime_function_names,
        &comptime_env_policy(),
    )
}

/// [`evaluate_comptime_in_source`] under an explicit [`ComptimeEnvPolicy`]
/// instead of the process-wide one.
pub fn evaluate_comptime_in_source_with_policy(
    module: &ModModule,
    path: &str,
    source: &str,
    bindings: &[ComptimeBinding],
    comptime_function_names: &[String],
    policy: &ComptimeEnvPolicy,
) -> (HashMap<String, ComptimeValue>, Diagnostics) {
    evaluate_comptime_inner(
        module,
        Some((path, source)),
        bindings,
        comptime_function_names,
        policy,
    )
}

/// Which environment variables `comptime env(...)` may read.
///
/// A comptime value is written into the build output as a literal, and
/// `comptime` runs for `tyc check` and in the editor, not only for a build.
/// A project somebody has merely cloned could therefore name
/// `env("AWS_SECRET_ACCESS_KEY", "")` and have the builder's own credential
/// inlined into an artifact (or a CI log) without being asked. So a variable
/// whose *name* marks it as a credential is refused unless the project's
/// `typhon.toml` — a file the person building it can read — says otherwise:
/// it is listed under `[env] allow` or `[env] required`, or
/// `[strictness] allow-secret-comptime = true`. Every other variable
/// (`PORT`, `BUILD_TAG`, `FEATURE_X`) is read as before.
#[derive(Debug, Clone, Default)]
pub struct ComptimeEnvPolicy {
    /// `[strictness] allow-secret-comptime = true`: no variable is refused.
    pub allow_credentials: bool,
    /// `[env] allow` plus `[env] required`: names readable whatever they
    /// look like.
    pub allowed: Vec<String>,
    /// `[env] strict = true`: *only* the names in `allowed` are readable.
    /// The credential check above is a name heuristic; this is the
    /// allow-list for projects that want the guarantee — a build then
    /// depends on exactly the variables its `typhon.toml` names.
    pub strict: bool,
}

impl ComptimeEnvPolicy {
    /// Why reading `name` (currently holding `value`, if set) is refused,
    /// or `None` when it is allowed. The value never appears in the message.
    fn refusal(&self, name: &str, value: Option<&str>) -> Option<String> {
        if self.allowed.iter().any(|a| a == name) {
            return None;
        }
        if self.strict {
            return Some(format!(
                "comptime env() may not read '{name}': `[env] strict = true` limits build-time \
                 reads to the variables listed under `[env] allow` and `[env] required` in \
                 typhon.toml"
            ));
        }
        if self.allow_credentials {
            return None;
        }
        let credential = match secrets::secret_name_strength(name)? {
            secrets::SecretNameStrength::Clear => true,
            secrets::SecretNameStrength::Ambiguous => {
                value.is_some_and(secrets::secret_value_is_credential_shaped)
            }
        };
        credential.then(|| {
            format!(
                "comptime env() may not read '{name}': the name marks it as a credential, \
                 and a comptime value is written into the build output. Read it at runtime \
                 with os.environ[...]; or, if it must be baked in, list it under \
                 `[env] allow` in typhon.toml"
            )
        })
    }
}

static COMPTIME_ENV_POLICY: std::sync::RwLock<Option<ComptimeEnvPolicy>> =
    std::sync::RwLock::new(None);

thread_local! {
    /// The policy of the project *this thread* is working on. A command
    /// handles one project on one thread, so this is exact; the process-wide
    /// slot above only serves helper threads that never loaded a config.
    static THREAD_COMPTIME_ENV_POLICY: std::cell::RefCell<Option<ComptimeEnvPolicy>> =
        const { std::cell::RefCell::new(None) };
}

/// Install the policy — called by `tyc build` / `check` / `run` and the
/// language server once the project's `typhon.toml` is read. Until then the
/// default applies: credential-named variables are refused.
///
/// It is recorded for the calling thread and, as a fallback for threads
/// that have none of their own, for the process.
pub fn set_comptime_env_policy(policy: ComptimeEnvPolicy) {
    THREAD_COMPTIME_ENV_POLICY.with(|slot| *slot.borrow_mut() = Some(policy.clone()));
    if let Ok(mut slot) = COMPTIME_ENV_POLICY.write() {
        *slot = Some(policy);
    }
}

/// Install the policy for the calling thread only — for a process that
/// serves several projects (the language server), where a process-wide
/// value would let one project's `[env] allow` list apply to another's file.
pub fn set_comptime_env_policy_for_thread(policy: ComptimeEnvPolicy) {
    THREAD_COMPTIME_ENV_POLICY.with(|slot| *slot.borrow_mut() = Some(policy));
}

fn comptime_env_policy() -> ComptimeEnvPolicy {
    THREAD_COMPTIME_ENV_POLICY
        .with(|slot| slot.borrow().clone())
        .or_else(|| {
            COMPTIME_ENV_POLICY
                .read()
                .ok()
                .and_then(|slot| slot.clone())
        })
        .unwrap_or_default()
}

/// A comptime diagnostic for `name`, anchored at `range` when the caller
/// supplied a source (otherwise the unanchored legacy form, which only the
/// VM's value-only callers produce and never render).
fn comptime_error(
    name: &str,
    message: String,
    label: &str,
    anchor: Option<(&str, &str)>,
    range: Option<TextRange>,
) -> TycError {
    match (anchor, range) {
        (Some((path, source)), Some(range)) => {
            let start = range.start().to_usize().min(source.len());
            let len = range.len().to_usize().min(source.len() - start).max(1);
            TycError::comptime_at(name, message, label, path, source, start, len)
        }
        _ => TycError::comptime(name, message),
    }
}

/// Range of the statement that declares comptime binding `name`: the
/// annotated or plain assignment's target, else the start of the binding's
/// recorded line.
fn comptime_binding_range(body: &[Stmt], binding: &ComptimeBinding, source: &str) -> TextRange {
    let target = body.iter().find_map(|stmt| match stmt {
        Stmt::AnnAssign(a) => match a.target.as_ref() {
            Expr::Name(n) if n.id.as_str() == binding.name => Some(n.range),
            _ => None,
        },
        Stmt::Assign(a) => a.targets.iter().find_map(|t| match t {
            Expr::Name(n) if n.id.as_str() == binding.name => Some(n.range),
            _ => None,
        }),
        _ => None,
    });
    target.unwrap_or_else(|| {
        let start = source
            .split_inclusive('\n')
            .take(binding.line_index)
            .map(str::len)
            .sum::<usize>()
            .min(source.len());
        let len = source[start..].find('\n').unwrap_or(source.len() - start);
        TextRange::at(
            ruff_text_size::TextSize::try_from(start).unwrap_or_default(),
            ruff_text_size::TextSize::try_from(len.max(1)).unwrap_or_default(),
        )
    })
}

fn evaluate_comptime_inner(
    module: &ModModule,
    anchor: Option<(&str, &str)>,
    bindings: &[ComptimeBinding],
    comptime_function_names: &[String],
    env_policy: &ComptimeEnvPolicy,
) -> (HashMap<String, ComptimeValue>, Diagnostics) {
    let source = anchor.map(|(_, source)| source);
    // One step budget for the whole file. It used to restart for every
    // binding, so two hundred `comptime let N: int = slow(40)` lines each
    // spent a full budget and `tyc check` ran for minutes.
    let mut steps_spent: u64 = 0;
    let mut values = HashMap::new();
    let mut diags = Diagnostics::new();

    if bindings.is_empty() && comptime_function_names.is_empty() {
        return (values, diags);
    }

    let body = &module.body;
    let functions = collect_comptime_function_defs(body, comptime_function_names);

    for binding in bindings {
        let rhs = body.iter().find_map(|stmt| {
            if let Stmt::AnnAssign(a) = stmt {
                if let Expr::Name(n) = a.target.as_ref() {
                    if n.id.as_str() == binding.name {
                        return a.value.as_deref();
                    }
                }
            }
            None
        });

        match rhs {
            None => {
                // Distinguish "no value at all" from "value present but the
                // binding lacks the required type annotation" — the latter
                // lowers to a plain `Assign` (not `AnnAssign`), so the RHS
                // lookup above misses it and the old message ("no initialiser")
                // was misleading. A `comptime let` requires an explicit
                // annotation: `comptime let NAME: T = ...`.
                let has_unannotated_value = body.iter().any(|stmt| {
                    matches!(
                        stmt,
                        Stmt::Assign(a) if a.targets.iter().any(|t| {
                            matches!(t, Expr::Name(n) if n.id.as_str() == binding.name)
                        })
                    )
                });
                let message = if has_unannotated_value {
                    format!(
                        "comptime binding '{}' needs an explicit type annotation \
                         (write `comptime let {}: T = ...`)",
                        binding.name, binding.name
                    )
                } else {
                    format!("comptime binding '{}' has no initialiser", binding.name)
                };
                let range = source.map(|src| comptime_binding_range(body, binding, src));
                diags.push_error(comptime_error(
                    &binding.name,
                    message,
                    "comptime binding declared here",
                    anchor,
                    range,
                ));
            }
            Some(expr) => {
                let mut ctx = EvalContext::new(&functions);
                ctx.source = source;
                ctx.env_policy = Some(env_policy);
                ctx.steps = steps_spent;
                // Seed the evaluator's scope with previously-evaluated
                // comptime constants so a later binding can reference an
                // earlier one (FINDINGS #48). Bindings are evaluated in
                // source order, matching Python's left-to-right reading.
                for (name, value) in &values {
                    ctx.locals.insert(name.clone(), value.clone());
                }
                let result = eval_expr(expr, &mut ctx);
                steps_spent = ctx.steps;
                match result {
                    Ok(v) => {
                        values.insert(binding.name.clone(), v);
                    }
                    Err(e) => {
                        let range = ctx.error_range.or(Some(expr.range()));
                        diags.push_error(comptime_error(
                            &binding.name,
                            e,
                            "failed while evaluating this at build time",
                            anchor,
                            range,
                        ));
                    }
                }
            }
        }
    }

    (values, diags)
}

/// One `comptime def` registered in the function registry. Holds borrows
/// into the parsed module so the evaluator can read parameters and body
/// without cloning the AST.
struct ComptimeFnDef<'a> {
    name: &'a str,
    params: Vec<&'a str>,
    body: &'a [Stmt],
}

/// Per-evaluation context: a function registry shared across recursive
/// calls plus a local scope (parameter bindings, mutated when entering
/// a function call and restored on return) and a recursion-depth counter.
struct EvalContext<'a> {
    functions: &'a HashMap<&'a str, ComptimeFnDef<'a>>,
    locals: HashMap<String, ComptimeValue>,
    depth: usize,
    /// Running total of bytes allocated by string-producing operations across
    /// this whole evaluation (the context threads by `&mut` through recursion,
    /// so it accumulates). Charged against [`MAX_COMPTIME_STRING_BYTES`].
    string_bytes: usize,
    /// Evaluation steps taken so far; charged against [`MAX_COMPTIME_STEPS`].
    steps: u64,
    /// The source the module was parsed from, when the caller has it (see
    /// [`evaluate_comptime_in_source`]).
    source: Option<&'a str>,
    /// Which variables `env(...)` may read; `None` only in unit tests that
    /// build a context by hand.
    env_policy: Option<&'a ComptimeEnvPolicy>,
    /// Range of the innermost expression of the binding's own initialiser
    /// (call depth 0) whose evaluation failed — the diagnostic's anchor. A
    /// failure inside a `comptime def` body anchors at the call in the
    /// initialiser, which is where the message's `in comptime call to 'f'`
    /// points.
    error_range: Option<TextRange>,
}

impl<'a> EvalContext<'a> {
    fn new(functions: &'a HashMap<&'a str, ComptimeFnDef<'a>>) -> Self {
        Self {
            functions,
            locals: HashMap::new(),
            depth: 0,
            string_bytes: 0,
            steps: 0,
            source: None,
            env_policy: None,
            error_range: None,
        }
    }

    /// Charge one evaluation step; fail the binding once the budget is spent
    /// so exponential recursion inside the depth cap fails the build with a
    /// diagnostic instead of hanging it (and the LSP).
    fn tick(&mut self) -> Result<(), String> {
        self.steps += 1;
        if self.steps > MAX_COMPTIME_STEPS {
            return Err(format!(
                "comptime evaluation exceeded its budget of {MAX_COMPTIME_STEPS} steps \
                 (exponential recursion in a `comptime def`?) — compute the value at runtime instead"
            ));
        }
        Ok(())
    }

    /// Account for a freshly-produced string of `bytes` length; error out once
    /// the cumulative total crosses the budget so a runaway concatenation /
    /// replacement fails the build with a diagnostic instead of OOM-aborting.
    /// Charge a value placed into a list, tuple or dict literal. Containers
    /// copy their elements, so `[x, x, x, x, x, x, x, x]` in a recursive
    /// `comptime def` multiplies memory eightfold per call without ever
    /// building a string; the same budget covers both.
    fn charge_value(&mut self, value: &ComptimeValue) -> Result<(), String> {
        self.charge_string(comptime_value_size(value))
    }

    fn charge_string(&mut self, bytes: usize) -> Result<(), String> {
        self.string_bytes = self.string_bytes.saturating_add(bytes);
        if self.string_bytes > MAX_COMPTIME_STRING_BYTES {
            return Err(format!(
                "comptime string evaluation exceeded the {} MiB budget \
                 (a runaway concatenation or replacement?)",
                MAX_COMPTIME_STRING_BYTES / (1024 * 1024)
            ));
        }
        Ok(())
    }
}

/// Scan `body` for `Stmt::FunctionDef` nodes whose name appears in
/// `names`, extract their parameter list and body, and return a name →
/// definition map keyed by the parsed AST's name string slices (no
/// copying — the map borrows from the module).
///
/// Functions that fail validation (a non-name parameter pattern, missing
/// from the body, …) are silently dropped here. The first attempt to
/// call such a function from a comptime expression will fail with the
/// generic "unknown comptime function" diagnostic, which is fine: the
/// user's recourse is the same either way (fix the declaration).
fn collect_comptime_function_defs<'a>(
    body: &'a [Stmt],
    names: &[String],
) -> HashMap<&'a str, ComptimeFnDef<'a>> {
    let wanted: std::collections::HashSet<&str> = names.iter().map(|s| s.as_str()).collect();
    let mut out = HashMap::new();
    for stmt in body {
        if let Stmt::FunctionDef(f) = stmt {
            let name = f.name.as_str();
            if !wanted.contains(name) {
                continue;
            }
            // Pull parameter names. Reject any non-trivial parameter
            // form (defaults, *args, **kwargs, posonly, kwonly) — keeping
            // the surface tight makes the contract obvious and the
            // evaluator simple.
            let Some(params) = simple_parameter_names(&f.parameters) else {
                continue;
            };
            out.insert(
                name,
                ComptimeFnDef {
                    name,
                    params,
                    body: &f.body,
                },
            );
        }
    }
    out
}

/// Extract positional parameter names from a `Parameters` node, returning
/// `None` if any "fancy" form is used (defaults, *args, **kwargs, etc.).
/// The comptime evaluator only supports straight positional parameters.
fn simple_parameter_names(params: &Parameters) -> Option<Vec<&str>> {
    if params.vararg.is_some() || params.kwarg.is_some() {
        return None;
    }
    if !params.posonlyargs.is_empty() || !params.kwonlyargs.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(params.args.len());
    for p in &params.args {
        if p.default.is_some() {
            return None;
        }
        out.push(p.parameter.name.as_str());
    }
    Some(out)
}

// ── Expression evaluator ──────────────────────────────────────────────────────

fn eval_expr(expr: &Expr, ctx: &mut EvalContext<'_>) -> Result<ComptimeValue, String> {
    let result = eval_expr_inner(expr, ctx);
    if result.is_err() && ctx.depth == 0 && ctx.error_range.is_none() {
        ctx.error_range = Some(expr.range());
    }
    result
}

fn eval_expr_inner(expr: &Expr, ctx: &mut EvalContext<'_>) -> Result<ComptimeValue, String> {
    ctx.tick()?;
    match expr {
        // Numeric literals.
        Expr::NumberLiteral(n) => match &n.value {
            Number::Int(i) => i
                .as_i64()
                .map(ComptimeValue::Int)
                .ok_or_else(|| format!("integer literal '{}' overflows i64", i)),
            Number::Float(f) => Ok(ComptimeValue::Float(*f)),
            Number::Complex { .. } => Err("complex literals are not comptime-evaluable".into()),
        },
        // String / boolean / none literals.
        Expr::StringLiteral(s) => {
            if let Some(source) = ctx.source {
                if let Some(escape) = s
                    .value
                    .iter()
                    .find_map(|part| lone_surrogate_escape(source, part.range, part.flags))
                {
                    return Err(format!(
                        "the string literal spells the lone surrogate `{escape}`, which CPython keeps \
                         but a comptime value cannot represent — inlining it would change the string; \
                         build it at runtime instead"
                    ));
                }
            }
            Ok(ComptimeValue::Str(s.value.to_str().to_owned()))
        }
        Expr::BooleanLiteral(b) => Ok(ComptimeValue::Bool(b.value)),
        Expr::NoneLiteral(_) => Err("None is not a valid comptime value".into()),

        // Name reference: looks up a parameter or local binding from the
        // current comptime function call frame. Free variables
        // (module-level names, including other `comptime let` bindings)
        // are intentionally rejected — comptime evaluation is hermetic,
        // so call sites must pass everything in as arguments.
        // Exception: bare type names (int, str, bool, float, bytes, etc.)
        // are recognized as `ComptimeValue::Type` values for comptime
        // types-as-values support.
        Expr::Name(n) => {
            // Check if it's a local binding first
            if let Some(val) = ctx.locals.get(n.id.as_str()) {
                return Ok(val.clone());
            }
            // Check if it's a bare type name (runtime-resolvable built-in types only).
            // `Any` is excluded because it's not a runtime builtin — emitting it without
            // importing from `typing` would cause NameError at runtime.
            match n.id.as_str() {
                "int" | "str" | "bool" | "float" | "bytes" | "None" | "type" | "object" => {
                    Ok(ComptimeValue::Type(n.id.to_string()))
                }
                _ => Err(format!(
                    "unknown name '{}' in comptime expression — only the enclosing function's \
                     parameters, locally-bound names, and runtime-resolvable built-in type names \
                     (int, str, bool, float, bytes, None, type, object) are in scope \
                     (comptime evaluation is hermetic)",
                    n.id
                )),
            }
        }

        // Unary operators: `-x`, `+x`, `not x`.
        Expr::UnaryOp(u) => {
            let operand = eval_expr(&u.operand, ctx)?;
            match (u.op, operand) {
                (ruff_python_ast::UnaryOp::USub, ComptimeValue::Int(n)) => n
                    .checked_neg()
                    .map(ComptimeValue::Int)
                    .ok_or_else(|| COMPTIME_INT_OVERFLOW("negation")),
                (ruff_python_ast::UnaryOp::USub, ComptimeValue::Float(f)) => {
                    Ok(ComptimeValue::Float(-f))
                }
                (ruff_python_ast::UnaryOp::UAdd, v @ ComptimeValue::Int(_)) => Ok(v),
                (ruff_python_ast::UnaryOp::UAdd, v @ ComptimeValue::Float(_)) => Ok(v),
                (ruff_python_ast::UnaryOp::Not, ComptimeValue::Bool(b)) => {
                    Ok(ComptimeValue::Bool(!b))
                }
                _ => Err("unary operator not supported on this comptime value".into()),
            }
        }

        // Function calls: env(), int(), str(), float(), or a registered
        // `comptime def`.
        Expr::Call(call) => eval_call(call, ctx),

        // Binary arithmetic on compile-time numerics and string concatenation.
        Expr::BinOp(b) => {
            let lhs = eval_expr(&b.left, ctx)?;
            let rhs = eval_expr(&b.right, ctx)?;
            let result = eval_binop(b.op, lhs, rhs)?;
            // A string concatenation is the one binop that grows an allocation
            // — charge its length so a doubling recursion (`grow(s + s, n)`)
            // hits the budget instead of OOM-aborting the build.
            if let ComptimeValue::Str(s) = &result {
                ctx.charge_string(s.len())?;
            }
            Ok(result)
        }

        // Comparison chains: `a < b`, `a == b`, `0 < n <= 10`. The
        // comparison is evaluated short-circuit, matching Python's
        // semantics — the first false comparator collapses the whole
        // chain to `False`.
        Expr::Compare(c) => eval_compare(c, ctx),

        // Boolean `and` / `or`: short-circuit on the first decisive
        // operand. The result of `a and b` is `b` if `a` is truthy and
        // `a` otherwise (matching Python's actual return values rather
        // than coercing to a plain bool).
        Expr::BoolOp(b) => eval_boolop(b, ctx),

        // Ternary `x if cond else y`. Condition must reduce to a Bool;
        // the other branch is only evaluated if its arm is selected,
        // matching short-circuit semantics.
        Expr::If(e) => {
            let cond = eval_expr(&e.test, ctx)?;
            match cond {
                ComptimeValue::Bool(true) => eval_expr(&e.body, ctx),
                ComptimeValue::Bool(false) => eval_expr(&e.orelse, ctx),
                _ => Err("comptime `if-expression` condition must reduce to a bool".into()),
            }
        }

        // Container literals: `[1, 2, 3]`, `(1, 2)`, `{"a": 1}`.
        // Empty containers are evaluable too — they're useful as
        // base cases (`comptime let TAGS: list[str] = []` etc.). A
        // Tuple with a single element parses through `Expr::Tuple`
        // even when written as `(x,)`.
        Expr::List(l) => {
            let mut elts = Vec::with_capacity(l.elts.len());
            for e in &l.elts {
                let v = eval_expr(e, ctx)?;
                ctx.charge_value(&v)?;
                elts.push(v);
            }
            Ok(ComptimeValue::List(elts))
        }
        Expr::Tuple(t) => {
            let mut elts = Vec::with_capacity(t.elts.len());
            for e in &t.elts {
                let v = eval_expr(e, ctx)?;
                ctx.charge_value(&v)?;
                elts.push(v);
            }
            Ok(ComptimeValue::Tuple(elts))
        }
        Expr::Dict(d) => {
            // Build with last-write-wins on duplicate keys, matching
            // Python's runtime dict semantics — `{"a": 1, "a": 2}` is
            // `{"a": 2}` at runtime and likewise here. Keeping the
            // dedup at construction time means `to_python_literal`
            // emits a literal that round-trips identically, and the
            // free `len()` correctly reports the unique-key count
            // rather than the source-pair count.
            let mut items: Vec<(ComptimeValue, ComptimeValue)> = Vec::with_capacity(d.items.len());
            for item in &d.items {
                let Some(key_expr) = item.key.as_ref() else {
                    // `**spread` in a dict literal — comptime evaluation
                    // doesn't model variadic spreads.
                    return Err(
                        "`**` dict spreading is not supported in comptime expressions".into(),
                    );
                };
                let k = eval_expr(key_expr, ctx)?;
                let v = eval_expr(&item.value, ctx)?;
                ctx.charge_value(&k)?;
                ctx.charge_value(&v)?;
                if let Some(existing) = items.iter_mut().find(|(ek, _)| values_equal(ek, &k)) {
                    existing.1 = v;
                } else {
                    items.push((k, v));
                }
            }
            Ok(ComptimeValue::Dict(items))
        }

        // Subscript: `E[0]`, `H["a"]`, `T[-1]`. Indexes list / tuple by
        // integer (with Python-style negative-from-end), dicts by any
        // comparable key. Slicing (`E[1:3]`) is not supported.
        Expr::Subscript(s) => {
            let receiver = eval_expr(&s.value, ctx)?;
            let key = eval_expr(&s.slice, ctx)?;
            eval_subscript(receiver, key)
        }

        // F-string: concatenate literal parts with the string form of
        // each interpolation. Format specs and conversion flags are not
        // supported — anyone reaching for `f"{x:>5}"` at comptime can
        // build the result with `str(...)` + `+` instead. Bare values
        // emit using the same surface as `to_python_literal` minus the
        // outer quotes, so `f"v{1}"` → `"v1"`, `f"{True}"` → `"True"`.
        Expr::FString(fs) => {
            let mut out = String::new();
            for part in fs.value.iter() {
                match part {
                    ruff_python_ast::FStringPart::Literal(lit) => {
                        out.push_str(lit.as_str());
                    }
                    ruff_python_ast::FStringPart::FString(inner) => {
                        for elem in &inner.elements {
                            match elem {
                                ruff_python_ast::InterpolatedStringElement::Literal(lit) => {
                                    out.push_str(&lit.value);
                                }
                                ruff_python_ast::InterpolatedStringElement::Interpolation(
                                    interp,
                                ) => {
                                    if interp.format_spec.is_some() {
                                        return Err(
                                            "f-string format specs are not supported in comptime \
                                             expressions"
                                                .into(),
                                        );
                                    }
                                    // `f"{expr=}"` renders the source text of
                                    // the field (`expr=`) followed by the
                                    // value's `repr` (`!s` switches to `str`).
                                    if let Some(debug) = &interp.debug_text {
                                        let v = eval_expr(&interp.expression, ctx)?;
                                        out.push_str(debug.as_str());
                                        let rendered = match interp.conversion.to_char() {
                                            None | Some('r') => comptime_repr(&v)?,
                                            Some('s') => comptime_str(&v)?,
                                            Some(_) => {
                                                return Err("f-string conversion flag `!a` is not supported in comptime expressions".into())
                                            }
                                        };
                                        out.push_str(&rendered);
                                        continue;
                                    }
                                    if interp.conversion.to_char().is_some() {
                                        return Err(
                                            "f-string conversion flags (`!r`, `!s`, `!a`) are not \
                                             supported in comptime expressions"
                                                .into(),
                                        );
                                    }
                                    let v = eval_expr(&interp.expression, ctx)?;
                                    let rendered = comptime_str(&v)?;
                                    // An interpolation copies its value, so
                                    // `f"{s}{s}"` doubles exactly like `s + s`
                                    // and is charged the same way.
                                    ctx.charge_string(rendered.len())?;
                                    out.push_str(&rendered);
                                }
                            }
                        }
                    }
                }
            }
            Ok(ComptimeValue::Str(out))
        }

        // Attribute access exists only as part of a method call —
        // `"hi".upper()` parses as Call(Attribute(StringLiteral("hi"),
        // "upper"), []). The bare `Expr::Attribute` is handed off to
        // [`eval_call`] only via the call form; outside of that
        // context, attribute access on a comptime value has no
        // meaning yet (no records, no namespaced functions).
        other => Err(format!(
            "expression is not a comptime-evaluable constant: {}",
            expr_kind_name(other)
        )),
    }
}

/// String form of a comptime value as it would appear inside an
/// f-string interpolation. Best-effort match for Python's
/// `str(int)` / `str(bool)` / `str(str)`; for `str(float)` we use
/// Rust's default float formatting, which agrees with Python on the
/// common cases but diverges on a few pathological shapes
/// (exponent rendering, `inf` / `nan` casing). Container values
/// (`list`, `tuple`, `dict`) are explicitly rejected — Python's
/// `str([1, 2, 3])` matches our literal form, but a list containing
/// strings would emit double-quoted literals here while Python emits
/// single-quoted, so we'd produce a divergent constant. Unquoted,
/// since the surrounding f-string already provides the quotes
/// (codex / copilot reviews on PR #87).
fn comptime_str(v: &ComptimeValue) -> Result<String, String> {
    match v {
        ComptimeValue::Int(n) => Ok(n.to_string()),
        ComptimeValue::Float(f) => Ok(python_float_repr(*f)),
        ComptimeValue::Str(s) => Ok(s.clone()),
        ComptimeValue::Bool(b) => Ok(if *b { "True" } else { "False" }.to_owned()),
        ComptimeValue::Type(t) => Ok(python_type_str(t)),
        ComptimeValue::List(_) | ComptimeValue::Tuple(_) | ComptimeValue::Dict(_) => Err(
            "f-string interpolation of list/tuple/dict values is not supported at comptime — \
             Python's `str([...])` uses single-quoted string repr internally and the comptime \
             literal form uses double quotes, so the two would produce different constants"
                .to_owned(),
        ),
    }
}

/// Evaluate a Python comparison chain (`a < b`, `0 < n <= 10`, …) in a
/// comptime context. Returns `Bool(true)` only when every adjacent pair
/// satisfies its operator; short-circuits on the first false comparator.
fn eval_compare(
    c: &ruff_python_ast::ExprCompare,
    ctx: &mut EvalContext<'_>,
) -> Result<ComptimeValue, String> {
    let mut prev = eval_expr(&c.left, ctx)?;
    for (op, rhs_expr) in c.ops.iter().zip(c.comparators.iter()) {
        let rhs = eval_expr(rhs_expr, ctx)?;
        let outcome = eval_cmpop(*op, &prev, &rhs)?;
        if !outcome {
            return Ok(ComptimeValue::Bool(false));
        }
        prev = rhs;
    }
    Ok(ComptimeValue::Bool(true))
}

fn eval_cmpop(
    op: ruff_python_ast::CmpOp,
    lhs: &ComptimeValue,
    rhs: &ComptimeValue,
) -> Result<bool, String> {
    use ruff_python_ast::CmpOp::*;
    match (op, lhs, rhs) {
        (Eq, a, b) => Ok(values_equal(a, b)),
        (NotEq, a, b) => Ok(!values_equal(a, b)),
        (Lt | LtE | Gt | GtE, ComptimeValue::Str(a), ComptimeValue::Str(b)) => Ok(match op {
            Lt => a < b,
            LtE => a <= b,
            Gt => a > b,
            GtE => a >= b,
            _ => unreachable!(),
        }),
        // Two integers (incl. bool) compare exactly as i64 — no lossy f64
        // round-trip (`9007199254740993 > 9007199254740992` is True, but
        // both round to the same f64). Mixed int/float fall back to f64.
        (Lt | LtE | Gt | GtE, a, b) if cmp_num_int(a).is_some() && cmp_num_int(b).is_some() => {
            let (x, y) = (cmp_num_int(a).unwrap(), cmp_num_int(b).unwrap());
            Ok(match op {
                Lt => x < y,
                LtE => x <= y,
                Gt => x > y,
                GtE => x >= y,
                _ => unreachable!(),
            })
        }
        (Lt | LtE | Gt | GtE, a, b) => match (cmp_num_f64(a), cmp_num_f64(b)) {
            (Some(x), Some(y)) => Ok(match op {
                Lt => x < y,
                LtE => x <= y,
                Gt => x > y,
                GtE => x >= y,
                _ => unreachable!(),
            }),
            _ => Err("comptime ordering comparison requires two numerics or two strings".into()),
        },
        (other, _, _) => Err(format!(
            "comparison operator `{:?}` is not supported in comptime expressions",
            other
        )),
    }
}

/// Index into a comptime list / tuple / dict by an evaluated key.
///
/// Lists and tuples are indexed by integer with Python's negative-from-end
/// semantics (`-1` is the last element). Out-of-range indices produce an
/// error so the build fails loudly rather than silently shifting.
///
/// Dicts are indexed by any value that supports `==`-equality against the
/// stored keys. A missing key is an error.
///
/// Slicing (`E[1:3]`) is not supported — comptime slicing would require
/// modelling Python's `slice` object and adds little practical value for
/// build-time constant computation.
fn eval_subscript(receiver: ComptimeValue, key: ComptimeValue) -> Result<ComptimeValue, String> {
    match (receiver, key) {
        (ComptimeValue::List(items), ComptimeValue::Int(i))
        | (ComptimeValue::Tuple(items), ComptimeValue::Int(i)) => {
            let len = items.len() as i64;
            let idx = if i < 0 { i + len } else { i };
            if idx < 0 || idx >= len {
                return Err(format!(
                    "comptime index {} is out of range for a sequence of length {}",
                    i, len
                ));
            }
            Ok(items[idx as usize].clone())
        }
        (ComptimeValue::Dict(items), k) => items
            .into_iter()
            .find_map(|(ek, v)| if values_equal(&ek, &k) { Some(v) } else { None })
            .ok_or_else(|| "comptime dict has no matching key".to_string()),
        (ComptimeValue::Str(s), ComptimeValue::Int(i)) => {
            let chars: Vec<char> = s.chars().collect();
            let len = chars.len() as i64;
            let idx = if i < 0 { i + len } else { i };
            if idx < 0 || idx >= len {
                return Err(format!(
                    "comptime index {} is out of range for a string of length {}",
                    i, len
                ));
            }
            Ok(ComptimeValue::Str(chars[idx as usize].to_string()))
        }
        (recv, _) => Err(format!(
            "comptime subscript not supported on {}",
            comptime_value_kind(&recv)
        )),
    }
}

fn comptime_value_kind(v: &ComptimeValue) -> &'static str {
    match v {
        ComptimeValue::Int(_) => "int",
        ComptimeValue::Float(_) => "float",
        ComptimeValue::Str(_) => "str",
        ComptimeValue::Bool(_) => "bool",
        ComptimeValue::List(_) => "list",
        ComptimeValue::Tuple(_) => "tuple",
        ComptimeValue::Dict(_) => "dict",
        ComptimeValue::Type(_) => "type",
    }
}

/// Numeric view of a value treating `bool` as `0`/`1` — Python's `bool` is a
/// subclass of `int`, so `True == 1` / `True < 2` must hold at comptime.
fn cmp_num_int(v: &ComptimeValue) -> Option<i64> {
    match v {
        ComptimeValue::Int(n) => Some(*n),
        ComptimeValue::Bool(b) => Some(*b as i64),
        _ => None,
    }
}
fn cmp_num_f64(v: &ComptimeValue) -> Option<f64> {
    match v {
        ComptimeValue::Int(n) => Some(*n as f64),
        ComptimeValue::Float(f) => Some(*f),
        ComptimeValue::Bool(b) => Some(*b as i64 as f64),
        _ => None,
    }
}

fn values_equal(a: &ComptimeValue, b: &ComptimeValue) -> bool {
    match (a, b) {
        (ComptimeValue::Str(x), ComptimeValue::Str(y)) => x == y,
        (ComptimeValue::Type(x), ComptimeValue::Type(y)) => x == y,
        // Containers compare structurally, like Python: element-wise for
        // lists and tuples (never across the two kinds), key/value-wise for
        // dicts regardless of insertion order.
        (ComptimeValue::List(x), ComptimeValue::List(y))
        | (ComptimeValue::Tuple(x), ComptimeValue::Tuple(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| values_equal(p, q))
        }
        (ComptimeValue::Dict(x), ComptimeValue::Dict(y)) => {
            x.len() == y.len()
                && x.iter().all(|(k, v)| {
                    y.iter()
                        .any(|(k2, v2)| values_equal(k, k2) && values_equal(v, v2))
                })
        }
        (ComptimeValue::List(_) | ComptimeValue::Tuple(_) | ComptimeValue::Dict(_), _)
        | (_, ComptimeValue::List(_) | ComptimeValue::Tuple(_) | ComptimeValue::Dict(_)) => false,
        // Numeric (int/float/bool) equality. `bool` folds into `int`
        // (`True == 1`); two integers compare exactly (no lossy f64 round-trip).
        _ => match (cmp_num_int(a), cmp_num_int(b)) {
            (Some(x), Some(y)) => x == y,
            _ => match (cmp_num_f64(a), cmp_num_f64(b)) {
                (Some(x), Some(y)) => x == y,
                _ => false,
            },
        },
    }
}

/// Evaluate Python's short-circuiting `and` / `or` with Python's actual
/// return-value semantics: `a and b` is `b` when `a` is truthy and `a`
/// otherwise; `a or b` is `a` when `a` is truthy and `b` otherwise.
/// Only Bool operands are accepted in v1 — promoting numeric or string
/// values to a truthiness rule would surprise readers.
fn eval_boolop(
    b: &ruff_python_ast::ExprBoolOp,
    ctx: &mut EvalContext<'_>,
) -> Result<ComptimeValue, String> {
    use ruff_python_ast::BoolOp::*;
    let mut last = ComptimeValue::Bool(matches!(b.op, And));
    for operand in &b.values {
        let v = eval_expr(operand, ctx)?;
        let truthy = match v {
            ComptimeValue::Bool(x) => x,
            _ => return Err("comptime `and`/`or` operands must be booleans".into()),
        };
        last = v;
        match (b.op, truthy) {
            (And, false) => return Ok(last),
            (Or, true) => return Ok(last),
            _ => {}
        }
    }
    Ok(last)
}

fn eval_call(call: &ExprCall, ctx: &mut EvalContext<'_>) -> Result<ComptimeValue, String> {
    // Method-call form: `RECEIVER.METHOD(args)`. Currently supports a
    // small set of pure string methods (`upper`, `lower`, `strip`,
    // `replace`, `split`, `startswith`, `endswith`, `len`-via-`__len__`-
    // free); the broader Python str API is intentionally narrow because
    // comptime evaluation is hermetic and every method here must be
    // determinable from inputs alone.
    if let Expr::Attribute(attr) = call.func.as_ref() {
        let receiver = eval_expr(&attr.value, ctx)?;
        return eval_method_call(receiver, attr.attr.as_str(), call, ctx);
    }

    let func_name = match call.func.as_ref() {
        Expr::Name(n) => n.id.as_str(),
        _ => return Err(
            "only simple function calls (env, int, str, float, or a `comptime def`) are valid in comptime expressions"
                .into(),
        ),
    };

    let args = &call.arguments.args;
    let keywords = &call.arguments.keywords;

    match func_name {
        "env" => eval_env_call(call, ctx),
        "int" => {
            if args.len() != 1 || !keywords.is_empty() {
                return Err("int() in comptime context takes exactly one argument".into());
            }
            match eval_expr(&args[0], ctx)? {
                ComptimeValue::Str(s) => s
                    .trim()
                    .parse::<i64>()
                    .map(ComptimeValue::Int)
                    .map_err(|_| unparsable_number(&s, "int")),
                ComptimeValue::Int(n) => Ok(ComptimeValue::Int(n)),
                // Rust's `as i64` *saturates* at `i64::MIN`/`i64::MAX` and maps
                // NaN to 0, so `int(1e30)` silently folded the constant
                // 9223372036854775807 into the build and `int(float("inf"))`
                // did the same instead of raising. A comptime value is inlined
                // as a literal, so a wrong one is baked into the artifact with
                // nothing downstream able to notice.
                ComptimeValue::Float(f) => {
                    if f.is_nan() {
                        return Err("cannot convert float NaN to integer".into());
                    }
                    if f.is_infinite() {
                        return Err("cannot convert float infinity to integer".into());
                    }
                    let truncated = f.trunc();
                    if truncated < i64::MIN as f64 || truncated > i64::MAX as f64 {
                        return Err(format!(
                            "int({f}) is out of range for a comptime integer constant"
                        ));
                    }
                    Ok(ComptimeValue::Int(truncated as i64))
                }
                ComptimeValue::Bool(b) => Ok(ComptimeValue::Int(if b { 1 } else { 0 })),
                ComptimeValue::List(_)
                | ComptimeValue::Tuple(_)
                | ComptimeValue::Dict(_)
                | ComptimeValue::Type(_) => {
                    Err("int() in comptime context cannot accept a container or type".into())
                }
            }
        }
        "float" => {
            if args.len() != 1 || !keywords.is_empty() {
                return Err("float() in comptime context takes exactly one argument".into());
            }
            match eval_expr(&args[0], ctx)? {
                ComptimeValue::Str(s) => s
                    .trim()
                    .parse::<f64>()
                    .map(ComptimeValue::Float)
                    .map_err(|_| unparsable_number(&s, "float")),
                ComptimeValue::Int(n) => Ok(ComptimeValue::Float(n as f64)),
                ComptimeValue::Float(f) => Ok(ComptimeValue::Float(f)),
                ComptimeValue::Bool(b) => Ok(ComptimeValue::Float(if b { 1.0 } else { 0.0 })),
                ComptimeValue::List(_)
                | ComptimeValue::Tuple(_)
                | ComptimeValue::Dict(_)
                | ComptimeValue::Type(_) => {
                    Err("float() in comptime context cannot accept a container or type".into())
                }
            }
        }
        "str" => {
            if args.len() != 1 || !keywords.is_empty() {
                return Err("str() in comptime context takes exactly one argument".into());
            }
            let v = eval_expr(&args[0], ctx)?;
            Ok(ComptimeValue::Str(match v {
                ComptimeValue::Str(s) => s,
                ComptimeValue::Int(n) => n.to_string(),
                // Python-faithful float string: CPython's `repr` — `str(2.0)`
                // is `"2.0"`, `str(1e16)` is `"1e+16"`, `str(1e-5)` is
                // `"1e-05"` — so the inlined constant is what the runtime
                // would have printed.
                ComptimeValue::Float(f) => python_float_repr(f),
                ComptimeValue::Bool(b) => if b { "True" } else { "False" }.into(),
                // `str(int)` is `"<class 'int'>"`; a parameterised alias
                // (`list[int]`) and `None` print as themselves.
                ComptimeValue::Type(t) => python_type_str(&t),
                // Reject `str(container)` at comptime: matching Python's
                // `str(["a"])` -> `"['a']"` (single-quoted nested strings) would
                // require a separate Python-flavoured repr serialiser, and the
                // double-quoted literal form would differ from the runtime
                // result by one character per nested string.
                ComptimeValue::List(_)
                | ComptimeValue::Tuple(_)
                | ComptimeValue::Dict(_) => {
                    return Err(
                        "str() on a container in comptime context would not match Python's runtime \
                         repr (single-quoted nested strings); fold to a literal explicitly instead"
                            .into(),
                    );
                }
            }))
        }
        "len" => {
            if args.len() != 1 || !keywords.is_empty() {
                return Err("len() in comptime context takes exactly one argument".into());
            }
            match eval_expr(&args[0], ctx)? {
                ComptimeValue::Str(s) => Ok(ComptimeValue::Int(s.chars().count() as i64)),
                ComptimeValue::List(xs) | ComptimeValue::Tuple(xs) => {
                    Ok(ComptimeValue::Int(xs.len() as i64))
                }
                // Dict items are unique-keyed at construction time (see
                // `Expr::Dict` arm in `eval_expr`), so the Vec length
                // matches Python's `len(d)`.
                ComptimeValue::Dict(items) => Ok(ComptimeValue::Int(items.len() as i64)),
                _ => Err("len() requires a str, list, tuple, or dict".into()),
            }
        }
        // Dispatch into a user-defined `comptime def` if one matches.
        _ if ctx.functions.contains_key(func_name) => {
            if !keywords.is_empty() {
                return Err(format!(
                    "comptime function '{func_name}' does not accept keyword arguments"
                ));
            }
            eval_user_comptime_call(func_name, args, ctx)
        }
        other => Err(format!(
            "function '{}' is not valid in a comptime expression; use env(), int(), str(), float(), \
             or a top-level `comptime def`",
            other
        )),
    }
}

/// Dispatch a method call on an already-evaluated comptime value.
/// Today supports a tight, pure-only subset of the Python string and
/// container APIs — every method has a deterministic value-from-value
/// contract (no I/O, no locale, no randomness). Reject everything
/// else with a generic "unsupported" message so users discover the
/// limit without combinatorial diagnostic per method name.
fn eval_method_call(
    receiver: ComptimeValue,
    method: &str,
    call: &ExprCall,
    ctx: &mut EvalContext<'_>,
) -> Result<ComptimeValue, String> {
    if !call.arguments.keywords.is_empty() {
        return Err(format!(
            "comptime method '{method}' does not accept keyword arguments"
        ));
    }
    let args: Vec<ComptimeValue> = call
        .arguments
        .args
        .iter()
        .map(|a| eval_expr(a, ctx))
        .collect::<Result<_, _>>()?;
    match (&receiver, method) {
        // ── str methods ──────────────────────────────────────────────
        (ComptimeValue::Str(s), "upper") => {
            expect_arity(method, 0, &args)?;
            Ok(ComptimeValue::Str(s.to_uppercase()))
        }
        (ComptimeValue::Str(s), "lower") => {
            expect_arity(method, 0, &args)?;
            Ok(ComptimeValue::Str(s.to_lowercase()))
        }
        // Python's `str.strip()` strips `str.isspace()` characters, which
        // include U+001C..U+001F (the information separators) that Rust's
        // `char::is_whitespace` does not.
        (ComptimeValue::Str(s), "strip") => {
            expect_arity(method, 0, &args)?;
            Ok(ComptimeValue::Str(s.trim_matches(python_isspace).to_owned()))
        }
        (ComptimeValue::Str(s), "lstrip") => {
            expect_arity(method, 0, &args)?;
            Ok(ComptimeValue::Str(
                s.trim_start_matches(python_isspace).to_owned(),
            ))
        }
        (ComptimeValue::Str(s), "rstrip") => {
            expect_arity(method, 0, &args)?;
            Ok(ComptimeValue::Str(s.trim_end_matches(python_isspace).to_owned()))
        }
        (ComptimeValue::Str(s), "replace") => {
            expect_arity(method, 2, &args)?;
            let needle = expect_str(method, &args[0])?;
            let replacement = expect_str(method, &args[1])?;
            // `replace` can grow the string (a longer replacement than needle).
            // The size of the result is computed and charged *before* it is
            // built: `s.replace("a", s)` on a 1 MiB string of `a`s asks for a
            // terabyte in one call, and charging afterwards meant the
            // allocation had already aborted the process.
            let matches = if needle.is_empty() {
                s.chars().count() + 1
            } else {
                s.matches(needle).count()
            };
            let out_len = s
                .len()
                .saturating_sub(matches.saturating_mul(needle.len()))
                .saturating_add(matches.saturating_mul(replacement.len()));
            ctx.charge_string(out_len)?;
            Ok(ComptimeValue::Str(s.replace(needle, replacement)))
        }
        (ComptimeValue::Str(s), "startswith") => {
            expect_arity(method, 1, &args)?;
            let prefix = expect_str(method, &args[0])?;
            Ok(ComptimeValue::Bool(s.starts_with(prefix)))
        }
        (ComptimeValue::Str(s), "endswith") => {
            expect_arity(method, 1, &args)?;
            let suffix = expect_str(method, &args[0])?;
            Ok(ComptimeValue::Bool(s.ends_with(suffix)))
        }
        (ComptimeValue::Str(s), "split") => {
            expect_arity(method, 1, &args)?;
            let sep = expect_str(method, &args[0])?;
            if sep.is_empty() {
                return Err("comptime str.split() requires a non-empty separator".into());
            }
            // One owned copy of every piece, plus a list slot each.
            ctx.charge_string(
                s.len()
                    .saturating_add(s.matches(sep).count().saturating_mul(COMPTIME_VALUE_OVERHEAD)),
            )?;
            let parts: Vec<ComptimeValue> = s
                .split(sep)
                .map(|p| ComptimeValue::Str(p.to_owned()))
                .collect();
            Ok(ComptimeValue::List(parts))
        }
        // N3 (2026-05-22): pair `split` with `join`. Common pattern:
        // a comptime-derived list of tags from an env var, then a
        // canonical comma-joined string to embed in a banner.
        (ComptimeValue::Str(sep), "join") => {
            expect_arity(method, 1, &args)?;
            // Accept a list or tuple of strings.
            let items: Vec<&str> = match &args[0] {
                ComptimeValue::List(xs) | ComptimeValue::Tuple(xs) => {
                    let mut strs: Vec<&str> = Vec::with_capacity(xs.len());
                    for x in xs {
                        match x {
                            ComptimeValue::Str(s) => strs.push(s.as_str()),
                            _ => {
                                return Err(
                                    "comptime str.join() requires an iterable of str — \
                                     a non-string element appeared"
                                        .into(),
                                )
                            }
                        }
                    }
                    strs
                }
                _ => {
                    return Err(
                        "comptime str.join() requires a list / tuple of str".into(),
                    )
                }
            };
            // Charged before the join allocates: a long separator between
            // many empty pieces multiplies just as `replace` does.
            let joined_len = items
                .iter()
                .map(|i| i.len())
                .fold(0usize, usize::saturating_add)
                .saturating_add(sep.len().saturating_mul(items.len().saturating_sub(1)));
            ctx.charge_string(joined_len)?;
            Ok(ComptimeValue::Str(items.join(sep)))
        }
        (ComptimeValue::Str(_), other) => Err(format!(
            "comptime str method '{other}' is not supported; available: upper, lower, strip, lstrip, rstrip, replace, startswith, endswith, split, join"
        )),

        // ── unsupported receiver ─────────────────────────────────────
        // Note: list / tuple / dict have no comptime methods. `len()`
        // is exposed as the free function in `eval_call`, matching
        // Python's `len(x)` rather than the non-Pythonic `x.len()`.
        _ => Err(format!(
            "comptime method '{method}' is not supported on this value type"
        )),
    }
}

/// CPython's `str.isspace()`: Unicode White_Space plus the information
/// separators U+001C..U+001F (bidirectional class B / S).
fn python_isspace(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// The first `\uD800`..`\uDFFF` / `\U0000D800`.. escape a (non-raw) string
/// literal part spells, read from its source text.
fn lone_surrogate_escape(
    source: &str,
    range: ruff_text_size::TextRange,
    flags: ruff_python_ast::StringLiteralFlags,
) -> Option<String> {
    if flags.prefix().is_raw() {
        return None;
    }
    let text = source.get(range.start().to_usize()..range.end().to_usize())?;
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        let (digits, width) = match bytes.get(i + 1) {
            Some(b'u') => (4, 2),
            Some(b'U') => (8, 2),
            _ => {
                // Any other escape (including `\\`) consumes two bytes.
                i += 2;
                continue;
            }
        };
        let hex = text.get(i + width..i + width + digits)?;
        if let Ok(cp) = u32::from_str_radix(hex, 16) {
            if (0xD800..=0xDFFF).contains(&cp) {
                return Some(text[i..i + width + digits].to_owned());
            }
        }
        i += width + digits;
    }
    None
}

fn expect_arity(method: &str, expected: usize, args: &[ComptimeValue]) -> Result<(), String> {
    if args.len() != expected {
        return Err(format!(
            "comptime method '{method}' expects {expected} argument(s), got {}",
            args.len()
        ));
    }
    Ok(())
}

fn expect_str<'a>(method: &str, v: &'a ComptimeValue) -> Result<&'a str, String> {
    match v {
        ComptimeValue::Str(s) => Ok(s.as_str()),
        _ => Err(format!(
            "comptime method '{method}' expects a string argument"
        )),
    }
}

/// Dispatch a call into a user-declared `comptime def` function. Binds
/// each evaluated argument to the matching parameter name in a fresh
/// scope, recurses on the body, and restores the caller's locals on
/// return. Recursion depth is capped to avoid hanging the build on a
/// definition that recurses without a base case.
fn eval_user_comptime_call(
    name: &str,
    args: &[Expr],
    ctx: &mut EvalContext<'_>,
) -> Result<ComptimeValue, String> {
    let def = ctx
        .functions
        .get(name)
        .expect("caller already checked the registry");

    if args.len() != def.params.len() {
        return Err(format!(
            "comptime function '{}' expects {} argument(s), got {}",
            def.name,
            def.params.len(),
            args.len()
        ));
    }

    if ctx.depth >= MAX_COMPTIME_DEPTH {
        return Err(format!(
            "comptime call depth exceeded {} while evaluating '{}' (recursive comptime function?)",
            MAX_COMPTIME_DEPTH, name
        ));
    }

    // Evaluate arguments in the caller's scope first; binding into the
    // callee's scope only after all args are computed avoids leaking
    // partially-bound state if one of them errors out.
    let mut evaluated = Vec::with_capacity(args.len());
    for arg in args {
        evaluated.push(eval_expr(arg, ctx)?);
    }

    // Swap in a fresh locals frame so callee parameters don't shadow the
    // caller's bindings in a way the caller can observe on return.
    let previous_locals = std::mem::take(&mut ctx.locals);
    for (param, value) in def.params.iter().zip(evaluated.into_iter()) {
        ctx.locals.insert((*param).to_owned(), value);
    }
    ctx.depth += 1;

    let result = eval_function_body(def.body, ctx);

    // Restore caller state. Must happen even when the call errors out.
    ctx.depth -= 1;
    ctx.locals = previous_locals;

    // Name the innermost call once: a deep recursion would otherwise wrap
    // the root cause in one `in comptime call to 'f': ` per frame.
    result.map_err(|e| {
        if e.starts_with("in comptime call to '") {
            e
        } else {
            format!("in comptime call to '{name}': {e}")
        }
    })
}

/// Outcome of executing a statement (or sequence) inside a comptime
/// function body: either control fell through to the next statement, or
/// the function `return`ed with a value.
enum StmtOutcome {
    Returned(ComptimeValue),
    FellThrough,
}

/// Evaluate a comptime function body and return the value it `return`ed.
/// Supported statement shapes:
///
/// - `return EXPR`,
/// - `NAME[: T] = EXPR` (with or without annotation) — binds a local,
/// - `if COND: ... elif/else: ...` — branches on a boolean condition,
/// - a leading docstring is tolerated.
///
/// Loops, exceptions, with-blocks, and class/def declarations are not
/// supported in v1; calling one is a hard error. Walking off the end of
/// the body without a `return` is also an error — a comptime function
/// must produce a value.
fn eval_function_body(body: &[Stmt], ctx: &mut EvalContext<'_>) -> Result<ComptimeValue, String> {
    let mut start = 0;
    if let Some(Stmt::Expr(e)) = body.first() {
        if matches!(e.value.as_ref(), Expr::StringLiteral(_)) {
            start = 1;
        }
    }
    match eval_stmts(&body[start..], ctx)? {
        StmtOutcome::Returned(v) => Ok(v),
        StmtOutcome::FellThrough => {
            Err("comptime function fell through without `return`ing a value".into())
        }
    }
}

fn eval_stmts(stmts: &[Stmt], ctx: &mut EvalContext<'_>) -> Result<StmtOutcome, String> {
    for stmt in stmts {
        match eval_stmt(stmt, ctx)? {
            StmtOutcome::FellThrough => continue,
            ret @ StmtOutcome::Returned(_) => return Ok(ret),
        }
    }
    Ok(StmtOutcome::FellThrough)
}

fn eval_stmt(stmt: &Stmt, ctx: &mut EvalContext<'_>) -> Result<StmtOutcome, String> {
    ctx.tick()?;
    match stmt {
        Stmt::Return(r) => {
            let Some(value) = r.value.as_deref() else {
                return Err(
                    "comptime function must `return` a value (bare `return` is not valid)".into(),
                );
            };
            Ok(StmtOutcome::Returned(eval_expr(value, ctx)?))
        }
        Stmt::Assign(a) => {
            if a.targets.len() != 1 {
                return Err("comptime function does not support multi-target assignment".into());
            }
            let Expr::Name(n) = &a.targets[0] else {
                return Err("comptime function only supports `NAME = EXPR` assignments".into());
            };
            let value = eval_expr(&a.value, ctx)?;
            ctx.locals.insert(n.id.as_str().to_owned(), value);
            Ok(StmtOutcome::FellThrough)
        }
        Stmt::AnnAssign(a) => {
            let Expr::Name(n) = a.target.as_ref() else {
                return Err(
                    "comptime function only supports `NAME[: T] = EXPR` annotated assignments"
                        .into(),
                );
            };
            let Some(rhs) = a.value.as_deref() else {
                return Err(
                    "annotated declaration inside a comptime function must have an initialiser"
                        .into(),
                );
            };
            let value = eval_expr(rhs, ctx)?;
            ctx.locals.insert(n.id.as_str().to_owned(), value);
            Ok(StmtOutcome::FellThrough)
        }
        Stmt::If(i) => {
            let cond = eval_expr(&i.test, ctx)?;
            let truthy = match cond {
                ComptimeValue::Bool(b) => b,
                _ => return Err("comptime `if` condition must reduce to a bool".into()),
            };
            if truthy {
                return eval_stmts(&i.body, ctx);
            }
            // Python's AST encodes `elif`/`else` as a list of clauses;
            // the first one with `test = None` is the `else`.
            for clause in &i.elif_else_clauses {
                match &clause.test {
                    Some(test) => {
                        let cond = eval_expr(test, ctx)?;
                        let truthy = match cond {
                            ComptimeValue::Bool(b) => b,
                            _ => {
                                return Err("comptime `elif` condition must reduce to a bool".into())
                            }
                        };
                        if truthy {
                            return eval_stmts(&clause.body, ctx);
                        }
                    }
                    None => return eval_stmts(&clause.body, ctx),
                }
            }
            Ok(StmtOutcome::FellThrough)
        }
        // Bare expression statements (other than a leading docstring,
        // which `eval_function_body` peels off before delegating here)
        // are rejected. Silently skipping them would let a body like
        // `1 / 0; return 1` produce the literal `1` at compile time
        // even though the same code emitted as a Python `def` would
        // crash at runtime — divergence between comptime constants
        // and runtime behaviour is exactly the kind of bug the
        // hermetic-evaluator contract is supposed to prevent.
        Stmt::Expr(_) => Err(
            "bare expression statement is not supported inside a comptime function body \
             (only a leading docstring is allowed)"
                .into(),
        ),
        other => Err(format!(
            "`{}` is not supported inside a comptime function body (v1 supports \
             `return`, local assignments, and `if`/`elif`/`else`)",
            stmt_kind_name(other)
        )),
    }
}

fn eval_env_call(call: &ExprCall, ctx: &mut EvalContext<'_>) -> Result<ComptimeValue, String> {
    let args = &call.arguments.args;
    let keywords = &call.arguments.keywords;
    if args.is_empty() || args.len() > 2 {
        return Err("env() requires one or two positional arguments: env(\"NAME\") or env(\"NAME\", \"default\")".into());
    }
    if !keywords.is_empty() {
        return Err("env() does not accept keyword arguments".into());
    }

    let var_name = match eval_expr(&args[0], ctx)? {
        ComptimeValue::Str(s) => s,
        _ => return Err("env() first argument must be a string literal".into()),
    };

    let current = std::env::var(&var_name).ok();
    if let Some(refusal) = ctx
        .env_policy
        .and_then(|policy| policy.refusal(&var_name, current.as_deref()))
    {
        return Err(refusal);
    }
    match current.ok_or(()) {
        Ok(val) => Ok(ComptimeValue::Str(val)),
        Err(_) => {
            if args.len() == 2 {
                // Use the default value.
                eval_expr(&args[1], ctx)
            } else {
                Err(format!(
                    "required environment variable '{}' is not set",
                    var_name
                ))
            }
        }
    }
}

/// Coerce a numeric comptime value to `f64`. Only call on `Int`/`Float`.
fn comptime_as_f64(v: &ComptimeValue) -> f64 {
    match v {
        ComptimeValue::Int(n) => *n as f64,
        ComptimeValue::Float(f) => *f,
        _ => f64::NAN,
    }
}

/// Message for a comptime integer overflow. Comptime arithmetic is evaluated
/// in 64-bit (unlike Typhon's arbitrary-precision runtime `int`), so a value
/// that exceeds `i64` can't be a build-time constant. The hint points at the
/// runtime alternative so the limitation is actionable rather than mysterious.
#[allow(non_snake_case)]
fn COMPTIME_INT_OVERFLOW(op: &str) -> String {
    format!(
        "integer overflow in comptime {op} — comptime arithmetic is 64-bit, \
         so a value this large can't be a build-time constant; compute it at \
         runtime instead (a normal `let` / `lazy let`, not `comptime let`)"
    )
}

fn eval_binop(
    op: ruff_python_ast::Operator,
    lhs: ComptimeValue,
    rhs: ComptimeValue,
) -> Result<ComptimeValue, String> {
    use ruff_python_ast::Operator::*;
    match (op, &lhs, &rhs) {
        // ── Add ──────────────────────────────────────────────────────────────
        (Add, ComptimeValue::Int(a), ComptimeValue::Int(b)) => a
            .checked_add(*b)
            .map(ComptimeValue::Int)
            .ok_or_else(|| COMPTIME_INT_OVERFLOW("addition")),
        (Add, ComptimeValue::Float(a), ComptimeValue::Float(b)) => Ok(ComptimeValue::Float(a + b)),
        (Add, ComptimeValue::Int(a), ComptimeValue::Float(b)) => {
            Ok(ComptimeValue::Float(*a as f64 + b))
        }
        (Add, ComptimeValue::Float(a), ComptimeValue::Int(b)) => {
            Ok(ComptimeValue::Float(a + *b as f64))
        }
        (Add, ComptimeValue::Str(a), ComptimeValue::Str(b)) => {
            Ok(ComptimeValue::Str(format!("{}{}", a, b)))
        }
        // ── Sub ──────────────────────────────────────────────────────────────
        (Sub, ComptimeValue::Int(a), ComptimeValue::Int(b)) => a
            .checked_sub(*b)
            .map(ComptimeValue::Int)
            .ok_or_else(|| COMPTIME_INT_OVERFLOW("subtraction")),
        (Sub, ComptimeValue::Float(a), ComptimeValue::Float(b)) => Ok(ComptimeValue::Float(a - b)),
        (Sub, ComptimeValue::Int(a), ComptimeValue::Float(b)) => {
            Ok(ComptimeValue::Float(*a as f64 - b))
        }
        (Sub, ComptimeValue::Float(a), ComptimeValue::Int(b)) => {
            Ok(ComptimeValue::Float(a - *b as f64))
        }
        // ── Mult ─────────────────────────────────────────────────────────────
        (Mult, ComptimeValue::Int(a), ComptimeValue::Int(b)) => a
            .checked_mul(*b)
            .map(ComptimeValue::Int)
            .ok_or_else(|| COMPTIME_INT_OVERFLOW("multiplication")),
        (Mult, ComptimeValue::Float(a), ComptimeValue::Float(b)) => Ok(ComptimeValue::Float(a * b)),
        (Mult, ComptimeValue::Int(a), ComptimeValue::Float(b)) => {
            Ok(ComptimeValue::Float(*a as f64 * b))
        }
        (Mult, ComptimeValue::Float(a), ComptimeValue::Int(b)) => {
            Ok(ComptimeValue::Float(a * *b as f64))
        }
        // ── Div (always produces float, matching Python `/` semantics) ────────
        (Div, ComptimeValue::Int(a), ComptimeValue::Int(b)) => {
            if *b == 0 {
                Err("division by zero in comptime division".to_string())
            } else {
                Ok(ComptimeValue::Float(*a as f64 / *b as f64))
            }
        }
        (Div, ComptimeValue::Float(a), ComptimeValue::Float(b)) => {
            if *b == 0.0 {
                Err("division by zero in comptime division".to_string())
            } else {
                Ok(ComptimeValue::Float(a / b))
            }
        }
        (Div, ComptimeValue::Int(a), ComptimeValue::Float(b)) => {
            if *b == 0.0 {
                Err("division by zero in comptime division".to_string())
            } else {
                Ok(ComptimeValue::Float(*a as f64 / b))
            }
        }
        (Div, ComptimeValue::Float(a), ComptimeValue::Int(b)) => {
            if *b == 0 {
                Err("division by zero in comptime division".to_string())
            } else {
                Ok(ComptimeValue::Float(a / *b as f64))
            }
        }
        // ── FloorDiv (`//`) — Python floors toward negative infinity ─────────
        (FloorDiv, ComptimeValue::Int(a), ComptimeValue::Int(b)) => {
            if *b == 0 {
                Err("integer division or modulo by zero in comptime floor division".to_string())
            } else {
                // Rust's `/` truncates toward zero; Python floors toward -inf.
                // `i64::MIN // -1` is the one quotient that does not fit.
                let q = a
                    .checked_div(*b)
                    .ok_or_else(|| COMPTIME_INT_OVERFLOW("floor division"))?;
                let r = a.checked_rem(*b).unwrap_or(0);
                let q = if (r != 0) && ((r < 0) != (*b < 0)) {
                    q - 1
                } else {
                    q
                };
                Ok(ComptimeValue::Int(q))
            }
        }
        (FloorDiv, _, _)
            if matches!(lhs, ComptimeValue::Int(_) | ComptimeValue::Float(_))
                && matches!(rhs, ComptimeValue::Int(_) | ComptimeValue::Float(_)) =>
        {
            let a = comptime_as_f64(&lhs);
            let b = comptime_as_f64(&rhs);
            if b == 0.0 {
                Err("float floor division by zero in comptime floor division".to_string())
            } else {
                Ok(ComptimeValue::Float(python_float_divmod(a, b).0))
            }
        }
        // ── Mod (`%`) — Python modulo, sign follows the divisor ──────────────
        (Mod, ComptimeValue::Int(a), ComptimeValue::Int(b)) => {
            if *b == 0 {
                Err("integer division or modulo by zero in comptime modulo".to_string())
            } else {
                // Python's `%` result has the same sign as the divisor.
                // (`i64::MIN % -1` overflows the machine remainder; Python
                // says 0.)
                let r = a.checked_rem(*b).unwrap_or(0);
                let r = if (r != 0) && ((r < 0) != (*b < 0)) {
                    r + b
                } else {
                    r
                };
                Ok(ComptimeValue::Int(r))
            }
        }
        (Mod, _, _)
            if matches!(lhs, ComptimeValue::Int(_) | ComptimeValue::Float(_))
                && matches!(rhs, ComptimeValue::Int(_) | ComptimeValue::Float(_)) =>
        {
            let a = comptime_as_f64(&lhs);
            let b = comptime_as_f64(&rhs);
            if b == 0.0 {
                Err("float modulo by zero in comptime modulo".to_string())
            } else {
                // Python `%` for floats: `fmod` corrected so the result takes
                // the divisor's sign (CPython's `float_rem`).
                Ok(ComptimeValue::Float(python_float_divmod(a, b).1))
            }
        }
        // ── Pow (`**`) ───────────────────────────────────────────────────────
        (Pow, ComptimeValue::Int(a), ComptimeValue::Int(b)) => {
            if *b < 0 {
                // Negative exponent → float, matching Python (CPython computes
                // `float(a) ** float(b)`, including its error cases).
                python_float_pow(*a as f64, *b as f64).map(ComptimeValue::Float)
            } else {
                let exp = u32::try_from(*b)
                    .map_err(|_| "exponent too large in comptime power".to_string())?;
                a.checked_pow(exp)
                    .map(ComptimeValue::Int)
                    .ok_or_else(|| COMPTIME_INT_OVERFLOW("power"))
            }
        }
        (Pow, _, _)
            if matches!(lhs, ComptimeValue::Int(_) | ComptimeValue::Float(_))
                && matches!(rhs, ComptimeValue::Int(_) | ComptimeValue::Float(_)) =>
        {
            let a = comptime_as_f64(&lhs);
            let b = comptime_as_f64(&rhs);
            python_float_pow(a, b).map(ComptimeValue::Float)
        }
        _ => Err(format!(
            "operator is not supported between these comptime value types: {:?} {:?} {:?}",
            op, lhs, rhs
        )),
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// CPython's `float_pow`, where it differs from IEEE `pow`: `0.0 ** -1`
/// raises `ZeroDivisionError`, a finite result that overflows raises
/// `OverflowError` (`10.0 ** 400`), and a negative base raised to a
/// non-integer power is a `complex` (`(-8.0) ** 0.5`), which no comptime
/// value can hold. Each is a build-time error rather than an inlined `inf`
/// / `nan` the program would never have seen.
fn python_float_pow(a: f64, b: f64) -> Result<f64, String> {
    if b == 0.0 {
        return Ok(1.0);
    }
    if a == 0.0 && b < 0.0 {
        return Err(
            "0.0 cannot be raised to a negative power (CPython raises ZeroDivisionError)".into(),
        );
    }
    if a.is_finite() && a < 0.0 && b.is_finite() && b != b.floor() {
        return Err(format!(
            "`{} ** {}` is a complex number in CPython, which a comptime value cannot hold",
            python_float_repr(a),
            python_float_repr(b)
        ));
    }
    let r = a.powf(b);
    if r.is_infinite() && a.is_finite() && b.is_finite() {
        return Err(format!(
            "`{} ** {}` overflows a float (CPython raises OverflowError)",
            python_float_repr(a),
            python_float_repr(b)
        ));
    }
    Ok(r)
}

/// CPython's `float_divmod`: `(a // b, a % b)` for floats. The remainder is
/// `fmod` corrected to take the divisor's sign; the quotient is derived from
/// that remainder (not from a bare `floor(a / b)`, which is off by one
/// whenever `a / b` rounds up to an integer — `7.0 // 0.1` is `69.0`, not
/// `70.0`), with `-0.0` where CPython produces it.
fn python_float_divmod(vx: f64, wx: f64) -> (f64, f64) {
    let mut modulus = vx % wx;
    let mut div = (vx - modulus) / wx;
    if modulus != 0.0 {
        if (wx < 0.0) != (modulus < 0.0) {
            modulus += wx;
            div -= 1.0;
        }
    } else {
        modulus = 0.0f64.copysign(wx);
    }
    let floordiv = if div != 0.0 {
        let mut fl = div.floor();
        if div - fl > 0.5 {
            fl += 1.0;
        }
        fl
    } else {
        0.0f64.copysign(vx / wx)
    };
    (floordiv, modulus)
}

/// CPython's `repr(float)`: the shortest round-tripping digits, a `.0` on
/// integral values, and scientific notation (`1e+16`, `1e-05`) once the
/// decimal exponent leaves `-4..16`. Mirrors the VM's formatter so `str(x)`
/// folded at comptime equals `str(x)` evaluated at runtime.
pub fn python_float_repr(x: f64) -> String {
    if x.is_nan() {
        return "nan".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if x == 0.0 {
        return if x.is_sign_negative() {
            "-0.0".into()
        } else {
            "0.0".into()
        };
    }
    let exp10 = x.abs().log10().floor() as i32;
    if !(-4..16).contains(&exp10) {
        let raw = format!("{:e}", x);
        let (mantissa, exp_str) = match raw.split_once('e') {
            Some((m, e)) => (m, e),
            None => return raw,
        };
        let exp: i32 = exp_str.parse().unwrap_or(0);
        let sign = if exp < 0 { '-' } else { '+' };
        return format!("{}e{}{:02}", mantissa, sign, exp.abs());
    }
    let s = format!("{}", x);
    if s.contains('.') || s.contains('e') || s.contains('E') {
        s
    } else {
        format!("{}.0", s)
    }
}

/// `str(T)` for a comptime type value: `<class 'int'>` for a bare class,
/// the alias text for a parameterised one (`list[int]`), `None` for `None`.
fn python_type_str(t: &str) -> String {
    if t == "None" || t.contains('[') {
        t.to_owned()
    } else {
        format!("<class '{t}'>")
    }
}

/// `repr` of a comptime value: strings gain Python's quoting (single quotes
/// unless the text contains a single quote and no double quote), everything
/// else prints as `str` does. Containers are rejected like `comptime_str`.
fn comptime_repr(v: &ComptimeValue) -> Result<String, String> {
    match v {
        ComptimeValue::Str(s) => {
            let quote = if s.contains('\'') && !s.contains('"') {
                '"'
            } else {
                '\''
            };
            let mut out = String::with_capacity(s.len() + 2);
            out.push(quote);
            for c in s.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if c == quote => {
                        out.push('\\');
                        out.push(c);
                    }
                    c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                        out.push_str(&format!("\\x{:02x}", c as u32));
                    }
                    c => out.push(c),
                }
            }
            out.push(quote);
            Ok(out)
        }
        other => comptime_str(other),
    }
}

fn python_string_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            // A raw NUL (or any other control character) in emitted source
            // is a `SyntaxError` on CPython; spell it as an escape.
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn expr_kind_name(expr: &Expr) -> &'static str {
    match expr {
        Expr::BoolOp(_) => "BoolOp",
        Expr::Named(_) => "NamedExpr",
        Expr::BinOp(_) => "BinOp",
        Expr::UnaryOp(_) => "UnaryOp",
        Expr::Lambda(_) => "Lambda",
        Expr::If(_) => "IfExp",
        Expr::Dict(_) => "Dict",
        Expr::Set(_) => "Set",
        Expr::ListComp(_) => "ListComp",
        Expr::SetComp(_) => "SetComp",
        Expr::DictComp(_) => "DictComp",
        Expr::Generator(_) => "GeneratorExp",
        Expr::Await(_) => "Await",
        Expr::Yield(_) => "Yield",
        Expr::YieldFrom(_) => "YieldFrom",
        Expr::Compare(_) => "Compare",
        Expr::Call(_) => "Call",
        Expr::FString(_) => "FString",
        Expr::TString(_) => "TString",
        Expr::StringLiteral(_) => "StringLiteral",
        Expr::BytesLiteral(_) => "BytesLiteral",
        Expr::NumberLiteral(_) => "NumberLiteral",
        Expr::BooleanLiteral(_) => "BooleanLiteral",
        Expr::NoneLiteral(_) => "NoneLiteral",
        Expr::EllipsisLiteral(_) => "EllipsisLiteral",
        Expr::Attribute(_) => "Attribute",
        Expr::Subscript(_) => "Subscript",
        Expr::Starred(_) => "Starred",
        Expr::Name(_) => "Name",
        Expr::List(_) => "List",
        Expr::Tuple(_) => "Tuple",
        Expr::Slice(_) => "Slice",
        Expr::IpyEscapeCommand(_) => "IpyEscapeCommand",
    }
}

/// Human-readable name for a `Stmt` variant. Surfaced in the comptime
/// "unsupported statement" diagnostic so the user sees "while-loop" or
/// "raise" rather than the opaque `Discriminant(...)` debug print.
fn stmt_kind_name(stmt: &Stmt) -> &'static str {
    match stmt {
        Stmt::FunctionDef(_) => "function definition",
        Stmt::ClassDef(_) => "class definition",
        Stmt::Return(_) => "return",
        Stmt::Delete(_) => "del",
        Stmt::Assign(_) => "assignment",
        Stmt::AugAssign(_) => "augmented assignment",
        Stmt::AnnAssign(_) => "annotated assignment",
        Stmt::TypeAlias(_) => "type alias",
        Stmt::For(_) => "for-loop",
        Stmt::While(_) => "while-loop",
        Stmt::If(_) => "if",
        Stmt::With(_) => "with-block",
        Stmt::Match(_) => "match",
        Stmt::Raise(_) => "raise",
        Stmt::Try(_) => "try/except",
        Stmt::Assert(_) => "assert",
        Stmt::Import(_) => "import",
        Stmt::ImportFrom(_) => "from-import",
        Stmt::Global(_) => "global",
        Stmt::Nonlocal(_) => "nonlocal",
        Stmt::Expr(_) => "expression statement",
        Stmt::Pass(_) => "pass",
        Stmt::Break(_) => "break",
        Stmt::Continue(_) => "continue",
        Stmt::IpyEscapeCommand(_) => "IPython escape command",
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};
    use tyc_syntax::preprocess::preprocess;

    /// Process-wide lock for tests that read or mutate `std::env`.
    ///
    /// Cargo runs `#[test]` functions in parallel and `std::env::set_var`
    /// / `remove_var` mutate shared global state — two tests racing on
    /// the same variable will produce flaky failures. Any test that
    /// touches the environment acquires this guard first; tests that
    /// don't touch the env are free to run in parallel as usual.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Acquire [`ENV_LOCK`], recovering from poisoning. A panic inside an
    /// env-touching test would otherwise poison the mutex and make every
    /// subsequent env test fail with `PoisonError` instead of running.
    fn lock_env() -> MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn eval(src: &str) -> (HashMap<String, ComptimeValue>, Diagnostics) {
        let prep = preprocess(src);
        let module = tyc_syntax::parse_module(&prep.python_source)
            .expect("parse failed")
            .into_syntax();
        evaluate_comptime_in_source(
            &module,
            "t.ty",
            &prep.python_source,
            &prep.comptime_bindings,
            &prep.comptime_functions,
        )
    }

    /// The text every error's primary span covers (`None` when unanchored).
    fn error_snippets(diags: &Diagnostics) -> Vec<Option<String>> {
        diags
            .errors()
            .iter()
            .map(|e| {
                let mut e = e.clone();
                let (src, span) = e.source_and_span_mut()?;
                let text = src.inner().as_str();
                Some(text[span.offset()..span.offset() + span.len()].to_owned())
            })
            .collect()
    }

    #[test]
    fn comptime_diagnostics_carry_their_source_span() {
        let src = "\
comptime def boom(n: int) -> int:
    return n // 0

comptime let A: int = 1 + boom(3)
comptime let B = 5
comptime let C: int = 2 + time.time()
";
        let (_, diags) = eval(src);
        assert_eq!(
            error_snippets(&diags),
            vec![
                Some("boom(3)".to_owned()),
                Some("B".to_owned()),
                Some("time".to_owned()),
            ],
            "{diags:?}"
        );
    }

    fn first_error(diags: &Diagnostics) -> String {
        diags
            .errors()
            .first()
            .map(|e| format!("{e:?}"))
            .unwrap_or_default()
    }

    // ── W3-10: step budget, CPython-faithful values, diagnostic anchor ──

    #[test]
    fn exponential_recursion_hits_the_step_budget_instead_of_hanging() {
        let src = "\
comptime def f(n: int) -> int:
    if n == 0:
        return 1
    return f(n - 1) + f(n - 1)

comptime let X: int = f(40)
";
        let started = std::time::Instant::now();
        let (values, diags) = eval(src);
        assert!(!values.contains_key("X"));
        assert!(first_error(&diags).contains("budget"), "{diags:?}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "the budget must stop the evaluation promptly: {:?}",
            started.elapsed()
        );
        // Ordinary recursion is untouched.
        let ok = "\
comptime def fact(n: int) -> int:
    if n == 0:
        return 1
    return n * fact(n - 1)

comptime let X: int = fact(20)
";
        let (values, diags) = eval(ok);
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(
            values.get("X"),
            Some(ComptimeValue::Int(2432902008176640000))
        ));
    }

    #[test]
    fn float_powers_cpython_raises_on_are_build_errors() {
        for (expr, needle) in [
            ("10.0 ** 400", "overflows"),
            ("2 ** 0.5 ** -1 * 10.0 ** 400", "overflows"),
            ("0.0 ** -1", "negative power"),
            ("0 ** -1", "negative power"),
            ("0.0 ** -1.5", "negative power"),
            ("(-8.0) ** 0.5", "complex"),
            ("(-8) ** 0.5", "complex"),
        ] {
            let (values, diags) = eval(&format!("comptime let F: float = {expr}\n"));
            assert!(!values.contains_key("F"), "{expr} must not inline a value");
            assert!(first_error(&diags).contains(needle), "{expr}: {diags:?}");
        }
        for (expr, want) in [
            ("(-8.0) ** 2.0", 64.0),
            ("(-2.0) ** 3", -8.0),
            ("2 ** -1", 0.5),
            ("0.0 ** 0", 1.0),
            ("10.0 ** -400", 0.0),
        ] {
            let (values, diags) = eval(&format!("comptime let F: float = {expr}\n"));
            assert!(!diags.has_errors(), "{expr}: {:?}", diags.errors());
            assert!(
                matches!(values.get("F"), Some(ComptimeValue::Float(f)) if *f == want),
                "{expr}: {:?}",
                values.get("F")
            );
        }
    }

    #[test]
    fn strip_uses_pythons_whitespace() {
        // CPython's `str.isspace()` includes U+001C..U+001F.
        let (values, diags) = eval(
            "comptime let S: str = \"a\\x1cb \\x1c\".strip()\ncomptime let L: str = \"\\x1f x\".lstrip()\n",
        );
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("S"), Some(ComptimeValue::Str(s)) if s == "a\u{1c}b"));
        assert!(matches!(values.get("L"), Some(ComptimeValue::Str(s)) if s == "x"));
    }

    #[test]
    fn lone_surrogate_literals_are_rejected_not_replaced() {
        let (values, diags) = eval("comptime let S: str = \"a\\ud800b\"\n");
        assert!(!values.contains_key("S"), "{:?}", values.get("S"));
        assert!(first_error(&diags).contains("surrogate"), "{diags:?}");
        let (_, diags) = eval("comptime let S: str = \"\\U0000DFFF\"\n");
        assert!(diags.has_errors());
        // A raw string, an escaped backslash and a real code point are fine.
        for src in [
            "comptime let S: str = r\"\\ud800\"\n",
            "comptime let S: str = \"\\\\ud800\"\n",
            "comptime let S: str = \"\\u00e9\\ufffd\"\n",
        ] {
            let (values, diags) = eval(src);
            assert!(!diags.has_errors(), "{src}: {:?}", diags.errors());
            assert!(values.contains_key("S"));
        }
    }

    #[test]
    fn substituted_literals_keep_the_initialisers_range() {
        let src = "import os\n\ncomptime let PORT: int = \"x\"\n";
        let prep = preprocess(src);
        let module = tyc_syntax::parse_module(&prep.python_source)
            .expect("parse failed")
            .into_syntax();
        let (values, _) = evaluate_comptime_in_source(
            &module,
            "t.ty",
            &prep.python_source,
            &prep.comptime_bindings,
            &prep.comptime_functions,
        );
        let original = match &module.body[1] {
            Stmt::AnnAssign(a) => a.value.as_deref().unwrap().range(),
            other => panic!("{other:?}"),
        };
        let out = substitute_comptime_literals(module, &values, &prep.comptime_functions);
        let Stmt::AnnAssign(a) = &out.body[1] else {
            panic!()
        };
        use ruff_text_size::Ranged;
        assert_eq!(a.value.as_deref().unwrap().range(), original);
        assert!(original.start().to_u32() > 0);
    }

    #[test]
    fn integer_literal_evaluated() {
        let (values, diags) = eval("comptime let PORT: int = 8080\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("PORT"), Some(ComptimeValue::Int(8080))));
    }

    #[test]
    fn runaway_string_concat_hits_the_budget_not_ooms() {
        // A doubling recursion within the depth cap would allocate terabytes;
        // the byte budget must fail the build with a diagnostic instead.
        let src = "\
comptime def grow(s: str, n: int) -> str:
    if n == 0:
        return s
    return grow(s + s, n - 1)

comptime let X: str = grow(\"aaaa\", 40)
";
        let (_values, diags) = eval(src);
        assert!(
            diags.has_errors(),
            "a runaway comptime concatenation must be rejected, not OOM"
        );
    }

    /// `replace`, `join` and container literals multiply memory without a
    /// `+`. Each must be charged *before* it allocates: these three programs
    /// used to abort `tyc check` (and the language server) with an
    /// allocation failure instead of reporting a diagnostic.
    #[test]
    fn replace_join_and_container_growth_hit_the_budget_not_oom() {
        let grow = "\
comptime def grow(s: str, n: int) -> str:
    if n == 0:
        return s
    return grow(s + s, n - 1)
";
        for tail in [
            "comptime def boom(s: str) -> str:\n    return s.replace(\"a\", s)\n\n\
             comptime let X: str = boom(grow(\"a\", 20))\n",
            "comptime def k(s: str) -> str:\n    return s.join(s.split(\"a\"))\n\n\
             comptime let X: str = k(grow(\"a\", 20))\n",
            "comptime def n(x: list[int], d: int) -> int:\n    if d == 0:\n        return 0\n\
             \x20   return n([x, x, x, x, x, x, x, x], d - 1)\n\n\
             comptime let X: int = n([], 30)\n",
        ] {
            let (_values, diags) = eval(&format!("{grow}\n{tail}"));
            assert!(diags.has_errors(), "must be rejected, not OOM:\n{tail}");
        }
    }

    /// A failed `int(...)` / `float(...)` must not quote its argument: it is
    /// usually `env(...)`, and the diagnostic goes to the terminal and CI log.
    #[test]
    fn unparsable_number_does_not_echo_the_value() {
        let msg = unparsable_number("placeholder-xyz", "int");
        assert!(!msg.contains("placeholder-xyz"), "{msg}");
        assert!(msg.contains("15-character"), "{msg}");
    }

    #[test]
    fn modest_string_concat_still_succeeds() {
        // The budget must not reject an ordinary build-time string.
        let (values, diags) = eval("comptime let S: str = \"a\" + \"b\" + \"c\"\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("S"), Some(ComptimeValue::Str(s)) if s == "abc"));
    }

    #[test]
    fn string_literal_evaluated() {
        let (values, diags) = eval("comptime let HOST: str = \"localhost\"\n");
        assert!(!diags.has_errors());
        assert!(matches!(values.get("HOST"), Some(ComptimeValue::Str(s)) if s == "localhost"));
    }

    #[test]
    fn env_with_default_uses_default_when_unset() {
        let _guard = lock_env();
        // Use a unique name that no other test sets.
        std::env::remove_var("__TYPHON_TEST_UNSET_DEFAULT__");
        let (values, diags) = eval(
            "comptime let PORT: int = int(env(\"__TYPHON_TEST_UNSET_DEFAULT__\", \"9000\"))\n",
        );
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("PORT"), Some(ComptimeValue::Int(9000))));
    }

    #[test]
    fn env_with_default_uses_env_when_set() {
        let _guard = lock_env();
        std::env::set_var("__TYPHON_TEST_SET_DEFAULT__", "4321");
        let (values, diags) =
            eval("comptime let PORT: int = int(env(\"__TYPHON_TEST_SET_DEFAULT__\", \"9000\"))\n");
        std::env::remove_var("__TYPHON_TEST_SET_DEFAULT__");
        assert!(!diags.has_errors());
        assert!(matches!(values.get("PORT"), Some(ComptimeValue::Int(4321))));
    }

    #[test]
    fn missing_required_env_is_an_error() {
        let _guard = lock_env();
        std::env::remove_var("__TYPHON_REQUIRED_TEST_UNIQUE__");
        let (_, diags) =
            eval("comptime let DB_URL: str = env(\"__TYPHON_REQUIRED_TEST_UNIQUE__\")\n");
        assert!(diags.has_errors(), "missing env var must be a build error");
    }

    fn eval_with_policy(
        src: &str,
        policy: &ComptimeEnvPolicy,
    ) -> (HashMap<String, ComptimeValue>, Diagnostics) {
        let prep = preprocess(src);
        let module = tyc_syntax::parse_module(&prep.python_source)
            .expect("parse failed")
            .into_syntax();
        evaluate_comptime_in_source_with_policy(
            &module,
            "t.ty",
            &prep.python_source,
            &prep.comptime_bindings,
            &prep.comptime_functions,
            policy,
        )
    }

    /// A credential-named variable is not readable by default — whatever
    /// the binding is called and however the key is spelled — and the
    /// refusal never quotes the value.
    #[test]
    fn comptime_env_refuses_credential_named_variables_by_default() {
        let _guard = lock_env();
        std::env::set_var(
            "TYPHON_T_AWS_SECRET_ACCESS_KEY",
            "typhon-test-placeholder-value",
        );
        let deny = ComptimeEnvPolicy::default();
        for src in [
            "comptime let REGION: str = env(\"TYPHON_T_AWS_SECRET_ACCESS_KEY\", \"\")\n",
            "comptime let REGION: str = env(\"TYPHON_T_AWS_SECRET\" + \"_ACCESS_KEY\", \"\")\n",
            "comptime let TAGS: list[str] = [env(\"TYPHON_T_AWS_SECRET_ACCESS_KEY\", \"\")]\n",
            "comptime def cfg(k: str) -> str:\n    return env(k, \"\")\n\n\
             comptime let CHANNEL: str = cfg(\"TYPHON_T_AWS_SECRET_ACCESS_KEY\")\n",
        ] {
            let (values, diags) = eval_with_policy(src, &deny);
            assert!(diags.has_errors(), "must be refused:\n{src}");
            assert!(values.is_empty(), "nothing may be inlined:\n{src}");
            let rendered = format!("{:?}", diags.errors());
            assert!(
                !rendered.contains("typhon-test-placeholder-value"),
                "{rendered}"
            );
        }
        std::env::remove_var("TYPHON_T_AWS_SECRET_ACCESS_KEY");
    }

    #[test]
    fn comptime_env_reads_a_credential_the_project_allows() {
        let _guard = lock_env();
        std::env::set_var("TYPHON_T_API_TOKEN", "abc");
        let src = "comptime let T: str = env(\"TYPHON_T_API_TOKEN\")\n";
        let listed = ComptimeEnvPolicy {
            allow_credentials: false,
            allowed: vec!["TYPHON_T_API_TOKEN".to_owned()],
            strict: false,
        };
        let blanket = ComptimeEnvPolicy {
            allow_credentials: true,
            allowed: Vec::new(),
            strict: false,
        };
        for policy in [&listed, &blanket] {
            let (values, diags) = eval_with_policy(src, policy);
            assert!(!diags.has_errors(), "{:?}", diags.errors());
            assert!(matches!(values.get("T"), Some(ComptimeValue::Str(s)) if s == "abc"));
        }
        std::env::remove_var("TYPHON_T_API_TOKEN");
    }

    /// `[env] strict`: only listed names, whatever they look like.
    #[test]
    fn comptime_env_strict_reads_only_listed_variables() {
        let _guard = lock_env();
        std::env::set_var("TYPHON_T_STRICT_PORT", "8080");
        std::env::set_var("TYPHON_T_STRICT_HOME", "/home/someone");
        let policy = ComptimeEnvPolicy {
            allow_credentials: true,
            allowed: vec!["TYPHON_T_STRICT_PORT".to_owned()],
            strict: true,
        };
        let (values, diags) = eval_with_policy(
            "comptime let PORT: int = int(env(\"TYPHON_T_STRICT_PORT\"))\n",
            &policy,
        );
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("PORT"), Some(ComptimeValue::Int(8080))));
        let (values, diags) = eval_with_policy(
            "comptime let WHO: str = env(\"TYPHON_T_STRICT_HOME\", \"\")\n",
            &policy,
        );
        assert!(diags.has_errors() && values.is_empty());
        std::env::remove_var("TYPHON_T_STRICT_PORT");
        std::env::remove_var("TYPHON_T_STRICT_HOME");
    }

    /// Ordinary configuration is unaffected by the default policy.
    #[test]
    fn comptime_env_still_reads_ordinary_variables() {
        let _guard = lock_env();
        std::env::set_var("TYPHON_T_PORT", "8080");
        std::env::set_var("TYPHON_T_TOKEN_LIMIT", "5");
        let src = "comptime let PORT: int = int(env(\"TYPHON_T_PORT\"))\n\
                   comptime let LIMIT: int = int(env(\"TYPHON_T_TOKEN_LIMIT\"))\n\
                   comptime let TAG: str = env(\"TYPHON_T_UNSET_BUILD_TAG\", \"dev\")\n";
        let (values, diags) = eval_with_policy(src, &ComptimeEnvPolicy::default());
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert_eq!(values.len(), 3);
        std::env::remove_var("TYPHON_T_PORT");
        std::env::remove_var("TYPHON_T_TOKEN_LIMIT");
    }

    /// The step budget is shared by every binding in the file.
    #[test]
    fn comptime_step_budget_is_per_file_not_per_binding() {
        let mut src = String::from(
            "comptime def f(n: int) -> int:\n    if n == 0:\n        return 1\n    return f(n - 1) + f(n - 1)\n\n",
        );
        for i in 0..40 {
            src.push_str(&format!("comptime let N{i}: int = f(40)\n"));
        }
        let started = std::time::Instant::now();
        let (_values, diags) = eval(&src);
        assert!(diags.has_errors());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "forty runaway bindings must share one budget, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn int_coercion_on_string() {
        let (values, diags) = eval("comptime let N: int = int(\"42\")\n");
        assert!(!diags.has_errors());
        assert!(matches!(values.get("N"), Some(ComptimeValue::Int(42))));
    }

    // ── Floor-division `//`, modulo `%`, power `**` (arithmetic operators) ────

    #[test]
    fn comptime_int_floor_division() {
        let (values, diags) = eval("comptime let Q: int = 17 // 5\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("Q"), Some(ComptimeValue::Int(3))));
    }

    #[test]
    fn comptime_int_modulo() {
        let (values, diags) = eval("comptime let R: int = 17 % 5\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("R"), Some(ComptimeValue::Int(2))));
    }

    #[test]
    fn comptime_int_power() {
        let (values, diags) = eval("comptime let P: int = 2 ** 10\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("P"), Some(ComptimeValue::Int(1024))));
    }

    #[test]
    fn comptime_int_floor_division_floors_toward_negative_infinity() {
        // Python: -7 // 2 == -4 (floors toward -inf, not toward zero).
        let (values, diags) = eval("comptime let Q: int = -7 // 2\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("Q"), Some(ComptimeValue::Int(-4))));
    }

    #[test]
    fn comptime_int_modulo_sign_follows_divisor() {
        // Python: -7 % 2 == 1 (result sign follows the divisor).
        let (values, diags) = eval("comptime let R: int = -7 % 2\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("R"), Some(ComptimeValue::Int(1))));
        // And 7 % -2 == -1.
        let (values, diags) = eval("comptime let R: int = 7 % -2\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("R"), Some(ComptimeValue::Int(-1))));
    }

    #[test]
    fn comptime_power_with_negative_exponent_is_float() {
        // Python: 2 ** -2 == 0.25 (negative exponent promotes to float).
        let (values, diags) = eval("comptime let F: float = 2 ** -2\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        match values.get("F") {
            Some(ComptimeValue::Float(f)) => assert!((f - 0.25).abs() < 1e-12),
            other => panic!("expected Float(0.25), got {:?}", other),
        }
    }

    #[test]
    fn comptime_power_with_float_exponent_is_float() {
        // 2 ** 0.5 == sqrt(2).
        let (values, diags) = eval("comptime let C: float = 2 ** 0.5\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        match values.get("C") {
            Some(ComptimeValue::Float(f)) => assert!((f - 2.0_f64.sqrt()).abs() < 1e-12),
            other => panic!("expected Float(sqrt 2), got {:?}", other),
        }
    }

    #[test]
    fn comptime_float_floor_division_and_modulo() {
        let (values, diags) = eval("comptime let D: float = 7.0 // 2.0\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        match values.get("D") {
            Some(ComptimeValue::Float(f)) => assert!((f - 3.0).abs() < 1e-12),
            other => panic!("expected Float(3.0), got {:?}", other),
        }
        let (values, diags) = eval("comptime let E: float = 5.5 % 2.0\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        match values.get("E") {
            Some(ComptimeValue::Float(f)) => assert!((f - 1.5).abs() < 1e-12),
            other => panic!("expected Float(1.5), got {:?}", other),
        }
    }

    #[test]
    fn comptime_float_floor_division_matches_cpython_rounding() {
        // `floor(7.0 / 0.1)` is 70.0 because the quotient rounds up to an
        // integer; CPython derives the quotient from the remainder and gets
        // 69.0 (with remainder 0.09999999999999962).
        let (values, diags) = eval("comptime let A: float = 7.0 // 0.1\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(
            matches!(values.get("A"), Some(ComptimeValue::Float(f)) if *f == 69.0),
            "{:?}",
            values.get("A")
        );
        let (values, _) = eval("comptime let E: float = 7.0 % 0.1\n");
        match values.get("E") {
            Some(ComptimeValue::Float(f)) => {
                assert!((f - 0.09999999999999962).abs() < 1e-15, "{f}")
            }
            other => panic!("{other:?}"),
        }
        let (values, _) = eval("comptime let N: float = -7.0 // 2.0\n");
        assert!(matches!(values.get("N"), Some(ComptimeValue::Float(f)) if *f == -4.0));
        let (values, _) = eval("comptime let M: float = -7.5 % 2.0\n");
        assert!(matches!(values.get("M"), Some(ComptimeValue::Float(f)) if *f == 0.5));
        let (values, _) = eval("comptime let Z: float = 4.0 % -2.0\n");
        assert!(
            matches!(values.get("Z"), Some(ComptimeValue::Float(f)) if *f == 0.0 && f.is_sign_negative())
        );
    }

    #[test]
    fn comptime_container_equality_is_structural() {
        for (src, expect) in [
            ("comptime let B: bool = [1, 2] == [1, 2]\n", true),
            ("comptime let B: bool = (1, 2) == (1, 2)\n", true),
            ("comptime let B: bool = [1, 2] == (1, 2)\n", false),
            ("comptime let B: bool = [1, 2] != [1, 3]\n", true),
            ("comptime let B: bool = {\"a\": 1} == {\"a\": 1}\n", true),
            ("comptime let B: bool = {\"a\": 1} == {\"a\": 2}\n", false),
            ("comptime let B: bool = [1, 2.0] == [1.0, 2]\n", true),
        ] {
            let (values, diags) = eval(src);
            assert!(!diags.has_errors(), "{src}: {:?}", diags.errors());
            assert!(
                matches!(values.get("B"), Some(ComptimeValue::Bool(b)) if *b == expect),
                "{src}"
            );
        }
    }

    #[test]
    fn comptime_str_of_floats_and_types_matches_cpython() {
        for (src, expect) in [
            ("comptime let C: str = str(1e16)\n", "1e+16"),
            ("comptime let C: str = str(1e15)\n", "1000000000000000.0"),
            ("comptime let C: str = str(1e-5)\n", "1e-05"),
            ("comptime let C: str = str(0.0001)\n", "0.0001"),
            (
                "comptime let C: str = str(123456789012345678.0)\n",
                "1.2345678901234568e+17",
            ),
            ("comptime let C: str = str(2.0)\n", "2.0"),
            ("comptime let C: str = str(-0.0)\n", "-0.0"),
            ("comptime let C: str = str(int)\n", "<class 'int'>"),
            (
                "comptime let C: str = f\"{1.5e20}|{str}\"\n",
                "1.5e+20|<class 'str'>",
            ),
        ] {
            let (values, diags) = eval(src);
            assert!(!diags.has_errors(), "{src}: {:?}", diags.errors());
            assert!(
                matches!(values.get("C"), Some(ComptimeValue::Str(c)) if c == expect),
                "{src}: {:?}",
                values.get("C")
            );
        }
        assert_eq!(ComptimeValue::Float(1e16).to_python_literal(), "1e+16");
        assert_eq!(
            ComptimeValue::Float(f64::INFINITY).to_python_literal(),
            "float(\"inf\")"
        );
        assert_eq!(
            ComptimeValue::Float(f64::NEG_INFINITY).to_python_literal(),
            "-float(\"inf\")"
        );
        assert_eq!(
            ComptimeValue::Float(f64::NAN).to_python_literal(),
            "float(\"nan\")"
        );
    }

    #[test]
    fn comptime_fstring_debug_specifier_renders_source_and_repr() {
        for (src, expect) in [
            ("comptime let P: str = f\"{1 + 1=}\"\n", "1 + 1=2"),
            ("comptime let P: str = f\"{'a'=}\"\n", "'a'='a'"),
            ("comptime let P: str = f\"{ 2 * 3 = }\"\n", " 2 * 3 = 6"),
            ("comptime let P: str = f\"{'x'=!s}\"\n", "'x'=x"),
        ] {
            let (values, diags) = eval(src);
            assert!(!diags.has_errors(), "{src}: {:?}", diags.errors());
            assert!(
                matches!(values.get("P"), Some(ComptimeValue::Str(p)) if p == expect),
                "{src}: {:?}",
                values.get("P")
            );
        }
    }

    #[test]
    fn comptime_int_overflow_on_negation_and_min_over_minus_one_is_an_error() {
        for src in [
            "comptime let M: int = -(-9223372036854775807 - 1)\n",
            "comptime let M: int = (-9223372036854775807 - 1) // -1\n",
        ] {
            let (_, diags) = eval(src);
            assert!(diags.has_errors(), "{src} must be an overflow error");
        }
        // `i64::MIN % -1` is 0 in Python and must not panic.
        let (values, diags) = eval("comptime let R: int = (-9223372036854775807 - 1) % -1\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("R"), Some(ComptimeValue::Int(0))));
    }

    #[test]
    fn comptime_string_with_control_characters_emits_escapes() {
        let (values, diags) = eval("comptime let R: str = \"a\\x00b\"\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        let v = values.get("R").expect("R");
        assert!(matches!(v, ComptimeValue::Str(s) if s.len() == 3));
        assert_eq!(v.to_python_literal(), "\"a\\x00b\"");
    }

    #[test]
    fn comptime_mixed_int_float_floor_division_promotes() {
        let (values, diags) = eval("comptime let D: float = 7 // 2.0\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        match values.get("D") {
            Some(ComptimeValue::Float(f)) => assert!((f - 3.0).abs() < 1e-12),
            other => panic!("expected Float(3.0), got {:?}", other),
        }
    }

    #[test]
    fn comptime_floor_division_by_zero_is_a_clean_error() {
        // A non-literal zero divisor reaches the evaluator (literal `// 0` is
        // caught earlier by `div_by_zero_literal`). Must be a diagnostic, not
        // a panic.
        let src = "\
comptime def fdiv(a: int, b: int) -> int:
    return a // b

comptime let X: int = fdiv(17, 0)
";
        let (_, diags) = eval(src);
        assert!(
            diags.has_errors(),
            "floor-division by zero must be an error"
        );
    }

    #[test]
    fn comptime_modulo_by_zero_is_a_clean_error() {
        let src = "\
comptime def m(a: int, b: int) -> int:
    return a % b

comptime let X: int = m(17, 0)
";
        let (_, diags) = eval(src);
        assert!(diags.has_errors(), "modulo by zero must be an error");
    }

    #[test]
    fn comptime_power_in_function_body() {
        let src = "\
comptime def calc(n: int) -> int:
    return (n % 3) + (n // 2) + (2 ** n)

comptime let G: int = calc(5)
";
        let (values, diags) = eval(src);
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        // (5 % 3) + (5 // 2) + (2 ** 5) == 2 + 2 + 32 == 36
        assert!(matches!(values.get("G"), Some(ComptimeValue::Int(36))));
    }

    #[test]
    fn fstring_with_comptime_values_evaluates() {
        // FINDINGS E7: f-string interpolation in comptime context was
        // rejected with "expression is not a comptime-evaluable
        // constant: FString" even though every interpolated value was
        // itself a comptime constant.
        let src = "\
comptime let APP: str = \"MyApp\"
comptime let MAJOR: int = 2
comptime let MINOR: int = 5
comptime let TITLE: str = f\"{APP} v{MAJOR}.{MINOR}\"
";
        let (values, diags) = eval(src);
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(
            matches!(values.get("TITLE"), Some(ComptimeValue::Str(s)) if s == "MyApp v2.5"),
            "TITLE should be \"MyApp v2.5\", got {:?}",
            values.get("TITLE")
        );
    }

    #[test]
    fn fstring_container_interpolation_rejected_in_comptime() {
        // Python's `str(['x'])` -> "['x']" with single-quoted strings,
        // but our literal form uses double quotes. To avoid silently
        // emitting a divergent constant, we reject container values in
        // f-string interpolation outright (codex review on PR #87).
        let src = "comptime let X: str = f\"{['x']}\"\n";
        let (_, diags) = eval(src);
        assert!(
            diags.has_errors(),
            "list interpolation should be rejected at comptime"
        );
    }

    #[test]
    fn fstring_format_spec_rejected_in_comptime() {
        // We do not (yet) emulate Python's f-string format spec at
        // comptime — `f\"{n:>5}\"` must fail explicitly rather than
        // emit a string that disagrees with the runtime form.
        let src = "comptime let X: str = f\"{42:>5}\"\n";
        let (_, diags) = eval(src);
        assert!(
            diags.has_errors(),
            "format spec should be rejected at comptime"
        );
    }

    #[test]
    fn to_python_literal_string() {
        let v = ComptimeValue::Str("hello\nworld".into());
        assert_eq!(v.to_python_literal(), "\"hello\\nworld\"");
    }

    #[test]
    fn to_python_literal_int() {
        assert_eq!(ComptimeValue::Int(42).to_python_literal(), "42");
    }

    #[test]
    fn to_python_literal_bool() {
        assert_eq!(ComptimeValue::Bool(true).to_python_literal(), "True");
        assert_eq!(ComptimeValue::Bool(false).to_python_literal(), "False");
    }

    // ── `comptime def` functions ─────────────────────────────────────────────

    #[test]
    fn comptime_function_called_from_binding_rhs() {
        let src = "\
comptime def double(n: int) -> int:
    return n * 2

comptime let SIZE: int = double(21)
";
        let (values, diags) = eval(src);
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("SIZE"), Some(ComptimeValue::Int(42))));
    }

    #[test]
    fn comptime_function_chains_with_env() {
        let _guard = lock_env();
        // `comptime def` can compose with `env()`, demonstrating that the
        // user-defined function and the built-in lookups share a single
        // evaluator scope.
        std::env::set_var("__TYPHON_COMPTIME_CHAIN__", "5");
        let src = "\
comptime def plus_one(n: int) -> int:
    return n + 1

comptime let RESULT: int = plus_one(int(env(\"__TYPHON_COMPTIME_CHAIN__\")))
";
        let (values, diags) = eval(src);
        std::env::remove_var("__TYPHON_COMPTIME_CHAIN__");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("RESULT"), Some(ComptimeValue::Int(6))));
    }

    #[test]
    fn comptime_function_two_args() {
        let src = "\
comptime def join(prefix: str, suffix: str) -> str:
    return prefix + suffix

comptime let URL: str = join(\"https://\", \"example.com\")
";
        let (values, diags) = eval(src);
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(
            matches!(values.get("URL"), Some(ComptimeValue::Str(s)) if s == "https://example.com")
        );
    }

    #[test]
    fn comptime_function_can_call_another_comptime_function() {
        let src = "\
comptime def double(n: int) -> int:
    return n * 2

comptime def quad(n: int) -> int:
    return double(double(n))

comptime let X: int = quad(3)
";
        let (values, diags) = eval(src);
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("X"), Some(ComptimeValue::Int(12))));
    }

    #[test]
    fn comptime_call_with_wrong_arity_is_an_error() {
        let src = "\
comptime def double(n: int) -> int:
    return n * 2

comptime let X: int = double(1, 2)
";
        let (_, diags) = eval(src);
        assert!(diags.has_errors(), "wrong arity must produce an error");
        let msg = format!("{:?}", diags.errors()[0]);
        assert!(
            msg.contains("expects 1 argument"),
            "expected arity error, got: {msg}"
        );
    }

    #[test]
    fn comptime_call_with_keyword_args_is_an_error() {
        let src = "\
comptime def double(n: int) -> int:
    return n * 2

comptime let X: int = double(n=2)
";
        let (_, diags) = eval(src);
        assert!(diags.has_errors());
        let msg = format!("{:?}", diags.errors()[0]);
        assert!(
            msg.contains("keyword arguments"),
            "expected keyword-arg error, got: {msg}"
        );
    }

    #[test]
    fn comptime_function_with_local_binding_supported() {
        // A local `NAME = EXPR` (or `let NAME: T = EXPR`) inside a
        // comptime function body binds in the local scope and is
        // available to subsequent statements / the return expression.
        let src = "\
comptime def thing() -> int:
    x = 1
    return x + 2

comptime let X: int = thing()
";
        let (values, diags) = eval(src);
        assert!(
            !diags.has_errors(),
            "local binding must be supported: {:?}",
            diags.errors()
        );
        assert!(matches!(values.get("X"), Some(ComptimeValue::Int(3))));
    }

    #[test]
    fn comptime_function_with_annotated_local_binding_supported() {
        let src = "\
comptime def thing() -> int:
    let x: int = 10
    return x * x

comptime let X: int = thing()
";
        let (values, diags) = eval(src);
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("X"), Some(ComptimeValue::Int(100))));
    }

    #[test]
    fn comptime_function_if_else_picks_then_branch() {
        let src = "\
comptime def clamp(n: int) -> int:
    if n > 100:
        return 100
    return n

comptime let X: int = clamp(250)
";
        let (values, diags) = eval(src);
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("X"), Some(ComptimeValue::Int(100))));
    }

    #[test]
    fn comptime_function_if_else_picks_else_branch() {
        let src = "\
comptime def clamp(n: int) -> int:
    if n > 100:
        return 100
    return n

comptime let X: int = clamp(7)
";
        let (values, diags) = eval(src);
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("X"), Some(ComptimeValue::Int(7))));
    }

    #[test]
    fn comptime_function_elif_chain() {
        let src = "\
comptime def grade(score: int) -> str:
    if score >= 90:
        return \"A\"
    elif score >= 80:
        return \"B\"
    elif score >= 70:
        return \"C\"
    else:
        return \"F\"

comptime let G1: str = grade(95)
comptime let G2: str = grade(82)
comptime let G3: str = grade(50)
";
        let (values, diags) = eval(src);
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("G1"), Some(ComptimeValue::Str(s)) if s == "A"));
        assert!(matches!(values.get("G2"), Some(ComptimeValue::Str(s)) if s == "B"));
        assert!(matches!(values.get("G3"), Some(ComptimeValue::Str(s)) if s == "F"));
    }

    #[test]
    fn comptime_ternary_if_expression() {
        let src = "\
comptime def sign(n: int) -> int:
    return 1 if n > 0 else -1

comptime let A: int = sign(7)
comptime let B: int = sign(-3)
";
        let (values, diags) = eval(src);
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("A"), Some(ComptimeValue::Int(1))));
        assert!(matches!(values.get("B"), Some(ComptimeValue::Int(-1))));
    }

    #[test]
    fn comptime_boolean_operators_short_circuit() {
        let src = "\
comptime def both(a: bool, b: bool) -> bool:
    return a and b

comptime def either(a: bool, b: bool) -> bool:
    return a or b

comptime let T1: bool = both(True, True)
comptime let T2: bool = both(True, False)
comptime let T3: bool = either(False, True)
";
        let (values, diags) = eval(src);
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("T1"), Some(ComptimeValue::Bool(true))));
        assert!(matches!(values.get("T2"), Some(ComptimeValue::Bool(false))));
        assert!(matches!(values.get("T3"), Some(ComptimeValue::Bool(true))));
    }

    #[test]
    fn comptime_function_without_return_is_an_error() {
        // A function that runs every branch without hitting `return` is
        // a hard error — the comptime binding has no value to inline.
        let src = "\
comptime def thing(n: int) -> int:
    let x: int = n + 1

comptime let X: int = thing(2)
";
        let (_, diags) = eval(src);
        assert!(diags.has_errors(), "missing return must be an error");
        let msg = format!("{:?}", diags.errors()[0]);
        assert!(msg.contains("fell through"), "got: {msg}");
    }

    #[test]
    fn comptime_function_loop_statement_rejected() {
        // Loops aren't supported in v1 — make sure the error message
        // points at the unsupported statement category rather than
        // silently producing wrong output.
        let src = "\
comptime def thing() -> int:
    for i in [1, 2, 3]:
        let x: int = i
    return 0

comptime let X: int = thing()
";
        let (_, diags) = eval(src);
        assert!(diags.has_errors(), "for-loop body must be rejected");
    }

    #[test]
    fn comptime_function_docstring_before_return_is_allowed() {
        let src = "\
comptime def thing() -> int:
    \"a tiny helper\"
    return 7

comptime let X: int = thing()
";
        let (values, diags) = eval(src);
        assert!(
            !diags.has_errors(),
            "docstring + return must be supported: {:?}",
            diags.errors()
        );
        assert!(matches!(values.get("X"), Some(ComptimeValue::Int(7))));
    }

    #[test]
    fn comptime_function_bare_expression_statement_rejected() {
        // A bare expression statement (other than a leading docstring)
        // must NOT be silently skipped at compile time — the same code
        // emitted as Python `def` would execute the expression, so
        // skipping it would let `1/0` produce a literal value at
        // build time even though the runtime call would crash.
        let src = "\
comptime def thing() -> int:
    1 / 0
    return 1

comptime let X: int = thing()
";
        let (_, diags) = eval(src);
        assert!(
            diags.has_errors(),
            "bare expression statement must be rejected, not silently skipped"
        );
        let msg = format!("{:?}", diags.errors()[0]);
        assert!(
            msg.contains("bare expression statement"),
            "expected dedicated bare-expression diagnostic, got: {msg}"
        );
    }

    #[test]
    fn comptime_function_recursion_depth_capped() {
        // A function that calls itself without a base case must terminate
        // the build with the recursion-depth diagnostic rather than
        // hanging.
        let src = "\
comptime def boom(n: int) -> int:
    return boom(n)

comptime let X: int = boom(1)
";
        let (_, diags) = eval(src);
        assert!(diags.has_errors());
        let msg = format!("{:?}", diags.errors()[0]);
        assert!(msg.contains("depth"), "expected depth error, got: {msg}");
    }

    #[test]
    fn comptime_module_level_name_is_not_in_scope() {
        // Names other than the function's own parameters are not in scope
        // inside a comptime function body — comptime evaluation is
        // hermetic. (A free reference would also be a runtime crash in
        // Python if the bound name didn't exist; failing fast at build
        // time keeps the contract clear.)
        let src = "\
comptime def use_outer() -> int:
    return outer_x

comptime let OUTER_X: int = 1
comptime let Y: int = use_outer()
";
        let (_, diags) = eval(src);
        assert!(diags.has_errors());
        let msg = format!("{:?}", diags.errors()[0]);
        assert!(msg.contains("unknown name"), "got: {msg}");
    }

    // ── #29: comptime container literals + string methods ────────────────

    #[test]
    fn comptime_list_literal_evaluated() {
        let (values, diags) = eval("comptime let TAGS: list[int] = [1, 2, 3]\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        let v = values.get("TAGS").expect("TAGS must evaluate");
        assert!(matches!(v, ComptimeValue::List(xs) if xs.len() == 3));
        assert_eq!(v.to_python_literal(), "[1, 2, 3]");
    }

    #[test]
    fn comptime_tuple_literal_evaluated() {
        let (values, diags) = eval("comptime let PAIR: tuple[int, str] = (1, \"a\")\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert_eq!(
            values.get("PAIR").map(|v| v.to_python_literal()),
            Some("(1, \"a\")".into())
        );
    }

    #[test]
    fn comptime_single_element_tuple_literal_evaluated() {
        // Python's single-element tuple shape; the to_python_literal
        // round-trip must include the trailing comma.
        let (values, diags) = eval("comptime let ONLY: tuple[int] = (1,)\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert_eq!(
            values.get("ONLY").map(|v| v.to_python_literal()),
            Some("(1,)".into())
        );
    }

    #[test]
    fn comptime_dict_literal_evaluated() {
        let (values, diags) = eval("comptime let CFG: dict[str, int] = {\"a\": 1, \"b\": 2}\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        let v = values.get("CFG").expect("CFG must evaluate");
        assert!(matches!(v, ComptimeValue::Dict(items) if items.len() == 2));
        assert_eq!(v.to_python_literal(), "{\"a\": 1, \"b\": 2}");
    }

    #[test]
    fn comptime_empty_containers_evaluated() {
        let (values, _) = eval("comptime let A: list[int] = []\n");
        assert_eq!(
            values.get("A").map(|v| v.to_python_literal()),
            Some("[]".into())
        );
        let (values, _) = eval("comptime let B: dict[str, int] = {}\n");
        assert_eq!(
            values.get("B").map(|v| v.to_python_literal()),
            Some("{}".into())
        );
    }

    #[test]
    fn comptime_nested_containers_evaluated() {
        let (values, diags) = eval("comptime let DATA: list[tuple[int, int]] = [(1, 2), (3, 4)]\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert_eq!(
            values.get("DATA").map(|v| v.to_python_literal()),
            Some("[(1, 2), (3, 4)]".into())
        );
    }

    #[test]
    fn comptime_str_upper_evaluated() {
        let (values, diags) = eval("comptime let SHOUT: str = \"hi\".upper()\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("SHOUT"), Some(ComptimeValue::Str(s)) if s == "HI"));
    }

    #[test]
    fn comptime_str_replace_evaluated() {
        let (values, diags) = eval("comptime let P: str = \"a-b-c\".replace(\"-\", \"_\")\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("P"), Some(ComptimeValue::Str(s)) if s == "a_b_c"));
    }

    #[test]
    fn comptime_str_split_returns_list() {
        let (values, diags) = eval("comptime let PARTS: list[str] = \"a,b,c\".split(\",\")\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert_eq!(
            values.get("PARTS").map(|v| v.to_python_literal()),
            Some("[\"a\", \"b\", \"c\"]".into())
        );
    }

    #[test]
    fn comptime_str_join_returns_string() {
        // Regression for N3 (2026-05-22): the natural pair of `split`
        // was missing from the comptime sandbox.
        let (values, diags) = eval(
            "comptime let TAGS: list[str] = [\"a\", \"b\", \"c\"]\n\
             comptime let CSV: str = \",\".join(TAGS)\n",
        );
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(
            values.get("CSV"),
            Some(ComptimeValue::Str(s)) if s == "a,b,c"
        ));
    }

    #[test]
    fn comptime_str_join_rejects_non_string_element() {
        let (_, diags) = eval("comptime let BAD: str = \",\".join([1, 2, 3])\n");
        assert!(diags.has_errors(), "expected an error for non-str join arg");
    }

    #[test]
    fn comptime_str_startswith_evaluated() {
        let (values, diags) = eval("comptime let IS: bool = \"hello\".startswith(\"he\")\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("IS"), Some(ComptimeValue::Bool(true))));
    }

    #[test]
    fn comptime_str_strip_chains_with_replace() {
        // Composes method calls — receiver of `.replace` is the result
        // of `.strip()`. Tests recursion through the receiver.
        let (values, diags) =
            eval("comptime let X: str = \"  hi  \".strip().replace(\"h\", \"H\")\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("X"), Some(ComptimeValue::Str(s)) if s == "Hi"));
    }

    #[test]
    fn comptime_len_on_str_and_list() {
        let (values, _) = eval("comptime let S: int = len(\"hello\")\n");
        assert!(matches!(values.get("S"), Some(ComptimeValue::Int(5))));
        let (values, _) = eval("comptime let L: int = len([1, 2, 3, 4])\n");
        assert!(matches!(values.get("L"), Some(ComptimeValue::Int(4))));
    }

    // ── #88: comptime subscript ──────────────────────────────────────────

    #[test]
    fn comptime_list_index_evaluates() {
        let (values, diags) = eval("comptime let FIRST: int = [10, 20, 30][0]\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("FIRST"), Some(ComptimeValue::Int(10))));
    }

    #[test]
    fn comptime_list_negative_index_evaluates() {
        let (values, diags) = eval("comptime let LAST: int = [10, 20, 30][-1]\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("LAST"), Some(ComptimeValue::Int(30))));
    }

    #[test]
    fn comptime_tuple_index_evaluates() {
        let (values, diags) = eval("comptime let A: int = (1, 2, 3)[1]\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("A"), Some(ComptimeValue::Int(2))));
    }

    #[test]
    fn comptime_dict_lookup_evaluates() {
        let (values, diags) = eval("comptime let V: int = {\"a\": 1, \"b\": 2}[\"a\"]\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("V"), Some(ComptimeValue::Int(1))));
    }

    #[test]
    fn comptime_str_index_evaluates() {
        let (values, diags) = eval("comptime let C: str = \"hello\"[1]\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert!(matches!(values.get("C"), Some(ComptimeValue::Str(s)) if s == "e"));
    }

    #[test]
    fn comptime_list_index_out_of_range_errors() {
        let (_, diags) = eval("comptime let X: int = [1, 2][5]\n");
        assert!(diags.has_errors(), "out-of-range index must error");
        let msg = format!("{}", diags.errors()[0]);
        assert!(msg.contains("out of range"), "got: {msg}");
    }

    #[test]
    fn comptime_dict_missing_key_errors() {
        let (_, diags) = eval("comptime let X: int = {\"a\": 1}[\"missing\"]\n");
        assert!(diags.has_errors(), "missing key must error");
    }

    #[test]
    fn comptime_unsupported_str_method_emits_error() {
        // `str.title()` isn't in the supported set. We want a clear
        // error that lists what IS supported rather than a generic
        // "expression is not comptime-evaluable".
        let (_, diags) = eval("comptime let X: str = \"hi\".title()\n");
        assert!(diags.has_errors(), "title() should not be evaluable");
        let msg = format!("{}", diags.errors()[0]);
        assert!(
            msg.contains("not supported") && msg.contains("title"),
            "expected a friendly diagnostic; got: {msg}"
        );
    }

    #[test]
    fn comptime_user_fn_returning_list_supported() {
        // Closes the loop: a user-defined comptime def can now return
        // a container, since the evaluator and the substitution
        // pipeline both handle them end-to-end.
        let src = "\
comptime def pair(a: int, b: int) -> tuple[int, int]:
    return (a, b)

comptime let P: tuple[int, int] = pair(1, 2)
";
        let (values, diags) = eval(src);
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        assert_eq!(
            values.get("P").map(|v| v.to_python_literal()),
            Some("(1, 2)".into())
        );
    }

    #[test]
    fn comptime_dict_duplicate_keys_last_write_wins() {
        // Matches Python's runtime dict semantics — duplicate keys
        // collapse to the last value. Regression for the
        // gemini-code-assist review on PR #51.
        let (values, diags) = eval("comptime let M: dict[str, int] = {\"a\": 1, \"a\": 2}\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        let v = values.get("M").expect("M must evaluate");
        // Length matches Python's `len({"a": 1, "a": 2}) == 1`.
        assert!(matches!(v, ComptimeValue::Dict(items) if items.len() == 1));
        // The kept value is the last write.
        assert_eq!(v.to_python_literal(), "{\"a\": 2}");
    }

    #[test]
    fn comptime_dict_duplicate_int_keys_dedup_too() {
        // Numeric keys dedup against `values_equal`, matching Python's
        // `{1: "a", 1.0: "b"}` -> `{1: "b"}` semantics.
        let (values, diags) = eval("comptime let M: dict[int, str] = {1: \"a\", 1: \"b\"}\n");
        assert!(!diags.has_errors(), "{:?}", diags.errors());
        let v = values.get("M").expect("M must evaluate");
        assert!(matches!(v, ComptimeValue::Dict(items) if items.len() == 1));
    }

    #[test]
    fn comptime_numeric_constants_match_cpython() {
        // str(float) keeps the `.0`; bool folds into int for == and ordering;
        // two large ints compare exactly (no lossy f64 round-trip).
        let cases = [
            ("comptime let X: str = str(2.0)\n", "X", "\"2.0\""),
            ("comptime let X: str = str(2.5)\n", "X", "\"2.5\""),
            ("comptime let X: bool = True == 1\n", "X", "True"),
            ("comptime let X: bool = True < 2\n", "X", "True"),
            ("comptime let X: bool = 0 == False\n", "X", "True"),
        ];
        for (src, name, expected) in cases {
            let (vals, diags) = eval(src);
            assert!(
                !diags.has_errors(),
                "{src} should fold cleanly: {:?}",
                diags.errors()
            );
            let got = vals.get(name).expect("binding folded").to_python_literal();
            assert_eq!(got, expected, "for `{src}`");
        }
    }

    #[test]
    fn comptime_str_on_container_is_rejected() {
        // Python's `str(["a"])` -> `"['a']"` (single-quoted nested
        // string) doesn't match our double-quoted `to_python_literal`,
        // so reject rather than silently producing a value that would
        // contradict the same expression's runtime result. Regression
        // for the Copilot review on PR #51.
        let (_, diags) = eval("comptime let S: str = str([\"a\"])\n");
        assert!(diags.has_errors(), "str(container) must error");
        let msg = format!("{}", diags.errors()[0]);
        assert!(
            msg.contains("str()") && msg.contains("container"),
            "expected the dedicated diagnostic; got: {msg}"
        );
    }

    #[test]
    fn comptime_method_call_on_list_is_rejected() {
        // `.len()` on a list isn't a Python method — `len()` is the
        // free function instead. Regression for the gemini-code-assist
        // / Copilot reviews on PR #51.
        let (_, diags) = eval("comptime let N: int = [1, 2, 3].len()\n");
        assert!(diags.has_errors(), ".len() on list must error");
        let msg = format!("{}", diags.errors()[0]);
        assert!(
            msg.contains("not supported"),
            "expected the 'not supported' diagnostic; got: {msg}"
        );
    }
}

// ── Purity analysis ───────────────────────────────────────────────────────────

/// Which cache decorator the desugarer puts on a memoised function (see
/// [`PurityFinding::cache_decision`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheKind {
    /// An explicit `@memo` / `@pure(memo=True)`: `@functools.cache`.
    Explicit,
    /// A silent optimisation (`auto-memoise`, `pgo-memoise`, `-O`): a
    /// bounded, typed `@functools.lru_cache` (`tyc_desugar`'s
    /// `AUTO_MEMOISE_MAXSIZE`) — typed so `1`, `1.0` and `True` never share
    /// an entry, and bounded so a cache keyed on, say, every document a
    /// process renders cannot retain them all for the life of the process.
    Auto,
}

/// Outcome of [`analyse_purity`] for one function.
#[derive(Debug, Clone)]
pub struct PurityFinding {
    /// Function name (for diagnostics).
    pub name: String,
    /// `true` if the user asked the analyser to verify purity (`@pure` / `@memo`
    /// / `@pure(memo=True)`).
    pub declared_pure: bool,
    /// `true` if the user opted into memoisation alongside the purity check
    /// (`@memo`, `@pure(memo=True)`, or the project-wide auto-memoise toggle).
    pub memoise: bool,
    /// `true` only for an explicit `@memo` / `@pure(memo=True)`: the author
    /// asked for this function to be cached. `memoise` alone may come from
    /// `auto-memoise` / `-O`, where caching is a silent optimisation that
    /// must not change what the program prints — so a plain `@pure` (a
    /// purity claim, not a cacheability claim) under `-O` is held to the
    /// same cache-safety proof as any inferred candidate.
    pub explicit_memo: bool,
    /// Empty when nothing in the body is *provably* impure; otherwise the
    /// first proven violation — I/O, a clock or entropy read, `raise`, a
    /// mutation of module state or of an argument, a read of `mut` module
    /// state, or a call to a helper known to be impure. This is what an
    /// explicit `@pure` / `@memo` reports as `tyc::impure_pure_fn`.
    pub violation: Option<String>,
    /// Empty when every call and read in the body is *provably* pure;
    /// otherwise the first thing the analyser could not prove either way —
    /// a method on a value of unknown type, a call into a module outside the
    /// pure allow-list, a read of a module binding that may be mutated
    /// elsewhere. Never a diagnostic: an explicit `@pure` trusts the author
    /// here, but the silent optimisation paths (`auto-memoise`,
    /// `pgo-memoise`, `auto-parallel`) require [`Self::is_provably_pure`].
    pub unproven: Option<String>,
    /// Set when the declared return type is, or may be, a mutable or lazy
    /// value — `list[...]`, `dict[...]`, an `Iterator`, a non-frozen class,
    /// or no annotation at all. A shared cache would hand every caller the
    /// same object, so the silent memoisation paths never cache such a
    /// function; an explicit `@memo` still does (the author asked for it).
    pub unshareable_return: Option<String>,
    /// Set when a parameter's annotation is not a provably hashable and
    /// immutable type. A cache keyed on a mutable argument returns stale
    /// results once the caller mutates it, so the silent memoisation paths
    /// skip the function; an explicit `@memo` is only refused the
    /// known-unhashable containers (`list` / `dict` / `set` / `bytearray`).
    pub uncacheable_params: Option<String>,
    /// Byte span of the `def` name (for diagnostic placement).
    pub span: (usize, usize),
}

impl PurityFinding {
    /// `true` when the body is provably pure: nothing impure was found *and*
    /// nothing was left unproven.
    pub fn is_provably_pure(&self) -> bool {
        self.violation.is_none() && self.unproven.is_none()
    }

    /// `true` when a silent optimisation (`auto-memoise`, `pgo-memoise`) may
    /// wrap the function in `@functools.cache`: provably pure, hashable and
    /// immutable parameters, and an immutable return value.
    pub fn auto_cacheable(&self) -> bool {
        self.is_provably_pure()
            && self.unshareable_return.is_none()
            && self.uncacheable_params.is_none()
    }

    /// How (and whether) the desugarer should cache this function:
    ///
    /// - an explicit `@memo` / `@pure(memo=True)` is honoured once nothing
    ///   provably impure was found ([`CacheKind::Explicit`], an unbounded
    ///   `functools.cache`, as documented);
    /// - any other memoise request — `auto-memoise`, `-O`, or a plain
    ///   `@pure` under either — needs the full silent-path proof of
    ///   [`Self::auto_cacheable`] ([`CacheKind::Auto`], a bounded, typed
    ///   `functools.lru_cache`).
    pub fn cache_decision(&self) -> Option<CacheKind> {
        if self.explicit_memo {
            self.violation.is_none().then_some(CacheKind::Explicit)
        } else if self.memoise && self.auto_cacheable() {
            Some(CacheKind::Auto)
        } else {
            None
        }
    }

    /// `true` when the optimiser may treat *calls* to the function as
    /// side-effect-free (the `auto-parallel` callee set). An explicit
    /// `@pure` / `@memo` is trusted once nothing provably impure is found;
    /// an inferred candidate must be provably pure.
    pub fn callable_as_pure(&self) -> bool {
        if self.declared_pure {
            self.violation.is_none()
        } else {
            self.is_provably_pure()
        }
    }
}

/// Walk every top-level function in `module` and report on its purity status.
///
/// `auto_memoise` is the value of `[strictness] auto-memoise` from the project
/// `typhon.toml` (defaulting to `false`). When `true`, every pure function is
/// treated as if the user had written `@memo` so the desugarer emits a cache
/// decorator.
///
/// This entry point knows nothing about `class NAME frozen:` markers (the
/// preprocessor strips them before parsing), so every user class counts as
/// mutable for the return / parameter cache-safety checks. The build pipeline
/// uses [`analyse_purity_with`] and passes the frozen class names through.
pub fn analyse_purity(module: &ModModule, auto_memoise: bool) -> Vec<PurityFinding> {
    analyse_purity_with(module, auto_memoise, &HashSet::new())
}

/// [`analyse_purity`] with the set of `frozen` user classes, which count as
/// immutable (and hashable) for the cache-safety checks.
pub fn analyse_purity_with(
    module: &ModModule,
    auto_memoise: bool,
    frozen_classes: &HashSet<String>,
) -> Vec<PurityFinding> {
    let mut out = Vec::new();
    // Phase 1: collect a module-scope view that purity decisions depend
    // on: the module-level bindings and how mutable each one is, the class
    // names (pure constructors) and which of them are immutable, the
    // user-defined functions and whether each is declared pure, and the
    // import aliases so a callee can be resolved to its module path.
    let scope = ModuleScope::collect(&module.body, frozen_classes);
    let callees = analyse_stmts(
        &module.body,
        &scope,
        auto_memoise,
        &mut out,
        /*async_context=*/ false,
    );
    propagate_transitive_purity(&mut out, &callees);
    out
}

/// A function is only *provably* pure when every module function it calls
/// (or passes around as a value) is provably pure too, and it is not
/// recursive. The per-function walk trusts a `@pure` callee's declaration;
/// this pass withdraws the proof — as `unproven`, never as a violation, so
/// no diagnostic changes — from any function whose callee's own check was
/// inconclusive, and from every function on a call cycle: a cache wrapper
/// adds C-stack depth to each recursive frame, so recursion that runs fine
/// uncached can raise `RecursionError` once cached.
fn propagate_transitive_purity(findings: &mut [PurityFinding], callees: &[HashSet<String>]) {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Visiting,
        Done(bool),
    }
    let index: HashMap<String, usize> = findings
        .iter()
        .enumerate()
        .map(|(i, f)| (f.name.clone(), i))
        .collect();
    let mut state: Vec<Option<State>> = vec![None; findings.len()];
    // Per-function reason when the transitive proof fails.
    let mut reasons: Vec<Option<String>> = vec![None; findings.len()];

    fn visit(
        i: usize,
        findings: &[PurityFinding],
        callees: &[HashSet<String>],
        index: &HashMap<String, usize>,
        state: &mut Vec<Option<State>>,
        reasons: &mut Vec<Option<String>>,
    ) -> bool {
        match state[i] {
            Some(State::Done(ok)) => return ok,
            Some(State::Visiting) => return false,
            None => {}
        }
        state[i] = Some(State::Visiting);
        let mut ok = findings[i].is_provably_pure();
        if ok {
            let mut deps: Vec<&String> = callees[i].iter().collect();
            deps.sort();
            for dep in deps {
                let Some(&j) = index.get(dep) else {
                    // Not analysed (not declared pure): the walk has already
                    // reported the call itself.
                    continue;
                };
                let dep_ok = if state[j] == Some(State::Visiting) {
                    reasons[i] = Some(if j == i {
                        format!(
                            "`{}` is recursive — a cache wrapper adds stack depth to every \
                             recursive frame, so the analyser never caches it silently",
                            findings[i].name
                        )
                    } else {
                        format!(
                            "`{}` is mutually recursive with `{dep}` — a cache wrapper adds \
                             stack depth to every recursive frame",
                            findings[i].name
                        )
                    });
                    false
                } else {
                    let r = visit(j, findings, callees, index, state, reasons);
                    if !r && reasons[i].is_none() {
                        reasons[i] = Some(format!(
                            "calls `{dep}`, which is not provably pure or cache-safe to inline \
                             into a cached result"
                        ));
                    }
                    r
                };
                if !dep_ok {
                    ok = false;
                    break;
                }
            }
        }
        state[i] = Some(State::Done(ok));
        ok
    }

    for i in 0..findings.len() {
        visit(i, findings, callees, &index, &mut state, &mut reasons);
    }
    for (i, f) in findings.iter_mut().enumerate() {
        if f.is_provably_pure() && state[i] == Some(State::Done(false)) {
            f.unproven = reasons[i]
                .take()
                .or_else(|| Some("depends on a function that is not provably pure".to_owned()));
        }
    }
}

/// Names of the classes whose `class` keyword sits on one of the marker
/// line starts (the `frozen_class_lines` of the preprocessor, converted to
/// byte offsets with [`tyc_syntax::preprocess::line_byte_starts`]). Mirrors
/// the desugarer's marker matching: a marker covers a class when its offset
/// lies in `[class_start, name_start)`, i.e. on the line of the `class`
/// keyword even when decorators precede it.
pub fn class_names_at_marker_starts(module: &ModModule, starts: &[u32]) -> HashSet<String> {
    let mut out = HashSet::new();
    if starts.is_empty() {
        return out;
    }
    let mut sorted: Vec<u32> = starts.to_vec();
    sorted.sort_unstable();
    for stmt in &module.body {
        if let Stmt::ClassDef(c) = stmt {
            let class_start = c.range.start().to_u32();
            let name_start = c.name.range.start().to_u32();
            let covered = sorted.partition_point(|&off| off < class_start)
                != sorted.partition_point(|&off| off < name_start);
            if covered {
                out.insert(c.name.as_str().to_owned());
            }
        }
    }
    out
}

/// How a module-level binding may change after the module is loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModuleState {
    /// `mut`, rebound, augmented, declared `global` somewhere, or bound by a
    /// module-level loop: reading it makes a result depend on *when* the
    /// call happens.
    Mutable,
    /// A single `let` binding whose declared (or literal) type is immutable:
    /// safe to read.
    Immutable,
    /// A single `let` binding whose value could still be mutated in place
    /// elsewhere (a `list`, a mutable dataclass, an unannotated call result).
    Opaque,
}

/// Snapshot of the module surface that purity decisions need to consult.
#[derive(Debug, Default)]
struct ModuleScope {
    /// Names bound at module level by any assignment form. A pure function
    /// is allowed to *read* these (subject to `bindings`) but not to mutate
    /// them via attribute or subscript writes (`MODULE_LIST.append(x)` /
    /// `MODULE_DICT[k] = v`).
    module_names: Vec<String>,
    /// Mutability classification of each module-level binding.
    bindings: HashMap<String, ModuleState>,
    /// Module-level bindings whose value is provably a builtin type, keyed
    /// to the type head (`str`, `int`, `tuple`, ...). Lets `SEP.join(...)`
    /// on a `let SEP: str` count as a pure builtin method call.
    builtin_typed: HashMap<String, String>,
    /// Class names declared at module level. Class names are treated as
    /// pure callables (the default `@dataclass(slots=True)` emission has
    /// no side effects).
    class_names: Vec<String>,
    /// Module-level classes whose instances are *deeply* immutable: enums,
    /// and `frozen` classes / `NamedTuple`s / `@dataclass(frozen=True)`
    /// whose every field is itself deeply immutable (a `frozen` class with
    /// a `list` field hands every caller of a cached function the same
    /// list).
    immutable_classes: HashSet<String>,
    /// Module-level enum classes (members are singletons and cannot be
    /// reassigned).
    enum_classes: HashSet<String>,
    /// Module-level `frozen` dataclasses whose instances are sound cache
    /// keys: no custom `__eq__` / `__hash__`, and every field a value whose
    /// equality implies indistinguishability (see
    /// [`ModuleScope::annotation_is_cache_key`]).
    key_safe_classes: HashSet<String>,
    /// Module-level classes whose construction provably runs no user code:
    /// no hand-written `__init__` / `__post_init__` / `__new__` /
    /// `__setattr__`, no foreign base, no metaclass, no impure default
    /// factory.
    pure_ctor_classes: HashSet<String>,
    /// Every name bound at module top level (classes, functions,
    /// assignments, imports), so a builtin type name the module shadows is
    /// not trusted as the builtin.
    top_level_bound: HashSet<String>,
    /// User-defined function name → whether the function is itself declared
    /// pure (`@pure` / `@memo` / `@pure(memo=True)` / auto-memoise). When
    /// a `@pure` function calls another module-defined function, the callee
    /// must also be in this map with `true` to satisfy transitive purity.
    user_functions: HashMap<String, bool>,
    /// Import alias → dotted module path (`import numpy as np` → `np: numpy`,
    /// `from datetime import datetime` → `datetime: datetime.datetime`).
    /// Relative imports map to a `.`-prefixed path that no allow-list
    /// matches, so calls through them are never provably pure.
    imports: HashMap<String, String>,
}

impl ModuleScope {
    fn collect(body: &[Stmt], frozen_classes: &HashSet<String>) -> Self {
        let mut s = Self::default();
        let shadowed_markers = user_bound_marker_names(body);
        // Imports and top-level names first: resolving a type name in an
        // annotation needs both. Then classes: annotation immutability
        // below needs to know them.
        s.collect_imports_and_names(body);
        for stmt in body {
            if let Stmt::ClassDef(c) = stmt {
                s.class_names.push(c.name.as_str().to_owned());
            }
        }
        s.classify_classes(body, frozen_classes);
        // Rebinding evidence anywhere in the module: `global NAME` inside a
        // function, a module-level `+=`, a second assignment, a loop target.
        let mut rebound: HashSet<String> = HashSet::new();
        let mut assigned_once: HashSet<String> = HashSet::new();
        let mut note_binding = |name: &str, rebound: &mut HashSet<String>| {
            if !assigned_once.insert(name.to_owned()) {
                rebound.insert(name.to_owned());
            }
        };
        collect_global_declarations(body, &mut rebound);
        for stmt in body {
            match stmt {
                Stmt::Assign(a) => {
                    for t in &a.targets {
                        let mut _names = Vec::new();
                        bound_names_in_target(t, &mut _names);
                        for name in _names {
                            note_binding(name, &mut rebound);
                            if a.mutability == Some(ruff_python_ast::Mutability::Mut) {
                                rebound.insert(name.to_owned());
                            }
                        }
                    }
                }
                Stmt::AnnAssign(a) => {
                    if let Expr::Name(n) = a.target.as_ref() {
                        note_binding(n.id.as_str(), &mut rebound);
                        if a.mutability == Some(ruff_python_ast::Mutability::Mut) {
                            rebound.insert(n.id.as_str().to_owned());
                        }
                    }
                }
                Stmt::AugAssign(a) => {
                    if let Expr::Name(n) = a.target.as_ref() {
                        rebound.insert(n.id.as_str().to_owned());
                    }
                }
                Stmt::For(f) => {
                    let mut _names = Vec::new();
                    bound_names_in_target(&f.target, &mut _names);
                    for name in _names {
                        rebound.insert(name.to_owned());
                    }
                }
                Stmt::With(w) => {
                    for item in &w.items {
                        if let Some(v) = &item.optional_vars {
                            let mut _names = Vec::new();
                            bound_names_in_target(v, &mut _names);
                            for name in _names {
                                rebound.insert(name.to_owned());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        for stmt in body {
            match stmt {
                Stmt::Assign(a) => {
                    let value_head = builtin_head_of_value(&a.value);
                    let immutable = value_is_immutable_literal(&a.value);
                    for t in &a.targets {
                        if let Expr::Name(n) = t {
                            let name = n.id.as_str();
                            s.module_names.push(name.to_owned());
                            let state = if rebound.contains(name) {
                                ModuleState::Mutable
                            } else if immutable {
                                ModuleState::Immutable
                            } else {
                                ModuleState::Opaque
                            };
                            s.bindings.insert(name.to_owned(), state);
                            if let Some(head) = value_head {
                                s.builtin_typed.insert(name.to_owned(), head.to_owned());
                            }
                        }
                    }
                }
                Stmt::AnnAssign(a) => {
                    if let Expr::Name(n) = a.target.as_ref() {
                        let name = n.id.as_str();
                        s.module_names.push(name.to_owned());
                        let state = if rebound.contains(name) {
                            ModuleState::Mutable
                        } else if s.annotation_is_constant(&a.annotation) {
                            ModuleState::Immutable
                        } else {
                            ModuleState::Opaque
                        };
                        s.bindings.insert(name.to_owned(), state);
                        if let Some(head) = annotation_builtin_head(&a.annotation) {
                            s.builtin_typed.insert(name.to_owned(), head.to_owned());
                        }
                    }
                }
                Stmt::FunctionDef(f) => {
                    let (declared, _) = decorator_intent(&f.decorator_list, &shadowed_markers);
                    s.user_functions
                        .insert(f.name.as_str().to_owned(), declared);
                }
                _ => {}
            }
        }
        s
    }

    /// Fill `imports` and `top_level_bound`.
    fn collect_imports_and_names(&mut self, body: &[Stmt]) {
        for stmt in body {
            match stmt {
                Stmt::Import(i) => {
                    for alias in &i.names {
                        let full = alias.name.as_str();
                        match &alias.asname {
                            Some(asname) => {
                                self.imports
                                    .insert(asname.as_str().to_owned(), full.to_owned());
                                self.top_level_bound.insert(asname.as_str().to_owned());
                            }
                            None => {
                                // `import a.b` binds `a`, which resolves to
                                // the `a` package.
                                let head = full.split('.').next().unwrap_or(full);
                                self.imports.insert(head.to_owned(), head.to_owned());
                                self.top_level_bound.insert(head.to_owned());
                            }
                        }
                    }
                }
                Stmt::ImportFrom(i) => {
                    let base = match (&i.module, i.level) {
                        (Some(m), 0) => m.as_str().to_owned(),
                        (Some(m), _) => format!(".{}", m.as_str()),
                        (None, _) => ".".to_owned(),
                    };
                    for alias in &i.names {
                        let name = alias.name.as_str();
                        if name == "*" {
                            continue;
                        }
                        let bound = alias.asname.as_ref().map(|a| a.as_str()).unwrap_or(name);
                        self.imports
                            .insert(bound.to_owned(), format!("{base}.{name}"));
                        self.top_level_bound.insert(bound.to_owned());
                    }
                }
                Stmt::ClassDef(c) => {
                    self.top_level_bound.insert(c.name.as_str().to_owned());
                }
                Stmt::FunctionDef(f) => {
                    self.top_level_bound.insert(f.name.as_str().to_owned());
                }
                Stmt::Assign(a) => {
                    for t in &a.targets {
                        let mut _names = Vec::new();
                        bound_names_in_target(t, &mut _names);
                        self.top_level_bound.extend(_names.into_iter().map(|s| s.to_owned()));
                    }
                }
                Stmt::AnnAssign(a) => {

                    let mut _names = Vec::new();
                    bound_names_in_target(&a.target, &mut _names);
                    self.top_level_bound.extend(_names.into_iter().map(|s| s.to_owned()));
                }
                _ => {}
            }
        }
    }

    /// What a type expression's head names: a builtin, a resolved stdlib /
    /// third-party path, a module class, or nothing provable. A user class
    /// called `Path`, `Flag`, `Decimal` or `date` is *not* the stdlib type.
    fn type_ref(&self, head: &Expr) -> TypeRef {
        match head {
            Expr::Name(n) => {
                let name = n.id.as_str();
                if self.class_names.iter().any(|c| c == name) {
                    return TypeRef::User(name.to_owned());
                }
                if let Some(full) = self.imports.get(name) {
                    return TypeRef::Path(normalise_type_path(full));
                }
                if self.top_level_bound.contains(name) {
                    return TypeRef::Unknown;
                }
                if is_builtin_type_name(name) {
                    return TypeRef::Builtin(name.to_owned());
                }
                // Typing constructs and Typhon prelude names usable without
                // an import.
                match name {
                    "Literal" | "LiteralString" | "Never" | "NoReturn" | "Optional" | "Union"
                    | "Annotated" | "Final" | "ClassVar" | "Callable" | "Tuple" | "FrozenSet"
                    | "Type" | "Generic" | "NamedTuple" | "Any" => {
                        TypeRef::Path(format!("typing.{name}"))
                    }
                    "Result" | "Ok" | "Err" => TypeRef::Path(format!("typhon.{name}")),
                    _ => TypeRef::Unknown,
                }
            }
            Expr::Attribute(_) => {
                let Some(raw) = dotted_path(head) else {
                    return TypeRef::Unknown;
                };
                let root = raw.split('.').next().unwrap_or("");
                if self.imports.contains_key(root) {
                    return TypeRef::Path(normalise_type_path(&self.resolve_path(&raw)));
                }
                // The `enum NAME:` keyword lowers to `class NAME(enum.Enum)`
                // before `import enum` is injected at emit time.
                if root == "enum" && !self.top_level_bound.contains("enum") {
                    return TypeRef::Path(raw);
                }
                TypeRef::Unknown
            }
            Expr::Subscript(sub) => self.type_ref(&sub.value),
            Expr::StringLiteral(lit) => {
                // A quoted forward reference to a module class.
                let text = lit.value.to_str().trim();
                if self.class_names.iter().any(|c| c == text) {
                    TypeRef::User(text.to_owned())
                } else {
                    TypeRef::Unknown
                }
            }
            _ => TypeRef::Unknown,
        }
    }

    /// `true` when values of the annotated type are deeply immutable, so a
    /// cache may hand the same object to every caller. Unknown heads (user
    /// classes that are not deeply immutable, `Any`, `object`, protocols,
    /// containers, callables) are `false`.
    fn annotation_is_immutable(&self, ann: &Expr) -> bool {
        self.annotation_is_immutable_in(ann, &self.immutable_classes, true)
    }

    /// [`Self::annotation_is_immutable`], minus `Decimal`: a module binding
    /// whose value is read and computed with inside a pure body must not
    /// depend on ambient state, and every `Decimal` operation reads the
    /// thread's current context.
    fn annotation_is_constant(&self, ann: &Expr) -> bool {
        self.annotation_is_immutable_in(ann, &self.immutable_classes, false)
    }

    fn annotation_is_immutable_in(
        &self,
        ann: &Expr,
        immutable_classes: &HashSet<String>,
        allow_decimal: bool,
    ) -> bool {
        let rec = |a: &Expr| self.annotation_is_immutable_in(a, immutable_classes, allow_decimal);
        match ann {
            Expr::NoneLiteral(_)
            | Expr::EllipsisLiteral(_)
            | Expr::NumberLiteral(_)
            | Expr::BooleanLiteral(_)
            | Expr::BytesLiteral(_) => true,
            Expr::BinOp(b) if matches!(b.op, ruff_python_ast::Operator::BitOr) => {
                rec(&b.left) && rec(&b.right)
            }
            Expr::Name(_) | Expr::Attribute(_) | Expr::StringLiteral(_) => {
                match self.type_ref(ann) {
                    TypeRef::Builtin(b) => matches!(
                        b.as_str(),
                        "int"
                            | "float"
                            | "str"
                            | "bool"
                            | "bytes"
                            | "complex"
                            | "range"
                            | "tuple"
                            | "frozenset"
                            | "frozendict"
                    ),
                    TypeRef::User(c) => immutable_classes.contains(&c),
                    TypeRef::Path(p) => {
                        (allow_decimal || p != "decimal.Decimal") && stdlib_type_is_immutable(&p)
                    }
                    TypeRef::Unknown => false,
                }
            }
            Expr::Subscript(sub) => {
                let args: Vec<&Expr> = match sub.slice.as_ref() {
                    Expr::Tuple(t) => t.elts.iter().collect(),
                    other => vec![other],
                };
                match self.type_ref(&sub.value) {
                    TypeRef::Builtin(b)
                        if matches!(b.as_str(), "tuple" | "frozenset" | "frozendict" | "type") =>
                    {
                        args.iter().all(|a| rec(a))
                    }
                    TypeRef::Path(p) => match p.as_str() {
                        "typing.Literal" => true,
                        "typing.Annotated" => args.first().is_some_and(|a| rec(a)),
                        "typing.Tuple" | "typing.FrozenSet" | "typing.Optional"
                        | "typing.Union" | "typing.Type" | "typing.Final" | "typing.ClassVar"
                        | "typhon.Result" | "typhon.Ok" | "typhon.Err" => {
                            args.iter().all(|a| rec(a))
                        }
                        _ => false,
                    },
                    // A generic user class: immutable when the class is, and
                    // every type argument is.
                    TypeRef::User(c) => {
                        immutable_classes.contains(&c) && args.iter().all(|a| rec(a))
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// `true` when a parameter of the annotated type is a sound key for the
    /// typed cache a silent memoisation path emits: two arguments that
    /// compare (and hash) equal are indistinguishable to the function. At
    /// the top level `typed=True` separates `1` / `1.0` / `True` and a
    /// subclass from its base, so `int` / `str` / `bytes` are fine; `float`
    /// is not (`0.0 == -0.0`, yet `repr` tells them apart), nor are
    /// `Decimal` (`Decimal("1.0") == Decimal("1.00")`), timezone-aware
    /// `datetime`s, paths, or callables. Inside a tuple / frozenset / frozen
    /// class field `typed=True` no longer applies, so only values with no
    /// equal-but-different subclass instance qualify (`bool`, `None`,
    /// enums, key-safe frozen classes): `(True,) == (1,)`.
    fn annotation_is_cache_key(&self, ann: &Expr) -> bool {
        self.cache_key_in(ann, &self.key_safe_classes, false)
    }

    fn cache_key_in(&self, ann: &Expr, key_safe: &HashSet<String>, nested: bool) -> bool {
        match ann {
            Expr::NoneLiteral(_) => true,
            Expr::EllipsisLiteral(_) => nested,
            Expr::BinOp(b) if matches!(b.op, ruff_python_ast::Operator::BitOr) => {
                self.cache_key_in(&b.left, key_safe, nested)
                    && self.cache_key_in(&b.right, key_safe, nested)
            }
            Expr::Name(_) | Expr::Attribute(_) | Expr::StringLiteral(_) => {
                match self.type_ref(ann) {
                    TypeRef::Builtin(b) => match b.as_str() {
                        "bool" => true,
                        "int" | "str" | "bytes" => !nested,
                        _ => false,
                    },
                    TypeRef::User(c) => self.enum_classes.contains(&c) || key_safe.contains(&c),
                    TypeRef::Path(_) | TypeRef::Unknown => false,
                }
            }
            Expr::Subscript(sub) => {
                let args: Vec<&Expr> = match sub.slice.as_ref() {
                    Expr::Tuple(t) => t.elts.iter().collect(),
                    other => vec![other],
                };
                let all_nested = || args.iter().all(|a| self.cache_key_in(a, key_safe, true));
                match self.type_ref(&sub.value) {
                    // A frozendict (PEP 814) hashes and compares by its
                    // items, so its keys and values follow the tuple rule.
                    TypeRef::Builtin(b)
                        if matches!(b.as_str(), "tuple" | "frozenset" | "frozendict") =>
                    {
                        all_nested()
                    }
                    TypeRef::Path(p) => match p.as_str() {
                        "typing.Literal" => !nested,
                        "typing.Annotated" => args
                            .first()
                            .is_some_and(|a| self.cache_key_in(a, key_safe, nested)),
                        "typing.Tuple" | "typing.FrozenSet" => all_nested(),
                        "typing.Optional" | "typing.Union" => {
                            args.iter().all(|a| self.cache_key_in(a, key_safe, nested))
                        }
                        _ => false,
                    },
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// Classify the module's classes: enums, deeply immutable classes,
    /// key-safe frozen classes and pure constructors (see the fields).
    fn classify_classes(&mut self, body: &[Stmt], frozen_markers: &HashSet<String>) {
        const IMPL_PREFIX: &str = "__typhon_impl_";
        let defs: Vec<&ruff_python_ast::StmtClassDef> = body
            .iter()
            .filter_map(|s| match s {
                Stmt::ClassDef(c) if !c.name.as_str().starts_with(IMPL_PREFIX) => Some(c),
                _ => None,
            })
            .collect();
        // Methods per class, including `impl` / `extend` blocks.
        let mut methods: HashMap<String, HashSet<String>> = HashMap::new();
        for stmt in body {
            if let Stmt::ClassDef(c) = stmt {
                let target = c
                    .name
                    .as_str()
                    .strip_prefix(IMPL_PREFIX)
                    .unwrap_or(c.name.as_str());
                let entry = methods.entry(target.to_owned()).or_default();
                for item in &c.body {
                    if let Stmt::FunctionDef(f) = item {
                        entry.insert(f.name.as_str().to_owned());
                    }
                }
            }
        }
        let bases_of = |c: &ruff_python_ast::StmtClassDef| -> Vec<Expr> {
            c.arguments
                .as_deref()
                .map(|a| a.args.to_vec())
                .unwrap_or_default()
        };
        let is_enum_path = |p: &str| {
            matches!(
                p,
                "enum.Enum"
                    | "enum.IntEnum"
                    | "enum.StrEnum"
                    | "enum.Flag"
                    | "enum.IntFlag"
                    | "enum.ReprEnum"
            )
        };
        // Enums (to a fixed point: an enum may derive from a module enum).
        loop {
            let mut changed = false;
            for c in &defs {
                let name = c.name.as_str();
                if self.enum_classes.contains(name) {
                    continue;
                }
                let is_enum = bases_of(c).iter().any(|b| match self.type_ref(b) {
                    TypeRef::Path(p) => is_enum_path(&p),
                    TypeRef::User(u) => self.enum_classes.contains(&u),
                    _ => false,
                });
                if is_enum {
                    self.enum_classes.insert(name.to_owned());
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let is_named_tuple = |c: &ruff_python_ast::StmtClassDef| {
            bases_of(c)
                .iter()
                .any(|b| matches!(self.type_ref(b), TypeRef::Path(p) if p == "typing.NamedTuple"))
        };
        let frozen_dataclass = |c: &ruff_python_ast::StmtClassDef| {
            frozen_markers.contains(c.name.as_str())
                || c.decorator_list.iter().any(|d| match &d.expression {
                    Expr::Call(call) => {
                        decorator_is_dataclass(&call.func)
                            && call.arguments.keywords.iter().any(|k| {
                                k.arg.as_ref().is_some_and(|a| a.as_str() == "frozen")
                                    && matches!(&k.value, Expr::BooleanLiteral(b) if b.value)
                            })
                    }
                    _ => false,
                })
        };
        // Instance fields: annotated class-body names, minus `ClassVar`s.
        let fields = |c: &ruff_python_ast::StmtClassDef| -> Vec<(Expr, Option<Expr>)> {
            c.body
                .iter()
                .filter_map(|s| match s {
                    Stmt::AnnAssign(a) if matches!(a.target.as_ref(), Expr::Name(_)) => {
                        let is_classvar = matches!(
                            self.type_ref(&a.annotation),
                            TypeRef::Path(p) if p == "typing.ClassVar"
                        );
                        (!is_classvar)
                            .then(|| ((*a.annotation).clone(), a.value.as_deref().cloned()))
                    }
                    _ => None,
                })
                .collect()
        };
        let neutral_base = |b: &Expr| -> bool {
            match self.type_ref(b) {
                TypeRef::Path(p) => {
                    p == "typing.Generic" || p == "typing.NamedTuple" || is_enum_path(&p)
                }
                TypeRef::Builtin(b) => b == "object",
                _ => false,
            }
        };

        // Deeply immutable classes: greatest fixed point.
        let mut immutable: HashSet<String> = defs
            .iter()
            .filter(|c| {
                self.enum_classes.contains(c.name.as_str())
                    || is_named_tuple(c)
                    || frozen_dataclass(c)
            })
            .map(|c| c.name.as_str().to_owned())
            .collect();
        loop {
            let mut removed = Vec::new();
            for c in &defs {
                let name = c.name.as_str();
                if !immutable.contains(name) || self.enum_classes.contains(name) {
                    continue;
                }
                let bases_ok = bases_of(c).iter().all(|b| {
                    neutral_base(b)
                        || matches!(self.type_ref(b), TypeRef::User(u) if immutable.contains(&u))
                });
                let fields_ok = fields(c)
                    .iter()
                    .all(|(ann, _)| self.annotation_is_immutable_in(ann, &immutable, true));
                if !bases_ok || !fields_ok {
                    removed.push(name.to_owned());
                }
            }
            if removed.is_empty() {
                break;
            }
            for r in removed {
                immutable.remove(&r);
            }
        }
        // Key-safe frozen dataclasses: greatest fixed point.
        let mut key_safe: HashSet<String> = defs
            .iter()
            .filter(|c| {
                let name = c.name.as_str();
                frozen_dataclass(c)
                    && !is_named_tuple(c)
                    && !self.enum_classes.contains(name)
                    && !methods.get(name).is_some_and(|m| {
                        m.contains("__eq__") || m.contains("__hash__") || m.contains("__ne__")
                    })
            })
            .map(|c| c.name.as_str().to_owned())
            .collect();
        loop {
            let mut removed = Vec::new();
            for c in &defs {
                let name = c.name.as_str();
                if !key_safe.contains(name) {
                    continue;
                }
                let bases_ok = bases_of(c).iter().all(|b| {
                    matches!(self.type_ref(b), TypeRef::Path(p) if p == "typing.Generic")
                        || matches!(self.type_ref(b), TypeRef::Builtin(o) if o == "object")
                        || matches!(self.type_ref(b), TypeRef::User(u) if key_safe.contains(&u))
                });
                let fields_ok = fields(c)
                    .iter()
                    .all(|(ann, _)| self.cache_key_in(ann, &key_safe, true));
                // A subclass instance passed where the base is expected
                // shares the base's `typed` slot, so every module subclass
                // must be key-safe too.
                let subclasses_ok = defs.iter().all(|sub| {
                    !bases_of(sub)
                        .iter()
                        .any(|b| matches!(self.type_ref(b), TypeRef::User(u) if u == name))
                        || key_safe.contains(sub.name.as_str())
                });
                if !bases_ok || !fields_ok || !subclasses_ok {
                    removed.push(name.to_owned());
                }
            }
            if removed.is_empty() {
                break;
            }
            for r in removed {
                key_safe.remove(&r);
            }
        }
        // Pure constructors: greatest fixed point.
        let ctor_hooks = [
            "__init__",
            "__post_init__",
            "__new__",
            "__setattr__",
            "__missing__",
            "_missing_",
        ];
        let mut pure: HashSet<String> = defs
            .iter()
            .filter(|c| {
                let name = c.name.as_str();
                let no_hooks = !methods
                    .get(name)
                    .is_some_and(|m| ctor_hooks.iter().any(|h| m.contains(*h)));
                let plain_decorators = c.decorator_list.iter().all(|d| match &d.expression {
                    Expr::Call(call) => decorator_is_dataclass(&call.func),
                    other => decorator_is_dataclass(other),
                });
                let no_metaclass = c.arguments.as_deref().is_none_or(|a| a.keywords.is_empty());
                no_hooks && plain_decorators && no_metaclass
            })
            .map(|c| c.name.as_str().to_owned())
            .collect();
        loop {
            let mut removed = Vec::new();
            for c in &defs {
                let name = c.name.as_str();
                if !pure.contains(name) {
                    continue;
                }
                let bases_ok = bases_of(c).iter().all(|b| {
                    neutral_base(b)
                        || matches!(self.type_ref(b), TypeRef::User(u) if pure.contains(&u))
                });
                let factories_ok = fields(c).iter().all(|(_, value)| match value {
                    Some(Expr::Call(call)) if decorator_is_field(&call.func) => {
                        call.arguments.keywords.iter().all(|k| {
                            if k.arg
                                .as_ref()
                                .is_none_or(|a| a.as_str() != "default_factory")
                            {
                                return true;
                            }
                            match &k.value {
                                Expr::Name(n) => {
                                    let f = n.id.as_str();
                                    (is_builtin_type_name(f) && !self.top_level_bound.contains(f))
                                        || pure.contains(f)
                                }
                                _ => false,
                            }
                        })
                    }
                    _ => true,
                });
                if !bases_ok || !factories_ok {
                    removed.push(name.to_owned());
                }
            }
            if removed.is_empty() {
                break;
            }
            for r in removed {
                pure.remove(&r);
            }
        }
        self.immutable_classes = immutable;
        self.key_safe_classes = key_safe;
        self.pure_ctor_classes = pure;
    }

    /// Expand the leading import alias of a dotted call path:
    /// `np.sqrt` → `numpy.sqrt`, `datetime.now` (after `from datetime import
    /// datetime`) → `datetime.datetime.now`.
    fn resolve_path(&self, path: &str) -> String {
        let (head, rest) = match path.split_once('.') {
            Some((h, r)) => (h, Some(r)),
            None => (path, None),
        };
        match (self.imports.get(head), rest) {
            (Some(full), Some(r)) => format!("{full}.{r}"),
            (Some(full), None) => full.clone(),
            (None, _) => path.to_owned(),
        }
    }
}

/// Every `global NAME` declaration anywhere in `body` (at any nesting depth).
pub(crate) fn collect_global_declarations(body: &[Stmt], into: &mut HashSet<String>) {
    struct V<'a> {
        into: &'a mut HashSet<String>,
    }
    impl ruff_python_ast::visitor::Visitor<'_> for V<'_> {
        fn visit_stmt(&mut self, s: &Stmt) {
            if let Stmt::Global(g) = s {
                for n in &g.names {
                    self.into.insert(n.as_str().to_owned());
                }
            }
            ruff_python_ast::visitor::walk_stmt(self, s);
        }
    }
    let mut v = V { into };
    for s in body {
        ruff_python_ast::visitor::walk_stmt(&mut v, s);
    }
}

/// `true` when a binding target is made only of bare names (through tuple /
/// list unpacking and starred elements).
fn bound_names_only(target: &Expr) -> bool {
    match target {
        Expr::Name(_) => true,
        Expr::Tuple(t) => t.elts.iter().all(bound_names_only),
        Expr::List(l) => l.elts.iter().all(bound_names_only),
        Expr::Starred(s) => bound_names_only(&s.value),
        _ => false,
    }
}

/// Bare names bound by an assignment / loop / `with` target, including
/// tuple and list unpacking and starred elements.
fn bound_names_in_target<'a>(target: &'a Expr, out: &mut Vec<&'a str>) {
    match target {
        Expr::Name(n) => out.push(n.id.as_str()),
        Expr::Tuple(t) => t.elts.iter().for_each(|e| bound_names_in_target(e, out)),
        Expr::List(l) => l.elts.iter().for_each(|e| bound_names_in_target(e, out)),
        Expr::Starred(s) => bound_names_in_target(&s.value, out),
        _ => {}
    }
}

/// What the head of a type expression denotes (see [`ModuleScope::type_ref`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum TypeRef {
    /// An unshadowed builtin type (`int`, `tuple`, ...).
    Builtin(String),
    /// A dotted path resolved through the module's imports (or an implicit
    /// typing / Typhon prelude name): `decimal.Decimal`, `typing.Literal`.
    Path(String),
    /// A class declared in this module.
    User(String),
    /// Nothing provable.
    Unknown,
}

/// Builtin type names a module can shadow.
fn is_builtin_type_name(name: &str) -> bool {
    matches!(
        name,
        "int"
            | "float"
            | "str"
            | "bool"
            | "bytes"
            | "complex"
            | "range"
            | "tuple"
            | "frozenset"
            // PEP 814 (3.15); `tyc::requires_newer_python` rejects it earlier.
            | "frozendict"
            | "type"
            | "object"
            | "list"
            | "dict"
            | "set"
            | "bytearray"
    )
}

/// Fold the aliases of one type onto a single path (`typing_extensions.X`
/// and `collections.abc.Callable` → `typing.X`).
fn normalise_type_path(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("typing_extensions.") {
        return format!("typing.{rest}");
    }
    if let Some(rest) = path.strip_prefix("collections.abc.") {
        return format!("typing.{rest}");
    }
    path.to_owned()
}

/// Resolved stdlib types whose values are immutable.
fn stdlib_type_is_immutable(path: &str) -> bool {
    matches!(
        path,
        "decimal.Decimal"
            | "fractions.Fraction"
            | "datetime.datetime"
            | "datetime.date"
            | "datetime.time"
            | "datetime.timedelta"
            | "datetime.timezone"
            | "uuid.UUID"
            | "pathlib.PurePath"
            | "pathlib.PurePosixPath"
            | "pathlib.PureWindowsPath"
            | "pathlib.Path"
            | "pathlib.PosixPath"
            | "pathlib.WindowsPath"
            | "re.Pattern"
            | "typing.Pattern"
            | "enum.Enum"
            | "enum.IntEnum"
            | "enum.StrEnum"
            | "enum.Flag"
            | "enum.IntFlag"
            | "typing.LiteralString"
            | "typing.Never"
            | "typing.NoReturn"
    )
}

/// `@dataclass` / `@dataclasses.dataclass` (the callee of a decorator).
fn decorator_is_dataclass(func: &Expr) -> bool {
    match func {
        Expr::Name(n) => n.id.as_str() == "dataclass",
        Expr::Attribute(a) => {
            a.attr.as_str() == "dataclass"
                && matches!(a.value.as_ref(), Expr::Name(n) if n.id.as_str() == "dataclasses")
        }
        _ => false,
    }
}

/// `field(...)` / `dataclasses.field(...)`.
fn decorator_is_field(func: &Expr) -> bool {
    match func {
        Expr::Name(n) => n.id.as_str() == "field",
        Expr::Attribute(a) => {
            a.attr.as_str() == "field"
                && matches!(a.value.as_ref(), Expr::Name(n) if n.id.as_str() == "dataclasses")
        }
        _ => false,
    }
}

/// The builtin type head an annotation names, when it is one of the types
/// whose methods the purity walker knows (`str`, `int`, `tuple`, ...).
fn annotation_builtin_head(ann: &Expr) -> Option<&'static str> {
    let head = match ann {
        Expr::Name(n) => n.id.as_str(),
        Expr::Subscript(s) => match s.value.as_ref() {
            Expr::Name(n) => n.id.as_str(),
            _ => return None,
        },
        _ => return None,
    };
    builtin_type_head(head)
}

fn builtin_type_head(name: &str) -> Option<&'static str> {
    Some(match name {
        "str" => "str",
        "bytes" => "bytes",
        "int" => "int",
        "float" => "float",
        "complex" => "complex",
        "bool" => "bool",
        "tuple" | "Tuple" => "tuple",
        "frozenset" | "FrozenSet" => "frozenset",
        "list" | "List" | "Sequence" | "MutableSequence" => "list",
        "dict" | "Dict" | "Mapping" | "MutableMapping" => "dict",
        "set" | "Set" | "MutableSet" => "set",
        "Result" | "Ok" | "Err" => "Result",
        _ => return None,
    })
}

/// The builtin type head of a value expression, when it is a literal
/// display, an f-string, or a call to a builtin constructor.
fn builtin_head_of_value(value: &Expr) -> Option<&'static str> {
    match value {
        Expr::StringLiteral(_) | Expr::FString(_) => Some("str"),
        Expr::BytesLiteral(_) => Some("bytes"),
        Expr::NumberLiteral(n) => Some(match n.value {
            Number::Int(_) => "int",
            Number::Float(_) => "float",
            Number::Complex { .. } => "complex",
        }),
        Expr::BooleanLiteral(_) => Some("bool"),
        Expr::Tuple(_) => Some("tuple"),
        Expr::List(_) | Expr::ListComp(_) => Some("list"),
        Expr::Dict(_) | Expr::DictComp(_) => Some("dict"),
        Expr::Set(_) | Expr::SetComp(_) => Some("set"),
        Expr::Call(c) => match c.func.as_ref() {
            Expr::Name(n) => match n.id.as_str() {
                "sorted" => Some("list"),
                "Ok" | "Err" => Some("Result"),
                other => builtin_type_head(other),
            },
            _ => None,
        },
        _ => None,
    }
}

/// `true` when a value expression is an immutable constant: a scalar or
/// string literal, a tuple of such, or arithmetic over them.
fn value_is_immutable_literal(value: &Expr) -> bool {
    match value {
        Expr::StringLiteral(_)
        | Expr::BytesLiteral(_)
        | Expr::NumberLiteral(_)
        | Expr::BooleanLiteral(_)
        | Expr::NoneLiteral(_)
        | Expr::EllipsisLiteral(_) => true,
        Expr::Tuple(t) => t.elts.iter().all(value_is_immutable_literal),
        Expr::BinOp(b) => {
            value_is_immutable_literal(&b.left) && value_is_immutable_literal(&b.right)
        }
        Expr::UnaryOp(u) => value_is_immutable_literal(&u.operand),
        Expr::Call(c) => {
            matches!(c.func.as_ref(), Expr::Name(n) if matches!(n.id.as_str(), "frozenset" | "tuple" | "int" | "float" | "str" | "bytes" | "bool"))
                && c.arguments.args.iter().all(value_is_immutable_literal)
                && c.arguments.keywords.is_empty()
        }
        _ => false,
    }
}

fn analyse_stmts(
    body: &[Stmt],
    module: &ModuleScope,
    auto_memoise: bool,
    out: &mut Vec<PurityFinding>,
    _async_context: bool,
) -> Vec<HashSet<String>> {
    let mut callees = Vec::new();
    // Only the OUTER call (the recursion entry from `analyse_purity`)
    // visits top-level functions, which is the only scope the desugarer
    // can rewrite by name. Recursing into function/class bodies would
    // collect nested `@memo def f` findings that, if they shared a name
    // with a top-level `def f`, would cause the desugarer to inject
    // `@functools.cache` on the wrong function. Restrict the analyser to
    // top-level scope until we thread span-based identifiers through to
    // the desugarer.
    let shadowed_markers = user_bound_marker_names(body);
    for stmt in body {
        if let Stmt::FunctionDef(f) = stmt {
            let (declared, explicit_memo) = decorator_intent(&f.decorator_list, &shadowed_markers);
            let memo = explicit_memo || auto_memoise;
            // Run the purity check whenever the user opted in OR the
            // project asked for automatic caching. Auto-memoise never
            // produces an error (see `purity_diagnostics`); it just
            // gates cache-decorator injection on the function silently
            // passing.
            if declared || memo {
                let verdict = check_purity(f, module);
                out.push(PurityFinding {
                    name: f.name.as_str().to_owned(),
                    declared_pure: declared,
                    memoise: memo,
                    explicit_memo,
                    violation: verdict.violation,
                    unproven: verdict.unproven,
                    unshareable_return: verdict.unshareable_return,
                    uncacheable_params: verdict.uncacheable_params,
                    span: (
                        f.range.start().to_usize(),
                        f.range.start().to_usize() + f.name.as_str().len(),
                    ),
                });
                callees.push(verdict.callees);
            }
        }
    }
    callees
}

/// Inspect a decorator list. Returns `(declared_pure, explicit_memo)`:
///   - `declared_pure` is `true` if `@pure`, `@pure(...)`, or `@memo` appears
///     — i.e. the user explicitly opted in to having the analyser enforce
///     purity. `auto_memoise` does **not** flip this flag; it only opts the
///     project into automatic caching of already-passable functions, not
///     into hard purity errors for ordinary impure code.
///   - `explicit_memo` is `true` if the user asked for caching: `@memo` or
///     `@pure(memo=True)`. `auto-memoise` is folded in by the caller; it is
///     a silent best-effort held to the stricter cache-safety proof, never
///     a hard error.
fn decorator_intent(
    decorators: &[Decorator],
    shadowed: &std::collections::HashSet<String>,
) -> (bool, bool) {
    let mut declared = false;
    let mut memoise = false;
    for d in decorators {
        // A `pure` / `memo` this module defines or imports for itself is the
        // user's decorator, not Typhon's marker. Reading it as the marker made
        // `@functools.cache` get injected on top of an unrelated third-party
        // decorator.
        if let Some(name) = decorator_head_name(&d.expression) {
            if shadowed.contains(&name) {
                continue;
            }
        }
        match &d.expression {
            Expr::Name(n) if n.id.as_str() == "pure" => {
                declared = true;
            }
            Expr::Name(n) if n.id.as_str() == "memo" => {
                declared = true;
                memoise = true;
            }
            Expr::Call(call) => match call.func.as_ref() {
                Expr::Name(n) if n.id.as_str() == "pure" => {
                    declared = true;
                    if call.arguments.keywords.iter().any(|k| {
                        k.arg.as_ref().is_some_and(|a| a.as_str() == "memo")
                            && matches!(
                                &k.value,
                                Expr::BooleanLiteral(b) if b.value
                            )
                    }) {
                        memoise = true;
                    }
                }
                Expr::Name(n) if n.id.as_str() == "memo" => {
                    declared = true;
                    memoise = true;
                }
                _ => {}
            },
            _ => {}
        }
    }
    (declared, memoise)
}

/// The bare name a decorator expression applies, for `@name` and `@name(...)`.
fn decorator_head_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Name(n) => Some(n.id.as_str().to_owned()),
        Expr::Call(c) => decorator_head_name(&c.func),
        _ => None,
    }
}

/// Names among `pure` / `memo` / `gatherable` that this module defines or
/// imports for itself. Re-exported from `tyc-syntax`, the single shared
/// derivation — the analyser (which decides whether a decorator is Typhon's
/// marker) and `tyc-desugar` (which decides whether to strip or replace it)
/// must agree, so both consume the same function rather than keeping copies
/// that can drift.
pub use tyc_syntax::user_bound_marker_names;

/// The four channels a purity check reports on (see [`PurityFinding`]).
#[derive(Debug, Default)]
struct PurityVerdict {
    violation: Option<String>,
    unproven: Option<String>,
    unshareable_return: Option<String>,
    uncacheable_params: Option<String>,
    /// Module functions the body calls or passes around as values (for
    /// [`propagate_transitive_purity`]).
    callees: HashSet<String>,
}

fn check_purity(f: &ruff_python_ast::StmtFunctionDef, module: &ModuleScope) -> PurityVerdict {
    let parameters: &Parameters = &f.parameters;
    let body: &[Stmt] = &f.body;
    let mut verdict = PurityVerdict::default();
    // 1. Synchronous.
    if f.is_async {
        verdict.violation = Some("function is async — pure functions must be synchronous".into());
        return verdict;
    }
    // 2. Hashable parameter types — memoisation backs every cache hit with a
    //    dict keyed on `args`. Reject obviously unhashable annotations so the
    //    cache decorator the desugarer injects never crashes at runtime.
    if let Some(reason) = unhashable_param_reason(parameters) {
        verdict.violation = Some(reason);
        return verdict;
    }
    // Cache-safety of the signature (silent memoisation paths only): every
    // parameter a sound cache key, the return value deeply immutable.
    // Neither is a purity violation.
    verdict.uncacheable_params = uncacheable_param_reason(parameters, module);
    verdict.unshareable_return = match f.returns.as_deref() {
        None => Some(format!(
            "`{}` has no return annotation, so its result cannot be proven safe to share from a cache",
            f.name.as_str()
        )),
        Some(ann) if module.annotation_is_immutable(ann) => None,
        Some(ann) => Some(format!(
            "`{}` returns `{}`, a mutable or lazy value that a shared cache would alias between callers",
            f.name.as_str(),
            annotation_text(ann)
        )),
    };
    // The remaining conditions are checked by walking the body.
    let bindings = collect_local_bindings(body, module);
    let mut ctx = PurityCtx {
        violation: None,
        unproven: None,
        module,
        params: parameter_names(parameters),
        locals: bindings.names,
        builtin_typed: bindings.types,
        fresh: bindings.fresh,
        callees: HashSet::new(),
    };
    for pwd in parameters
        .posonlyargs
        .iter()
        .chain(parameters.args.iter())
        .chain(parameters.kwonlyargs.iter())
    {
        if let Some(head) = pwd
            .parameter
            .annotation
            .as_deref()
            .and_then(annotation_builtin_head)
        {
            ctx.builtin_typed
                .insert(pwd.parameter.name.as_str().to_owned(), head.to_owned());
        }
    }
    walk_stmts_purity(body, &mut ctx);
    verdict.violation = ctx.violation;
    verdict.unproven = ctx.unproven;
    verdict.callees = ctx.callees;
    verdict
}

/// Rough source text of an annotation for messages.
fn annotation_text(ann: &Expr) -> String {
    match ann {
        Expr::Name(n) => n.id.as_str().to_owned(),
        Expr::Attribute(a) => format!("{}.{}", annotation_text(&a.value), a.attr.as_str()),
        Expr::Subscript(s) => {
            let inner = match s.slice.as_ref() {
                Expr::Tuple(t) => t
                    .elts
                    .iter()
                    .map(annotation_text)
                    .collect::<Vec<_>>()
                    .join(", "),
                other => annotation_text(other),
            };
            format!("{}[{}]", annotation_text(&s.value), inner)
        }
        Expr::BinOp(b) => format!(
            "{} | {}",
            annotation_text(&b.left),
            annotation_text(&b.right)
        ),
        Expr::NoneLiteral(_) => "None".to_owned(),
        Expr::StringLiteral(s) => s.value.to_str().to_owned(),
        Expr::EllipsisLiteral(_) => "...".to_owned(),
        _ => "…".to_owned(),
    }
}

fn parameter_names(parameters: &Parameters) -> HashSet<&str> {
    let mut out: HashSet<&str> = parameters
        .posonlyargs
        .iter()
        .chain(parameters.args.iter())
        .chain(parameters.kwonlyargs.iter())
        .map(|p| p.parameter.name.as_str())
        .collect();
    if let Some(v) = &parameters.vararg {
        out.insert(v.name.as_str());
    }
    if let Some(k) = &parameters.kwarg {
        out.insert(k.name.as_str());
    }
    out
}

/// If `parameters` declares a parameter whose annotation is a known-unhashable
/// container type (`list`, `dict`, `set`, `bytearray`), return a reason
/// string. Annotations the analyser doesn't understand are treated as
/// hashable by default — we err on the side of accepting code rather than
/// blocking valid use of opaque types.
fn unhashable_param_reason(parameters: &Parameters) -> Option<String> {
    let report = |name: &str, ty: &str| -> Option<String> {
        Some(format!(
            "parameter '{}' has unhashable type `{}` — pure functions need hashable args so memoised caches can key on them",
            name, ty
        ))
    };
    for pwd in parameters
        .posonlyargs
        .iter()
        .chain(parameters.args.iter())
        .chain(parameters.kwonlyargs.iter())
    {
        if let Some(ann) = &pwd.parameter.annotation {
            if let Some(t) = annotation_unhashable_name(ann) {
                return report(pwd.parameter.name.as_str(), &t);
            }
        }
    }
    None
}

/// The stricter, cache-safety version of [`unhashable_param_reason`] used by
/// the silent memoisation paths: every parameter must be annotated with a
/// provably immutable (hence hashable) type, and `*args` / `**kwargs` are
/// out (a `**kwargs` dict never hashes; `*args` may carry anything).
fn uncacheable_param_reason(parameters: &Parameters, module: &ModuleScope) -> Option<String> {
    if let Some(v) = &parameters.vararg {
        return Some(format!(
            "`*{}` may carry unhashable or mutable values",
            v.name.as_str()
        ));
    }
    if let Some(k) = &parameters.kwarg {
        return Some(format!("`**{}` is never hashable", k.name.as_str()));
    }
    for pwd in parameters
        .posonlyargs
        .iter()
        .chain(parameters.args.iter())
        .chain(parameters.kwonlyargs.iter())
    {
        let name = pwd.parameter.name.as_str();
        match pwd.parameter.annotation.as_deref() {
            None => {
                return Some(format!(
                    "parameter `{name}` has no annotation, so it cannot be proven hashable and immutable"
                ))
            }
            Some(ann) if module.annotation_is_cache_key(ann) => {}
            Some(ann) => {
                return Some(format!(
                    "parameter `{name}: {}` is not a sound cache key — its values may be mutable, \
                     or compare equal while behaving differently (`0.0` / `-0.0`, `(1,)` / `(True,)`)",
                    annotation_text(ann)
                ))
            }
        }
    }
    None
}

fn annotation_unhashable_name(ann: &Expr) -> Option<String> {
    // Both `list` and `list[int]` are unhashable. Look at the head identifier.
    let head = match ann {
        Expr::Name(n) => n.id.as_str().to_owned(),
        Expr::Subscript(s) => match s.value.as_ref() {
            Expr::Name(n) => n.id.as_str().to_owned(),
            _ => return None,
        },
        _ => return None,
    };
    matches!(
        head.as_str(),
        "list" | "List" | "dict" | "Dict" | "set" | "Set" | "bytearray"
    )
    .then_some(head)
}

/// What [`collect_local_bindings`] learns about a function body.
#[derive(Default)]
struct LocalBindings {
    /// Every name bound in this scope.
    names: HashSet<String>,
    /// Locals whose annotation or initialiser fixes a builtin type head.
    types: HashMap<String, String>,
    /// Locals whose every initialiser creates a fresh object.
    fresh: HashSet<String>,
}

/// Names bound in a function body (this scope only — nested `def` / `class`
/// bodies are their own scopes, though their *names* bind here), plus the
/// builtin type head of every local whose annotation or initialiser makes it
/// obvious (`let s: str = ...`, `n = 0`, `xs = sorted(...)`), plus the locals
/// that are provably fresh objects.
fn collect_local_bindings(body: &[Stmt], module: &ModuleScope) -> LocalBindings {
    use ruff_python_ast::visitor::source_order::{
        walk_expr, walk_pattern, walk_stmt, SourceOrderVisitor,
    };
    use ruff_python_ast::Pattern;

    #[derive(Default)]
    struct V<'m> {
        names: HashSet<String>,
        types: HashMap<String, String>,
        fresh_candidates: HashSet<String>,
        not_fresh: HashSet<String>,
        class_names: &'m [String],
    }
    impl<'ast> SourceOrderVisitor<'ast> for V<'_> {
        fn visit_stmt(&mut self, s: &'ast Stmt) {
            match s {
                Stmt::FunctionDef(f) => {
                    self.names.insert(f.name.as_str().to_owned());
                }
                Stmt::ClassDef(c) => {
                    self.names.insert(c.name.as_str().to_owned());
                }
                Stmt::Import(i) => {
                    for alias in &i.names {
                        let bound = match &alias.asname {
                            Some(asname) => asname.as_str(),
                            None => alias.name.as_str().split('.').next().unwrap_or(""),
                        };
                        self.names.insert(bound.to_owned());
                    }
                }
                Stmt::ImportFrom(i) => {
                    for alias in &i.names {
                        let bound = match &alias.asname {
                            Some(asname) => asname.as_str(),
                            None => alias.name.as_str(),
                        };
                        self.names.insert(bound.to_owned());
                    }
                }
                Stmt::Assign(a) => {
                    if let [Expr::Name(n)] = a.targets.as_slice() {
                        let name = n.id.as_str().to_owned();
                        if let Some(head) = builtin_head_of_value(&a.value) {
                            self.types.insert(name.clone(), head.to_owned());
                        }
                        if value_is_fresh(&a.value, self.class_names) {
                            self.fresh_candidates.insert(name.clone());
                        } else {
                            self.not_fresh.insert(name.clone());
                        }
                        self.names.insert(name);
                        // Only the value is walked: the target is accounted
                        // for above (walking it would mark it not-fresh).
                        self.visit_expr(&a.value);
                        return;
                    }
                    walk_stmt(self, s);
                }
                Stmt::AnnAssign(a) => {
                    if let Expr::Name(n) = a.target.as_ref() {
                        let name = n.id.as_str().to_owned();
                        self.names.insert(name.clone());
                        if let Some(head) = annotation_builtin_head(&a.annotation) {
                            self.types.insert(name.clone(), head.to_owned());
                        }
                        if let Some(v) = a.value.as_deref() {
                            if value_is_fresh(v, self.class_names) {
                                self.fresh_candidates.insert(name);
                            } else {
                                self.not_fresh.insert(name);
                            }
                            self.visit_expr(v);
                        }
                        return;
                    }
                    walk_stmt(self, s);
                }
                Stmt::Try(t) => {
                    for h in &t.handlers {
                        let ruff_python_ast::ExceptHandler::ExceptHandler(h) = h;
                        if let Some(alias) = &h.name {
                            self.names.insert(alias.id.as_str().to_owned());
                        }
                    }
                    walk_stmt(self, s);
                }
                _ => walk_stmt(self, s),
            }
        }

        fn visit_expr(&mut self, e: &'ast Expr) {
            if let Expr::Name(n) = e {
                if !n.ctx.is_load() {
                    // Loop / `with` / unpacking / walrus targets: bound
                    // here, but to an object of unknown provenance.
                    self.names.insert(n.id.as_str().to_owned());
                    self.not_fresh.insert(n.id.as_str().to_owned());
                }
            }
            walk_expr(self, e);
        }

        fn visit_pattern(&mut self, p: &'ast Pattern) {
            let captured = match p {
                Pattern::MatchAs(m) => m.name.as_ref(),
                Pattern::MatchStar(m) => m.name.as_ref(),
                Pattern::MatchMapping(m) => m.rest.as_ref(),
                _ => None,
            };
            if let Some(id) = captured {
                self.names.insert(id.as_str().to_owned());
            }
            walk_pattern(self, p);
        }
    }

    let mut v = V {
        class_names: &module.class_names,
        ..Default::default()
    };
    for stmt in body {
        v.visit_stmt(stmt);
    }
    let fresh = v
        .fresh_candidates
        .difference(&v.not_fresh)
        .cloned()
        .collect();
    LocalBindings {
        names: v.names,
        types: v.types,
        fresh,
    }
}

/// `true` when evaluating `value` necessarily creates a new object: a
/// container display or comprehension, a builtin container constructor, or
/// a call to one of this module's classes.
fn value_is_fresh(value: &Expr, class_names: &[String]) -> bool {
    match value {
        Expr::List(_)
        | Expr::ListComp(_)
        | Expr::Dict(_)
        | Expr::DictComp(_)
        | Expr::Set(_)
        | Expr::SetComp(_) => true,
        Expr::Call(c) => match c.func.as_ref() {
            Expr::Name(n) => {
                matches!(
                    n.id.as_str(),
                    "list" | "dict" | "set" | "sorted" | "bytearray" | "reversed"
                ) || class_names.iter().any(|c| c == n.id.as_str())
            }
            _ => false,
        },
        _ => false,
    }
}

struct PurityCtx<'a> {
    violation: Option<String>,
    unproven: Option<String>,
    module: &'a ModuleScope,
    /// The function's parameter names.
    params: HashSet<&'a str>,
    /// Names bound in the function body (plus comprehension / lambda
    /// variables as the walk enters them).
    locals: HashSet<String>,
    /// Parameters and locals provably of a builtin type: name → type head.
    builtin_typed: HashMap<String, String>,
    /// Locals whose every initialiser creates a fresh object (a display,
    /// comprehension, builtin constructor or module class constructor):
    /// mutating them in place is unobservable outside the function.
    fresh: HashSet<String>,
    /// Module functions called or referenced as values.
    callees: HashSet<String>,
}

impl PurityCtx<'_> {
    /// Walk `f` with every *violation* it finds demoted to `unproven`. Used
    /// for positions the walker historically ignored (an `assert`): what
    /// they do still decides whether a silent optimisation may cache the
    /// function, but an explicit `@pure` that passed before must not start
    /// failing with `tyc::impure_pure_fn` — the program ran correctly.
    fn demoted(&mut self, f: impl FnOnce(&mut Self)) {
        let before = self.violation.take();
        f(self);
        if let Some(found) = self.violation.take() {
            self.unproven(found);
        }
        self.violation = before;
    }

    fn fail(&mut self, reason: impl Into<String>) {
        if self.violation.is_none() {
            self.violation = Some(reason.into());
        }
    }

    fn unproven(&mut self, reason: impl Into<String>) {
        if self.unproven.is_none() {
            self.unproven = Some(reason.into());
        }
    }

    fn is_param(&self, name: &str) -> bool {
        self.params.contains(name)
    }

    fn is_local(&self, name: &str) -> bool {
        self.locals.contains(name)
    }

    /// The builtin type head of a parameter, local or module binding, when
    /// it is provable from an annotation or a literal initialiser.
    fn builtin_type_of(&self, name: &str) -> Option<&str> {
        if self.is_param(name) || self.is_local(name) {
            return self.builtin_typed.get(name).map(String::as_str);
        }
        self.module.builtin_typed.get(name).map(String::as_str)
    }
}

fn walk_stmts_purity(stmts: &[Stmt], ctx: &mut PurityCtx) {
    for stmt in stmts {
        if ctx.violation.is_some() {
            return;
        }
        walk_stmt_purity(stmt, ctx);
    }
}

fn walk_stmt_purity(stmt: &Stmt, ctx: &mut PurityCtx) {
    match stmt {
        Stmt::Raise(_) => {
            ctx.fail("pure functions must not raise — return Result[T, E] to express failure")
        }
        // `global` would let a function alias a module name and write to it
        // without going through an attribute. Forbid it outright. With `global`
        // gone, every bare-name assignment inside a pure body is local by
        // Python's own scoping rules — so we no longer flag those.
        Stmt::Global(_) => ctx.fail("pure functions must not declare `global`"),
        Stmt::Nonlocal(_) => ctx.fail("pure functions must not declare `nonlocal`"),
        Stmt::Try(t) => {
            // try / except is allowed only if it doesn't catch and re-raise;
            // we conservatively reject any try block since it implies exception
            // handling, which is a non-Result error channel.
            ctx.fail("pure functions must not use `try`/`except` — handle errors with Result");
            let _ = t;
        }
        Stmt::Assign(a) => {
            for t in &a.targets {
                check_mutation_target(t, ctx);
            }
            walk_expr_purity(&a.value, ctx);
        }
        Stmt::AnnAssign(a) => {
            check_mutation_target(&a.target, ctx);
            if let Some(v) = &a.value {
                walk_expr_purity(v, ctx);
            }
        }
        Stmt::AugAssign(a) => {
            // `x += 1` on a bare local name is fine. `MODULE_LIST += [x]` or
            // `obj.attr += 1` mutate referenced state — flag those.
            check_mutation_target(&a.target, ctx);
            walk_expr_purity(&a.value, ctx);
        }
        Stmt::Delete(d) => {
            for t in &d.targets {
                check_mutation_target(t, ctx);
            }
        }
        Stmt::Return(r) => {
            if let Some(v) = &r.value {
                walk_expr_purity(v, ctx);
            }
        }
        Stmt::Expr(e) => walk_expr_purity(&e.value, ctx),
        Stmt::If(s) => {
            walk_expr_purity(&s.test, ctx);
            walk_stmts_purity(&s.body, ctx);
            for clause in &s.elif_else_clauses {
                if let Some(test) = &clause.test {
                    walk_expr_purity(test, ctx);
                }
                walk_stmts_purity(&clause.body, ctx);
            }
        }
        Stmt::While(s) => {
            walk_expr_purity(&s.test, ctx);
            walk_stmts_purity(&s.body, ctx);
            walk_stmts_purity(&s.orelse, ctx);
        }
        Stmt::For(s) => {
            if s.is_async {
                ctx.fail("pure functions must not use async constructs");
                return;
            }
            walk_expr_purity(&s.iter, ctx);
            if !bound_names_only(&s.target) {
                // `for obj.x in ...` / `for xs[0] in ...` writes through a
                // receiver on every iteration.
                ctx.unproven("binds a loop target through an attribute or subscript");
            }
            walk_stmts_purity(&s.body, ctx);
            walk_stmts_purity(&s.orelse, ctx);
        }
        Stmt::With(s) => {
            if s.is_async {
                ctx.fail("pure functions must not use async constructs");
                return;
            }
            // A context manager runs `__enter__` / `__exit__` — code the
            // walker cannot see. `open(...)` is caught as an I/O call; any
            // other manager is not provably pure.
            for item in &s.items {
                walk_expr_purity(&item.context_expr, ctx);
            }
            ctx.unproven("uses a `with` block — the context manager's `__enter__` / `__exit__` are not provably pure");
            walk_stmts_purity(&s.body, ctx);
        }
        Stmt::Match(s) => {
            walk_expr_purity(&s.subject, ctx);
            for case in &s.cases {
                if let Some(g) = &case.guard {
                    walk_expr_purity(g, ctx);
                }
                walk_stmts_purity(&case.body, ctx);
            }
        }
        Stmt::FunctionDef(_) | Stmt::ClassDef(_) => {
            // Nested defs / classes are out of scope for purity propagation:
            // their bodies are not walked, so a closure that keeps state
            // (`make_counter`) must not reach a silent cache.
            ctx.unproven(
                "defines a nested function or class whose body is not checked — a cached \
                 result could share its state between callers",
            );
        }
        Stmt::Assert(a) => {
            // Walked for the silent optimisation paths only (see `demoted`):
            // `assert validate(x)` runs `validate` on every call.
            ctx.demoted(|ctx| {
                walk_expr_purity(&a.test, ctx);
                if let Some(msg) = &a.msg {
                    walk_expr_purity(msg, ctx);
                }
            });
        }
        Stmt::Import(_) | Stmt::ImportFrom(_) => {
            // A function-local import runs the module's top level on first
            // use.
            ctx.unproven("imports a module inside the body, which may run module-level code");
        }
        Stmt::TypeAlias(_)
        | Stmt::Pass(_)
        | Stmt::Break(_)
        | Stmt::Continue(_)
        | Stmt::IpyEscapeCommand(_) => {}
    }
}

fn walk_expr_purity(expr: &Expr, ctx: &mut PurityCtx) {
    match expr {
        Expr::Await(_) | Expr::Yield(_) | Expr::YieldFrom(_) => {
            ctx.fail("pure functions must not be async or generator-flavoured (`await`, `yield`)")
        }
        Expr::Call(c) => {
            match classify_call(c, ctx) {
                CallVerdict::Impure(reason) => {
                    ctx.fail(reason);
                    return;
                }
                CallVerdict::Unproven(reason) => ctx.unproven(reason),
                CallVerdict::Pure => {}
            }
            if let Expr::Name(n) = c.func.as_ref() {
                let callee = n.id.as_str();
                if !ctx.is_param(callee)
                    && !ctx.is_local(callee)
                    && ctx.module.user_functions.get(callee) == Some(&true)
                {
                    ctx.callees.insert(callee.to_owned());
                }
            }
            // The receiver of a method call is walked for the reads it
            // performs; the callee name itself was classified above. A
            // receiver that is a module path (`json.dumps`) was resolved as
            // part of the callee and is not a value read.
            if let Expr::Attribute(a) = c.func.as_ref() {
                let rooted_at_import = dotted_path(&a.value).is_some_and(|base| {
                    let head = base.split('.').next().unwrap_or("");
                    ctx.module.imports.contains_key(head)
                        && !ctx.is_param(head)
                        && !ctx.is_local(head)
                });
                if !rooted_at_import {
                    walk_expr_purity(&a.value, ctx);
                }
            }
            for a in c.arguments.args.iter() {
                walk_expr_purity(a, ctx);
            }
            for k in c.arguments.keywords.iter() {
                walk_expr_purity(&k.value, ctx);
            }
        }
        Expr::BinOp(b) => {
            walk_expr_purity(&b.left, ctx);
            walk_expr_purity(&b.right, ctx);
        }
        Expr::BoolOp(b) => {
            for v in &b.values {
                walk_expr_purity(v, ctx);
            }
        }
        Expr::UnaryOp(u) => walk_expr_purity(&u.operand, ctx),
        Expr::Compare(c) => {
            walk_expr_purity(&c.left, ctx);
            for cm in c.comparators.iter() {
                walk_expr_purity(cm, ctx);
            }
        }
        Expr::If(i) => {
            walk_expr_purity(&i.test, ctx);
            walk_expr_purity(&i.body, ctx);
            walk_expr_purity(&i.orelse, ctx);
        }
        Expr::Tuple(t) => {
            for e in &t.elts {
                walk_expr_purity(e, ctx);
            }
        }
        Expr::List(l) => {
            for e in &l.elts {
                walk_expr_purity(e, ctx);
            }
        }
        Expr::Attribute(a) => {
            if let Expr::Name(n) = a.value.as_ref() {
                let root = n.id.as_str();
                if !ctx.is_param(root)
                    && !ctx.is_local(root)
                    && ctx.module.class_names.iter().any(|c| c == root)
                    && !ctx.module.enum_classes.contains(root)
                {
                    // `Config.DEBUG`: a class attribute can be rebound at
                    // runtime, so a cached result could go stale. Enum members
                    // cannot be reassigned.
                    ctx.unproven(format!(
                        "reads class attribute `{root}.{}`, which can be rebound at runtime",
                        a.attr.as_str()
                    ));
                }
            }
            walk_expr_purity(&a.value, ctx)
        }
        Expr::Subscript(s) => {
            walk_expr_purity(&s.value, ctx);
            walk_expr_purity(&s.slice, ctx);
        }
        // The arms below all used to fall into `_ => {}`, which meant the
        // purity check simply did not look inside them — so `@pure` accepted a
        // function whose only impurity was a `random()` call in a
        // comprehension, an f-string, a lambda body, or a dict/set literal.
        // With `@memo` (or `auto-memoise`) that put `@functools.cache` on a
        // *nondeterministic* function, which is a wrong answer that gets more
        // wrong the longer the process runs.
        //
        // R5: no `_ => {}` in an analysis visitor. Every remaining arm is
        // enumerated so adding a node type to the AST forces a decision here
        // instead of silently widening what `@pure` accepts.
        Expr::Set(x) => {
            for e in &x.elts {
                walk_expr_purity(e, ctx);
            }
        }
        Expr::ListComp(x) => {
            bind_comprehension_targets(&x.generators, ctx);
            walk_expr_purity(&x.elt, ctx);
            walk_comprehension_clauses(&x.generators, ctx);
        }
        Expr::SetComp(x) => {
            bind_comprehension_targets(&x.generators, ctx);
            walk_expr_purity(&x.elt, ctx);
            walk_comprehension_clauses(&x.generators, ctx);
        }
        Expr::Generator(x) => {
            bind_comprehension_targets(&x.generators, ctx);
            walk_expr_purity(&x.elt, ctx);
            walk_comprehension_clauses(&x.generators, ctx);
        }
        Expr::DictComp(x) => {
            bind_comprehension_targets(&x.generators, ctx);
            // The vendored fork models the key as optional (it is absent for
            // a `**spread` entry in the equivalent display form).
            if let Some(k) = x.key.as_deref() {
                walk_expr_purity(k, ctx);
            }
            walk_expr_purity(&x.value, ctx);
            walk_comprehension_clauses(&x.generators, ctx);
        }
        Expr::Dict(x) => {
            for item in &x.items {
                if let Some(k) = &item.key {
                    walk_expr_purity(k, ctx);
                }
                walk_expr_purity(&item.value, ctx);
            }
        }
        Expr::Lambda(x) => {
            if let Some(params) = x.parameters.as_deref() {
                ctx.locals
                    .extend(parameter_names(params).into_iter().map(String::from));
            }
            walk_expr_purity(&x.body, ctx)
        }
        Expr::FString(x) => {
            for part in x.value.iter() {
                if let ruff_python_ast::FStringPart::FString(f) = part {
                    for elem in f.elements.iter() {
                        if let ruff_python_ast::InterpolatedStringElement::Interpolation(i) = elem {
                            walk_expr_purity(&i.expression, ctx);
                            if let Some(spec) = &i.format_spec {
                                for se in &spec.elements {
                                    if let
                                        ruff_python_ast::InterpolatedStringElement::Interpolation(n)
                                        = se
                                    {
                                        walk_expr_purity(&n.expression, ctx);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Expr::Starred(x) => walk_expr_purity(&x.value, ctx),
        // `Await` / `Yield` / `YieldFrom` are rejected outright by the first
        // arm of this match — they are never walked into.
        Expr::Named(x) => {
            if let Expr::Name(n) = x.target.as_ref() {
                ctx.locals.insert(n.id.as_str().to_owned());
            }
            walk_expr_purity(&x.value, ctx);
        }
        Expr::Slice(x) => {
            for part in [&x.lower, &x.upper, &x.step].into_iter().flatten() {
                walk_expr_purity(part, ctx);
            }
        }
        // A bare name read: fine for parameters, locals, immutable module
        // constants, classes and pure helpers; a proven violation for `mut`
        // module state; unprovable for anything that could change under the
        // function's feet.
        Expr::Name(n) => {
            if n.ctx.is_load() {
                check_name_read(n.id.as_str(), ctx);
            }
        }
        // Leaves: literals carry nothing to inspect.
        Expr::NumberLiteral(_)
        | Expr::StringLiteral(_)
        | Expr::BytesLiteral(_)
        | Expr::BooleanLiteral(_)
        | Expr::NoneLiteral(_)
        | Expr::EllipsisLiteral(_)
        | Expr::IpyEscapeCommand(_) => {}
        // `t"..."` template strings are not part of the accepted surface;
        // treat like an f-string so a future lowering can't slip past.
        Expr::TString(_) => {}
    }
}

/// Comprehension variables are bound inside the expression; register them
/// as locals so their reads are not mistaken for module-state reads.
fn bind_comprehension_targets(generators: &[ruff_python_ast::Comprehension], ctx: &mut PurityCtx) {
    for g in generators {
        let mut _names = Vec::new();
        bound_names_in_target(&g.target, &mut _names);
        for name in _names {
            ctx.locals.insert(name.to_owned());
        }
    }
}

/// Walk the iterables and conditions of a comprehension's `for … in … if …`
/// clauses. The element expression is walked by the caller.
fn walk_comprehension_clauses(generators: &[ruff_python_ast::Comprehension], ctx: &mut PurityCtx) {
    for g in generators {
        walk_expr_purity(&g.iter, ctx);
        for cond in &g.ifs {
            walk_expr_purity(cond, ctx);
        }
    }
}

/// A bare-name read inside a pure body.
fn check_name_read(name: &str, ctx: &mut PurityCtx) {
    if ctx.is_param(name) || ctx.is_local(name) {
        return;
    }
    if let Some(state) = ctx.module.bindings.get(name) {
        match state {
            ModuleState::Mutable => ctx.fail(format!(
                "reads mutable module state `{name}` — a `mut` (or rebound) module binding \
                 makes the result depend on when the call happens"
            )),
            ModuleState::Opaque => ctx.unproven(format!(
                "reads module-level `{name}`, whose value could be mutated in place elsewhere"
            )),
            ModuleState::Immutable => {}
        }
        return;
    }
    if ctx.module.class_names.iter().any(|c| c == name) {
        return;
    }
    match ctx.module.user_functions.get(name) {
        Some(true) => {
            ctx.callees.insert(name.to_owned());
            return;
        }
        Some(false) => {
            ctx.unproven(format!(
                "passes helper `{name}` around as a value, and `{name}` is not declared pure"
            ));
            return;
        }
        None => {}
    }
    if ctx.module.imports.contains_key(name) {
        ctx.unproven(format!("uses imported `{name}` as a value"));
        return;
    }
    if is_pure_builtin(name) || matches!(name, "True" | "False" | "None" | "Ellipsis") {
        return;
    }
    ctx.unproven(format!(
        "uses `{name}` as a value, which is not provably pure"
    ));
}

/// Check whether an assignment / aug-assign / delete target mutates state
/// the pure function isn't allowed to touch. Bare-name targets are local
/// variables (Python scoping makes them so once `global` is forbidden) and
/// are fine; attribute and subscript targets whose root is a module-level
/// binding or a parameter are not.
fn check_mutation_target(target: &Expr, ctx: &mut PurityCtx) {
    match target {
        Expr::Name(_) => {
            // Local. `Stmt::Global` is already a hard error, so any bare name
            // here is guaranteed to be a function-local binding by Python's
            // own scoping rules.
        }
        Expr::Attribute(_) | Expr::Subscript(_) => {
            if let Some(root) = mutation_root_name(target) {
                if ctx.module.module_names.iter().any(|m| m == &root) && !ctx.is_local(&root) {
                    ctx.fail(format!(
                        "pure functions must not mutate module-level state \
                         (`{}.…` or `{}[…]` would write to a binding declared at module scope)",
                        root, root
                    ));
                } else if ctx.is_param(&root) {
                    ctx.fail(format!(
                        "pure functions must not mutate their arguments \
                         (`{}.…` or `{}[…]` writes to caller-visible state)",
                        root, root
                    ));
                } else if !ctx.fresh.contains(&root) {
                    // A local whose object may alias something the caller
                    // holds (`q = p; q.x = 1`): not provable either way. A
                    // fresh local (`q = Point(...)`) is fine to mutate.
                    ctx.unproven(format!(
                        "writes through local `{root}`, whose object could alias caller-visible state"
                    ));
                }
            } else {
                ctx.unproven("writes through a computed receiver");
            }
        }
        Expr::Tuple(t) => {
            for elt in &t.elts {
                check_mutation_target(elt, ctx);
            }
        }
        Expr::List(l) => {
            for elt in &l.elts {
                check_mutation_target(elt, ctx);
            }
        }
        Expr::Starred(s) => check_mutation_target(&s.value, ctx),
        _ => {}
    }
}

/// Follow an attribute / subscript chain back to its base `Name`. Returns
/// `None` if the chain doesn't bottom out at a single identifier (e.g.
/// `f().attr = 1` — the receiver is a call expression, not a module name).
fn mutation_root_name(target: &Expr) -> Option<String> {
    match target {
        Expr::Name(n) => Some(n.id.as_str().to_owned()),
        Expr::Attribute(a) => mutation_root_name(&a.value),
        Expr::Subscript(s) => mutation_root_name(&s.value),
        _ => None,
    }
}

/// What the walker concluded about one call.
enum CallVerdict {
    Pure,
    Unproven(String),
    Impure(String),
}

/// Classify a call inside a pure body: a bare-name call is checked against
/// the pure builtins, the module's own `@pure` helpers and the pure stdlib
/// allow-list (through the import map); a method call is classified by its
/// receiver — a value of provable builtin type may use that type's
/// non-mutating methods, a module path is checked against the allow-list,
/// and everything else is at best unproven.
fn classify_call(c: &ExprCall, ctx: &PurityCtx) -> CallVerdict {
    if let Some(reason) = forbidden_callee(&c.func, &c.arguments, ctx.module) {
        return CallVerdict::Impure(reason);
    }
    match c.func.as_ref() {
        Expr::Name(n) => {
            let callee = n.id.as_str();
            if ctx.is_param(callee) || ctx.is_local(callee) {
                // A callable parameter or local: nothing is known about it.
                // Rejected outright (as before) so `@pure` cannot launder an
                // arbitrary callback.
                return CallVerdict::Impure(format!(
                    "pure functions may only call pure-builtin helpers or other \
                     `@pure` / `@memo` functions; `{callee}` is a local callable of unknown purity"
                ));
            }
            if let Some(path) = ctx.module.imports.get(callee) {
                if let Some(v) = mutating_stdlib_verdict(path, c, ctx) {
                    return v;
                }
                return module_path_verdict(path);
            }
            if callee == "next" {
                // `next(it)` advances the iterator: a proven side effect on
                // the caller's object when `it` is a parameter, and merely
                // unprovable when the iterator is a local.
                if let Some(Expr::Name(arg)) = c.arguments.args.first() {
                    if ctx.is_param(arg.id.as_str()) {
                        return CallVerdict::Impure(format!(
                            "pure functions must not mutate their arguments — `next({})` advances the caller's iterator",
                            arg.id.as_str()
                        ));
                    }
                }
                return CallVerdict::Unproven(
                    "`next(...)` advances an iterator, which is not provably pure".to_owned(),
                );
            }
            if matches!(callee, "vars" | "id") {
                return CallVerdict::Unproven(format!(
                    "`{callee}(...)` exposes object identity or live state, which is not provably pure"
                ));
            }
            if ctx.module.class_names.iter().any(|k| k == callee) {
                return if ctx.module.pure_ctor_classes.contains(callee) {
                    CallVerdict::Pure
                } else {
                    CallVerdict::Unproven(format!(
                        "constructs `{callee}`, whose construction may run code (a hand-written \
                         `__init__` / `__post_init__`, a base class or a default factory)"
                    ))
                };
            }
            match check_callee_purity(callee, ctx.module) {
                None => CallVerdict::Pure,
                Some(reason) => CallVerdict::Impure(reason),
            }
        }
        Expr::Attribute(a) => classify_method_call(a, c, ctx),
        // `fns[i](x)`, `(lambda: ...)()`, `f()(x)`: the callee is computed.
        _ => CallVerdict::Unproven("calls through a computed callee".to_owned()),
    }
}

fn classify_method_call(
    a: &ruff_python_ast::ExprAttribute,
    call: &ExprCall,
    ctx: &PurityCtx,
) -> CallVerdict {
    let method = a.attr.as_str();
    if is_io_method(method) {
        return CallVerdict::Impure(format!(
            "pure functions must not perform I/O, read clocks or entropy, or mutate resources — `.{method}()` does"
        ));
    }
    let root = mutation_root_name(&a.value);
    let Some(root) = root else {
        // Literal, display, comprehension or call receivers: the value's
        // builtin type is known when the expression makes it obvious.
        return match builtin_head_of_value(&a.value) {
            Some(head) => builtin_method_verdict(head, method),
            None => {
                CallVerdict::Unproven(format!("calls `.{method}()` on a value of unknown type"))
            }
        };
    };
    // Receiver rooted at a name: parameter, local, module binding, import,
    // class, or a builtin type object (`str.join`).
    if let Some(base) = dotted_path(&a.value) {
        let head = base.split('.').next().unwrap_or("");
        if ctx.module.imports.contains_key(head) && !ctx.is_param(head) && !ctx.is_local(head) {
            let path = ctx.module.resolve_path(&format!("{base}.{method}"));
            if let Some(v) = mutating_stdlib_verdict(&path, call, ctx) {
                return v;
            }
            return module_path_verdict(&path);
        }
    }
    if is_logging_method(method) && looks_like_logger(&root) {
        return CallVerdict::Impure(format!(
            "pure functions must not log — `{root}.{method}(...)` writes to a handler"
        ));
    }
    let is_param = ctx.is_param(&root);
    let is_local = ctx.is_local(&root);
    let module_state = if is_param || is_local {
        None
    } else {
        ctx.module.bindings.get(&root).copied()
    };
    if module_state == Some(ModuleState::Mutable) {
        return CallVerdict::Impure(format!(
            "reads mutable module state `{root}` — a `mut` (or rebound) module binding makes the result depend on when the call happens"
        ));
    }
    if is_mutator_method(method) {
        if is_param {
            return CallVerdict::Impure(format!(
                "pure functions must not mutate their arguments — `{root}.{method}(...)` does"
            ));
        }
        if module_state.is_some() {
            return CallVerdict::Impure(format!(
                "pure functions must not mutate module-level state — `{root}.{method}(...)` does"
            ));
        }
        // A local container being built up is unobservable from outside —
        // provided the object is fresh (every initialiser is a display,
        // comprehension, builtin constructor or module class constructor)
        // rather than an alias of something the caller holds.
        if ctx.fresh.contains(&root) {
            return CallVerdict::Pure;
        }
        return CallVerdict::Unproven(format!(
            "mutates local `{root}` via `.{method}()`, which is only pure if `{root}` aliases nothing the caller holds"
        ));
    }
    if let Some(head) = ctx.builtin_type_of(&root) {
        let head = head.to_owned();
        return match module_state {
            Some(ModuleState::Opaque) => CallVerdict::Unproven(format!(
                "reads module-level `{root}`, whose value could be mutated in place elsewhere"
            )),
            _ => builtin_method_verdict(&head, method),
        };
    }
    if builtin_type_head(&root).is_some() && !is_param && !is_local && module_state.is_none() {
        // `str.join(sep, xs)` / `int.from_bytes(...)`: unbound builtin method.
        return builtin_method_verdict(builtin_type_head(&root).unwrap_or(""), method);
    }
    CallVerdict::Unproven(format!(
        "calls `.{method}()` on `{root}`, whose type is not provably a builtin"
    ))
}

/// Verdict for a method of a known builtin type: non-mutating methods are
/// pure, mutators depend on the receiver (handled by the caller), anything
/// else is unproven.
fn builtin_method_verdict(head: &str, method: &str) -> CallVerdict {
    if is_pure_builtin_method(head, method) {
        CallVerdict::Pure
    } else if is_mutator_method(method) {
        CallVerdict::Unproven(format!(
            "`.{method}()` mutates its receiver, which is only pure when the receiver is a fresh local"
        ))
    } else {
        CallVerdict::Unproven(format!(
            "`{head}.{method}()` is not in the pure method table"
        ))
    }
}

/// Stdlib functions in otherwise-pure modules that mutate their first
/// argument in place: `heapq.heappush(QUEUE, x)` is `QUEUE.append(x)` by
/// another name.
fn stdlib_mutates_first_arg(path: &str) -> bool {
    match path.rsplit_once('.') {
        Some(("heapq", f)) => matches!(
            f,
            "heappush" | "heappop" | "heapify" | "heapreplace" | "heappushpop"
        ),
        Some(("bisect", f)) => matches!(f, "insort" | "insort_left" | "insort_right"),
        Some(("operator", f)) => {
            matches!(f, "setitem" | "delitem" | "iconcat")
                || (f.starts_with('i') && f.len() > 2 && {
                    let rest = &f[1..];
                    matches!(
                        rest,
                        "add"
                            | "and"
                            | "floordiv"
                            | "lshift"
                            | "mod"
                            | "mul"
                            | "matmul"
                            | "or"
                            | "pow"
                            | "rshift"
                            | "sub"
                            | "truediv"
                            | "xor"
                    )
                })
        }
        _ => false,
    }
}

/// `Some(verdict)` when `path` is a [`stdlib_mutates_first_arg`] function:
/// pure only when its first argument is a fresh local the function built.
/// Never a violation (an explicit `@pure` that passed before keeps passing);
/// otherwise unproven, so no silent cache is put on it.
fn mutating_stdlib_verdict(path: &str, call: &ExprCall, ctx: &PurityCtx) -> Option<CallVerdict> {
    if !stdlib_mutates_first_arg(path) {
        return None;
    }
    if let Some(Expr::Name(n)) = call.arguments.args.first() {
        let name = n.id.as_str();
        if ctx.is_local(name) && !ctx.is_param(name) && ctx.fresh.contains(name) {
            return Some(CallVerdict::Pure);
        }
    }
    Some(CallVerdict::Unproven(format!(
        "`{path}(...)` mutates its first argument, which is not a fresh local"
    )))
}

/// Verdict for a call resolved to a dotted module path (`math.sqrt`,
/// `datetime.datetime`, `numpy.zeros`).
fn module_path_verdict(path: &str) -> CallVerdict {
    if path_is_in_pure_module(path) {
        CallVerdict::Pure
    } else {
        CallVerdict::Unproven(format!(
            "calls `{path}`, which is outside the pure stdlib allow-list"
        ))
    }
}

/// Stdlib modules whose public callables are pure given pure arguments (no
/// I/O, no clocks, no entropy, no mutation of shared state). Mutable
/// containers built here (`collections.Counter`) are fine to *use* inside a
/// pure body; whether they may be *returned* from a cached function is the
/// return-annotation check's business.
fn path_is_in_pure_module(path: &str) -> bool {
    const PURE_MODULES: &[&str] = &[
        "math",
        "cmath",
        "operator",
        "itertools",
        "functools",
        "string",
        "re",
        "json",
        "statistics",
        "fractions",
        // `decimal` is deliberately absent: every `Decimal` operation reads
        // the thread's current context (`localcontext(prec=5)`), so a
        // cached result goes stale when the caller changes it.
        "numbers",
        "typing",
        "typing_extensions",
        "enum",
        "textwrap",
        "unicodedata",
        "base64",
        "binascii",
        "struct",
        "bisect",
        "heapq",
        "copy",
        "dataclasses",
        "abc",
        "collections",
        "datetime",
        "zoneinfo",
        "hashlib",
        "hmac",
        "difflib",
        "ipaddress",
        "urllib.parse",
        "html",
        "keyword",
        "codecs",
        "array",
        "types",
    ];
    if let Some(rest) = path.strip_prefix("os.path.") {
        return matches!(
            rest,
            "join"
                | "basename"
                | "dirname"
                | "splitext"
                | "split"
                | "normpath"
                | "normcase"
                | "commonpath"
                | "commonprefix"
                | "isabs"
                | "splitdrive"
                | "splitroot"
        );
    }
    if path.starts_with("typhon_runtime.") {
        return true;
    }
    // `pathlib`: building a path and the pure-path API are lexical, but a
    // concrete path's class methods and queries (`Path.cwd()`,
    // `Path.exists(p)`, `Path.stat(p)`) read the filesystem.
    if let Some(rest) = path.strip_prefix("pathlib.") {
        return matches!(rest, "Path" | "PosixPath" | "WindowsPath")
            || rest.starts_with("PurePath")
            || rest.starts_with("PurePosixPath")
            || rest.starts_with("PureWindowsPath");
    }
    PURE_MODULES.iter().any(|m| {
        path == *m
            || path
                .strip_prefix(m)
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

/// Method names that perform I/O, read a clock or entropy source, or drive a
/// resource — impure on any receiver.
fn is_io_method(method: &str) -> bool {
    matches!(
        method,
        "now"
            | "today"
            | "utcnow"
            | "read"
            | "write"
            | "read_text"
            | "write_text"
            | "read_bytes"
            | "write_bytes"
            | "readline"
            | "readlines"
            | "writelines"
            | "readinto"
            | "mkdir"
            | "unlink"
            | "rmdir"
            | "touch"
            | "rename"
            | "send"
            | "sendall"
            | "sendto"
            | "recv"
            | "recvfrom"
            | "connect"
            | "listen"
            | "accept"
            | "execute"
            | "executemany"
            | "commit"
            | "rollback"
            | "put_nowait"
            | "get_nowait"
            | "acquire"
            | "release"
            | "sleep"
            | "flush"
            | "seek"
            | "truncate"
            | "shuffle"
            | "randint"
            | "randrange"
            | "randbytes"
            | "choice"
            | "choices"
            | "sample"
            | "uniform"
            | "gauss"
            | "random"
            | "open"
            | "close"
            | "print"
            | "input"
            | "system"
            | "popen"
            | "kill"
            | "terminate"
            | "urandom"
    )
}

/// Logging-style method names; impure when the receiver looks like a logger.
fn is_logging_method(method: &str) -> bool {
    matches!(
        method,
        "warning"
            | "warn"
            | "info"
            | "debug"
            | "error"
            | "critical"
            | "exception"
            | "fatal"
            | "log"
    )
}

fn looks_like_logger(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "log" || lower == "logging" || lower.ends_with("logger") || lower.ends_with("_log")
}

/// Methods that mutate their receiver in place.
fn is_mutator_method(method: &str) -> bool {
    matches!(
        method,
        "append"
            | "extend"
            | "insert"
            | "pop"
            | "remove"
            | "clear"
            | "sort"
            | "reverse"
            | "update"
            | "setdefault"
            | "popitem"
            | "add"
            | "discard"
            | "appendleft"
            | "popleft"
            | "extendleft"
            | "rotate"
            | "__setitem__"
            | "__delitem__"
            | "__iadd__"
            | "difference_update"
            | "intersection_update"
            | "symmetric_difference_update"
    )
}

/// Non-mutating methods of the builtin types the walker can prove a
/// receiver to be.
fn is_pure_builtin_method(head: &str, method: &str) -> bool {
    match head {
        "str" => matches!(
            method,
            "upper"
                | "lower"
                | "strip"
                | "lstrip"
                | "rstrip"
                | "split"
                | "rsplit"
                | "splitlines"
                | "join"
                | "replace"
                | "startswith"
                | "endswith"
                | "find"
                | "rfind"
                | "index"
                | "rindex"
                | "count"
                | "format"
                | "format_map"
                | "encode"
                | "isdigit"
                | "isalpha"
                | "isalnum"
                | "isspace"
                | "isupper"
                | "islower"
                | "istitle"
                | "isnumeric"
                | "isdecimal"
                | "isidentifier"
                | "isprintable"
                | "isascii"
                | "title"
                | "capitalize"
                | "casefold"
                | "swapcase"
                | "center"
                | "ljust"
                | "rjust"
                | "zfill"
                | "partition"
                | "rpartition"
                | "removeprefix"
                | "removesuffix"
                | "expandtabs"
                | "translate"
                | "maketrans"
        ),
        "bytes" => matches!(
            method,
            "decode"
                | "hex"
                | "fromhex"
                | "upper"
                | "lower"
                | "strip"
                | "split"
                | "join"
                | "replace"
                | "startswith"
                | "endswith"
                | "find"
                | "count"
                | "index"
        ),
        "int" | "bool" => matches!(
            method,
            "bit_length"
                | "bit_count"
                | "to_bytes"
                | "from_bytes"
                | "conjugate"
                | "as_integer_ratio"
        ),
        "float" => matches!(
            method,
            "is_integer" | "as_integer_ratio" | "hex" | "fromhex" | "conjugate"
        ),
        "complex" => matches!(method, "conjugate"),
        "tuple" => matches!(method, "count" | "index"),
        "frozenset" => matches!(
            method,
            "union"
                | "intersection"
                | "difference"
                | "symmetric_difference"
                | "issubset"
                | "issuperset"
                | "isdisjoint"
                | "copy"
        ),
        "list" => matches!(method, "count" | "index" | "copy"),
        "dict" => matches!(method, "get" | "items" | "keys" | "values" | "copy"),
        "set" => matches!(
            method,
            "union"
                | "intersection"
                | "difference"
                | "symmetric_difference"
                | "issubset"
                | "issuperset"
                | "isdisjoint"
                | "copy"
        ),
        "Result" => matches!(
            method,
            "is_ok"
                | "is_err"
                | "unwrap"
                | "unwrap_or"
                | "unwrap_err"
                | "expect"
                | "ok"
                | "err"
                | "map"
                | "map_err"
                | "and_then"
                | "or_else"
                | "unwrap_or_else"
        ),
        _ => false,
    }
}

/// Decide whether a call to bare identifier `name` is permitted inside a
/// pure function body. Returns `None` if the call is fine, or a reason
/// string when it isn't.
///
/// Allowed callees:
/// - Pure builtins (`len`, `abs`, `int`, …) and Typhon constructors
///   (`Ok`, `Err`).
/// - Module-level user functions marked `@pure` / `@memo`.
/// - Module-level class names (their constructors run no side effects in
///   the default dataclass emission).
///
/// Anything else — including impure user functions and unknown identifiers
/// — is rejected so a `@pure` annotation can't paper over an impure callee.
fn check_callee_purity(name: &str, module: &ModuleScope) -> Option<String> {
    if is_pure_builtin(name) {
        return None;
    }
    if module.class_names.iter().any(|c| c == name) {
        return None;
    }
    match module.user_functions.get(name) {
        Some(true) => None,
        Some(false) => Some(format!(
            "pure functions must not call impure helper `{name}` — \
             mark `{name}` with `@pure` (or `@memo`) for transitive purity"
        )),
        None => {
            // Unknown identifier: either an imported function (we can't know
            // its purity without per-import metadata) or a name shadowed by a
            // parameter / local binding. Be conservative — reject anything
            // we can't prove pure rather than risk a false negative.
            Some(format!(
                "pure functions may only call pure-builtin helpers or other \
                 `@pure` / `@memo` functions; `{name}` is neither"
            ))
        }
    }
}

/// Conservative allow-list of CPython builtins whose contract is pure (no
/// I/O, no clocks, no entropy, no mutation of arguments). Constructors —
/// including the mutable containers `list` / `dict` / `set` / `bytearray`,
/// which are as pure to *build* as a display is — and basic transformations
/// are included. Lazy iterator builtins (`map`, `filter`, `zip`, ...) are
/// pure to use; whether a mutable or lazy result may escape a *cached*
/// function is the return-annotation check's business. `next` / `vars` /
/// `id` are deliberately absent: they advance or expose state the walker
/// cannot see.
fn is_pure_builtin(name: &str) -> bool {
    matches!(
        name,
        // Transformations / queries on immutable args.
        "abs" | "all" | "any" | "ascii" | "bin" | "bool" | "callable"
        | "chr" | "complex" | "divmod" | "enumerate" | "filter"
        | "float" | "format" | "frozenset" | "hasattr" | "hash" | "hex"
        | "int" | "isinstance" | "issubclass" | "iter" | "len"
        | "map" | "max" | "min" | "oct" | "ord" | "pow"
        | "range" | "repr" | "reversed" | "round" | "sorted" | "str"
        | "sum" | "tuple" | "type" | "zip" | "bytes" | "object"
        | "list" | "dict" | "set" | "bytearray" | "slice"
        // Typhon `Result` constructors emitted by the desugar pass.
        | "Ok" | "Err" | "Result"
    )
}

/// If `func` references a forbidden callable (I/O, entropy, clock), return a
/// concrete reason string. Otherwise return `None`. Import aliases are
/// expanded first, so `from datetime import datetime; datetime.now()` and
/// `import numpy as np; np.random.rand()` are both seen for what they are.
fn forbidden_callee(
    func: &Expr,
    args: &ruff_python_ast::Arguments,
    module: &ModuleScope,
) -> Option<String> {
    let raw = dotted_path(func)?;
    let path = module.resolve_path(&raw);
    // Bare-name builtins.
    if !path.contains('.') {
        match path.as_str() {
            "print" | "open" | "input" | "exec" | "eval" | "compile" | "breakpoint" | "exit"
            | "quit" | "setattr" | "delattr" | "globals" | "locals" | "__import__" => {
                return Some(format!(
                    "pure functions must not call `{path}` — it performs I/O or mutates state"
                ));
            }
            _ => return None,
        }
    }
    // Pure carve-outs under otherwise impure prefixes.
    if path_is_in_pure_module(&path) && !path.starts_with("datetime.") {
        return None;
    }
    let last = path.rsplit('.').next().unwrap_or("");
    if matches!(last, "now" | "today" | "utcnow") {
        return Some(format!(
            "pure functions must not read a clock — `{path}` is non-deterministic"
        ));
    }
    if path.starts_with("datetime.") {
        return None;
    }
    if let Some(rest) = path.strip_prefix("time.") {
        let no_time_arg = args.args.is_empty() && args.keywords.is_empty();
        let clock_read = match rest {
            "gmtime" | "localtime" | "ctime" | "asctime" => no_time_arg,
            "strftime" => args.args.len() + args.keywords.len() < 2,
            "strptime" | "mktime" | "struct_time" => false,
            _ => true,
        };
        if clock_read {
            return Some(format!(
                "pure functions must not read a clock or sleep — `{path}` is non-deterministic"
            ));
        }
        return None;
    }
    if path.starts_with("random.")
        || path.starts_with("secrets.")
        || path.starts_with("uuid.uuid")
        || path == "os.urandom"
        || path.split('.').any(|seg| seg == "random")
    {
        return Some(format!(
            "pure functions must not read entropy — `{path}` is non-deterministic"
        ));
    }
    // Stdlib module attributes.
    const IO_PREFIXES: &[&str] = &[
        "os.",
        "sys.stdout",
        "sys.stderr",
        "sys.stdin",
        "sys.exit",
        "sys.settrace",
        "sys.setrecursionlimit",
        "subprocess.",
        "socket.",
        "requests.",
        "urllib.",
        "httpx.",
        "aiohttp.",
        "logging.",
        "shutil.",
        "tempfile.",
        "glob.",
        "sqlite3.",
        "threading.",
        "multiprocessing.",
        "signal.",
        "atexit.",
        "getpass.",
        "webbrowser.",
        "smtplib.",
        "ftplib.",
        "http.",
        "select.",
        "selectors.",
        "asyncio.",
        "builtins.print",
        "builtins.open",
        "builtins.input",
    ];
    if IO_PREFIXES.iter().any(|p| path.starts_with(p)) {
        return Some(format!(
            "pure functions must not perform I/O — call `{path}` is impure"
        ));
    }
    None
}

fn dotted_path(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Name(n) => Some(n.id.as_str().to_owned()),
        Expr::Attribute(a) => {
            let base = dotted_path(&a.value)?;
            Some(format!("{}.{}", base, a.attr.as_str()))
        }
        _ => None,
    }
}

/// Render the `PurityFinding` list into diagnostics. Only explicit `@pure` /
/// `@memo` opt-ins produce hard errors when they fail the purity check —
/// auto-memoise findings stay silent (they only feed cache-decorator
/// injection on the functions that happen to pass). Returns the diagnostics
/// list; callers can still consult the findings vector unmodified to drive
/// memoise targets.
pub fn purity_diagnostics(findings: &[PurityFinding], path: &str, source: &str) -> Diagnostics {
    let mut diags = Diagnostics::new();
    for f in findings {
        if !f.declared_pure {
            continue;
        }
        if let Some(reason) = &f.violation {
            diags.push_error(TycError::impure_pure_fn(
                f.name.clone(),
                reason.clone(),
                path,
                source,
                f.span.0,
                f.span.1.saturating_sub(f.span.0).max(1),
            ));
        }
    }
    diags
}

// ── Lint passes ───────────────────────────────────────────────────────────────
//
// Lightweight syntactic warnings that supplement the main type-checker.  All
// of these emit `severity(Warning)` diagnostics; they never block a build on
// their own.  Each pass walks the parsed module once and collects findings
// into a [`Diagnostics`] bundle.

/// Walk every top-level / nested binding statement in `module` and warn when
/// a binding whose name names a credential is initialised from a raw string
/// literal of credential weight — see [`secrets`] for the name and value
/// rules (a clear credential name such as `DB_PASSWORD` on any
/// non-placeholder string; an ambiguous one such as `KEY` or `DATABASE_DSN`
/// only on a credential-shaped value).
///
/// The RHS must be a bare string literal; any non-literal RHS (function
/// call, attribute access, `os.getenv("…")`) is fine because it's likely
/// runtime-driven. A `comptime let X = env("…")` binding has its own
/// `contains_secret_literal` path inside `tyc build`
/// ([`comptime_secret_bindings`]); a `comptime let` initialised from a
/// literal is checked here like any other binding.
pub fn analyse_secret_literal_bindings(
    module: &ModModule,
    path: &str,
    source: &str,
    allow_secret_comptime: bool,
) -> Diagnostics {
    let mut diags = Diagnostics::new();
    if !allow_secret_comptime {
        walk_secret_literal_stmts(&module.body, path, source, &mut diags);
    }
    diags
}

fn walk_secret_literal_stmts(body: &[Stmt], path: &str, source: &str, diags: &mut Diagnostics) {
    for stmt in body {
        match stmt {
            Stmt::Assign(a) => {
                // `X = "literal"` (and chained `X = Y = "literal"`).
                let Some(value) = string_literal_value(&a.value) else {
                    continue;
                };
                for target in &a.targets {
                    record_secret_target(target, &value, source, path, diags);
                }
            }
            Stmt::AnnAssign(a) => {
                let Some(value) = a.value.as_deref().and_then(string_literal_value) else {
                    continue;
                };
                record_secret_target(&a.target, &value, source, path, diags);
            }
            Stmt::FunctionDef(f) => walk_secret_literal_stmts(&f.body, path, source, diags),
            Stmt::ClassDef(c) => walk_secret_literal_stmts(&c.body, path, source, diags),
            Stmt::If(i) => {
                walk_secret_literal_stmts(&i.body, path, source, diags);
                for clause in &i.elif_else_clauses {
                    walk_secret_literal_stmts(&clause.body, path, source, diags);
                }
            }
            Stmt::While(w) => {
                walk_secret_literal_stmts(&w.body, path, source, diags);
                walk_secret_literal_stmts(&w.orelse, path, source, diags);
            }
            Stmt::For(f) => {
                walk_secret_literal_stmts(&f.body, path, source, diags);
                walk_secret_literal_stmts(&f.orelse, path, source, diags);
            }
            Stmt::With(w) => walk_secret_literal_stmts(&w.body, path, source, diags),
            Stmt::Try(t) => {
                walk_secret_literal_stmts(&t.body, path, source, diags);
                walk_secret_literal_stmts(&t.orelse, path, source, diags);
                walk_secret_literal_stmts(&t.finalbody, path, source, diags);
                for h in &t.handlers {
                    let ruff_python_ast::ExceptHandler::ExceptHandler(h) = h;
                    walk_secret_literal_stmts(&h.body, path, source, diags);
                }
            }
            _ => {}
        }
    }
}

/// Warn on a bare-name assignment target. (A tuple / list target unpacks
/// the string into characters, none of which is a credential.)
fn record_secret_target(
    target: &Expr,
    value: &str,
    source: &str,
    path: &str,
    diags: &mut Diagnostics,
) {
    if let Expr::Name(n) = target {
        if secret_binding_warrants_warning(n.id.as_str(), value) {
            diags.push_warning(TycError::secret_literal_inline(
                n.id.as_str().to_owned(),
                path,
                source.to_owned(),
                n.range.start().to_usize(),
                n.id.as_str().len(),
            ));
        }
    }
}

/// The value of a bare string literal (`"foo"`, `'bar'`, `"""…"""`).
/// Concatenations (`"a" + "b"`) and f-strings are intentionally NOT treated
/// as literals — those forms suggest the user is composing the value
/// programmatically, even if the result is statically constant.
fn string_literal_value(expr: &Expr) -> Option<String> {
    match expr {
        Expr::StringLiteral(s) => Some(s.value.to_str().to_owned()),
        _ => None,
    }
}

/// Walk every `let` / `mut` / `AnnAssign` binding statement in `module`
/// and warn when the RHS is an empty collection literal (`[]`, `{}`,
/// `set()`) AND the binding carries no explicit type annotation.
///
/// Without an annotation the type checker falls back to `list[Unknown]` /
/// `dict[Unknown, Unknown]` / `set[Unknown]`, which behaves like `Any` and
/// silences later element-type mismatches. Annotated bindings (`let
/// xs: list[int] = []`) are fine because the annotation pins the element
/// type — they are NOT warned about. This pass deliberately does not
/// touch inference; it just surfaces the silent-`Any` case so the user
/// can opt into stricter typing by annotating.
pub fn analyse_empty_collection_bindings(
    module: &ModModule,
    path: &str,
    source: &str,
) -> Diagnostics {
    let mut diags = Diagnostics::new();
    walk_empty_collection_stmts(&module.body, path, source, &mut diags);
    diags
}

fn walk_empty_collection_stmts(body: &[Stmt], path: &str, source: &str, diags: &mut Diagnostics) {
    for stmt in body {
        match stmt {
            Stmt::Assign(a) => {
                // Unannotated `X = []` / `X = {}` / `X = set()`.
                let Some(literal) = empty_collection_kind(&a.value) else {
                    continue;
                };
                for target in &a.targets {
                    if let Expr::Name(n) = target {
                        let span_start = n.range.start().to_usize();
                        let length = n.id.as_str().len();
                        diags.push_warning(TycError::empty_collection_no_annotation(
                            n.id.as_str().to_owned(),
                            literal,
                            path,
                            source.to_owned(),
                            span_start,
                            length,
                        ));
                    }
                }
            }
            // `AnnAssign` carries an explicit annotation — never warns.
            Stmt::FunctionDef(f) => walk_empty_collection_stmts(&f.body, path, source, diags),
            Stmt::ClassDef(c) => walk_empty_collection_stmts(&c.body, path, source, diags),
            Stmt::If(i) => {
                walk_empty_collection_stmts(&i.body, path, source, diags);
                for clause in &i.elif_else_clauses {
                    walk_empty_collection_stmts(&clause.body, path, source, diags);
                }
            }
            Stmt::While(w) => {
                walk_empty_collection_stmts(&w.body, path, source, diags);
                walk_empty_collection_stmts(&w.orelse, path, source, diags);
            }
            Stmt::For(f) => {
                walk_empty_collection_stmts(&f.body, path, source, diags);
                walk_empty_collection_stmts(&f.orelse, path, source, diags);
            }
            Stmt::With(w) => walk_empty_collection_stmts(&w.body, path, source, diags),
            Stmt::Try(t) => {
                walk_empty_collection_stmts(&t.body, path, source, diags);
                walk_empty_collection_stmts(&t.orelse, path, source, diags);
                walk_empty_collection_stmts(&t.finalbody, path, source, diags);
                for h in &t.handlers {
                    let ruff_python_ast::ExceptHandler::ExceptHandler(h) = h;
                    walk_empty_collection_stmts(&h.body, path, source, diags);
                }
            }
            _ => {}
        }
    }
}

/// Classify `expr` as one of the recognised empty-collection literal
/// forms. Returns the human-readable label used in the diagnostic
/// message, or `None` when `expr` isn't an empty literal.
///
/// Recognised forms:
///   - `[]` — empty list literal.
///   - `{}` — empty dict literal (note: there is no empty-set literal in
///     Python; `{}` is always a dict).
///   - `set()` — bare call to `set` with no arguments.
fn empty_collection_kind(expr: &Expr) -> Option<&'static str> {
    match expr {
        Expr::List(l) if l.elts.is_empty() => Some("list literal `[]`"),
        Expr::Dict(d) if d.items.is_empty() => Some("dict literal `{}`"),
        Expr::Call(c) if c.arguments.args.is_empty() && c.arguments.keywords.is_empty() => {
            if let Expr::Name(n) = c.func.as_ref() {
                if n.id.as_str() == "set" {
                    return Some("set literal `set()`");
                }
            }
            None
        }
        _ => None,
    }
}

/// Mutable-default-parameter lint (`tyc::mutable_default_param`): a
/// `def f(xs: list[int] = [])` evaluates the literal once at definition
/// time, so every defaulted call mutates the same shared object. Walks
/// every function (including nested ones and methods inside class /
/// impl bodies) and flags list / dict / set / mutable-constructor
/// defaults on parameters.
pub fn analyse_mutable_default_params(module: &ModModule, path: &str, source: &str) -> Diagnostics {
    let mut diags = Diagnostics::new();
    walk_mutable_default_stmts(&module.body, path, source, &mut diags);
    diags
}

/// What makes a parameter default *mutable*: literal lists / dicts /
/// sets / comprehensions, and calls to the mutable builtin constructors.
/// Non-empty literals are just as shared as empty ones, so unlike
/// [`empty_collection_kind`] this matches any arity.
fn mutable_default_kind(expr: &Expr) -> Option<&'static str> {
    match expr {
        Expr::List(_) => Some("list literal"),
        Expr::Dict(_) => Some("dict literal"),
        Expr::Set(_) => Some("set literal"),
        Expr::ListComp(_) => Some("list comprehension"),
        Expr::DictComp(_) => Some("dict comprehension"),
        Expr::SetComp(_) => Some("set comprehension"),
        Expr::Call(c) => {
            if let Expr::Name(n) = c.func.as_ref() {
                match n.id.as_str() {
                    "list" => Some("`list()` constructor call"),
                    "dict" => Some("`dict()` constructor call"),
                    "set" => Some("`set()` constructor call"),
                    "bytearray" => Some("`bytearray()` constructor call"),
                    _ => None,
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

fn walk_mutable_default_stmts(body: &[Stmt], path: &str, source: &str, diags: &mut Diagnostics) {
    use ruff_text_size::Ranged;
    for stmt in body {
        match stmt {
            Stmt::FunctionDef(f) => {
                let all_params = f
                    .parameters
                    .posonlyargs
                    .iter()
                    .chain(f.parameters.args.iter())
                    .chain(f.parameters.kwonlyargs.iter());
                for p in all_params {
                    let Some(default) = p.default.as_deref() else {
                        continue;
                    };
                    if let Some(kind) = mutable_default_kind(default) {
                        let span_start = default.range().start().to_usize();
                        let length = default.range().end().to_usize() - span_start;
                        diags.push_warning(TycError::mutable_default_param(
                            p.parameter.name.as_str(),
                            kind,
                            path,
                            source.to_owned(),
                            span_start,
                            length,
                        ));
                    }
                }
                walk_mutable_default_stmts(&f.body, path, source, diags);
            }
            Stmt::ClassDef(c) => walk_mutable_default_stmts(&c.body, path, source, diags),
            Stmt::If(s) => {
                walk_mutable_default_stmts(&s.body, path, source, diags);
                for clause in &s.elif_else_clauses {
                    walk_mutable_default_stmts(&clause.body, path, source, diags);
                }
            }
            Stmt::While(s) => walk_mutable_default_stmts(&s.body, path, source, diags),
            Stmt::For(s) => walk_mutable_default_stmts(&s.body, path, source, diags),
            Stmt::With(s) => walk_mutable_default_stmts(&s.body, path, source, diags),
            Stmt::Try(t) => {
                walk_mutable_default_stmts(&t.body, path, source, diags);
                for h in &t.handlers {
                    let ruff_python_ast::ExceptHandler::ExceptHandler(h) = h;
                    walk_mutable_default_stmts(&h.body, path, source, diags);
                }
                walk_mutable_default_stmts(&t.orelse, path, source, diags);
                walk_mutable_default_stmts(&t.finalbody, path, source, diags);
            }
            _ => {}
        }
    }
}

/// `is` / `is not` against a literal operand (`tyc::is_literal_comparison`):
/// identity comparison with a fresh literal is interpreter-dependent —
/// CPython itself SyntaxWarns on it. Walks every comparison expression.
pub fn analyse_is_literal_comparisons(module: &ModModule, path: &str, source: &str) -> Diagnostics {
    use ruff_python_ast::visitor::source_order::{walk_expr, SourceOrderVisitor};
    use ruff_text_size::Ranged;
    struct V<'a> {
        path: &'a str,
        source: &'a str,
        diags: &'a mut Diagnostics,
    }
    fn is_value_literal(e: &Expr) -> bool {
        matches!(
            e,
            Expr::StringLiteral(_)
                | Expr::NumberLiteral(_)
                | Expr::BytesLiteral(_)
                | Expr::FString(_)
        )
    }
    impl<'a, 'b> SourceOrderVisitor<'a> for V<'b> {
        fn visit_expr(&mut self, e: &'a Expr) {
            if let Expr::Compare(cmp) = e {
                let mut left: &Expr = &cmp.left;
                for (op, right) in cmp.ops.iter().zip(cmp.comparators.iter()) {
                    if matches!(
                        op,
                        ruff_python_ast::CmpOp::Is | ruff_python_ast::CmpOp::IsNot
                    ) {
                        let lit = if is_value_literal(left) {
                            Some(left)
                        } else if is_value_literal(right) {
                            Some(right)
                        } else {
                            None
                        };
                        if let Some(lit) = lit {
                            let start = lit.range().start().to_usize();
                            let len = lit.range().end().to_usize() - start;
                            self.diags.push_warning(TycError::is_literal_comparison(
                                self.path,
                                self.source.to_owned(),
                                start,
                                len,
                            ));
                        }
                    }
                    left = right;
                }
            }
            walk_expr(self, e);
        }
    }
    let mut diags = Diagnostics::new();
    {
        let mut v = V {
            path,
            source,
            diags: &mut diags,
        };
        for stmt in &module.body {
            v.visit_stmt(stmt);
        }
    }
    diags
}

/// Late-binding closure lint (`tyc::loop_closure_capture`): a lambda or
/// nested `def` created inside a `for` loop that references the loop
/// variable captures the *binding*, not the iteration's value — every
/// deferred call observes the final value. Immediately-invoked lambdas
/// (`(lambda: i)()`) and parameters that shadow the loop name (the
/// `lambda i=i:` idiom) are exempt.
pub fn analyse_loop_closure_captures(module: &ModModule, path: &str, source: &str) -> Diagnostics {
    let mut diags = Diagnostics::new();

    fn target_names(e: &Expr, into: &mut Vec<String>) {
        match e {
            Expr::Name(n) => into.push(n.id.as_str().to_owned()),
            Expr::Tuple(t) => {
                for el in &t.elts {
                    target_names(el, into);
                }
            }
            Expr::List(l) => {
                for el in &l.elts {
                    target_names(el, into);
                }
            }
            Expr::Starred(s) => target_names(&s.value, into),
            _ => {}
        }
    }

    /// Collect references to `names` inside a closure body, skipping any
    /// name shadowed by the closure's own parameters.
    #[allow(clippy::type_complexity)]
    fn flag_captures_in_closure(
        params: Option<&Parameters>,
        body_exprs: &mut dyn FnMut(&mut dyn FnMut(&Expr)),
        names: &[String],
        path: &str,
        source: &str,
        diags: &mut Diagnostics,
    ) {
        use ruff_text_size::Ranged;
        let mut shadowed: Vec<&str> = params
            .map(|p| {
                p.posonlyargs
                    .iter()
                    .chain(p.args.iter())
                    .chain(p.kwonlyargs.iter())
                    .map(|a| a.parameter.name.as_str())
                    .collect()
            })
            .unwrap_or_default();
        // `*args` / `**kwargs` shadow too.
        if let Some(p) = params {
            if let Some(va) = &p.vararg {
                shadowed.push(va.name.as_str());
            }
            if let Some(ka) = &p.kwarg {
                shadowed.push(ka.name.as_str());
            }
        }
        let mut visit = |e: &Expr| {
            walk_names(e, &mut |n: &ruff_python_ast::ExprName| {
                let id = n.id.as_str();
                if names.iter().any(|t| t == id) && !shadowed.contains(&id) {
                    let start = n.range().start().to_usize();
                    let len = id.len();
                    diags.push_warning(TycError::loop_closure_capture(
                        id,
                        path,
                        source.to_owned(),
                        start,
                        len,
                    ));
                }
            });
        };
        body_exprs(&mut visit);
    }

    /// Walk an expression tree calling `f` on every Name (load) node,
    /// without descending into nested lambdas (their own pass handles
    /// them — and their params may shadow).
    fn walk_names(e: &Expr, f: &mut dyn FnMut(&ruff_python_ast::ExprName)) {
        use ruff_python_ast::visitor::source_order::{walk_expr, SourceOrderVisitor};
        struct V<'a> {
            f: &'a mut dyn FnMut(&ruff_python_ast::ExprName),
        }
        impl<'a, 'b> SourceOrderVisitor<'a> for V<'b> {
            fn visit_expr(&mut self, e: &'a Expr) {
                if let Expr::Name(n) = e {
                    (self.f)(n);
                    return;
                }
                if matches!(e, Expr::Lambda(_)) {
                    return;
                }
                walk_expr(self, e);
            }
        }
        let mut v = V { f };
        v.visit_expr(e);
    }

    /// Find closures in an expression tree (skipping immediately-invoked
    /// ones) and flag loop-name captures inside them.
    fn scan_expr_for_closures(
        e: &Expr,
        names: &[String],
        path: &str,
        source: &str,
        diags: &mut Diagnostics,
    ) {
        match e {
            Expr::Lambda(lam) => {
                let body = lam.body.clone();
                flag_captures_in_closure(
                    lam.parameters.as_deref(),
                    &mut |visit| visit(&body),
                    names,
                    path,
                    source,
                    diags,
                );
                // Still scan the lambda body for *nested* closures.
                scan_expr_for_closures(&lam.body, names, path, source, diags);
            }
            Expr::Call(c) => {
                // Immediately-invoked lambda: exempt the lambda itself but
                // scan its arguments.
                if matches!(c.func.as_ref(), Expr::Lambda(_)) {
                    for a in c.arguments.args.iter() {
                        scan_expr_for_closures(a, names, path, source, diags);
                    }
                    for k in c.arguments.keywords.iter() {
                        scan_expr_for_closures(&k.value, names, path, source, diags);
                    }
                    return;
                }
                scan_expr_for_closures(&c.func, names, path, source, diags);
                for a in c.arguments.args.iter() {
                    scan_expr_for_closures(a, names, path, source, diags);
                }
                for k in c.arguments.keywords.iter() {
                    scan_expr_for_closures(&k.value, names, path, source, diags);
                }
            }
            other => {
                use ruff_python_ast::visitor::source_order::{walk_expr, SourceOrderVisitor};
                struct V<'a> {
                    names: &'a [String],
                    path: &'a str,
                    source: &'a str,
                    diags: &'a mut Diagnostics,
                }
                impl<'a, 'b> SourceOrderVisitor<'a> for V<'b> {
                    fn visit_expr(&mut self, e: &'a Expr) {
                        if matches!(e, Expr::Lambda(_) | Expr::Call(_)) {
                            scan_expr_for_closures(
                                e,
                                self.names,
                                self.path,
                                self.source,
                                self.diags,
                            );
                            return;
                        }
                        walk_expr(self, e);
                    }
                }
                let mut v = V {
                    names,
                    path,
                    source,
                    diags,
                };
                v.visit_expr(other);
            }
        }
    }

    fn scan_stmts_for_closures(
        stmts: &[Stmt],
        names: &[String],
        path: &str,
        source: &str,
        diags: &mut Diagnostics,
    ) {
        for stmt in stmts {
            match stmt {
                Stmt::FunctionDef(f) => {
                    // A nested def in the loop body is a closure too.
                    let names_owned = names.to_vec();
                    let body = &f.body;
                    flag_captures_in_closure(
                        Some(&f.parameters),
                        &mut |visit| {
                            for s in body.iter() {
                                visit_stmt_exprs(s, visit);
                            }
                        },
                        &names_owned,
                        path,
                        source,
                        diags,
                    );
                }
                Stmt::Expr(e) => scan_expr_for_closures(&e.value, names, path, source, diags),
                Stmt::Assign(a) => scan_expr_for_closures(&a.value, names, path, source, diags),
                Stmt::AnnAssign(a) => {
                    if let Some(v) = &a.value {
                        scan_expr_for_closures(v, names, path, source, diags);
                    }
                }
                Stmt::Return(r) => {
                    if let Some(v) = &r.value {
                        scan_expr_for_closures(v, names, path, source, diags);
                    }
                }
                Stmt::If(s) => {
                    // Header use-positions can themselves hold a closure
                    // (`if (lambda: i)():`), so scan the test expressions too.
                    scan_expr_for_closures(&s.test, names, path, source, diags);
                    scan_stmts_for_closures(&s.body, names, path, source, diags);
                    for cl in &s.elif_else_clauses {
                        if let Some(test) = &cl.test {
                            scan_expr_for_closures(test, names, path, source, diags);
                        }
                        scan_stmts_for_closures(&cl.body, names, path, source, diags);
                    }
                }
                Stmt::While(s) => {
                    scan_expr_for_closures(&s.test, names, path, source, diags);
                    scan_stmts_for_closures(&s.body, names, path, source, diags);
                    scan_stmts_for_closures(&s.orelse, names, path, source, diags);
                }
                Stmt::For(s) => {
                    scan_expr_for_closures(&s.iter, names, path, source, diags);
                    scan_stmts_for_closures(&s.body, names, path, source, diags);
                    scan_stmts_for_closures(&s.orelse, names, path, source, diags);
                }
                Stmt::With(s) => {
                    for item in &s.items {
                        scan_expr_for_closures(&item.context_expr, names, path, source, diags);
                    }
                    scan_stmts_for_closures(&s.body, names, path, source, diags);
                }
                Stmt::Try(t) => {
                    scan_stmts_for_closures(&t.body, names, path, source, diags);
                    for h in &t.handlers {
                        let ruff_python_ast::ExceptHandler::ExceptHandler(h) = h;
                        if let Some(ty) = &h.type_ {
                            scan_expr_for_closures(ty, names, path, source, diags);
                        }
                        scan_stmts_for_closures(&h.body, names, path, source, diags);
                    }
                    scan_stmts_for_closures(&t.orelse, names, path, source, diags);
                    scan_stmts_for_closures(&t.finalbody, names, path, source, diags);
                }
                Stmt::Match(m) => {
                    scan_expr_for_closures(&m.subject, names, path, source, diags);
                    for case in &m.cases {
                        if let Some(guard) = &case.guard {
                            scan_expr_for_closures(guard, names, path, source, diags);
                        }
                        scan_stmts_for_closures(&case.body, names, path, source, diags);
                    }
                }
                _ => {}
            }
        }
    }

    /// Visit every expression in a statement (shallow walk that recurses
    /// through nested control flow but not into nested defs/lambdas —
    /// `flag_captures_in_closure` handles shadowing per closure).
    fn visit_stmt_exprs(stmt: &Stmt, f: &mut dyn FnMut(&Expr)) {
        match stmt {
            Stmt::Expr(e) => f(&e.value),
            Stmt::Assign(a) => f(&a.value),
            Stmt::AnnAssign(a) => {
                if let Some(v) = &a.value {
                    f(v);
                }
            }
            Stmt::Return(r) => {
                if let Some(v) = &r.value {
                    f(v);
                }
            }
            Stmt::If(s) => {
                f(&s.test);
                for st in &s.body {
                    visit_stmt_exprs(st, f);
                }
                for cl in &s.elif_else_clauses {
                    if let Some(t) = &cl.test {
                        f(t);
                    }
                    for st in &cl.body {
                        visit_stmt_exprs(st, f);
                    }
                }
            }
            Stmt::While(s) => {
                f(&s.test);
                for st in s.body.iter().chain(s.orelse.iter()) {
                    visit_stmt_exprs(st, f);
                }
            }
            Stmt::For(s) => {
                f(&s.iter);
                for st in s.body.iter().chain(s.orelse.iter()) {
                    visit_stmt_exprs(st, f);
                }
            }
            Stmt::With(s) => {
                // `context_expr` is a use position (`with cm(i) as r:`); the
                // `optional_vars` target is a binding, so — like assignment
                // and loop targets — it is deliberately not visited (the
                // walker only inspects loads; `walk_names` ignores context).
                for item in &s.items {
                    f(&item.context_expr);
                }
                for st in &s.body {
                    visit_stmt_exprs(st, f);
                }
            }
            Stmt::Try(t) => {
                for st in t
                    .body
                    .iter()
                    .chain(t.orelse.iter())
                    .chain(t.finalbody.iter())
                {
                    visit_stmt_exprs(st, f);
                }
                for h in &t.handlers {
                    let ruff_python_ast::ExceptHandler::ExceptHandler(h) = h;
                    // The exception-type expression is a use (`except E(i):`);
                    // the bound name (`as e`) is a binding and is skipped.
                    if let Some(ty) = &h.type_ {
                        f(ty);
                    }
                    for st in &h.body {
                        visit_stmt_exprs(st, f);
                    }
                }
            }
            Stmt::Match(m) => {
                f(&m.subject);
                for case in &m.cases {
                    // The case guard is a use position; the pattern binds.
                    if let Some(guard) = &case.guard {
                        f(guard);
                    }
                    for st in &case.body {
                        visit_stmt_exprs(st, f);
                    }
                }
            }
            _ => {}
        }
    }

    fn walk_module(stmts: &[Stmt], path: &str, source: &str, diags: &mut Diagnostics) {
        for stmt in stmts {
            match stmt {
                Stmt::For(s) => {
                    let mut names: Vec<String> = Vec::new();
                    target_names(&s.target, &mut names);
                    if !names.is_empty() {
                        scan_stmts_for_closures(&s.body, &names, path, source, diags);
                    }
                    walk_module(&s.body, path, source, diags);
                    walk_module(&s.orelse, path, source, diags);
                }
                Stmt::FunctionDef(f) => walk_module(&f.body, path, source, diags),
                Stmt::ClassDef(c) => walk_module(&c.body, path, source, diags),
                Stmt::If(s) => {
                    walk_module(&s.body, path, source, diags);
                    for cl in &s.elif_else_clauses {
                        walk_module(&cl.body, path, source, diags);
                    }
                }
                Stmt::While(s) => {
                    walk_module(&s.body, path, source, diags);
                    walk_module(&s.orelse, path, source, diags);
                }
                Stmt::With(s) => walk_module(&s.body, path, source, diags),
                Stmt::Try(t) => {
                    walk_module(&t.body, path, source, diags);
                    for h in &t.handlers {
                        let ruff_python_ast::ExceptHandler::ExceptHandler(h) = h;
                        walk_module(&h.body, path, source, diags);
                    }
                    walk_module(&t.orelse, path, source, diags);
                    walk_module(&t.finalbody, path, source, diags);
                }
                Stmt::Match(m) => {
                    for case in &m.cases {
                        walk_module(&case.body, path, source, diags);
                    }
                }
                _ => {}
            }
        }
    }

    walk_module(&module.body, path, source, &mut diags);
    diags
}

/// Names that, when referenced inside a type annotation, indicate the
/// user is reaching for a deprecated `typing.<Name>` alias even though
/// the import would have been rejected by `tyc::typing_alias_deprecated`.
/// The returned suggestion mirrors the migration target.
fn typing_alias_suggestion(name: &str) -> Option<&'static str> {
    match name {
        "List" => Some("list"),
        "Dict" => Some("dict"),
        "Tuple" => Some("tuple"),
        "Set" => Some("set"),
        "FrozenSet" => Some("frozenset"),
        "Type" => Some("type"),
        // Optional[T] -> T? (Typhon's nullable sugar). The suggestion is
        // a single concrete sigil rather than a generic spelling because
        // the migration is mechanical.
        "Optional" => Some("T?"),
        // Union[A, B] -> A | B.
        "Union" => Some("A | B"),
        _ => None,
    }
}

/// `tyc::return_in_except_star` — `return` / `break` / `continue` inside an
/// `except*` handler body.
///
/// CPython rejects these at *compile* time
/// (`SyntaxError: 'break', 'continue' and 'return' cannot appear in an
/// except* block`) because an `except*` handler can run more than once —
/// once per matching subgroup — so a jump out of it has no defined meaning.
/// Typhon accepted them, type-checked clean, built successfully, and emitted
/// a `build/main.py` that CPython refused to import: a pipeline-escape defect
/// (`F7`).
///
/// The rule is replicated exactly, verified against CPython 3.13's
/// `compile()`:
///
/// * `return` is rejected anywhere lexically inside the handler body, at any
///   statement-nesting depth, **except** inside a nested `def` / `class`
///   (which open a new function scope, so their `return` binds there).
/// * `break` / `continue` are rejected on the same terms, **except** when
///   they are bound to a `for` / `while` declared *inside* the handler body.
///   A jump in that loop's `else:` clause targets the *outer* loop, so it is
///   still rejected — matching CPython.
/// * The `try` body, the `else:` clause and the `finally:` clause of the same
///   `try` statement are *not* part of the `except*` block, and are not
///   flagged.
///
/// Only ever fires on code the emitted Python could not compile, so it is a
/// narrowing on already-crashing programs (the v1.0.0-alpha.2 carve-out),
/// never on a program that ran correctly.
pub fn analyse_except_star_control_flow(
    module: &ModModule,
    path: &str,
    source: &str,
) -> Diagnostics {
    let mut diags = Diagnostics::new();
    walk_for_except_star(&module.body, path, source, &mut diags);
    diags
}

/// Find every `except*` handler in `body` (descending through every
/// statement that can nest another statement, including nested functions and
/// classes) and scan its handler bodies.
fn walk_for_except_star(body: &[Stmt], path: &str, source: &str, diags: &mut Diagnostics) {
    for stmt in body {
        match stmt {
            Stmt::FunctionDef(f) => walk_for_except_star(&f.body, path, source, diags),
            Stmt::ClassDef(c) => walk_for_except_star(&c.body, path, source, diags),
            Stmt::If(i) => {
                walk_for_except_star(&i.body, path, source, diags);
                for clause in &i.elif_else_clauses {
                    walk_for_except_star(&clause.body, path, source, diags);
                }
            }
            Stmt::While(w) => {
                walk_for_except_star(&w.body, path, source, diags);
                walk_for_except_star(&w.orelse, path, source, diags);
            }
            Stmt::For(f) => {
                walk_for_except_star(&f.body, path, source, diags);
                walk_for_except_star(&f.orelse, path, source, diags);
            }
            Stmt::With(w) => walk_for_except_star(&w.body, path, source, diags),
            Stmt::Match(m) => {
                for case in &m.cases {
                    walk_for_except_star(&case.body, path, source, diags);
                }
            }
            Stmt::Try(t) => {
                walk_for_except_star(&t.body, path, source, diags);
                walk_for_except_star(&t.orelse, path, source, diags);
                walk_for_except_star(&t.finalbody, path, source, diags);
                for h in &t.handlers {
                    let ruff_python_ast::ExceptHandler::ExceptHandler(h) = h;
                    if t.is_star {
                        // `in_loop = false`: no loop declared inside this
                        // handler body has been entered yet, so any
                        // `break`/`continue` here would target a loop outside
                        // the `except*` block.
                        scan_except_star_body(&h.body, false, path, source, diags);
                    }
                    // Still descend so a nested `except*` inside a plain
                    // handler (or inside another `except*`) is checked too.
                    walk_for_except_star(&h.body, path, source, diags);
                }
            }
            Stmt::Return(_)
            | Stmt::Delete(_)
            | Stmt::TypeAlias(_)
            | Stmt::Assign(_)
            | Stmt::AugAssign(_)
            | Stmt::AnnAssign(_)
            | Stmt::Raise(_)
            | Stmt::Assert(_)
            | Stmt::Import(_)
            | Stmt::ImportFrom(_)
            | Stmt::Global(_)
            | Stmt::Nonlocal(_)
            | Stmt::Expr(_)
            | Stmt::Pass(_)
            | Stmt::Break(_)
            | Stmt::Continue(_)
            | Stmt::IpyEscapeCommand(_) => {}
        }
    }
}

/// Report every `return` / `break` / `continue` in an `except*` handler body
/// that CPython would reject. `in_loop` tracks whether we are inside a
/// `for` / `while` **body** declared within the handler — the only place a
/// `break` / `continue` is legal.
fn scan_except_star_body(
    body: &[Stmt],
    in_loop: bool,
    path: &str,
    source: &str,
    diags: &mut Diagnostics,
) {
    use ruff_text_size::Ranged;
    for stmt in body {
        match stmt {
            Stmt::Return(r) => {
                push_except_star_error("return", r.range(), path, source, diags);
            }
            Stmt::Break(b) if !in_loop => {
                push_except_star_error("break", b.range(), path, source, diags);
            }
            Stmt::Continue(c) if !in_loop => {
                push_except_star_error("continue", c.range(), path, source, diags);
            }
            // A `break` / `continue` bound to a loop declared inside the
            // handler is legal — nothing to report, nothing to descend into.
            Stmt::Break(_) | Stmt::Continue(_) => {}
            // A nested `def` / `class` opens a new function scope: its
            // `return` binds there, and CPython accepts it.
            Stmt::FunctionDef(_) | Stmt::ClassDef(_) => {}
            Stmt::If(i) => {
                scan_except_star_body(&i.body, in_loop, path, source, diags);
                for clause in &i.elif_else_clauses {
                    scan_except_star_body(&clause.body, in_loop, path, source, diags);
                }
            }
            Stmt::While(w) => {
                scan_except_star_body(&w.body, true, path, source, diags);
                // A jump in a loop's `else:` clause targets the *enclosing*
                // loop, not this one (verified against CPython 3.13).
                scan_except_star_body(&w.orelse, in_loop, path, source, diags);
            }
            Stmt::For(f) => {
                scan_except_star_body(&f.body, true, path, source, diags);
                scan_except_star_body(&f.orelse, in_loop, path, source, diags);
            }
            Stmt::With(w) => scan_except_star_body(&w.body, in_loop, path, source, diags),
            Stmt::Match(m) => {
                for case in &m.cases {
                    scan_except_star_body(&case.body, in_loop, path, source, diags);
                }
            }
            Stmt::Try(t) => {
                scan_except_star_body(&t.body, in_loop, path, source, diags);
                scan_except_star_body(&t.orelse, in_loop, path, source, diags);
                scan_except_star_body(&t.finalbody, in_loop, path, source, diags);
                for h in &t.handlers {
                    let ruff_python_ast::ExceptHandler::ExceptHandler(h) = h;
                    scan_except_star_body(&h.body, in_loop, path, source, diags);
                }
            }
            Stmt::Delete(_)
            | Stmt::TypeAlias(_)
            | Stmt::Assign(_)
            | Stmt::AugAssign(_)
            | Stmt::AnnAssign(_)
            | Stmt::Raise(_)
            | Stmt::Assert(_)
            | Stmt::Import(_)
            | Stmt::ImportFrom(_)
            | Stmt::Global(_)
            | Stmt::Nonlocal(_)
            | Stmt::Expr(_)
            | Stmt::Pass(_)
            | Stmt::IpyEscapeCommand(_) => {}
        }
    }
}

fn push_except_star_error(
    keyword: &str,
    range: ruff_text_size::TextRange,
    path: &str,
    source: &str,
    diags: &mut Diagnostics,
) {
    let start = range.start().to_usize();
    let length = range.end().to_usize().saturating_sub(start).max(1);
    diags.push_error(TycError::return_in_except_star(
        keyword,
        path,
        source.to_owned(),
        start,
        length,
    ));
}

/// Walk every annotation expression in `module` and warn when it
/// references a deprecated `typing.<Name>` alias by bare name (`List`,
/// `Dict`, `Tuple`, `Set`, `FrozenSet`, `Type`, `Optional`, `Union`).
/// The annotation is silently accepted as a forward-reference name; the
/// warning surfaces the inconsistency so users migrate to the built-in
/// lowercase / sugar forms.
pub fn analyse_typing_alias_annotations(
    module: &ModModule,
    path: &str,
    source: &str,
) -> Diagnostics {
    let mut diags = Diagnostics::new();
    walk_annotation_stmts(&module.body, path, source, &mut diags);
    diags
}

fn walk_annotation_stmts(body: &[Stmt], path: &str, source: &str, diags: &mut Diagnostics) {
    for stmt in body {
        match stmt {
            Stmt::AnnAssign(a) => {
                walk_annotation_expr(&a.annotation, path, source, diags);
            }
            Stmt::FunctionDef(f) => {
                if let Some(ret) = f.returns.as_deref() {
                    walk_annotation_expr(ret, path, source, diags);
                }
                for param in f.parameters.posonlyargs.iter() {
                    if let Some(ann) = param.parameter.annotation.as_deref() {
                        walk_annotation_expr(ann, path, source, diags);
                    }
                }
                for param in f.parameters.args.iter() {
                    if let Some(ann) = param.parameter.annotation.as_deref() {
                        walk_annotation_expr(ann, path, source, diags);
                    }
                }
                for param in f.parameters.kwonlyargs.iter() {
                    if let Some(ann) = param.parameter.annotation.as_deref() {
                        walk_annotation_expr(ann, path, source, diags);
                    }
                }
                if let Some(va) = f.parameters.vararg.as_deref() {
                    if let Some(ann) = va.annotation.as_deref() {
                        walk_annotation_expr(ann, path, source, diags);
                    }
                }
                if let Some(kw) = f.parameters.kwarg.as_deref() {
                    if let Some(ann) = kw.annotation.as_deref() {
                        walk_annotation_expr(ann, path, source, diags);
                    }
                }
                walk_annotation_stmts(&f.body, path, source, diags);
            }
            Stmt::ClassDef(c) => walk_annotation_stmts(&c.body, path, source, diags),
            Stmt::If(i) => {
                walk_annotation_stmts(&i.body, path, source, diags);
                for clause in &i.elif_else_clauses {
                    walk_annotation_stmts(&clause.body, path, source, diags);
                }
            }
            Stmt::While(w) => {
                walk_annotation_stmts(&w.body, path, source, diags);
                walk_annotation_stmts(&w.orelse, path, source, diags);
            }
            Stmt::For(f) => {
                walk_annotation_stmts(&f.body, path, source, diags);
                walk_annotation_stmts(&f.orelse, path, source, diags);
            }
            Stmt::With(w) => walk_annotation_stmts(&w.body, path, source, diags),
            Stmt::Try(t) => {
                walk_annotation_stmts(&t.body, path, source, diags);
                walk_annotation_stmts(&t.orelse, path, source, diags);
                walk_annotation_stmts(&t.finalbody, path, source, diags);
                for h in &t.handlers {
                    let ruff_python_ast::ExceptHandler::ExceptHandler(h) = h;
                    walk_annotation_stmts(&h.body, path, source, diags);
                }
            }
            _ => {}
        }
    }
}

/// Recurse into an annotation expression and report every name reference
/// that looks like a `typing.<Name>` alias. Walks subscripts (`List[int]`),
/// unions, tuples, and `Optional[T]` recursively so nested usages like
/// `dict[str, Optional[int]]` are flagged on the inner `Optional`, not
/// silently passed through.
fn walk_annotation_expr(expr: &Expr, path: &str, source: &str, diags: &mut Diagnostics) {
    match expr {
        Expr::Name(n) => {
            if let Some(suggestion) = typing_alias_suggestion(n.id.as_str()) {
                let span_start = n.range.start().to_usize();
                let length = n.id.as_str().len();
                diags.push_warning(TycError::typing_alias_in_annotation(
                    n.id.as_str().to_owned(),
                    suggestion,
                    path,
                    source.to_owned(),
                    span_start,
                    length,
                ));
            }
        }
        Expr::Subscript(s) => {
            // `List[int]` / `Optional[int]` / `Union[int, str]` / nested
            // forms. Visit both the head (which produces the warning when
            // it's a typing alias) and the slice (so inner annotations
            // like `list[Optional[int]]` still surface).
            walk_annotation_expr(&s.value, path, source, diags);
            walk_annotation_expr(&s.slice, path, source, diags);
        }
        Expr::Tuple(t) => {
            for e in &t.elts {
                walk_annotation_expr(e, path, source, diags);
            }
        }
        Expr::BinOp(b) => {
            // `A | B` union sugar — recurse so a `List | None` still
            // warns on the deprecated `List`.
            walk_annotation_expr(&b.left, path, source, diags);
            walk_annotation_expr(&b.right, path, source, diags);
        }
        Expr::Attribute(a) => {
            // `typing.List[int]` — only warn when the head is exactly
            // `typing`; any other `foo.List` is the user's own attribute.
            if let Expr::Name(head) = a.value.as_ref() {
                if head.id.as_str() == "typing" {
                    if let Some(suggestion) = typing_alias_suggestion(a.attr.as_str()) {
                        let span_start = a.range.start().to_usize();
                        let length = a.range.len().to_usize().max(1);
                        diags.push_warning(TycError::typing_alias_in_annotation(
                            a.attr.as_str().to_owned(),
                            suggestion,
                            path,
                            source.to_owned(),
                            span_start,
                            length,
                        ));
                    }
                }
            }
        }
        _ => {}
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod lint_tests {
    use super::*;
    use miette::Diagnostic as _;
    use tyc_syntax::preprocess::preprocess;

    /// Collect the `tyc::…` codes of a diagnostic set's warnings.
    fn warning_codes(diags: &Diagnostics) -> Vec<String> {
        diags
            .warnings()
            .iter()
            .filter_map(|w| w.code().map(|c| c.to_string()))
            .collect()
    }

    fn parse(src: &str) -> ModModule {
        let prep = preprocess(src);
        tyc_syntax::parse_module(&prep.python_source)
            .expect("parse failed")
            .into_syntax()
    }

    // ── Shared editor / CLI advisory aggregator ─────────────────────────────

    fn error_codes(diags: &Diagnostics) -> Vec<String> {
        diags
            .errors()
            .iter()
            .filter_map(|e| e.code().map(|c| c.to_string()))
            .collect()
    }

    fn target_errors(src: &str, target: (u8, u8)) -> Vec<String> {
        let prep = tyc_syntax::preprocess::expand_and_preprocess_mapped(src, false);
        let module = tyc_syntax::parse_module(&prep.python_source)
            .expect("parse failed")
            .into_syntax();
        let opts = LintOptions {
            python_target: Some(target),
            ..LintOptions::default()
        };
        let diags = editor_lint_diagnostics(
            &module,
            "x.ty",
            &prep.python_source,
            opts,
            &PerfLintContext::default(),
        );
        error_codes(&diags)
    }

    #[test]
    fn target_syntax_flags_3_15_comprehension_unpacking_on_3_13() {
        let src = "let lists = [[1], [2]]\nlet flat = [*xs for xs in lists]\n";
        let on_313 = target_errors(src, (3, 13));
        assert!(
            on_313.iter().any(|c| c.contains("requires_newer_python")),
            "expected requires_newer_python on 3.13; got {on_313:?}"
        );
        assert!(
            target_errors(src, (3, 15)).is_empty(),
            "3.15 has comprehension unpacking"
        );
    }

    #[test]
    fn unary_plus_literal_patterns_need_3_15() {
        let src = "def f(x: int) -> str:\n    match x:\n        case +1:\n            return \"one\"\n        case _:\n            return \"other\"\n";
        let on_313 = target_errors(src, (3, 13));
        assert!(
            on_313.iter().any(|c| c.contains("requires_newer_python")),
            "expected requires_newer_python on 3.13; got {on_313:?}"
        );
        assert!(
            target_errors(src, (3, 15)).is_empty(),
            "3.15 allows `case +1:`"
        );
        // Nested in sequence, mapping and class patterns too.
        for case in [
            "[+1, _]",
            "{+1: _}",
            "complex(+1)",
            "(+1 | 2)",
            "(\n            +1\n        )",
        ] {
            let src = format!(
                "def f(x: object) -> str:\n    match x:\n        case {case}:\n            return \"one\"\n        case _:\n            return \"other\"\n"
            );
            let on_313 = target_errors(&src, (3, 13));
            assert!(
                on_313.iter().any(|c| c.contains("requires_newer_python")),
                "expected requires_newer_python on 3.13 for {case}; got {on_313:?}"
            );
            let on_315 = target_errors(&src, (3, 15));
            assert!(
                on_315.is_empty(),
                "3.15 allows `case {case}:`; got {on_315:?}"
            );
        }
        // A `+` elsewhere on a case line is not a unary-plus pattern.
        let src = "def f(x: int) -> str:\n    match x:\n        case 1 if x + 1 > 0:\n            return \"one\"\n        case _:\n            return \"other\"\n";
        assert!(target_errors(src, (3, 13)).is_empty());
    }

    #[test]
    fn newer_stdlib_apis_are_gated_on_the_target() {
        for src in [
            "import re\nlet m = re.prefixmatch(\"a\", \"abc\")\nprint(m)\n",
            "import re as r\nprint(r.prefixmatch(\"a\", \"abc\"))\n",
            "from re import prefixmatch\nprint(prefixmatch(\"a\", \"abc\"))\n",
            "import math.integer\nprint(math.integer.isqrt(9))\n",
            "from math.integer import isqrt\nprint(isqrt(9))\n",
            "from math import integer\nprint(integer.isqrt(9))\n",
            "import math\nprint(math.integer.isqrt(9))\n",
        ] {
            let on_313 = target_errors(src, (3, 13));
            assert!(
                on_313.iter().any(|c| c.contains("requires_newer_python")),
                "expected requires_newer_python on 3.13 for {src:?}; got {on_313:?}"
            );
            assert!(
                target_errors(src, (3, 15)).is_empty(),
                "3.15 has it: {src:?}"
            );
        }
        // Not the stdlib module: a parameter named `re`, a local `math`
        // class, and an attribute of something else.
        for src in [
            "def f(re: str) -> None:\n    print(re.prefixmatch)\n",
            "class math:\n    integer: int = 1\nprint(math.integer)\n",
            "import re\nlet p = re.compile(\"a\")\nprint(p.match(\"a\"))\n",
            // Feature probes run fine on 3.13.
            "try:\n    from re import prefixmatch\nexcept ImportError:\n    prefixmatch = None\nprint(prefixmatch)\n",
            "try:\n    import math.integer\nexcept ImportError:\n    pass\n",
            "import re\nimport sys\nif sys.version_info >= (3, 15):\n    print(re.prefixmatch(\"a\", \"a\"))\n",
            "import re\nif hasattr(re, \"prefixmatch\"):\n    print(re.prefixmatch(\"a\", \"a\"))\n",
            "import re\nlet f = re.prefixmatch if hasattr(re, \"prefixmatch\") else re.match\nprint(f)\n",
        ] {
            assert!(
                target_errors(src, (3, 13)).is_empty(),
                "false positive on 3.13 for {src:?}"
            );
        }
    }

    #[test]
    fn pep_728_typed_dict_keywords_and_3_15_typing_names_are_gated() {
        for src in [
            "from typing import TypedDict\nclass M(TypedDict, closed=True):\n    name: str\n",
            "from typing import TypedDict as TD\nclass M(TD, extra_items=int):\n    name: str\n",
            "import typing\nclass M(typing.TypedDict, closed=True):\n    name: str\n",
            "from typing import TypedDict\nM = TypedDict(\"M\", {\"name\": str}, closed=True)\n",
            "from typing import TypeForm\nlet t: TypeForm[int] = int\n",
            "import typing\nprint(typing.disjoint_base)\n",
            // A local stdlib import beats a module-level backport.
            "from typing_extensions import TypedDict\ndef build() -> object:\n    from typing import TypedDict\n    return TypedDict(\"M\", {}, closed=True)\n",
            // A class attribute is not visible from the class's methods.
            "from typing import TypedDict\nclass Helper:\n    TypedDict: int = 1\n    def build(self) -> object:\n        return TypedDict(\"M\", {}, closed=True)\n",
            // Defaults are evaluated in the enclosing scope.
            "from typing import TypedDict\ndef build(TypedDict=TypedDict(\"M\", {}, closed=True)) -> None:\n    pass\n",
            // A comprehension target binds only inside the comprehension.
            "from typing import TypedDict\nlet items = [TypedDict for TypedDict in [1, 2]]\nclass M(TypedDict, closed=True):\n    name: str\n",
            // A parameter elsewhere does not shadow the module-level import.
            "from typing import TypedDict\nclass Helper:\n    TypedDict: int = 1\nclass M(TypedDict, closed=True):\n    name: str\n",
            "from typing import TypedDict, Any\ndef helper(TypedDict: Any) -> None:\n    pass\nclass M(TypedDict, closed=True):\n    name: str\n",
        ] {
            let on_313 = target_errors(src, (3, 13));
            assert!(
                on_313.iter().any(|c| c.contains("requires_newer_python")),
                "expected requires_newer_python on 3.13 for {src:?}; got {on_313:?}"
            );
            assert!(
                target_errors(src, (3, 15)).is_empty(),
                "3.15 has it: {src:?}"
            );
        }
        for src in [
            // typing_extensions backports PEP 728 to every target.
            "from typing_extensions import TypedDict\nclass M(TypedDict, closed=True):\n    name: str\n",
            // Not a TypedDict keyword.
            "from typing import TypedDict\nclass M(TypedDict, total=False):\n    name: str\n",
            "class Base:\n    pass\nclass M(Base, closed=True):\n    pass\n",
            // A feature probe.
            "import sys\nfrom typing import TypedDict\nif sys.version_info >= (3, 15):\n    class M(TypedDict, closed=True):\n        name: str\n",
            // A conditional-expression feature probe.
            "import sys\nfrom typing import TypedDict\nM = TypedDict(\"M\", {}, closed=True) if sys.version_info >= (3, 15) else dict\n",
            // A parameter shadows the import.
            "from typing import TypedDict\nfrom typing_extensions import TypedDict as Backport\nlet items = [(TypedDict := Backport) for _ in [1]]\nclass M(TypedDict, closed=True):\n    name: str\n",
            "from typing import TypedDict\nfrom typing_extensions import TypedDict as Backport\nmatch {\"factory\": Backport}:\n    case {\"factory\": TypedDict}:\n        print(TypedDict(\"M\", {}, closed=True))\n    case _:\n        pass\n",
            "from typing import TypedDict, Any\ndef build(TypedDict: Any) -> Any:\n    return TypedDict(\"M\", {}, closed=True)\n",
            "from typing import TypedDict\nlet build = lambda TypedDict: TypedDict(\"M\", {}, closed=True)\n",
        ] {
            assert!(
                target_errors(src, (3, 13)).is_empty(),
                "false positive on 3.13 for {src:?}: {:?}",
                target_errors(src, (3, 13))
            );
        }
    }

    #[test]
    fn newer_builtins_are_gated_on_the_target() {
        let src = "let fd = frozendict(a=1)\nlet m = sentinel(\"M\")\nprint(fd, m)\n";
        let on_313 = target_errors(src, (3, 13));
        assert_eq!(on_313.len(), 2, "{on_313:?}");
        assert!(target_errors(src, (3, 15)).is_empty());
        // A module's own `frozendict` is not the builtin.
        let own = "class frozendict:\n    x: int\ndef sentinel(n: str) -> str:\n    return n\nprint(frozendict(x=1), sentinel(\"a\"))\n";
        assert!(target_errors(own, (3, 13)).is_empty());
    }

    #[test]
    fn target_syntax_flags_3_14_forms_on_3_13() {
        for src in [
            "let name = \"x\"\nlet t = t\"hi {name}\"\n",
            "try:\n    pass\nexcept ValueError, TypeError:\n    pass\n",
        ] {
            assert_eq!(target_errors(src, (3, 13)).len(), 1, "{src:?}");
            assert!(target_errors(src, (3, 14)).is_empty(), "{src:?}");
        }
    }

    #[test]
    fn target_syntax_ignores_typhon_lazy_import() {
        // Typhon's own `lazy import` predates PEP 810 and works on every
        // target; it must not be judged against the target grammar.
        let src = "lazy import json\nprint(json.dumps(1))\n";
        assert!(
            target_errors(src, (3, 13)).is_empty(),
            "Typhon lazy import is valid on 3.13"
        );
    }

    #[test]
    fn target_syntax_check_is_off_without_a_target() {
        let src = "let flat = [*xs for xs in [[1]]]\n";
        let prep = preprocess(src);
        let module = parse(src);
        let diags = editor_lint_diagnostics(
            &module,
            "x.ty",
            &prep.python_source,
            LintOptions::default(),
            &PerfLintContext::default(),
        );
        assert!(error_codes(&diags).is_empty());
    }

    #[test]
    fn editor_lint_diagnostics_bundles_gather_and_lints() {
        // One independent-await run (gather advice) plus a mutable-default
        // param (lint) — the aggregator should surface both in one pass.
        let src = "\
async def fetch_a() -> int:
    return 1
async def fetch_b() -> int:
    return 2
async def load() -> int:
    let a = await fetch_a()
    let b = await fetch_b()
    return a + b
def f(xs: list[int] = []) -> int:
    return len(xs)
";
        let prep = preprocess(src);
        let module = parse(src);
        let diags = editor_lint_diagnostics(
            &module,
            "x.ty",
            &prep.python_source,
            LintOptions::default(),
            &PerfLintContext::default(),
        );
        let codes = warning_codes(&diags);
        assert!(
            codes.iter().any(|c| c.contains("gather_opportunity")),
            "expected gather_opportunity advice; got {codes:?}"
        );
        assert!(
            codes.iter().any(|c| c.contains("mutable_default_param")),
            "expected mutable_default_param lint; got {codes:?}"
        );
    }

    #[test]
    fn editor_lint_diagnostics_respects_suggest_gather_off() {
        let src = "\
async def fetch_a() -> int:
    return 1
async def fetch_b() -> int:
    return 2
async def load() -> int:
    let a = await fetch_a()
    let b = await fetch_b()
    return a + b
";
        let prep = preprocess(src);
        let module = parse(src);
        let opts = LintOptions {
            suggest_gather: false,
            ..LintOptions::default()
        };
        let diags = editor_lint_diagnostics(
            &module,
            "x.ty",
            &prep.python_source,
            opts,
            &PerfLintContext::default(),
        );
        let has_gather = warning_codes(&diags)
            .iter()
            .any(|c| c.contains("gather_opportunity"));
        assert!(
            !has_gather,
            "suggest_gather = false must silence the gather nudge"
        );
    }

    #[test]
    fn editor_lint_diagnostics_respects_suggest_perf_off() {
        // A `sorted(...)[0]` (perf_sorted_first) and a module-level-only
        // third-party import (lazy_import_opportunity) are both present; with
        // `suggest_perf = false` neither surfaces.
        let src = "\
import numpy as np
def first(xs: list[int]) -> int:
    return sorted(xs)[0]
def use_np() -> object:
    return np.array([1])
";
        let prep = preprocess(src);
        let module = parse(src);
        let on = editor_lint_diagnostics(
            &module,
            "x.ty",
            &prep.python_source,
            LintOptions::default(),
            &PerfLintContext::default(),
        );
        assert!(
            warning_codes(&on).iter().any(|c| c.contains("perf_")),
            "sanity: perf lints fire by default; got {:?}",
            warning_codes(&on)
        );
        let opts = LintOptions {
            suggest_perf: false,
            ..LintOptions::default()
        };
        let off = editor_lint_diagnostics(
            &module,
            "x.ty",
            &prep.python_source,
            opts,
            &PerfLintContext::default(),
        );
        let perf_hits: Vec<String> = warning_codes(&off)
            .into_iter()
            .filter(|c| c.contains("perf_") || c.contains("lazy_import_opportunity"))
            .collect();
        assert!(
            perf_hits.is_empty(),
            "suggest_perf = false must silence the whole perf family; got {perf_hits:?}"
        );
    }

    // ── Finding #3: empty_collection_no_annotation ──────────────────────────

    #[test]
    fn empty_list_no_annotation_warns() {
        // `let xs = []` — must warn.
        let prep = preprocess("let xs = []\n");
        let module = tyc_syntax::parse_module(&prep.python_source)
            .expect("parse failed")
            .into_syntax();
        let diags = analyse_empty_collection_bindings(&module, "x.ty", &prep.python_source);
        assert_eq!(
            diags.warnings().len(),
            1,
            "let xs = [] must warn; got {:?}",
            diags.warnings()
        );
    }

    #[test]
    fn empty_dict_no_annotation_warns() {
        let prep = preprocess("let d = {}\n");
        let module = tyc_syntax::parse_module(&prep.python_source)
            .expect("parse failed")
            .into_syntax();
        let diags = analyse_empty_collection_bindings(&module, "x.ty", &prep.python_source);
        assert_eq!(diags.warnings().len(), 1);
    }

    #[test]
    fn empty_set_call_no_annotation_warns() {
        let prep = preprocess("let s = set()\n");
        let module = tyc_syntax::parse_module(&prep.python_source)
            .expect("parse failed")
            .into_syntax();
        let diags = analyse_empty_collection_bindings(&module, "x.ty", &prep.python_source);
        assert_eq!(diags.warnings().len(), 1);
    }

    #[test]
    fn empty_list_with_annotation_silent() {
        // `let xs: list[int] = []` — annotation pins the element type, no warn.
        let prep = preprocess("let xs: list[int] = []\n");
        let module = tyc_syntax::parse_module(&prep.python_source)
            .expect("parse failed")
            .into_syntax();
        let diags = analyse_empty_collection_bindings(&module, "x.ty", &prep.python_source);
        assert!(
            diags.warnings().is_empty(),
            "annotated empty literal must NOT warn; got {:?}",
            diags.warnings()
        );
    }

    #[test]
    fn nonempty_list_silent() {
        let prep = preprocess("let xs = [1, 2, 3]\n");
        let module = tyc_syntax::parse_module(&prep.python_source)
            .expect("parse failed")
            .into_syntax();
        let diags = analyse_empty_collection_bindings(&module, "x.ty", &prep.python_source);
        assert!(diags.warnings().is_empty());
    }

    // ── Finding #4: typing_alias_in_annotation ──────────────────────────────

    #[test]
    fn list_in_annotation_warns() {
        let src = "def f(xs: List[int]) -> None:\n    pass\n";
        let module = parse(src);
        let diags =
            analyse_typing_alias_annotations(&module, "x.ty", &preprocess(src).python_source);
        assert_eq!(
            diags.warnings().len(),
            1,
            "`List[int]` annotation must warn; got {:?}",
            diags.warnings()
        );
    }

    #[test]
    fn optional_in_annotation_warns() {
        let src = "def f(x: Optional[int]) -> None:\n    pass\n";
        let module = parse(src);
        let diags =
            analyse_typing_alias_annotations(&module, "x.ty", &preprocess(src).python_source);
        assert_eq!(diags.warnings().len(), 1);
    }

    #[test]
    fn dict_in_annotation_warns() {
        let src = "def f(x: Dict[str, int]) -> None:\n    pass\n";
        let module = parse(src);
        let diags =
            analyse_typing_alias_annotations(&module, "x.ty", &preprocess(src).python_source);
        assert_eq!(diags.warnings().len(), 1);
    }

    #[test]
    fn union_in_annotation_warns() {
        let src = "def f(x: Union[int, str]) -> None:\n    pass\n";
        let module = parse(src);
        let diags =
            analyse_typing_alias_annotations(&module, "x.ty", &preprocess(src).python_source);
        assert_eq!(diags.warnings().len(), 1);
    }

    #[test]
    fn nested_optional_in_annotation_warns() {
        let src = "def f(x: list[Optional[int]]) -> None:\n    pass\n";
        let module = parse(src);
        let diags =
            analyse_typing_alias_annotations(&module, "x.ty", &preprocess(src).python_source);
        assert_eq!(
            diags.warnings().len(),
            1,
            "nested Optional must still warn; got {:?}",
            diags.warnings()
        );
    }

    #[test]
    fn return_type_alias_warns() {
        let src = "def f() -> List[int]:\n    return []\n";
        let module = parse(src);
        let diags =
            analyse_typing_alias_annotations(&module, "x.ty", &preprocess(src).python_source);
        assert_eq!(diags.warnings().len(), 1);
    }

    #[test]
    fn ann_assign_with_typing_alias_warns() {
        let src = "let xs: List[int] = [1, 2]\n";
        let prep = preprocess(src);
        let module = tyc_syntax::parse_module(&prep.python_source)
            .expect("parse failed")
            .into_syntax();
        let diags = analyse_typing_alias_annotations(&module, "x.ty", &prep.python_source);
        assert_eq!(diags.warnings().len(), 1);
    }

    #[test]
    fn lowercase_annotation_silent() {
        // The recommended form must not warn — it's exactly what we want.
        let src = "def f(xs: list[int]) -> None:\n    pass\n";
        let module = parse(src);
        let diags =
            analyse_typing_alias_annotations(&module, "x.ty", &preprocess(src).python_source);
        assert!(
            diags.warnings().is_empty(),
            "lowercase annotation must be silent; got {:?}",
            diags.warnings()
        );
    }

    #[test]
    fn typing_dot_alias_in_annotation_warns() {
        // `typing.List[int]` — fully-qualified form must also warn.
        let src = "def f(xs: typing.List[int]) -> None:\n    pass\n";
        let module = parse(src);
        let diags =
            analyse_typing_alias_annotations(&module, "x.ty", &preprocess(src).python_source);
        assert_eq!(diags.warnings().len(), 1);
    }

    // ── Finding #10: contains_secret_literal (inline string form) ───────────

    #[test]
    fn secret_literal_fires_on_string_assign() {
        let module = parse("API_TOKEN = \"abcd1234\"\n");
        let diags =
            analyse_secret_literal_bindings(&module, "x.ty", "API_TOKEN = \"abcd1234\"\n", false);
        assert_eq!(
            diags.warnings().len(),
            1,
            "API_TOKEN = string literal must warn; got {:?}",
            diags.warnings()
        );
    }

    #[test]
    fn secret_literal_fires_on_password_and_pwd() {
        let src = "DB_PASSWORD = \"secret\"\nDB_PWD = \"hunter2\"\n";
        let module = parse(src);
        let diags = analyse_secret_literal_bindings(&module, "x.ty", src, false);
        assert_eq!(diags.warnings().len(), 2);
    }

    #[test]
    fn secret_literal_fires_on_openai_api_key() {
        let src = "OPENAI_API_KEY = \"sk-foo\"\n";
        let module = parse(src);
        let diags = analyse_secret_literal_bindings(&module, "x.ty", src, false);
        assert_eq!(diags.warnings().len(), 1);
    }

    #[test]
    fn secret_literal_fires_on_my_secret() {
        let src = "MY_SECRET = \"abcd\"\n";
        let module = parse(src);
        let diags = analyse_secret_literal_bindings(&module, "x.ty", src, false);
        assert_eq!(diags.warnings().len(), 1);
    }

    #[test]
    fn secret_literal_fires_on_embedded_words() {
        let srcs = [
            "API_KEY_FOO = \"sk-foo\"\n",
            "FOO_API_KEY_BAR = \"sk-foo\"\n",
            "KEY_APIKEY = \"sk-foo\"\n",
            "myTokenValue = \"sk-foo\"\n",
            "APIKEY = \"1234\"\n",
            "APIKEYS = \"1234\"\n",
            "APITOKEN = \"abcd\"\n",
            "TOKEN123 = \"abcd\"\n",
            "my123TOKEN = \"abcd\"\n",
            "TOKENString = \"abcd\"\n",
            concat!("dbPASSWORD", "String = \"abcd\"\n"),
            "SSH_PRIVKEY = \"abcd\"\n",
            "AWS_CREDENTIALS = \"abcd\"\n",
            "SIGNING_KEY = \"abcd\"\n",
            "DBPASS = \"abcd\"\n",
            "ACCESSTOKEN = \"abcd\"\n",
            "SECRET_KEY_BASE = \"abcd\"\n",
            concat!("STRIPE_KEY = \"sk_", "live_4eC39HqLyjWDarjtT1zdp7dc\"\n"),
            "DATABASE_DSN = \"postgres://app:hunter2@db/prod\"\n",
        ];
        for src in srcs {
            let module = parse(src);
            let diags = analyse_secret_literal_bindings(&module, "x.ty", src, false);
            assert_eq!(diags.warnings().len(), 1, "Failed to flag {src:?}");
        }
    }

    #[test]
    fn secret_literal_silent_on_descriptive_names_and_placeholder_values() {
        // 2026-10-03 review §7.8: names that describe a credential, or an
        // ambiguous name holding an ordinary string, are not secrets.
        let srcs = [
            "PASS_THRESHOLD = \"0.75\"\n",
            "KEY_SEPARATOR = \"::\"\n",
            "PRIMARY_KEY = \"id\"\n",
            "SORT_KEY = \"created_at\"\n",
            "PUBLIC_KEY = \"-----BEGIN PUBLIC KEY-----MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA\"\n",
            "COOKIE_JAR = \"cookies.txt\"\n",
            "SESSION_COOKIE_NAME = \"sessionid\"\n",
            "SIGNING_ALGORITHM = \"HS256\"\n",
            "TOKEN_TYPE = \"Bearer\"\n",
            "AUTHORIZATION_URL = \"https://example.com/oauth/authorize\"\n",
            "AUTHORIZATION_HEADER = \"Authorization\"\n",
            "CREDENTIALS_PATH = \"~/.aws/credentials\"\n",
            "PWD = \"/home/user/project\"\n",
            "DATABASE_DSN = \"sqlite:///app.db\"\n",
            "SESSION_COOKIE = \"sessionid\"\n",
            "API_TOKEN = \"\"\n",
            "API_TOKEN = \"<your token here>\"\n",
            "PASSWORD = \"********\"\n",
        ];
        for src in srcs {
            let module = parse(src);
            let diags = analyse_secret_literal_bindings(&module, "x.ty", src, false);
            assert!(diags.warnings().is_empty(), "{src:?} must not warn");
        }
    }

    #[test]
    fn secret_literal_silent_on_env_lookup() {
        // The whole point of the lint: env-driven RHS should NOT warn.
        let src = "import os\nAPI_TOKEN = os.getenv(\"API_TOKEN\")\n";
        let module = parse(src);
        let diags = analyse_secret_literal_bindings(&module, "x.ty", src, false);
        assert!(
            diags.warnings().is_empty(),
            "env-driven RHS must not warn; got {:?}",
            diags.warnings()
        );
    }

    #[test]
    fn secret_literal_silent_on_unrelated_string_name() {
        // A regular `let username = "x"` must stay silent.
        let src = "username = \"alice\"\nMONKEY = \"chimp\"\n";
        let module = parse(src);
        let diags = analyse_secret_literal_bindings(&module, "x.ty", src, false);
        assert!(
            diags.warnings().is_empty(),
            "unrelated binding name must not warn; got {:?}",
            diags.warnings()
        );
    }

    #[test]
    fn secret_literal_fires_on_annassign_let() {
        // `let TOKEN: str = "abcd"` — AnnAssign path.
        let src = "let TOKEN: str = \"abcd\"\n";
        let prep = preprocess(src);
        let module = tyc_syntax::parse_module(&prep.python_source)
            .expect("parse failed")
            .into_syntax();
        let diags = analyse_secret_literal_bindings(&module, "x.ty", &prep.python_source, false);
        assert_eq!(
            diags.warnings().len(),
            1,
            "annotated let TOKEN must warn; got {:?}",
            diags.warnings()
        );
    }
}

#[cfg(test)]
mod purity_tests {
    use super::*;

    fn analyse(src: &str) -> Vec<PurityFinding> {
        let module = tyc_syntax::parse_module(src)
            .expect("parse failed")
            .into_syntax();
        analyse_purity(&module, false)
    }

    #[test]
    fn plain_pure_function_passes() {
        let findings = analyse("@pure\ndef add(a: int, b: int) -> int:\n    return a + b\n");
        assert_eq!(findings.len(), 1);
        assert!(findings[0].declared_pure);
        assert!(
            findings[0].violation.is_none(),
            "{:?}",
            findings[0].violation
        );
        assert!(!findings[0].memoise);
    }

    #[test]
    fn memo_decorator_sets_memoise() {
        let findings = analyse("@memo\ndef add(a: int, b: int) -> int:\n    return a + b\n");
        assert_eq!(findings.len(), 1);
        assert!(findings[0].memoise);
    }

    #[test]
    fn pure_memo_true_sets_memoise() {
        let findings =
            analyse("@pure(memo=True)\ndef add(a: int, b: int) -> int:\n    return a + b\n");
        assert_eq!(findings.len(), 1);
        assert!(findings[0].memoise);
    }

    #[test]
    fn pure_async_is_rejected() {
        let findings = analyse("@pure\nasync def fetch(a: int) -> int:\n    return a\n");
        assert_eq!(findings.len(), 1);
        let reason = findings[0].violation.as_ref().expect("expected violation");
        assert!(reason.contains("async"));
    }

    #[test]
    fn pure_raises_rejected() {
        let findings = analyse("@pure\ndef bad(x: int) -> int:\n    raise ValueError(\"no\")\n");
        assert_eq!(findings.len(), 1);
        let reason = findings[0].violation.as_ref().expect("expected violation");
        assert!(reason.contains("raise"));
    }

    #[test]
    fn pure_io_call_rejected() {
        let findings = analyse("@pure\ndef bad(x: int) -> int:\n    print(x)\n    return x\n");
        assert_eq!(findings.len(), 1);
        let reason = findings[0].violation.as_ref().expect("expected violation");
        assert!(reason.contains("print") || reason.contains("I/O"));
    }

    #[test]
    fn pure_random_call_rejected() {
        let findings = analyse("@pure\ndef pick() -> int:\n    return random.randint(0, 10)\n");
        assert_eq!(findings.len(), 1);
        let reason = findings[0].violation.as_ref().expect("expected violation");
        assert!(reason.contains("entropy") || reason.contains("non-deterministic"));
    }

    #[test]
    fn pure_clock_call_rejected() {
        let findings = analyse("@pure\ndef stamp() -> float:\n    return time.time()\n");
        assert_eq!(findings.len(), 1);
        let reason = findings[0].violation.as_ref().expect("expected violation");
        assert!(reason.contains("clock") || reason.contains("non-deterministic"));
    }

    #[test]
    fn non_pure_function_skipped() {
        let findings = analyse("def add(a: int, b: int) -> int:\n    return a + b\n");
        assert!(findings.is_empty(), "non-@pure fns should not be reported");
    }

    #[test]
    fn auto_memoise_does_not_force_purity_diagnostics() {
        // An impure helper without an explicit `@pure` decorator should not
        // become a hard build error just because the project opted in to
        // `[strictness] auto-memoise = true`. The auto-memoise flag is a
        // silent best-effort: a finding is recorded (so the memoise pass
        // knows to SKIP this one) but the diagnostic stage drops it.
        let src = "def fetch(url: str) -> str:\n    return open(url).read()\n";
        let module = tyc_syntax::parse_module(src).unwrap().into_syntax();
        let findings = analyse_purity(&module, /*auto_memoise=*/ true);
        assert_eq!(findings.len(), 1);
        // Not declared pure → never a hard error.
        assert!(!findings[0].declared_pure);
        // The purity check still ran and found the I/O call so the desugarer
        // knows not to inject `@functools.cache`.
        assert!(findings[0].violation.is_some());
        // And the diagnostic stage drops it because declared_pure is false.
        let diags = purity_diagnostics(&findings, "<test>", src);
        assert!(
            !diags.has_errors(),
            "auto-memoise must not surface hard errors: {:?}",
            diags.errors()
        );
    }

    #[test]
    fn auto_memoise_caches_passable_function() {
        // Counterpart to the above — a passable function should produce a
        // finding with `memoise = true && violation = None`, which the
        // build pipeline turns into a `@functools.cache` injection.
        let src = "def add(a: int, b: int) -> int:\n    return a + b\n";
        let module = tyc_syntax::parse_module(src).unwrap().into_syntax();
        let findings = analyse_purity(&module, /*auto_memoise=*/ true);
        assert_eq!(findings.len(), 1);
        assert!(!findings[0].declared_pure);
        assert!(findings[0].memoise);
        assert!(findings[0].violation.is_none());
    }

    // ── Phase 3 review-feedback regressions ────────────────────────────────

    #[test]
    fn pure_local_assignment_allowed() {
        // Bare-name assignment inside a pure body is local by Python scoping
        // (because `global` is already forbidden), so it must not be flagged
        // even when the same name is also bound at module scope.
        let findings = analyse(
            "PORT = 8080\n\n@pure\ndef add(a: int, b: int) -> int:\n    PORT = a + b\n    return PORT\n",
        );
        assert_eq!(findings.len(), 1);
        assert!(
            findings[0].violation.is_none(),
            "local rebinding of a name that happens to exist at module scope is not a side effect: {:?}",
            findings[0].violation
        );
    }

    #[test]
    fn pure_attribute_mutation_on_module_state_rejected() {
        // Mutating a module-level binding through `.attr` or `[idx]` IS a
        // side effect, even though bare-name assignments are local.
        let findings = analyse(
            "CACHE = {}\n\n@pure\ndef remember(k: int, v: int) -> int:\n    CACHE[k] = v\n    return v\n",
        );
        assert_eq!(findings.len(), 1);
        let reason = findings[0]
            .violation
            .as_ref()
            .expect("expected mutation violation");
        assert!(reason.contains("module-level state"), "got: {reason}");
    }

    #[test]
    fn pure_transitive_call_to_pure_helper_allowed() {
        let findings = analyse(
            "@pure\ndef double(x: int) -> int:\n    return x + x\n\n@pure\ndef quad(x: int) -> int:\n    return double(double(x))\n",
        );
        assert_eq!(findings.len(), 2);
        for f in &findings {
            assert!(f.violation.is_none(), "{:?}", f.violation);
        }
    }

    #[test]
    fn pure_transitive_call_to_impure_helper_rejected() {
        let findings = analyse(
            "def shout(s: str) -> str:\n    print(s)\n    return s\n\n@pure\ndef greet(name: str) -> str:\n    return shout(name)\n",
        );
        let greet = findings
            .iter()
            .find(|f| f.name == "greet")
            .expect("greet should be analysed");
        let reason = greet
            .violation
            .as_ref()
            .expect("expected transitive impurity");
        assert!(reason.contains("shout"), "got: {reason}");
    }

    #[test]
    fn pure_call_to_unknown_callable_rejected() {
        // Unknown identifiers (likely imported) can't be proven pure, so
        // reject them conservatively.
        let findings = analyse("@pure\ndef wrap(x: int) -> int:\n    return mystery(x)\n");
        let reason = findings[0]
            .violation
            .as_ref()
            .expect("expected unknown-callee rejection");
        assert!(reason.contains("mystery"), "got: {reason}");
    }

    #[test]
    fn pure_call_to_class_constructor_allowed() {
        let findings = analyse(
            "class Box:\n    value: int\n\n@pure\ndef wrap(x: int) -> Box:\n    return Box(x)\n",
        );
        let wrap = findings
            .iter()
            .find(|f| f.name == "wrap")
            .expect("wrap should be analysed");
        assert!(
            wrap.violation.is_none(),
            "class constructors are pure-callable: {:?}",
            wrap.violation
        );
    }

    #[test]
    fn memo_with_unhashable_param_rejected() {
        // `@memo` (or `@pure(memo=True)`) backs the cache with a dict keyed
        // on the args; a `list[int]` parameter would crash at runtime with
        // `TypeError: unhashable type`. Reject the annotation up front.
        let findings = analyse("@memo\ndef sum_all(xs: list[int]) -> int:\n    return 0\n");
        let reason = findings[0]
            .violation
            .as_ref()
            .expect("expected hashability violation");
        assert!(reason.contains("unhashable"), "got: {reason}");
    }

    // ── Beta hardening: attribute callees, module state, cache safety ──────

    fn analyse_auto(src: &str) -> Vec<PurityFinding> {
        let module = tyc_syntax::parse_module(src)
            .expect("parse failed")
            .into_syntax();
        analyse_purity(&module, /*auto_memoise=*/ true)
    }

    #[test]
    fn clock_reads_through_attribute_callees_are_rejected() {
        for src in [
            "import datetime\n@pure\ndef stamp() -> str:\n    return datetime.datetime.now().isoformat()\n",
            "from datetime import datetime\n@pure\ndef stamp() -> str:\n    return datetime.now().isoformat()\n",
            "import datetime\n@pure\ndef today() -> str:\n    return datetime.date.today().isoformat()\n",
            "import time as t\n@pure\ndef tick() -> float:\n    return t.perf_counter()\n",
        ] {
            let f = analyse(src);
            assert!(f[0].violation.is_some(), "must be rejected: {src}");
        }
    }

    #[test]
    fn logger_calls_and_io_methods_are_rejected() {
        for src in [
            "import logging\nlogger: logging.Logger = logging.getLogger(\"t\")\n@pure\ndef f(x: int) -> int:\n    logger.warning(\"x=%d\", x)\n    return x\n",
            "import pathlib\n@pure\ndef read(p: str) -> str:\n    return pathlib.Path(p).read_text()\n",
            "from typing import Iterator\n@pure\ndef take(it: Iterator[int]) -> int:\n    return next(it)\n",
            "@pure\ndef f(p: str) -> str:\n    with open(p) as fh:\n        return fh.name\n",
        ] {
            let f = analyse(src);
            assert!(f[0].violation.is_some(), "must be rejected: {src}");
        }
    }

    #[test]
    fn mutating_module_state_or_arguments_through_methods_is_rejected() {
        for src in [
            "REGISTRY: list[int] = []\n@pure\ndef register(x: int) -> int:\n    REGISTRY.append(x)\n    return len(REGISTRY)\n",
            "class Counter:\n    n: int = 0\n\n@pure\ndef bump(c: Counter) -> int:\n    c.n = c.n + 1\n    return c.n\n",
            "class Bag:\n    items: tuple[int, ...] = ()\n\n@pure\ndef put(b: Bag, x: int) -> int:\n    b.items.append(x)\n    return x\n",
        ] {
            let f = analyse(src);
            assert!(f[0].violation.is_some(), "must be rejected: {src}");
        }
    }

    #[test]
    fn reading_mutable_module_state_is_rejected() {
        for src in [
            "mut COUNTER: int = 0\n\n@pure\ndef offset(x: int) -> int:\n    return x + COUNTER\n",
            "COUNTER: int = 0\n\ndef tick() -> None:\n    global COUNTER\n    COUNTER += 1\n\n@pure\ndef offset(x: int) -> int:\n    return x + COUNTER\n",
        ] {
            let f = analyse(src);
            let offset = f.iter().find(|f| f.name == "offset").expect("offset finding");
            assert!(offset.violation.is_some(), "must be rejected: {src}");
        }
    }

    #[test]
    fn immutable_module_constants_and_pure_stdlib_calls_are_provably_pure() {
        let src = "\
import math
import json
from fractions import Fraction
SEP: str = \", \"
LIMIT: int = 10

@pure
def f(xs: tuple[int, ...], s: str) -> str:
    parts = [str(x) for x in xs]
    out: list[str] = []
    out.append(s.upper())
    return SEP.join(parts) + json.dumps(math.sqrt(LIMIT)) + str(Fraction(3, 2)) + \", \".join(out)
";
        let f = analyse(src);
        assert!(f[0].violation.is_none(), "{:?}", f[0].violation);
        assert!(f[0].unproven.is_none(), "{:?}", f[0].unproven);
        assert!(f[0].is_provably_pure());
    }

    #[test]
    fn unknown_method_calls_are_unproven_not_violations() {
        for src in [
            "class Point:\n    x: float\n\n@pure\ndef norm(p: Point) -> float:\n    return p.length()\n",
            "import numpy as np\n@pure\ndef f(x: float) -> float:\n    return np.sqrt(x)\n",
            "TABLE: dict[str, int] = {}\n@pure\ndef look(k: str) -> int:\n    return TABLE.get(k, 0)\n",
        ] {
            let f = analyse(src);
            assert!(f[0].violation.is_none(), "{src}: {:?}", f[0].violation);
            assert!(f[0].unproven.is_some(), "{src} must be unproven");
            assert!(!f[0].is_provably_pure());
        }
    }

    #[test]
    fn auto_memoise_requires_provable_purity_and_cache_safe_signatures() {
        let make =
            analyse_auto("def make(n: int) -> list[int]:\n    return [i for i in range(n)]\n");
        assert!(
            make[0].is_provably_pure(),
            "{:?} {:?}",
            make[0].violation,
            make[0].unproven
        );
        assert!(make[0].unshareable_return.is_some());
        assert!(!make[0].auto_cacheable());

        let evens = analyse_auto(
            "from typing import Iterator\ndef evens(n: int) -> Iterator[int]:\n    return filter(lambda v: v % 2 == 0, range(n))\n",
        );
        assert!(evens[0].unshareable_return.is_some());
        assert!(!evens[0].auto_cacheable());

        let scale = analyse_auto(
            "class Point:\n    x: float\n\ndef scale(p: Point, k: float) -> float:\n    return p.x * k\n",
        );
        let scale = scale.iter().find(|f| f.name == "scale").unwrap();
        assert!(
            scale.is_provably_pure(),
            "{:?} {:?}",
            scale.violation,
            scale.unproven
        );
        assert!(scale.uncacheable_params.is_some());
        assert!(!scale.auto_cacheable());

        let unproven =
            analyse_auto("import mylib\ndef area(w: float) -> float:\n    return mylib.area(w)\n");
        assert!(unproven[0].violation.is_none());
        assert!(!unproven[0].auto_cacheable());
        assert!(!unproven[0].callable_as_pure());

        let add = analyse_auto("def add(a: int, b: int) -> int:\n    return a + b\n");
        assert!(add[0].auto_cacheable());
        assert!(add[0].callable_as_pure());
    }

    #[test]
    fn frozen_classes_are_cache_safe_through_analyse_purity_with() {
        let src = "class Point:\n    x: bool\n\ndef scale(p: Point, k: bool) -> Point:\n    return Point(x=p.x and k)\n";
        let module = tyc_syntax::parse_module(src).unwrap().into_syntax();
        let plain = analyse_purity(&module, true);
        let scale = plain.iter().find(|f| f.name == "scale").unwrap();
        assert!(!scale.auto_cacheable());
        let frozen: HashSet<String> = ["Point".to_owned()].into_iter().collect();
        let with = analyse_purity_with(&module, true, &frozen);
        let scale = with.iter().find(|f| f.name == "scale").unwrap();
        assert!(
            scale.auto_cacheable(),
            "{:?} {:?} {:?} {:?}",
            scale.violation,
            scale.unproven,
            scale.unshareable_return,
            scale.uncacheable_params
        );
    }

    #[test]
    fn explicit_pure_still_trusts_unproven_calls_but_optimiser_does_not() {
        // An `@pure` author calling into an unknown module gets no error (as
        // before), yet the function is not handed to the optimiser as pure.
        let f = analyse(
            "import mylib\n@pure\ndef area(w: float) -> float:\n    return mylib.area(w)\n",
        );
        assert!(f[0].declared_pure);
        assert!(f[0].violation.is_none());
        assert!(f[0].unproven.is_some());
        assert!(
            f[0].callable_as_pure(),
            "explicit @pure is trusted for the callee set"
        );
        assert!(!f[0].is_provably_pure());
    }

    #[test]
    fn fresh_locals_may_be_mutated_in_place() {
        for src in [
            "@pure\ndef f(n: int) -> tuple[int, ...]:\n    out: list[int] = []\n    for i in range(n):\n        out.append(i)\n    return tuple(out)\n",
            "@pure\ndef g(xs: tuple[int, ...]) -> int:\n    ys = list(xs)\n    ys.sort()\n    return ys[0]\n",
        ] {
            let f = analyse(src);
            assert!(f[0].is_provably_pure(), "{src}: {:?} {:?}", f[0].violation, f[0].unproven);
        }
        // An aliased local is not fresh.
        let f = analyse("@pure\ndef h(xs: tuple[int, ...], ys: Bag) -> int:\n    zs = ys\n    zs.add(1)\n    return 0\n");
        assert!(f[0].violation.is_none());
        assert!(f[0].unproven.is_some());
    }

    #[test]
    fn class_names_at_marker_starts_matches_decorated_classes() {
        let src = "@dataclass\nclass A:\n    x: int\n\nclass B:\n    y: int\n";
        let module = tyc_syntax::parse_module(src).unwrap().into_syntax();
        let a_line = src.find("class A").unwrap() as u32;
        let b_line = src.find("class B").unwrap() as u32;
        assert_eq!(
            class_names_at_marker_starts(&module, &[a_line]),
            ["A".to_owned()].into_iter().collect()
        );
        assert_eq!(
            class_names_at_marker_starts(&module, &[b_line]),
            ["B".to_owned()].into_iter().collect()
        );
        // A marker past the class name (the body line) covers nothing.
        let body_line = src.find("    y: int").unwrap() as u32;
        assert!(class_names_at_marker_starts(&module, &[body_line]).is_empty());
    }

    // ── W3-04 / W3-05: silent memoisation must never change program output ──

    /// Cache decision for `name` under `auto-memoise` / `-O`, with `frozen`
    /// naming the `class NAME frozen:` classes.
    fn auto_decision(src: &str, name: &str, frozen: &[&str]) -> Option<CacheKind> {
        let module = tyc_syntax::parse_module(src)
            .expect("parse failed")
            .into_syntax();
        let frozen: HashSet<String> = frozen.iter().map(|s| (*s).to_owned()).collect();
        let findings = analyse_purity_with(&module, true, &frozen);
        let f = findings
            .iter()
            .find(|f| f.name == name)
            .unwrap_or_else(|| panic!("no finding for {name}"));
        f.cache_decision()
    }

    fn explicit_findings(src: &str) -> Vec<PurityFinding> {
        let module = tyc_syntax::parse_module(src)
            .expect("parse failed")
            .into_syntax();
        analyse_purity(&module, false)
    }

    #[test]
    fn plain_pure_under_o_needs_the_cache_safety_proof() {
        // `@pure` is a purity claim, not a cacheability claim: a mutable
        // return is shared between callers once cached.
        let src = "@pure\ndef window(n: int) -> list[int]:\n    return list(range(n))\n";
        assert_eq!(auto_decision(src, "window", &[]), None);
        // An explicit `@memo` is still honoured as written.
        let memo = explicit_findings(
            "@memo\ndef window(n: int) -> list[int]:\n    return list(range(n))\n",
        );
        assert_eq!(memo[0].cache_decision(), Some(CacheKind::Explicit));
        // A cache-safe `@pure` is cached by `-O`, as a bounded typed cache.
        let ok = "@pure\ndef add(a: int, b: int) -> int:\n    return a + b\n";
        assert_eq!(auto_decision(ok, "add", &[]), Some(CacheKind::Auto));
        // `@pure` without `-O` caches nothing.
        let plain = explicit_findings(ok);
        assert_eq!(plain[0].cache_decision(), None);
    }

    #[test]
    fn recursive_functions_are_never_cached_silently() {
        let direct =
            "@pure\ndef depth(n: int) -> int:\n    return 0 if n == 0 else depth(n - 1) + 1\n";
        assert_eq!(auto_decision(direct, "depth", &[]), None);
        let mutual = "@pure\ndef even(n: int) -> bool:\n    return True if n == 0 else odd(n - 1)\n\n@pure\ndef odd(n: int) -> bool:\n    return False if n == 0 else even(n - 1)\n";
        assert_eq!(auto_decision(mutual, "even", &[]), None);
        assert_eq!(auto_decision(mutual, "odd", &[]), None);
        // An explicit `@memo` recursion (the textbook `fib`) is unchanged,
        // and recursion is never a purity *error*.
        let fib = explicit_findings(
            "@memo\ndef fib(n: int) -> int:\n    return n if n < 2 else fib(n - 1) + fib(n - 2)\n",
        );
        assert!(fib[0].violation.is_none());
        assert_eq!(fib[0].cache_decision(), Some(CacheKind::Explicit));
    }

    #[test]
    fn mutable_dataclass_and_float_params_are_not_cache_keys() {
        // stress/.../05-knn-toy.ty: `@pure def dist(a: Point, ...)` on a
        // mutable dataclass raised `unhashable type: 'Point'` under -O.
        let knn = "class Point:\n    x: float\n    y: float\n\n@pure\ndef dist(a: Point, b: Point) -> float:\n    return (a.x - b.x) ** 2 + (a.y - b.y) ** 2\n";
        assert_eq!(auto_decision(knn, "dist", &[]), None);
        // `show(True)` after `show(1.0)`, `show(-0.0)` after `show(0.0)`.
        let show = "def show(x: float) -> str:\n    return repr(x)\n";
        assert_eq!(auto_decision(show, "show", &[]), None);
        // `(True,) == (1,)`: an int inside a tuple key is not sound.
        let tup = "def f(t: tuple[int, ...]) -> str:\n    return repr(t)\n";
        assert_eq!(auto_decision(tup, "f", &[]), None);
        let tup_bool = "def f(t: tuple[bool, ...]) -> int:\n    return len(t)\n";
        assert_eq!(auto_decision(tup_bool, "f", &[]), Some(CacheKind::Auto));
        // Top-level int / str / bytes / Optional are fine (typed=True).
        let ok = "def f(a: int, b: str, c: bytes, d: int | None) -> int:\n    return a\n";
        assert_eq!(auto_decision(ok, "f", &[]), Some(CacheKind::Auto));
    }

    #[test]
    fn frozendict_params_are_cache_keys_under_the_tuple_rule() {
        // PEP 814's frozendict hashes by its items: sound when its keys and
        // values are (`frozendict(a=True) == frozendict(a=1)`, so no ints).
        let ok = "def f(d: frozendict[bool, bool | None]) -> int:\n    return len(d)\n";
        assert_eq!(auto_decision(ok, "f", &[]), Some(CacheKind::Auto));
        let ints = "def f(d: frozendict[str, int]) -> int:\n    return len(d)\n";
        assert_eq!(auto_decision(ints, "f", &[]), None);
        // A plain dict never is.
        let dict = "def f(d: dict[bool, bool]) -> int:\n    return len(d)\n";
        assert_eq!(auto_decision(dict, "f", &[]), None);
    }

    #[test]
    fn callables_are_neither_cache_keys_nor_shareable_results() {
        let apply = "from typing import Callable\ndef apply_all(f: Callable[[int], int], xs: tuple[int, ...]) -> int:\n    return 0\n";
        assert_eq!(auto_decision(apply, "apply_all", &[]), None);
        let counter = "from typing import Callable\ndef make_counter(start: int) -> Callable[[], int]:\n    def step() -> int:\n        return start\n    return step\n";
        assert_eq!(auto_decision(counter, "make_counter", &[]), None);
        let f = explicit_findings(
            "@pure\ndef g(start: int) -> int:\n    def step() -> int:\n        return start\n    return start\n",
        );
        assert!(
            f[0].violation.is_none(),
            "nested defs are never a purity error"
        );
        assert!(f[0].unproven.is_some(), "a nested def is not provably pure");
    }

    #[test]
    fn user_classes_named_like_stdlib_immutables_are_not_trusted() {
        for (src, name) in [
            ("class Flag:\n    on: bool\n\ndef f(x: Flag) -> int:\n    return 1\n", "f"),
            ("class Path:\n    s: str\n\ndef f(x: int) -> Path:\n    return Path(s=str(x))\n", "f"),
            ("class Decimal:\n    v: int\n\ndef f(x: int) -> Decimal:\n    return Decimal(v=x)\n", "f"),
            ("class UUID:\n    v: int\n\ndef f(x: UUID) -> int:\n    return 1\n", "f"),
            ("class date:\n    d: int\n\ndef f(x: int) -> date:\n    return date(d=x)\n", "f"),
            ("class Pattern:\n    p: str\n\ndef f(x: int) -> Pattern:\n    return Pattern(p=str(x))\n", "f"),
            ("import mymod\ndef f(x: mymod.Flag) -> int:\n    return 1\n", "f"),
            ("import mymod\ndef f(x: int) -> mymod.Decimal:\n    return mymod.Decimal(x)\n", "f"),
            // An unimported `Decimal` cannot be resolved either.
            ("def f(x: int) -> Decimal:\n    return x\n", "f"),
        ] {
            assert_eq!(auto_decision(src, name, &[]), None, "{src}");
        }
        // The real stdlib types still resolve.
        let real =
            "from datetime import date\ndef f(x: int) -> date:\n    return date(2020, 1, x)\n";
        assert_eq!(auto_decision(real, "f", &[]), Some(CacheKind::Auto));
    }

    #[test]
    fn frozen_classes_are_only_deeply_immutable_when_their_fields_are() {
        let boxed = "class Box:\n    items: list[int]\n\ndef make(n: int) -> Box:\n    return Box(items=[n])\n\ndef size(b: Box) -> int:\n    return len(b.items)\n";
        assert_eq!(auto_decision(boxed, "make", &["Box"]), None);
        assert_eq!(auto_decision(boxed, "size", &["Box"]), None);
        let nt = "from typing import NamedTuple\nclass Pair(NamedTuple):\n    xs: list[int]\n\ndef make(n: int) -> Pair:\n    return Pair(xs=[n])\n";
        assert_eq!(auto_decision(nt, "make", &[]), None);
        let dc = "import dataclasses\n@dataclasses.dataclass(frozen=True)\nclass Cfg:\n    tags: list[str]\n\ndef make(n: int) -> Cfg:\n    return Cfg(tags=[str(n)])\n";
        assert_eq!(auto_decision(dc, "make", &[]), None);
        // A frozen class of immutable fields is a shareable result ...
        let ok = "class P:\n    x: float\n    tag: str\n\ndef make(n: int) -> P:\n    return P(x=float(n), tag=\"t\")\n";
        assert_eq!(auto_decision(ok, "make", &["P"]), Some(CacheKind::Auto));
        // ... but a float field makes it an unsound cache *key*.
        let key = "class P:\n    x: float\n\ndef f(p: P) -> str:\n    return repr(p.x)\n";
        assert_eq!(auto_decision(key, "f", &["P"]), None);
        // A custom `__eq__` (in an impl block) too.
        let eq = "class K:\n    b: bool\n\nclass __typhon_impl_K(object):\n    def __eq__(self, other: object) -> bool:\n        return True\n\ndef f(k: K) -> bool:\n    return k.b\n";
        assert_eq!(auto_decision(eq, "f", &["K"]), None);
        let key_ok = "class K:\n    b: bool\n\ndef f(k: K) -> bool:\n    return k.b\n";
        assert_eq!(auto_decision(key_ok, "f", &["K"]), Some(CacheKind::Auto));
    }

    #[test]
    fn asserts_are_walked_for_silent_caching_only() {
        let validate = "def validate(x: int) -> bool:\n    print(x)\n    return True\n\ndef check(x: int) -> int:\n    assert validate(x)\n    return x\n";
        assert_eq!(auto_decision(validate, "check", &[]), None);
        // examples/testing/test_calculator.ty: test functions were memoised.
        let test = "def add(a: int, b: int) -> int:\n    return a + b\n\ndef test_add() -> None:\n    assert add(1, 2) == 3\n";
        assert_eq!(auto_decision(test, "test_add", &[]), None);
        // An explicit `@pure` with an impure assert is not a new error.
        let f = explicit_findings(
            "@pure\ndef check(x: int) -> int:\n    assert print(x) is None\n    return x\n",
        );
        assert!(f[0].violation.is_none(), "{:?}", f[0].violation);
        assert!(f[0].unproven.is_some());
    }

    #[test]
    fn constructors_with_side_effects_and_class_attributes_are_unproven() {
        let post_init = "class P:\n    x: int\n\nclass __typhon_impl_P(object):\n    def __post_init__(self) -> None:\n        print(\"made\")\n\ndef mk(x: int) -> int:\n    let p = P(x=x)\n    return p.x\n";
        // `let` is stripped before this pass; parse the stripped form.
        let post_init = post_init.replace("let ", "");
        assert_eq!(auto_decision(&post_init, "mk", &[]), None);
        let plain_init = "class Bag:\n    def __init__(self) -> None:\n        print(\"bag\")\n\ndef mk(x: int) -> int:\n    b = Bag()\n    return x\n";
        assert_eq!(auto_decision(plain_init, "mk", &[]), None);
        let foreign_base = "from pydantic import BaseModel\nclass M(BaseModel):\n    x: int\n\ndef mk(x: int) -> int:\n    m = M(x=x)\n    return m.x\n";
        assert_eq!(auto_decision(foreign_base, "mk", &[]), None);
        let classvar = "from typing import ClassVar\nclass Config:\n    DEBUG: ClassVar[bool] = False\n\ndef f(x: int) -> int:\n    return x + 1 if Config.DEBUG else x\n";
        assert_eq!(auto_decision(classvar, "f", &[]), None);
        // A plain dataclass constructor and an enum member read stay pure.
        let ok = "import enum\nclass Color(enum.Enum):\n    RED = 1\n\nclass P:\n    x: int\n\ndef f(x: int) -> int:\n    p = P(x=x)\n    return p.x if Color.RED.value == 1 else 0\n";
        assert_eq!(auto_decision(ok, "f", &[]), Some(CacheKind::Auto));
        // None of this is a purity error for an explicit `@pure`.
        let f = explicit_findings(&post_init.replace("def mk", "@pure\ndef mk"));
        assert!(f[0].violation.is_none(), "{:?}", f[0].violation);
    }

    #[test]
    fn stdlib_calls_that_read_the_world_or_mutate_arguments_are_unproven() {
        for src in [
            "from pathlib import Path\ndef f(x: int) -> str:\n    return str(Path.cwd())\n",
            "from pathlib import Path\ndef f(p: str) -> bool:\n    return Path.exists(Path(p))\n",
            "import decimal\ndef f(x: str) -> str:\n    return str(decimal.Decimal(x) / 3)\n",
            "from decimal import Decimal\ndef f(x: str) -> str:\n    return str(Decimal(x) / 3)\n",
            "import heapq\nQUEUE: list[int] = []\n\ndef f(x: int) -> int:\n    heapq.heappush(QUEUE, x)\n    return x\n",
            "import bisect\nXS: list[int] = []\n\ndef f(x: int) -> int:\n    bisect.insort(XS, x)\n    return x\n",
            "import operator\nXS: list[int] = [0]\n\ndef f(x: int) -> int:\n    operator.setitem(XS, 0, x)\n    return x\n",
            "from heapq import heappush\nQUEUE: list[int] = []\n\ndef f(x: int) -> int:\n    heappush(QUEUE, x)\n    return x\n",
        ] {
            assert_eq!(auto_decision(src, "f", &[]), None, "{src}");
        }
        // No new purity *error* for the explicit form.
        let f = explicit_findings("import heapq\nQUEUE: list[int] = []\n\n@pure\ndef f(x: int) -> int:\n    heapq.heappush(QUEUE, x)\n    return x\n");
        assert!(f[0].violation.is_none(), "{:?}", f[0].violation);
        // A fresh local heap is fine.
        let fresh = "import heapq\ndef f(x: int) -> int:\n    h: list[int] = []\n    heapq.heappush(h, x)\n    return h[0]\n";
        assert_eq!(auto_decision(fresh, "f", &[]), Some(CacheKind::Auto));
    }

    #[test]
    fn purity_is_not_trusted_transitively_through_an_inconclusive_helper() {
        let src = "TABLE: dict[str, int] = {}\n\n@pure\ndef look(k: str) -> int:\n    return TABLE.get(k, 0)\n\ndef total(k: str) -> int:\n    return look(k) + 1\n";
        assert_eq!(auto_decision(src, "look", &[]), None);
        assert_eq!(auto_decision(src, "total", &[]), None);
        let ok = "@pure\ndef inc(k: int) -> int:\n    return k + 1\n\ndef total(k: int) -> int:\n    return inc(k) + 1\n";
        assert_eq!(auto_decision(ok, "total", &[]), Some(CacheKind::Auto));
    }
}

#[cfg(test)]
mod except_star_tests {
    use super::*;

    /// Collect the offending keywords `analyse_except_star_control_flow`
    /// reports, in source order.
    fn offenders(src: &str) -> Vec<String> {
        let module = tyc_syntax::parse_module(src)
            .expect("parse failed")
            .into_syntax();
        let diags = analyse_except_star_control_flow(&module, "t.py", src);
        diags
            .errors()
            .iter()
            .map(|e| {
                // The message is "`return` cannot appear in an `except*` block".
                let text = e.to_string();
                text.split('`').nth(1).unwrap_or_default().to_owned()
            })
            .collect()
    }

    // Every case below was verified against CPython 3.13 `compile()`: the
    // ones asserted to fire are exactly the ones that raise
    // `SyntaxError: 'break', 'continue' and 'return' cannot appear in an
    // except* block`, and the ones asserted clean compile successfully.

    #[test]
    fn bare_return_in_except_star_is_rejected() {
        assert_eq!(
            offenders(
                "def f():\n    try:\n        pass\n    except* ValueError:\n        return 1\n"
            ),
            vec!["return"]
        );
    }

    #[test]
    fn return_nested_in_compound_statements_is_rejected() {
        // CPython rejects a `return` at any statement depth inside the
        // handler — `if`, `for`, `while`, `with`, `match`, and a nested
        // `try`'s `finally` all still count as "inside the except* block".
        for src in [
            "def f():\n    try:\n        pass\n    except* ValueError:\n        if 1:\n            return 1\n",
            "def f():\n    try:\n        pass\n    except* ValueError:\n        for i in range(3):\n            return 1\n",
            "def f():\n    try:\n        pass\n    except* ValueError:\n        while 1:\n            return 1\n",
            "def f():\n    try:\n        pass\n    except* ValueError:\n        with open('x'):\n            return 1\n",
            "def f(x):\n    try:\n        pass\n    except* ValueError:\n        match x:\n            case 1:\n                return 1\n",
            "def f():\n    try:\n        pass\n    except* ValueError:\n        try:\n            pass\n        finally:\n            return 1\n",
        ] {
            assert_eq!(offenders(src), vec!["return"], "src: {src}");
        }
    }

    #[test]
    fn break_and_continue_bound_outside_are_rejected() {
        assert_eq!(
            offenders(
                "def f():\n    for j in range(2):\n        try:\n            pass\n        except* ValueError:\n            break\n"
            ),
            vec!["break"]
        );
        assert_eq!(
            offenders(
                "def f():\n    for j in range(2):\n        try:\n            pass\n        except* ValueError:\n            continue\n"
            ),
            vec!["continue"]
        );
    }

    #[test]
    fn break_bound_to_a_loop_inside_the_handler_is_allowed() {
        // CPython accepts this: the jump target is declared inside the
        // handler, so it never leaves the `except*` block.
        assert!(offenders(
            "def f():\n    try:\n        pass\n    except* ValueError:\n        for i in range(3):\n            break\n"
        )
        .is_empty());
        assert!(offenders(
            "def f():\n    try:\n        pass\n    except* ValueError:\n        while 1:\n            continue\n"
        )
        .is_empty());
    }

    #[test]
    fn jump_in_a_loop_else_clause_targets_the_outer_loop_and_is_rejected() {
        // `for ... else:` runs after the loop finishes, so a `break` there
        // binds to the *enclosing* loop — CPython rejects it.
        assert_eq!(
            offenders(
                "def f():\n    for j in range(2):\n        try:\n            pass\n        except* ValueError:\n            for i in range(3):\n                pass\n            else:\n                break\n"
            ),
            vec!["break"]
        );
    }

    #[test]
    fn nested_function_and_class_bodies_are_exempt() {
        assert!(offenders(
            "def f():\n    try:\n        pass\n    except* ValueError:\n        def g():\n            return 1\n"
        )
        .is_empty());
        assert!(offenders(
            "def f():\n    try:\n        pass\n    except* ValueError:\n        class C:\n            def m(self):\n                return 1\n"
        )
        .is_empty());
    }

    #[test]
    fn try_body_else_and_finally_are_not_part_of_the_except_star_block() {
        assert!(offenders(
            "def f():\n    try:\n        return 1\n    except* ValueError:\n        pass\n"
        )
        .is_empty());
        assert!(offenders(
            "def f():\n    try:\n        pass\n    except* ValueError:\n        pass\n    else:\n        return 1\n"
        )
        .is_empty());
        assert!(offenders(
            "def f():\n    try:\n        pass\n    except* ValueError:\n        pass\n    finally:\n        return 1\n"
        )
        .is_empty());
    }

    #[test]
    fn plain_except_is_never_flagged() {
        assert!(offenders(
            "def f():\n    try:\n        pass\n    except ValueError:\n        return 1\n"
        )
        .is_empty());
        assert!(offenders(
            "def f():\n    for j in range(2):\n        try:\n            pass\n        except ValueError:\n            continue\n"
        )
        .is_empty());
    }

    #[test]
    fn except_star_nested_inside_a_plain_handler_is_still_checked() {
        assert_eq!(
            offenders(
                "def f():\n    try:\n        pass\n    except ValueError:\n        try:\n            pass\n        except* TypeError:\n            return 1\n"
            ),
            vec!["return"]
        );
    }

    #[test]
    fn a_return_inside_a_nested_plain_handler_of_an_except_star_is_rejected() {
        // Lexically still inside the `except*` block — CPython rejects it.
        assert_eq!(
            offenders(
                "def f():\n    try:\n        pass\n    except* ValueError:\n        try:\n            pass\n        except TypeError:\n            return 1\n"
            ),
            vec!["return"]
        );
    }

    #[test]
    fn every_offender_is_reported_not_just_the_first() {
        let out = offenders(
            "def f():\n    for j in range(2):\n        try:\n            pass\n        except* ValueError:\n            if j:\n                return 1\n            break\n",
        );
        assert_eq!(out, vec!["return", "break"]);
    }

    #[test]
    fn diagnostic_carries_the_expected_code() {
        let module = tyc_syntax::parse_module(
            "def f():\n    try:\n        pass\n    except* ValueError:\n        return 1\n",
        )
        .expect("parse failed")
        .into_syntax();
        let diags = analyse_except_star_control_flow(&module, "t.py", "");
        let err = &diags.errors()[0];
        let code = miette::Diagnostic::code(err).expect("code").to_string();
        assert_eq!(code, "tyc::return_in_except_star");
    }
}
