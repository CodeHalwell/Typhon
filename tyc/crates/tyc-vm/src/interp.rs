//! Tree-walking interpreter — the heart of the VM.
//!
//! Walks the post-preprocess Typhon AST (which is just Python AST with `let`
//! / `mut` markers and a handful of injected sugar like `__typhon_Err__`).
//! The interpreter is deliberately straightforward: no JIT, no bytecode, no
//! cross-module incremental compilation. It exists so `tyc run foo.ty`
//! produces output without ever touching a `python` interpreter.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use indexmap::IndexMap;
use num_bigint::BigInt;
use num_traits::{Signed, Zero};
use ruff_python_ast::{
    self as ast, BoolOp, CmpOp, ExceptHandler, Expr, FStringPart, InterpolatedStringElement,
    ModModule, Mutability, Number, Operator, Parameters, Pattern, Stmt, UnaryOp,
};

use crate::env::{Env, EnvRef};
use crate::error::{
    attribute_error, index_error, name_error, not_implemented, type_error, value_error,
    zero_division, zero_division_floor_mod, zero_division_named, zero_division_negative_power,
    Unwind, VmException,
};
use crate::value::{
    Class, ClassField, DictMap, Function, GenExprState, GeneratorKind, GeneratorState, HashKey,
    Instance, IterState, NativeFn, ResumeFrame, Value, VmInt,
};

#[path = "cast.rs"]
mod cast;

/// One active generator body on the interpreter's generator stack.
pub enum GenFrame {
    /// Eager materialisation: yielded values are collected into the buffer
    /// and the call returns an iterator over them once the body completes.
    Eager(Vec<Value>),
    /// A lazy generator body being run or resumed (see
    /// [`Interpreter::generator_resume`]).
    Lazy(LazyCtx),
}

/// Bookkeeping for one activation of a lazy generator body.
pub struct LazyCtx {
    /// Frames recorded while a `yield` unwinds outward (innermost first).
    pub suspend: Vec<ResumeFrame>,
    /// Frames still to consume while re-entering — popped from the back, so
    /// outermost first. Empty once the yield point has been reached.
    pub resume: Vec<ResumeFrame>,
    /// The value `send()` delivers to the suspended yield expression.
    pub send: Option<Value>,
    /// An exception `throw()` / `close()` raises at the suspended yield.
    pub throw: Option<VmException>,
}

/// A call's evaluated arguments: positional values plus `(name, value)`
/// keyword pairs (with `*args` / `**kwargs` already flattened in).
type CallArgs = (Vec<Value>, Vec<(String, Value)>);

/// One class's resolved-method cache — method name → the resolved method, or a
/// cached negative (`None`) result. Keyed per class in `Interpreter::method_cache`.
type MethodTableCache = HashMap<String, Option<Rc<Function>>>;

pub struct Interpreter {
    pub root: EnvRef,
    /// Set only while an `async for` builds its iterator: the one place a
    /// hand-written `__aiter__` / `__anext__` object is iterable.
    async_iteration: bool,
    /// The builtins as installed, before the program can rebind any of
    /// them: a class's `__bases__` keeps the real `list` after `list = 7`.
    builtin_globals: HashMap<String, Value>,
    /// CPython's string constants and interned names: one shared object
    /// per text, so `"ab" is "ab"` and `Box.__name__ is "Box"` hold while
    /// a freshly built equal string stays a distinct object.
    interned: HashMap<String, Rc<String>>,
    /// Non-name-like string constants when no source is attached (unit
    /// harnesses); otherwise each unit's own [`SourceInfo::constants`].
    str_constants: HashMap<String, Rc<String>>,
    /// `sys.intern` of a runtime string: held weakly, as CPython's mortal
    /// interned strings are, so interning transient input doesn't keep it
    /// alive for the whole run.
    dyn_interned: HashMap<String, std::rc::Weak<String>>,
    pub stack_depth: usize,
    pub max_stack_depth: usize,
    /// Byte offset (into the current source) of the statement being
    /// executed — the raise site for traceback frames.
    pub current_offset: usize,
    /// Name + line-start table of the source the interpreter is currently
    /// executing. Swapped around sibling-module bodies so cross-module
    /// frames report the right file. `None` only in unit-test harnesses.
    pub current_source: Option<Rc<SourceInfo>>,
    /// `sys.argv` for the running script. `argv[0]` is conventionally the
    /// script path; `argv[1..]` are the user-supplied arguments. Populated
    /// by `lib::run_*`, not by the host process's own argv.
    pub script_argv: Vec<String>,
    /// Directory holding sibling `.ty` source files for cross-module
    /// imports. When set, `from .repo import X` (and bare `import repo`)
    /// resolves against `<source_root>/repo.ty`. Without this, multi-file
    /// projects can only be run via `tyc run --compile`.
    pub source_root: Option<std::path::PathBuf>,
    /// Cache of loaded user modules keyed by their package-qualified
    /// name (e.g. "repo" or "sub.util"). Lets the same module be imported
    /// from multiple files without re-evaluating its body.
    pub module_cache: HashMap<String, Value>,
    /// Dotted package of the module currently executing, as segments —
    /// `["app", "domain"]` while running `src/app/domain/orders.ty`, and
    /// empty at the source root. Saved and restored around a sibling
    /// module's body exactly like `current_source`.
    ///
    /// This is what makes a relative import inside a sub-package resolve.
    /// Every `from .sibling import X` used to be resolved against
    /// `source_root` regardless of where the importing file lived, so
    /// `src/app/domain/orders.ty` looked for `src/sibling.ty` — which is why
    /// `tyc run` failed on every multi-package example app while
    /// `tyc build` + CPython succeeded.
    pub current_package: Vec<String>,
    /// Stack of active generator bodies. A lazy generator body runs under a
    /// [`GenFrame::Lazy`] context that records where it suspends; a body the
    /// tree-walker cannot resume (a `yield` nested inside an expression, an
    /// `async` generator) runs eagerly to completion under
    /// [`GenFrame::Eager`], collecting its yields. The stack supports
    /// nested / recursive generators. See `GENERATOR_CAP`.
    pub gen_stack: Vec<GenFrame>,
    /// Name of the module whose top-level body is executing (`__main__` for
    /// the entry file, the package-qualified name for a loaded sibling).
    /// Stamped onto every class built there (`__typhon_module__`) for
    /// `object.__repr__`'s `<module.Class object at …>`.
    pub current_module_name: String,
    /// `(module, alias)` pairs declared with `lazy import ALIAS = MODULE`
    /// (the preprocessor rewrites them to `import MODULE as ALIAS`; this set
    /// tells the import statement to bind a deferred proxy instead —
    /// `typhon_runtime.lazy.lazy_import` semantics).
    pub lazy_import_aliases: std::collections::HashSet<(String, String)>,
    /// Names of modules currently being loaded via `try_load_typhon_module`.
    /// Guards against a module that imports itself (directly or through a
    /// cycle) re-entering the loader and overflowing the host stack — e.g.
    /// a file named `enum.ty` that does `from enum import Enum` would
    /// otherwise try to load itself forever.
    pub loading_modules: std::collections::HashSet<String>,
    /// Stack of `(defining_class, self_value)` frames for in-flight method
    /// calls. Lets zero-arg `super()` resolve the next method up the MRO
    /// and bind `self`. Pushed when a bound method / `__call__` /
    /// `__post_init__` is invoked, popped on the way out.
    pub method_stack: Vec<(Rc<Class>, Value)>,
    /// Stack of exceptions currently being handled (one frame per active
    /// `except` body). A bare `raise` re-raises the top of this stack.
    pub active_exceptions: Vec<VmException>,
    /// Forward-declared `type` aliases that couldn't be evaluated on their
    /// first (eager) bind because a referenced class wasn't defined yet —
    /// keyed by alias name → its RHS expression. They're re-resolved after
    /// the module body runs (`resolve_type_aliases`) for the import path,
    /// and forced on demand when used mid-body (`force_alias`), mirroring
    /// the lazy evaluation CPython gives a `TypeAliasType`.
    pub unresolved_aliases: HashMap<String, Expr>,
    /// Builtin extension registries from loaded sibling modules. Keyed by
    /// module name, stores the `type → method → free_fn_name` registry so
    /// that a consumer module can merge imported extensions into its own
    /// rewrite pass. (#202)
    pub builtin_ext_registries: HashMap<String, tyc_analyse::ExtensionRegistry>,
    /// Resolved-method cache: `class pointer → (method name → resolved method)`,
    /// caching negative (`None`) results too. A warm [`Interpreter::find_method`]
    /// is then a single map probe with no base-chain walk. Cleared wholesale
    /// whenever a class's method table is mutated (the impl-block merge) — that
    /// happens at module-load time, never inside a hot call loop, so a full
    /// clear is cheap and trivially correct: no stale entry can survive, in the
    /// mutated class or any subclass that inherited from it. The `usize` key is
    /// the class's stable `Rc` address (classes are never dropped, so it is a
    /// permanent identity — the same assumption `HashKey::Instance` relies on).
    pub method_cache: RefCell<HashMap<usize, MethodTableCache>>,
    /// How many `asyncio.run(...)` calls are on the stack — the VM's stand-in
    /// for CPython's "running event loop". `typhon_runtime.tasks.spawn`
    /// (the `go` lowering) and `asyncio.create_task` need one and raise
    /// CPython's `RuntimeError: no running event loop` at zero, whether the
    /// caller is a coroutine or a sync helper: it is the dynamic extent of
    /// the loop that matters, exactly as in CPython.
    pub running_loop_depth: usize,
    /// The function whose body is executing (`None` at module level) — the
    /// frame a caught exception's `__traceback__` ends in, so a chained
    /// traceback names the catching function the way CPython's does.
    pub current_function: Option<Rc<Function>>,
    /// Lowest native stack address a call may start at (0 = the platform
    /// cannot report the stack, no check): below it a call raises
    /// `RecursionError` rather than overflowing the host stack. See
    /// `crate::stack`.
    pub stack_floor: usize,
    /// Lists and dicts whose `repr` is being built (CPython's
    /// `Py_ReprEnter`): met again inside themselves they render as `[...]`
    /// / `{...}`.
    pub repr_active: std::collections::HashSet<usize>,
    /// Every `type` alias statement executed, by name, for `as!` (see
    /// `cast`).
    pub(crate) alias_defs: HashMap<String, Vec<Rc<cast::AliasDef>>>,
    /// The base expression of each `NewType` object, by object address.
    pub(crate) newtype_defs: HashMap<usize, cast::NewTypeDef>,
}

/// Upper bound on values an eagerly-evaluated generator may yield before the
/// VM gives up. Bounds the worst case (an unbounded `while True: yield`) to a
/// clear error instead of an unbounded hang; `tyc build` runs such generators
/// lazily on CPython.
const GENERATOR_CAP: usize = 1_000_000;

impl Default for Interpreter {
    fn default() -> Self {
        Self::new()
    }
}

/// Filename + per-line byte offsets of a source the VM executes, for
/// traceback frame rendering. Line starts are sorted; `line_of` is a
/// binary search.
pub struct SourceInfo {
    pub name: String,
    pub line_starts: Vec<usize>,
    pub lines: Vec<String>,
    /// Parsed-buffer line → user-source line (0-based); empty when the
    /// two coincide. See [`SourceInfo::mapped`].
    pub line_map: Vec<usize>,
    /// This compilation unit's string constants that are not name-like:
    /// CPython shares equal literals within one module (or one `eval`) but
    /// never across them. Living here, the pool goes when the unit does.
    pub constants: RefCell<HashMap<String, Rc<String>>>,
}

impl SourceInfo {
    pub fn new(name: impl Into<String>, source: &str) -> Self {
        let mut line_starts = vec![0usize];
        for (i, b) in source.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(i + 1);
            }
        }
        Self {
            name: name.into(),
            line_starts,
            lines: source.lines().map(|l| l.to_owned()).collect(),
            line_map: Vec::new(),
            constants: RefCell::new(HashMap::new()),
        }
    }
    /// A source whose AST offsets index `python_source` (the preprocessed,
    /// sugar-expanded buffer the parser saw) while frames must report the
    /// line the user wrote: `line_map[i]` is the 0-based `original` line
    /// that `python_source` line `i` came from (the table
    /// `preprocess::expand_and_preprocess_mapped` composes, the same one
    /// `tyc check` reports through). Without it every `?`, with-chain,
    /// `rescue` or `gather:` above a frame shifted its line number, and the
    /// printed text was the lowered Python (`__typhon_checked_cast__(…)`).
    pub fn mapped(
        name: impl Into<String>,
        python_source: &str,
        original: &str,
        line_map: &[usize],
    ) -> Self {
        let mut info = Self::new(name, python_source);
        if !line_map.is_empty() {
            let original = original.strip_prefix('\u{feff}').unwrap_or(original);
            info.lines = original.lines().map(|l| l.to_owned()).collect();
            info.line_map = line_map.to_vec();
        }
        info
    }
    /// 1-based line number containing `offset` — in the user's source when
    /// the info carries a line map, else in the parsed buffer.
    pub fn line_of(&self, offset: usize) -> u32 {
        let raw = match self.line_starts.binary_search(&offset) {
            Ok(i) => i + 1,
            Err(i) => i,
        };
        if self.line_map.is_empty() || raw == 0 {
            return raw as u32;
        }
        match self.line_map.get(raw - 1) {
            Some(&orig) => (orig + 1) as u32,
            None => raw as u32,
        }
    }
    pub fn line_text(&self, line: u32) -> Option<String> {
        self.lines
            .get((line as usize).saturating_sub(1))
            .map(|l| l.trim().to_owned())
    }
}

impl Interpreter {
    pub fn new() -> Self {
        let root = Env::new_root();
        let mut interp = Interpreter {
            root: root.clone(),
            stack_depth: 0,
            current_offset: 0,
            async_iteration: false,
            builtin_globals: HashMap::new(),
            interned: HashMap::new(),
            str_constants: HashMap::new(),
            dyn_interned: HashMap::new(),
            current_source: None,
            // Match CPython's default `sys.getrecursionlimit()` of 1000
            // (FINDINGS #31). The tree-walking interpreter still pays a
            // real Rust stack frame for each Typhon frame, so values much
            // beyond this risk overflowing the OS thread stack rather
            // than hitting our explicit guard. If the host process has a
            // smaller stack, `tyc run` should be invoked with
            // `RUST_MIN_STACK` set or a dedicated thread with a larger
            // stack; a true fix would use `stacker::maybe_grow` but
            // `stacker` isn't a workspace dep yet — TODO.
            max_stack_depth: 1000,
            script_argv: Vec::new(),
            source_root: None,
            current_package: Vec::new(),
            module_cache: HashMap::new(),
            gen_stack: Vec::new(),
            current_module_name: "__main__".to_owned(),
            lazy_import_aliases: std::collections::HashSet::new(),
            loading_modules: std::collections::HashSet::new(),
            method_stack: Vec::new(),
            active_exceptions: Vec::new(),
            unresolved_aliases: HashMap::new(),
            builtin_ext_registries: HashMap::new(),
            method_cache: RefCell::new(HashMap::new()),
            running_loop_depth: 0,
            current_function: None,
            repr_active: {
                crate::limits::set_int_max_str_digits(crate::limits::DEFAULT_INT_MAX_STR_DIGITS);
                crate::oom::arm();
                std::collections::HashSet::new()
            },
            alias_defs: HashMap::new(),
            newtype_defs: HashMap::new(),
            stack_floor: crate::stack::current_thread_stack()
                .map(|(low, size)| low + crate::stack::safety_margin(size))
                .unwrap_or(0),
        };
        crate::builtins::install(&mut interp);
        interp.builtin_globals = interp.root.snapshot().into_iter().collect();
        interp
    }

    /// The scope `eval(source, globals, locals)` evaluates in. Without
    /// `globals` that is the module scope. With it, a scope of its own:
    /// the builtins (or what `globals["__builtins__"]` names instead), then
    /// the entries of `globals`, then those of `locals` — and none of the
    /// running program's names, as in CPython.
    pub(crate) fn eval_scope(
        &mut self,
        globals: Option<&Value>,
        locals: Option<&Value>,
    ) -> Result<EnvRef, Unwind> {
        fn bind_all(env: &EnvRef, mapping: &Value) {
            if let Value::Dict(d) = mapping {
                for (k, v) in d.borrow().iter() {
                    if let HashKey::Str(name) = k {
                        if name.as_str() != "__builtins__" {
                            env.set(name, v.clone());
                        }
                    }
                }
            }
        }
        let scope = match globals {
            None => self.root.clone(),
            Some(Value::Dict(d)) => {
                let builtins = Env::new_root();
                let given = d
                    .borrow()
                    .get(&HashKey::Str(Rc::new("__builtins__".to_owned())))
                    .cloned();
                match given {
                    Some(Value::Module(m)) => {
                        for (name, v) in m.members.borrow().iter() {
                            builtins.set(name, v.clone());
                        }
                    }
                    Some(mapping @ Value::Dict(_)) => bind_all(&builtins, &mapping),
                    Some(_) | None => {
                        for (name, v) in &self.builtin_globals {
                            builtins.set(name, v.clone());
                        }
                    }
                }
                let scope = Env::new_module(&builtins);
                bind_all(&scope, &Value::Dict(d.clone()));
                scope
            }
            Some(other) => {
                return Err(type_error(format!(
                    "globals must be a dict, not {}",
                    other.type_display_name()
                )))
            }
        };
        match locals {
            None => Ok(scope),
            Some(mapping @ Value::Dict(_)) => {
                let inner = Env::new_child(&scope);
                bind_all(&inner, mapping);
                Ok(inner)
            }
            Some(other) => Err(type_error(format!(
                "locals must be a mapping, not {}",
                other.type_display_name()
            ))),
        }
    }

    /// Entry point — run a parsed module's body in the root scope.
    pub fn run_module(&mut self, module: &ModModule) -> Result<(), Unwind> {
        let env = self.root.clone();
        self.exec_block(&module.body, &env)?;
        // Forward-declared `type` aliases (`type AB = A | B` written before
        // `A`/`B`) fall back to a name placeholder on their first, eager
        // bind; re-resolve once the whole body has run so they hold their
        // real value — matching CPython's lazy `TypeAliasType`.
        self.resolve_type_aliases(&module.body, &env);
        Ok(())
    }

    // ── Statement evaluation ───────────────────────────────────────────────

    pub fn exec_block(&mut self, body: &[Stmt], env: &EnvRef) -> Result<(), Unwind> {
        // Re-entering a suspended generator body: the frame on top of the
        // resume path names the statement to jump back into.
        let start = match self.pop_resume_frame() {
            None => 0,
            Some(ResumeFrame::Block { index }) => index,
            Some(other) => return Err(resume_mismatch(&other)),
        };
        for (index, stmt) in body.iter().enumerate().skip(start) {
            if let Err(e) = self.exec_stmt(stmt, env) {
                if matches!(e, Unwind::Yield(_)) {
                    self.record_suspend(ResumeFrame::Block { index });
                }
                return Err(e);
            }
        }
        Ok(())
    }

    // ── Lazy generators ────────────────────────────────────────────────────

    /// The innermost active lazy generator context, if the code currently
    /// executing belongs to one.
    fn lazy_ctx(&mut self) -> Option<&mut LazyCtx> {
        match self.gen_stack.last_mut() {
            Some(GenFrame::Lazy(ctx)) => Some(ctx),
            _ => None,
        }
    }

    /// While re-entering a suspended generator body, pop the frame describing
    /// the construct about to be re-entered. `None` in ordinary execution.
    fn pop_resume_frame(&mut self) -> Option<ResumeFrame> {
        match self.gen_stack.last_mut() {
            Some(GenFrame::Lazy(ctx)) => ctx.resume.pop(),
            _ => None,
        }
    }

    /// Record how to re-enter the construct a `yield` is unwinding out of.
    fn record_suspend(&mut self, frame: ResumeFrame) {
        if let Some(GenFrame::Lazy(ctx)) = self.gen_stack.last_mut() {
            ctx.suspend.push(frame);
        }
    }

    /// Take the `send()` value / `throw()` exception delivered to the yield
    /// point being resumed.
    fn take_resume_payload(&mut self) -> (Option<VmException>, Option<Value>) {
        match self.lazy_ctx() {
            Some(ctx) => (ctx.throw.take(), ctx.send.take()),
            None => (None, None),
        }
    }

    /// Statement-position `yield from` inside a lazy generator body —
    /// `yield from it`, `x = yield from it`, `x: T = yield from it`. The
    /// delegated-to iterator must survive across suspensions, so the
    /// statement (not the expression evaluator) owns it. Plain `yield`
    /// expressions suspend from inside `eval_expr` instead, wherever they
    /// sit. Returns `None` when `stmt` is not such a statement.
    fn exec_yield_stmt(&mut self, stmt: &Stmt, env: &EnvRef) -> Option<Result<(), Unwind>> {
        let (y, targets): (&ast::ExprYieldFrom, Vec<&Expr>) = match stmt {
            Stmt::Expr(e) => match e.value.as_ref() {
                Expr::YieldFrom(y) => (y, Vec::new()),
                _ => return None,
            },
            Stmt::Assign(a) => match a.value.as_ref() {
                Expr::YieldFrom(y) => (y, a.targets.iter().collect()),
                _ => return None,
            },
            Stmt::AnnAssign(a) => match a.value.as_deref() {
                Some(Expr::YieldFrom(y)) => (y, vec![a.target.as_ref()]),
                _ => return None,
            },
            _ => return None,
        };
        Some(self.exec_yield_from(y, &targets, env))
    }

    /// Suspend at (or resume from) a statement-position `yield from`. On
    /// first arrival the sub-iterator is created; every re-entry forwards the
    /// `send()` value / `throw()` exception to it and re-suspends on the value
    /// it produces, until it is exhausted — at which point its `return` value
    /// is bound to `targets`.
    fn exec_yield_from(
        &mut self,
        y: &ast::ExprYieldFrom,
        targets: &[&Expr],
        env: &EnvRef,
    ) -> Result<(), Unwind> {
        let (iter, resumed) = match self.pop_resume_frame() {
            None => {
                let iterable = self.eval_expr(&y.value, env)?;
                (self.make_iter(iterable)?, false)
            }
            Some(ResumeFrame::YieldFrom { iter }) => (iter, true),
            Some(other) => return Err(resume_mismatch(&other)),
        };
        let step = if resumed {
            let (throw, sent) = self.take_resume_payload();
            match throw {
                Some(exc) => self.subiterator_throw(&iter, exc)?,
                None => self.subiterator_send(&iter, sent)?,
            }
        } else {
            self.iter_next(&iter)?
        };
        match step {
            Some(v) => {
                self.record_suspend(ResumeFrame::YieldFrom { iter });
                Err(Unwind::Yield(v))
            }
            None => {
                // `x = yield from g` binds the sub-generator's return value.
                let result = generator_return_value(&iter).unwrap_or(Value::None);
                for t in targets {
                    self.assign_target(t, result.clone(), env, None)?;
                }
                Ok(())
            }
        }
    }

    /// `send(value)` forwarded through a `yield from` to its sub-iterator.
    fn subiterator_send(
        &mut self,
        iter: &Value,
        sent: Option<Value>,
    ) -> Result<Option<Value>, Unwind> {
        if let Some(g) = as_generator(iter) {
            return self.generator_resume(&g, sent, None);
        }
        // A plain iterator has no `send`: CPython raises AttributeError for a
        // non-None value and falls back to `__next__` for None.
        match sent {
            Some(v) if !matches!(v, Value::None) => Err(attribute_error(format!(
                "'{}' object has no attribute 'send'",
                iter.type_name()
            ))),
            _ => self.iter_next(iter),
        }
    }

    /// `throw(exc)` forwarded through a `yield from`: a sub-generator gets the
    /// exception at its own yield point; any other iterator is abandoned and
    /// the exception is raised at the delegating `yield from`.
    fn subiterator_throw(
        &mut self,
        iter: &Value,
        exc: VmException,
    ) -> Result<Option<Value>, Unwind> {
        if let Some(g) = as_generator(iter) {
            return self.generator_resume(&g, None, Some(exc));
        }
        Err(Unwind::Exception(exc))
    }

    /// Drive a lazy generator one step: run (or re-enter) its body until the
    /// next `yield`, delivering `send` / `throw` at the suspended yield point.
    /// `Ok(Some(v))` is a yielded value; `Ok(None)` means the body finished
    /// (its `return` value is left in `GeneratorState::return_value`); an
    /// escaping exception finishes the generator and propagates.
    pub fn generator_resume(
        &mut self,
        g: &Rc<RefCell<GeneratorState>>,
        send: Option<Value>,
        throw: Option<VmException>,
    ) -> Result<Option<Value>, Unwind> {
        let (function, env, resume) = {
            let mut st = g.borrow_mut();
            if st.running {
                return Err(value_error("generator already executing"));
            }
            if st.finished {
                return match throw {
                    Some(exc) => Err(Unwind::Exception(exc)),
                    None => Ok(None),
                };
            }
            if !st.started {
                if let Some(v) = &send {
                    if !matches!(v, Value::None) {
                        return Err(type_error(
                            "can't send non-None value to a just-started generator",
                        ));
                    }
                }
                // `throw()` into a generator that never ran raises at once,
                // without executing any of the body.
                if let Some(exc) = throw {
                    st.finished = true;
                    return Err(Unwind::Exception(exc));
                }
            }
            st.started = true;
            st.running = true;
            (
                st.function.clone(),
                st.env.clone(),
                std::mem::take(&mut st.resume),
            )
        };
        if self.recursion_exhausted() {
            g.borrow_mut().running = false;
            return Err(Unwind::Exception(VmException::new(
                "RecursionError",
                "maximum recursion depth exceeded",
            )));
        }
        self.stack_depth += 1;
        let caller_offset = self.current_offset;
        let caller_source = self.current_source.clone();
        let caller_function = self.current_function.replace(function.clone());
        if function.source.is_some() {
            self.current_source = function.source.clone();
        }
        self.gen_stack.push(GenFrame::Lazy(LazyCtx {
            suspend: Vec::new(),
            resume,
            send,
            throw,
        }));
        let outcome = self.exec_block(&function.body, &env);
        let ctx = match self.gen_stack.pop() {
            Some(GenFrame::Lazy(ctx)) => ctx,
            _ => LazyCtx {
                suspend: Vec::new(),
                resume: Vec::new(),
                send: None,
                throw: None,
            },
        };
        self.stack_depth -= 1;
        let result = {
            let mut st = g.borrow_mut();
            st.running = false;
            match outcome {
                Err(Unwind::Yield(v)) => {
                    st.resume = ctx.suspend;
                    Ok(Some(v))
                }
                Ok(()) => {
                    st.finished = true;
                    Ok(None)
                }
                Err(Unwind::Return(v)) => {
                    st.finished = true;
                    st.return_value = Some(v);
                    Ok(None)
                }
                Err(Unwind::Exception(mut e)) => {
                    st.finished = true;
                    self.stamp_frame(&mut e, &function.name);
                    Err(Unwind::Exception(e))
                }
                Err(other) => {
                    st.finished = true;
                    Err(other)
                }
            }
        };
        self.current_offset = caller_offset;
        self.current_source = caller_source;
        self.current_function = caller_function;
        result
    }

    /// `generator.close()`: raise `GeneratorExit` at the suspended yield so
    /// `finally` blocks and `with` exits run; a generator that yields again
    /// in response is an error, one that finishes or re-raises the exit is
    /// closed cleanly.
    pub fn generator_close(&mut self, g: &Rc<RefCell<GeneratorState>>) -> Result<(), Unwind> {
        {
            let mut st = g.borrow_mut();
            if !st.started || st.finished {
                st.finished = true;
                return Ok(());
            }
        }
        match self.generator_resume(g, None, Some(VmException::new("GeneratorExit", ""))) {
            Ok(Some(_)) => Err(Unwind::Exception(VmException::new(
                "RuntimeError",
                "generator ignored GeneratorExit",
            ))),
            Ok(None) => Ok(()),
            Err(Unwind::Exception(e)) if e.kind == "GeneratorExit" || e.kind == "StopIteration" => {
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Advance a lazy generator expression to its next element.
    fn genexp_next(&mut self, st: &Rc<RefCell<GenExprState>>) -> Result<Option<Value>, Unwind> {
        let (node, env, mut iters) = {
            let mut s = st.borrow_mut();
            if s.finished {
                return Ok(None);
            }
            if s.running {
                return Err(value_error("generator already executing"));
            }
            s.running = true;
            (s.node.clone(), s.env.clone(), std::mem::take(&mut s.iters))
        };
        let result = (|| -> Result<Option<Value>, Unwind> {
            loop {
                // The innermost `for` clause that still has a live iterator.
                let Some(depth) = iters.iter().rposition(|i| i.is_some()) else {
                    return Ok(None);
                };
                let it = iters[depth].clone().unwrap_or(Value::None);
                // PEP 798 `(*x for ...)`: one slot past the clauses holds the
                // iterator being spread; drain it before advancing a clause.
                if depth == node.generators.len() {
                    match self.iter_next(&it)? {
                        Some(v) => return Ok(Some(v)),
                        None => {
                            iters[depth] = None;
                            continue;
                        }
                    }
                }
                let clause = &node.generators[depth];
                match self.iter_next(&it)? {
                    None => {
                        iters[depth] = None;
                        if depth == 0 {
                            return Ok(None);
                        }
                    }
                    Some(v) => {
                        self.assign_target(&clause.target, v, &env, None)?;
                        let mut keep = true;
                        for cond in &clause.ifs {
                            let c = self.eval_expr(cond, &env)?;
                            if !self.is_truthy(&c)? {
                                keep = false;
                                break;
                            }
                        }
                        if !keep {
                            continue;
                        }
                        if depth + 1 == node.generators.len() {
                            if let Expr::Starred(star) = node.elt.as_ref() {
                                let spread = self.eval_expr(&star.value, &env)?;
                                iters[depth + 1] = Some(self.make_iter(spread)?);
                                continue;
                            }
                            return Ok(Some(self.eval_expr(&node.elt, &env)?));
                        }
                        let next_iterable =
                            self.eval_expr(&node.generators[depth + 1].iter, &env)?;
                        iters[depth + 1] = Some(self.make_iter(next_iterable)?);
                    }
                }
            }
        })();
        let mut s = st.borrow_mut();
        s.iters = iters;
        s.running = false;
        if !matches!(result, Ok(Some(_))) {
            s.finished = true;
        }
        result
    }

    /// Whether one more Python-level frame would exceed the recursion limit.
    /// CPython counts the module's own frame against `sys.getrecursionlimit()`
    /// (at the default 1000, 999 nested calls fit), so the VM's call depth
    /// stops one short of the limit. The native-stack floor catches a raised
    /// limit (`sys.setrecursionlimit(10**6)`) the host stack cannot hold:
    /// CPython raises `RecursionError` there, where the VM used to abort.
    fn recursion_exhausted(&self) -> bool {
        self.stack_depth + 1 >= self.max_stack_depth
            || (self.stack_floor != 0 && crate::stack::stack_pointer() < self.stack_floor)
    }

    /// Append a traceback frame for `function` to an escaping exception,
    /// stamped with the raise-site line read against the active source.
    fn stamp_frame(&self, e: &mut VmException, function: &str) {
        let line = self
            .current_source
            .as_ref()
            .map(|si| si.line_of(self.current_offset));
        // Run-length encode consecutive identical frames (deep recursion):
        // the renderer prints three and CPython's "[Previous line repeated
        // N more times]", which needs the true count.
        if let Some(last) = e.frames.last_mut() {
            let same_file = match (&last.file, &self.current_source) {
                (Some(f), Some(si)) => *f == si.name,
                (None, None) => true,
                _ => false,
            };
            if last.function == function && last.line == line && same_file {
                last.repeat += 1;
                return;
            }
        }
        // CPython prints every frame; cap the distinct ones so a deep
        // mutual recursion doesn't render a megabyte of frames.
        if e.frames.len() >= 64 {
            return;
        }
        e.frames.push(self.frame_here(function));
    }

    /// A traceback frame for `function` at the current statement.
    fn frame_here(&self, function: &str) -> crate::error::Frame {
        let (line, file, line_text) = match &self.current_source {
            Some(si) => {
                let line = si.line_of(self.current_offset);
                (Some(line), Some(si.name.clone()), si.line_text(line))
            }
            None => (None, None, None),
        };
        crate::error::Frame {
            function: function.to_owned(),
            line,
            file,
            line_text,
            repeat: 0,
        }
    }

    /// Give a just-caught exception its `__traceback__`: the frames it
    /// unwound through plus the catching frame (the function, or
    /// `<module>`, whose `try` caught it — at the line that raised), as
    /// CPython's traceback for a handled exception reads. Stored on the
    /// exception value so a later uncaught exception chained to it (`raise
    /// … from e`, or one raised while handling it) prints the "The above
    /// exception was the direct cause …" / "During handling …" sections.
    fn record_caught_traceback(&self, exc: &mut VmException) {
        let mut frames = exc.frames.clone();
        let name = self
            .current_function
            .as_ref()
            .map(|f| f.name.clone())
            .unwrap_or_else(|| "<module>".to_owned());
        frames.push(self.frame_here(&name));
        let value = exc
            .value
            .take()
            .unwrap_or_else(|| exception_binding_value(exc));
        exc.value = Some(crate::value::with_exception_traceback(
            value,
            Rc::new(frames),
        ));
    }

    /// A loop's `else` clause, resumable across a `yield` inside it.
    fn exec_loop_else(&mut self, orelse: &[Stmt], env: &EnvRef) -> Result<(), Unwind> {
        match self.exec_block(orelse, env) {
            Err(Unwind::Yield(v)) => {
                self.record_suspend(ResumeFrame::LoopElse);
                Err(Unwind::Yield(v))
            }
            other => other,
        }
    }

    fn exec_stmt(&mut self, stmt: &Stmt, env: &EnvRef) -> Result<(), Unwind> {
        use ruff_text_size::Ranged;
        self.current_offset = stmt.range().start().to_usize();
        // A safe point for memory exhaustion: see `crate::oom`.
        crate::oom::check()?;
        // Lazy generators: a `yield` in statement position suspends the body
        // here, and is where `next()` / `send()` / `throw()` re-enter it.
        if matches!(self.gen_stack.last(), Some(GenFrame::Lazy(_))) {
            if let Some(res) = self.exec_yield_stmt(stmt, env) {
                return res;
            }
        }
        match stmt {
            Stmt::Expr(e) => {
                self.eval_expr(&e.value, env)?;
                Ok(())
            }
            Stmt::Pass(_) => Ok(()),
            Stmt::Break(_) => Err(Unwind::Break),
            Stmt::Continue(_) => Err(Unwind::Continue),
            Stmt::Return(r) => {
                let v = match &r.value {
                    Some(e) => self.eval_expr(e, env)?,
                    None => Value::None,
                };
                Err(Unwind::Return(v))
            }
            Stmt::Assign(a) => {
                let value = self.eval_expr(&a.value, env)?;
                for target in &a.targets {
                    self.assign_target(target, value.clone(), env, a.mutability)?;
                }
                Ok(())
            }
            Stmt::AnnAssign(a) => {
                if let Some(val_expr) = &a.value {
                    let value = self.eval_expr(val_expr, env)?;
                    self.assign_target(&a.target, value, env, a.mutability)?;
                } else {
                    // Bare annotation in a class body — record as a declared
                    // field. In a function body it has no runtime effect.
                    if let Expr::Name(n) = a.target.as_ref() {
                        // Reserve the slot if it isn't there; this lets class
                        // bodies see annotated fields when constructing the
                        // synthesised __init__.
                        if env.get(n.id.as_str()).is_none() {
                            // For module / class scope, the class-body sweep
                            // picks fields up directly from the AST, so we
                            // don't need to do anything here.
                        }
                    }
                }
                Ok(())
            }
            Stmt::AugAssign(a) => {
                // Resolve a subscript / attribute target's *place* exactly once.
                // CPython's aug-assign bytecode COPYs the container and key (or
                // the receiver) so a side-effecting index or receiver — e.g.
                // `xs[idx()] += 1` or `make().attr += 1` — evaluates a single
                // time. Reading the target and then re-evaluating it through
                // `assign_target` ran those sub-expressions twice.
                enum AugPlace {
                    Sub(Value, Value),
                    Attr(Value, String),
                    Direct,
                }
                let (place, current) = match a.target.as_ref() {
                    Expr::Subscript(s) => {
                        let container = self.eval_expr(&s.value, env)?;
                        let key = self.eval_subscript_index(&s.slice, env)?;
                        let cur = self.subscript(&container, &key)?;
                        (AugPlace::Sub(container, key), cur)
                    }
                    Expr::Attribute(at) => {
                        let recv = self.eval_expr(&at.value, env)?;
                        let cur = self.get_attr(&recv, at.attr.as_str())?;
                        (AugPlace::Attr(recv, at.attr.as_str().to_owned()), cur)
                    }
                    // A bare name (or tuple/list target, which `+=` forbids
                    // anyway) has no side-effecting sub-expression to double.
                    _ => (AugPlace::Direct, self.eval_expr(&a.target, env)?),
                };
                let rhs = self.eval_expr(&a.value, env)?;

                // Store `v` back into the resolved place.
                macro_rules! store_back {
                    ($me:expr, $v:expr) => {
                        match &place {
                            AugPlace::Sub(c, k) => $me.set_subscript(c, k, $v),
                            AugPlace::Attr(recv, attr) => $me.set_attr(recv, attr, $v),
                            AugPlace::Direct => $me.assign_target(&a.target, $v, env, None),
                        }
                    };
                }

                // In-place mutation for a mutable list target: CPython's
                // `list.__iadd__` (`+=`) and `list.__imul__` (`*=`) mutate the
                // existing object rather than rebinding, so aliases
                // (`b = a; b += [x]`) and field targets (`self.items += [x]`)
                // observe the change. `+=` accepts any iterable RHS (matching
                // `list.extend`); `*=` repeats in place. All other targets
                // (immutable scalars/tuples) fall through to binop + rebind.
                if let Value::List(target) = &current {
                    let target = target.clone();
                    let mutated = match a.op {
                        Operator::Add => {
                            let it = self.make_iter(rhs.clone())?;
                            let mut items = Vec::new();
                            self.drain_iter(&it, &mut items)?;
                            let mut target = target.borrow_mut();
                            crate::limits::try_reserve_items(&mut target, items.len())?;
                            target.extend(items);
                            true
                        }
                        Operator::Mult => {
                            // Reuse binop's `list * n` semantics, then splice the
                            // result back into the existing object in place.
                            let new = self.binop(&current, a.op, &rhs)?;
                            if let Value::List(new_list) = &new {
                                let items: Vec<Value> = new_list.borrow().clone();
                                *target.borrow_mut() = items;
                                true
                            } else {
                                false
                            }
                        }
                        _ => false,
                    };
                    if mutated {
                        // Store the (same, now-mutated) object back so a
                        // subscript / attribute / property target still runs its
                        // setter, matching CPython's store-after-in-place. For a
                        // bare name this rebinds to the same `Rc`, so aliases are
                        // preserved.
                        store_back!(self, Value::List(target))?;
                        return Ok(());
                    }
                }
                // `set |= / &= / -= / ^= <set or frozenset>` update the set in
                // place (`set.__ior__` & co., the same tables as `update` /
                // `intersection_update` / …), so aliases observe the change.
                // Any other right operand (a dict view) makes the in-place
                // slot decline and falls back to the binary operator and a
                // rebind, as in CPython; a frozenset has no in-place slots.
                if let (Value::Set(target), Value::Set(_)) = (&current, &rhs) {
                    let method = match a.op {
                        Operator::BitOr => Some("update"),
                        Operator::BitAnd => Some("intersection_update"),
                        Operator::Sub => Some("difference_update"),
                        Operator::BitXor => Some("symmetric_difference_update"),
                        _ => None,
                    };
                    if let Some(method) = method {
                        if !crate::builtins::set_is_frozen(target) {
                            let target = target.clone();
                            crate::builtins::set_method(
                                self,
                                &target,
                                method,
                                std::slice::from_ref(&rhs),
                            )?;
                            store_back!(self, Value::Set(target))?;
                            return Ok(());
                        }
                    }
                }
                let new = self.binop(&current, a.op, &rhs)?;
                store_back!(self, new)?;
                Ok(())
            }
            Stmt::If(s) => self.exec_if(s, env),
            Stmt::While(s) => self.exec_while(s, env),
            Stmt::For(s) => self.exec_for(s, env),
            Stmt::FunctionDef(f) => {
                // `async def` builds a normal Function with `is_async` set;
                // calling it produces a `Value::Coroutine` thunk that runs
                // when awaited (sequential cooperative semantics — see
                // `force_awaitable`).
                let func = self.build_function(f, env)?;
                // Run decorators in reverse order (innermost first), matching Python.
                let mut value = Value::Function(Rc::new(func));
                for deco in f.decorator_list.iter().rev() {
                    value = self.apply_decorator(deco, value, env)?;
                }
                env.set(f.name.as_str(), value);
                Ok(())
            }
            Stmt::ClassDef(c) => {
                let name = c.name.as_str();
                // Synthesised impl-block: `class __typhon_impl_Foo(object):` —
                // merge its method block into the already-declared `Foo`
                // rather than registering a separate class. This mirrors what
                // `tyc-desugar` does for the compiled path.
                if let Some(target) = name.strip_prefix("__typhon_impl_") {
                    if let Some(Value::Class(existing)) = env.get(target) {
                        let new_class = self.build_class(c, env)?;
                        for (name, m) in new_class.methods.borrow().iter() {
                            existing
                                .methods
                                .borrow_mut()
                                .insert(name.clone(), m.clone());
                        }
                        // The merge changed `existing`'s method table (and thus
                        // any subclass that inherits from it), so drop the whole
                        // resolved-method cache — see `method_cache`.
                        self.method_cache.borrow_mut().clear();
                        for (k, v) in new_class.class_attrs.borrow().iter() {
                            existing
                                .class_attrs
                                .borrow_mut()
                                .insert(k.clone(), v.clone());
                        }
                        return Ok(());
                    }
                    // No target — fall through and register as a regular class.
                }
                let class = self.build_class(c, env)?;
                // Class decorators run bottom-up on the new class and the
                // name binds their result (`@total_ordering`, a registry
                // decorator). The ones `build_class` already applied itself
                // (`@dataclass(...)`, `@runtime_checkable`) are skipped.
                let mut value = Value::Class(class);
                for deco in c.decorator_list.iter().rev() {
                    let name = decorator_simple_name(&deco.expression);
                    if matches!(name.as_deref(), Some("dataclass" | "runtime_checkable")) {
                        continue;
                    }
                    value = self.apply_decorator(deco, value, env)?;
                }
                env.set(name, value);
                Ok(())
            }
            Stmt::Import(im) => {
                for alias in &im.names {
                    // Python: `import a.b.c` binds the *root* name `a` to
                    // the root package; later `a.b.c.x` accesses traverse
                    // through attribute lookups. `import a.b as foo`
                    // binds `foo` to the submodule. Mirror that — when
                    // an `as` clause is present, load and bind the
                    // dotted name; otherwise resolve to the root module.
                    let (target, bind) = match &alias.asname {
                        Some(i) => (alias.name.as_str().to_owned(), i.as_str().to_owned()),
                        None => {
                            let root = alias
                                .name
                                .as_str()
                                .split('.')
                                .next()
                                .unwrap_or("")
                                .to_owned();
                            (root.clone(), root)
                        }
                    };
                    // `lazy import ALIAS = MODULE`: bind a proxy that
                    // imports on first attribute access, so an absent
                    // module (or an import-time side effect) only surfaces
                    // when the alias is actually used — exactly like the
                    // emitted `typhon_runtime.lazy.lazy_import` proxy.
                    let module = if alias.asname.is_some()
                        && self
                            .lazy_import_aliases
                            .contains(&(target.clone(), bind.clone()))
                    {
                        lazy_module_proxy(&target)
                    } else if alias.asname.is_some() {
                        self.import_module(&target)?
                    } else {
                        // `import a.b.c` imports the whole chain — parent
                        // first, each submodule bound on its parent — and
                        // binds the root package, as CPython does.
                        self.import_module(alias.name.as_str())?;
                        self.import_module(&target)?
                    };
                    env.set(&bind, module);
                }
                Ok(())
            }
            Stmt::ImportFrom(im) => self.exec_import_from(im, env),
            Stmt::Raise(r) => self.exec_raise(r, env),
            Stmt::Try(t) => self.exec_try(t, env),
            Stmt::Match(m) => self.exec_match(m, env),
            Stmt::Assert(a) => {
                let cond = self.eval_expr(&a.test, env)?;
                if !self.is_truthy(&cond)? {
                    let msg = match &a.msg {
                        Some(m) => self.eval_expr(m, env)?.py_str(),
                        None => "".to_string(),
                    };
                    return Err(Unwind::Exception(VmException::new("AssertionError", msg)));
                }
                Ok(())
            }
            Stmt::Global(g) => {
                for name in &g.names {
                    env.declare_global(name.as_str());
                }
                Ok(())
            }
            Stmt::Nonlocal(n) => {
                for name in &n.names {
                    env.declare_nonlocal(name.as_str());
                }
                Ok(())
            }
            Stmt::Delete(d) => self.exec_delete(d, env),
            Stmt::With(w) => self.exec_with(w, env),
            Stmt::TypeAlias(ta) => {
                // CPython binds `type X = <expr>` to a (lazy) `TypeAliasType`
                // module attribute, so `from mod import X` resolves and `X`
                // is a real name. This was previously a no-op, so importing a
                // sealed-union alias (`pub type Event = Born | Eaten | Starved`)
                // raised `AttributeError: module '…' has no attribute 'Event'`
                // at the import statement. Bind the alias name so the module
                // attribute exists.
                self.register_alias(ta, env);
                if let Expr::Name(n) = ta.name.as_ref() {
                    let name = n.id.as_str();
                    let val = self.eval_type_alias_value(name, &ta.value, env);
                    // A name-string result is the fallback meaning the RHS
                    // couldn't be evaluated yet (a forward reference to a
                    // class defined later, or a bare type parameter). Record
                    // it for later re-resolution / on-demand forcing.
                    if alias_is_unresolved(name, &val) {
                        self.unresolved_aliases
                            .insert(name.to_owned(), (*ta.value).clone());
                    } else {
                        self.unresolved_aliases.remove(name);
                    }
                    env.assign_or_create(name, val);
                }
                Ok(())
            }
            Stmt::IpyEscapeCommand(_) => Err(not_implemented("IPython escape commands")),
        }
    }

    /// `if` / `elif` / `else`, resumable across a `yield` in any arm.
    fn exec_if(&mut self, s: &ast::StmtIf, env: &EnvRef) -> Result<(), Unwind> {
        // Which arm runs: `None` = the `if` body, `Some(i)` = the i-th
        // `elif` / `else` clause. A resume frame names it directly (the
        // tests are not re-evaluated when re-entering a generator).
        let chosen: Option<Option<usize>> = match self.pop_resume_frame() {
            Some(ResumeFrame::IfBranch { clause }) => Some(clause),
            Some(other) => return Err(resume_mismatch(&other)),
            None => {
                let cond = self.eval_expr(&s.test, env)?;
                if self.is_truthy(&cond)? {
                    Some(None)
                } else {
                    let mut pick = None;
                    for (i, clause) in s.elif_else_clauses.iter().enumerate() {
                        match &clause.test {
                            Some(test) => {
                                let c = self.eval_expr(test, env)?;
                                if self.is_truthy(&c)? {
                                    pick = Some(Some(i));
                                    break;
                                }
                            }
                            None => {
                                pick = Some(Some(i));
                                break;
                            }
                        }
                    }
                    pick
                }
            }
        };
        let Some(clause) = chosen else {
            return Ok(());
        };
        let body = match clause {
            None => &s.body,
            Some(i) => &s.elif_else_clauses[i].body,
        };
        match self.exec_block(body, env) {
            Err(Unwind::Yield(v)) => {
                self.record_suspend(ResumeFrame::IfBranch { clause });
                Err(Unwind::Yield(v))
            }
            other => other,
        }
    }

    /// `while` … `else`, resumable across a `yield` in the body or `else`.
    fn exec_while(&mut self, s: &ast::StmtWhile, env: &EnvRef) -> Result<(), Unwind> {
        // Re-entering a generator suspended in the body skips the
        // test for that one iteration.
        let mut skip_test = match self.pop_resume_frame() {
            None => false,
            Some(ResumeFrame::WhileBody) => true,
            Some(ResumeFrame::LoopElse) => return self.exec_loop_else(&s.orelse, env),
            Some(other) => return Err(resume_mismatch(&other)),
        };
        let mut completed = true;
        loop {
            if !skip_test {
                let cond = self.eval_expr(&s.test, env)?;
                if !self.is_truthy(&cond)? {
                    break;
                }
            }
            skip_test = false;
            match self.exec_block(&s.body, env) {
                Ok(()) => {}
                Err(Unwind::Continue) => continue,
                Err(Unwind::Break) => {
                    completed = false;
                    break;
                }
                Err(Unwind::Yield(v)) => {
                    self.record_suspend(ResumeFrame::WhileBody);
                    return Err(Unwind::Yield(v));
                }
                Err(e) => return Err(e),
            }
        }
        if completed && !s.orelse.is_empty() {
            self.exec_loop_else(&s.orelse, env)?;
        }
        Ok(())
    }

    /// `for` … `else` (and `async for`), resumable across a `yield` in the body or `else`.
    fn exec_for(&mut self, s: &ast::StmtFor, env: &EnvRef) -> Result<(), Unwind> {
        // `async for` iterates the forced async generator — async
        // generators are materialised eagerly, so the sync and async
        // loops share one code path (`make_iter` forces coroutine
        // values). Re-entering a generator suspended in the body
        // continues with the live iterator, skipping the assignment
        // for that one iteration.
        // Keep the raw iterable alongside the iteration state: if it is a
        // generator, `make_iter` wraps it, and CPython finalises an abandoned
        // generator when its last reference drops (see the loop epilogue).
        let (iter, generator, mut resumed) = match self.pop_resume_frame() {
            None => {
                let iterable = self.eval_expr(&s.iter, env)?;
                let generator = as_generator(&iterable);
                if s.is_async {
                    reject_sync_only_async_iterable(&iterable)?;
                }
                self.async_iteration = s.is_async;
                let iter = self.make_iter(iterable);
                self.async_iteration = false;
                (iter?, generator, false)
            }
            Some(ResumeFrame::ForBody { iter }) => (iter, None, true),
            Some(ResumeFrame::LoopElse) => return self.exec_loop_else(&s.orelse, env),
            Some(other) => return Err(resume_mismatch(&other)),
        };
        let mut completed = true;
        let mut outcome: Result<(), Unwind> = Ok(());
        loop {
            if !resumed {
                let Some(v) = self.iter_next(&iter)? else {
                    break;
                };
                self.assign_target(&s.target, v, env, None)?;
            }
            resumed = false;
            match self.exec_block(&s.body, env) {
                Ok(()) => {}
                Err(Unwind::Continue) => continue,
                Err(Unwind::Break) => {
                    completed = false;
                    break;
                }
                Err(Unwind::Yield(v)) => {
                    // Suspended, not abandoned: the generator is still live
                    // (its state is on the resume frame), so it must NOT be
                    // finalised here.
                    self.record_suspend(ResumeFrame::ForBody { iter: iter.clone() });
                    return Err(Unwind::Yield(v));
                }
                Err(e) => {
                    outcome = Err(e);
                    break;
                }
            }
        }
        // CPython finalises an abandoned generator the moment its last
        // reference drops — running its `finally` blocks and `with` exits.
        // The VM has no GC, so it does the equivalent at the one point it can
        // observe the reference go away: the end of the loop that was
        // iterating it, when that loop holds the only reference. A generator
        // still referenced from a name (`it = iter(g())`) has a higher count
        // here and is correctly left alone.
        if generator.is_some() {
            // The loop holds two references to a generator it iterates: the
            // raw value kept above and the copy inside the iteration state.
            // Drop the iteration state first, so a surviving count of 1 means
            // the program itself holds no reference — the VM's stand-in for
            // CPython's refcount reaching zero. A generator still bound to a
            // name (`it = g()`) is left live, exactly as CPython leaves it.
            drop(iter);
        }
        if let Some(g) = generator {
            if Rc::strong_count(&g) == 1 {
                match &outcome {
                    // A clean break/exit: closing may legitimately raise
                    // (`generator ignored GeneratorExit`), as CPython does.
                    Ok(()) => self.generator_close(&g)?,
                    // The body is already unwinding with an exception; run
                    // the generator's cleanup but let the original error win.
                    Err(_) => {
                        let _ = self.generator_close(&g);
                    }
                }
            }
        }
        outcome?;
        if completed && !s.orelse.is_empty() {
            self.exec_loop_else(&s.orelse, env)?;
        }
        Ok(())
    }

    /// `from module import names` (absolute or relative).
    fn exec_import_from(&mut self, im: &ast::StmtImportFrom, env: &EnvRef) -> Result<(), Unwind> {
        let module_name = im
            .module
            .as_ref()
            .map(|i| i.as_str().to_owned())
            .unwrap_or_default();
        // Relative imports (`from .repo import X`) carry a `level`
        // > 0: one dot means "this package", each extra dot strips
        // one more segment off it. Resolving against the importing
        // module's own package — rather than always against
        // `source_root` — is what lets a relative import work below
        // the top level of a project.
        let mut resolved_name = module_name.clone();
        let module = if im.level > 0 {
            let base = self.relative_import_base(im.level);
            if module_name.is_empty() {
                // `from . import sibling` — load each name as a
                // sibling module instead of going through an
                // umbrella package object.
                for alias in &im.names {
                    let attr = alias.name.as_str();
                    let val = self.import_module(&join_module(&base, attr))?;
                    let bind = alias
                        .asname
                        .as_ref()
                        .map(|i| i.as_str().to_owned())
                        .unwrap_or_else(|| attr.to_owned());
                    env.set(&bind, val);
                }
                return Ok(());
            }
            resolved_name = join_module(&base, &module_name);
            self.import_module(&resolved_name)?
        } else {
            self.import_module(&module_name)?
        };
        for alias in &im.names {
            let attr = alias.name.as_str();
            // `from module import *` — bind the module's public
            // surface rather than looking up a member literally named
            // `*`. Without this the VM raised
            // `AttributeError: module has no attribute '*'` on a
            // documented, supported form that `tyc build` + CPython
            // handles fine.
            //
            // "Public" follows Python: the module's `__all__` when it
            // declares one (which `pub` synthesises), otherwise every
            // name not starting with `_`.
            if attr == "*" {
                for (name, value) in self.module_public_members(&module) {
                    env.set(&name, value);
                }
                continue;
            }
            // `from pkg import submodule`: CPython looks for the attribute
            // first and *imports* `pkg.submodule` when the package has not
            // bound one, which is the whole reason the idiom works. The
            // loaded module is stamped onto the package too, so a later
            // `pkg.submodule` resolves without re-importing.
            let val = match self.get_attr(&module, attr) {
                Ok(v) => v,
                Err(missing) => {
                    let Value::Module(package) = &module else {
                        return Err(missing);
                    };
                    let submodule = format!("{resolved_name}.{attr}");
                    match self.import_module(&submodule) {
                        Ok(sub) => {
                            package
                                .members
                                .borrow_mut()
                                .insert(attr.to_owned(), sub.clone());
                            sub
                        }
                        // A name a module does not have is an `ImportError`
                        // here, not the `AttributeError` a plain attribute
                        // read would give — that is the type `except
                        // ImportError` around an optional dependency
                        // catches.
                        Err(_) => {
                            let file = match package.members.borrow().get("__file__") {
                                Some(Value::Str(path)) => format!(" ({path})"),
                                _ => String::new(),
                            };
                            return Err(Unwind::Exception(VmException::new(
                                "ImportError",
                                format!(
                                    "cannot import name '{attr}' from '{}'{file}",
                                    package.name
                                ),
                            )));
                        }
                    }
                }
            };
            let bind = alias
                .asname
                .as_ref()
                .map(|i| i.as_str().to_owned())
                .unwrap_or_else(|| attr.to_owned());
            env.set(&bind, val);
        }
        Ok(())
    }

    /// `raise` — an exception value, class, or a bare re-raise.
    fn exec_raise(&mut self, r: &ast::StmtRaise, env: &EnvRef) -> Result<(), Unwind> {
        let exc = match &r.exc {
            Some(e) => {
                let v = self.eval_expr(e, env)?;
                // `raise SomeError` (a bare class / builtin exception
                // constructor) instantiates it, matching Python — so
                // `raise StopIteration` yields a StopIteration value,
                // not the constructor function.
                match v {
                    Value::Native(_) => self.call_value(v, vec![], &[])?,
                    Value::Class(ref c) => self.instantiate(c, vec![], &[])?,
                    other => other,
                }
            }
            None => {
                // Bare `raise` re-raises the exception currently being
                // handled by the innermost enclosing `except` block.
                return match self.active_exceptions.last() {
                    Some(active) => Err(Unwind::Exception(active.clone())),
                    None => Err(Unwind::Exception(VmException::new(
                        "RuntimeError",
                        "No active exception to re-raise",
                    ))),
                };
            }
        };
        // `raise X from Y` records `Y` as `X.__cause__` (PEP 3134) and sets
        // `__suppress_context__`. `raise X from None` records a `None` cause,
        // which is how CPython suppresses the implicit context.
        let exc = match &r.cause {
            Some(c) => {
                let cause = self.eval_expr(c, env)?;
                let cause = match cause {
                    Value::Native(_) => self.call_value(cause, vec![], &[])?,
                    Value::Class(ref cls) => self.instantiate(cls, vec![], &[])?,
                    other => other,
                };
                crate::value::with_exception_cause(exc, cause)
            }
            None => exc,
        };
        Err(self.value_to_exception(exc))
    }

    /// `del target, …`.
    fn exec_delete(&mut self, d: &ast::StmtDelete, env: &EnvRef) -> Result<(), Unwind> {
        for t in &d.targets {
            self.delete_target(t, env)?;
        }
        Ok(())
    }

    /// One `del` target; a tuple or list target deletes each element in
    /// turn (`del (a, b)`, `del [xs[0], d["k"]]`).
    fn delete_target(&mut self, t: &Expr, env: &EnvRef) -> Result<(), Unwind> {
        match t {
            Expr::Name(n) => {
                let name = n.id.as_str();
                if !env.delete(name) {
                    return Err(match env.delete_scope(name) {
                        crate::env::DeleteScope::Global => {
                            name_error(format!("name '{name}' is not defined"))
                        }
                        crate::env::DeleteScope::Local => Unwind::Exception(VmException::new(
                            "UnboundLocalError",
                            format!(
                                "cannot access local variable '{name}' where it is not \
                                     associated with a value"
                            ),
                        )),
                        crate::env::DeleteScope::Free => name_error(format!(
                            "cannot access free variable '{name}' where it is not \
                                 associated with a value in enclosing scope"
                        )),
                    });
                }
            }
            Expr::Tuple(tup) => {
                for e in &tup.elts {
                    self.delete_target(e, env)?;
                }
            }
            Expr::List(list) => {
                for e in &list.elts {
                    self.delete_target(e, env)?;
                }
            }
            Expr::Subscript(sub) => {
                let target = self.eval_expr(&sub.value, env)?;
                // Slice-aware: `del lst[i:j]` evaluates the slice
                // to the `__slice__` marker `del_subscript` handles.
                let key = self.eval_subscript_index(&sub.slice, env)?;
                self.del_subscript(&target, &key)?;
            }
            // `del obj.attr` removes an instance attribute.
            Expr::Attribute(a) => {
                let recv = self.eval_expr(&a.value, env)?;
                self.del_attr(&recv, a.attr.as_str())?;
            }
            _ => return Err(not_implemented("complex delete targets")),
        }
        Ok(())
    }

    /// Compute the runtime value to bind for a `type NAME = <rhs>` alias.
    ///
    /// CPython evaluates the RHS lazily (a `TypeAliasType`); the VM has no
    /// such value and no first-class type-union, so:
    ///   * a union RHS (`A | B | C`) becomes a tuple of its member types —
    ///     importable, and a valid `isinstance(x, AB)` second argument
    ///     (`is_instance_of` matches any tuple member);
    ///   * any other RHS (`int`, `list[T]`, `tuple[A, B]`) is evaluated
    ///     directly;
    ///   * an RHS that can't be evaluated (forward reference, bare type
    ///     parameter, unsupported type expression) falls back to the alias
    ///     name as a string so the module attribute still exists — mirroring
    ///     CPython's deferred evaluation rather than crashing at the `type`
    ///     statement.
    fn eval_type_alias_value(&mut self, name: &str, value: &Expr, env: &EnvRef) -> Value {
        if let Some(members) = union_leaves(value) {
            let mut vals = Vec::with_capacity(members.len());
            for m in members {
                match self.eval_expr(m, env) {
                    Ok(v) => vals.push(v),
                    Err(_) => return Value::Str(Rc::new(name.to_owned())),
                }
            }
            return Value::Tuple(Rc::new(vals));
        }
        self.eval_expr(value, env)
            .unwrap_or_else(|_| Value::Str(Rc::new(name.to_owned())))
    }

    /// Re-bind every top-level `type` alias after the module body has fully
    /// executed. The eager bind in `Stmt::TypeAlias` makes an alias usable
    /// mid-module when its members precede it; this second pass fixes the
    /// *forward-declared* case — a `type AB = A | B` written above the
    /// classes it names falls back to a string placeholder on the eager
    /// pass (the leaves aren't defined yet), which would make a later
    /// `isinstance(x, AB)` silently wrong. By module end every referenced
    /// class is defined, so re-evaluation yields the real value. The RHS of
    /// a `type` alias is a pure type expression, so re-evaluation is
    /// side-effect-free and idempotent for aliases that already resolved.
    fn resolve_type_aliases(&mut self, body: &[Stmt], env: &EnvRef) {
        for stmt in body {
            if let Stmt::TypeAlias(ta) = stmt {
                if let Expr::Name(n) = ta.name.as_ref() {
                    let name = n.id.as_str();
                    let val = self.eval_type_alias_value(name, &ta.value, env);
                    if !alias_is_unresolved(name, &val) {
                        self.unresolved_aliases.remove(name);
                    }
                    env.assign_or_create(name, val);
                }
            }
        }
    }

    /// Resolve a forward-declared `type` alias on demand. When a value used
    /// as a type (e.g. the second argument of `isinstance`) is the
    /// name-string fallback of an alias that hasn't resolved yet, re-evaluate
    /// its recorded RHS against the root module env (where the now-defined
    /// classes live) and cache the result. This covers the same-module case
    /// the post-body pass can't — an alias declared above its classes and
    /// used at runtime *during* body execution (e.g. inside `main()` invoked
    /// from an `if __name__ == "__main__":` block). Returns the resolved
    /// value, or the input unchanged when it isn't a pending alias.
    pub fn force_alias(&mut self, v: &Value) -> Value {
        let Value::Str(s) = v else {
            return v.clone();
        };
        let Some(expr) = self.unresolved_aliases.get(s.as_str()).cloned() else {
            return v.clone();
        };
        let env = self.root.clone();
        let name = s.to_string();
        let real = self.eval_type_alias_value(&name, &expr, &env);
        if alias_is_unresolved(&name, &real) {
            return v.clone();
        }
        self.unresolved_aliases.remove(&name);
        env.assign_or_create(&name, real.clone());
        real
    }

    // ── Function/class construction ────────────────────────────────────────

    fn build_function(
        &mut self,
        f: &ast::StmtFunctionDef,
        env: &EnvRef,
    ) -> Result<Function, Unwind> {
        // Evaluate default values at def-time, in source order.
        let mut defaults = Vec::new();
        for p in f.parameters.iter_non_variadic_params() {
            let v = match p.default() {
                Some(d) => Some(self.eval_expr(d, env)?),
                None => None,
            };
            defaults.push(v);
        }
        // `@staticmethod` / `@classmethod` change how the function binds a
        // receiver when read through an instance. Capture them here, at the
        // def site, so the binding decision in `get_attr` works regardless of
        // how the function later reaches a class (normal class body, or a
        // cross-module `extend` block lowered to `Cls.m = fn`). Match the same
        // decorator forms `apply_decorator` recognises (bare name, attribute
        // like `@builtins.staticmethod`, or call) via `decorator_simple_name`.
        let has_deco = |want: &str| {
            f.decorator_list
                .iter()
                .any(|d| decorator_simple_name(&d.expression).as_deref() == Some(want))
        };
        let qualname: Rc<str> = Rc::from(env.qualname_for(f.name.as_str()));
        let body = Rc::new(f.body.clone());
        // Compute the slot layout on the exact `Rc`'d body clone the VM will
        // later walk (the analysis stamps node indices onto its `Name` nodes).
        let slot_info = Rc::new(crate::slots::SlotInfo::analyze(&f.parameters, &body));
        let generator = generator_kind(f.is_async, &body);
        let mut attrs: HashMap<String, Value> = HashMap::new();
        if f.type_params.is_some() {
            let params = self.build_type_params(f.type_params.as_deref(), env)?;
            attrs.insert("__type_params__".to_owned(), params);
        }
        Ok(Function {
            name: f.name.as_str().to_owned(),
            qualname,
            params: f.parameters.clone(),
            body,
            defaults,
            closure: env.clone(),
            is_async: f.is_async,
            is_static: has_deco("staticmethod"),
            is_classmethod: has_deco("classmethod"),
            source: self.current_source.clone(),
            slot_info,
            generator,
            attrs: RefCell::new(attrs),
            c_builtin: std::cell::Cell::new(false),
        })
    }

    /// The `__type_params__` tuple for a PEP 695 parameter list. Every entry
    /// is a real `TypeVar` / `TypeVarTuple` / `ParamSpec` object, with the
    /// bound, constraints and PEP 696 default the source gave it — the type
    /// checker erases them, but a program can still read them back.
    fn build_type_params(
        &mut self,
        params: Option<&ast::TypeParams>,
        env: &EnvRef,
    ) -> Result<Value, Unwind> {
        let Some(params) = params else {
            return Ok(Value::Tuple(Rc::new(Vec::new())));
        };
        let mut out = Vec::with_capacity(params.len());
        for p in params.iter() {
            let (kind, name, bound, default) = match p {
                ast::TypeParam::TypeVar(t) => (
                    "TypeVar",
                    t.name.as_str(),
                    t.bound.as_deref(),
                    t.default.as_deref(),
                ),
                ast::TypeParam::TypeVarTuple(t) => {
                    ("TypeVarTuple", t.name.as_str(), None, t.default.as_deref())
                }
                ast::TypeParam::ParamSpec(t) => {
                    ("ParamSpec", t.name.as_str(), None, t.default.as_deref())
                }
            };
            let mut args = vec![Value::Str(Rc::new(name.to_owned()))];
            let mut kwargs: Vec<(String, Value)> = Vec::new();
            // `[T: (int, str)]` is a constraint *tuple*; anything else is a
            // bound, which is where CPython puts it too.
            if let Some(b) = bound {
                match b {
                    Expr::Tuple(t) => {
                        for element in &t.elts {
                            args.push(self.eval_expr(element, env)?);
                        }
                    }
                    other => kwargs.push(("bound".to_owned(), self.eval_expr(other, env)?)),
                }
            }
            if let Some(d) = default {
                kwargs.push(("default".to_owned(), self.eval_expr(d, env)?));
            }
            // PEP 695 parameters always infer their variance, which is what
            // makes them repr bare (`T`) rather than `~T`.
            if kind != "TypeVarTuple" {
                kwargs.push(("infer_variance".to_owned(), Value::Bool(true)));
            }
            let class = crate::builtins::type_param_class(self, kind)?;
            out.push(self.call_value(class, args, &kwargs)?);
        }
        Ok(Value::Tuple(Rc::new(out)))
    }

    fn build_class(&mut self, c: &ast::StmtClassDef, env: &EnvRef) -> Result<Rc<Class>, Unwind> {
        // Resolve base classes.
        let mut bases = Vec::new();
        // Builtin *type* bases (`class Counter(dict)`, `class Flags(int)`)
        // are constructor natives, not `Class`es; remember their names so
        // `isinstance(x, dict)` still answers like CPython.
        let mut builtin_bases: Vec<Value> = Vec::new();
        // The header's class bases and builtin type / exception bases,
        // interleaved in declaration order, for the C3 `__mro__` /
        // `__bases__`.
        let mut header_bases: Vec<Value> = Vec::new();
        let mut header_has_builtin = false;
        // Builtin exception bases reached through a computed expression
        // (`type(ValueError())`), which the header-name scan below misses.
        let mut computed_exc_bases: Vec<Value> = Vec::new();
        if let Some(args) = &c.arguments {
            for arg in args.args.iter() {
                let v = self.eval_expr(arg, env)?;
                if let Value::Class(sc) = &v {
                    if crate::builtins::is_builtin_type_class(sc)
                        && name_is_exception_base(&sc.name)
                    {
                        computed_exc_bases.push(Value::Str(Rc::new(sc.name.clone())));
                    }
                }
                // A computed builtin base (`class E(type(ValueError()))`)
                // arrives as the `type(x)` stand-in; it means the builtin of
                // that name, as if the header had spelt it.
                // `class Stack(typing.List[int])` / `(Generic[T])`: a
                // subscripted `typing` form's base is its origin (an inert
                // form such as `Generic` is ignored below, as when bare).
                // A special form (`Union[...]`, `Literal[...]`, `Final[...]`)
                // has no class behind it and refuses, as CPython's do.
                let v = match v {
                    Value::Instance(inst) if inst.class.name == "_TypingAlias" => {
                        let special = inst
                            .fields
                            .borrow()
                            .get("_special")
                            .is_some_and(Value::truthy);
                        if special {
                            let shown = self.repr_of(&Value::Instance(inst.clone()))?;
                            return Err(type_error(format!("Cannot subclass {shown}")));
                        }
                        inst.fields
                            .borrow()
                            .get("__origin__")
                            .cloned()
                            .unwrap_or(Value::None)
                    }
                    other => other,
                };
                let v = match v {
                    Value::Class(c) if crate::builtins::is_builtin_type_class(&c) => self
                        .builtin_globals
                        .get(&c.name)
                        .cloned()
                        .unwrap_or(Value::Class(c)),
                    other => other,
                };
                match v {
                    Value::Class(c) => {
                        if crate::value::is_builtin_object(&c) {
                            // An explicit `object` base stays in `__bases__`.
                            header_has_builtin = true;
                            header_bases.push(Value::Str(Rc::new("object".to_owned())));
                        } else {
                            header_bases.push(Value::Class(c.clone()));
                        }
                        bases.push(c)
                    }
                    // `class Named(Box[int])`: a generic alias's
                    // `__mro_entries__` is its origin class.
                    Value::Instance(inst) if inst.class.name == "_GenericAlias" => {
                        if let Some(Value::Class(origin)) = inst.fields.borrow().get("__origin__") {
                            header_bases.push(Value::Class(origin.clone()));
                            bases.push(origin.clone());
                        }
                    }
                    // Other subclassable builtins the VM does not model as
                    // a base still belong in `__mro__` / `__bases__`.
                    Value::Native(n) if matches!(n.name, "type" | "complex" | "bytearray") => {
                        header_has_builtin = true;
                        header_bases.push(Value::Str(Rc::new(n.name.to_owned())));
                    }
                    Value::Native(n)
                        if builtin_exc_mro(n.name).is_some()
                            && matches!(
                                self.builtin_globals.get(n.name),
                                Some(Value::Native(_))
                            ) =>
                    {
                        header_has_builtin = true;
                        header_bases.push(Value::Str(Rc::new(n.name.to_owned())));
                        // An aliased base (`Alias = ValueError`) is missed by
                        // the header-name scan below.
                        computed_exc_bases.push(Value::Str(Rc::new(n.name.to_owned())));
                    }
                    Value::Module(_) => {
                        // e.g. `typing.Protocol` referenced as `Protocol` — ignored for v1.
                    }
                    Value::Native(n)
                        if matches!(
                            n.name,
                            "dict"
                                | "list"
                                | "set"
                                | "frozenset"
                                | "tuple"
                                | "str"
                                | "int"
                                | "float"
                                | "bytes"
                                | "object"
                        ) =>
                    {
                        header_has_builtin = true;
                        header_bases.push(Value::Str(Rc::new(n.name.to_owned())));
                        builtin_bases.push(Value::Str(Rc::new(n.name.to_owned())));
                    }
                    _ => {
                        // Builtin marker classes like `Protocol`, `BaseModel`
                        // — for v1 we ignore non-Class bases.
                    }
                }
            }
        }

        // Walk the class body in a temporary scope so any non-fn statements
        // (constants, comprehensions used as defaults) get evaluated.
        let body_env = Env::new_child(env);
        // The class body's own namespace, where its statements are
        // evaluated and every name they define is bound — so a later
        // statement sees an earlier `def` or assignment (`__rmul__ =
        // __mul__`, `double = partialmethod(scaled, 2)`, `@handle.register`),
        // as in CPython. It is a child of `body_env`, which stays empty and
        // is what methods close over: CPython skips the class scope when a
        // method body resolves a bare name, so a class attribute must never
        // shadow a module global inside one.
        let body_ns = Env::new_child(&body_env);
        body_ns.mark_class_namespace();
        // Methods close over `body_env` and nested definitions run in
        // `body_ns`; both name what they define under the class.
        // An `impl Foo:` block arrives as `class __typhon_impl_Foo`; its
        // methods are `Foo`'s.
        let lexical_name = c.name.as_str();
        let lexical_name = lexical_name
            .strip_prefix("__typhon_impl_")
            .unwrap_or(lexical_name);
        let class_qualname = env.qualname_for(lexical_name);
        let class_scope: Rc<str> = Rc::from(class_qualname.as_str());
        body_env.set_qual_scope(class_scope.clone(), false);
        body_ns.set_qual_scope(class_scope, false);

        // A class is dataclass-shaped (annotated assigns are instance fields)
        // when it carries a `@dataclass` decorator. A `plain class` emits a
        // bare class with no decorator, so its annotated assigns with a
        // default are class attributes, not slots. `ClassVar[...]` is always
        // a class attribute regardless of class kind.
        let rightmost_name = |e: &Expr| -> Option<String> {
            match e {
                Expr::Name(n) => Some(n.id.as_str().to_owned()),
                Expr::Attribute(a) => Some(a.attr.as_str().to_owned()),
                Expr::Call(call) => match call.func.as_ref() {
                    Expr::Name(n) => Some(n.id.as_str().to_owned()),
                    Expr::Attribute(a) => Some(a.attr.as_str().to_owned()),
                    _ => None,
                },
                _ => None,
            }
        };
        let is_dataclass = c
            .decorator_list
            .iter()
            .any(|d| rightmost_name(&d.expression).as_deref() == Some("dataclass"));
        // A `model` class emits `class Foo(BaseModel):` — no `@dataclass`
        // decorator, because Pydantic generates the constructor itself. Its
        // annotated assigns are still *fields*, and every one of them
        // ordinarily carries a default. Reading `is_dataclass` alone
        // classified each defaulted field as a class attribute, so the VM
        // built a constructor that had never heard of it: `Foo(port=8080)`
        // and `Foo.model_validate({...})` raised TypeError under `tyc run`
        // while the same program worked under `tyc build` + CPython.
        //
        // `BaseModel` never resolves to a `Value::Class` in the VM (it is a
        // shim), so it is absent from `bases` by the time this runs — match
        // it on the base expression instead.
        let is_pydantic_model = c
            .arguments
            .as_ref()
            .map(|args| {
                args.args
                    .iter()
                    .any(|b| rightmost_name(b).as_deref() == Some("BaseModel"))
            })
            .unwrap_or(false);
        // `class X(NamedTuple)` / `class X(TypedDict)`: CPython's metaclass
        // synthesises the constructor from the annotations, like a
        // dataclass does. (Both bases are identity natives in the VM.)
        let base_named = |want: &str| -> bool {
            c.arguments
                .as_ref()
                .map(|args| {
                    args.args
                        .iter()
                        .any(|b| rightmost_name(b).as_deref() == Some(want))
                })
                .unwrap_or(false)
        };
        let is_named_tuple = base_named("NamedTuple");
        let is_typed_dict = base_named("TypedDict");
        let is_typing_record = is_named_tuple || is_typed_dict;
        let has_generated_fields = is_dataclass || is_pydantic_model || is_typing_record;
        // PEP 695 `class X[T](object):` — the type-parameter syntax appends
        // `Generic` after the explicit bases, and `object` before `Generic`
        // is an unsatisfiable MRO. CPython raises at class creation.
        if c.type_params.is_some()
            && c.arguments.as_ref().is_some_and(|args| {
                args.args
                    .iter()
                    .any(|b| matches!(b, Expr::Name(n) if n.id.as_str() == "object"))
            })
        {
            return Err(type_error(
                "Cannot create a consistent method resolution order (MRO) for bases object, Generic",
            ));
        }
        // `interface X:` lowers to `class X(Protocol):`. `typing.Protocol` is
        // an identity native in the VM, not a class, so it never survives into
        // `bases` — read it off the base expression instead.
        let is_protocol = c
            .arguments
            .as_ref()
            .map(|args| {
                args.args.iter().any(|b| {
                    let head = match b {
                        Expr::Subscript(s) => s.value.as_ref(),
                        other => other,
                    };
                    rightmost_name(head).as_deref() == Some("Protocol")
                })
            })
            .unwrap_or(false);
        let is_classvar = |ann: &Expr| -> bool {
            let head = match ann {
                Expr::Subscript(s) => s.value.as_ref(),
                other => other,
            };
            matches!(head, Expr::Name(n) if n.id.as_str() == "ClassVar")
                || matches!(head, Expr::Attribute(a) if a.attr.as_str() == "ClassVar")
        };

        let mut fields = Vec::new();
        let mut methods: HashMap<String, Rc<Function>> = HashMap::new();
        let mut class_attrs: HashMap<String, Value> = HashMap::new();
        // A protocol's annotated data members (`interface X: name: str`).
        let mut protocol_data: Vec<Value> = Vec::new();
        let mut properties: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut classmethods: std::collections::HashSet<String> = std::collections::HashSet::new();

        for stmt in &c.body {
            match stmt {
                Stmt::FunctionDef(f) => {
                    let func = self.build_function(f, &body_env)?;
                    // `@prop.setter` / `@prop.deleter` register the decorated
                    // function as the property's setter/deleter (under a
                    // sentinel class-attr key) rather than overriding the
                    // getter method. Evaluating `prop.setter` directly would
                    // fail (`prop` isn't bound during class-body execution).
                    let mut setter_target: Option<(&str, String)> = None;
                    for deco in f.decorator_list.iter() {
                        if let Expr::Attribute(a) = &deco.expression {
                            let role = match a.attr.as_str() {
                                "setter" => "setter",
                                "deleter" => "deleter",
                                _ => continue,
                            };
                            if let Expr::Name(prop) = a.value.as_ref() {
                                setter_target = Some((role, prop.id.as_str().to_owned()));
                            }
                        }
                    }
                    if let Some((role, prop)) = setter_target {
                        class_attrs.insert(
                            format!("__typhon_{role}__{prop}"),
                            Value::Function(Rc::new(func)),
                        );
                        continue;
                    }
                    let mut v = Value::Function(Rc::new(func));
                    let has_deco = |want: &str| {
                        f.decorator_list.iter().any(
                            |d| matches!(&d.expression, Expr::Name(n) if n.id.as_str() == want),
                        )
                    };
                    // `@cached_property` (also under the `_typhon_cached_property`
                    // alias a class-body `lazy let` lowers to, or spelled
                    // `functools.cached_property`) reads like a property and
                    // memoises its first result on the instance.
                    let deco_named = |want: &str| {
                        f.decorator_list
                            .iter()
                            .any(|d| decorator_simple_name(&d.expression).as_deref() == Some(want))
                    };
                    let is_cached_property =
                        deco_named("cached_property") || deco_named("_typhon_cached_property");
                    let is_property = has_deco("property") || is_cached_property;
                    let is_classmethod = has_deco("classmethod");
                    for deco in f.decorator_list.iter().rev() {
                        v = self.apply_decorator(deco, v, &body_ns)?;
                    }
                    // The class body binds the decorator's *result* to the
                    // `def`'s own name — CPython does not consult the
                    // returned function's `__name__`. Registering under the
                    // wrapper's name instead meant any decorator returning a
                    // differently-named function (every `@functools.wraps`
                    // wrapper, spelled `def wrapper(...)`) hid the method:
                    // `obj.greet()` raised `attribute not found`.
                    let declared = f.name.as_str().to_owned();
                    body_ns.set(&declared, v.clone());
                    // `global f` / `nonlocal f` in the class body sends the
                    // `def` to the outer binding; the class gains no method.
                    if body_ns.declared_outer(&declared) {
                        continue;
                    }
                    if let Value::Function(func) = &v {
                        if is_property {
                            properties.insert(declared.clone());
                        }
                        if is_cached_property {
                            class_attrs.insert(
                                format!("__typhon_cached_prop__{declared}"),
                                Value::Bool(true),
                            );
                        }
                        if is_classmethod {
                            classmethods.insert(declared.clone());
                        }
                        methods.insert(declared, func.clone());
                    } else {
                        class_attrs.insert(declared, v);
                    }
                }
                Stmt::AnnAssign(a) => {
                    if let Expr::Name(n) = a.target.as_ref() {
                        let default = match &a.value {
                            Some(e) => Some(self.eval_expr(e, &body_ns)?),
                            None => None,
                        };
                        if let Some(v) = &default {
                            body_ns.set(n.id.as_str(), v.clone());
                        }
                        let classvar = is_classvar(&a.annotation);
                        // ClassVar is always a class attribute. In a non-
                        // dataclass (`plain class`) an annotated assign with a
                        // default is also a class attribute, not an instance
                        // slot. Everything else is a dataclass field.
                        if classvar || (!has_generated_fields && default.is_some()) {
                            if let Some(v) = default {
                                class_attrs.insert(n.id.as_str().to_owned(), v);
                            }
                        } else if !has_generated_fields {
                            // A bare annotation in a plain class (`plain
                            // class` / `class!`) creates no attribute and no
                            // constructor parameter — exactly CPython. On a
                            // protocol it is still a member to check for.
                            if is_protocol {
                                protocol_data.push(Value::Str(Rc::new(n.id.as_str().to_owned())));
                            }
                        } else {
                            fields.push(ClassField {
                                name: n.id.as_str().to_owned(),
                                default,
                                annotation: Some(format_cast_type(&a.annotation)),
                            });
                        }
                    }
                }
                Stmt::Assign(a) => {
                    let v = self.eval_expr(&a.value, &body_ns)?;
                    for t in &a.targets {
                        if let Expr::Name(n) = t {
                            body_ns.set(n.id.as_str(), v.clone());
                            // A `global` / `nonlocal` name binds outside the
                            // class, not as a class attribute.
                            if !body_ns.declared_outer(n.id.as_str()) {
                                class_attrs.insert(n.id.as_str().to_owned(), v.clone());
                            }
                        }
                    }
                }
                Stmt::Global(_) | Stmt::Nonlocal(_) => self.exec_stmt(stmt, &body_ns)?,
                // `del name` unbinds a class attribute; an absent one is a
                // `NameError`, as in CPython's class namespace.
                Stmt::Delete(d) => {
                    self.exec_delete(d, &body_ns)?;
                    fn deleted_names<'e>(t: &'e Expr, out: &mut Vec<&'e str>) {
                        match t {
                            Expr::Name(n) => out.push(n.id.as_str()),
                            Expr::Tuple(t) => t.elts.iter().for_each(|e| deleted_names(e, out)),
                            Expr::List(l) => l.elts.iter().for_each(|e| deleted_names(e, out)),
                            _ => {}
                        }
                    }
                    let mut names = Vec::new();
                    d.targets.iter().for_each(|t| deleted_names(t, &mut names));
                    // A deleted `def` takes its method, property and
                    // classmethod registrations with it.
                    for name in names {
                        class_attrs.remove(name);
                        methods.remove(name);
                        properties.remove(name);
                        classmethods.remove(name);
                        for role in ["cached_prop", "setter", "deleter"] {
                            class_attrs.remove(&format!("__typhon_{role}__{name}"));
                        }
                    }
                }
                Stmt::Pass(_) => {}
                Stmt::Expr(_) => {} // docstrings etc.
                _ => {}
            }
        }

        // `dataclasses._get_field`: a default whose type is unhashable is
        // refused when the class is created.
        if is_dataclass {
            for f in &fields {
                if let Some(type_repr) = f.default.as_ref().and_then(mutable_default_type) {
                    return Err(crate::error::value_error(format!(
                        "mutable default {type_repr} for field {} is not allowed: use default_factory",
                        f.name
                    )));
                }
            }
        }

        // Names the subclass defines itself — an inherited descriptor marker
        // (`@property` / `@classmethod`) must NOT carry over to a name the
        // subclass has overridden with a plain method.
        let own_method_names: std::collections::HashSet<String> =
            methods.keys().chain(class_attrs.keys()).cloned().collect();

        // C3 linearisation of the ancestors: every lookup, `super()` and
        // `__mro__` walk it. Methods and user-visible class attributes are
        // *not* copied into the subclass — CPython resolves them through the
        // MRO at read time, so an attribute set on a base after a subclass
        // was created is visible through it, a subclass's own class
        // attribute shadows an inherited method, and a diamond resolves
        // `D(B, C)` as D > B > C > A rather than depth-first.
        for base in &bases {
            for (name, v) in base.class_attrs.borrow().iter() {
                // The VM's internal `__typhon_*` class-kind records are still
                // inherited by copy (they are written once, at class
                // creation) — except the enum sentinels (a subclass is not
                // the enum base marker, and each enum owns its member list)
                // and the per-level markers each class answers for itself.
                if !name.starts_with("__typhon_")
                    || is_enum_sentinel(name)
                    || is_uninherited_marker(name)
                {
                    continue;
                }
                class_attrs.entry(name.clone()).or_insert_with(|| v.clone());
            }
            for name in base.properties.borrow().iter() {
                if !own_method_names.contains(name) {
                    properties.insert(name.clone());
                }
            }
            for name in base.classmethods.borrow().iter() {
                if !own_method_names.contains(name) {
                    classmethods.insert(name.clone());
                }
            }
        }

        // Accumulate annotated fields across the FULL inheritance chain so a
        // synthesised constructor for `C(B(A))` knows about A's and B's
        // fields too — not just the single nearest hop. Base fields come
        // first (matching dataclass field order); a field redeclared on a
        // subclass keeps the subclass's position/default.
        let mut inherited: Vec<ClassField> = Vec::new();
        let mut seen: std::collections::HashSet<String> =
            fields.iter().map(|f| f.name.clone()).collect();
        for base in &bases {
            for bf in Self::collect_mro_fields(base) {
                if seen.insert(bf.name.clone()) {
                    inherited.push(bf);
                }
            }
        }
        // Prepend inherited fields (parents before children).
        let mut all_fields = inherited;
        all_fields.extend(fields);
        let fields = all_fields;

        // An exception subclass either inherits a builtin exception base
        // (dropped above because the VM models builtin exceptions as native
        // constructors, not `Value::Class`) or a user class already flagged
        // as an exception. Detect the builtin case syntactically by the
        // base's trailing name — the same `*Error`/`*Exception`/`*Warning`
        // (+ exact builtins) heuristic the desugar pass uses — and the user
        // case by propagating the flag through `bases`.
        // Builtin exception base names (`KeyError`, `ValueError`, …) appearing
        // in this class's base list. They're dropped from `bases` (the VM has
        // no `Value::Class` for builtin exceptions), so record them here so
        // `except KeyError` can catch a user `class MyKeyError(KeyError):`.
        let mut builtin_exc_bases: Vec<Value> = c
            .arguments
            .as_ref()
            .map(|args| {
                args.args
                    .iter()
                    .filter_map(base_trailing_name)
                    .filter(|n| name_is_exception_base(n))
                    .map(|n| Value::Str(Rc::new(n.to_owned())))
                    .collect()
            })
            .unwrap_or_default();
        for b in computed_exc_bases {
            let dup = builtin_exc_bases
                .iter()
                .any(|x| matches!((x, &b), (Value::Str(a), Value::Str(c)) if a == c));
            if !dup {
                builtin_exc_bases.push(b);
            }
        }
        let is_exception = bases.iter().any(|b| b.is_exception) || !builtin_exc_bases.is_empty();
        // Never inherited: a base's record describes the base's header.
        class_attrs.remove("__typhon_header_bases__");
        if header_has_builtin {
            class_attrs.insert(
                "__typhon_header_bases__".to_owned(),
                Value::Tuple(Rc::new(header_bases)),
            );
        }
        if !builtin_exc_bases.is_empty() {
            class_attrs.insert(
                "__typhon_exc_bases__".to_owned(),
                Value::Tuple(Rc::new(builtin_exc_bases)),
            );
        }
        // Class-kind markers, read back by `dataclasses.is_dataclass` /
        // `asdict` and by the pydantic `str()` / `model_dump` paths. Like the
        // other `__typhon_*` class attributes they never reach an instance.
        if is_dataclass {
            class_attrs.insert("__typhon_dataclass__".to_owned(), Value::Bool(true));
            // Unlike `__typhon_dataclass__` (inherited, as CPython's
            // `is_dataclass` is), this one marks the level that `@dataclass`
            // itself decorated and so generated methods for.
            class_attrs.insert("__typhon_dc_own__".to_owned(), Value::Bool(true));
        }
        if is_pydantic_model {
            class_attrs.insert("__typhon_pydantic_model__".to_owned(), Value::Bool(true));
        }

        // Facts the hash / equality / attribute protocols read back
        // (`value::instance_hash_mode`, `class_eq_by_fields`,
        // `class_is_frozen_dataclass`, slots enforcement, `object.__repr__`):
        // which dunders this body defined itself, an explicit
        // `__hash__ = None`, the `@dataclass(...)` option flags, and the
        // defining module. None of these are inherited (see
        // `is_uninherited_marker`) — each MRO level answers for itself.
        if own_method_names.contains("__hash__") {
            class_attrs.insert("__typhon_own_hash__".to_owned(), Value::Bool(true));
        }
        if own_method_names.contains("__eq__") {
            class_attrs.insert("__typhon_own_eq__".to_owned(), Value::Bool(true));
        }
        if matches!(class_attrs.get("__hash__"), Some(Value::None)) {
            class_attrs.insert("__typhon_hash_none__".to_owned(), Value::Bool(true));
        }
        if is_dataclass {
            for (option, marker) in [
                ("eq", "__typhon_dc_eq__"),
                ("frozen", "__typhon_dc_frozen__"),
                ("unsafe_hash", "__typhon_dc_unsafe_hash__"),
                ("slots", "__typhon_dc_slots__"),
                ("order", "__typhon_dc_order__"),
                ("repr", "__typhon_dc_repr__"),
                ("init", "__typhon_dc_init__"),
            ] {
                if let Some(flag) = dataclass_option(&c.decorator_list, option) {
                    class_attrs.insert(marker.to_owned(), Value::Bool(flag));
                }
            }
        }
        if is_typing_record {
            class_attrs.insert("__typhon_generated_init__".to_owned(), Value::Bool(true));
        }
        // `class Point(NamedTuple)` is a tuple in CPython: `p[0]`, `len(p)`,
        // `p == (1, 2)`, `Point(x=1, y=2)` repr, `_replace` / `_asdict`.
        // Give it the same `_NamedTupleBase` template `collections.namedtuple`
        // uses, keyed by the annotated fields, and let the template's
        // `__init__` run instead of the generated-field one.
        if is_named_tuple {
            let template = crate::builtins::namedtuple_base_class(self)?;
            if let Value::Class(template) = template {
                class_attrs.remove("__typhon_generated_init__");
                class_attrs.insert(
                    "_fields".to_owned(),
                    Value::Tuple(Rc::new(
                        fields
                            .iter()
                            .map(|f| Value::Str(Rc::new(f.name.clone())))
                            .collect(),
                    )),
                );
                let defaults: crate::value::DictMap = fields
                    .iter()
                    .filter_map(|f| {
                        f.default
                            .clone()
                            .map(|d| (crate::value::HashKey::Str(Rc::new(f.name.clone())), d))
                    })
                    .collect();
                class_attrs.insert(
                    "_field_defaults".to_owned(),
                    Value::Dict(Rc::new(crate::value::FrozenCell::new(defaults))),
                );
                bases.push(template);
            }
        }
        // `class User(TypedDict)` is *not* a class at runtime: CPython's
        // metaclass makes `User(id=1, name="a")` return a plain `dict`, so
        // `u["name"]` works and `u.name` does not. Mark the class so the
        // call path builds the mapping instead of an instance.
        if is_typed_dict {
            class_attrs.insert("__typhon_typed_dict__".to_owned(), Value::Bool(true));
        }
        // `class X(ABC)` / `metaclass=ABCMeta`: instances are refused while
        // an abstract method is unimplemented (`ABC` itself is an identity
        // stand-in, so the base is read off the class header). Subclasses
        // inherit the marker.
        let abc_header = c.arguments.as_ref().is_some_and(|args| {
            args.args
                .iter()
                .any(|b| base_trailing_name(b) == Some("ABC"))
                || args.keywords.iter().any(|k| {
                    k.arg.as_ref().is_some_and(|a| a.as_str() == "metaclass")
                        && base_trailing_name(&k.value) == Some("ABCMeta")
                })
        });
        if abc_header {
            class_attrs.insert("__typhon_abc__".to_owned(), Value::Bool(true));
        }
        // `class Box(Generic[T])` (the pre-PEP 695 spelling) is subscriptable.
        let generic_header = c.arguments.as_ref().is_some_and(|args| {
            args.args.iter().any(|b| {
                matches!(b, Expr::Subscript(s)
                    if matches!(base_trailing_name(&s.value), Some("Generic" | "Protocol")))
            })
        });
        if generic_header {
            class_attrs.insert("__typhon_generic__".to_owned(), Value::Bool(true));
        }
        if !builtin_bases.is_empty() {
            class_attrs.insert(
                "__typhon_builtin_bases__".to_owned(),
                Value::Tuple(Rc::new(builtin_bases)),
            );
        }
        // `Cls.__doc__` — the class body's leading string literal.
        if let Some(doc) = class_docstring(c) {
            let doc = self.str_constant(&doc);
            class_attrs.insert("__typhon_doc__".to_owned(), Value::Str(doc));
        }
        class_attrs.insert(
            "__typhon_module__".to_owned(),
            Value::Str(Rc::new(self.current_module_name.clone())),
        );
        // Only a *generic* class carries the attribute, as in CPython, so a
        // plain class's `__dict__` is not given a spurious entry.
        if c.type_params.is_some() {
            let params = self.build_type_params(c.type_params.as_deref(), env)?;
            class_attrs.insert("__type_params__".to_owned(), params);
        }
        // `@runtime_checkable` opts a Protocol into `isinstance`. CPython
        // stamps exactly this attribute, and refuses the check without it.
        if c.decorator_list
            .iter()
            .any(|d| rightmost_name(&d.expression).as_deref() == Some("runtime_checkable"))
        {
            class_attrs.insert("_is_runtime_protocol".to_owned(), Value::Bool(true));
        }
        if !protocol_data.is_empty() {
            class_attrs.insert(
                "__typhon_protocol_data__".to_owned(),
                Value::Tuple(Rc::new(protocol_data)),
            );
        }
        // After every base is known (a `NamedTuple` gains its template base
        // above).
        let mro = crate::value::linearize(&bases).map_err(|names| {
            type_error(format!(
                "Cannot create a consistent method resolution order (MRO) for bases {names}"
            ))
        })?;
        // The qualname is a constant of the defining module, as in CPython.
        let class_qualname = self.str_constant(&class_qualname);
        let class = Rc::new(Class {
            name: c.name.as_str().to_owned(),
            qualname: class_qualname,
            methods: RefCell::new(methods),
            fields,
            class_attrs: RefCell::new(class_attrs),
            bases,
            mro,
            properties: RefCell::new(properties),
            classmethods: RefCell::new(classmethods),
            is_exception,
            is_protocol,
        });

        // Enum subclass: convert simple class-level assignments (`RED = 1`)
        // into singleton member instances carrying `.name` / `.value`, and
        // record their definition order so `for c in Color` iterates them.
        // Done after the `Class` exists so each member can be an `Instance`
        // of it; skipped for the bare base marker itself.
        if Self::is_enum_class(&class)
            && !class
                .class_attrs
                .borrow()
                .contains_key("__typhon_enum_base__")
        {
            self.materialise_enum_members(&class, c);
        }
        // `ABCMeta.__new__` fixes the abstract set when the class is made;
        // `abc.update_abstractmethods` recomputes it.
        if crate::builtins::is_abc_class(&class) {
            update_abstract_set(&class);
        }

        self.finish_class_creation(&class, c, env)?;
        Ok(class)
    }

    /// The two hooks `type.__new__` runs once a class object exists: every
    /// class attribute whose type defines `__set_name__` learns its owner and
    /// name, then the nearest ancestor's `__init_subclass__` (an implicit
    /// classmethod) is called with the class header's keyword arguments —
    /// how plugin registries and validating base classes work.
    fn finish_class_creation(
        &mut self,
        class: &Rc<Class>,
        c: &ast::StmtClassDef,
        env: &EnvRef,
    ) -> Result<(), Unwind> {
        let candidates: Vec<(String, Value)> = class
            .class_attrs
            .borrow()
            .iter()
            .filter(|(k, v)| !k.starts_with("__typhon_") && matches!(v, Value::Instance(_)))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (name, v) in candidates {
            if let Value::Instance(d) = &v {
                if let Some(set_name) = self.find_method(&d.class, "__set_name__") {
                    self.call_value(
                        Value::BoundMethod {
                            receiver: Box::new(v.clone()),
                            function: set_name,
                        },
                        vec![Value::Class(class.clone()), Value::Str(Rc::new(name))],
                        &[],
                    )?;
                }
            }
        }
        // `TypedDict`'s own class keywords (`total`, and PEP 728's `closed` /
        // `extra_items`) are consumed by its metaclass, never passed on to
        // `__init_subclass__`.
        let is_typed_dict = std::iter::once(class)
            .chain(class.mro.iter())
            .any(|k| k.class_attrs.borrow().contains_key("__typhon_typed_dict__"));
        let mut kwargs: Vec<(String, Value)> = Vec::new();
        if let Some(args) = &c.arguments {
            for kw in args.keywords.iter() {
                match kw.arg.as_ref().map(|a| a.as_str()) {
                    Some("metaclass") => {}
                    Some("total" | "closed" | "extra_items") if is_typed_dict => {
                        self.eval_expr(&kw.value, env)?;
                    }
                    Some(name) => kwargs.push((name.to_owned(), self.eval_expr(&kw.value, env)?)),
                    None => {}
                }
            }
        }
        let hook = class.mro.iter().find_map(|base| {
            base.methods
                .borrow()
                .get("__init_subclass__")
                .map(|m| (base.clone(), m.clone()))
        });
        match hook {
            Some((owner, init_subclass)) => {
                self.call_method_with_frame(
                    &init_subclass,
                    owner,
                    Value::Class(class.clone()),
                    vec![],
                    &kwargs,
                )?;
            }
            None if !kwargs.is_empty() => {
                return Err(type_error(format!(
                    "{}.__init_subclass__() takes no keyword arguments",
                    class.name
                )));
            }
            None => {}
        }
        Ok(())
    }

    fn apply_decorator(
        &mut self,
        deco: &ast::Decorator,
        target: Value,
        env: &EnvRef,
    ) -> Result<Value, Unwind> {
        // Recognise a few well-known decorators that we either no-op
        // (validation-only) or implement natively.
        if let Some(name) = decorator_simple_name(&deco.expression) {
            match name.as_str() {
                // Validation-only — emitted code paths handle these statically.
                "pure" | "dataclass" | "gatherable" | "override" | "final" | "staticmethod"
                | "classmethod" => return Ok(target),
                "memo" | "cache" | "lru_cache" => {
                    return Ok(self.wrap_memo(target));
                }
                _ => {}
            }
        }
        // Generic path: call the decorator value.
        let f = self.eval_expr(&deco.expression, env)?;
        self.call_value(f, vec![target], &[])
    }

    fn wrap_memo(&mut self, target: Value) -> Value {
        let cache: Rc<RefCell<HashMap<HashKey, Value>>> = Rc::new(RefCell::new(HashMap::new()));
        let inner = target;
        let func = NativeFn::new("memo", move |interp, args| {
            // Hash all positional arguments together.
            let mut keys = Vec::with_capacity(args.len());
            for a in &args {
                keys.push(interp.hash_key(a)?);
            }
            let key = HashKey::Tuple(Rc::new(keys));
            if let Some(v) = cache.borrow().get(&key).cloned() {
                return Ok(v);
            }
            let result = interp.call_value(inner.clone(), args, &[])?;
            cache.borrow_mut().insert(key, result.clone());
            Ok(result)
        });
        Value::Native(Rc::new(func))
    }

    // ── Imports ────────────────────────────────────────────────────────────

    /// The dotted package a relative import of `level` dots resolves
    /// against, given where the importing module lives.
    ///
    /// `level == 1` is the importing module's own package; each further dot
    /// strips one segment. Walking past the source root clamps to the root
    /// rather than erroring — CPython raises here, but the VM has no
    /// `__package__` to report and a clamp degrades to the pre-fix
    /// behaviour (resolve at the root) instead of failing a program that
    /// `tyc build` accepts.
    fn relative_import_base(&self, level: u32) -> Vec<String> {
        let strip = level.saturating_sub(1) as usize;
        let keep = self.current_package.len().saturating_sub(strip);
        self.current_package[..keep].to_vec()
    }

    /// The names `from module import *` binds: the module's `__all__` when it
    /// declares one, otherwise every member whose name does not start with
    /// `_`. Mirrors CPython.
    fn module_public_members(&mut self, module: &Value) -> Vec<(String, Value)> {
        let Value::Module(m) = module else {
            return Vec::new();
        };
        let members = m.members.borrow();
        let declared: Option<Vec<String>> = members.get("__all__").and_then(|v| match v {
            Value::List(items) => Some(
                items
                    .borrow()
                    .iter()
                    .filter_map(|i| match i {
                        Value::Str(s) => Some((**s).clone()),
                        _ => None,
                    })
                    .collect(),
            ),
            _ => None,
        });
        match declared {
            Some(names) => names
                .into_iter()
                .filter_map(|n| members.get(&n).map(|v| (n, v.clone())))
                .collect(),
            None => members
                .iter()
                .filter(|(k, _)| !k.starts_with('_'))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        }
    }

    pub fn import_module(&mut self, name: &str) -> Result<Value, Unwind> {
        // Cache hit: same name imported earlier in the same VM run.
        if let Some(cached) = self.module_cache.get(name).cloned() {
            return Ok(cached);
        }
        // `enum` is provided natively so that `from enum import Enum`
        // resolves to a real `Enum` base class with member/value/name
        // semantics — and crucially never falls through to loading a
        // sibling `enum.ty` (which, for the repro file literally named
        // `enum.ty`, would recursively import itself and overflow the
        // host stack).
        if name == "enum" {
            let m = self.make_enum_module();
            self.module_cache.insert(name.to_owned(), m.clone());
            return Ok(m);
        }
        // CPython imports a dotted name parent-first: `import a.b.c` runs
        // `a`, then `a.b`, then `a.b.c`, and binds each submodule as an
        // attribute of its parent — which is what makes `a.b.c.x` resolve
        // afterwards. A parent whose `__init__` is what is importing us
        // right now (`pub *` aggregation, a relative import) is mid-load and
        // cannot be bound to yet; its children are stamped onto it when it
        // finishes (`adopt_loaded_submodules`).
        let split = name.rsplit_once('.');
        let parent = match split {
            Some((parent_name, _)) if !self.loading_modules.contains(parent_name) => {
                Some(self.import_module(parent_name)?)
            }
            _ => None,
        };
        let child = split.map(|(_, child)| child);
        // A native package builds its own submodules (`os.path`,
        // `typhon_runtime.tasks`, `collections.abc`): the object the parent
        // exposes *is* the module, as `sys.modules["os.path"] is os.path`.
        if let (Some(Value::Module(p)), Some(child)) = (&parent, child) {
            let existing = p.members.borrow().get(child).cloned();
            if let Some(sub @ Value::Module(_)) = existing {
                self.module_cache.insert(name.to_owned(), sub.clone());
                return Ok(sub);
            }
        }
        // Try the host stdlib / typhon_runtime first so user code can't
        // accidentally shadow `import json` with a sibling json.ty (the
        // stdlib_module_shadow lint already nudges users away from this
        // at check time).
        let loaded = match crate::builtins::resolve_module(self, name) {
            Ok(v) => v,
            Err(stdlib_err) => {
                // Fall back to loading a sibling Typhon source file.
                match self.try_load_typhon_module(name)? {
                    Some(loaded) => loaded,
                    None => return Err(stdlib_err),
                }
            }
        };
        self.module_cache.insert(name.to_owned(), loaded.clone());
        if let (Some(parent), Some(child)) = (&parent, child) {
            Self::bind_submodule(parent, child, &loaded);
        }
        self.adopt_loaded_submodules(name, &loaded);
        Ok(loaded)
    }

    /// Bind a freshly imported submodule as `child` on its parent package,
    /// unless the package already has that name — CPython's
    /// `setattr(parent, child, module)` after a first import, without
    /// clobbering a binding the package body made itself.
    fn bind_submodule(parent: &Value, child: &str, module: &Value) {
        let Value::Module(p) = parent else {
            return;
        };
        let bound = p.env.as_ref().is_some_and(|e| e.get_own(child).is_some())
            || p.members.borrow().contains_key(child);
        if bound {
            return;
        }
        if let Some(env) = &p.env {
            env.set(child, module.clone());
        }
        p.members
            .borrow_mut()
            .insert(child.to_owned(), module.clone());
    }

    /// A package that has just finished loading may already have children in
    /// the import cache — the submodules its own `__init__` imported while it
    /// was mid-load. Bind each of them, as CPython did at their import.
    fn adopt_loaded_submodules(&self, name: &str, module: &Value) {
        if !matches!(module, Value::Module(_)) {
            return;
        }
        let prefix = format!("{name}.");
        let children: Vec<(String, Value)> = self
            .module_cache
            .iter()
            .filter_map(|(key, sub)| {
                let rest = key.strip_prefix(&prefix)?;
                (!rest.contains('.')).then(|| (rest.to_owned(), sub.clone()))
            })
            .collect();
        for (child, sub) in children {
            Self::bind_submodule(module, &child, &sub);
        }
    }

    /// Resolve `name` (possibly dotted) against the configured source
    /// root. Returns `Ok(Some(...))` on a successful load, `Ok(None)` if
    /// no matching `.ty` file exists, and `Err` if a file exists but
    /// failed to parse or evaluate.
    fn try_load_typhon_module(&mut self, name: &str) -> Result<Option<Value>, Unwind> {
        let Some(root) = self.source_root.clone() else {
            return Ok(None);
        };
        // `foo.bar.baz` → `foo/bar/baz.ty` or `foo/bar/baz/__init__.ty`
        let rel = name.replace('.', std::path::MAIN_SEPARATOR_STR);
        let candidates = [
            root.join(format!("{rel}.ty")),
            root.join(&rel).join("__init__.ty"),
        ];
        let path = candidates.iter().find(|p| p.exists()).cloned();
        let Some(path) = path else {
            // PEP 420: a directory with no `__init__.ty` is a namespace
            // package — an empty module whose submodules load on demand.
            // Without it, importing `a.b` parent-first could not get past a
            // plain directory `a/`.
            if root.join(&rel).is_dir() {
                return Ok(Some(namespace_package(name)));
            }
            return Ok(None);
        };

        // Guard against a self-importing module (a file that imports its
        // own module name, directly or via a cycle). Without this the
        // loader recurses until the host stack overflows.
        if self.loading_modules.contains(name) {
            return Err(crate::error::Unwind::Exception(VmException::new(
                "ImportError",
                format!("cannot import '{name}': circular import"),
            )));
        }
        self.loading_modules.insert(name.to_owned());
        let result = self.try_load_typhon_module_inner(name, &path);
        self.loading_modules.remove(name);
        result
    }

    fn try_load_typhon_module_inner(
        &mut self,
        name: &str,
        path: &std::path::Path,
    ) -> Result<Option<Value>, Unwind> {
        let source = std::fs::read_to_string(path).map_err(|e| {
            crate::error::Unwind::Exception(crate::error::VmException::new(
                "ImportError",
                format!("cannot read '{}': {e}", path.display()),
            ))
        })?;

        // Run the same front end lib.rs uses for the top-level entry (the
        // canonical sugar chain, preprocess, comptime, `@memo`, desugar), so
        // the imported module sees identical surface syntax handling.
        let (mut module, prep) =
            crate::front_end(&source, crate::FrontEnd::Program).map_err(|e| {
                crate::error::Unwind::Exception(crate::error::VmException::new(
                    "ImportError",
                    format!("parse error in '{}': {e}", path.display()),
                ))
            })?;
        self.lazy_import_aliases.extend(
            prep.lazy_imports
                .iter()
                .map(|li| (li.module.clone(), li.alias.clone())),
        );
        let (mut registry, _stats) = tyc_analyse::extract_builtin_extensions(&mut module);
        // Store the module's own extension registry for cross-module
        // rewrite (#202) before the merge below adds its imports' entries.
        if !registry.is_empty() {
            self.builtin_ext_registries
                .insert(name.to_owned(), registry.clone());
        }
        // Mirror the entry-module pipeline (lib.rs): an imported module's
        // own `extend BUILTIN` call sites on receivers it imports from
        // *its* siblings (`describe(s).slug()` with `describe` from a
        // sibling and `slug` declared there) must be lowered too, else
        // the VM raised `AttributeError` where `tyc build` + CPython ran
        // (2026-09-30 review — the "transitive consumer" gap).
        match (self.source_root.clone(), path.parent()) {
            (Some(root), Some(importer_dir)) => {
                let (cross_fns, external_facts) = crate::merge_cross_module_extensions_for_vm(
                    &module,
                    &root,
                    importer_dir,
                    &mut registry,
                );
                let _ = tyc_analyse::rewrite_builtin_extension_calls_with_facts(
                    &mut module,
                    &registry,
                    &external_facts,
                );
                if !cross_fns.is_empty() {
                    crate::inject_vm_cross_module_ext_imports(&mut module, &cross_fns, &root);
                }
            }
            _ => {
                let _ = tyc_analyse::rewrite_builtin_extension_calls(&mut module, &registry);
            }
        }
        // Inline `?` evaluation order, as for the entry module (lib.rs).
        tyc_syntax::preprocess::attach_method_lookups(&mut module);

        // Evaluate the module body in a fresh child scope of root; copy
        // every named binding into a Module namespace so attribute
        // lookups resolve to user functions / classes / constants.
        // Swap `current_source` to the sibling's source for the duration
        // so traceback frames raised inside it report the right file.
        let module_env = Env::new_module(&self.root);
        // CPython gives every module its own `__name__` / `__doc__` /
        // `__file__`. Without them a sibling module's `__name__` fell
        // through to the entry's `"__main__"`, so an imported module's
        // `if __name__ == "__main__":` block ran under `tyc run` but not
        // after `tyc build` — a drop-in violation, not just a missing name.
        module_env.set("__name__", Value::Str(Rc::new(name.to_owned())));
        module_env.set(
            "__file__",
            Value::Str(Rc::new(path.to_string_lossy().into_owned())),
        );
        let saved_source = self.current_source.clone();
        self.current_source = Some(Rc::new(SourceInfo::mapped(
            path.to_string_lossy().into_owned(),
            &prep.python_source,
            &source,
            &prep.line_map,
        )));
        // The docstring is a constant of the module itself.
        let doc = match module_docstring(&module) {
            Some(doc) => Value::Str(self.str_constant(&doc)),
            None => Value::None,
        };
        module_env.set("__doc__", doc);
        // Enter the loaded module's package so its own relative imports
        // resolve from where it lives, not from where the import chain
        // started. A package's `__init__.ty` *is* the package, so it keeps
        // every segment; a plain module drops its own trailing name.
        // Which file matched decides the module's own package: the
        // `__init__.ty` form *is* the package `name` refers to.
        let is_package_init = path.file_name().and_then(|f| f.to_str()) == Some("__init__.ty");
        let saved_package = std::mem::replace(
            &mut self.current_package,
            package_of_module(name, is_package_init),
        );
        let saved_module_name = std::mem::replace(&mut self.current_module_name, name.to_owned());
        let body_result = self.exec_block(&module.body, &module_env);
        self.current_module_name = saved_module_name;
        self.current_package = saved_package;
        self.current_source = saved_source;
        body_result?;
        // Correct any forward-declared `type` alias before the module's
        // attributes are snapshotted, so `from mod import AB` for a
        // `pub type AB = A | B` declared above `A`/`B` reads the real value
        // rather than the eager string fallback.
        self.resolve_type_aliases(&module.body, &module_env);

        use crate::value::Module;
        let mut members: HashMap<String, Value> = HashMap::new();
        for (k, v) in module_env.snapshot().into_iter() {
            members.insert(k, v);
        }

        // `pub *` in a package's `__init__.ty` aggregates every sibling
        // module's `pub` names (and direct sub-packages) into the package
        // namespace, so `from pkg import f` resolves under `tyc run` the same
        // way it does after `tyc build`.
        if path.file_name().and_then(|n| n.to_str()) == Some("__init__.ty")
            && !prep.pub_star_lines.is_empty()
        {
            if let Some(pkg_dir) = path.parent().map(|p| p.to_path_buf()) {
                let prefix = if name.is_empty() {
                    String::new()
                } else {
                    format!("{name}.")
                };
                let mut entries: Vec<std::path::PathBuf> = std::fs::read_dir(&pkg_dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path())
                    .collect();
                entries.sort();
                for p in entries {
                    // Sibling module `pkg/mod.ty`, or sub-package
                    // `pkg/sub/__init__.ty`.
                    let sub_name = if p.extension().and_then(|e| e.to_str()) == Some("ty") {
                        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                        if stem == "__init__" || stem.is_empty() {
                            continue;
                        }
                        stem.to_owned()
                    } else if p.is_dir() && p.join("__init__.ty").exists() {
                        p.file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_owned()
                    } else {
                        continue;
                    };
                    if sub_name.is_empty() {
                        continue;
                    }
                    // The sibling's public surface: its `pub` names (for a
                    // sub-package, whatever its own `__init__` exposes).
                    let pub_names = read_pub_names(&p);
                    let submod = self.import_module(&format!("{prefix}{sub_name}"))?;
                    if pub_names.is_empty() {
                        // A sub-package with `pub *` exposes everything it
                        // aggregated — re-export all its members.
                        if p.is_dir() {
                            if let Value::Module(m) = &submod {
                                for (k, v) in m.members.borrow().iter() {
                                    members.entry(k.clone()).or_insert_with(|| v.clone());
                                }
                            }
                        }
                        continue;
                    }
                    for pn in pub_names {
                        if let Ok(v) = self.get_attr(&submod, &pn) {
                            members.entry(pn).or_insert(v);
                        }
                    }
                }
            }
        }

        Ok(Some(Value::Module(Rc::new(Module {
            name: name.to_owned(),
            members: RefCell::new(members),
            env: Some(module_env),
        }))))
    }

    /// `Cls.__mro__` (the C3 linearisation, ending in `object`) or
    /// `Cls.__bases__`. A builtin exception a class derives from — recorded
    /// by name rather than as a base class — contributes its own place in
    /// the standard hierarchy (`AppError, ValueError, Exception,
    /// BaseException, object`), as does a builtin type's stand-in class
    /// (`type(ValueError())`, `type(True)`).
    fn class_mro_or_bases(&self, class: &Rc<Class>, mro: bool) -> Value {
        let type_of = |name: &str| {
            self.builtin_globals
                .get(name)
                .cloned()
                .unwrap_or_else(|| crate::builtins::make_builtin_type(name))
        };
        let object = crate::builtins::make_builtin_type("object");
        let is_stand_in = matches!(
            crate::builtins::make_builtin_type(&class.name),
            Value::Class(c) if Rc::ptr_eq(&c, class)
        );
        if is_stand_in {
            let mut chain: Vec<Value> = vec![Value::Class(class.clone())];
            if let Some(names) = builtin_exc_mro(&class.name) {
                chain.extend(names[1..].iter().map(|n| type_of(n)));
            } else if class.name == "bool" {
                chain.push(type_of("int"));
            }
            if class.name != "object" {
                chain.push(object.clone());
            }
            return Value::Tuple(Rc::new(if mro {
                chain
            } else if class.name == "ExceptionGroup" {
                // `class ExceptionGroup(BaseExceptionGroup, Exception)`.
                vec![type_of("BaseExceptionGroup"), type_of("Exception")]
            } else {
                chain.get(1).cloned().into_iter().collect()
            }));
        }
        let to_value = |node: &MroNode| match node {
            MroNode::User(c) => Value::Class(c.clone()),
            MroNode::Builtin(n) => type_of(n),
        };
        if !mro {
            let mut bases: Vec<Value> = Vec::new();
            let mut seen: Vec<MroNode> = Vec::new();
            for node in header_mro_bases(class) {
                if !seen.contains(&node) {
                    bases.push(to_value(&node));
                    seen.push(node);
                }
            }
            if bases.is_empty() {
                bases.push(object);
            }
            return Value::Tuple(Rc::new(bases));
        }
        let mut out: Vec<Value> = match c3_linearise(class) {
            // An explicit `object` base is placed last, with the implicit one.
            Some(lin) => lin
                .iter()
                .filter(|n| !matches!(n, MroNode::Builtin(b) if b == "object"))
                .map(to_value)
                .collect(),
            // An inconsistent hierarchy CPython would have rejected at
            // class creation: list the user MRO then the builtin chains.
            None => {
                let mut out: Vec<Value> = Vec::new();
                let mut builtin: Vec<String> = Vec::new();
                for c in class_mro(class).filter(|c| !crate::value::is_builtin_object(c)) {
                    out.push(Value::Class(c.clone()));
                    for node in header_mro_bases(c) {
                        if let MroNode::Builtin(n) = node {
                            for link in builtin_exc_mro(&n).unwrap_or_default() {
                                if !builtin.iter().any(|b| b == link) {
                                    builtin.push(link.to_owned());
                                }
                            }
                        }
                    }
                }
                out.extend(builtin.iter().map(|n| type_of(n)));
                out
            }
        };
        out.push(object);
        Value::Tuple(Rc::new(out))
    }

    /// Build a native `enum` module exposing `Enum` (and the common
    /// variants) as base classes. Each carries a sentinel class attr
    /// (`__typhon_enum_base__`) so `build_class` can recognise a subclass
    /// and convert its simple class-level assignments (`RED = 1`) into
    /// singleton member instances with `.name` / `.value`.
    fn make_enum_module(&mut self) -> Value {
        use crate::value::Module;
        let mut members: HashMap<String, Value> = HashMap::new();
        for base_name in ["Enum", "IntEnum", "StrEnum", "Flag", "IntFlag"] {
            let mut class_attrs: HashMap<String, Value> = HashMap::new();
            class_attrs.insert("__typhon_enum_base__".to_owned(), Value::Bool(true));
            let cls = Rc::new(Class {
                name: base_name.to_owned(),
                qualname: Rc::new(base_name.to_owned()),
                methods: RefCell::new(HashMap::new()),
                fields: vec![],
                class_attrs: RefCell::new(class_attrs),
                bases: vec![],
                mro: vec![],
                properties: RefCell::new(std::collections::HashSet::new()),
                classmethods: RefCell::new(std::collections::HashSet::new()),
                is_exception: false,
                is_protocol: false,
            });
            members.insert(base_name.to_owned(), Value::Class(cls));
        }
        // `enum.auto()` — returns a sentinel that `materialise_enum_members`
        // replaces with a sequential integer (1, 2, 3, …) in member order,
        // matching CPython's `auto()`.
        let auto = NativeFn::new("enum.auto", |_i, _args| {
            Ok(Value::Tuple(Rc::new(vec![Value::Str(Rc::new(
                "__typhon_enum_auto__".to_owned(),
            ))])))
        });
        members.insert("auto".to_owned(), Value::Native(Rc::new(auto)));
        // `EnumType` (alias `EnumMeta`): what `type(Color)` is.
        let mut meta_attrs: HashMap<String, Value> = HashMap::new();
        meta_attrs.insert(
            "__typhon_builtin_bases__".to_owned(),
            Value::Tuple(Rc::new(vec![Value::Str(Rc::new("type".to_owned()))])),
        );
        meta_attrs.insert(
            "__typhon_shim_module__".to_owned(),
            Value::Str(Rc::new("enum".to_owned())),
        );
        let meta = Value::Class(Rc::new(Class {
            name: "EnumType".to_owned(),
            qualname: Rc::new("EnumType".to_owned()),
            methods: RefCell::new(HashMap::new()),
            fields: vec![],
            class_attrs: RefCell::new(meta_attrs),
            bases: vec![],
            mro: vec![],
            properties: RefCell::new(std::collections::HashSet::new()),
            classmethods: RefCell::new(std::collections::HashSet::new()),
            is_exception: false,
            is_protocol: false,
        }));
        members.insert("EnumType".to_owned(), meta.clone());
        members.insert("EnumMeta".to_owned(), meta);
        Value::Module(Rc::new(Module {
            name: "enum".to_owned(),
            members: RefCell::new(members),
            env: None,
        }))
    }

    /// True when `v` is the `enum.auto()` sentinel.
    fn is_enum_auto(v: &Value) -> bool {
        matches!(v, Value::Tuple(t) if t.len() == 1
            && matches!(&t[0], Value::Str(s) if s.as_str() == "__typhon_enum_auto__"))
    }

    /// True when `class` (or any base) is the native `enum.Enum` marker
    /// base class.
    fn is_enum_class(class: &Rc<Class>) -> bool {
        if class
            .class_attrs
            .borrow()
            .contains_key("__typhon_enum_base__")
        {
            return true;
        }
        class.bases.iter().any(Self::is_enum_class)
    }

    /// True when `value` is an enum *member* instance (an `Instance` of an
    /// enum class carrying the synthesised `_name_` field).
    /// The materialised member list for an enum class, if any.
    pub(crate) fn enum_members(class: &Rc<Class>) -> Option<Vec<Value>> {
        match class.class_attrs.borrow().get("__typhon_enum_members__") {
            Some(Value::List(l)) => Some(l.borrow().clone()),
            _ => None,
        }
    }

    /// `Color(value)` — look an enum member up by its value (CPython
    /// semantics: returns the existing singleton, or raises `ValueError`).
    /// Passing an existing member of the same enum returns it unchanged.
    fn enum_lookup_by_value(
        &mut self,
        class: &Rc<Class>,
        args: Vec<Value>,
        kwargs: &[(String, Value)],
    ) -> Result<Value, Unwind> {
        if !kwargs.is_empty() || args.len() != 1 {
            return Err(type_error(format!(
                "{}() takes exactly 1 argument ({} given)",
                class.name,
                args.len()
            )));
        }
        let needle = &args[0];
        // An existing member of this enum is returned as-is.
        if let Value::Instance(i) = needle {
            if Rc::ptr_eq(&i.class, class) {
                return Ok(needle.clone());
            }
        }
        // A declared value is found before a flag's missing-value
        // normalisation (`class N(Flag): B = -3` makes `N(-3)` be `N.B`).
        if let Some(members) = Self::enum_members(class) {
            for m in &members {
                if let Value::Instance(i) = m {
                    if let Some(v) = i.fields.borrow().get("_value_") {
                        if v.py_eq(needle) {
                            return Ok(m.clone());
                        }
                    }
                }
            }
        }
        if crate::value::is_flag_class(class) {
            if let Some(found) = self.flag_lookup_by_value(class, needle) {
                return found;
            }
        }
        Err(value_error(format!(
            "{} is not a valid {}",
            needle.py_repr(),
            class.name
        )))
    }

    /// `Color["RED"]` — look an enum member up by name (raises `KeyError`).
    fn enum_lookup_by_name(&self, class: &Rc<Class>, name: &str) -> Result<Value, Unwind> {
        if let Some(members) = Self::enum_members(class) {
            for m in &members {
                if let Value::Instance(i) = m {
                    if let Some(Value::Str(n)) = i.fields.borrow().get("_name_") {
                        if n.as_str() == name {
                            return Ok(m.clone());
                        }
                    }
                }
            }
        }
        // The KeyError carries the *name*, not its repr: `str(e)` renders
        // the repr itself, so pre-quoting produced `"'Z'"`.
        Err(crate::error::key_error_for(&Value::Str(Rc::new(
            name.to_owned(),
        ))))
    }

    /// Coerce a raw (JSON-shaped) value to a declared field type the way
    /// pydantic's `model_validate` does: a mapping for a model-typed field
    /// becomes that model, recursively, and a list of mappings becomes a
    /// list of them. Anything the annotation does not name a model for is
    /// passed through untouched — the VM does not otherwise validate.
    fn coerce_model_field(&mut self, annotation: &str, value: Value) -> Result<Value, Unwind> {
        let ann = strip_optional_annotation(annotation);
        // `list[Model]` / `Model[]`-shaped containers coerce element-wise.
        if let Some(inner) = ann
            .strip_prefix("list[")
            .or_else(|| ann.strip_prefix("List["))
            .and_then(|rest| rest.strip_suffix(']'))
        {
            if let Value::List(items) = &value {
                let raw = items.borrow().clone();
                let mut out = Vec::with_capacity(raw.len());
                for item in raw {
                    out.push(self.coerce_model_field(inner, item)?);
                }
                return Ok(Value::List(Rc::new(RefCell::new(out))));
            }
            return Ok(value);
        }
        let Value::Dict(_) = &value else {
            return Ok(value);
        };
        // The annotation has to name a model class in scope for this to be
        // a model field at all.
        let Some(Value::Class(target)) = self.root.get(ann) else {
            return Ok(value);
        };
        if target.fields.is_empty() && !crate::value::class_is_pydantic_model(&target) {
            return Ok(value);
        }
        let validate = self.get_attr(&Value::Class(target), "model_validate")?;
        self.call_value(validate, vec![value], &[])
    }

    /// The `Flag` member for a bit pattern: the declared member when one
    /// matches exactly, otherwise the composite pseudo-member CPython
    /// synthesises — `.name` is the set bits' names joined with `|`
    /// (`None` when no bit is set), and `repr` is `<Style.BOLD|UNDERLINE: 5>`.
    /// Pseudo-members are cached on the class, so `(A | B) is (A | B)` holds
    /// as it does in CPython.
    fn flag_member_for(class: &Rc<Class>, bits: BigInt) -> Value {
        let members = Self::enum_members(class).unwrap_or_default();
        for m in &members {
            if crate::value::flag_member_bits(m).as_ref() == Some(&bits) {
                return m.clone();
            }
        }
        let cache_key = format!("__typhon_flag_pseudo_{bits}__");
        if let Some(cached) = class.class_attrs.borrow().get(&cache_key) {
            return cached.clone();
        }
        // CPython 3.13's `Flag._missing_`: name the single-bit members the
        // value contains (definition order); if it also has bits outside
        // them, add every other member it contains (aliases like `RW`), and
        // finally any bits still unnamed as a number: `<P.A|C|AB|8: 15>`.
        let member_name = |m: &Value| match m {
            Value::Instance(i) => match i.fields.borrow().get("_name_") {
                Some(Value::Str(n)) => Some((**n).clone()),
                _ => None,
            },
            _ => None,
        };
        let singles = Self::flag_canonical_members(class);
        let singles_mask = Self::flag_mask(&singles);
        let mut names: Vec<String> = Vec::new();
        let mut combined = BigInt::zero();
        let mut taken: Vec<BigInt> = Vec::new();
        for m in &singles {
            let Some(mb) = crate::value::flag_member_bits(m) else {
                continue;
            };
            if &bits & &mb == mb {
                names.extend(member_name(m));
                combined |= &mb;
                taken.push(mb);
            }
        }
        if !(&bits & !&singles_mask).is_zero() {
            for m in &members {
                let Some(mb) = crate::value::flag_member_bits(m) else {
                    continue;
                };
                if !mb.is_zero() && &bits & &mb == mb && !taken.contains(&mb) {
                    names.extend(member_name(m));
                    combined |= &mb;
                    taken.push(mb);
                }
            }
        }
        let unknown = &bits ^ &combined;
        if combined.is_zero() {
            names.clear();
        } else if !unknown.is_zero() {
            names.push(unknown.to_string());
        }
        let name = if names.is_empty() {
            Value::None
        } else {
            Value::Str(Rc::new(names.join("|")))
        };
        let value = Value::Int(crate::value::VmInt::from_bigint(bits));
        let mut fields: crate::value::FieldMap = crate::value::FieldMap::new();
        fields.insert("name".to_owned(), name.clone());
        fields.insert("_name_".to_owned(), name);
        fields.insert("value".to_owned(), value.clone());
        fields.insert("_value_".to_owned(), value);
        let member = Value::Instance(Rc::new(Instance {
            class: class.clone(),
            fields: RefCell::new(fields),
            chain: RefCell::new(None),
        }));
        class
            .class_attrs
            .borrow_mut()
            .insert(cache_key, member.clone());
        member
    }

    /// Every bit some member of a `Flag` class sets (CPython's
    /// `_flag_mask_`).
    fn flag_mask(members: &[Value]) -> BigInt {
        members
            .iter()
            .filter_map(crate::value::flag_member_bits)
            .filter(|b| b.is_positive())
            .fold(BigInt::zero(), |acc, b| acc | b)
    }

    /// The canonical (single-bit) members of a `Flag` class, in definition
    /// order — what iterating the class or one of its values yields. CPython
    /// 3.11+ treats zero-valued and multi-bit members as aliases, absent from
    /// iteration and from `len()`.
    fn flag_canonical_members(class: &Rc<Class>) -> Vec<Value> {
        Self::enum_members(class)
            .unwrap_or_default()
            .into_iter()
            .filter(|m| {
                crate::value::flag_member_bits(m)
                    .is_some_and(|b| b.is_positive() && b.magnitude().count_ones() == 1)
            })
            .collect()
    }

    /// The canonical members whose bits a `Flag` value contains —
    /// `list(Perm.R | Perm.W)` is `[Perm.R, Perm.W]`. As in CPython 3.13,
    /// members declared in bit order are yielded bit by bit (lowest first),
    /// with `None` for a declared bit no single-bit member names
    /// (`class N(Flag): A = 3`); otherwise in definition order.
    pub(crate) fn flag_decompose(v: &Value) -> Option<Vec<Value>> {
        let bits = crate::value::flag_member_bits(v)?;
        let Value::Instance(inst) = v else {
            return None;
        };
        let canonical = Self::flag_canonical_members(&inst.class);
        let canonical_bits: Vec<BigInt> = canonical
            .iter()
            .filter_map(crate::value::flag_member_bits)
            .collect();
        if !canonical_bits.windows(2).all(|w| w[0] < w[1]) {
            return Some(
                canonical
                    .into_iter()
                    .zip(canonical_bits)
                    .filter(|(_, b)| &bits & b == *b)
                    .map(|(m, _)| m)
                    .collect(),
            );
        }
        let mut rest = bits & Self::flag_mask(&Self::enum_members(&inst.class).unwrap_or_default());
        let mut out = Vec::new();
        while !rest.is_zero() {
            let bit = &rest & -&rest;
            rest ^= &bit;
            out.push(
                canonical_bits
                    .iter()
                    .position(|b| *b == bit)
                    .map_or(Value::None, |i| canonical[i].clone()),
            );
        }
        Some(out)
    }

    /// `Perm(6)` on a `Flag` / `IntFlag` class: the member or composite
    /// pseudo-member for those bits. A `Flag` (boundary `STRICT`) rejects
    /// bits no member declares with CPython's message; an `IntFlag`
    /// (boundary `KEEP`) keeps them, and reads a negative value as the
    /// complement within its members' bits.
    fn flag_lookup_by_value(
        &self,
        class: &Rc<Class>,
        needle: &Value,
    ) -> Option<Result<Value, Unwind>> {
        let bits = match needle {
            Value::Int(i) => i.to_bigint(),
            Value::Bool(b) => BigInt::from(i64::from(*b)),
            _ => return None,
        };
        Some(
            Self::flag_normalise(class, bits)
                .map(|bits| Self::flag_member_for(class, bits))
                .map_err(value_error),
        )
    }

    /// CPython's `Flag._missing_` value check: a negative value counts
    /// down from the flag's all-bits mask, and a value outside the
    /// declared bits is an error for a `Flag` (`STRICT`) and kept by an
    /// `IntFlag` (`KEEP`). `Err` is the `ValueError` message.
    fn flag_normalise(class: &Rc<Class>, bits: BigInt) -> Result<BigInt, String> {
        let mask = Self::flag_mask(&Self::enum_members(class).unwrap_or_default());
        let bit_length = |n: &BigInt| n.magnitude().bits();
        let one = BigInt::from(1);
        let all_bits: BigInt = (&one << bit_length(&mask)) - 1;
        let mut value = bits;
        let in_range = !&all_bits <= value && value <= all_bits;
        if !in_range || !(&value & (&all_bits ^ &mask)).is_zero() {
            if !crate::value::is_int_flag_class(class) {
                let max_bits = bit_length(&value).max(bit_length(&mask));
                let width = max_bits as usize;
                let enum_bin = |n: &BigInt| {
                    let digits: BigInt = n & ((&one << max_bits) - 1);
                    let sign = if n.is_negative() { 1 } else { 0 };
                    format!("0b{sign} {:0>width$}", digits.to_str_radix(2))
                };
                return Err(format!(
                    "<flag '{}'> invalid value {}\n    given {}\n  allowed {}",
                    class.name,
                    value,
                    enum_bin(&value),
                    enum_bin(&mask)
                ));
            }
            if value.is_negative() {
                let span: BigInt = &all_bits + 1;
                let own: BigInt = &one << bit_length(&value);
                value += span.max(own);
            }
        }
        if value.is_negative() {
            value += all_bits + 1;
        }
        Ok(value)
    }

    /// Whether `class` derives from the VM's enum base class `base`
    /// (`"StrEnum"`, `"IntEnum"`, …).
    fn enum_base_named(class: &Rc<Class>, base: &str) -> bool {
        (class
            .class_attrs
            .borrow()
            .contains_key("__typhon_enum_base__")
            && class.name == base)
            || class.bases.iter().any(|b| Self::enum_base_named(b, base))
    }

    /// Whether `class` is a `Flag` or `IntFlag` subclass — the two whose
    /// `auto()` members are numbered by bit rather than by increment.
    fn is_flag_class(class: &Rc<Class>) -> bool {
        crate::value::is_flag_class(class)
    }

    pub(crate) fn is_enum_member(value: &Value) -> bool {
        if let Value::Instance(i) = value {
            return Self::is_enum_class(&i.class) && i.fields.borrow().contains_key("_name_");
        }
        false
    }

    /// Replace an enum subclass's plain value attributes with member
    /// instances. The source order is taken from the class body so
    /// iteration matches CPython.
    fn materialise_enum_members(&mut self, class: &Rc<Class>, c: &ast::StmtClassDef) {
        // `Flag` and `IntFlag` number their `auto()` members by bit. Read
        // before the `class_attrs` borrow below, which this walk shares.
        let is_flag = Self::is_flag_class(class);
        // `StrEnum`'s `auto()` is the member name lower-cased.
        let is_str_enum = Self::enum_base_named(class, "StrEnum");
        // Collect member names in source order (each `NAME = value`
        // assignment in the class body, excluding dunders).
        let mut order: Vec<String> = Vec::new();
        for stmt in &c.body {
            if let Stmt::Assign(a) = stmt {
                for t in &a.targets {
                    if let Expr::Name(n) = t {
                        let name = n.id.as_str();
                        if !name.starts_with("__") {
                            order.push(name.to_owned());
                        }
                    }
                }
            }
        }
        let mut member_list: Vec<Value> = Vec::with_capacity(order.len());
        {
            let mut attrs = class.class_attrs.borrow_mut();
            // Every member name in definition order, aliases included, for
            // `__members__`.
            attrs.insert(
                "__typhon_enum_names__".to_owned(),
                Value::Tuple(Rc::new(
                    order
                        .iter()
                        .map(|n| Value::Str(Rc::new(n.clone())))
                        .collect(),
                )),
            );
            // Tracks the last assigned integer value so a bare `auto()`
            // continues from it (CPython: `A = 10; B = auto()` ⇒ `B == 11`).
            // Starts at 0 so a leading `auto()` yields 1.
            let mut last_value: i64 = 0;
            // The largest value any earlier member declared (CPython's
            // `max(last_values)` in `Flag._generate_next_value_`).
            let mut flag_high: Option<BigInt> = None;
            for name in &order {
                let Some(raw) = attrs.get(name).cloned() else {
                    continue;
                };
                // Already a member (e.g. inherited) — skip.
                if matches!(&raw, Value::Instance(i) if Rc::ptr_eq(&i.class, class)) {
                    continue;
                }
                // `enum.auto()` → previous value + 1; an explicit integer
                // value advances the counter so following `auto()`s continue
                // from it. In a `Flag` / `IntFlag` each `auto()` is instead
                // the next *bit* — `A, B, C = 1, 2, 4` — because members
                // combine bitwise.
                let raw = if Self::is_enum_auto(&raw) && is_str_enum {
                    Value::Str(Rc::new(name.to_lowercase()))
                } else if Self::is_enum_auto(&raw) {
                    // A flag's `auto()` is the bit above the largest earlier
                    // value's high bit (`AB = 3; D = auto()` ⇒ `D == 4`); a
                    // negative value counts by its magnitude's bit length
                    // (`A = -1; B = auto()` ⇒ `B == 2`).
                    if is_flag {
                        let bit = match &flag_high {
                            None => BigInt::from(1),
                            Some(v) => BigInt::from(1) << v.magnitude().bits(),
                        };
                        Value::Int(VmInt::from_bigint(bit))
                    } else {
                        last_value += 1;
                        Value::Int(VmInt::from(last_value))
                    }
                } else {
                    if let Value::Int(i) = &raw {
                        if let Some(v) = i.to_i64() {
                            last_value = v;
                        }
                    }
                    raw
                };
                // `A = True` is the integer 1 to `auto()`.
                let as_int = match &raw {
                    Value::Int(i) => Some(i.to_bigint()),
                    Value::Bool(b) => Some(BigInt::from(i64::from(*b))),
                    _ => None,
                };
                if let Some(v) = as_int {
                    flag_high = Some(match flag_high.take() {
                        Some(h) => h.max(v),
                        None => v,
                    });
                }
                // A second name for an existing value is an *alias* of that
                // member: the same object, not a new member, and absent
                // from iteration (`Color.CRIMSON is Color.RED`).
                if let Some(existing) = member_list.iter().find(|m| match m {
                    Value::Instance(i) => i
                        .fields
                        .borrow()
                        .get("_value_")
                        .is_some_and(|v| v.py_eq(&raw)),
                    _ => false,
                }) {
                    attrs.insert(name.clone(), existing.clone());
                    continue;
                }
                let mut fields: crate::value::FieldMap = crate::value::FieldMap::new();
                // The member's name is the interned identifier, one object.
                let interned = Value::Str(self.intern_str(name));
                fields.insert("name".to_owned(), interned.clone());
                fields.insert("_name_".to_owned(), interned);
                fields.insert("value".to_owned(), raw.clone());
                fields.insert("_value_".to_owned(), raw.clone());
                let member = Value::Instance(Rc::new(Instance {
                    class: class.clone(),
                    fields: RefCell::new(fields),
                    chain: RefCell::new(None),
                }));
                attrs.insert(name.clone(), member.clone());
                member_list.push(member);
            }
            attrs.insert(
                "__typhon_enum_members__".to_owned(),
                Value::List(Rc::new(RefCell::new(member_list))),
            );
        }
    }

    /// Fields of `class` including everything it inherited. `build_class`
    /// already accumulates ancestor fields onto each class, so this is
    /// normally the class's own (merged) field list — but we recurse
    /// defensively for any base built without merging.
    fn collect_mro_fields(class: &Rc<Class>) -> Vec<ClassField> {
        if !class.fields.is_empty() {
            return class.fields.clone();
        }
        let mut out = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for base in &class.bases {
            for f in Self::collect_mro_fields(base) {
                if seen.insert(f.name.clone()) {
                    out.push(f);
                }
            }
        }
        out
    }

    // ── Expression evaluation ──────────────────────────────────────────────

    /// A string literal's object: one per text, as CPython's compiler
    /// shares equal constants. Name-like ones are interned as well.
    pub fn str_constant(&mut self, text: &str) -> Rc<String> {
        if text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return self.intern_str(text);
        }
        let lookup = |pool: &mut HashMap<String, Rc<String>>| {
            if let Some(rc) = pool.get(text) {
                return rc.clone();
            }
            let rc = Rc::new(text.to_owned());
            pool.insert(text.to_owned(), rc.clone());
            rc
        };
        match &self.current_source {
            Some(src) => lookup(&mut src.constants.borrow_mut()),
            None => lookup(&mut self.str_constants),
        }
    }

    /// A function's `__qualname__`: an assigned one is that object, else the
    /// lexical one is a constant of the module the function was defined in.
    fn function_qualname(&mut self, f: &crate::value::Function) -> Rc<String> {
        if let Some(Value::Str(q)) = f.attrs.borrow().get("__qualname__") {
            return q.clone();
        }
        let outer = std::mem::replace(&mut self.current_source, f.source.clone());
        let q = self.str_constant(&f.qualname);
        self.current_source = outer;
        q
    }

    /// `sys.intern(s)`: the interned object equal to `s`, else `s` itself,
    /// which becomes the interned one.
    pub fn intern_rc(&mut self, s: &Rc<String>) -> Rc<String> {
        if let Some(rc) = self.interned.get(s.as_str()) {
            return rc.clone();
        }
        if let Some(rc) = self
            .dyn_interned
            .get(s.as_str())
            .and_then(std::rc::Weak::upgrade)
        {
            return rc;
        }
        self.pool_weak(s);
        s.clone()
    }

    /// The one shared object for `text`, as CPython's string constants and
    /// `sys.intern` give.
    pub fn intern_str(&mut self, text: &str) -> Rc<String> {
        if let Some(rc) = self.interned.get(text) {
            return rc.clone();
        }
        // A string `sys.intern` (or a keyword name) already pooled weakly is
        // the same object; it is pinned now that a constant refers to it.
        let rc = self
            .dyn_interned
            .remove(text)
            .and_then(|w| w.upgrade())
            .unwrap_or_else(|| Rc::new(text.to_owned()));
        self.interned.insert(text.to_owned(), rc.clone());
        rc
    }

    /// The interned object for a runtime name (a `**kwargs` key): shared
    /// with any constant or earlier use, but held weakly so data-derived
    /// keys don't pile up for the whole run.
    pub fn intern_weak(&mut self, text: &str) -> Rc<String> {
        if let Some(rc) = self.interned.get(text) {
            return rc.clone();
        }
        if let Some(rc) = self.dyn_interned.get(text).and_then(std::rc::Weak::upgrade) {
            return rc;
        }
        let rc = Rc::new(text.to_owned());
        self.pool_weak(&rc);
        rc
    }

    fn pool_weak(&mut self, s: &Rc<String>) {
        // Drop the entries nothing holds any more before the table grows.
        if self.dyn_interned.len() >= 1024 && self.dyn_interned.len().is_power_of_two() {
            self.dyn_interned.retain(|_, w| w.strong_count() > 0);
        }
        self.dyn_interned.insert((**s).clone(), Rc::downgrade(s));
    }

    pub fn eval_expr(&mut self, expr: &Expr, env: &EnvRef) -> Result<Value, Unwind> {
        match expr {
            Expr::NumberLiteral(n) => Ok(number_to_value(&n.value)),
            Expr::StringLiteral(s) => Ok(Value::Str(self.str_constant(s.value.to_str()))),
            Expr::BytesLiteral(b) => {
                let mut buf = Vec::new();
                for part in b.value.iter() {
                    buf.extend_from_slice(&part.value);
                }
                Ok(Value::Bytes(Rc::new(buf)))
            }
            Expr::BooleanLiteral(b) => Ok(Value::Bool(b.value)),
            Expr::NoneLiteral(_) => Ok(Value::None),
            Expr::EllipsisLiteral(_) => Ok(crate::value::ellipsis_value()),
            Expr::FString(f) => self.eval_fstring(f, env),
            Expr::Name(n) => env.get_name_node(n).ok_or_else(|| {
                let name = n.id.as_str();
                if env.reads_deleted_local(name) {
                    Unwind::Exception(VmException::new(
                        "UnboundLocalError",
                        format!(
                            "cannot access local variable '{name}' where it is not \
                             associated with a value"
                        ),
                    ))
                } else {
                    name_error(format!("name '{name}' is not defined"))
                }
            }),
            Expr::BinOp(b) => {
                // CPython folds `"he" + "llo"` and `"ab" * 3` into one
                // constant of the module, so the result is that constant.
                if matches!(b.op, Operator::Add | Operator::Mult) && literal_only(expr) {
                    if let Some(text) = folded_str(expr) {
                        return Ok(Value::Str(self.str_constant(&text)));
                    }
                }
                let left = self.eval_expr(&b.left, env)?;
                let right = self.eval_expr(&b.right, env)?;
                self.binop(&left, b.op, &right)
            }
            Expr::UnaryOp(u) => {
                let operand = self.eval_expr(&u.operand, env)?;
                self.unop(u.op, &operand)
            }
            Expr::BoolOp(b) => {
                let mut last = Value::None;
                for (i, v) in b.values.iter().enumerate() {
                    let val = self.eval_expr(v, env)?;
                    match b.op {
                        BoolOp::And => {
                            if !self.is_truthy(&val)? {
                                return Ok(val);
                            }
                            last = val;
                        }
                        BoolOp::Or => {
                            if self.is_truthy(&val)? {
                                return Ok(val);
                            }
                            last = val;
                        }
                    }
                    if i == b.values.len() - 1 {
                        return Ok(last);
                    }
                }
                Ok(last)
            }
            Expr::Compare(c) => self.eval_compare(c, env),
            Expr::Call(c) => self.eval_call(c, env),
            Expr::Attribute(a) => {
                if let Some(sup) = Self::as_super_call(&a.value) {
                    return self.eval_super_attr(sup, a.attr.as_str(), env);
                }
                let receiver = self.eval_expr(&a.value, env)?;
                self.get_attr(&receiver, a.attr.as_str())
            }
            Expr::Subscript(s) => {
                let target = self.eval_expr(&s.value, env)?;
                let slice = self.eval_subscript_index(&s.slice, env)?;
                self.subscript(&target, &slice)
            }
            Expr::List(l) => {
                let mut items = Vec::with_capacity(l.elts.len());
                for e in &l.elts {
                    self.eval_unpackable(e, env, &mut items)?;
                }
                Ok(Value::List(Rc::new(RefCell::new(items))))
            }
            Expr::Tuple(t) => {
                let mut items = Vec::with_capacity(t.elts.len());
                for e in &t.elts {
                    self.eval_unpackable(e, env, &mut items)?;
                }
                Ok(Value::Tuple(Rc::new(items)))
            }
            Expr::Set(s) => {
                // CPython compiles a literal of three or more constants to
                // `BUILD_SET 0; LOAD_CONST frozenset(...); SET_UPDATE`, so its
                // table is a copy of that frozenset's; any other literal adds
                // its items (and `*splats`) one by one.
                let mut set = crate::pyset::PySet::new();
                if s.elts.len() > 2 && s.elts.iter().all(is_constant_expr) {
                    let mut constant = crate::pyset::PySet::new();
                    for e in &s.elts {
                        let v = self.eval_expr(e, env)?;
                        constant.insert(self.hash_key(&v)?);
                    }
                    set.merge(&constant);
                    return Ok(Value::Set(Rc::new(crate::value::FrozenCell::new(set))));
                }
                for e in &s.elts {
                    // `{*xs, 9}` — splat an iterable's elements into the set.
                    if let Expr::Starred(st) = e {
                        let it = self.eval_expr(&st.value, env)?;
                        self.set_update_from(&mut set, it)?;
                    } else {
                        let v = self.eval_expr(e, env)?;
                        let k = self.hash_key(&v)?;
                        let k = self.settle_key_in_set(&set, k)?;
                        set.insert(k);
                    }
                }
                Ok(Value::Set(Rc::new(crate::value::FrozenCell::new(set))))
            }
            Expr::Dict(d) => {
                let mut map: DictMap = DictMap::new();
                for item in &d.items {
                    match (&item.key, &item.value) {
                        (Some(k), v) => {
                            let key_value = self.eval_expr(k, env)?;
                            let key = self.hash_key(&key_value)?;
                            let key = self.settle_key_in_map(&map, key)?;
                            map.insert(key, self.eval_expr(v, env)?);
                        }
                        (None, v) => {
                            // {**other}
                            let other = self.eval_expr(v, env)?;
                            let Some(pairs) = self.mapping_pairs(&other)? else {
                                return Err(type_error("** unpack expected a mapping"));
                            };
                            for (k, v) in pairs {
                                map.insert(k, v);
                            }
                        }
                    }
                }
                Ok(Value::Dict(Rc::new(crate::value::FrozenCell::new(map))))
            }
            Expr::If(t) => {
                let cond = self.eval_expr(&t.test, env)?;
                if self.is_truthy(&cond)? {
                    self.eval_expr(&t.body, env)
                } else {
                    self.eval_expr(&t.orelse, env)
                }
            }
            Expr::Named(n) => {
                let v = self.eval_expr(&n.value, env)?;
                if let Expr::Name(name) = n.target.as_ref() {
                    env.assign_or_create(name.id.as_str(), v.clone());
                }
                Ok(v)
            }
            Expr::Starred(_) => Err(type_error("can't use starred expression here")),
            Expr::Slice(_) => Err(type_error("slice expression outside subscript")),
            Expr::Lambda(l) => {
                let params = l.parameters.clone().unwrap_or_else(|| {
                    Box::new(Parameters {
                        range: l.range,
                        node_index: Default::default(),
                        posonlyargs: vec![],
                        args: vec![],
                        vararg: None,
                        kwonlyargs: vec![],
                        kwarg: None,
                    })
                });
                let body_stmt = Stmt::Return(ast::StmtReturn {
                    node_index: Default::default(),
                    range: l.range,
                    value: Some(l.body.clone()),
                });
                let body = Rc::new(vec![body_stmt]);
                let slot_info = Rc::new(crate::slots::SlotInfo::analyze(&params, &body));
                let generator = generator_kind(false, &body);
                // Default values are evaluated once, at the point the lambda
                // is created — the `lambda i=i: i` loop-capture idiom depends
                // on exactly that.
                let mut defaults = Vec::new();
                for p in params.iter_non_variadic_params() {
                    let v = match p.default() {
                        Some(d) => Some(self.eval_expr(d, env)?),
                        None => None,
                    };
                    defaults.push(v);
                }
                let func = Function {
                    name: "<lambda>".into(),
                    qualname: Rc::from(env.qualname_for("<lambda>")),
                    params,
                    body,
                    defaults,
                    closure: env.clone(),
                    is_async: false,
                    is_static: false,
                    is_classmethod: false,
                    source: self.current_source.clone(),
                    slot_info,
                    generator,
                    attrs: RefCell::new(HashMap::new()),
                    c_builtin: std::cell::Cell::new(false),
                };
                Ok(Value::Function(Rc::new(func)))
            }
            Expr::ListComp(c) => self.eval_listcomp(c, env),
            Expr::SetComp(c) => self.eval_setcomp(c, env),
            Expr::DictComp(c) => self.eval_dictcomp(c, env),
            Expr::Generator(g) => {
                // Lazy, like CPython: only the outermost iterable is evaluated
                // (and `iter()`ed) now; every element, filter and inner
                // iterable runs as the expression is consumed, so `next()`
                // and short-circuiting consumers (`any` / `all`) observe the
                // same side effects in the same order.
                let Some(first) = g.generators.first() else {
                    return Err(type_error("generator expression without a for clause"));
                };
                let iterable = self.eval_expr(&first.iter, env)?;
                let it = self.make_iter(iterable)?;
                // A starred element (PEP 798) gets one extra slot for the
                // iterator it spreads; see `genexp_next`.
                let slots = g.generators.len() + usize::from(g.elt.is_starred_expr());
                let mut iters: Vec<Option<Value>> = (0..slots).map(|_| None).collect();
                iters[0] = Some(it);
                // A generator expression is its own scope (list, set and
                // dict comprehensions are inlined since 3.12), so a lambda
                // in it is `f.<locals>.<genexpr>.<lambda>`.
                let genexpr_env = Env::new_child(env);
                genexpr_env.set_qual_scope(Rc::from(env.qualname_for("<genexpr>")), false);
                let state = GenExprState {
                    node: Rc::new(g.clone()),
                    env: genexpr_env,
                    iters,
                    finished: false,
                    running: false,
                };
                Ok(Value::Iter(Rc::new(RefCell::new(IterState::GenExpr(
                    Rc::new(RefCell::new(state)),
                )))))
            }
            Expr::Await(a) => {
                let v = self.eval_expr(&a.value, env)?;
                self.await_value(v)
            }
            Expr::Yield(y) => {
                // Lazy generator body: suspend here, unwinding out of the
                // enclosing statement. The statement is re-executed from its
                // start when the generator resumes; `body_lazy_ok` guarantees
                // nothing effectful runs before this node is reached again, so
                // the re-evaluation is unobservable, and this node then hands
                // back the `send()` value (or raises the `throw()` exception)
                // instead of suspending.
                if matches!(self.gen_stack.last(), Some(GenFrame::Lazy(_))) {
                    return match self.pop_resume_frame() {
                        None => {
                            let v = match &y.value {
                                Some(e) => self.eval_expr(e, env)?,
                                None => Value::None,
                            };
                            self.record_suspend(ResumeFrame::YieldPoint);
                            Err(Unwind::Yield(v))
                        }
                        Some(ResumeFrame::YieldPoint) => {
                            let (throw, sent) = self.take_resume_payload();
                            match throw {
                                Some(exc) => Err(Unwind::Exception(exc)),
                                None => Ok(sent.unwrap_or(Value::None)),
                            }
                        }
                        Some(other) => Err(resume_mismatch(&other)),
                    };
                }
                // Eager generator body: collect the value and carry on.
                let v = match &y.value {
                    Some(e) => self.eval_expr(e, env)?,
                    None => Value::None,
                };
                self.push_yield(v)?;
                // `send()` is unsupported in eager mode — a yield expression
                // evaluates to None (the common `yield x`-as-statement case).
                Ok(Value::None)
            }
            Expr::YieldFrom(y) => {
                let iterable = self.eval_expr(&y.value, env)?;
                let it = self.make_iter(iterable)?;
                while let Some(v) = self.iter_next(&it)? {
                    self.push_yield(v)?;
                }
                Ok(Value::None)
            }
            Expr::TString(_) => Err(not_implemented("template strings")),
            Expr::IpyEscapeCommand(_) => Err(not_implemented("IPython escape commands")),
        }
    }

    fn eval_unpackable(
        &mut self,
        e: &Expr,
        env: &EnvRef,
        out: &mut Vec<Value>,
    ) -> Result<(), Unwind> {
        if let Expr::Starred(s) = e {
            let v = self.eval_expr(&s.value, env)?;
            let iter = self.make_iter(v)?;
            self.drain_iter(&iter, out)?;
            Ok(())
        } else {
            out.push(self.eval_expr(e, env)?);
            Ok(())
        }
    }

    fn eval_subscript_index(&mut self, expr: &Expr, env: &EnvRef) -> Result<Value, Unwind> {
        // A multi-axis subscript (`p[1:2, 3]`, `p[..., 0]`) is a tuple whose
        // elements may themselves be slices, so each element resolves the
        // same way rather than through plain expression evaluation — which
        // rejects a slice outright.
        if let Expr::Tuple(t) = expr {
            let mut items = Vec::with_capacity(t.elts.len());
            for elt in &t.elts {
                items.push(self.eval_subscript_index(elt, env)?);
            }
            return Ok(Value::Tuple(Rc::new(items)));
        }
        if let Expr::Slice(s) = expr {
            let lower = match &s.lower {
                Some(e) => self.eval_expr(e, env)?,
                None => Value::None,
            };
            let upper = match &s.upper {
                Some(e) => self.eval_expr(e, env)?,
                None => Value::None,
            };
            let step = match &s.step {
                Some(e) => self.eval_expr(e, env)?,
                None => Value::None,
            };
            Ok(Value::Tuple(Rc::new(vec![
                Value::Str(Rc::new("__slice__".into())),
                lower,
                upper,
                step,
            ])))
        } else {
            self.eval_expr(expr, env)
        }
    }

    fn eval_fstring(&mut self, f: &ast::ExprFString, env: &EnvRef) -> Result<Value, Unwind> {
        // `f"{s}"` of a `str` is `s` itself, as CPython's `FORMAT_SIMPLE`
        // gives: remember the lone interpolated `str`, if that is all there is.
        let lone = match f.value.as_slice() {
            [FStringPart::FString(fs)] => matches!(
                &fs.elements[..],
                [InterpolatedStringElement::Interpolation(one)]
                    if one.debug_text.is_none()
                        && matches!(one.conversion, ast::ConversionFlag::None | ast::ConversionFlag::Str)
            ),
            _ => false,
        };
        let mut lone_str: Option<Rc<String>> = None;
        let mut out = String::new();
        for part in f.value.iter() {
            match part {
                FStringPart::Literal(lit) => out.push_str(&lit.value),
                FStringPart::FString(fs) => {
                    for elt in fs.elements.iter() {
                        match elt {
                            InterpolatedStringElement::Literal(lit) => out.push_str(&lit.value),
                            InterpolatedStringElement::Interpolation(interp) => {
                                let v = self.eval_expr(&interp.expression, env)?;
                                if let (true, Value::Str(sv)) = (lone, &v) {
                                    lone_str = Some(sv.clone());
                                }
                                // PEP 501 self-documenting `=` debug
                                // specifier: `f"{val=}"` emits the verbatim
                                // source text (the expression, `=`, and any
                                // surrounding whitespace, stored on
                                // `debug_text`) before the value. With no
                                // explicit conversion or format spec the
                                // value renders via `repr`, matching CPython.
                                let has_debug = interp.debug_text.is_some();
                                if let Some(dt) = &interp.debug_text {
                                    out.push_str(dt.as_str());
                                }
                                let s = match interp.conversion {
                                    ast::ConversionFlag::Repr => self.repr_of(&v)?,
                                    ast::ConversionFlag::Ascii => {
                                        crate::builtins::ascii_repr(&self.repr_of(&v)?)
                                    }
                                    ast::ConversionFlag::Str => self.str_of(&v)?,
                                    ast::ConversionFlag::None => {
                                        if has_debug && interp.format_spec.is_none() {
                                            self.repr_of(&v)?
                                        } else if interp.format_spec.is_some() {
                                            self.format_default(&v, "x")?
                                        } else {
                                            self.str_of(&v)?
                                        }
                                    }
                                };
                                // Format spec. A user instance defining
                                // `__format__(self, spec)` controls its own
                                // formatting (`f"{temp:F}"`); otherwise fall
                                // back to the builtin width/precision engine.
                                // An explicit conversion (`!r`/`!s`/`!a`) wins:
                                // CPython converts to the string `s` first and
                                // formats *that*, so `__format__` must not run.
                                let has_conversion =
                                    !matches!(interp.conversion, ast::ConversionFlag::None);
                                if let Some(spec) = &interp.format_spec {
                                    let spec_str = self.format_spec_text(spec, env)?;
                                    let user_formatted = if has_conversion {
                                        None
                                    } else {
                                        self.try_user_format(&v, &spec_str)?
                                    };
                                    if let Some(formatted) = user_formatted {
                                        out.push_str(&formatted);
                                    } else if has_conversion {
                                        // `f"{True!s:<8}"` formats the string
                                        // the conversion produced.
                                        let converted = Value::Str(Rc::new(s.clone()));
                                        out.push_str(&format_with_spec(&converted, &s, &spec_str)?);
                                    } else {
                                        out.push_str(&format_with_spec(&v, &s, &spec_str)?);
                                    }
                                } else {
                                    // No format spec. `f"{obj}"` (no
                                    // conversion, no debug `=`) calls
                                    // `obj.__format__("")` in CPython — try
                                    // that before falling back to `s` (str).
                                    let user_formatted = if has_conversion || has_debug {
                                        None
                                    } else {
                                        self.try_user_format(&v, "")?
                                    };
                                    match user_formatted {
                                        Some(formatted) => out.push_str(&formatted),
                                        None => out.push_str(&s),
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some(sv) = lone_str {
            if *sv == out {
                return Ok(Value::Str(sv));
            }
        }
        Ok(Value::Str(Rc::new(out)))
    }

    /// The `str()` text a format spec falls back on. An int under a non-empty
    /// spec is not converted to decimal through `str()` first, so its
    /// digit limit applies only where the spec produces decimal digits
    /// (`format(10**5000, "x")` is fine).
    pub fn format_default(&mut self, v: &Value, spec: &str) -> Result<String, Unwind> {
        match v {
            Value::Int(_) if !spec.is_empty() => Ok(v.py_str()),
            _ => self.str_of(v),
        }
    }

    /// If `v` is a user instance defining `__format__(self, spec)`, call it
    /// and return the formatted string; otherwise `Ok(None)` so the caller
    /// falls back to the builtin format engine. Backs `f"{x:spec}"` and
    /// `"{:spec}".format(x)` / `format(x, spec)` honouring a custom
    /// `__format__`.
    pub fn try_user_format(&mut self, v: &Value, spec: &str) -> Result<Option<String>, Unwind> {
        if let Value::Instance(inst) = v {
            if let Some(m) = self.find_method(&inst.class, "__format__") {
                let result = self.call_value(
                    Value::BoundMethod {
                        receiver: Box::new(v.clone()),
                        function: m,
                    },
                    vec![Value::Str(Rc::new(spec.to_owned()))],
                    &[],
                )?;
                // CPython raises `TypeError` if `__format__` returns a
                // non-`str`; don't silently coerce it.
                return Ok(Some(require_str_return(result, "__format__")?));
            }
            // `object.__format__` accepts only the empty spec: `f"{obj:>10}"`
            // on a class without `__format__` is a TypeError. Value-mixin enum
            // members (`IntEnum` / `StrEnum`) format as their value instead.
            if !spec.is_empty()
                && !Self::is_enum_member(v)
                && crate::value::enum_mixin_value(v).is_none()
            {
                return Err(type_error(format!(
                    "unsupported format string passed to {}.__format__",
                    inst.class.name
                )));
            }
        }
        Ok(None)
    }

    fn format_spec_text(
        &mut self,
        spec: &ast::InterpolatedStringFormatSpec,
        env: &EnvRef,
    ) -> Result<String, Unwind> {
        let mut out = String::new();
        for elt in spec.elements.iter() {
            match elt {
                InterpolatedStringElement::Literal(lit) => out.push_str(&lit.value),
                InterpolatedStringElement::Interpolation(interp) => {
                    let v = self.eval_expr(&interp.expression, env)?;
                    out.push_str(&v.py_str());
                }
            }
        }
        Ok(out)
    }

    fn eval_compare(&mut self, c: &ast::ExprCompare, env: &EnvRef) -> Result<Value, Unwind> {
        let mut left = self.eval_expr(&c.left, env)?;
        for (op, right_expr) in c.ops.iter().zip(c.comparators.iter()) {
            let right = self.eval_expr(right_expr, env)?;
            let r = self.cmp_op(*op, &left, &right)?;
            if !r {
                return Ok(Value::Bool(false));
            }
            left = right;
        }
        Ok(Value::Bool(true))
    }

    /// Invoke a single-argument rich-comparison dunder (`__eq__`, `__lt__`, …)
    /// on an instance operand, returning the boolean truthiness if one exists.
    fn cmp_dunder(&mut self, op: CmpOp, l: &Value, r: &Value) -> Result<Option<bool>, Unwind> {
        let (name, rname): (&str, &str) = match op {
            CmpOp::Eq => ("__eq__", "__eq__"),
            CmpOp::NotEq => ("__ne__", "__ne__"),
            CmpOp::Lt => ("__lt__", "__gt__"),
            CmpOp::LtE => ("__le__", "__ge__"),
            CmpOp::Gt => ("__gt__", "__lt__"),
            CmpOp::GtE => ("__ge__", "__le__"),
            _ => return Ok(None),
        };
        // A method returning `NotImplemented` declines: the reflected
        // method on the other operand is tried next, then the default.
        if let Value::Instance(i) = l {
            if let Some(m) = self.find_method(&i.class, name) {
                let res = self.call_value(
                    Value::BoundMethod {
                        receiver: Box::new(l.clone()),
                        function: m,
                    },
                    vec![r.clone()],
                    &[],
                )?;
                if !crate::value::is_not_implemented(&res) {
                    return Ok(Some(self.is_truthy(&res)?));
                }
            }
        }
        // Reflected comparison on the right instance operand.
        if let Value::Instance(i) = r {
            if let Some(m) = self.find_method(&i.class, rname) {
                let res = self.call_value(
                    Value::BoundMethod {
                        receiver: Box::new(r.clone()),
                        function: m,
                    },
                    vec![l.clone()],
                    &[],
                )?;
                if !crate::value::is_not_implemented(&res) {
                    return Ok(Some(self.is_truthy(&res)?));
                }
            }
        }
        // Both declined: `==` / `!=` fall back to identity, as CPython's
        // `object` comparison does; an ordering has no default.
        if matches!(l, Value::Instance(_)) || matches!(r, Value::Instance(_)) {
            let declined = |this: &mut Self, v: &Value, n: &str| match v {
                Value::Instance(i) => this.find_method(&i.class, n).is_some(),
                _ => false,
            };
            if declined(self, l, name) || declined(self, r, rname) {
                return match op {
                    CmpOp::Eq => Ok(Some(values_identical(l, r))),
                    CmpOp::NotEq => Ok(Some(!values_identical(l, r))),
                    _ => {
                        let sym = match op {
                            CmpOp::Lt => "<",
                            CmpOp::LtE => "<=",
                            CmpOp::Gt => ">",
                            _ => ">=",
                        };
                        Err(unorderable(l, sym, r))
                    }
                };
            }
        }
        Ok(None)
    }

    /// `a == b` honouring a user `__eq__` on instances (used by `list.index`,
    /// `list.count`, `list.remove`, and membership tests).
    pub fn values_equal(&mut self, a: &Value, b: &Value) -> Result<bool, Unwind> {
        self.cmp_op(CmpOp::Eq, a, b)
    }

    /// `==` once user `__eq__` dispatch on the operands themselves has been
    /// tried: lists, tuples and dict values compare element-wise with `==`
    /// (so an element's `__eq__` is honoured at every depth, as in
    /// CPython); everything else is the structural `py_eq`.
    pub fn eq_values(&mut self, l: &Value, r: &Value) -> Result<bool, Unwind> {
        match (l, r) {
            (Value::List(a), Value::List(b)) => {
                if Rc::ptr_eq(a, b) {
                    return Ok(true);
                }
                let n = a.borrow().len();
                if n != b.borrow().len() {
                    return Ok(false);
                }
                let Some(_guard) = crate::value::structural_depth_enter() else {
                    return Err(comparison_recursion());
                };
                for i in 0..n {
                    // Re-borrow per element: an element's `__eq__` may touch
                    // either list.
                    let pair = (a.borrow().get(i).cloned(), b.borrow().get(i).cloned());
                    let (Some(x), Some(y)) = pair else {
                        return Ok(false);
                    };
                    if !x.same_identity(&y) && !self.cmp_op(CmpOp::Eq, &x, &y)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            (Value::Tuple(a), Value::Tuple(b)) => {
                if Rc::ptr_eq(a, b) {
                    return Ok(true);
                }
                if a.len() != b.len() {
                    return Ok(false);
                }
                let Some(_guard) = crate::value::structural_depth_enter() else {
                    return Err(comparison_recursion());
                };
                for (x, y) in a.iter().zip(b.iter()) {
                    if !x.same_identity(y) && !self.cmp_op(CmpOp::Eq, x, y)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            (Value::Dict(a), Value::Dict(b)) => {
                if Rc::ptr_eq(a, b) {
                    return Ok(true);
                }
                if a.borrow().len() != b.borrow().len() {
                    return Ok(false);
                }
                let Some(_guard) = crate::value::structural_depth_enter() else {
                    return Err(comparison_recursion());
                };
                let pairs: Vec<(HashKey, Value)> = a
                    .borrow()
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                for (k, v) in pairs {
                    let Some(w) = b.borrow().get(&k).cloned() else {
                        return Ok(false);
                    };
                    if !v.same_identity(&w) && !self.cmp_op(CmpOp::Eq, &v, &w)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            _ => Ok(l.py_eq(r)),
        }
    }

    // ── Hashing (dict / set keys, `hash()`) ──────────────────────────────

    /// Hash key for `v`, running a user `__hash__` where the class defines
    /// one (`value::instance_hash_mode`); every other value keys
    /// structurally through `Value::to_hash_key`.
    /// The `(key, value)` pairs of a `**` operand: a dict, or an object
    /// with CPython's mapping protocol (`keys()` plus `__getitem__`, as on
    /// a `frozendict`). `None` when the value is not a mapping.
    pub fn mapping_pairs(&mut self, v: &Value) -> Result<Option<Vec<(HashKey, Value)>>, Unwind> {
        match v {
            Value::Dict(d) => Ok(Some(
                d.borrow()
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            )),
            Value::Instance(_) => {
                let keys = match self.get_attr(v, "keys") {
                    Ok(keys) => keys,
                    Err(Unwind::Exception(e)) if e.kind == "AttributeError" => return Ok(None),
                    Err(e) => return Err(e),
                };
                let keys = self.call_value(keys, vec![], &[])?;
                let it = self.make_iter(keys)?;
                let mut pairs = Vec::new();
                while let Some(k) = self.iter_next(&it)? {
                    let value = self.subscript(v, &k)?;
                    pairs.push((self.hash_key(&k)?, value));
                }
                Ok(Some(pairs))
            }
            _ => Ok(None),
        }
    }

    pub fn hash_key(&mut self, v: &Value) -> Result<HashKey, Unwind> {
        if let Value::Instance(inst) = v {
            if crate::value::enum_mixin_value(v).is_none() {
                if let crate::value::HashMode::User(f) =
                    crate::value::instance_hash_mode(&inst.class)
                {
                    let hash = self.call_user_hash(v, &f)?;
                    return Ok(HashKey::UserHashed {
                        hash,
                        instance: inst.clone(),
                    });
                }
            }
        }
        v.to_hash_key()
    }

    fn call_user_hash(&mut self, v: &Value, f: &Rc<Function>) -> Result<i64, Unwind> {
        let r = self.call_value(
            Value::BoundMethod {
                receiver: Box::new(v.clone()),
                function: f.clone(),
            },
            vec![],
            &[],
        )?;
        match r {
            // A result outside the machine range folds like an int hash; -1
            // is never a hash value.
            Value::Int(i) => Ok(match i.to_i64() {
                Some(-1) => -2,
                Some(h) => h,
                None => crate::pyhash::int_hash(&i.to_bigint()),
            }),
            Value::Bool(b) => Ok(b as i64),
            other => Err(type_error(format!(
                "__hash__ method should return an integer, not {}",
                other.type_name()
            ))),
        }
    }

    /// Key for looking `v` up in (or inserting it into) dict `d`.
    pub fn dict_probe_key(
        &mut self,
        d: &crate::value::RcDict,
        v: &Value,
    ) -> Result<HashKey, Unwind> {
        let key = self.hash_key(v)?;
        self.settle_key_dict(d, key)
    }

    /// Key for looking `v` up in (or inserting it into) set `s`.
    pub fn set_probe_key(&mut self, s: &crate::value::RcSet, v: &Value) -> Result<HashKey, Unwind> {
        let key = self.hash_key(v)?;
        self.settle_key_set(s, key)
    }

    /// Settle a probe key against the keys already in a dict: a user-hashed
    /// instance that a stored key's `__eq__` accepts resolves to *that*
    /// stored key, so the container hit is exactly CPython's probe result.
    pub fn settle_key_dict(
        &mut self,
        d: &crate::value::RcDict,
        key: HashKey,
    ) -> Result<HashKey, Unwind> {
        let HashKey::UserHashed { hash, instance } = &key else {
            return Ok(key);
        };
        // Candidates first, then compare with the borrow released: an
        // `__eq__` is free to read the dict being probed.
        let candidates = user_hash_candidates_in_map(&d.borrow(), *hash, instance);
        self.resolve_user_hash_candidates(*hash, instance, candidates)
    }

    /// [`Self::settle_key_dict`] for a map still under construction (a
    /// literal or comprehension result not yet shared).
    pub fn settle_key_in_map(&mut self, map: &DictMap, key: HashKey) -> Result<HashKey, Unwind> {
        let HashKey::UserHashed { hash, instance } = &key else {
            return Ok(key);
        };
        let candidates = user_hash_candidates_in_map(map, *hash, instance);
        self.resolve_user_hash_candidates(*hash, instance, candidates)
    }

    /// `set_update_internal`: add `other`'s members to `out` the way CPython
    /// does for its type — a set or frozenset merges its table, a `dict`
    /// adds its keys after one up-front resize, anything else is iterated
    /// and added in order. The order of the result depends on which.
    pub(crate) fn set_update_from(
        &mut self,
        out: &mut crate::pyset::PySet,
        other: Value,
    ) -> Result<(), Unwind> {
        match &other {
            Value::Set(s) => {
                let src = s.borrow().clone();
                out.merge(&src);
            }
            Value::Dict(d) => {
                let keys: Vec<HashKey> = d.borrow().keys().cloned().collect();
                out.update_from_dict_keys(keys.iter());
            }
            _ => {
                let it = self.make_iter(other)?;
                ensure_range_fits(&it, crate::pyset::PySet::SLOT_BYTES)?;
                while let Some(x) = self.iter_next(&it)? {
                    let k = self.hash_key(&x)?;
                    let k = self.settle_key_in_set(out, k)?;
                    crate::limits::set_room(out)?;
                    out.insert(k);
                }
            }
        }
        Ok(())
    }

    /// `set(iterable)` / `frozenset(iterable)`.
    pub(crate) fn set_from_value(&mut self, v: Value) -> Result<crate::pyset::PySet, Unwind> {
        let mut out = crate::pyset::PySet::new();
        self.set_update_from(&mut out, v)?;
        Ok(out)
    }

    pub fn settle_key_set(
        &mut self,
        s: &crate::value::RcSet,
        key: HashKey,
    ) -> Result<HashKey, Unwind> {
        let HashKey::UserHashed { hash, instance } = &key else {
            return Ok(key);
        };
        let candidates = user_hash_candidates_in_set(&s.borrow(), *hash, instance);
        self.resolve_user_hash_candidates(*hash, instance, candidates)
    }

    pub fn settle_key_in_set(
        &mut self,
        set: &crate::pyset::PySet,
        key: HashKey,
    ) -> Result<HashKey, Unwind> {
        let HashKey::UserHashed { hash, instance } = &key else {
            return Ok(key);
        };
        let candidates = user_hash_candidates_in_set(set, *hash, instance);
        self.resolve_user_hash_candidates(*hash, instance, candidates)
    }

    fn resolve_user_hash_candidates(
        &mut self,
        hash: i64,
        probe: &Rc<Instance>,
        candidates: Vec<Rc<Instance>>,
    ) -> Result<HashKey, Unwind> {
        for cand in candidates {
            // CPython compares `stored == probe`.
            if self.cmp_op(
                CmpOp::Eq,
                &Value::Instance(cand.clone()),
                &Value::Instance(probe.clone()),
            )? {
                return Ok(HashKey::UserHashed {
                    hash,
                    instance: cand,
                });
            }
        }
        Ok(HashKey::UserHashed {
            hash,
            instance: probe.clone(),
        })
    }

    /// `hash(v)`: CPython's value for every builtin type (`pyhash`), a user
    /// `__hash__` for instances that define one, the dataclass field-tuple
    /// hash for frozen / `unsafe_hash` dataclasses, identity for plain
    /// classes, and the `unhashable type` TypeError otherwise.
    pub fn hash_value(&mut self, v: &Value) -> Result<i64, Unwind> {
        use crate::pyhash;
        Ok(match v {
            Value::None => pyhash::NONE,
            Value::Bool(b) => *b as i64,
            Value::Int(i) => match i.to_i64() {
                Some(n) => pyhash::small_int_hash(n),
                None => pyhash::int_hash(&i.to_bigint()),
            },
            Value::FloatData(crate::value::VmFloat { value: f, .. }) => pyhash::float_hash(*f),
            Value::Complex(re, im) => pyhash::complex_hash(*re, *im),
            Value::Str(s) => pyhash::str_hash(s),
            Value::Bytes(b) => pyhash::bytes_hash(b),
            Value::Tuple(items) => {
                let mut hs = Vec::with_capacity(items.len());
                for x in items.iter() {
                    hs.push(self.hash_value(x)?);
                }
                pyhash::tuple_hash(&hs)
            }
            Value::Set(s) if crate::builtins::set_is_frozen(s) => {
                let members: Vec<Value> = s
                    .borrow()
                    .iter()
                    .cloned()
                    .map(HashKey::into_value)
                    .collect();
                let mut hs = Vec::with_capacity(members.len());
                for x in &members {
                    hs.push(self.hash_value(x)?);
                }
                pyhash::frozenset_hash(&hs)
            }
            Value::Range { start, stop, step } => {
                let len = if *step > 0 && *stop > *start {
                    (*stop - *start + *step - 1) / *step
                } else if *step < 0 && *start > *stop {
                    (*start - *stop - *step - 1) / -*step
                } else {
                    0
                };
                pyhash::range_hash(len, *start, *step)
            }
            Value::Instance(inst) => {
                if let Some(u) = crate::value::enum_mixin_value(v) {
                    return self.hash_value(&u);
                }
                match crate::value::instance_hash_mode(&inst.class) {
                    crate::value::HashMode::User(f) => self.call_user_hash(v, &f)?,
                    crate::value::HashMode::Unhashable => {
                        return Err(type_error(format!(
                            "unhashable type: '{}'",
                            inst.class.name
                        )))
                    }
                    crate::value::HashMode::Identity => {
                        pyhash::pointer_hash(Rc::as_ptr(inst) as usize)
                    }
                    // The generated dataclass `__hash__` is
                    // `hash((self.f1, self.f2, …))`.
                    crate::value::HashMode::Fields => {
                        // `self.f` falls back to the class default, as in
                        // the generated `__eq__`, so equal objects hash alike.
                        let vals: Vec<Value> = inst
                            .class
                            .fields
                            .iter()
                            .filter_map(|f| crate::value::dataclass_field_value(inst, f))
                            .collect();
                        let mut hs = Vec::with_capacity(vals.len());
                        for x in &vals {
                            hs.push(self.hash_value(x)?);
                        }
                        pyhash::tuple_hash(&hs)
                    }
                }
            }
            // `Ok` / `Err` are frozen dataclasses in the runtime: `hash((v,))`.
            Value::ResultOk(inner) | Value::ResultErr(inner) => {
                let h = self.hash_value(inner)?;
                pyhash::tuple_hash(&[h])
            }
            // `type([]) is list`: the stand-in hashes as its constructor.
            Value::Class(c) => match self.builtin_globals.get(&c.name) {
                Some(Value::Native(n))
                    if crate::builtins::is_builtin_type_class(c)
                        || crate::builtins::is_builtin_shim_class(c) =>
                {
                    pyhash::pointer_hash(Rc::as_ptr(n) as usize)
                }
                _ => pyhash::pointer_hash(Rc::as_ptr(c) as usize),
            },
            Value::Function(f) => pyhash::pointer_hash(Rc::as_ptr(f) as usize),
            // As for `id`: `defaultdict` hashes as its class.
            Value::Native(n) if n.name == "defaultdict" => {
                match crate::builtins::defaultdict_class(self)? {
                    Value::Class(c) => pyhash::pointer_hash(Rc::as_ptr(&c) as usize),
                    _ => pyhash::pointer_hash(Rc::as_ptr(n) as usize),
                }
            }
            Value::Native(n) => pyhash::pointer_hash(Rc::as_ptr(n) as usize),
            Value::Module(m) => pyhash::pointer_hash(Rc::as_ptr(m) as usize),
            Value::Exception { args, .. } => pyhash::pointer_hash(Rc::as_ptr(args) as usize),
            Value::Iter(it) => pyhash::pointer_hash(Rc::as_ptr(it) as usize),
            Value::BoundMethod { receiver, function } => {
                let h = self.hash_value(receiver)?;
                h ^ pyhash::pointer_hash(Rc::as_ptr(function) as usize)
            }
            Value::List(_) | Value::Dict(_) | Value::Set(_) | Value::DictView { .. } => {
                return Err(type_error(format!("unhashable type: '{}'", v.type_name())))
            }
            other => {
                // Coroutines and friends: hashable by identity like every
                // object; the structural key stands in for the address.
                use std::hash::{Hash, Hasher};
                let key = other.to_hash_key()?;
                let mut h = std::collections::hash_map::DefaultHasher::new();
                key.hash(&mut h);
                h.finish() as i64
            }
        })
    }

    /// Total ordering honouring a user `__lt__` / `__eq__` on instances (used
    /// by `list.sort` / `sorted` / `min` / `max` so custom comparison dunders
    /// take effect).
    pub fn value_cmp(&mut self, a: &Value, b: &Value) -> Result<std::cmp::Ordering, Unwind> {
        use std::cmp::Ordering;
        if matches!(a, Value::Instance(_)) || matches!(b, Value::Instance(_)) {
            if self.cmp_op(CmpOp::Lt, a, b)? {
                return Ok(Ordering::Less);
            }
            if self.cmp_op(CmpOp::Eq, a, b)? {
                return Ok(Ordering::Equal);
            }
            return Ok(Ordering::Greater);
        }
        // An incomparable pair used to fall back to `Equal`, which is the
        // worst possible answer: `sorted()` / `min()` / `max()` treat every
        // element as tied and return the input *unsorted*, silently, with no
        // error. CPython raises here, so raise here — the VM must not be the
        // surface that quietly produces a wrong ordering.
        a.py_cmp(b).ok_or_else(|| {
            type_error(format!(
                "'<' not supported between instances of '{}' and '{}'",
                a.type_name(),
                b.type_name()
            ))
        })
    }

    /// One rich comparison, exactly as the operator itself performs it —
    /// so a merely *false* answer (a NaN against a number) stays false
    /// rather than becoming the `TypeError` a total ordering would need.
    pub fn cmp_op(&mut self, op: CmpOp, l: &Value, r: &Value) -> Result<bool, Unwind> {
        // User-defined rich comparisons take priority when an operand is a
        // class instance (Python's `__eq__` / `__lt__` / … protocol).
        if matches!(l, Value::Instance(_)) || matches!(r, Value::Instance(_)) {
            if let Some(b) = self.cmp_dunder(op, l, r)? {
                return Ok(b);
            }
            // `@dataclass(order=True)`: the generated `__lt__` & co. compare
            // the field tuples of two instances of exactly the same class.
            if let (Value::Instance(a), Value::Instance(b)) = (l, r) {
                if matches!(op, CmpOp::Lt | CmpOp::LtE | CmpOp::Gt | CmpOp::GtE)
                    && Rc::ptr_eq(&a.class, &b.class)
                {
                    let provider = class_mro(&a.class)
                        .find(|c| {
                            crate::value::class_is_dataclass(c)
                                && crate::value::class_flag(c, "__typhon_dc_order__", false)
                        })
                        .cloned();
                    if let Some(provider) = provider {
                        let fields = |inst: &Rc<Instance>| {
                            let own = inst.fields.borrow();
                            Value::Tuple(Rc::new(
                                provider
                                    .fields
                                    .iter()
                                    .map(|f| own.get(&f.name).cloned().unwrap_or(Value::None))
                                    .collect(),
                            ))
                        };
                        let (ta, tb) = (fields(a), fields(b));
                        return self.cmp_op(op, &ta, &tb);
                    }
                }
            }
            // Python derives `!=` from `__eq__` when `__ne__` is absent.
            if op == CmpOp::NotEq {
                if let Some(b) = self.cmp_dunder(CmpOp::Eq, l, r)? {
                    return Ok(!b);
                }
            }
            // Value-mixin enum members (`StrEnum` / `IntEnum` / `IntFlag`)
            // ARE their value in CPython: `Status.ACTIVE == "active"` is
            // True, ordering works against raw ints, etc. Unwrap to the
            // member value and retry. Plain `Enum` members deliberately do
            // NOT unwrap (CPython: `Color.RED == 1` is False).
            // `In` / `NotIn` are *containment*, not comparison: unwrapping
            // `Perm.READ in (Perm.READ | Perm.WRITE)` to `1 in 3` loses the
            // fact that the left operand is a flag member, which is what
            // makes the bit test legal.
            if !matches!(op, CmpOp::Is | CmpOp::IsNot | CmpOp::In | CmpOp::NotIn) {
                let lu = crate::value::enum_mixin_value(l);
                let ru = crate::value::enum_mixin_value(r);
                if lu.is_some() || ru.is_some() {
                    let l2 = lu.unwrap_or_else(|| l.clone());
                    let r2 = ru.unwrap_or_else(|| r.clone());
                    return self.cmp_op(op, &l2, &r2);
                }
            }
        }
        // A keys / items view is set-like: it compares with a set or another
        // set-like view by containment (CPython's `dictview_richcompare`).
        let set_view = |v: &Value| {
            matches!(
                v,
                Value::DictView {
                    kind: crate::value::DictViewKind::Keys | crate::value::DictViewKind::Items,
                    ..
                }
            )
        };
        if (set_view(l) || set_view(r))
            && matches!(
                op,
                CmpOp::Eq | CmpOp::NotEq | CmpOp::Lt | CmpOp::LtE | CmpOp::Gt | CmpOp::GtE
            )
        {
            let set_like = |v: &Value| set_view(v) || matches!(v, Value::Set(_));
            if !(set_like(l) && set_like(r)) {
                return match op {
                    CmpOp::Eq => Ok(false),
                    CmpOp::NotEq => Ok(true),
                    _ => {
                        let sym = match op {
                            CmpOp::Lt => "<",
                            CmpOp::LtE => "<=",
                            CmpOp::Gt => ">",
                            _ => ">=",
                        };
                        Err(unorderable(l, sym, r))
                    }
                };
            }
            let size = |v: &Value| match v {
                Value::Set(s) => s.borrow().len(),
                Value::DictView { dict, .. } => dict.borrow().len(),
                _ => 0,
            };
            let (na, nb) = (size(l), size(r));
            let within = |this: &mut Self, a: &Value, b: &Value| -> Result<bool, Unwind> {
                let it = this.make_iter(a.clone())?;
                while let Some(x) = this.iter_next(&it)? {
                    if !this.contains(b, &x)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            };
            return Ok(match op {
                CmpOp::Eq => na == nb && within(self, l, r)?,
                CmpOp::NotEq => !(na == nb && within(self, l, r)?),
                CmpOp::Lt => na < nb && within(self, l, r)?,
                CmpOp::LtE => na <= nb && within(self, l, r)?,
                CmpOp::Gt => na > nb && within(self, r, l)?,
                _ => na >= nb && within(self, r, l)?,
            });
        }
        // Set comparison is *subset* / *superset*, not ordering: `{1} <= {1, 2}`
        // is True and `{1} < {1}` is False, and two sets that neither contain
        // the other compare False both ways rather than raising. `py_cmp`
        // models a total order, so sets are handled before it.
        if let (Value::Set(a), Value::Set(b)) = (l, r) {
            let (a, b) = (a.borrow(), b.borrow());
            let members = |s: &crate::pyset::PySet| s.len();
            let subset = a.iter().all(|k| b.contains(k));
            let superset = b.iter().all(|k| a.contains(k));
            let (na, nb) = (members(&a), members(&b));
            return Ok(match op {
                CmpOp::Lt => subset && na < nb,
                CmpOp::LtE => subset,
                CmpOp::Gt => superset && na > nb,
                CmpOp::GtE => superset,
                _ => {
                    drop((a, b));
                    return self.cmp_op_non_set(op, l, r);
                }
            });
        }
        self.cmp_op_non_set(op, l, r)
    }

    fn cmp_op_non_set(&mut self, op: CmpOp, l: &Value, r: &Value) -> Result<bool, Unwind> {
        use std::cmp::Ordering::*;
        // An ordering that came back `None` because the structural walk ran
        // out of depth is CPython's `RecursionError`, not a type error.
        let unorderable = |l: &Value, sym: &str, r: &Value| {
            if crate::value::take_structural_overflow() {
                comparison_recursion()
            } else {
                unorderable(l, sym, r)
            }
        };
        if matches!(op, CmpOp::Lt | CmpOp::LtE | CmpOp::Gt | CmpOp::GtE) {
            crate::value::take_structural_overflow();
            // Ordering two lists or two tuples, as CPython does it: find the
            // first pair of items that are not equal (identical items are
            // equal), using the items' own `==`; if there is none, the
            // shorter sequence is smaller; otherwise that pair decides, with
            // its own `<` & co. The structural `py_cmp` cannot run a user
            // `__eq__` / `__lt__`, so `(Item(1), 0) < (Item(2), 0)` used to
            // be a `TypeError` here.
            let seqs = match (l, r) {
                (Value::Tuple(a), Value::Tuple(b)) => Some((None, None, a.len(), b.len())),
                (Value::List(a), Value::List(b)) => {
                    Some((Some(a), Some(b), a.borrow().len(), b.borrow().len()))
                }
                _ => None,
            };
            if let Some((la, lb, mut na, mut nb)) = seqs {
                let Some(_guard) = crate::value::structural_depth_enter() else {
                    return Err(comparison_recursion());
                };
                let item =
                    |v: &Value, list: Option<&crate::value::RcList>, i: usize| match (v, list) {
                        (Value::Tuple(t), _) => t.get(i).cloned(),
                        (_, Some(l)) => l.borrow().get(i).cloned(),
                        _ => None,
                    };
                let mut i = 0;
                while i < na && i < nb {
                    let (Some(x), Some(y)) = (item(l, la, i), item(r, lb, i)) else {
                        break;
                    };
                    if !x.same_identity(&y) && !self.cmp_op(CmpOp::Eq, &x, &y)? {
                        return self.cmp_op(op, &x, &y);
                    }
                    // An item's `__eq__` may have resized either list.
                    if let Some(a) = la {
                        na = a.borrow().len();
                    }
                    if let Some(b) = lb {
                        nb = b.borrow().len();
                    }
                    i += 1;
                }
                return Ok(match op {
                    CmpOp::Lt => na < nb,
                    CmpOp::LtE => na <= nb,
                    CmpOp::Gt => na > nb,
                    _ => na >= nb,
                });
            }
        }
        Ok(match op {
            CmpOp::Eq => self.eq_values(l, r)?,
            CmpOp::NotEq => !self.eq_values(l, r)?,
            CmpOp::Is => values_identical(l, r),
            CmpOp::IsNot => !values_identical(l, r),
            // Two numbers can only come back unordered because one of them
            // is a NaN, and CPython answers every NaN comparison `False`
            // rather than raising. Anything else unordered is a type error.
            CmpOp::Lt => match l.py_cmp(r) {
                Some(Less) => true,
                Some(_) => false,
                None if both_numeric(l, r) => false,
                None => return Err(unorderable(l, "<", r)),
            },
            CmpOp::LtE => match l.py_cmp(r) {
                Some(Less | Equal) => true,
                Some(_) => false,
                None if both_numeric(l, r) => false,
                None => return Err(unorderable(l, "<=", r)),
            },
            CmpOp::Gt => match l.py_cmp(r) {
                Some(Greater) => true,
                Some(_) => false,
                None if both_numeric(l, r) => false,
                None => return Err(unorderable(l, ">", r)),
            },
            CmpOp::GtE => match l.py_cmp(r) {
                Some(Greater | Equal) => true,
                Some(_) => false,
                None if both_numeric(l, r) => false,
                None => return Err(unorderable(l, ">=", r)),
            },
            CmpOp::In => self.contains(r, l)?,
            CmpOp::NotIn => !self.contains(r, l)?,
        })
    }

    fn contains(&mut self, container: &Value, item: &Value) -> Result<bool, Unwind> {
        match container {
            Value::List(l) => {
                let items: Vec<Value> = l.borrow().clone();
                for v in &items {
                    if v.same_identity(item) || self.cmp_op(CmpOp::Eq, v, item)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Value::Tuple(t) => {
                let items = t.clone();
                for v in items.iter() {
                    if v.same_identity(item) || self.cmp_op(CmpOp::Eq, v, item)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Value::Str(s) => match item {
                Value::Str(needle) => Ok(s.contains(needle.as_str())),
                // A `StrEnum` / `(str, Enum)` member is a `str`.
                other => match crate::value::enum_mixin_value(other) {
                    Some(Value::Str(needle)) => Ok(s.contains(needle.as_str())),
                    _ => Err(type_error(format!(
                        "'in <string>' requires string as left operand, not {}",
                        other.type_display_name()
                    ))),
                },
            },
            Value::Dict(d) => {
                let key = self.dict_probe_key(d, item)?;
                Ok(d.borrow().contains_key(&key))
            }
            Value::Set(s) => {
                let key = self.set_probe_key(s, item)?;
                // Frozen metadata lives outside user-visible container contents.
                Ok(s.borrow().contains(&key))
            }
            Value::Range { start, stop, step } => match item {
                Value::Int(i) => {
                    let Some(i_small) = i.to_i64() else {
                        return Ok(false);
                    };
                    if *step > 0 {
                        Ok(i_small >= *start
                            && i_small < *stop
                            && (i_small - start).rem_euclid(*step) == 0)
                    } else if *step < 0 {
                        Ok(i_small <= *start
                            && i_small > *stop
                            && (start - i_small).rem_euclid(-*step) == 0)
                    } else {
                        Ok(false)
                    }
                }
                _ => Ok(false),
            },
            // `k in d.keys()` is a dict lookup, and `(k, v) in d.items()` a
            // lookup plus a value comparison — not a scan of a copy.
            Value::DictView {
                kind: crate::value::DictViewKind::Keys,
                dict,
            } => {
                let dict = dict.clone();
                self.contains(&Value::Dict(dict), item)
            }
            Value::DictView {
                kind: crate::value::DictViewKind::Items,
                dict,
            } => {
                let Value::Tuple(pair) = item else {
                    return Ok(false);
                };
                if pair.len() != 2 {
                    return Ok(false);
                }
                let Ok(key) = self.hash_key(&pair[0]) else {
                    return Ok(false);
                };
                let key = self.settle_key_dict(dict, key)?;
                let found = dict.borrow().get(&key).cloned();
                match found {
                    Some(v) => {
                        Ok(v.same_identity(&pair[1]) || self.cmp_op(CmpOp::Eq, &v, &pair[1])?)
                    }
                    None => Ok(false),
                }
            }
            Value::DictView { kind, dict } => {
                let items = crate::value::view_items(*kind, dict);
                for v in &items {
                    if v.same_identity(item) || self.cmp_op(CmpOp::Eq, v, item)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            // `x in it` on an iterator (a `map` / generator / …) consumes it
            // up to the first match, as CPython does.
            Value::Iter(_) => {
                while let Some(v) = self.iter_next(container)? {
                    if v.same_identity(item) || self.cmp_op(CmpOp::Eq, &v, item)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            // `Perm.READ in (Perm.READ | Perm.WRITE)` — an `IntFlag`
            // combination. The VM reduces `|` over value-mixin members to a
            // plain int, so the bit test has to be recognised here. Gated on
            // the *item* being a flag member, so a bare `1 in 3` still
            // raises, as CPython does.
            Value::Int(_) | Value::Bool(_) => {
                let Some(Value::Int(bit)) = crate::value::enum_mixin_value(item) else {
                    return Err(type_error(format!(
                        "argument of type '{}' is not iterable",
                        container.type_name()
                    )));
                };
                let whole = container.to_int()?;
                let bit = bit.to_i64().unwrap_or(0);
                Ok(bit != 0 && (whole & bit) == bit)
            }
            // `97 in b"abc"` tests a byte value; `b"bc" in b"abc"` tests a
            // subsequence — CPython accepts both, and the VM accepted
            // neither.
            Value::Bytes(haystack) => match item {
                Value::Int(_) | Value::Bool(_) => {
                    let n = item.to_int()?;
                    if !(0..=255).contains(&n) {
                        return Err(value_error("byte must be in range(0, 256)"));
                    }
                    Ok(haystack.contains(&(n as u8)))
                }
                Value::Bytes(needle) => Ok(needle.is_empty()
                    || haystack
                        .windows(needle.len())
                        .any(|w| w == needle.as_slice())),
                other => Err(type_error(format!(
                    "a bytes-like object is required, not '{}'",
                    other.type_name()
                ))),
            },
            Value::Instance(i) => {
                // `Style.BOLD in style` — a plain `Flag` member contains
                // another when its bits are a superset (the empty flag is in every one).
                // Only a member of the same flag class may be tested.
                if let Some(cb) = crate::value::flag_member_bits(container) {
                    let same_class =
                        matches!(item, Value::Instance(it) if Rc::ptr_eq(&it.class, &i.class));
                    if let (true, Some(ib)) = (same_class, crate::value::flag_member_bits(item)) {
                        return Ok(&cb & &ib == ib);
                    }
                    return Err(type_error(format!(
                        "unsupported operand type(s) for 'in': '{}' and '{}'",
                        item.type_display_name(),
                        container.type_display_name()
                    )));
                }
                // `x in obj` → obj.__contains__(x).
                if let Some(m) = self.find_method(&i.class, "__contains__") {
                    let res = self.call_value(
                        Value::BoundMethod {
                            receiver: Box::new(container.clone()),
                            function: m,
                        },
                        vec![item.clone()],
                        &[],
                    )?;
                    return Ok(res.truthy());
                }
                // No `__contains__`: CPython iterates — `__iter__`, else the
                // `__getitem__` sequence protocol.
                if self.find_method(&i.class, "__iter__").is_some()
                    || self.find_method(&i.class, "__getitem__").is_some()
                {
                    let it = self.make_iter(container.clone())?;
                    while let Some(v) = self.iter_next(&it)? {
                        if v.same_identity(item) || self.cmp_op(CmpOp::Eq, &v, item)? {
                            return Ok(true);
                        }
                    }
                    return Ok(false);
                }
                Err(type_error(format!(
                    "argument of type '{}' is not iterable",
                    container.type_display_name()
                )))
            }
            // `Colour.RED in Colour` — an enum class contains its members.
            Value::Class(c) => match Self::enum_members(c) {
                Some(members) => {
                    for m in members {
                        if self.values_equal(item, &m)? {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                }
                None => Err(type_error(format!(
                    "argument of type '{}' is not iterable",
                    container.type_display_name()
                ))),
            },
            other => Err(type_error(format!(
                "argument of type '{}' is not iterable",
                other.type_display_name()
            ))),
        }
    }

    fn eval_call(&mut self, c: &ast::ExprCall, env: &EnvRef) -> Result<Value, Unwind> {
        // `super().method(...)` / `super(Cls, self).method(...)` — resolve
        // the next method up the MRO and bind `self`. Handled here (rather
        // than via a `Value::Super`) because the VM has no super-proxy type.
        if let Expr::Attribute(a) = c.func.as_ref() {
            if let Some(sup) = Self::as_super_call(&a.value) {
                return self.eval_super_method_call(sup, a.attr.as_str(), c, env);
            }
        }
        // `EXPR as! TYPE` lowers to `__typhon_checked_cast__(EXPR, TYPE)`. Only
        // the *value* operand (arg 0) is evaluated as an expression — the second
        // argument is a type descriptor (`int | None`, `dict[str, int]`) the VM
        // can't evaluate as an ordinary value. We interpret that descriptor AST
        // directly and run the same recursive structural check the compile path
        // performs in `typhon_runtime/cast.py`, so `tyc run` is a faithful
        // drop-in: a wrong-shaped value raises `TypeError` here too instead of
        // slipping through. Intercepted before argument evaluation, mirroring
        // the `super(...)` handling above.
        if let Expr::Name(n) = c.func.as_ref() {
            if n.id.as_str() == "__typhon_checked_cast__"
                && c.arguments.args.len() == 2
                && c.arguments.keywords.is_empty()
                && !matches!(c.arguments.args[0], Expr::Starred(_))
            {
                let value = self.eval_expr(&c.arguments.args[0], env)?;
                return self.checked_cast(value, &c.arguments.args[1], env);
            }
        }
        // `NewType(name, base)` (what `newtype X = Base` lowers to): record
        // the base *expression* so `as! X` can check it element by element.
        if let Some(v) = self.eval_newtype_call(c, env)? {
            return Ok(v);
        }
        // Fast path for a method call on a user instance — `obj.method(args)`.
        // The generic path evaluates `obj.method` into an intermediate
        // `Value::BoundMethod` (heap-boxing the receiver) which `call_value`
        // then unwraps; here we resolve and invoke the method directly, boxing
        // nothing. Gated narrowly to *plain* instance methods — a same-named
        // field (which shadows the method and may itself be callable), a
        // `@property` (whose getter runs on read to yield the real callable),
        // and `@staticmethod` / `@classmethod` / `async` methods all fall
        // through to the general path, which preserves their exact semantics.
        // The receiver is evaluated exactly once and reused on both branches,
        // so no subexpression is ever double-evaluated.
        if let Expr::Attribute(a) = c.func.as_ref() {
            let recv = self.eval_expr(&a.value, env)?;
            let attr = a.attr.as_str();
            let inst = match &recv {
                Value::Instance(inst) => Some(inst.clone()),
                _ => None,
            };
            if let Some(inst) = inst {
                // A field or `@property` of the same name takes precedence over
                // a method (matching `get_attr`'s order) — leave those to the
                // general path.
                let shadowed = inst.fields.borrow().contains_key(attr)
                    || inst.class.properties.borrow().contains(attr);
                if !shadowed {
                    if let Some(m) = self.find_method(&inst.class, attr) {
                        let is_classmethod =
                            m.is_classmethod || inst.class.classmethods.borrow().contains(attr);
                        if !m.is_static && !is_classmethod && !m.is_async {
                            let (args, kwargs) = self.eval_call_args(c, env)?;
                            // Mirror `call_value`'s `BoundMethod` arm exactly:
                            // push a `(owner, self)` frame so a zero-arg
                            // `super()` in the body can climb the MRO when the
                            // owning class is known, else just prepend `self`.
                            return match self.method_owner(&inst.class, &m) {
                                Some(owner) => {
                                    self.call_method_with_frame(&m, owner, recv, args, &kwargs)
                                }
                                None => {
                                    let mut full = Vec::with_capacity(args.len() + 1);
                                    full.push(recv);
                                    full.extend(args);
                                    self.call_function(&m, full, &kwargs, None)
                                }
                            };
                        }
                    }
                }
            }
            // General attribute-callee path, reusing the already-evaluated
            // receiver so a `@property` getter (or any side-effecting receiver
            // expression) runs exactly once. Identical to
            // `eval_expr(Expr::Attribute)` followed by `call_value`.
            let func = self.get_attr(&recv, attr)?;
            let (args, kwargs) = self.eval_call_args(c, env)?;
            return self.call_value(func, args, &kwargs);
        }

        let func = self.eval_expr(&c.func, env)?;
        let (args, kwargs) = self.eval_call_args(c, env)?;
        self.call_value(func, args, &kwargs)
    }

    /// Evaluate a call's positional (with `*args` spread) and keyword (with
    /// `**kwargs` spread) arguments in source order. Shared by the general call
    /// path and the direct method-call fast path so both stay byte-identical.
    fn eval_call_args(&mut self, c: &ast::ExprCall, env: &EnvRef) -> Result<CallArgs, Unwind> {
        let mut args = Vec::with_capacity(c.arguments.args.len());
        for arg in c.arguments.args.iter() {
            if let Expr::Starred(s) = arg {
                let v = self.eval_expr(&s.value, env)?;
                let iter = self.make_iter(v)?;
                self.drain_iter(&iter, &mut args)?;
            } else {
                args.push(self.eval_expr(arg, env)?);
            }
        }
        let mut kwargs: Vec<(String, Value)> = Vec::with_capacity(c.arguments.keywords.len());
        for kw in c.arguments.keywords.iter() {
            match &kw.arg {
                Some(name) => {
                    kwargs.push((name.as_str().to_owned(), self.eval_expr(&kw.value, env)?));
                }
                None => {
                    // **kwargs spread
                    let v = self.eval_expr(&kw.value, env)?;
                    let Some(pairs) = self.mapping_pairs(&v)? else {
                        return Err(type_error("** argument must be a mapping"));
                    };
                    for (k, val) in pairs {
                        if let HashKey::Str(s) = k {
                            kwargs.push(((*s).clone(), val));
                        } else {
                            return Err(type_error("keywords must be strings"));
                        }
                    }
                }
            }
        }
        Ok((args, kwargs))
    }

    /// `NewType(name, base)` called directly: the newtype object, with its
    /// base expression recorded for `as!`. `None` when `c` is another call.
    fn eval_newtype_call(
        &mut self,
        c: &ast::ExprCall,
        env: &EnvRef,
    ) -> Result<Option<Value>, Unwind> {
        let named = match c.func.as_ref() {
            Expr::Name(n) => n.id.as_str() == "NewType",
            Expr::Attribute(a) => a.attr.as_str() == "NewType",
            _ => false,
        };
        if !named || c.arguments.args.len() != 2 || !c.arguments.keywords.is_empty() {
            return Ok(None);
        }
        if c.arguments
            .args
            .iter()
            .any(|a| matches!(a, Expr::Starred(_)))
        {
            return Ok(None);
        }
        let func = self.eval_expr(&c.func, env)?;
        if !matches!(&func, Value::Native(n) if n.name == "NewType") {
            return Ok(None);
        }
        let name = self.eval_expr(&c.arguments.args[0], env)?;
        // The VM has no runtime generic aliases (`list[int]` does not
        // evaluate); such a base is kept as its annotation text, and `as!`
        // checks the recorded expression.
        let base = match self.eval_expr(&c.arguments.args[1], env) {
            Ok(v) => v,
            Err(_) => Value::Str(Rc::new(format_cast_type(&c.arguments.args[1]))),
        };
        let module = env
            .module_scope()
            .get("__name__")
            .unwrap_or(Value::Str(Rc::new("__main__".into())));
        let obj = crate::builtins::new_newtype(self, name, base, module)?;
        if let Value::Instance(inst) = &obj {
            self.newtype_defs.insert(
                Rc::as_ptr(inst) as *const () as usize,
                cast::NewTypeDef {
                    base: Rc::new(c.arguments.args[1].clone()),
                    env: env.clone(),
                },
            );
        }
        Ok(Some(obj))
    }

    /// Recognise an expression that is a call to `super(...)`. Returns that
    /// call when matched.
    fn as_super_call(expr: &Expr) -> Option<&ast::ExprCall> {
        if let Expr::Call(call) = expr {
            if let Expr::Name(n) = call.func.as_ref() {
                if n.id.as_str() == "super" {
                    return Some(call);
                }
            }
        }
        None
    }

    /// The `(class to search above, bound object)` pair a `super(...)` call
    /// denotes: the in-flight method frame for zero-arg `super()`, or the
    /// explicit `super(Cls, obj)`.
    fn super_target(
        &mut self,
        sup: &ast::ExprCall,
        env: &EnvRef,
    ) -> Result<(Rc<Class>, Value), Unwind> {
        if sup.arguments.args.is_empty() {
            return self
                .method_stack
                .last()
                .cloned()
                .ok_or_else(|| type_error("super(): no arguments and no enclosing method"));
        }
        // Any arity but 0 or 2 is a `TypeError` in CPython (`super(A, b, c)`).
        if sup.arguments.args.len() != 2 {
            return Err(type_error("super() takes 0 or 2 arguments"));
        }
        let cls_v = self.eval_expr(&sup.arguments.args[0], env)?;
        let obj_v = self.eval_expr(&sup.arguments.args[1], env)?;
        match cls_v {
            Value::Class(c) => Ok((c, obj_v)),
            _ => Err(type_error("super() argument 1 must be a class")),
        }
    }

    /// The binding `super(owner, obj).attr` resolves to: the first class
    /// *after* `owner` in the MRO of `obj`'s type (of `obj` itself when it
    /// is a class — `super()` inside a classmethod) whose own namespace binds
    /// `attr`. That is what makes a cooperative diamond run every
    /// `__init__` once, in C3 order.
    fn super_lookup(
        &self,
        owner: &Rc<Class>,
        obj: &Value,
        attr: &str,
    ) -> Option<(Rc<Class>, ClassMember)> {
        let mro = super_mro(owner, obj);
        for c in &mro {
            if let Some(m) = c.methods.borrow().get(attr) {
                return Some((c.clone(), ClassMember::Method(m.clone())));
            }
            if attr.starts_with("__typhon_") {
                continue;
            }
            if let Some(v) = c.class_attrs.borrow().get(attr) {
                return Some((c.clone(), ClassMember::Attr(v.clone())));
            }
        }
        None
    }

    /// `super().attr` read as a value (not called): a bound method, the
    /// class attribute itself, or a property's value.
    fn eval_super_attr(
        &mut self,
        sup: &ast::ExprCall,
        attr: &str,
        env: &EnvRef,
    ) -> Result<Value, Unwind> {
        let (owner, self_val) = self.super_target(sup, env)?;
        // A generated dataclass method the lookup would otherwise skip.
        if matches!(self_val, Value::Instance(_)) {
            if let Some(dc) = super_generated(&owner, &self_val, attr) {
                if let Some(m) = self.generated_dunder(&dc, attr, Some(self_val.clone())) {
                    return Ok(m);
                }
            }
        }
        let Some((found_in, member)) = self.super_lookup(&owner, &self_val, attr) else {
            return Err(attribute_error(format!(
                "'super' object has no attribute '{attr}'"
            )));
        };
        match member {
            ClassMember::Method(m) | ClassMember::Attr(Value::Function(m)) => {
                if found_in.properties.borrow().contains(attr)
                    && matches!(self_val, Value::Instance(_))
                {
                    return self.call_method_with_frame(&m, found_in, self_val, vec![], &[]);
                }
                if m.is_static {
                    return Ok(Value::Function(m));
                }
                let receiver = if m.is_classmethod || found_in.classmethods.borrow().contains(attr)
                {
                    match &self_val {
                        Value::Instance(i) => Value::Class(i.class.clone()),
                        other => other.clone(),
                    }
                } else {
                    self_val
                };
                Ok(Value::BoundMethod {
                    receiver: Box::new(receiver),
                    function: m,
                })
            }
            ClassMember::Attr(v) => {
                let instance = matches!(self_val, Value::Instance(_)).then(|| self_val.clone());
                match self.descriptor_get(&v, instance, &found_in)? {
                    Some(bound) => Ok(bound),
                    None => Ok(v),
                }
            }
        }
    }

    /// Resolve `super(...).attr(args)`. Supports zero-arg `super()` (uses the
    /// in-flight method frame) and two-arg `super(Cls, self)`.
    fn eval_super_method_call(
        &mut self,
        sup: &ast::ExprCall,
        attr: &str,
        outer: &ast::ExprCall,
        env: &EnvRef,
    ) -> Result<Value, Unwind> {
        let (start_class, self_val) = self.super_target(sup, env)?;
        // `super().__init__(...)` reaching a dataclass's generated
        // constructor binds that dataclass's fields on the instance;
        // `super().__repr__()` / `super().__eq__(o)` reaching a generated
        // method run that dataclass's version.
        if let Value::Instance(inst) = &self_val {
            if let Some(dc) = super_generated(&start_class, &self_val, attr) {
                if attr == "__init__" {
                    let (args, kwargs) = self.eval_call_args(outer, env)?;
                    self.run_generated_init(&dc, inst, args, &kwargs)?;
                    return Ok(Value::None);
                }
                if let Some(method) = self.generated_dunder(&dc, attr, Some(self_val.clone())) {
                    let (args, kwargs) = self.eval_call_args(outer, env)?;
                    return self.call_value(method, args, &kwargs);
                }
            }
        }
        let found = self.super_lookup(&start_class, &self_val, attr);
        let (owner, method) = match found {
            Some((owner, ClassMember::Method(m))) => (owner, m),
            Some((owner, ClassMember::Attr(Value::Function(m)))) => (owner, m),
            Some((_, ClassMember::Attr(_))) => {
                // A non-function class attribute: read it, then call it.
                let callee = self.eval_super_attr(sup, attr, env)?;
                let (args, kwargs) = self.eval_call_args(outer, env)?;
                return self.call_value(callee, args, &kwargs);
            }
            None => {
                // `object.__init_subclass__` — the end of a cooperative
                // `super().__init_subclass__(**kw)` chain — accepts no
                // keyword arguments and does nothing.
                if attr == "__init_subclass__" {
                    let (_, kwargs) = self.eval_call_args(outer, env)?;
                    if !kwargs.is_empty() {
                        let name = match &self_val {
                            Value::Class(c) => c.name.clone(),
                            Value::Instance(i) => i.class.name.clone(),
                            _ => "object".to_owned(),
                        };
                        return Err(type_error(format!(
                            "{name}.__init_subclass__() takes no keyword arguments"
                        )));
                    }
                    return Ok(Value::None);
                }
                // `super().__init__()` against a base with no such method
                // (e.g. the implicit `object`) is a no-op, matching CPython
                // for the synthesised dataclass constructors.
                if attr == "__init__" {
                    // …except on an exception instance: `BaseException.__init__`
                    // stashes its positional args as `.args`, which drives
                    // `str(e)`/`repr(e)`. The builtin base has no
                    // `Value::Class`, so capture the message here so a
                    // hand-written `super().__init__(f"…")` is reflected by
                    // `str(e)`.
                    if let Value::Instance(inst) = &self_val {
                        if inst.class.is_exception {
                            let (exc_args, _) = self.eval_call_args(outer, env)?;
                            inst.fields
                                .borrow_mut()
                                .insert("args".to_owned(), Value::Tuple(Rc::new(exc_args)));
                        }
                    }
                    return Ok(Value::None);
                }
                return Err(attribute_error(format!(
                    "'super' object has no attribute '{}'",
                    attr
                )));
            }
        };
        let (args, kwargs) = self.eval_call_args(outer, env)?;
        if method.is_static {
            return self.call_function(&method, args, &kwargs, None);
        }
        let receiver = if method.is_classmethod || owner.classmethods.borrow().contains(attr) {
            match &self_val {
                Value::Instance(i) => Value::Class(i.class.clone()),
                other => other.clone(),
            }
        } else {
            self_val
        };
        // The frame names the class that owns `method`, so a chained
        // `super()` inside it resolves the *next* class in the MRO.
        self.call_method_with_frame(&method, owner, receiver, args, &kwargs)
    }

    /// The class in `class`'s MRO whose own namespace holds `func` (by
    /// pointer identity) — the class a method was defined on.
    fn method_owner(&self, class: &Rc<Class>, func: &Rc<Function>) -> Option<Rc<Class>> {
        class_mro(class)
            .find(|c| {
                c.methods
                    .borrow()
                    .get(&func.name)
                    .is_some_and(|m| Rc::ptr_eq(m, func))
                    || c.methods.borrow().values().any(|m| Rc::ptr_eq(m, func))
                    || c.class_attrs
                        .borrow()
                        .values()
                        .any(|v| matches!(v, Value::Function(f) if Rc::ptr_eq(f, func)))
            })
            .cloned()
    }

    /// Call `method` bound to `self_val`, pushing a `(owner, self)` frame so
    /// a zero-arg `super()` inside it can climb the MRO.
    fn call_method_with_frame(
        &mut self,
        method: &Rc<Function>,
        owner: Rc<Class>,
        self_val: Value,
        args: Vec<Value>,
        kwargs: &[(String, Value)],
    ) -> Result<Value, Unwind> {
        self.method_stack.push((owner, self_val.clone()));
        let mut full_args = Vec::with_capacity(args.len() + 1);
        full_args.push(self_val);
        full_args.extend(args);
        let result = self.call_function(method, full_args, kwargs, None);
        self.method_stack.pop();
        result
    }

    pub fn call_value(
        &mut self,
        func: Value,
        args: Vec<Value>,
        kwargs: &[(String, Value)],
    ) -> Result<Value, Unwind> {
        match func {
            Value::Native(n) => {
                let result = if !kwargs.is_empty() {
                    // The generic bound builtin-method dispatcher (`obj.sort`,
                    // `obj.method`) can't see kwargs through its fixed native
                    // signature, so forward them as a trailing sentinel arg the
                    // method handlers unpack. Other natives use the by-name path.
                    if n.name == "method" {
                        let mut args = args;
                        args.push(crate::builtins::make_kwargs_sentinel(kwargs));
                        (n.func)(self, args)?
                    } else {
                        // For v1, native fns receive positional args only.
                        // Special-case common kwarg-accepting builtins (sorted, dict.get) by name.
                        crate::builtins::call_with_kwargs(self, &n, args, kwargs)?
                    }
                } else {
                    (n.func)(self, args)?
                };
                // A native standing in for a coroutine function already ran
                // (the scheduler is sequential); its result goes back as a
                // completed task so the caller's `await` has an awaitable —
                // see `NativeFn::awaitable`.
                if n.awaitable {
                    return Ok(crate::builtins::make_task_value(result));
                }
                Ok(result)
            }
            Value::Function(f) => {
                if f.is_async {
                    return Ok(Value::Coroutine(Rc::new(crate::value::CoroutineThunk {
                        function: f,
                        args: std::cell::RefCell::new(args),
                        kwargs: kwargs.to_vec(),
                        receiver: None,
                        forced: std::cell::Cell::new(false),
                    })));
                }
                self.call_function(&f, args, kwargs, None)
            }
            Value::BoundMethod { receiver, function } => {
                // Async methods defer exactly like async free functions.
                if function.is_async {
                    return Ok(Value::Coroutine(Rc::new(crate::value::CoroutineThunk {
                        function,
                        args: std::cell::RefCell::new(args),
                        kwargs: kwargs.to_vec(),
                        receiver: Some(*receiver),
                        forced: std::cell::Cell::new(false),
                    })));
                }
                // Push a `(defining_class, self)` frame so a zero-arg
                // `super()` in the body can climb the MRO. The owning class
                // is found by walking the receiver instance's MRO for this
                // exact function; non-instance receivers (e.g. a classmethod
                // bound to the class object) skip the frame.
                let owner = match receiver.as_ref() {
                    Value::Instance(inst) => self.method_owner(&inst.class, &function),
                    // A classmethod bound to its class: `super()` inside it
                    // climbs that class's MRO.
                    Value::Class(cls) => self.method_owner(cls, &function),
                    _ => None,
                };
                if let Some(owner) = owner {
                    self.call_method_with_frame(&function, owner, *receiver, args, kwargs)
                } else {
                    let mut full_args = Vec::with_capacity(args.len() + 1);
                    full_args.push(*receiver);
                    full_args.extend(args);
                    self.call_function(&function, full_args, kwargs, None)
                }
            }
            Value::Class(c) => self.instantiate(&c, args, kwargs),
            // An instance is callable when its class defines `__call__`.
            Value::Instance(ref inst) => {
                if let Some(call) = self.find_method(&inst.class, "__call__") {
                    let owner = self
                        .method_owner(&inst.class, &call)
                        .unwrap_or_else(|| inst.class.clone());
                    self.call_method_with_frame(&call, owner, func.clone(), args, kwargs)
                } else {
                    Err(type_error(format!(
                        "'{}' object is not callable",
                        inst.class.name
                    )))
                }
            }
            other => Err(type_error(format!(
                "'{}' object is not callable",
                other.type_name()
            ))),
        }
    }

    /// Append a yielded value to the current generator's buffer, enforcing the
    /// eager-evaluation cap. Errors if no generator frame is active (a `yield`
    /// the detector missed) or the cap is exceeded.
    fn push_yield(&mut self, v: Value) -> Result<(), Unwind> {
        match self.gen_stack.last_mut() {
            Some(GenFrame::Lazy(_)) => Err(Unwind::Exception(VmException::new(
                "RuntimeError",
                "internal VM error: `yield` reached the expression evaluator inside a lazy \
                 generator body",
            ))),
            Some(GenFrame::Eager(buf)) => {
                if buf.len() >= GENERATOR_CAP {
                    return Err(Unwind::Exception(VmException::new(
                        "RuntimeError",
                        format!(
                            "generator exceeded the VM's eager-evaluation limit ({} values); \
                             the tree-walking VM materialises generators eagerly — run unbounded \
                             or lazily-consumed generators with `tyc build` then `python`",
                            GENERATOR_CAP
                        ),
                    )));
                }
                buf.push(v);
                Ok(())
            }
            None => Err(Unwind::Exception(VmException::new(
                "RuntimeError",
                "`yield` outside of a generator function",
            ))),
        }
    }

    fn call_function(
        &mut self,
        f: &Rc<Function>,
        args: Vec<Value>,
        kwargs: &[(String, Value)],
        receiver: Option<Value>,
    ) -> Result<Value, Unwind> {
        if self.recursion_exhausted() {
            return Err(Unwind::Exception(VmException::new(
                "RecursionError",
                "maximum recursion depth exceeded",
            )));
        }
        self.stack_depth += 1;
        // Remember the caller's statement offset: the callee's body will
        // overwrite `current_offset`, and if an exception bubbles out we
        // (a) stamp the callee's frame with the raise-site offset, then
        // (b) restore the caller's offset so the next frame up records
        // its own call-site line. The active source swaps to the callee's
        // *defining* source for the body's duration, so a function defined
        // in an imported module attributes its frames (and any nested
        // def-time captures) to its own file, not the caller's.
        let caller_offset = self.current_offset;
        let caller_source = self.current_source.clone();
        let caller_function = self.current_function.replace(f.clone());
        if f.source.is_some() {
            self.current_source = f.source.clone();
        }
        // Wrap the body in a closure so every early `return` decrements the
        // counter on the way out — including a failure in `bind_args`.
        // Slot-eligible functions get an indexed frame (no per-call HashMap,
        // no per-write String key); everything else keeps the classic path.
        let call_env = if f.slot_info.eligible {
            Env::new_frame(&f.closure, f.slot_info.clone())
        } else {
            Env::new_child(&f.closure)
        };
        call_env.set_qual_scope(f.qualname.clone(), true);
        let result = (|| -> Result<Value, Unwind> {
            self.bind_args(f, args, kwargs, receiver, &call_env)?;
            match f.generator {
                GeneratorKind::Lazy => {
                    // The body does not run yet (CPython semantics): hand back
                    // a suspended generator object over this call frame, which
                    // `next()` drives via `generator_resume`.
                    let state = GeneratorState {
                        function: f.clone(),
                        env: call_env.clone(),
                        resume: Vec::new(),
                        started: false,
                        finished: false,
                        running: false,
                        return_value: None,
                    };
                    return Ok(Value::Iter(Rc::new(RefCell::new(IterState::Generator(
                        Rc::new(RefCell::new(state)),
                    )))));
                }
                GeneratorKind::Eager => {
                    // Eager-collection generator: run the body to completion
                    // with `yield`s captured into a fresh buffer, then hand
                    // back an iterator over the collected values. `return`
                    // (with or without a value) ends collection, matching a
                    // generator's StopIteration.
                    self.gen_stack.push(GenFrame::Eager(Vec::new()));
                    let outcome = self.exec_block(&f.body, &call_env);
                    let buffer = match self.gen_stack.pop() {
                        Some(GenFrame::Eager(buf)) => buf,
                        _ => Vec::new(),
                    };
                    return match outcome {
                        Ok(()) | Err(Unwind::Return(_)) => {
                            Ok(Value::Iter(Rc::new(RefCell::new(IterState::List {
                                items: Rc::new(RefCell::new(buffer)),
                                index: 0,
                            }))))
                        }
                        Err(other) => Err(other),
                    };
                }
                GeneratorKind::NotGenerator => {}
            }
            match self.exec_block(&f.body, &call_env) {
                Ok(()) => Ok(Value::None),
                Err(Unwind::Return(v)) => Ok(v),
                Err(Unwind::Yield(_)) => Err(Unwind::Exception(VmException::new(
                    "RuntimeError",
                    "internal VM error: `yield` escaped a non-generator function body",
                ))),
                Err(other) => Err(other),
            }
        })();
        self.stack_depth -= 1;
        let result = match result {
            Err(Unwind::Exception(mut e)) => {
                // The raise-site offset is read against the source active
                // inside the body — the callee's defining source.
                self.stamp_frame(&mut e, &f.name);
                Err(Unwind::Exception(e))
            }
            other => other,
        };
        self.current_offset = caller_offset;
        self.current_source = caller_source;
        self.current_function = caller_function;
        result
    }

    fn bind_args(
        &mut self,
        f: &Function,
        args: Vec<Value>,
        kwargs: &[(String, Value)],
        receiver: Option<Value>,
        env: &EnvRef,
    ) -> Result<(), Unwind> {
        let params = &f.params;
        let positional: Vec<&ast::ParameterWithDefault> = params
            .posonlyargs
            .iter()
            .chain(params.args.iter())
            .collect();

        // Build effective positional list — `receiver` is prepended for bound methods.
        let mut all_pos: Vec<Value> = Vec::with_capacity(args.len() + receiver.is_some() as usize);
        if let Some(r) = receiver {
            all_pos.push(r);
        }
        all_pos.extend(args);

        // Track which kwargs have been consumed. An `IndexMap` (not a
        // `HashMap`) so that the leftover entries bound to a `**kwargs`
        // parameter keep their call-site order — CPython preserves keyword
        // argument order, and the resulting dict's order is observable
        // (iteration, `repr`, serialisation).
        let mut kwargs_left: IndexMap<String, Value> =
            kwargs.iter().map(|(k, v)| (k.clone(), v.clone())).collect();

        // `f.defaults` was evaluated once at def-time and is indexed by
        // `iter_non_variadic_params`: posonly, then args, then kwonlyargs.
        // We consume it in lockstep so each parameter's default fires
        // exactly once across all calls (matching Python's "default value
        // computed at def time" semantics, including the classic mutable-
        // default gotcha).
        // A parameter before `/` cannot be filled by keyword. Without a
        // `**kwargs` to absorb it, CPython names every such argument in one
        // error — and does so before reporting the parameter as missing.
        let posonly_count = params.posonlyargs.len();
        if posonly_count > 0 && params.kwarg.is_none() {
            let clashes: Vec<&str> = params
                .posonlyargs
                .iter()
                .map(|p| p.parameter.name.as_str())
                .filter(|name| kwargs_left.contains_key(*name))
                .collect();
            if !clashes.is_empty() {
                return Err(type_error(format!(
                    "{}() got some positional-only arguments passed as keyword arguments: '{}'",
                    f.name,
                    clashes.join("', '")
                )));
            }
        }

        let mut pos_iter = all_pos.into_iter();
        let mut defaults_iter = f.defaults.iter();
        for (index, p) in positional.iter().enumerate() {
            let name = p.parameter.name.as_str();
            let default = defaults_iter.next().and_then(|d| d.clone());
            let by_keyword = if index < posonly_count {
                // Positional-only: a same-named keyword belongs to `**kwargs`.
                None
            } else {
                kwargs_left.shift_remove(name)
            };
            if let Some(v) = pos_iter.next() {
                env.set(name, v);
            } else if let Some(v) = by_keyword {
                env.set(name, v);
            } else if let Some(v) = default {
                env.set(name, v);
            } else {
                return Err(type_error(format!(
                    "{}() missing required argument: '{}'",
                    f.name, name
                )));
            }
        }

        // Remaining positionals → *args, else error.
        let remaining: Vec<Value> = pos_iter.collect();
        if let Some(va) = &params.vararg {
            env.set(va.name.as_str(), Value::Tuple(Rc::new(remaining)));
        } else if !remaining.is_empty() {
            // CPython's wording: the qualified name, the accepted range
            // when some parameters have defaults, and the grammar of 1.
            let max = positional.len();
            let min = f.defaults.iter().take(max).filter(|d| d.is_none()).count();
            let given = max + remaining.len();
            let was = if given == 1 { "was" } else { "were" };
            let takes = if min == max {
                format!(
                    "{max} positional argument{}",
                    if max == 1 { "" } else { "s" }
                )
            } else {
                format!("from {min} to {max} positional arguments")
            };
            return Err(type_error(format!(
                "{}() takes {takes} but {given} {was} given",
                f.effective_qualname()
            )));
        }

        // Keyword-only params — defaults continue from the same iterator
        // since `iter_non_variadic_params` puts kwonlyargs after args.
        for p in &params.kwonlyargs {
            let name = p.parameter.name.as_str();
            let default = defaults_iter.next().and_then(|d| d.clone());
            if let Some(v) = kwargs_left.shift_remove(name) {
                env.set(name, v);
            } else if let Some(v) = default {
                env.set(name, v);
            } else {
                return Err(type_error(format!(
                    "{}() missing required keyword-only argument: '{}'",
                    f.name, name
                )));
            }
        }

        if let Some(kw) = &params.kwarg {
            let mut map: DictMap = DictMap::new();
            // Keyword names are interned identifiers in CPython.
            for (k, v) in kwargs_left.drain(..) {
                map.insert(HashKey::Str(self.intern_weak(&k)), v);
            }
            env.set(
                kw.name.as_str(),
                Value::Dict(Rc::new(crate::value::FrozenCell::new(map))),
            );
        } else if !kwargs_left.is_empty() {
            let names: Vec<String> = kwargs_left.keys().cloned().collect();
            return Err(type_error(format!(
                "{}() got unexpected keyword argument(s): {}",
                f.name,
                names.join(", ")
            )));
        }
        Ok(())
    }

    /// The builtin global `name` (`list`, `print`, …), if there is one.
    pub(crate) fn builtin_global(&self, name: &str) -> Option<&Value> {
        self.builtin_globals.get(name)
    }

    pub(crate) fn instantiate(
        &mut self,
        class: &Rc<Class>,
        args: Vec<Value>,
        kwargs: &[(String, Value)],
    ) -> Result<Value, Unwind> {
        // `type(x)(...)` for a builtin: the stand-in class `type()` returns
        // constructs exactly as the builtin's own constructor does.
        if crate::builtins::is_builtin_type_class(class) {
            if let Some(ctor) = self.builtin_globals.get(&class.name).cloned() {
                return self.call_value(ctor, args, kwargs);
            }
            // No constructor of its own: the singletons' types hand back the
            // singleton (`type(None)() is None`), and the rest cannot be
            // instantiated at all.
            let singleton = match class.name.as_str() {
                "NoneType" => Some(Value::None),
                "ellipsis" => Some(crate::value::ellipsis_value()),
                "NotImplementedType" => self.builtin_globals.get("NotImplemented").cloned(),
                _ => None,
            };
            if let Some(v) = singleton {
                if !args.is_empty() || !kwargs.is_empty() {
                    return Err(type_error(format!("{}() takes no arguments", class.name)));
                }
                return Ok(v);
            }
            if !crate::builtins::is_builtin_type_name(&class.name) {
                return Err(type_error(format!(
                    "cannot create '{}' instances",
                    class.name
                )));
            }
        }
        // Calling an enum class is value-lookup, not construction:
        // `Color(2)` → the member whose value is 2 (CPython semantics).
        if Self::is_enum_class(class) {
            return self.enum_lookup_by_value(class, args, kwargs);
        }
        if class.class_attrs.borrow().contains_key("__typhon_abc__") {
            let missing = abstract_set(class);
            if !missing.is_empty() {
                let quoted: Vec<String> = missing.iter().map(|m| format!("'{m}'")).collect();
                return Err(type_error(format!(
                    "Can't instantiate abstract class {} without an implementation for abstract method{} {}",
                    class.name,
                    if missing.len() == 1 { "" } else { "s" },
                    quoted.join(", ")
                )));
            }
        }
        // `class User(TypedDict)` is a dict factory, not a class: CPython's
        // metaclass returns a plain `dict` from the call, so `u["name"]`
        // works and `u.name` raises. Positional args follow `dict(...)`:
        // at most one mapping to seed from.
        if class
            .class_attrs
            .borrow()
            .contains_key("__typhon_typed_dict__")
        {
            if args.len() > 1 {
                return Err(type_error(format!(
                    "{}() takes at most 1 positional argument ({} given)",
                    class.name,
                    args.len()
                )));
            }
            let mut map: crate::value::DictMap = crate::value::DictMap::new();
            match args.into_iter().next() {
                None => {}
                Some(Value::Dict(seed)) => {
                    for (k, v) in seed.borrow().iter() {
                        map.insert(k.clone(), v.clone());
                    }
                }
                Some(other) => {
                    return Err(type_error(format!(
                        "'{}' object is not a mapping",
                        other.type_name()
                    )));
                }
            }
            for (k, v) in kwargs {
                map.insert(crate::value::HashKey::Str(Rc::new(k.clone())), v.clone());
            }
            return Ok(Value::Dict(Rc::new(crate::value::FrozenCell::new(map))));
        }
        // Field-less exception subclass with no user/synthesised `__init__`:
        // behave like `BaseException`. Accept the positional args, stash them
        // as `.args`, and render via `str()`/`repr()` from those args, so
        // `raise FooError("message")` and `str(e)` match CPython instead of
        // dying with "takes 0 arguments". Exception classes that declare
        // fields get a synthesised field-assigning `__init__` from desugar
        // and fall through to the custom-`__init__` path below.
        if class.is_exception
            && class.fields.is_empty()
            && self.find_method(class, "__init__").is_none()
        {
            // `BaseException.__init__` takes only positional args — CPython
            // raises `TypeError` for keyword arguments.
            if !kwargs.is_empty() {
                return Err(type_error(format!(
                    "{}() takes no keyword arguments",
                    class.name
                )));
            }
            let instance = Rc::new(Instance {
                class: class.clone(),
                fields: RefCell::new(crate::value::FieldMap::new()),
                chain: RefCell::new(None),
            });
            instance
                .fields
                .borrow_mut()
                .insert("args".to_owned(), Value::Tuple(Rc::new(args)));
            return Ok(Value::Instance(instance));
        }
        let instance = Rc::new(Instance {
            class: class.clone(),
            fields: RefCell::new(crate::value::FieldMap::new()),
            chain: RefCell::new(None),
        });
        // Initialise class-level attributes that aren't methods. Skip every
        // internal `__typhon_*` marker (enum sentinels, property setters,
        // recorded exception bases, class-kind markers) so none leaks onto
        // an instance, and skip *functions*: in CPython a function
        // class-attribute is a descriptor that binds through the class at
        // lookup time (this is how cross-module `extend` patches dispatch) —
        // snapshotting it into the instance would freeze an unbound copy.
        // Likewise skip an object whose type defines `__get__` — a
        // descriptor (`functools.partialmethod`, a hand-written one): it is
        // Class attributes are NOT copied onto the instance: CPython resolves
        // them at read time (`instance.attr` -> instance dict -> class -> MRO),
        // so `Counter.instances += 1` in `__init__` is visible through an
        // already-built instance. Copying them here snapshotted the value at
        // construction and made `Counter.instances` and `c.instances` disagree
        // (W5-06). `class_attr` reads fall back to the class at :6534, which
        // covers constants, `ClassVar`s and extension methods; a later
        // per-instance assignment still wins because it lands in `fields`.
        //
        // The exception is data descriptors: a class attribute that defines
        // `__get__`/`__set__` (a `property`) must stay on the class so the
        // descriptor protocol runs on every access.
        // Custom __init__ wins.
        if let Some(init) = self.find_method(class, "__init__") {
            self.call_function(&init, args, kwargs, Some(Value::Instance(instance.clone())))?;
            return Ok(Value::Instance(instance));
        }
        // No generated constructor anywhere in the MRO: `object.__init__`,
        // which takes no arguments. A `plain class` / `class!` whose body
        // only carries annotations creates neither attributes nor an
        // `__init__` (CPython), so `Bag()` works and `Bag(1)` is the
        // TypeError below.
        if !class_has_generated_init(class) {
            if !args.is_empty() || !kwargs.is_empty() {
                return Err(type_error(format!("{}() takes no arguments", class.name)));
            }
            return Ok(Value::Instance(instance));
        }
        self.run_generated_init(class, &instance, args, kwargs)?;
        Ok(Value::Instance(instance))
    }

    /// The `__init__` a dataclass (or `NamedTuple` / pydantic model)
    /// generates, run on `instance`: bind `args` / `kwargs` to `class`'s
    /// fields, then call `__post_init__`. Shared by construction and by a
    /// `super().__init__(...)` that reaches the generated constructor.
    fn run_generated_init(
        &mut self,
        class: &Rc<Class>,
        instance: &Rc<crate::value::Instance>,
        args: Vec<Value>,
        kwargs: &[(String, Value)],
    ) -> Result<(), Unwind> {
        // Auto-generated __init__ from class fields (Typhon's dataclass
        // default). Binding errors carry the messages CPython's generated
        // `__init__` raises, in the order it checks: keyword binding, then
        // the positional count, then missing fields.
        let n_positional = args.len();
        if crate::value::class_is_dataclass(class) {
            for (k, _) in kwargs {
                match class.fields.iter().position(|f| &f.name == k) {
                    Some(i) if i < n_positional => {
                        return Err(type_error(format!(
                            "{}.__init__() got multiple values for argument '{}'",
                            class.name, k
                        )))
                    }
                    Some(_) => {}
                    None => {
                        return Err(type_error(format!(
                            "{}.__init__() got an unexpected keyword argument '{}'",
                            class.name, k
                        )))
                    }
                }
            }
            if n_positional > class.fields.len() {
                let required = class.fields.iter().filter(|f| f.default.is_none()).count();
                return Err(type_error(dataclass_too_many_positional(
                    &class.name,
                    required,
                    class.fields.len(),
                    n_positional,
                )));
            }
            let missing: Vec<&str> = class
                .fields
                .iter()
                .enumerate()
                .filter(|(i, f)| {
                    *i >= n_positional
                        && f.default.is_none()
                        && !kwargs.iter().any(|(k, _)| k == &f.name)
                })
                .map(|(_, f)| f.name.as_str())
                .collect();
            if !missing.is_empty() {
                return Err(type_error(dataclass_missing_arguments(
                    &class.name,
                    &missing,
                )));
            }
        }
        let mut consumed_kwargs: HashMap<String, Value> =
            kwargs.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let mut pos = args.into_iter();
        for field in &class.fields {
            let val = if let Some(v) = pos.next() {
                v
            } else if let Some(v) = consumed_kwargs.remove(&field.name) {
                v
            } else if let Some(d) = &field.default {
                // Detect the `dataclasses.field(default_factory=...)`
                // sentinel emitted by the mutable-default rewrite. Each
                // instance gets a freshly-invoked factory result so
                // `tags: list[str] = []` doesn't share one list across
                // every instance.
                if let Value::Tuple(items) = d {
                    if items.len() == 2 {
                        if let Value::Str(tag) = &items[0] {
                            if tag.as_str() == "__typhon_field_factory__" {
                                let factory = items[1].clone();
                                self.call_value(factory, vec![], &[])?
                            } else {
                                d.clone()
                            }
                        } else {
                            d.clone()
                        }
                    } else {
                        d.clone()
                    }
                } else {
                    d.clone()
                }
            } else {
                return Err(type_error(format!(
                    "{}() missing required argument: '{}'",
                    class.name, field.name
                )));
            };
            instance.fields.borrow_mut().insert(field.name.clone(), val);
        }
        if pos.next().is_some() {
            return Err(type_error(format!(
                "{}() takes {} arguments (more given)",
                class.name,
                class.fields.len()
            )));
        }
        // A pydantic `model` decides what to do with keywords that name no
        // field from `model_config`'s `extra`: `"ignore"` drops them,
        // `"allow"` keeps them as attributes, `"forbid"` rejects them. With
        // no `extra` the project's `[emit] model-extra` applies; the VM does
        // not see that setting, so it takes its default, `"forbid"`.
        if !consumed_kwargs.is_empty()
            && std::iter::once(class)
                .chain(class.mro.iter())
                .any(|c| crate::value::class_is_pydantic_model(c))
        {
            match crate::value::pydantic_model_extra(class).as_deref() {
                Some("ignore") => consumed_kwargs.clear(),
                Some("allow") => {
                    // In the order they were passed, like pydantic.
                    for (k, _) in kwargs {
                        if let Some(v) = consumed_kwargs.remove(k) {
                            instance.fields.borrow_mut().insert(k.clone(), v);
                        }
                    }
                }
                _ => {}
            }
        }
        if !consumed_kwargs.is_empty() {
            let extras: Vec<String> = consumed_kwargs.keys().cloned().collect();
            return Err(type_error(format!(
                "{}() got unexpected keyword argument(s): {}",
                class.name,
                extras.join(", ")
            )));
        }
        // Dataclass `__post_init__` hook — invoked right after field
        // initialisation when the constructor is auto-generated (matching
        // dataclasses, where the generated `__init__` calls it).
        // The generated `__init__` calls `self.__post_init__()`, so it
        // resolves on the instance's own class — a subclass override wins
        // when a `super().__init__()` reaches a base's constructor.
        // Only when the dataclass that generated this `__init__` (not a
        // plain subclass inheriting it) has a hook to call, as the
        // generated code includes the call only then.
        let generator = class_mro(class)
            .find(|c| crate::value::generates_dataclass(c))
            .unwrap_or(class)
            .clone();
        if let Some(post) = self
            .find_method(&instance.class, "__post_init__")
            .filter(|_| crate::value::class_is_dataclass(class))
            .filter(|_| self.find_method(&generator, "__post_init__").is_some())
        {
            let owner = self
                .method_owner(&instance.class, &post)
                .unwrap_or_else(|| instance.class.clone());
            self.call_method_with_frame(
                &post,
                owner,
                Value::Instance(instance.clone()),
                vec![],
                &[],
            )?;
        }
        Ok(())
    }

    pub fn find_method(&self, class: &Rc<Class>, name: &str) -> Option<Rc<Function>> {
        // Fast path: the class's own method table — the class itself is the
        // head of its MRO, so an own method always wins.
        if let Some(m) = class.methods.borrow().get(name) {
            return Some(m.clone());
        }
        // Otherwise walk the MRO, memoising the resolution — including the
        // negative (a dunder probe like `__enter__` / `__add__` that most
        // classes lack). Cleared wholesale whenever a class namespace gains,
        // loses or re-binds a function-valued name (see `method_cache`).
        let cid = Rc::as_ptr(class) as usize;
        if let Some(inner) = self.method_cache.borrow().get(&cid) {
            if let Some(hit) = inner.get(name) {
                return hit.clone();
            }
        }
        let resolved = match lookup_class_member(class, name) {
            Some((owner, _)) if dataclass_shadows(class, &owner, name) => None,
            // A builtin function (`os.getcwd` stored on a class) is not a
            // descriptor, so it never binds as a method.
            Some((_, ClassMember::Method(f) | ClassMember::Attr(Value::Function(f))))
                if f.c_builtin.get() && !f.is_classmethod =>
            {
                None
            }
            Some((_, ClassMember::Method(m))) => Some(m),
            Some((_, ClassMember::Attr(Value::Function(f)))) => Some(f),
            _ => None,
        };
        self.method_cache
            .borrow_mut()
            .entry(cid)
            .or_default()
            .insert(name.to_owned(), resolved.clone());
        resolved
    }

    /// The `__repr__` / `__eq__` a dataclass generates, read as an attribute
    /// (`k.__repr__()`, `K.__eq__(k, other)`). The VM renders both natively
    /// rather than storing a function, so attribute access builds one: bound
    /// to `receiver` when read through an instance, else taking `self`.
    /// `None` when the class (or an ancestor's own definition) supplies it.
    fn generated_dunder(
        &self,
        class: &Rc<Class>,
        attr: &str,
        receiver: Option<Value>,
    ) -> Option<Value> {
        let (name, flag): (&'static str, _) = match attr {
            "__init__" => ("__init__", "__typhon_dc_init__"),
            "__repr__" => ("__repr__", "__typhon_dc_repr__"),
            "__eq__" => ("__eq__", "__typhon_dc_eq__"),
            _ => return None,
        };
        let defines = |c: &Rc<Class>| {
            c.methods.borrow().contains_key(attr) || c.class_attrs.borrow().contains_key(attr)
        };
        let provider = class_mro(class)
            .find(|c| {
                defines(c)
                    || (crate::value::generates_dataclass(c)
                        && crate::value::class_flag(c, flag, true))
            })
            .filter(|c| !defines(c))?
            .clone();
        if self.find_method(class, attr).is_some() {
            return None;
        }
        let not_implemented = self.builtin_globals.get("NotImplemented").cloned();
        let nf = NativeFn::new(name, move |interp, args| {
            let qualname = || format!("{}.{name}", provider.effective_qualname());
            if name == "__init__" {
                let (args, kwargs) = crate::builtins::split_kwargs_pub(&args);
                let mut args: Vec<Value> = receiver.iter().chain(args).cloned().collect();
                if args.is_empty() {
                    return Err(type_error(format!(
                        "{}() missing 1 required positional argument: 'self'",
                        qualname()
                    )));
                }
                let Value::Instance(inst) = args.remove(0) else {
                    return Err(type_error(format!(
                        "{}() requires an instance of '{}'",
                        qualname(),
                        provider.name
                    )));
                };
                interp.run_generated_init(&provider, &inst, args, &kwargs)?;
                return Ok(Value::None);
            }
            // `self` plus, for `__eq__`, `other`: the generated methods take
            // exactly these, positionally or by name.
            let params: &[&str] = if name == "__eq__" {
                &["self", "other"]
            } else {
                &["self"]
            };
            let (positional, kwargs) = crate::builtins::split_kwargs_pub(&args);
            let positional: Vec<Value> = receiver.iter().chain(positional).cloned().collect();
            if positional.len() > params.len() {
                return Err(type_error(format!(
                    "{}() takes {} positional argument{} but {} were given",
                    qualname(),
                    params.len(),
                    if params.len() == 1 { "" } else { "s" },
                    positional.len()
                )));
            }
            let mut slots: Vec<Option<Value>> = vec![None; params.len()];
            for (i, v) in positional.into_iter().enumerate() {
                slots[i] = Some(v);
            }
            for (k, v) in kwargs {
                let Some(i) = params.iter().position(|p| *p == k) else {
                    return Err(type_error(format!(
                        "{}() got an unexpected keyword argument '{k}'",
                        qualname()
                    )));
                };
                if slots[i].is_some() {
                    return Err(type_error(format!(
                        "{}() got multiple values for argument '{k}'",
                        qualname()
                    )));
                }
                slots[i] = Some(v);
            }
            if let Some(i) = slots.iter().position(Option::is_none) {
                return Err(type_error(format!(
                    "{}() missing 1 required positional argument: '{}'",
                    qualname(),
                    params[i]
                )));
            }
            let args: Vec<Value> = slots.into_iter().flatten().collect();
            // This exact method, not whatever `repr()` / `==` would dispatch
            // to on a subclass: it reads `provider`'s declared fields only.
            let field = |inst: &crate::value::Instance,
                         f: &crate::value::ClassField|
             -> Result<Value, Unwind> {
                crate::value::dataclass_field_value(inst, f).ok_or_else(|| {
                    attribute_error(format!(
                        "'{}' object has no attribute '{}'",
                        inst.class.name, f.name
                    ))
                })
            };
            let this = &args[0];
            if name == "__repr__" {
                let Value::Instance(inst) = this else {
                    // The generated body runs on any receiver: it reads each
                    // field as an attribute and names `type(self)`.
                    let mut parts = Vec::with_capacity(provider.fields.len());
                    for f in &provider.fields {
                        let v = interp.get_attr(this, &f.name)?;
                        parts.push(format!("{}={}", f.name, interp.repr_of(&v)?));
                    }
                    return Ok(Value::Str(Rc::new(format!(
                        "{}({})",
                        this.type_name(),
                        parts.join(", ")
                    ))));
                };
                let mut parts = Vec::with_capacity(provider.fields.len());
                for f in &provider.fields {
                    let v = field(inst, f)?;
                    parts.push(format!("{}={}", f.name, interp.repr_of(&v)?));
                }
                return Ok(Value::Str(Rc::new(format!(
                    "{}({})",
                    inst.class.effective_qualname(),
                    parts.join(", ")
                ))));
            }
            // The generated `__eq__` compares field tuples, and only with an
            // instance of the very same class; anything else is
            // `NotImplemented`, so `==` tries the other side.
            match (this, &args[1]) {
                (Value::Instance(a), Value::Instance(b)) if Rc::ptr_eq(&a.class, &b.class) => {
                    for f in &provider.fields {
                        let (x, y) = (field(a, f)?, field(b, f)?);
                        if !interp.values_equal(&x, &y)? {
                            return Ok(Value::Bool(false));
                        }
                    }
                    Ok(Value::Bool(true))
                }
                _ => Ok(not_implemented.clone().unwrap_or(Value::None)),
            }
        });
        Some(Value::Native(Rc::new(nf)))
    }

    /// Forget every memoised method resolution — called when a class
    /// namespace changes in a way that can alter one (a new name, a removed
    /// name, or a function-valued binding replaced).
    pub(crate) fn invalidate_method_cache(&self) {
        self.method_cache.borrow_mut().clear();
    }

    /// Drive an awaitable to its value. A `Coroutine` thunk runs its body
    /// now (sequential cooperative semantics — the VM cannot suspend a
    /// tree-walk frame, so awaits execute in program order); a Task wrapper
    /// (from `TaskGroup.create_task` / `spawn`) unwraps its stored result;
    /// anything else passes through (await on an already-produced value,
    /// e.g. the async-middleware `Callable[..., Awaitable[T]]` shape).
    /// `await v`. CPython accepts a coroutine, a task / future, or an object
    /// whose type defines `__await__`; anything else is a `TypeError` naming
    /// the operand's type. The VM's natives that stand in for coroutine
    /// functions hand back completed tasks (see `NativeFn::awaitable`), so
    /// they pass here like any task. Before this check the VM returned a
    /// non-awaitable operand unchanged, so `await 1` / `await sync_call()`
    /// ran on under `tyc run` and raised after `tyc build`.
    pub fn await_value(&mut self, v: Value) -> Result<Value, Unwind> {
        if !self.is_awaitable(&v) {
            return Err(type_error(format!(
                "object {} can't be used in 'await' expression",
                await_type_name(&v)
            )));
        }
        self.force_awaitable(v)
    }

    /// CPython's awaitables: a coroutine, a task / future, or an object
    /// whose type defines `__await__`.
    pub fn is_awaitable(&self, v: &Value) -> bool {
        match v {
            // Calling an `async def` that contains `yield` makes an async
            // *generator*, which is iterated, never awaited.
            Value::Coroutine(t) => {
                matches!(
                    t.function.generator,
                    crate::value::GeneratorKind::NotGenerator
                )
            }
            Value::Module(m) => m.name == "Task",
            Value::Instance(inst) => self.find_method(&inst.class, "__await__").is_some(),
            _ => false,
        }
    }

    pub fn force_awaitable(&mut self, v: Value) -> Result<Value, Unwind> {
        match v {
            Value::Coroutine(thunk) => {
                if thunk.forced.replace(true) {
                    return Err(Unwind::Exception(crate::error::VmException::new(
                        "RuntimeError",
                        format!(
                            "cannot reuse already awaited coroutine {}",
                            thunk.function.name
                        ),
                    )));
                }
                let args = thunk.args.borrow_mut().drain(..).collect::<Vec<_>>();
                self.call_function(&thunk.function, args, &thunk.kwargs, thunk.receiver.clone())
            }
            Value::Module(m) if m.name == "Task" => {
                let (result, error) = {
                    let members = m.members.borrow();
                    (
                        members.get("__typhon_task_result__").cloned(),
                        members.get("__typhon_task_error__").cloned(),
                    )
                };
                // `await` on a failed task re-raises the task's exception —
                // CPython terminates the awaiting body there (a TaskGroup
                // body would be cancelled); yielding `None` and running on
                // is the silent-wrong-output class of divergence.
                if let Some(err) = error {
                    return Err(self.value_to_exception(err));
                }
                Ok(result.unwrap_or(Value::None))
            }
            // An awaitable object: `__await__()` returns an iterator whose
            // `return` value is the result. The VM's scheduler is
            // sequential, so whatever it yields is simply run past.
            Value::Instance(ref inst) if self.find_method(&inst.class, "__await__").is_some() => {
                let it = self.call_dunder0(&v, "__await__")?.unwrap_or(Value::None);
                let is_iterator = match &it {
                    Value::Iter(_) => true,
                    Value::Instance(i) => self.find_method(&i.class, "__next__").is_some(),
                    _ => false,
                };
                if !is_iterator {
                    return Err(type_error(format!(
                        "__await__() returned non-iterator of type '{}'",
                        it.type_display_name()
                    )));
                }
                // A user iterator finishes with `StopIteration(value)`; that
                // value is the await's result. `iter(user_iterator)` wraps
                // the same object.
                let it = match &it {
                    Value::Iter(state) => match &*state.borrow() {
                        IterState::UserIter(inner) => inner.clone(),
                        _ => it.clone(),
                    },
                    _ => it,
                };
                if let Value::Instance(_) = &it {
                    loop {
                        match self.call_dunder0(&it, "__next__") {
                            Ok(_) => {}
                            Err(Unwind::Exception(e)) if exc_is_a(&e, "StopIteration") => {
                                return Ok(match &e.value {
                                    Some(Value::Exception { args, .. }) => {
                                        args.first().cloned().unwrap_or(Value::None)
                                    }
                                    // A user `StopIteration` subclass keeps
                                    // its args on the instance.
                                    Some(Value::Instance(inst)) => {
                                        match inst.fields.borrow().get("args") {
                                            Some(Value::Tuple(a)) => {
                                                a.first().cloned().unwrap_or(Value::None)
                                            }
                                            _ => Value::None,
                                        }
                                    }
                                    _ => Value::None,
                                });
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
                let it = self.make_iter(it)?;
                while self.iter_next(&it)?.is_some() {}
                Ok(generator_return_value(&it).unwrap_or(Value::None))
            }
            other => Ok(other),
        }
    }

    /// Invoke a zero-argument dunder method on an instance, if defined.
    pub fn call_dunder0(&mut self, v: &Value, name: &str) -> Result<Option<Value>, Unwind> {
        self.call_dunder(v, name, Vec::new())
    }

    /// Invoke a dunder method on an instance with `args`, if it is defined.
    pub fn call_dunder(
        &mut self,
        v: &Value,
        name: &str,
        args: Vec<Value>,
    ) -> Result<Option<Value>, Unwind> {
        if let Value::Instance(i) = v {
            if let Some(m) = self.find_method(&i.class, name) {
                let r = self.call_value(
                    Value::BoundMethod {
                        receiver: Box::new(v.clone()),
                        function: m,
                    },
                    args,
                    &[],
                )?;
                return Ok(Some(r));
            }
        }
        Ok(None)
    }

    /// Python truthiness honouring a user `__bool__` then `__len__` on
    /// instances (CPython's `object.__bool__` protocol). Falls back to the
    /// structural `Value::truthy` for everything else.
    pub fn is_truthy(&mut self, v: &Value) -> Result<bool, Unwind> {
        if let Value::Instance(i) = v {
            if self.find_method(&i.class, "__bool__").is_some() {
                if let Some(r) = self.call_dunder0(v, "__bool__")? {
                    // CPython requires `__bool__` to return an actual bool.
                    return match r {
                        Value::Bool(b) => Ok(b),
                        other => Err(type_error(format!(
                            "__bool__ should return bool, returned {}",
                            other.type_name()
                        ))),
                    };
                }
            }
            if self.find_method(&i.class, "__len__").is_some() {
                if let Some(r) = self.call_dunder0(v, "__len__")? {
                    return Ok(r.to_int()? != 0);
                }
            }
            // A `Flag` value is falsy when no bit is set (`Perm(0)`).
            if let Some(bits) = crate::value::flag_member_bits(v) {
                return Ok(!bits.is_zero());
            }
        }
        Ok(v.truthy())
    }

    /// `str(v)` honouring a user `__str__` (then `__repr__`) on instances.
    ///
    /// For containers, Python's `str()` renders elements via `repr()`, so a
    /// container delegates to `repr_of` (which recurses through user dunders
    /// on each element). Scalars keep their dedicated `__str__` path.
    pub fn str_of(&mut self, v: &Value) -> Result<String, Unwind> {
        if let Value::Int(n) = v {
            crate::limits::check_int_to_str(n)?;
        }
        if let Some(s) = self.enum_member_repr(v) {
            return Ok(s);
        }
        // An exception's `str()` renders its arguments, which may have a
        // user `__str__` / `__repr__`.
        if let Value::Exception { kind, args, .. } = v {
            let os_error_form = args.len() >= 2 && crate::builtins::is_os_error_kind(kind);
            let plain = !crate::value::is_exception_group_kind(kind) && !os_error_form;
            if plain {
                match args.len() {
                    0 => {}
                    1 if kind.as_str() == "KeyError" => return self.repr_of(&args[0]),
                    1 => return self.str_of(&args[0]),
                    _ => return self.repr_of(&Value::Tuple(args.clone())),
                }
            }
        }
        // The same for a user exception class that doesn't define `__str__`.
        if let Value::Instance(i) = v {
            if let Some(args) = crate::value::exception_instance_args(i) {
                if self.find_method(&i.class, "__str__").is_none() {
                    match args.len() {
                        0 => {}
                        1 if crate::value::class_derives_from_keyerror(&i.class) => {
                            return self.repr_of(&args[0])
                        }
                        1 => return self.str_of(&args[0]),
                        _ => return self.repr_of(&Value::Tuple(args)),
                    }
                }
            }
        }
        if Self::is_container(v) {
            // `str(x)` and `repr(x)` agree for every container except a
            // frozen dict: CPython's `mappingproxy` delegates `__str__` to
            // the mapping it wraps, so only its `repr` names the proxy.
            return self.repr_of_depth_inner(v, 0, true);
        }
        // A bound method has no `__str__` of its own: `str(m)` is `repr(m)`,
        // which names the receiver — and that needs the interpreter, since
        // the receiver may have a user `__repr__`.
        if matches!(v, Value::BoundMethod { .. }) {
            return self.repr_of(v);
        }
        if let Some(r) = self.call_dunder0(v, "__str__")? {
            return require_str_return(r, "__str__");
        }
        if let Some(r) = self.call_dunder0(v, "__repr__")? {
            return require_str_return(r, "__repr__");
        }
        Ok(v.py_str())
    }

    /// `repr(v)` honouring a user `__repr__` on instances. Enum members
    /// flow through to `py_repr` → `instance_repr`, which renders the
    /// CPython `<Class.NAME: value>` form.
    pub fn repr_of(&mut self, v: &Value) -> Result<String, Unwind> {
        self.repr_of_depth(v, 0)
    }

    /// The name of the class a bound method was found on — CPython reports
    /// the *defining* class, so a `PosixPath`'s inherited `iterdir` is
    /// `Path.iterdir`.
    fn defining_class_name(&self, receiver: &Value, function: &Rc<Function>) -> Option<String> {
        fn walk(class: &Rc<Class>, function: &Rc<Function>) -> Option<String> {
            // The first class in the MRO whose own namespace holds this exact
            // function is where it was defined (an inherited method lives
            // only on its defining class).
            class_mro(class)
                .find(|c| c.methods.borrow().values().any(|m| Rc::ptr_eq(m, function)))
                .map(|c| c.name.clone())
        }
        match receiver {
            Value::Instance(i) => walk(&i.class, function),
            Value::Class(c) => walk(c, function),
            _ => None,
        }
    }

    /// Whether a value is a container whose elements must be rendered through
    /// the interpreter so user `__repr__` / `__str__` dunders dispatch.
    fn is_container(v: &Value) -> bool {
        matches!(
            v,
            Value::List(_) | Value::Tuple(_) | Value::Dict(_) | Value::Set(_)
        )
    }

    /// `repr(v)` with a recursion-depth guard. Containers render each element
    /// via `repr_of` (so user `__repr__` dunders dispatch on elements), with
    /// EXACT CPython formatting replicated from `Value::py_str`. Scalars and
    /// every other `Value` kind delegate to the existing dunder / `py_repr`
    /// path unchanged. A list or dict met again inside itself renders as
    /// `[...]` / `{...}` (CPython's `Py_ReprEnter`); nesting deeper than
    /// CPython's C recursion budget raises its `RecursionError`.
    fn repr_of_depth(&mut self, v: &Value, depth: usize) -> Result<String, Unwind> {
        self.repr_of_depth_inner(v, depth, false)
    }

    /// `unwrap_frozen` renders a frozen dict as the plain mapping it wraps —
    /// the `str()` form. It applies to this value only; nested values always
    /// render as reprs.
    fn repr_of_depth_inner(
        &mut self,
        v: &Value,
        depth: usize,
        unwrap_frozen: bool,
    ) -> Result<String, Unwind> {
        // `PyObject_Repr`'s `Py_EnterRecursiveCall`: CPython 3.13's C
        // budget runs out at this nesting depth below a module-level `repr`.
        const MAX_REPR_DEPTH: usize = 9998;
        if depth >= MAX_REPR_DEPTH
            || (self.stack_floor != 0 && crate::stack::stack_pointer() < self.stack_floor)
        {
            return Err(Unwind::Exception(VmException::new(
                "RecursionError",
                "maximum recursion depth exceeded while getting the repr of an object",
            )));
        }
        let active = match v {
            Value::List(l) => Some((Rc::as_ptr(l) as *const () as usize, "[...]")),
            Value::Dict(d) => Some((Rc::as_ptr(d) as *const () as usize, "{...}")),
            _ => None,
        };
        if let Some((addr, placeholder)) = active {
            if !self.repr_active.insert(addr) {
                return Ok(placeholder.to_owned());
            }
            let out = self.repr_container(v, depth, unwrap_frozen);
            self.repr_active.remove(&addr);
            return out;
        }
        self.repr_container(v, depth, unwrap_frozen)
    }

    fn repr_container(
        &mut self,
        v: &Value,
        depth: usize,
        unwrap_frozen: bool,
    ) -> Result<String, Unwind> {
        match v {
            // `<bound method Path.iterdir of PosixPath('/t')>` — the class
            // the method is *defined* on, and the receiver's own repr
            // (which may be a user `__repr__`, hence the interpreter).
            Value::BoundMethod { receiver, function } => {
                let owner = self
                    .defining_class_name(receiver, function)
                    .map(|c| format!("{c}."))
                    .unwrap_or_default();
                Ok(format!(
                    "<bound method {}{} of {}>",
                    owner,
                    function.name,
                    self.repr_of_depth(receiver, depth + 1)?
                ))
            }
            Value::List(l) => {
                // Clone the element handles out before recursing so the
                // RefCell borrow isn't held across `repr_of` calls (which
                // may themselves touch the same list, e.g. self-reference).
                let items: Vec<Value> = l.borrow().iter().cloned().collect();
                let mut s = String::from("[");
                for (i, elem) in items.iter().enumerate() {
                    if i > 0 {
                        s.push_str(", ");
                    }
                    s.push_str(&self.repr_of_depth(elem, depth + 1)?);
                }
                s.push(']');
                Ok(s)
            }
            Value::Tuple(t) => {
                if crate::value::is_slice_marker(t) {
                    return Ok(crate::value::slice_repr(t));
                }
                if crate::value::is_ellipsis_marker(t) {
                    return Ok("Ellipsis".to_owned());
                }
                let items: Vec<Value> = t.iter().cloned().collect();
                let mut s = String::from("(");
                for (i, elem) in items.iter().enumerate() {
                    if i > 0 {
                        s.push_str(", ");
                    }
                    s.push_str(&self.repr_of_depth(elem, depth + 1)?);
                }
                if items.len() == 1 {
                    s.push(',');
                }
                s.push(')');
                Ok(s)
            }
            Value::Dict(d) => {
                let is_frozen = d.frozen.get();
                // Frozen metadata lives outside user-visible container contents.
                let pairs: Vec<(HashKey, Value)> = d
                    .borrow()
                    .iter()
                    .map(|(k, val)| (k.clone(), val.clone()))
                    .collect();
                let wrap = is_frozen && !unwrap_frozen;
                let mut s = String::new();
                if wrap {
                    s.push_str("mappingproxy({");
                } else {
                    s.push('{');
                }
                for (i, (k, val)) in pairs.iter().enumerate() {
                    if i > 0 {
                        s.push_str(", ");
                    }
                    s.push_str(&self.repr_hashkey(k, depth + 1)?);
                    s.push_str(": ");
                    s.push_str(&self.repr_of_depth(val, depth + 1)?);
                }
                if wrap {
                    s.push_str("})");
                } else {
                    s.push('}');
                }
                Ok(s)
            }
            Value::Set(set) => {
                let is_frozen = set.frozen.get();
                // CPython's iteration order (see `pyset`), as `py_str`.
                let keys: Vec<HashKey> = set.borrow().iter().cloned().collect();
                if keys.is_empty() {
                    return Ok(if is_frozen {
                        "frozenset()".to_string()
                    } else {
                        "set()".to_string()
                    });
                }
                let mut parts: Vec<String> = Vec::with_capacity(keys.len());
                for k in &keys {
                    parts.push(self.repr_hashkey(k, depth + 1)?);
                }
                let body = parts.join(", ");
                Ok(if is_frozen {
                    format!("frozenset({{{body}}})")
                } else {
                    format!("{{{body}}}")
                })
            }
            // `repr(KeyError(obj))` shows each argument's own repr, which
            // may be a user `__repr__` (a group's `(message, subs)` too).
            Value::Exception { kind, args, .. } if !args.is_empty() => {
                let mut parts = Vec::with_capacity(args.len());
                for a in args.iter() {
                    parts.push(self.repr_of_depth(a, depth + 1)?);
                }
                Ok(format!("{kind}({})", parts.join(", ")))
            }
            Value::Instance(i)
                if crate::value::exception_instance_args(i).is_some()
                    && self.find_method(&i.class, "__repr__").is_none() =>
            {
                let args = crate::value::exception_instance_args(i).unwrap_or_default();
                let mut parts = Vec::with_capacity(args.len());
                for a in args.iter() {
                    parts.push(self.repr_of_depth(a, depth + 1)?);
                }
                Ok(format!("{}({})", i.class.name, parts.join(", ")))
            }
            // Scalars, instances (incl. enum members → `instance_repr`),
            // Result Ok/Err, etc. keep the existing dunder / `py_repr` path.
            _ => {
                if let Value::Int(n) = v {
                    crate::limits::check_int_to_str(n)?;
                }
                if let Some(r) = self.call_dunder0(v, "__repr__")? {
                    return require_str_return(r, "__repr__");
                }
                Ok(v.py_repr())
            }
        }
    }

    /// Render a `HashKey` (dict key / set element) to its CPython repr,
    /// recursing through `repr_of_depth` so user `__repr__` dunders dispatch
    /// on instance keys. `FrozenSet` keys keep the `frozenset({...})` wrapper
    /// that the plain `HashKey::into_value` round-trip would otherwise drop
    /// (it surfaces a frozenset as an untagged `Value::Set`).
    fn repr_hashkey(&mut self, k: &HashKey, depth: usize) -> Result<String, Unwind> {
        match k {
            HashKey::FrozenSet(items) => {
                if items.is_empty() {
                    return Ok("frozenset()".to_string());
                }
                // The members in the frozenset's own iteration order.
                let rebuilt: crate::pyset::PySet = items.iter().cloned().collect();
                let ordered: Vec<HashKey> = rebuilt.iter().cloned().collect();
                let mut parts: Vec<String> = Vec::with_capacity(ordered.len());
                for inner in &ordered {
                    parts.push(self.repr_hashkey(inner, depth + 1)?);
                }
                Ok(format!("frozenset({{{}}})", parts.join(", ")))
            }
            other => self.repr_of_depth(&other.clone().into_value(), depth),
        }
    }

    /// `ClassName.MEMBER` rendering for an enum member instance, matching
    /// CPython's default `str(Color.RED)` / `repr` (both `Color.RED`).
    fn enum_member_repr(&self, v: &Value) -> Option<String> {
        if !Self::is_enum_member(v) {
            return None;
        }
        // An enum class's own `__str__` wins (`re.RegexFlag`'s).
        if let Value::Instance(i) = v {
            if matches!(
                lookup_class_member(&i.class, "__str__"),
                Some((_, ClassMember::Method(_)))
            ) {
                return None;
            }
        }
        // Value-mixin members (`StrEnum` / `IntEnum` / `IntFlag`) stringify
        // through their value in CPython 3.11+ — `print(Status.ACTIVE)`
        // shows `active`, `print(Level.HIGH)` shows `2`.
        if crate::value::enum_str_is_value(v) {
            if let Some(value) = crate::value::enum_mixin_value(v) {
                return Some(value.py_str());
            }
        }
        if let Value::Instance(i) = v {
            match i.fields.borrow().get("_name_") {
                Some(Value::Str(name)) => return Some(format!("{}.{}", i.class.name, name)),
                // A nameless `Flag` pseudo-member (no bits set) prints as
                // `Perm(0)`.
                Some(Value::None) => {
                    if let Some(bits) = crate::value::flag_member_bits(v) {
                        return Some(format!("{}({bits})", i.class.name));
                    }
                }
                _ => {}
            }
        }
        None
    }

    // ── Operators ──────────────────────────────────────────────────────────

    pub fn binop(&mut self, l: &Value, op: Operator, r: &Value) -> Result<Value, Unwind> {
        use Operator::*;
        use Value::*;
        // Fast-path numeric combinations. Integer ops now use `BigInt`
        // (FINDINGS #19) so `2 ** 100`, `fib(99)`, and friends no longer
        // overflow — matching Python's arbitrary-precision semantics.
        match (l, op, r) {
            // Integer ops go through `VmInt`, which keeps values that fit `i64`
            // inline (`Small`) and only promotes to a heap `BigInt` on overflow
            // — so `i + 1` in a tight loop never allocates, while `2 ** 100`
            // and `fib(99)` still compute the exact arbitrary-precision result.
            (Int(a), Add, Int(b)) => return Ok(Int(a.add(b))),
            (Int(a), Sub, Int(b)) => return Ok(Int(a.sub(b))),
            (Int(a), Mult, Int(b)) => {
                // Only a product of two heap ints can be large enough to
                // exhaust memory; CPython raises `MemoryError` there.
                if let (VmInt::Big(_), VmInt::Big(_)) = (a, b) {
                    crate::limits::ensure_int_bits(a.bits() as u128 + b.bits() as u128, true)?;
                }
                return Ok(Int(a.mul(b)));
            }
            (Int(_), Div, Int(b)) if b.is_zero() => return Err(zero_division()),
            (Int(a), Div, Int(b)) => return int_true_div(a, b).map(Value::Float),
            (Int(_), FloorDiv, Int(b)) if b.is_zero() => return Err(zero_division_floor_mod()),
            (Int(a), FloorDiv, Int(b)) => return Ok(Int(a.div_floor(b))),
            (Int(_), Mod, Int(b)) if b.is_zero() => {
                return Err(zero_division_named("integer modulo by zero"))
            }
            (Int(a), Mod, Int(b)) => return Ok(Int(a.mod_floor(b))),
            (Int(a), Pow, Int(b)) => {
                if b.is_negative() {
                    // `0 ** -n` is a ZeroDivisionError in CPython, not `inf`.
                    if a.is_zero() {
                        return Err(zero_division_negative_power());
                    }
                    // CPython hands a negative exponent to `float.__pow__`,
                    // converting both operands (an over-large one raises).
                    let (af, bf) = (l.to_float()?, r.to_float()?);
                    return self.binop(&Value::Float(af), Pow, &Value::Float(bf));
                }
                return int_pow(a, b).map(Int);
            }
            // `bool & bool` / `|` / `^` stay `bool` in CPython (`True & False`
            // is `False`, not `0`); every other bool operand promotes to int.
            (Bool(a), BitOr, Bool(b)) => return Ok(Bool(a | b)),
            (Bool(a), BitAnd, Bool(b)) => return Ok(Bool(a & b)),
            (Bool(a), BitXor, Bool(b)) => return Ok(Bool(a ^ b)),
            (Int(a), BitOr, Int(b)) => return Ok(Int(a.bitor(b))),
            (Int(a), BitAnd, Int(b)) => return Ok(Int(a.bitand(b))),
            (Int(a), BitXor, Int(b)) => return Ok(Int(a.bitxor(b))),
            (Int(a), LShift, Int(b)) => {
                if b.is_negative() {
                    return Err(value_error("negative shift count"));
                }
                // `0 << n` is 0 whatever `n` is; any other result has
                // `shift` more bits than `a`, and CPython raises
                // `MemoryError` when that cannot be allocated.
                if a.is_zero() {
                    return Ok(Int(VmInt::from(0)));
                }
                // CPython counts the shift in 30-bit digits: a count whose
                // digit count overflows `Py_ssize_t` is an `OverflowError`,
                // anything smaller that cannot be allocated a `MemoryError`.
                if b.div_floor(&VmInt::from(30)).to_i64().is_none() {
                    return Err(Unwind::Exception(VmException::new(
                        "OverflowError",
                        "too many digits in integer",
                    )));
                }
                let shift = b.to_usize().ok_or_else(crate::limits::memory_error)?;
                crate::limits::ensure_int_bits(a.bits() as u128 + shift as u128, false)?;
                return Ok(Int(a.shl(shift)));
            }
            (Int(a), RShift, Int(b)) => {
                if b.is_negative() {
                    return Err(value_error("negative shift count"));
                }
                let shift = b.to_usize().unwrap_or(usize::MAX);
                return Ok(Int(a.shr(shift)));
            }

            (
                FloatData(crate::value::VmFloat { value: a, .. }),
                Add,
                FloatData(crate::value::VmFloat { value: b, .. }),
            ) => return Ok(Value::Float(a + b)),
            (
                FloatData(crate::value::VmFloat { value: a, .. }),
                Sub,
                FloatData(crate::value::VmFloat { value: b, .. }),
            ) => return Ok(Value::Float(a - b)),
            (
                FloatData(crate::value::VmFloat { value: a, .. }),
                Mult,
                FloatData(crate::value::VmFloat { value: b, .. }),
            ) => return Ok(Value::Float(a * b)),
            (
                FloatData(crate::value::VmFloat { value: a, .. }),
                Div,
                FloatData(crate::value::VmFloat { value: b, .. }),
            ) => {
                if *b == 0.0 {
                    return Err(zero_division_named("float division by zero"));
                }
                return Ok(Value::Float(a / b));
            }
            (FloatData(_), FloorDiv, FloatData(crate::value::VmFloat { value: b, .. }))
                if *b == 0.0 =>
            {
                return Err(zero_division_named("float floor division by zero"));
            }
            // Float `//` and `%` share CPython's `float_divmod`. `floor(a/b)`
            // is NOT equivalent: `7.0 / 0.1 == 70.00000000000001`, so
            // `(7.0 / 0.1).floor()` is 70.0 where CPython's fmod-based
            // algorithm gives 69.0. Likewise `%` must carry the divisor's sign
            // even on a zero result (`-3.0 % 3.0 == 0.0`, `7.0 % -7.0 == -0.0`).
            (
                FloatData(crate::value::VmFloat { value: a, .. }),
                FloorDiv,
                FloatData(crate::value::VmFloat { value: b, .. }),
            ) => return Ok(Value::Float(float_divmod(*a, *b).0)),
            (FloatData(_), Mod, FloatData(crate::value::VmFloat { value: b, .. })) if *b == 0.0 => {
                return Err(zero_division_named("float modulo by zero"))
            }
            (
                FloatData(crate::value::VmFloat { value: a, .. }),
                Mod,
                FloatData(crate::value::VmFloat { value: b, .. }),
            ) => return Ok(Value::Float(float_divmod(*a, *b).1)),
            (
                FloatData(crate::value::VmFloat { value: a, .. }),
                Pow,
                FloatData(crate::value::VmFloat { value: b, .. }),
            ) => {
                // `0.0 ** -n` is a ZeroDivisionError in CPython, not `inf`.
                if *a == 0.0 && *b < 0.0 {
                    return Err(zero_division_negative_power());
                }
                // A negative base raised to a non-integer power is complex in
                // Python (`(-8) ** (1/3)` → ~`1+1.732j`), not `nan`.
                if *a < 0.0 && b.fract() != 0.0 {
                    let r = (-a).powf(*b);
                    let theta = std::f64::consts::PI * b;
                    return Ok(Complex(r * theta.cos(), r * theta.sin()));
                }
                let result = a.powf(*b);
                // A finite power that overflows is `OverflowError: (34,
                // '<strerror(ERANGE)>')` in CPython (errno ERANGE).
                if result.is_infinite() && a.is_finite() && b.is_finite() {
                    return Err(Unwind::Exception(VmException::new(
                        "OverflowError",
                        format!("(34, '{}')", erange_message()),
                    )));
                }
                return Ok(Value::Float(result));
            }
            // Complex base raised to a non-negative integer power — repeated
            // multiplication for an exact result (`(1j) ** 2` → `-1+0j`),
            // matching CPython's special-casing of integer exponents.
            (Complex(ar, ai), Pow, Int(b)) if !b.is_negative() => {
                // Exponentiation by squaring — O(log exp), so a huge exponent
                // can't freeze the VM with an O(exp) loop (review: gemini).
                let mut exp = b.to_u32().ok_or_else(overflow)?;
                let (mut rr, mut ri) = (1.0f64, 0.0f64);
                let (mut br, mut bi) = (*ar, *ai);
                while exp > 0 {
                    if exp & 1 == 1 {
                        let nr = rr * br - ri * bi;
                        let ni = rr * bi + ri * br;
                        rr = nr;
                        ri = ni;
                    }
                    let nbr = br * br - bi * bi;
                    let nbi = 2.0 * br * bi;
                    br = nbr;
                    bi = nbi;
                    exp >>= 1;
                }
                return Ok(Complex(rr, ri));
            }
            _ => {}
        }

        // Mixed int/float — promote to float.
        if matches!(
            (l, r),
            (Int(_) | Bool(_), FloatData(_)) | (FloatData(_), Int(_) | Bool(_))
        ) {
            let a = l.to_float()?;
            let b = r.to_float()?;
            return self.binop(&Value::Float(a), op, &Value::Float(b));
        }
        // Bool ↔ Int.
        if matches!((l, r), (Bool(_), Int(_) | Bool(_)) | (Int(_), Bool(_))) {
            let a = VmInt::from(l.to_bigint()?);
            let b = VmInt::from(r.to_bigint()?);
            return self.binop(&Int(a), op, &Int(b));
        }

        // Complex arithmetic. Any operand being a `Complex` promotes a numeric
        // (int / float / bool) other operand to `Complex(_, 0.0)`. Supports
        // `+ - * /` (CPython raises for `//`, `%`, `**`-with-complex in the
        // ways we don't need here — those fall through to the dunder/error
        // path, matching "unsupported" for the unsupported ops).
        if matches!(l, Complex(..)) || matches!(r, Complex(..)) {
            let lc = value_as_complex(l);
            let rc = value_as_complex(r);
            if let (Some((ar, ai)), Some((br, bi))) = (lc, rc) {
                return complex_binop(op, ar, ai, br, bi);
            }
            // One side is complex, the other isn't numeric — fall through to
            // the dunder/error path below.
        }

        // printf-style `%` formatting: `"%.2f and %s" % (3.14, "x")`. The
        // checker already accepts `str % args`; the VM implements the
        // common conversions. A single non-tuple value is treated as one
        // positional argument.
        if let (Str(fmt), Mod, _) = (l, op, r) {
            // A mapping right operand feeds `%(key)s` conversions; anything
            // else is the positional sequence. A dict is *also* a valid
            // single positional value for `%s`, so it is passed as both and
            // the conversion decides.
            let values: Vec<Value> = match r {
                Tuple(t) => t.as_ref().clone(),
                other => vec![other.clone()],
            };
            let mapping: Option<Value> = match r {
                Dict(_) => Some(r.clone()),
                Instance(i) if self.find_method(&i.class, "__getitem__").is_some() => {
                    Some(r.clone())
                }
                // `None` is `Value::None` here (`use Value::*`), so the
                // absent case has to be spelled out.
                _ => Option::None,
            };
            let out = printf_format_with(self, fmt, &values, mapping.as_ref())?;
            // `"%s" % s` (and `"%(k)s" % {"k": s}`, or a width / precision /
            // ignored `#` that changes nothing) hands back `s` itself.
            let plain_s = |f: &str| {
                f.strip_prefix('%')
                    .and_then(|f| f.strip_suffix('s'))
                    .is_some_and(|spec| {
                        spec.chars()
                            .all(|c| c.is_ascii_digit() || matches!(c, '-' | '.' | '#'))
                    })
            };
            let sole = match (fmt.as_str(), values.as_slice()) {
                (f, [Str(v)]) if plain_s(f) => Some(v.clone()),
                _ => match (fmt.strip_prefix("%(").and_then(|f| f.split_once(')')), r) {
                    (Some((key, rest)), Dict(d)) if plain_s(&format!("%{rest}")) => {
                        match d.borrow().get(&HashKey::Str(Rc::new(key.to_owned()))) {
                            Some(Str(v)) => Some(v.clone()),
                            _ => Option::None,
                        }
                    }
                    _ => Option::None,
                },
            };
            return Ok(Str(match sole {
                Some(v) if *v == out => v,
                _ => Rc::new(out),
            }));
        }

        // PEP 461: bytes printf-style `%` formatting (`b"%d items" % 5`,
        // `b"%d-%s" % (5, b"x")`, `b"%b" % b"x"`). The checker accepts
        // `bytes % args`, so the VM must too. Format bytes are treated as
        // latin-1 (each byte ↔ one code point) so any byte sequence round-trips
        // through the shared `printf_format`, and a bytes argument is decoded
        // the same way so `%s`/`%b` splice its raw bytes rather than a `b'...'`
        // repr. The bytes-only `%b` conversion is rewritten to `%s` before
        // delegating (the shared formatter has no `b`), which is correct since
        // the bytes args are already latin-1 strings.
        if let (Bytes(fmt), Mod, _) = (l, op, r) {
            let values: Vec<Value> = match r {
                Tuple(t) => t.as_ref().clone(),
                other => vec![other.clone()],
            };
            let raw_fmt: String = fmt.iter().map(|&b| b as char).collect();
            let decoded_fmt = translate_bytes_format(&raw_fmt);
            let decoded_values: Vec<Value> = values
                .into_iter()
                .map(|v| match v {
                    Bytes(b) => Str(Rc::new(b.iter().map(|&x| x as char).collect::<String>())),
                    other => other,
                })
                .collect();
            let formatted = printf_format(self, &decoded_fmt, &decoded_values)?;
            let out: Vec<u8> = formatted.chars().map(|c| c as u32 as u8).collect();
            return Ok(Bytes(Rc::new(out)));
        }

        // Strings.
        if let (Str(a), Add, Str(b)) = (l, op, r) {
            // Adding `""` hands back the other operand itself, as in CPython.
            if b.is_empty() {
                return Ok(Str(a.clone()));
            }
            if a.is_empty() {
                return Ok(Str(b.clone()));
            }
            return Ok(Str(Rc::new(crate::limits::try_concat_str(a, b)?)));
        }
        // The length limit counts characters, as CPython's does; a result
        // that fits the limit but not memory is a `MemoryError`.
        if let (Str(a), Mult, Int(n)) | (Int(n), Mult, Str(a)) = (l, op, r) {
            let n = repeat_count_checked(
                a.chars().count(),
                n,
                repeated_too_long("repeated string is too long"),
            )?;
            if n == 1 {
                return Ok(Str(a.clone()));
            }
            return Ok(Str(Rc::new(crate::limits::try_repeat_str(a, n)?)));
        }

        // Bytes: concatenation (`b"a" + b"b"`) and repetition (`b"a" * 3`).
        if let (Bytes(a), Add, Bytes(b)) = (l, op, r) {
            return Ok(Bytes(Rc::new(crate::limits::try_concat_bytes(a, b)?)));
        }
        if let (Bytes(a), Mult, Int(n)) | (Int(n), Mult, Bytes(a)) = (l, op, r) {
            let n =
                repeat_count_checked(a.len(), n, repeated_too_long("repeated bytes are too long"))?;
            return Ok(Bytes(Rc::new(crate::limits::try_repeat_bytes(a, n)?)));
        }

        // Lists / tuples.
        if let (List(a), Add, List(b)) = (l, op, r) {
            let out = crate::limits::try_concat_items(&a.borrow(), &b.borrow())?;
            return Ok(List(Rc::new(RefCell::new(out))));
        }
        if let (Tuple(a), Add, Tuple(b)) = (l, op, r) {
            return Ok(Tuple(Rc::new(crate::limits::try_concat_items(a, b)?)));
        }
        // Repetition works in both operand orders (`[0] * 3` and `3 * [0]`),
        // and a `bool` count is an int (`True * [1] == [1]`), as in CPython.
        if matches!(op, Mult) {
            let (seq, n) = match (l, r) {
                (List(_) | Tuple(_), Int(n)) => (l, n.clone()),
                (List(_) | Tuple(_), Bool(b)) => (l, VmInt::from(i64::from(*b))),
                (Int(n), List(_) | Tuple(_)) => (r, n.clone()),
                (Bool(b), List(_) | Tuple(_)) => (r, VmInt::from(i64::from(*b))),
                _ => (l, VmInt::from(0)),
            };
            match seq {
                List(a) => {
                    let out = repeat_elements(&a.borrow(), &n)?;
                    return Ok(List(Rc::new(RefCell::new(out))));
                }
                Tuple(a) => {
                    let out = repeat_elements(a, &n)?;
                    return Ok(Tuple(Rc::new(out)));
                }
                _ => {}
            }
        }

        // Sets.
        // Set algebra over `set`s and the set-like dict views
        // (`dict.keys()` / `dict.items()`). `as_set_operand` returns the
        // operand's elements as a `HashSet<HashKey>` for any of those, so
        // `d1.keys() & d2.keys()`, `d.keys() - some_set`, etc. all work —
        // matching CPython, where keys/items views implement the set
        // operations (values views do not).
        // PEP 584: `d1 | d2` merges two dicts, right operand winning. This
        // has to precede the set-operand path, because a `dict` is a valid
        // set operand (its keys) and would otherwise merge into a *set*.
        if matches!(op, BitOr) {
            if let (Dict(a), Dict(b)) = (l, r) {
                let mut out = a.borrow().clone();
                for (k, v) in b.borrow().iter() {
                    out.insert(k.clone(), v.clone());
                }
                return Ok(Dict(Rc::new(crate::value::FrozenCell::new(out))));
            }
        }
        if matches!(op, BitOr | BitAnd | Sub | BitXor) {
            if let (Some(a), Some(b)) = (as_set_operand(l)?, as_set_operand(r)?) {
                // CPython's `set_or` / `set_intersection` / `set_difference` /
                // `set_symmetric_difference`, so the result's order is its.
                let out = match op {
                    BitOr => {
                        let mut out = a.copy();
                        out.merge(&b);
                        out
                    }
                    BitAnd => a.intersection(&b),
                    Sub => a.difference(&b),
                    BitXor => a.symmetric_difference(&b),
                    _ => unreachable!(),
                };
                // The result has the left operand's type when both are sets:
                // `frozenset | set` is a frozenset. A dict-view operand makes
                // `frozenset`'s slot decline, and the view's reflected one
                // builds a `set` (`frozenset | d.keys()` is a set).
                let frozen =
                    matches!(l, Set(s) if crate::builtins::set_is_frozen(s)) && matches!(r, Set(_));
                let cell = crate::value::FrozenCell::new(out);
                cell.frozen.set(frozen);
                return Ok(Set(Rc::new(cell)));
            }
        }

        // Operator overloading: dispatch to the left operand's dunder method,
        // falling back to the right operand's reflected dunder (`__radd__`).
        if let Some(dunder) = binop_dunder(op) {
            let mut declined = false;
            if let Value::Instance(i) = l {
                if let Some(m) = self.find_method(&i.class, dunder) {
                    let res = self.call_value(
                        Value::BoundMethod {
                            receiver: Box::new(l.clone()),
                            function: m,
                        },
                        vec![r.clone()],
                        &[],
                    )?;
                    if !crate::value::is_not_implemented(&res) {
                        return Ok(res);
                    }
                    declined = true;
                }
            }
            if let (Some(rdunder), Value::Instance(i)) = (binop_reflected_dunder(op), r) {
                if let Some(m) = self.find_method(&i.class, rdunder) {
                    let res = self.call_value(
                        Value::BoundMethod {
                            receiver: Box::new(r.clone()),
                            function: m,
                        },
                        vec![l.clone()],
                        &[],
                    )?;
                    if !crate::value::is_not_implemented(&res) {
                        return Ok(res);
                    }
                    declined = true;
                }
            }
            if declined {
                let op_text = match op {
                    Pow => "** or pow()",
                    other => other.as_str(),
                };
                return Err(type_error(format!(
                    "unsupported operand type(s) for {}: '{}' and '{}'",
                    op_text,
                    l.type_display_name(),
                    r.type_display_name()
                )));
            }
        }

        // `enum.Flag` / `enum.IntFlag` members combine into composite
        // pseudo-members — `Style.BOLD | Style.UNDERLINE` is a `Style`, and
        // so is `Perm.R | 1` for an `IntFlag` (CPython keeps the flag type
        // whenever the other operand is a plain int).
        if matches!(op, BitOr | BitAnd | BitXor) {
            let flag_operands = match (l, r) {
                // Two `IntFlag`s of different classes: the left one's
                // `__or__` takes the right as a plain int, as in CPython.
                (Value::Instance(li), Value::Instance(ri))
                    if Rc::ptr_eq(&li.class, &ri.class)
                        || (crate::value::is_int_flag_class(&li.class)
                            && crate::value::is_int_flag_class(&ri.class)) =>
                {
                    crate::value::flag_member_bits(l)
                        .zip(crate::value::flag_member_bits(r))
                        .map(|bits| (li.class.clone(), bits))
                }
                (Value::Instance(fi), Value::Int(n)) | (Value::Int(n), Value::Instance(fi))
                    if crate::value::is_int_flag_class(&fi.class) =>
                {
                    let flag = if matches!(l, Value::Instance(_)) {
                        l
                    } else {
                        r
                    };
                    crate::value::flag_member_bits(flag)
                        .zip(Some(n.to_bigint()))
                        .map(|bits| (fi.class.clone(), bits))
                }
                // `P.B | True` keeps the flag type; `True | P.B` is
                // `bool.__or__`'s plain int, handled below.
                (Value::Instance(fi), Value::Bool(b))
                    if crate::value::is_int_flag_class(&fi.class) =>
                {
                    crate::value::flag_member_bits(l)
                        .map(|bits| (fi.class.clone(), (bits, BigInt::from(*b as i64))))
                }
                _ => Option::None,
            };
            if let Some((class, (lb, rb))) = flag_operands {
                let bits = match op {
                    BitOr => lb | rb,
                    BitAnd => lb & rb,
                    _ => lb ^ rb,
                };
                // `IntFlag(value | other)`: a negative result goes through
                // the `KEEP` boundary like any other `IntFlag` value.
                if let Ok(bits) = Self::flag_normalise(&class, bits) {
                    return Ok(Self::flag_member_for(&class, bits));
                }
            }
        }

        // Value-mixin enum members (`StrEnum` / `IntEnum` / `IntFlag`)
        // participate in arithmetic / concatenation as their underlying
        // value (they're genuine str / int subclasses in CPython):
        // `Level.HIGH + 1`, `"x" + Status.ACTIVE`, `Perm.R | Perm.W`.
        {
            let lu = crate::value::enum_mixin_value(l);
            let ru = crate::value::enum_mixin_value(r);
            if lu.is_some() || ru.is_some() {
                let l2 = lu.unwrap_or_else(|| l.clone());
                let r2 = ru.unwrap_or_else(|| r.clone());
                return self.binop(&l2, op, &r2);
            }
        }

        // `int | str`, `A | None`: a runtime union of types (`types.UnionType`).
        let type_like = |v: &Value| match v {
            Native(n) => crate::builtins::is_builtin_type_name(n.name),
            Class(_) | None => true,
            _ => false,
        };
        if op == BitOr && type_like(l) && type_like(r) && !(matches!(l, None) && matches!(r, None))
        {
            let union = crate::builtins::descriptor_shim_class(self, "_union")?;
            return self.call_value(union, vec![l.clone(), r.clone()], &[]);
        }
        // CPython's wording differs for a few sequence operations.
        match (l, op, r) {
            (Str(_), Add, _) => {
                return Err(type_error(format!(
                    "can only concatenate str (not \"{}\") to str",
                    r.type_name()
                )))
            }
            (List(_), Add, _) => {
                return Err(type_error(format!(
                    "can only concatenate list (not \"{}\") to list",
                    r.type_name()
                )))
            }
            (Tuple(_), Add, _) => {
                return Err(type_error(format!(
                    "can only concatenate tuple (not \"{}\") to tuple",
                    r.type_name()
                )))
            }
            (Str(_) | Bytes(_) | List(_) | Tuple(_), Mult, other)
            | (other, Mult, Str(_) | Bytes(_) | List(_) | Tuple(_))
                if !matches!(other, Int(_) | Bool(_)) =>
            {
                return Err(type_error(format!(
                    "can't multiply sequence by non-int of type '{}'",
                    other.type_name()
                )))
            }
            _ => {}
        }
        let op_text = match op {
            Pow => "** or pow()",
            other => other.as_str(),
        };
        Err(type_error(format!(
            "unsupported operand type(s) for {}: '{}' and '{}'",
            op_text,
            l.type_display_name(),
            r.type_display_name()
        )))
    }

    fn unop(&mut self, op: UnaryOp, v: &Value) -> Result<Value, Unwind> {
        // Instance dunder dispatch first — `-x` / `+x` / `~x` on a user
        // class with `__neg__` / `__pos__` / `__invert__` (CPython parity;
        // the binary slots already dispatched but the unary ones didn't).
        if matches!(v, Value::Instance(_)) {
            let dunder = match op {
                UnaryOp::USub => Some("__neg__"),
                UnaryOp::UAdd => Some("__pos__"),
                UnaryOp::Invert => Some("__invert__"),
                UnaryOp::Not => None, // handled via is_truthy / __bool__ below
            };
            if let Some(name) = dunder {
                if let Some(r) = self.call_dunder0(v, name)? {
                    return Ok(r);
                }
            }
            // `~Perm.R` complements within the bits the flag's members
            // declare (CPython 3.11+); an `IntFlag` inverts through its
            // `KEEP` boundary, so unnamed bits are complemented too.
            if op == UnaryOp::Invert {
                if let (Some(bits), Value::Instance(inst)) = (crate::value::flag_member_bits(v), v)
                {
                    let mask =
                        Self::flag_mask(&Self::enum_members(&inst.class).unwrap_or_default());
                    let inverted = if crate::value::is_int_flag_class(&inst.class) {
                        Self::flag_normalise(&inst.class, !&bits).unwrap_or(&mask & !&bits)
                    } else {
                        &mask & !&bits
                    };
                    return Ok(Self::flag_member_for(&inst.class, inverted));
                }
            }
            // A value-mixin enum member (`IntEnum` / `IntFlag` / `StrEnum`)
            // IS its value in CPython, so `-Colour.RED` is `-1`. Unwrap and
            // retry, exactly as the comparison path does.
            if let Some(inner) = crate::value::enum_mixin_value(v) {
                return self.unop(op, &inner);
            }
        }
        match op {
            UnaryOp::Not => Ok(Value::Bool(!self.is_truthy(v)?)),
            UnaryOp::USub => match v {
                Value::Int(i) => Ok(Value::Int(-i)),
                Value::FloatData(crate::value::VmFloat { value: x, .. }) => Ok(Value::Float(-*x)),
                Value::Bool(b) => Ok(Value::Int(VmInt::from(-(*b as i64)))),
                Value::Complex(re, im) => Ok(Value::Complex(-*re, -*im)),
                _ => Err(type_error(format!(
                    "bad operand type for unary -: '{}'",
                    v.type_name()
                ))),
            },
            UnaryOp::UAdd => match v {
                Value::Int(_) | Value::FloatData(_) | Value::Complex(_, _) => Ok(v.clone()),
                Value::Bool(b) => Ok(Value::Int(VmInt::from(*b as i64))),
                _ => Err(type_error(format!(
                    "bad operand type for unary +: '{}'",
                    v.type_name()
                ))),
            },
            UnaryOp::Invert => match v {
                Value::Int(i) => Ok(Value::Int(!i)),
                Value::Bool(b) => Ok(Value::Int(VmInt::from(!(*b as i64)))),
                _ => Err(type_error(format!(
                    "bad operand type for unary ~: '{}'",
                    v.type_name()
                ))),
            },
        }
    }

    // ── Subscript / attribute / target assignment ──────────────────────────

    pub fn subscript(&mut self, target: &Value, key: &Value) -> Result<Value, Unwind> {
        // Slice marker?
        if let Value::Tuple(t) = key {
            if t.len() == 4 {
                if let Value::Str(tag) = &t[0] {
                    if tag.as_str() == "__slice__" {
                        let out = self.slice_target(target, &t[1], &t[2], &t[3])?;
                        // A whole forward slice of a `str` is the string
                        // itself (`s[:] is s`), as in CPython.
                        if let (Value::Str(whole), Value::Str(part)) = (target, &out) {
                            let unit_step = match &t[3] {
                                Value::None => true,
                                Value::Int(n) => *n == VmInt::from(1),
                                _ => false,
                            };
                            if unit_step && part.len() == whole.len() {
                                return Ok(Value::Str(whole.clone()));
                            }
                        }
                        return Ok(out);
                    }
                }
            }
        }
        // Honour a user `__index__` on the subscript key (e.g. `xs[idx]`
        // where `idx` is a class defining `__index__`).
        let key_owned;
        let key = match key {
            // A dict key is hashed as itself, never through `__index__`.
            Value::Instance(i)
                if !matches!(target, Value::Dict(_))
                    && self.find_method(&i.class, "__index__").is_some() =>
            {
                key_owned = self.call_dunder0(key, "__index__")?.unwrap_or(Value::None);
                &key_owned
            }
            // An `IntEnum` / `StrEnum` member *is* its value, so it indexes
            // and keys exactly as that value does.
            Value::Instance(_) if crate::value::enum_mixin_value(key).is_some() => {
                key_owned = crate::value::enum_mixin_value(key).expect("checked by the guard");
                &key_owned
            }
            _ => key,
        };
        match target {
            // `Color["RED"]` — enum member lookup by name.
            Value::Class(c) if Self::is_enum_class(c) => {
                let name = match key {
                    Value::Str(s) => s.as_str().to_owned(),
                    _ => {
                        return Err(crate::error::key_error_for(key));
                    }
                };
                self.enum_lookup_by_name(c, &name)
            }
            Value::List(l) => {
                let i = sequence_index(key, "list")?;
                let l = l.borrow();
                let idx = normalize_index(i, l.len())
                    .ok_or_else(|| index_error("list index out of range"))?;
                Ok(l[idx].clone())
            }
            // `range(...)[i]` — compute the i-th element arithmetically
            // (supports Python negative indexing).
            Value::Range { start, stop, step } => {
                let len = if *step > 0 {
                    ((stop - start).max(0) + step - 1) / step
                } else {
                    ((start - stop).max(0) - step - 1) / -step
                };
                let i = index_int(key)?;
                let idx = normalize_index(i, len as usize)
                    .ok_or_else(|| index_error("range object index out of range"))?;
                Ok(Value::Int(VmInt::from(start + idx as i64 * step)))
            }
            Value::Tuple(t) => {
                let i = sequence_index(key, "tuple")?;
                let idx = normalize_index(i, t.len())
                    .ok_or_else(|| index_error("tuple index out of range"))?;
                Ok(t[idx].clone())
            }
            Value::Str(s) => {
                let i = match key {
                    Value::Int(_) | Value::Bool(_) => index_int(key)?,
                    other => {
                        return Err(type_error(format!(
                            "string indices must be integers, not '{}'",
                            other.type_name()
                        )))
                    }
                };
                let idx = normalize_index(i, crate::strindex::char_len(s))
                    .ok_or_else(|| index_error("string index out of range"))?;
                let c = crate::strindex::char_at(s, idx)
                    .ok_or_else(|| index_error("string index out of range"))?;
                Ok(Value::Str(Rc::new(c.to_string())))
            }
            Value::Dict(d) => {
                // A plain `Value::Dict` has no associated class, so the
                // `__missing__` hook (mechanism #2) lives on the `Instance`
                // arm below — the builtins agent's `defaultdict` is an
                // Instance, not a bare Dict. A bare dict still raises KeyError.
                let k = self.dict_probe_key(d, key)?;
                d.borrow()
                    .get(&k)
                    .cloned()
                    .ok_or_else(|| crate::error::key_error_for(key))
            }
            Value::Bytes(b) => {
                let i = index_int(key)?;
                let idx = normalize_index(i, b.len())
                    .ok_or_else(|| index_error("bytes index out of range"))?;
                Ok(Value::Int(VmInt::from(b[idx] as i64)))
            }
            Value::Instance(i) => {
                // Missing-key hook (mechanism #2). The builtins agent's
                // `defaultdict` is an `Instance` whose class defines
                // `__missing__(self, key)`. CPython's contract: when a key
                // lookup misses, call `__missing__(key)`, STORE the returned
                // value under `key`, and return it. We model storage by
                // dispatching the instance's own `__setitem__` (if any), then
                // returning the produced default.
                //
                // Dispatch order, matching CPython's `dict.__getitem__`:
                //   1. `__getitem__(key)` — if it succeeds, return it.
                //   2. If `__getitem__` raised `KeyError` (or is absent) and
                //      `__missing__` exists, call `__missing__(key)`, store via
                //      `__setitem__(key, value)`, and return `value`.
                let getitem = self.find_method(&i.class, "__getitem__");
                let missing = self.find_method(&i.class, "__missing__");
                if let Some(m) = getitem {
                    let res = self.call_value(
                        Value::BoundMethod {
                            receiver: Box::new(target.clone()),
                            function: m,
                        },
                        vec![key.clone()],
                        &[],
                    );
                    match res {
                        Ok(v) => return Ok(v),
                        Err(Unwind::Exception(ref e))
                            if missing.is_some() && e.kind == "KeyError" =>
                        {
                            // fall through to __missing__ below
                        }
                        Err(e) => return Err(e),
                    }
                }
                if let Some(m) = missing {
                    // `dict.__getitem__` returns whatever `__missing__` gives
                    // back and stores nothing itself — `defaultdict.__missing__`
                    // is what inserts the default, `Counter.__missing__`
                    // deliberately does not.
                    let value = self.call_value(
                        Value::BoundMethod {
                            receiver: Box::new(target.clone()),
                            function: m,
                        },
                        vec![key.clone()],
                        &[],
                    )?;
                    return Ok(value);
                }
                // A value-mixin enum member subscripts as its value does.
                if let Some(inner) = crate::value::enum_mixin_value(target) {
                    return self.subscript(&inner, key);
                }
                // `m[1]` / `m["name"]` on an `re.Match`, whose methods are
                // natives on the instance.
                if i.class.name == "Match" {
                    let group = i.fields.borrow().get("__getitem__").cloned();
                    if let Some(group @ Value::Native(_)) = group {
                        return self.call_value(group, vec![key.clone()], &[]);
                    }
                }
                Err(type_error(format!(
                    "'{}' object is not subscriptable",
                    target.type_display_name()
                )))
            }
            // `list[int]` / `dict[str, int]`: a `types.GenericAlias` —
            // callable, printed `list[int]`.
            Value::Native(n)
                if matches!(
                    n.name,
                    "list" | "dict" | "set" | "frozenset" | "tuple" | "type"
                ) =>
            {
                let args = match key {
                    Value::Tuple(t) => Value::Tuple(t.clone()),
                    other => Value::Tuple(Rc::new(vec![other.clone()])),
                };
                let alias = crate::builtins::descriptor_shim_class(self, "_GenericAlias")?;
                self.call_value(alias, vec![target.clone(), args], &[])
            }
            // `Optional[int]`, `Generic[T]`, `Callable[[int], str]`: the
            // VM's `typing` forms are inert stand-ins, and so are their
            // subscriptions (annotations and bases only read them).
            Value::Native(n) if crate::builtins::is_typing_form(n.name) => {
                crate::builtins::typing_subscript(self, target, n.name, key)
            }
            // `Box[int]` on a generic class: CPython's `typing` generic
            // alias (callable, printed `__main__.Box[int]`, usable as a
            // base). A class's own `__class_getitem__` wins; any other
            // class is not subscriptable.
            Value::Class(c) => {
                if let Some(m) = self.find_method(c, "__class_getitem__") {
                    let mut args = vec![target.clone(), key.clone()];
                    if m.is_static {
                        args.remove(0);
                    }
                    return self.call_function(&m, args, &[], None);
                }
                // The `collections.abc` classes and their subclasses are
                // generic (`Sequence[int]`, `class Stack(Sequence[int])`).
                let generic = c.class_attrs.borrow().contains_key("__type_params__")
                    || crate::value::class_flag(c, "__typhon_generic__", false)
                    || class_mro(c).any(|k| {
                        matches!(k.class_attrs.borrow().get("__typhon_shim_module__"),
                            Some(Value::Str(m)) if m.as_str() == "collections.abc")
                    });
                if !generic {
                    return Err(type_error(format!(
                        "type '{}' is not subscriptable",
                        c.name
                    )));
                }
                let args = match key {
                    Value::Tuple(t) => Value::Tuple(t.clone()),
                    other => Value::Tuple(Rc::new(vec![other.clone()])),
                };
                let alias = crate::builtins::descriptor_shim_class(self, "_GenericAlias")?;
                self.call_value(alias, vec![target.clone(), args], &[])
            }
            other => Err(type_error(format!(
                "'{}' object is not subscriptable",
                other.type_display_name()
            ))),
        }
    }

    fn slice_target(
        &mut self,
        target: &Value,
        lower: &Value,
        upper: &Value,
        step: &Value,
    ) -> Result<Value, Unwind> {
        // A user `__getitem__` receives the slice object.
        if let Value::Instance(inst) = target {
            if let Some(m) = self.find_method(&inst.class, "__getitem__") {
                let marker = Value::Tuple(Rc::new(vec![
                    Value::Str(Rc::new("__slice__".into())),
                    lower.clone(),
                    upper.clone(),
                    step.clone(),
                ]));
                return self.call_value(
                    Value::BoundMethod {
                        receiver: Box::new(target.clone()),
                        function: m,
                    },
                    vec![marker],
                    &[],
                );
            }
        }
        let len = match target {
            Value::List(l) => l.borrow().len(),
            Value::Tuple(t) => t.len(),
            Value::Str(s) => crate::strindex::char_len(s),
            Value::Bytes(b) => b.len(),
            _ => {
                return Err(type_error(format!(
                    "'{}' object is not subscriptable",
                    target.type_name()
                )))
            }
        };
        let step_i = match step {
            Value::None => 1,
            v => slice_bound(v)?,
        };
        if step_i == 0 {
            return Err(value_error("slice step cannot be zero"));
        }
        let (start, stop, step_i) = compute_slice(lower, upper, step_i, len)?;
        // A contiguous substring is cut by offset, not by listing indices.
        if let (Value::Str(s), 1) = (target, step_i) {
            let (start, stop) = (start.max(0) as usize, stop.max(0) as usize);
            return Ok(Value::Str(Rc::new(if start >= stop {
                String::new()
            } else {
                crate::strindex::char_range(s, start, stop)
            })));
        }
        let mut indices: Vec<usize> = Vec::new();
        if step_i > 0 {
            let mut idx = start;
            while idx < stop {
                if idx >= 0 {
                    indices.push(idx as usize);
                }
                idx += step_i;
            }
        } else {
            let mut idx = start;
            while idx > stop {
                if idx >= 0 {
                    indices.push(idx as usize);
                }
                idx += step_i;
            }
        }
        match target {
            Value::List(l) => {
                let l = l.borrow();
                let v: Vec<Value> = indices
                    .into_iter()
                    .filter_map(|i| l.get(i).cloned())
                    .collect();
                Ok(Value::List(Rc::new(RefCell::new(v))))
            }
            Value::Tuple(t) => {
                let v: Vec<Value> = indices
                    .into_iter()
                    .filter_map(|i| t.get(i).cloned())
                    .collect();
                Ok(Value::Tuple(Rc::new(v)))
            }
            Value::Str(s) => {
                let chars: Vec<char> = s.chars().collect();
                let out: String = indices.into_iter().filter_map(|i| chars.get(i)).collect();
                Ok(Value::Str(Rc::new(out)))
            }
            Value::Bytes(b) => {
                let out: Vec<u8> = indices
                    .into_iter()
                    .filter_map(|i| b.get(i).copied())
                    .collect();
                Ok(Value::Bytes(Rc::new(out)))
            }
            _ => unreachable!(),
        }
    }

    fn del_subscript(&mut self, target: &Value, key: &Value) -> Result<(), Unwind> {
        // A user `__delitem__` receives the key exactly as written, a slice
        // included (the `bytearray` shim's slice delete), so it has to come
        // before the list-only slice dispatch below.
        if let Value::Instance(i) = target {
            if let Some(m) = self.find_method(&i.class, "__delitem__") {
                self.call_value(
                    Value::BoundMethod {
                        receiver: Box::new(target.clone()),
                        function: m,
                    },
                    vec![key.clone()],
                    &[],
                )?;
                return Ok(());
            }
        }
        // Slice deletion: `del lst[i:j]` / `del lst[::2]`.
        if let Value::Tuple(t) = key {
            if t.len() == 4 {
                if let Value::Str(tag) = &t[0] {
                    if tag.as_str() == "__slice__" {
                        return self.del_slice(target, &t[1], &t[2], &t[3]);
                    }
                }
            }
        }
        // Honour a user `__index__` on a sequence index (a dict key is
        // hashed as itself).
        let key_owned;
        let key = match key {
            Value::Instance(i)
                if !matches!(target, Value::Dict(_))
                    && self.find_method(&i.class, "__index__").is_some() =>
            {
                key_owned = self.call_dunder0(key, "__index__")?.unwrap_or(Value::None);
                &key_owned
            }
            _ => key,
        };
        match target {
            Value::List(l) => {
                let i = key.to_int()?;
                let mut l = l.borrow_mut();
                let idx = normalize_index(i, l.len())
                    .ok_or_else(|| index_error("list index out of range"))?;
                l.remove(idx);
                Ok(())
            }
            Value::Dict(d) => {
                if crate::builtins::dict_is_frozen(d) {
                    return Err(type_error(
                        "'mappingproxy' object does not support item deletion",
                    ));
                }
                let k = self.dict_probe_key(d, key)?;
                // Removal keeps the rest in insertion order, as `del d[k]`
                // does.
                d.borrow_mut()
                    .remove(&k)
                    .map(|_| ())
                    .ok_or_else(|| crate::error::key_error_for(key))
            }
            // An instance without `__delitem__` (handled above).
            Value::Instance(i) => Err(type_error(format!(
                "'{}' object does not support item deletion",
                i.class.name
            ))),
            _ => Err(type_error("delete on unsupported target")),
        }
    }

    /// `del lst[i:j]` / `del lst[i:j:k]` — removes the selected indices from a
    /// list (in descending order so earlier removals don't shift later ones).
    fn del_slice(
        &mut self,
        target: &Value,
        lower: &Value,
        upper: &Value,
        step: &Value,
    ) -> Result<(), Unwind> {
        match target {
            Value::List(l) => {
                let len = l.borrow().len();
                let step_i = match step {
                    Value::None => 1,
                    v => v.to_int()?,
                };
                if step_i == 0 {
                    return Err(value_error("slice step cannot be zero"));
                }
                let (start, stop, step_i) = compute_slice(lower, upper, step_i, len)?;
                let mut indices: Vec<usize> = Vec::new();
                let mut idx = start;
                if step_i > 0 {
                    while idx < stop {
                        if idx >= 0 {
                            indices.push(idx as usize);
                        }
                        idx += step_i;
                    }
                } else {
                    while idx > stop {
                        if idx >= 0 {
                            indices.push(idx as usize);
                        }
                        idx += step_i;
                    }
                }
                indices.sort_unstable();
                indices.dedup();
                let mut l = l.borrow_mut();
                for &i in indices.iter().rev() {
                    if i < l.len() {
                        l.remove(i);
                    }
                }
                Ok(())
            }
            _ => Err(type_error(format!(
                "'{}' object does not support slice deletion",
                target.type_name()
            ))),
        }
    }

    /// The descriptor protocol for an *object* stored as a class attribute:
    /// read through an instance or the class, its type's `__get__(obj,
    /// owner)` produces the value (`obj` is `None` on class access).
    /// Functions, `@property` and `@classmethod` have their own paths; this
    /// is what `functools.partialmethod` / `singledispatchmethod` and any
    /// hand-written descriptor rely on. `Ok(None)` when `v` is not one.
    fn descriptor_get(
        &mut self,
        v: &Value,
        obj: Option<Value>,
        owner: &Rc<Class>,
    ) -> Result<Option<Value>, Unwind> {
        let Value::Instance(descriptor) = v else {
            return Ok(None);
        };
        let Some(get) = self.find_method(&descriptor.class, "__get__") else {
            return Ok(None);
        };
        let bound = self.call_value(
            Value::BoundMethod {
                receiver: Box::new(v.clone()),
                function: get,
            },
            vec![obj.unwrap_or(Value::None), Value::Class(owner.clone())],
            &[],
        )?;
        Ok(Some(bound))
    }

    pub fn get_attr(&mut self, value: &Value, attr: &str) -> Result<Value, Unwind> {
        // `slice.start` / `.stop` / `.step` / `.indices(n)`.
        if let Value::Tuple(t) = value {
            if crate::value::is_slice_marker(t) {
                return match attr {
                    "start" => Ok(t[1].clone()),
                    "stop" => Ok(t[2].clone()),
                    "step" => Ok(t[3].clone()),
                    "indices" => {
                        let parts = t.clone();
                        Ok(Value::Native(Rc::new(NativeFn::new(
                            "indices",
                            move |_i, args| {
                                let n = args
                                    .first()
                                    .ok_or_else(|| {
                                        type_error("indices() takes exactly one argument")
                                    })?
                                    .to_int()?;
                                if n < 0 {
                                    return Err(crate::error::value_error(
                                        "length should not be negative",
                                    ));
                                }
                                let (start, stop, step) = slice_indices(&parts, n)?;
                                Ok(Value::Tuple(Rc::new(vec![
                                    Value::Int(VmInt::from(start)),
                                    Value::Int(VmInt::from(stop)),
                                    Value::Int(VmInt::from(step)),
                                ])))
                            },
                        ))))
                    }
                    _ => Err(attribute_error(format!(
                        "'slice' object has no attribute '{attr}'"
                    ))),
                };
            }
        }
        // `complex` exposes `.real` / `.imag` / `.conjugate()` (FINDINGS: complex
        // ctor shim). Components are floats, matching CPython.
        if let Value::Complex(re, im) = value {
            match attr {
                "real" => return Ok(Value::Float(*re)),
                "imag" => return Ok(Value::Float(*im)),
                "conjugate" => {
                    let (re, im) = (*re, *im);
                    return Ok(Value::Native(Rc::new(NativeFn::new(
                        "conjugate",
                        move |_i, _args| Ok(Value::Complex(re, -im)),
                    ))));
                }
                _ => {}
            }
        }
        // PEP 3134 chaining slots. CPython keeps `__cause__` / `__context__`
        // out of an exception's `__dict__`, and both exception shapes (a
        // built-in `Value::Exception` and a user exception `Instance`) answer
        // them, so they are resolved before the per-shape attribute paths.
        if matches!(attr, "__cause__" | "__context__" | "__suppress_context__") {
            if let Some(v) = crate::value::exception_chain_attr(value, attr) {
                return Ok(v);
            }
        }
        // `x.__class__` is an *attribute*, not a method: `(1 + 2).__class__`
        // is the `int` type object. Returning a bound method made
        // `(1 + 2).__class__.__name__` read `"method"`.
        if attr == "__class__" {
            if let Value::Instance(inst) = value {
                return Ok(Value::Class(inst.class.clone()));
            }
            if !matches!(value, Value::Class(_) | Value::Module(_)) {
                return Ok(crate::builtins::make_builtin_type(value.type_name()));
            }
        }
        // `int` / `float` carry the `numbers` tower's read-only components.
        // `int` is exactly its own numerator over 1; `float` has no
        // numerator/denominator, matching CPython.
        match (value, attr) {
            (Value::Int(i), "real") => return Ok(Value::Int(i.clone())),
            (Value::Int(i), "numerator") => return Ok(Value::Int(i.clone())),
            (Value::Int(_), "imag") => return Ok(Value::Int(crate::value::VmInt::from(0))),
            (Value::Int(_), "denominator") => return Ok(Value::Int(crate::value::VmInt::from(1))),
            (Value::Bool(b), "real") | (Value::Bool(b), "numerator") => {
                return Ok(Value::Int(crate::value::VmInt::from(i64::from(*b))))
            }
            (Value::Bool(_), "imag") => return Ok(Value::Int(crate::value::VmInt::from(0))),
            (Value::Bool(_), "denominator") => return Ok(Value::Int(crate::value::VmInt::from(1))),
            (Value::FloatData(crate::value::VmFloat { value: x, .. }), "real") => {
                return Ok(Value::Float(*x))
            }
            (Value::FloatData(_), "imag") => return Ok(Value::Float(0.0)),
            _ => {}
        }
        // Try instance fields first, then class methods.
        match value {
            Value::Instance(inst) => {
                if let Some(v) = inst.fields.borrow().get(attr) {
                    return Ok(v.clone());
                }
                // `@property` getters are invoked on read, not returned as a
                // method. A `@cached_property` additionally stores its first
                // result as an instance attribute, so later reads (and
                // `vars(obj)`) see the cached value — `functools.cached_property`
                // semantics.
                if inst.class.properties.borrow().contains(attr) {
                    if let Some(m) = self.find_method(&inst.class, attr) {
                        let result = self.call_value(
                            Value::BoundMethod {
                                receiver: Box::new(value.clone()),
                                function: m,
                            },
                            vec![],
                            &[],
                        )?;
                        let cached = inst
                            .class
                            .class_attrs
                            .borrow()
                            .contains_key(&format!("__typhon_cached_prop__{attr}"));
                        if cached {
                            inst.fields
                                .borrow_mut()
                                .insert(attr.to_owned(), result.clone());
                        }
                        return Ok(result);
                    }
                }
                if let Some(m) = self.find_method(&inst.class, attr) {
                    // `@staticmethod` takes no implicit receiver: read it raw.
                    if m.is_static {
                        return Ok(Value::Function(m));
                    }
                    // `@classmethod` binds the class object as `cls`, not the instance.
                    let receiver =
                        if m.is_classmethod || inst.class.classmethods.borrow().contains(attr) {
                            Box::new(Value::Class(inst.class.clone()))
                        } else {
                            Box::new(value.clone())
                        };
                    return Ok(Value::BoundMethod {
                        receiver,
                        function: m,
                    });
                }
                // Pydantic `model` instances expose `model_dump()` →
                // dict-of-fields and `model_dump_json()` → JSON string.
                if attr == "model_dump" || attr == "model_dump_json" {
                    let inst = inst.clone();
                    let as_json = attr == "model_dump_json";
                    let nf = NativeFn::new("model_dump", move |_i, _args| {
                        let mut map: DictMap = DictMap::new();
                        let fields = inst.fields.borrow();
                        for field in &inst.class.fields {
                            if let Some(v) = fields.get(&field.name) {
                                map.insert(
                                    HashKey::Str(Rc::new(field.name.clone())),
                                    model_dump_value(v),
                                );
                            }
                        }
                        let dict = Value::Dict(Rc::new(crate::value::FrozenCell::new(map)));
                        if as_json {
                            Ok(Value::Str(Rc::new(crate::builtins::json_dumps_model(
                                &dict,
                            )?)))
                        } else {
                            Ok(dict)
                        }
                    });
                    return Ok(Value::Native(Rc::new(nf)));
                }
                // Fall back to class-level attributes (ClassVar / plain-class
                // constants) — `instance.K` reads `type(instance).K`. A
                // *function* stored as a class attribute is a descriptor in
                // CPython: reading it through an instance binds `self`. This
                // is how cross-module `extend Foo:` methods (lowered to
                // `Foo.m = __typhon_extend_Foo__m`) dispatch.
                // A dataclass's generated method hides an inherited one,
                // whether the base bound it with `def` or as an attribute.
                if let Some(m) = self.generated_dunder(&inst.class, attr, Some(value.clone())) {
                    return Ok(m);
                }
                let class_attr = class_attr_via_mro(&inst.class, attr);
                if let Some(v) = class_attr {
                    if !is_enum_sentinel(attr) {
                        if let Value::Function(f) = &v {
                            // `@staticmethod` extension, or a builtin
                            // function (not a descriptor): no receiver bound.
                            if f.is_static || (f.c_builtin.get() && !f.is_classmethod) {
                                return Ok(Value::Function(f.clone()));
                            }
                            let receiver = if f.is_classmethod {
                                Box::new(Value::Class(inst.class.clone()))
                            } else {
                                Box::new(value.clone())
                            };
                            return Ok(Value::BoundMethod {
                                receiver,
                                function: f.clone(),
                            });
                        }
                        if let Some(bound) =
                            self.descriptor_get(&v, Some(value.clone()), &inst.class)?
                        {
                            return Ok(bound);
                        }
                        return Ok(v);
                    }
                }
                // Last resort: a user `__getattr__(self, name)` resolves
                // otherwise-missing attributes (CPython protocol).
                if attr != "__getattr__" {
                    if let Some(m) = self.find_method(&inst.class, "__getattr__") {
                        return self.call_value(
                            Value::BoundMethod {
                                receiver: Box::new(value.clone()),
                                function: m,
                            },
                            vec![Value::Str(Rc::new(attr.to_owned()))],
                            &[],
                        );
                    }
                }
                // An `IntEnum` / `IntFlag` / `StrEnum` member inherits its
                // mixin's methods in CPython, so `IntE.ONE.bit_length()` and
                // `StrE.X.upper()` resolve through the underlying value.
                if let Some(inner) = crate::value::enum_mixin_value(value) {
                    return self.get_attr(&inner, attr);
                }
                Err(attribute_error(format!(
                    "'{}' object has no attribute '{}'",
                    inst.class.name, attr
                )))
            }
            Value::Class(class) => {
                // `Cls.__name__` / `type(x).__name__`.
                if attr == "__name__" {
                    return Ok(Value::Str(self.intern_str(&class.name)));
                }
                if attr == "__qualname__" {
                    return Ok(Value::Str(class.effective_qualname()));
                }
                // `Cls.__mro__` — the C3 linearisation, ending in `object`.
                if attr == "__mro__" || attr == "__bases__" {
                    return Ok(self.class_mro_or_bases(class, attr == "__mro__"));
                }
                // `Cls.__dict__` — the class's own namespace, read-only (a
                // snapshot `mappingproxy`; the VM's `__typhon_*` records
                // are not part of it).
                if attr == "__dict__" && !class.class_attrs.borrow().contains_key("__dict__") {
                    let mut map: DictMap = DictMap::new();
                    if let Some(Value::Str(m)) = class.class_attrs.borrow().get("__typhon_module__")
                    {
                        map.insert(
                            HashKey::Str(Rc::new("__module__".into())),
                            Value::Str(m.clone()),
                        );
                    }
                    for (k, f) in class.methods.borrow().iter() {
                        map.insert(HashKey::Str(Rc::new(k.clone())), Value::Function(f.clone()));
                    }
                    for (k, v) in class.class_attrs.borrow().iter() {
                        if !k.starts_with("__typhon_") {
                            map.insert(HashKey::Str(Rc::new(k.clone())), v.clone());
                        }
                    }
                    let doc = class
                        .class_attrs
                        .borrow()
                        .get("__typhon_doc__")
                        .cloned()
                        .unwrap_or(Value::None);
                    map.insert(HashKey::Str(Rc::new("__doc__".into())), doc);
                    let d = Rc::new(crate::value::FrozenCell::new(map));
                    d.frozen.set(true);
                    return Ok(Value::Dict(d));
                }
                // `Abc.__abstractmethods__`: the names still abstract, as a
                // frozenset (only an ABC class carries it).
                if attr == "__abstractmethods__" && crate::builtins::is_abc_class(class) {
                    let names: Vec<Value> = abstract_set(class)
                        .into_iter()
                        .map(|n| Value::Str(Rc::new(n)))
                        .collect();
                    let set = self.set_from_value(Value::List(Rc::new(RefCell::new(names))))?;
                    return Ok(Value::Set(Rc::new(crate::value::FrozenCell::frozen(set))));
                }
                // `Color.__members__`: every member name, aliases included,
                // in definition order (a read-only mapping).
                if attr == "__members__" && Self::is_enum_class(class) {
                    let mut map: DictMap = DictMap::new();
                    let attrs = class.class_attrs.borrow();
                    if let Some(Value::Tuple(names)) = attrs.get("__typhon_enum_names__") {
                        for n in names.iter() {
                            let key = n.py_str();
                            if let Some(m @ Value::Instance(_)) = attrs.get(&key) {
                                map.insert(HashKey::Str(Rc::new(key)), m.clone());
                            }
                        }
                    }
                    let d = Rc::new(crate::value::FrozenCell::new(map));
                    d.frozen.set(true);
                    return Ok(Value::Dict(d));
                }
                // `Cls.__type_params__` — the PEP 695 parameter objects, or
                // the empty tuple for a class that has none.
                if attr == "__type_params__" {
                    return Ok(class
                        .class_attrs
                        .borrow()
                        .get("__type_params__")
                        .cloned()
                        .unwrap_or_else(|| Value::Tuple(Rc::new(Vec::new()))));
                }
                // `Cls.__doc__` — the class body's leading string literal,
                // recorded at class creation, or `None`.
                if attr == "__doc__" {
                    return Ok(class
                        .class_attrs
                        .borrow()
                        .get("__typhon_doc__")
                        .cloned()
                        .unwrap_or(Value::None));
                }
                // `object.__setattr__(obj, name, value)` — the raw attribute
                // store that bypasses a user `__setattr__` (how a class that
                // overrides `__setattr__` initialises its own fields).
                let builtin_object = crate::value::is_builtin_object(class);
                if builtin_object && attr == "__setattr__" {
                    return Ok(Value::Native(Rc::new(NativeFn::new(
                        "object.__setattr__",
                        |i, args| {
                            let [obj, name, val] = <[Value; 3]>::try_from(args).map_err(|_| {
                                type_error("object.__setattr__() takes exactly 3 arguments")
                            })?;
                            i.set_attr_raw(&obj, &name.py_str(), val)?;
                            Ok(Value::None)
                        },
                    ))));
                }
                // `object.__new__(cls)` — a bare instance, no `__init__` run
                // (how `copy` rebuilds an object).
                if builtin_object && attr == "__new__" {
                    return Ok(Value::Native(Rc::new(NativeFn::new(
                        "object.__new__",
                        |i, args| match args.first() {
                            Some(Value::Class(c)) if crate::builtins::is_builtin_type_class(c) => {
                                Err(type_error(format!(
                                    "object.__new__({0}) is not safe, use {0}.__new__()",
                                    c.name
                                )))
                            }
                            Some(Value::Native(n))
                                if crate::builtins::is_builtin_type_name(n.name)
                                    || builtin_exc_mro(n.name).is_some() =>
                            {
                                Err(type_error(format!(
                                    "object.__new__({0}) is not safe, use {0}.__new__()",
                                    n.name
                                )))
                            }
                            // Extra arguments are an error unless the class
                            // has its own `__init__` to take them and keeps
                            // `object.__new__` (CPython's `excess_args` rule).
                            Some(Value::Class(c))
                                if args.len() > 1 && i.find_method(c, "__new__").is_some() =>
                            {
                                Err(type_error(
                                    "object.__new__() takes exactly one argument \
                                     (the type to instantiate)",
                                ))
                            }
                            Some(Value::Class(c))
                                if args.len() > 1
                                    && !c.is_exception
                                    && i.find_method(c, "__init__").is_none()
                                    && !class_has_generated_init(c) =>
                            {
                                Err(type_error(format!("{}() takes no arguments", c.name)))
                            }
                            Some(Value::Class(c)) => Ok(Value::Instance(Rc::new(Instance {
                                class: c.clone(),
                                fields: RefCell::new(crate::value::FieldMap::new()),
                                chain: RefCell::new(None),
                            }))),
                            Some(other) => Err(type_error(format!(
                                "object.__new__(X): X is not a type object ({})",
                                other.type_name()
                            ))),
                            None => Err(type_error("object.__new__(): not enough arguments")),
                        },
                    ))));
                }
                if builtin_object && attr == "__delattr__" {
                    return Ok(Value::Native(Rc::new(NativeFn::new(
                        "object.__delattr__",
                        |i, args| {
                            let [obj, name] = <[Value; 2]>::try_from(args).map_err(|_| {
                                type_error("object.__delattr__() takes exactly 2 arguments")
                            })?;
                            i.del_attr_raw(&obj, &name.py_str())?;
                            Ok(Value::None)
                        },
                    ))));
                }
                if builtin_object && attr == "__getattribute__" {
                    return Ok(Value::Native(Rc::new(NativeFn::new(
                        "object.__getattribute__",
                        |i, args| {
                            let [obj, name] = <[Value; 2]>::try_from(args).map_err(|_| {
                                type_error("object.__getattribute__() takes exactly 2 arguments")
                            })?;
                            i.get_attr(&obj, &name.py_str())
                        },
                    ))));
                }
                let member = match lookup_class_member(class, attr) {
                    Some((owner, _)) if dataclass_shadows(class, &owner, attr) => None,
                    found => found,
                };
                match member {
                    Some((_, ClassMember::Attr(v))) => {
                        // A function stored as a class attribute with
                        // `@classmethod` binds the class it is read through.
                        if let Value::Function(f) = &v {
                            if f.is_classmethod {
                                return Ok(Value::BoundMethod {
                                    receiver: Box::new(value.clone()),
                                    function: f.clone(),
                                });
                            }
                        }
                        if let Some(bound) = self.descriptor_get(&v, None, class)? {
                            return Ok(bound);
                        }
                        return Ok(v);
                    }
                    Some((_, ClassMember::Method(m))) => {
                        // `@classmethod` accessed on the class binds `cls` to
                        // the class it is read through (a subclass included).
                        if m.is_classmethod || class.classmethods.borrow().contains(attr) {
                            return Ok(Value::BoundMethod {
                                receiver: Box::new(value.clone()),
                                function: m,
                            });
                        }
                        return Ok(Value::Function(m));
                    }
                    None => {}
                }
                // Pydantic `model` class methods: `Model.model_validate(dict)`
                // builds an instance from a mapping (validation is not modelled;
                // it maps fields to constructor kwargs).
                // `Model.model_validate_json(text)` is `model_validate` over
                // the parsed JSON.
                if attr == "model_validate_json" {
                    let cls = Value::Class(class.clone());
                    let nf = NativeFn::new("model_validate_json", move |interp, args| {
                        let raw = args
                            .into_iter()
                            .next()
                            .ok_or_else(|| type_error("model_validate_json() requires a string"))?;
                        let parsed = crate::builtins::json_loads_value(interp, &raw)?;
                        let validate = interp.get_attr(&cls, "model_validate")?;
                        interp.call_value(validate, vec![parsed], &[])
                    });
                    return Ok(Value::Native(Rc::new(nf)));
                }
                if attr == "model_validate" {
                    let cls = class.clone();
                    let nf = NativeFn::new("model_validate", move |interp, args| {
                        let arg = args
                            .into_iter()
                            .next()
                            .ok_or_else(|| type_error("model_validate() requires a mapping"))?;
                        let Value::Dict(d) = arg else {
                            return Err(type_error("model_validate() expects a dict"));
                        };
                        let raw: Vec<(String, Value)> = d
                            .borrow()
                            .iter()
                            .filter_map(|(k, v)| match k {
                                HashKey::Str(s) => Some(((**s).clone(), v.clone())),
                                _ => None,
                            })
                            .collect();
                        // Pydantic builds nested models from nested mappings,
                        // so a `address: Address?` field handed a dict must
                        // come back as an `Address`, not the dict.
                        let mut kwargs: Vec<(String, Value)> = Vec::with_capacity(raw.len());
                        for (name, value) in raw {
                            let annotation = cls
                                .fields
                                .iter()
                                .find(|f| f.name == name)
                                .and_then(|f| f.annotation.clone());
                            let value = match annotation {
                                Some(ann) => interp.coerce_model_field(&ann, value)?,
                                None => value,
                            };
                            kwargs.push((name, value));
                        }
                        interp.instantiate(&cls, vec![], &kwargs)
                    });
                    return Ok(Value::Native(Rc::new(nf)));
                }
                // A declared field read off the *class*. For a plain
                // `@dataclass` CPython leaves the default on the class, so
                // `Cls.field` is that default; with `slots=True` it is the
                // slot's member descriptor instead (which is what the
                // `tyc::class_attr_shadows_slot` warning is about) — either
                // way `tyc run` must agree with `tyc build`.
                if let Some(field) = class.fields.iter().find(|f| f.name == attr) {
                    if crate::value::class_flag(class, "__typhon_dc_slots__", true) {
                        return Ok(crate::builtins::native_object(
                            "member_descriptor",
                            vec![
                                ("__name__", Value::Str(Rc::new(attr.to_owned()))),
                                ("__objclass__", Value::Str(Rc::new(class.name.clone()))),
                            ],
                        ));
                    }
                    if let Some(default) = &field.default {
                        return Ok(default.clone());
                    }
                }
                // `type(xs)` is the cached stand-in for `list`; it is the
                // same object as the builtin, so it answers what the
                // builtin answers (`type(xs).append(xs, 2)`, `__module__`).
                if crate::builtins::is_builtin_shim_class(class) && attr == "__module__" {
                    let module = if class.name == "defaultdict" {
                        "collections"
                    } else {
                        "builtins"
                    };
                    return Ok(Value::Str(self.intern_str(module)));
                }
                if crate::builtins::is_builtin_type_class(class) {
                    if let Some(native @ Value::Native(_)) =
                        self.builtin_globals.get(class.name.as_str()).cloned()
                    {
                        return self.get_attr(&native, attr);
                    }
                }
                if let Some(m) = self.generated_dunder(class, attr, None) {
                    return Ok(m);
                }
                // `Abc.register(Sub)`: `ABCMeta`'s method, on every class
                // built over it.
                if attr == "register" && crate::builtins::is_abc_class(class) {
                    return Ok(crate::builtins::abc_register(class));
                }
                Err(attribute_error(format!(
                    "type object '{}' has no attribute '{}'",
                    class.name, attr
                )))
            }
            Value::Module(m) => {
                // `sys.modules` is a live view of the import cache, so it is
                // built on read rather than snapshotted when `sys` was made.
                if m.name == "sys"
                    && attr == "modules"
                    && !m.members.borrow().contains_key("modules")
                {
                    return Ok(crate::builtins::sys_modules_dict(self));
                }
                // The live namespace first: a global the module rebound
                // after import (`global counter`) must be visible here.
                if let Some(env) = &m.env {
                    if let Some(v) = env.get_own(attr) {
                        return Ok(v);
                    }
                }
                if let Some(v) = m.members.borrow().get(attr).cloned() {
                    return Ok(v);
                }
                // A lazy-import proxy loads its target on the first attribute
                // access (`_LazyModule.__getattr__`), then serves the loaded
                // module's members from its own table.
                let lazy_target = match m.members.borrow().get(LAZY_MODULE_TARGET) {
                    Some(Value::Str(target)) => Some((**target).clone()),
                    _ => None,
                };
                if let Some(target) = lazy_target {
                    let loaded = self.import_module(&target)?;
                    if let Value::Module(real) = &loaded {
                        let mut members = m.members.borrow_mut();
                        members.remove(LAZY_MODULE_TARGET);
                        for (k, v) in real.members.borrow().iter() {
                            members.insert(k.clone(), v.clone());
                        }
                    }
                    if let Some(v) = m.members.borrow().get(attr).cloned() {
                        return Ok(v);
                    }
                }
                // Every module carries its dotted import name, as in CPython.
                if attr == "__name__" {
                    return Ok(Value::Str(Rc::new(m.name.clone())));
                }
                Err(attribute_error(format!(
                    "module '{}' has no attribute '{}'",
                    m.name, attr
                )))
            }
            // Whatever was attached to the function's own `__dict__` wins —
            // that is how `functools.wraps` makes a wrapper report the
            // wrapped function's `__name__`.
            Value::Function(f) if f.attrs.borrow().contains_key(attr) => Ok(f
                .attrs
                .borrow()
                .get(attr)
                .cloned()
                .expect("checked by the guard")),
            // `func.__name__` / `func.__qualname__`.
            Value::Function(f) if attr == "__name__" => Ok(Value::Str(self.intern_str(&f.name))),
            Value::Function(f) if attr == "__qualname__" => {
                Ok(Value::Str(self.function_qualname(f)))
            }
            // `func.__doc__`: what a decorator (`functools.update_wrapper`)
            // set on it, else the body's docstring, else `None` — every
            // function has one in CPython.
            Value::Function(f) if attr == "__doc__" => {
                let set = f.attrs.borrow().get("__doc__").cloned();
                if let Some(v) = set {
                    return Ok(v);
                }
                // The body's docstring is a constant of the defining module.
                Ok(match body_docstring(&f.body) {
                    Some(doc) => {
                        let outer = std::mem::replace(&mut self.current_source, f.source.clone());
                        let doc = self.str_constant(&doc);
                        self.current_source = outer;
                        Value::Str(doc)
                    }
                    None => Value::None,
                })
            }
            // PEP 695: a function's own type parameters, stamped at def time
            // by `build_type_params`. A non-generic function reports the empty
            // tuple, as CPython does.
            Value::Function(f) if attr == "__type_params__" => Ok(f
                .attrs
                .borrow()
                .get("__type_params__")
                .cloned()
                .unwrap_or_else(|| Value::Tuple(Rc::new(Vec::new())))),
            Value::Native(_) if attr == "__type_params__" => Ok(Value::Tuple(Rc::new(Vec::new()))),
            Value::Function(f) if attr == "__dict__" => {
                let mut map = crate::value::DictMap::new();
                for (k, v) in f.attrs.borrow().iter() {
                    map.insert(HashKey::Str(Rc::new(k.clone())), v.clone());
                }
                Ok(Value::Dict(Rc::new(crate::value::FrozenCell::new(map))))
            }
            // `defaultdict` / `property` name the same type object as the
            // shim class behind them, so they answer its attributes
            // (`defaultdict.copy(d)`, `property.getter`).
            // `collections.defaultdict.__module__` / `property.__module__`:
            // where the type lives publicly, not the shim it is built from.
            Value::Native(n)
                if crate::builtins::is_shim_constructor_name(n.name) && attr == "__module__" =>
            {
                let module = if n.name == "defaultdict" {
                    "collections"
                } else {
                    "builtins"
                };
                Ok(Value::Str(self.intern_str(module)))
            }
            Value::Native(n)
                if crate::builtins::is_shim_constructor_name(n.name)
                    && !matches!(attr, "__name__" | "__qualname__") =>
            {
                let class = crate::builtins::shim_class_for_constructor(self, n.name)?;
                self.get_attr(&class, attr)
            }
            // A builtin method: `list.append.__name__` is `append`, its
            // `__qualname__` `list.append`, and `[].append.__self__` the list.
            Value::Native(n) if n.method.is_some() && attr == "__name__" => {
                let m = n.method.as_ref().expect("checked by the guard");
                Ok(Value::Str(self.intern_str(&m.attr)))
            }
            Value::Native(n) if n.method.is_some() && attr == "__qualname__" => {
                let m = n.method.as_ref().expect("checked by the guard");
                Ok(Value::Str(Rc::new(format!("{}.{}", m.owner, m.attr))))
            }
            // `list.append.__objclass__` is `list`.
            Value::Native(n)
                if attr == "__objclass__"
                    && matches!(
                        &n.method,
                        Some(m) if matches!(m.binding, crate::value::MethodBinding::Unbound)
                    ) =>
            {
                let m = n.method.as_ref().expect("checked by the guard");
                Ok(self
                    .builtin_global(m.owner)
                    .cloned()
                    .unwrap_or_else(|| crate::builtins::make_builtin_type(m.owner)))
            }
            // `[].append.__self__` is the list, `dict.fromkeys.__self__`
            // the type and `str.maketrans.__self__` `None`.
            Value::Native(n)
                if attr == "__self__"
                    && matches!(
                        &n.method,
                        Some(m) if !matches!(m.binding, crate::value::MethodBinding::Unbound)
                    ) =>
            {
                let m = n.method.as_ref().expect("checked by the guard");
                Ok(match &m.binding {
                    crate::value::MethodBinding::Bound(r) => r.clone(),
                    crate::value::MethodBinding::OnType { classmethod: true } => self
                        .builtin_global(m.owner)
                        .cloned()
                        .unwrap_or_else(|| crate::builtins::make_builtin_type(m.owner)),
                    _ => Value::None,
                })
            }
            Value::Native(n) if attr == "__qualname__" && n.py_method_of.get().is_some() => {
                let class = n.py_method_of.get().unwrap_or_default();
                Ok(Value::Str(Rc::from(format!("{class}.{}", n.name))))
            }
            // A Python function carries its qualified name
            // (`dataclasses.replace`); CPython names it `replace`.
            Value::Native(n)
                if (attr == "__name__" || attr == "__qualname__") && n.py_function.get() =>
            {
                let name = n.name.rsplit('.').next().unwrap_or(n.name);
                Ok(Value::Str(self.intern_str(name)))
            }
            Value::Native(n) if attr == "__name__" || attr == "__qualname__" => {
                Ok(Value::Str(self.intern_str(n.name)))
            }
            // `list.__module__` / `ValueError.__module__`: every builtin type
            // and exception lives in `builtins`.
            Value::Native(n)
                if attr == "__module__"
                    && (builtin_exc_mro(n.name).is_some()
                        || crate::builtins::is_builtin_type_name(n.name)) =>
            {
                Ok(Value::Str(self.intern_str("builtins")))
            }
            // `ValueError.__mro__` / `KeyError.__bases__` — a builtin
            // exception type's place in the standard hierarchy.
            Value::Native(n)
                if (attr == "__mro__" || attr == "__bases__")
                    && (builtin_exc_mro(n.name).is_some()
                        || crate::builtins::is_builtin_type_name(n.name)) =>
            {
                let Value::Class(stand_in) = crate::builtins::make_builtin_type(n.name) else {
                    unreachable!("make_builtin_type returns a class");
                };
                let value_in = value;
                let mut value = self.class_mro_or_bases(&stand_in, attr == "__mro__");
                // The chain starts with the type itself: here that is the
                // native constructor the program named, not its stand-in.
                if attr == "__mro__" {
                    if let Value::Tuple(t) = &value {
                        let mut items = (**t).clone();
                        items[0] = value_in.clone();
                        value = Value::Tuple(Rc::new(items));
                    }
                }
                Ok(value)
            }
            // `bytearray` is a shim *class* behind a constructor native, so
            // a class-level read (`bytearray.fromhex(...)`) resolves through
            // the class itself.
            Value::Native(n) if n.name == "bytearray" => {
                let cls = crate::builtins::bytearray_class(self)?;
                self.get_attr(&cls, attr)
            }
            Value::Native(n) if n.name == "frozendict" => {
                let cls = crate::builtins::py315_builtin_class(self, "frozendict")?;
                self.get_attr(&cls, attr)
            }
            // A builtin *type* — the VM models `int` / `str` / `list` / … as
            // native constructors, so `int.from_bytes(b, "big")` and the
            // unbound-method form CPython also exposes (`str.upper(s)`,
            // `dict.get(d, k)`) have to be read off the constructor.
            Value::Native(n) if builtin_type_method(n.name, attr).is_some() => {
                Ok(builtin_type_method(n.name, attr).expect("checked by the guard"))
            }
            Value::BoundMethod { function, .. } if attr == "__name__" => {
                Ok(Value::Str(self.intern_str(&function.name)))
            }
            Value::BoundMethod { function, .. } if attr == "__qualname__" => {
                Ok(Value::Str(self.function_qualname(function)))
            }
            // A bound method's parts: `m.__self__` is the receiver and
            // `m.__func__` the plain function it wraps.
            Value::BoundMethod { receiver, .. } if attr == "__self__" => Ok((**receiver).clone()),
            Value::BoundMethod { function, .. } if attr == "__func__" => {
                Ok(Value::Function(function.clone()))
            }
            // `f.__get__(obj)` binds a function to `obj`, as the descriptor
            // protocol does on attribute access; `f.__get__(None, cls)` is
            // the function itself.
            Value::Function(f) if attr == "__get__" => {
                let f = f.clone();
                Ok(Value::Native(Rc::new(NativeFn::new(
                    "__get__",
                    move |_interp, args| match args.first() {
                        None => Err(type_error(
                            "__get__ expected at least 1 argument, got 0".to_owned(),
                        )),
                        Some(Value::None) => Ok(Value::Function(f.clone())),
                        Some(obj) => Ok(Value::BoundMethod {
                            receiver: Box::new(obj.clone()),
                            function: f.clone(),
                        }),
                    },
                ))))
            }
            Value::ResultOk(v) => match attr {
                "value" => Ok((**v).clone()),
                "map" | "map_err" | "and_then" | "or_else" | "unwrap" | "expect" | "unwrap_or"
                | "unwrap_or_else" | "ok" | "err" | "is_ok" | "is_err" => {
                    Ok(bind_result_combinator(value.clone(), attr))
                }
                _ => Err(attribute_error(format!("Ok has no attribute '{}'", attr))),
            },
            Value::ResultErr(v) => match attr {
                "value" | "error" => Ok((**v).clone()),
                "map" | "map_err" | "and_then" | "or_else" | "unwrap" | "expect" | "unwrap_or"
                | "unwrap_or_else" | "ok" | "err" | "is_ok" | "is_err" => {
                    Ok(bind_result_combinator(value.clone(), attr))
                }
                _ => Err(attribute_error(format!("Err has no attribute '{}'", attr))),
            },
            Value::Str(_)
            | Value::List(_)
            | Value::Dict(_)
            | Value::Set(_)
            | Value::Tuple(_)
            | Value::Int(_)
            | Value::FloatData(_)
            | Value::Bool(_)
            | Value::Bytes(_) => {
                // H5b — accessing an unknown (non-method, non-dunder)
                // attribute on a built-in value must raise `AttributeError`
                // rather than returning a bogus bound-method object.
                if !builtin_has_attr(value, attr) {
                    return Err(attribute_error(format!(
                        "'{}' object has no attribute '{}'",
                        value.type_name(),
                        attr
                    )));
                }
                // Static methods (`b"".maketrans`, `{}.fromkeys`) reached
                // through an instance take no receiver.
                let static_owner = match (value, attr) {
                    (Value::Str(_), "maketrans") => Some("str"),
                    (Value::Bytes(_), "maketrans") => Some("bytes"),
                    (Value::Dict(_), "fromkeys") => Some("dict"),
                    _ => None,
                };
                if let Some(m) = static_owner.and_then(|ty| builtin_type_method(ty, attr)) {
                    return Ok(m);
                }
                // Return a native fn whose first arg is the receiver — the
                // method registry in `builtins` does the actual dispatch.
                let r = value.clone();
                let attr_name: Rc<str> = Rc::from(attr);
                // A bound builtin method is named for its receiver's type
                // (`True.bit_count.__qualname__` is `bool.bit_count`), a
                // bound slot for the type defining it (`[].__str__` is
                // `object.__str__`).
                let defining = crate::value::builtin_attr_owner(value.type_name(), attr);
                let owner = if crate::value::is_slot_attr(defining, attr) {
                    defining
                } else {
                    value.type_name()
                };
                let (tag, receiver) = (attr_name.clone(), value.clone());
                let nf = NativeFn::new("method", move |interp, mut args| {
                    args.insert(0, r.clone());
                    crate::builtins::dispatch_method(interp, &attr_name, args)
                })
                .with_method(
                    owner,
                    tag,
                    crate::value::MethodBinding::Bound(receiver),
                );
                Ok(Value::Native(Rc::new(nf)))
            }
            // Static / class methods on builtin type objects. The generic
            // unbound-method dispatcher below routes `T.m(x)` to `x.m(...)`,
            // which is wrong for these: `dict.fromkeys(iterable, v)` and
            // `str.maketrans(a, b)` take their arguments as data, not as the
            // value the method runs on. Intercept them before the fallthrough.
            Value::Native(nf) if nf.name == "dict" && attr == "fromkeys" => {
                Ok(Value::Native(Rc::new(
                    NativeFn::new("dict.fromkeys", |interp, args| {
                        crate::builtins::dict_fromkeys(interp, args)
                    })
                    .with_method(
                        "dict",
                        Rc::from("fromkeys"),
                        crate::value::MethodBinding::OnType { classmethod: true },
                    ),
                )))
            }
            Value::Native(nf) if nf.name == "str" && attr == "maketrans" => {
                Ok(Value::Native(Rc::new(
                    NativeFn::new("str.maketrans", |_interp, args| {
                        crate::builtins::str_maketrans(&args)
                    })
                    .with_method(
                        "str",
                        Rc::from("maketrans"),
                        crate::value::MethodBinding::OnType { classmethod: false },
                    ),
                )))
            }
            Value::Native(nf) if nf.name == "bytes" && attr == "maketrans" => {
                Ok(Value::Native(Rc::new(
                    NativeFn::new("bytes.maketrans", |_interp, args| {
                        crate::builtins::bytes_maketrans(&args)
                    })
                    .with_method(
                        "bytes",
                        Rc::from("maketrans"),
                        crate::value::MethodBinding::OnType { classmethod: false },
                    ),
                )))
            }
            // Unbound builtin-type methods: `str.strip(x)`, `list.append(xs, v)`,
            // `dict.get(d, k)`. The type constructors are registered as natives
            // named after the type; accessing a method on one yields a function
            // that dispatches with the explicit receiver as its first argument.
            // This is what the documented pipe idiom `x |> str.lower()` lowers to.
            Value::Native(nf)
                if matches!(
                    nf.name,
                    "str" | "list" | "dict" | "set" | "frozenset" | "tuple" | "bytes"
                ) =>
            {
                // Only a method the type actually has: `list.__deepcopy__`
                // and `hasattr(list, "nope")` miss, as in CPython.
                // `__class_getitem__` is on the type only (`list[int]`).
                let class_only = attr == "__class_getitem__" && !matches!(nf.name, "str" | "bytes");
                if !class_only && !builtin_has_attr(&empty_builtin_value(nf.name), attr) {
                    return Err(attribute_error(format!(
                        "type object '{}' has no attribute '{}'",
                        nf.name, attr
                    )));
                }
                let attr_name: Rc<str> = Rc::from(attr);
                let tag = attr_name.clone();
                // `list.__class_getitem__` is a class method: bound to `list`.
                let binding = if class_only {
                    crate::value::MethodBinding::OnType { classmethod: true }
                } else {
                    crate::value::MethodBinding::Unbound
                };
                let m = NativeFn::new("method", move |interp, args| {
                    if args.is_empty() {
                        return Err(type_error(format!(
                            "unbound method '{}' needs an argument",
                            attr_name
                        )));
                    }
                    crate::builtins::dispatch_method(interp, &attr_name, args)
                });
                // `str.__init__` is `object.__init__`.
                let owner = if class_only {
                    nf.name
                } else {
                    crate::value::builtin_attr_owner(nf.name, attr)
                };
                let m = m.with_method(owner, tag, binding);
                Ok(Value::Native(Rc::new(m)))
            }
            // Generator objects and other iterators: the iterator protocol
            // plus `send` / `throw` / `close` on generators.
            Value::Iter(_) => {
                let generator = as_generator(value);
                match (attr, generator) {
                    ("__reduce__", _) => {
                        let target = value.clone();
                        Ok(Value::Native(Rc::new(NativeFn::new(
                            "__reduce__",
                            move |i, _a| iter_reduce(i, &target),
                        ))))
                    }
                    ("__setstate__", _) if iter_is_positioned(value) => {
                        let target = value.clone();
                        Ok(Value::Native(Rc::new(NativeFn::new(
                            "__setstate__",
                            move |_i, args| {
                                let state = args.into_iter().next().unwrap_or(Value::None);
                                iter_setstate(&target, &state)
                            },
                        ))))
                    }
                    ("__next__", _) => {
                        let target = value.clone();
                        Ok(Value::Native(Rc::new(NativeFn::new(
                            "__next__",
                            move |i, _a| i.iter_next_or_stop(&target),
                        ))))
                    }
                    ("__iter__", _) => {
                        let target = value.clone();
                        Ok(Value::Native(Rc::new(NativeFn::new(
                            "__iter__",
                            move |_i, _a| Ok(target.clone()),
                        ))))
                    }
                    ("send", Some(g)) => {
                        let target = value.clone();
                        Ok(Value::Native(Rc::new(NativeFn::new(
                            "send",
                            move |i, args| {
                                let v = args.into_iter().next().unwrap_or(Value::None);
                                match i.generator_resume(&g, Some(v), None)? {
                                    Some(v) => Ok(v),
                                    None => Err(stop_iteration_for(&target)),
                                }
                            },
                        ))))
                    }
                    ("throw", Some(g)) => {
                        let target = value.clone();
                        Ok(Value::Native(Rc::new(NativeFn::new(
                            "throw",
                            move |i, args| {
                                let exc_value = match args.into_iter().next() {
                                    None => {
                                        return Err(type_error(
                                            "throw expected at least 1 argument, got 0",
                                        ))
                                    }
                                    // `g.throw(ValueError)` / `g.throw(MyError)`
                                    // instantiates the class like `raise` does.
                                    Some(v @ Value::Native(_)) => i.call_value(v, vec![], &[])?,
                                    Some(Value::Class(c)) => i.instantiate(&c, vec![], &[])?,
                                    Some(v) => v,
                                };
                                let Unwind::Exception(exc) = i.value_to_exception(exc_value) else {
                                    return Err(type_error(
                                        "exceptions must derive from BaseException",
                                    ));
                                };
                                match i.generator_resume(&g, None, Some(exc))? {
                                    Some(v) => Ok(v),
                                    None => Err(stop_iteration_for(&target)),
                                }
                            },
                        ))))
                    }
                    ("close", Some(g)) => Ok(Value::Native(Rc::new(NativeFn::new(
                        "close",
                        move |i, _a| {
                            i.generator_close(&g)?;
                            Ok(Value::None)
                        },
                    )))),
                    ("gi_running", Some(g)) => Ok(Value::Bool(g.borrow().running)),
                    _ => Err(attribute_error(format!(
                        "'{}' object has no attribute '{}'",
                        value.type_name(),
                        attr
                    ))),
                }
            }
            Value::Exception {
                kind,
                message,
                args,
                ..
            } => match attr {
                "args" => {
                    if args.is_empty() && !message.is_empty() {
                        Ok(Value::Tuple(Rc::new(vec![Value::Str(message.clone())])))
                    } else {
                        Ok(Value::Tuple(args.clone()))
                    }
                }
                // `StopIteration.value` — the generator's `return` value.
                "value" if kind.as_str() == "StopIteration" => {
                    Ok(args.first().cloned().unwrap_or(Value::None))
                }
                // `SystemExit.code` — the exit status argument.
                "code" if kind.as_str() == "SystemExit" => {
                    Ok(args.first().cloned().unwrap_or(Value::None))
                }
                // `OSError.errno` / `strerror` / `filename` / `filename2`.
                "errno" if crate::builtins::is_os_error_kind(kind) => Ok(if args.len() >= 2 {
                    args[0].clone()
                } else {
                    Value::None
                }),
                "strerror" if crate::builtins::is_os_error_kind(kind) => Ok(if args.len() >= 2 {
                    args[1].clone()
                } else {
                    Value::None
                }),
                "filename" | "filename2" if crate::builtins::is_os_error_kind(kind) => Ok(
                    crate::builtins::os_error_filename(message, attr == "filename2"),
                ),
                "kind" => Ok(Value::Str(kind.clone())),
                // PEP 654 group members. `.exceptions` is always a tuple in
                // CPython even when `args[1]` was passed as a list.
                "exceptions" if crate::value::is_exception_group_kind(kind.as_str()) => {
                    Ok(Value::Tuple(Rc::new(
                        crate::value::exception_group_subs(value).unwrap_or_default(),
                    )))
                }
                "message" if crate::value::is_exception_group_kind(kind.as_str()) => {
                    Ok(Value::Str(message.clone()))
                }
                // `eg.split(T)` / `eg.subgroup(T)` / `eg.derive(excs)`.
                "split" | "subgroup" | "derive"
                    if crate::value::is_exception_group_kind(kind.as_str()) =>
                {
                    let group = value.clone();
                    let method: &'static str = match attr {
                        "split" => "split",
                        "subgroup" => "subgroup",
                        _ => "derive",
                    };
                    Ok(Value::Native(Rc::new(NativeFn::new(
                        method,
                        move |interp, args| interp.exception_group_method(&group, method, args),
                    ))))
                }
                _ => Err(attribute_error(format!(
                    "'{}' has no attribute '{}'",
                    kind, attr
                ))),
            },
            other => Err(attribute_error(format!(
                "'{}' object has no attribute '{}'",
                other.type_name(),
                attr
            ))),
        }
    }

    fn assign_target(
        &mut self,
        target: &Expr,
        value: Value,
        env: &EnvRef,
        _mutability: Option<Mutability>,
    ) -> Result<(), Unwind> {
        match target {
            Expr::Name(n) => {
                env.store_name_node(n, value);
                Ok(())
            }
            Expr::Tuple(t) => self.assign_unpack(&t.elts, value, env),
            Expr::List(l) => self.assign_unpack(&l.elts, value, env),
            Expr::Attribute(a) => {
                let recv = self.eval_expr(&a.value, env)?;
                self.set_attr(&recv, a.attr.as_str(), value)
            }
            Expr::Subscript(s) => {
                let target_v = self.eval_expr(&s.value, env)?;
                let key = self.eval_subscript_index(&s.slice, env)?;
                self.set_subscript(&target_v, &key, value)
            }
            Expr::Starred(s) => self.assign_target(&s.value, value, env, None),
            _ => Err(type_error("invalid assignment target")),
        }
    }

    fn assign_unpack(&mut self, elts: &[Expr], value: Value, env: &EnvRef) -> Result<(), Unwind> {
        let mut items: Vec<Value> = match value {
            Value::Tuple(t) => t.as_ref().clone(),
            Value::List(l) => l.borrow().clone(),
            other => {
                // Iterate.
                let iter = self.make_iter(other)?;
                let mut out = Vec::new();
                self.drain_iter(&iter, &mut out)?;
                out
            }
        };
        // Look for a starred target.
        let star_idx = elts.iter().position(|e| matches!(e, Expr::Starred(_)));
        if let Some(s) = star_idx {
            let before = s;
            let after = elts.len() - s - 1;
            if items.len() < before + after {
                return Err(value_error("not enough values to unpack"));
            }
            let mid_count = items.len() - before - after;
            let after_items: Vec<Value> = items.drain(items.len() - after..).collect();
            let mid: Vec<Value> = items.drain(before..before + mid_count).collect();
            // items now holds the `before` values.
            for (t, v) in elts[..before].iter().zip(items.into_iter()) {
                self.assign_target(t, v, env, None)?;
            }
            self.assign_target(&elts[s], Value::List(Rc::new(RefCell::new(mid))), env, None)?;
            for (t, v) in elts[s + 1..].iter().zip(after_items.into_iter()) {
                self.assign_target(t, v, env, None)?;
            }
            Ok(())
        } else {
            if items.len() != elts.len() {
                return Err(value_error(format!(
                    "expected {} values to unpack, got {}",
                    elts.len(),
                    items.len()
                )));
            }
            for (t, v) in elts.iter().zip(items.into_iter()) {
                self.assign_target(t, v, env, None)?;
            }
            Ok(())
        }
    }

    pub fn set_attr(&mut self, receiver: &Value, attr: &str, value: Value) -> Result<(), Unwind> {
        // A user `__setattr__` intercepts every `obj.attr = v` (CPython
        // protocol); it stores through `object.__setattr__`.
        if let Value::Instance(i) = receiver {
            // `@dataclass(frozen=True)` installs a `__setattr__` that
            // subclasses inherit; `object.__setattr__` (`set_attr_raw`)
            // bypasses it.
            if let Some(err) = frozen_dataclass_error(&i.class, attr, "assign to") {
                return Err(err);
            }
            if let Some(m) = self.find_method(&i.class, "__setattr__") {
                self.call_value(
                    Value::BoundMethod {
                        receiver: Box::new(receiver.clone()),
                        function: m,
                    },
                    vec![Value::Str(Rc::new(attr.to_owned())), value],
                    &[],
                )?;
                return Ok(());
            }
        }
        self.set_attr_raw(receiver, attr, value)
    }

    /// `del obj.attr` / `delattr(obj, attr)`.
    pub(crate) fn del_attr(&mut self, recv: &Value, attr: &str) -> Result<(), Unwind> {
        if let Value::Instance(inst) = recv {
            if let Some(err) = frozen_dataclass_error(&inst.class, attr, "delete") {
                return Err(err);
            }
            // A user `__delattr__` intercepts every `del obj.attr` (CPython
            // protocol); it deletes through `object.__delattr__`.
            if let Some(m) = self.find_method(&inst.class, "__delattr__") {
                self.call_value(
                    Value::BoundMethod {
                        receiver: Box::new(recv.clone()),
                        function: m,
                    },
                    vec![Value::Str(Rc::new(attr.to_owned()))],
                    &[],
                )?;
                return Ok(());
            }
        }
        self.del_attr_raw(recv, attr)
    }

    /// `object.__delattr__`: delete an attribute without consulting a user
    /// `__delattr__` (property deleters and descriptors still apply).
    pub(crate) fn del_attr_raw(&mut self, recv: &Value, attr: &str) -> Result<(), Unwind> {
        match recv {
            Value::Instance(inst) => {
                if self.delete_via_descriptor(inst, attr)? {
                    return Ok(());
                }
                if inst.fields.borrow_mut().shift_remove(attr).is_none() {
                    // An instance without a `__dict__` reports the name as
                    // an attribute store would.
                    let msg = slots_violation(&inst.class, attr, &inst.fields.borrow())
                        .unwrap_or_else(|| {
                            format!("'{}' object has no attribute '{}'", inst.class.name, attr)
                        });
                    return Err(attribute_error(msg));
                }
                Ok(())
            }
            Value::Class(c) => del_class_attr(self, c, attr),
            _ => Err(type_error("cannot delete attribute on this object")),
        }
    }

    /// `del obj.attr` through a `@prop.deleter` or a data descriptor's
    /// `__delete__`; `Ok(false)` when neither applies.
    fn delete_via_descriptor(&mut self, inst: &Rc<Instance>, attr: &str) -> Result<bool, Unwind> {
        let receiver = Value::Instance(inst.clone());
        let deleter = inst
            .class
            .class_attrs
            .borrow()
            .get(&format!("__typhon_deleter__{attr}"))
            .cloned();
        if let Some(Value::Function(deleter)) = deleter {
            self.call_value(
                Value::BoundMethod {
                    receiver: Box::new(receiver),
                    function: deleter,
                },
                vec![],
                &[],
            )?;
            return Ok(true);
        }
        if let Some(Value::Instance(d)) = class_attr_via_mro(&inst.class, attr) {
            if let Some(del) = self.find_method(&d.class, "__delete__") {
                self.call_value(
                    Value::BoundMethod {
                        receiver: Box::new(Value::Instance(d)),
                        function: del,
                    },
                    vec![receiver],
                    &[],
                )?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `object.__setattr__`: store an attribute without consulting a user
    /// `__setattr__` (property setters still apply).
    pub fn set_attr_raw(
        &mut self,
        receiver: &Value,
        attr: &str,
        value: Value,
    ) -> Result<(), Unwind> {
        match receiver {
            Value::Instance(i) => {
                // A `@prop.setter` registered for this name intercepts the
                // assignment (`obj.prop = v` → setter(self, v)).
                let setter = i
                    .class
                    .class_attrs
                    .borrow()
                    .get(&format!("__typhon_setter__{}", attr))
                    .cloned();
                if let Some(Value::Function(setter)) = setter {
                    self.call_value(
                        Value::BoundMethod {
                            receiver: Box::new(receiver.clone()),
                            function: setter,
                        },
                        vec![value],
                        &[],
                    )?;
                    return Ok(());
                }
                // A data descriptor on the class (an object whose type
                // defines `__set__` — `property(...)`, a hand-written
                // validator) intercepts the store, as in CPython.
                if let Some(Value::Instance(d)) = class_attr_via_mro(&i.class, attr) {
                    if let Some(set) = self.find_method(&d.class, "__set__") {
                        self.call_value(
                            Value::BoundMethod {
                                receiver: Box::new(Value::Instance(d)),
                                function: set,
                            },
                            vec![receiver.clone(), value],
                            &[],
                        )?;
                        return Ok(());
                    }
                }
                // `@dataclass(slots=True)` (Typhon's default class lowering)
                // and an explicit `__slots__` leave the instance without a
                // `__dict__`: only the declared slots are assignable.
                if let Some(msg) = slots_violation(&i.class, attr, &i.fields.borrow()) {
                    return Err(attribute_error(msg));
                }
                i.fields.borrow_mut().insert(attr.to_owned(), value);
                Ok(())
            }
            Value::Class(c) => {
                set_class_attr(self, c, attr, value);
                Ok(())
            }
            Value::Module(m) => {
                if let Some(env) = &m.env {
                    env.set(attr, value.clone());
                }
                m.members.borrow_mut().insert(attr.to_owned(), value);
                Ok(())
            }
            // A function object has a `__dict__` in CPython, which is how a
            // decorator publishes extra API on its wrapper
            // (`wrapper.register = …`, `fn.cache_clear`, test markers).
            Value::Function(f) => {
                f.attrs.borrow_mut().insert(attr.to_owned(), value);
                Ok(())
            }
            other => Err(type_error(format!(
                "cannot set attribute on '{}'",
                other.type_name()
            ))),
        }
    }

    fn set_subscript(&mut self, target: &Value, key: &Value, value: Value) -> Result<(), Unwind> {
        // A user `__setitem__` receives the key exactly as written, a slice
        // included — which is how `bytearray`'s slice write reaches its shim.
        // This has to come before the slice dispatch below, which only knows
        // how to assign into a list.
        if let Value::Instance(i) = target {
            if let Some(m) = self.find_method(&i.class, "__setitem__") {
                self.call_value(
                    Value::BoundMethod {
                        receiver: Box::new(target.clone()),
                        function: m,
                    },
                    vec![key.clone(), value],
                    &[],
                )?;
                return Ok(());
            }
        }
        // Slice assignment: `xs[1:3] = [...]`.
        if let Value::Tuple(t) = key {
            if t.len() == 4 {
                if let Value::Str(tag) = &t[0] {
                    if tag.as_str() == "__slice__" {
                        return self.set_slice(target, &t[1], &t[2], &t[3], value);
                    }
                }
            }
        }
        // Honour a user `__index__` on a sequence index (a dict key is
        // hashed as itself).
        let key_owned;
        let key = match key {
            Value::Instance(i)
                if !matches!(target, Value::Dict(_))
                    && self.find_method(&i.class, "__index__").is_some() =>
            {
                key_owned = self.call_dunder0(key, "__index__")?.unwrap_or(Value::None);
                &key_owned
            }
            _ => key,
        };
        match target {
            Value::List(l) => {
                let i = key.to_int()?;
                let mut l = l.borrow_mut();
                let idx = normalize_index(i, l.len())
                    .ok_or_else(|| index_error("list index out of range"))?;
                l[idx] = value;
                Ok(())
            }
            Value::Dict(d) => {
                if crate::builtins::dict_is_frozen(d) {
                    return Err(type_error(
                        "'mappingproxy' object does not support item assignment",
                    ));
                }
                let k = self.dict_probe_key(d, key)?;
                let mut d = d.borrow_mut();
                crate::limits::dict_room(&mut d)?;
                d.insert(k, value);
                Ok(())
            }
            other => Err(type_error(format!(
                "'{}' object does not support item assignment",
                other.type_name()
            ))),
        }
    }

    /// `xs[a:b:c] = iterable` — list slice assignment.
    fn set_slice(
        &mut self,
        target: &Value,
        lower: &Value,
        upper: &Value,
        step: &Value,
        value: Value,
    ) -> Result<(), Unwind> {
        let Value::List(l) = target else {
            return Err(type_error(format!(
                "'{}' object does not support slice assignment",
                target.type_name()
            )));
        };
        let len = l.borrow().len();
        let step_i = match step {
            Value::None => 1,
            v => v.to_int()?,
        };
        if step_i == 0 {
            return Err(value_error("slice step cannot be zero"));
        }
        // Materialise the RHS. CPython reports a non-iterable right-hand
        // side of *any* slice assignment with one message.
        let it = self
            .make_iter(value)
            .map_err(|_| type_error("must assign iterable to extended slice"))?;
        let mut repl: Vec<Value> = Vec::new();
        self.drain_iter(&it, &mut repl)?;
        let (start, stop, step_i) = compute_slice(lower, upper, step_i, len)?;
        if step_i == 1 {
            let s = start.max(0) as usize;
            let e = (stop.max(0) as usize).clamp(s, len);
            l.borrow_mut().splice(s..e, repl);
            Ok(())
        } else {
            // Extended slice: the replacement length must match exactly.
            let mut indices: Vec<usize> = Vec::new();
            let mut idx = start;
            if step_i > 0 {
                while idx < stop {
                    if idx >= 0 {
                        indices.push(idx as usize);
                    }
                    idx += step_i;
                }
            } else {
                while idx > stop {
                    if idx >= 0 {
                        indices.push(idx as usize);
                    }
                    idx += step_i;
                }
            }
            if indices.len() != repl.len() {
                return Err(value_error(format!(
                    "attempt to assign sequence of size {} to extended slice of size {}",
                    repl.len(),
                    indices.len()
                )));
            }
            let mut b = l.borrow_mut();
            for (i, v) in indices.into_iter().zip(repl) {
                if i < b.len() {
                    b[i] = v;
                }
            }
            Ok(())
        }
    }

    // ── Iteration ──────────────────────────────────────────────────────────

    pub fn make_iter(&mut self, v: Value) -> Result<Value, Unwind> {
        // An async generator call arrives as a coroutine thunk — force it
        // to its (eagerly materialised) iterator before iterating.
        let v = if matches!(v, Value::Coroutine(_)) {
            self.force_awaitable(v)?
        } else {
            v
        };
        let state = match v {
            Value::Range { start, stop, step } => IterState::Range {
                current: start,
                stop,
                step,
            },
            Value::List(l) => IterState::List { items: l, index: 0 },
            Value::Tuple(t) => IterState::Tuple { items: t, index: 0 },
            Value::Str(s) => {
                // The iterator holds the text as `char`s (four bytes each).
                crate::limits::ensure_alloc_items(s.len(), std::mem::size_of::<char>())?;
                let chars = s.chars().collect();
                IterState::Str { chars, index: 0 }
            }
            // Iterating bytes/bytearray yields each byte as an int
            // (`list(b"\x01\x02")` → `[1, 2]`).
            Value::Bytes(b) => {
                let items: Vec<Value> = b
                    .iter()
                    .map(|byte| Value::Int(VmInt::from(*byte)))
                    .collect();
                IterState::List {
                    items: Rc::new(RefCell::new(items)),
                    index: 0,
                }
            }
            // Dict and set iterators walk the live container and raise
            // CPython's `RuntimeError` if it changes size underneath them.
            Value::Dict(d) => {
                crate::value::IterState::dict_iter(&d, crate::value::DictViewKind::Keys)
            }
            Value::Set(s) => {
                let used = s.borrow().len();
                IterState::Set {
                    set: s,
                    pos: 0,
                    used,
                    remaining: used,
                }
            }
            Value::Iter(it) => return Ok(Value::Iter(it)),
            Value::DictView { kind, dict } => crate::value::IterState::dict_iter(&dict, kind),
            // Iterating an enum class yields its members in definition order
            // (a `Flag`'s canonical, single-bit members only).
            Value::Class(ref c) if Self::is_enum_class(c) => {
                let members = if Self::is_flag_class(c) {
                    Self::flag_canonical_members(c)
                } else {
                    Self::enum_members(c).unwrap_or_default()
                };
                IterState::List {
                    items: Rc::new(RefCell::new(members)),
                    index: 0,
                }
            }
            // Iterating a `Flag` value yields the members it contains.
            Value::Instance(_) if crate::value::flag_member_bits(&v).is_some() => {
                // CPython's `_iter_bits_lsb` refuses a negative value
                // (`class F(Flag): A = -1`).
                if let Some(bits) = crate::value::flag_member_bits(&v).filter(|b| b.is_negative()) {
                    return Err(Unwind::Exception(crate::error::VmException::new(
                        "ValueError",
                        format!("{bits} is not a positive integer"),
                    )));
                }
                let members = Self::flag_decompose(&v).unwrap_or_default();
                IterState::List {
                    items: Rc::new(RefCell::new(members)),
                    index: 0,
                }
            }
            // A user/synthesised instance defining `__iter__` delegates to it
            // (used by the `defaultdict` shim so `for k in dd` / `list(dd)`
            // iterate the backing mapping's keys).
            Value::Instance(ref inst) => {
                // `async for x in obj:` — the async iteration protocol.
                // Async generators share the sync loop's path, but a
                // *hand-written* async iterator defines `__aiter__` /
                // `__anext__`, which `async for` prefers over any `__iter__`.
                let async_iteration = std::mem::take(&mut self.async_iteration);
                if async_iteration && self.find_method(&inst.class, "__aiter__").is_none() {
                    return Err(type_error(format!(
                        "'async for' requires an object with __aiter__ method, got {}",
                        v.type_display_name()
                    )));
                }
                if async_iteration {
                    let aiter = match self.find_method(&inst.class, "__aiter__") {
                        Some(m) => self.call_value(
                            Value::BoundMethod {
                                receiver: Box::new(v.clone()),
                                function: m,
                            },
                            vec![],
                            &[],
                        )?,
                        None => v.clone(),
                    };
                    // CPython never awaits `__aiter__`'s result: a coroutine
                    // (an `async def __aiter__`) has no `__anext__`. An
                    // async generator arrives as a thunk too, and is fine.
                    if let Value::Coroutine(thunk) = &aiter {
                        if !body_is_generator(&thunk.function.body) {
                            return Err(type_error(
                                "'async for' received an object from __aiter__ that does not implement __anext__: coroutine",
                            ));
                        }
                    }
                    // Only an async-generator thunk needs materialising; any
                    // other `__aiter__` result is used as is (CPython never
                    // calls its `__await__`).
                    let aiter = if matches!(aiter, Value::Coroutine(_)) {
                        self.force_awaitable(aiter)?
                    } else {
                        aiter
                    };
                    // An async generator returned from `__aiter__` runs on
                    // the shared generator path; anything else without
                    // `__anext__` is CPython's `TypeError`.
                    let async_genexpr = matches!(&aiter, Value::Iter(it)
                        if matches!(&*it.borrow(), IterState::GenExpr(g)
                            if crate::value::genexpr_is_async(&g.borrow())));
                    let async_gen =
                        as_generator(&aiter).is_some_and(|g| g.borrow().function.is_async);
                    if async_gen || async_genexpr {
                        return self.make_iter(aiter);
                    }
                    let has_anext = matches!(&aiter, Value::Instance(target)
                        if self.find_method(&target.class, "__anext__").is_some());
                    if !has_anext {
                        return Err(type_error(format!(
                            "'async for' received an object from __aiter__ that does not implement __anext__: {}",
                            aiter.type_display_name()
                        )));
                    }
                    // Step it lazily: each `__anext__` runs just before the
                    // loop body that consumes its item, as in CPython.
                    return Ok(Value::Iter(Rc::new(RefCell::new(
                        IterState::AsyncUserIter(aiter),
                    ))));
                }
                if let Some(m) = self.find_method(&inst.class, "__iter__") {
                    let iter_val = self.call_value(
                        Value::BoundMethod {
                            receiver: Box::new(v.clone()),
                            function: m,
                        },
                        vec![],
                        &[],
                    )?;
                    // If `__iter__` returns an object that drives iteration via
                    // `__next__` (commonly `return self`), step it lazily
                    // through `__next__` — recursing into `make_iter` would
                    // loop forever for `return self` (FINDINGS G4), and
                    // draining it eagerly breaks infinite / stateful
                    // iterators.
                    if let Value::Instance(ret) = &iter_val {
                        if self.find_method(&ret.class, "__next__").is_some() {
                            return Ok(Value::Iter(Rc::new(RefCell::new(IterState::UserIter(
                                iter_val,
                            )))));
                        }
                    }
                    return self.make_iter(iter_val);
                }
                // The legacy sequence protocol: `__getitem__` with 0, 1, 2, …
                // until `IndexError`.
                if self.find_method(&inst.class, "__getitem__").is_some() {
                    return Ok(Value::Iter(Rc::new(RefCell::new(IterState::SeqIter {
                        obj: v.clone(),
                        index: 0,
                    }))));
                }
                return Err(type_error(format!(
                    "'{}' object is not iterable",
                    inst.class.name
                )));
            }
            other => {
                return Err(type_error(format!(
                    "'{}' object is not iterable",
                    other.type_name()
                )))
            }
        };
        Ok(Value::Iter(Rc::new(RefCell::new(state))))
    }

    pub fn iter_next(&mut self, it: &Value) -> Result<Option<Value>, Unwind> {
        let Value::Iter(state) = it else {
            return Err(type_error("not an iterator"));
        };
        // A safe point for memory exhaustion: a builtin draining an
        // iterator (`list(map(str, xs))`) runs no statements.
        crate::oom::check()?;
        // Iterator adapters that wrap an inner iterator (Enumerate, Zip, Map,
        // Filter) must recurse into `iter_next` on that inner iterator. The
        // recursion needs `&mut self`, and bumping our own state afterwards
        // needs a fresh `state.borrow_mut()`, so we cannot keep the scrutinee
        // borrow alive across it. Handle the leaf states inline (returning from
        // within the borrow scope) and, for the recursive states, clone out the
        // handles we need and drop the borrow *before* recursing.
        enum Recurse {
            Enumerate(Rc<RefCell<IterState>>),
            Zip(Vec<Rc<RefCell<IterState>>>),
            Map(Value, Rc<RefCell<IterState>>, bool),
            Filter(Value, Rc<RefCell<IterState>>),
            Generator(Rc<RefCell<GeneratorState>>),
            GenExpr(Rc<RefCell<GenExprState>>),
            UserIter(Value),
            AsyncUserIter(Value),
            SeqIter(Value, usize),
        }

        let recurse = {
            let mut guard = state.borrow_mut();
            match &mut *guard {
                IterState::Range {
                    current,
                    stop,
                    step,
                } => {
                    let done = if *step > 0 {
                        *current >= *stop
                    } else {
                        *current <= *stop
                    };
                    return if done {
                        Ok(None)
                    } else {
                        let v = Value::Int(VmInt::from(*current));
                        *current += *step;
                        Ok(Some(v))
                    };
                }
                IterState::List { items, index } => {
                    let l = items.borrow();
                    return if *index >= l.len() {
                        Ok(None)
                    } else {
                        let v = l[*index].clone();
                        *index += 1;
                        Ok(Some(v))
                    };
                }
                IterState::Tuple { items, index } => {
                    return if *index >= items.len() {
                        Ok(None)
                    } else {
                        let v = items[*index].clone();
                        *index += 1;
                        Ok(Some(v))
                    };
                }
                IterState::Str { chars, index } => {
                    return if *index >= chars.len() {
                        Ok(None)
                    } else {
                        let v = Value::Str(Rc::new(chars[*index].to_string()));
                        *index += 1;
                        Ok(Some(v))
                    };
                }
                IterState::Dict {
                    dict,
                    kind,
                    index,
                    used,
                    remaining,
                } => {
                    // An exhausted iterator has let go of its dict (CPython
                    // clears `di_dict`): later mutation is not its business.
                    if *index == usize::MAX {
                        return Ok(None);
                    }
                    let d = dict.borrow();
                    if d.len() != *used {
                        // Sticky, like CPython's `di_used = -1`.
                        *used = usize::MAX;
                        return Err(Unwind::Exception(VmException::new(
                            "RuntimeError",
                            "dictionary changed size during iteration",
                        )));
                    }
                    // `index` is a slot position: holes left by deletions
                    // are stepped over, as CPython's iterator does.
                    let Some((next, k, v)) = d.next_slot(*index) else {
                        *index = usize::MAX;
                        return Ok(None);
                    };
                    if *remaining == 0 {
                        return Err(Unwind::Exception(VmException::new(
                            "RuntimeError",
                            "dictionary keys changed during iteration",
                        )));
                    }
                    *index = next;
                    *remaining -= 1;
                    return Ok(Some(match kind {
                        crate::value::DictViewKind::Keys => k.clone().into_value(),
                        crate::value::DictViewKind::Values => v.clone(),
                        crate::value::DictViewKind::Items => {
                            Value::Tuple(Rc::new(vec![k.clone().into_value(), v.clone()]))
                        }
                    }));
                }
                IterState::Set {
                    set,
                    pos,
                    used,
                    remaining,
                } => {
                    if *pos == usize::MAX {
                        return Ok(None);
                    }
                    let s = set.borrow();
                    if s.len() != *used {
                        *used = usize::MAX;
                        return Err(Unwind::Exception(VmException::new(
                            "RuntimeError",
                            "Set changed size during iteration",
                        )));
                    }
                    let Some((next, k)) = s.next_entry(*pos) else {
                        *pos = usize::MAX;
                        return Ok(None);
                    };
                    *pos = next;
                    *remaining = remaining.saturating_sub(1);
                    return Ok(Some(k.clone().into_value()));
                }
                IterState::ListRev { list, index } => {
                    let l = list.borrow();
                    if *index == 0 || *index > l.len() {
                        *index = 0;
                        return Ok(None);
                    }
                    *index -= 1;
                    return Ok(Some(l[*index].clone()));
                }
                IterState::DictRev {
                    dict,
                    kind,
                    index,
                    used,
                } => {
                    if *index == usize::MAX {
                        return Ok(None);
                    }
                    let d = dict.borrow();
                    if d.len() != *used {
                        *used = usize::MAX;
                        return Err(Unwind::Exception(VmException::new(
                            "RuntimeError",
                            "dictionary changed size during iteration",
                        )));
                    }
                    let Some((at, k, v)) = d.prev_slot(*index) else {
                        *index = usize::MAX;
                        return Ok(None);
                    };
                    *index = at;
                    return Ok(Some(match kind {
                        crate::value::DictViewKind::Keys => k.clone().into_value(),
                        crate::value::DictViewKind::Values => v.clone(),
                        crate::value::DictViewKind::Items => {
                            Value::Tuple(Rc::new(vec![k.clone().into_value(), v.clone()]))
                        }
                    }));
                }
                IterState::Reversed { items, index } => {
                    return if *index >= items.len() {
                        Ok(None)
                    } else {
                        let v = items[*index].clone();
                        *index += 1;
                        Ok(Some(v))
                    };
                }
                IterState::Enumerate { inner, .. } => Recurse::Enumerate(inner.clone()),
                IterState::Zip { inners } => Recurse::Zip(inners.clone()),
                IterState::Map { func, inner, star } => {
                    Recurse::Map(func.clone(), inner.clone(), *star)
                }
                IterState::Filter { func, inner } => Recurse::Filter(func.clone(), inner.clone()),
                IterState::Generator(g) => Recurse::Generator(g.clone()),
                IterState::GenExpr(g) => Recurse::GenExpr(g.clone()),
                IterState::UserIter(obj) => Recurse::UserIter(obj.clone()),
                IterState::AsyncUserIter(obj) => Recurse::AsyncUserIter(obj.clone()),
                IterState::SeqIter { obj, index } => {
                    let i = *index;
                    *index += 1;
                    Recurse::SeqIter(obj.clone(), i)
                }
            }
        };

        // Every state below runs more interpreter code — another
        // `iter_next` for an adapter, a generator body, a `__next__` call —
        // so a chain of a million `(x for x in g)` / `map` / `filter` /
        // `enumerate` / `zip` layers recurses a million native frames deep.
        // Stop at the native-stack floor with a `RecursionError`, as a
        // function call does, instead of overflowing the stack (SIGABRT).
        if self.stack_floor != 0 && crate::stack::stack_pointer() < self.stack_floor {
            return Err(Unwind::Exception(VmException::new(
                "RecursionError",
                "maximum recursion depth exceeded",
            )));
        }
        match recurse {
            Recurse::Enumerate(inner) => match self.iter_next(&Value::Iter(inner))? {
                Some(v) => {
                    let idx = match &mut *state.borrow_mut() {
                        IterState::Enumerate { index, .. } => {
                            let i = *index;
                            *index += 1;
                            i
                        }
                        _ => unreachable!(),
                    };
                    Ok(Some(Value::Tuple(Rc::new(vec![
                        Value::Int(VmInt::from(idx)),
                        v,
                    ]))))
                }
                None => Ok(None),
            },
            Recurse::Zip(inners) => {
                // `zip()` with no iterables is exhausted immediately in CPython.
                // Without this guard the loop below is vacuously satisfied and
                // yields `()` forever — `list(zip())` then grows until the
                // process is OOM-killed.
                if inners.is_empty() {
                    return Ok(None);
                }
                let mut out = Vec::with_capacity(inners.len());
                for i in &inners {
                    match self.iter_next(&Value::Iter(i.clone()))? {
                        Some(v) => out.push(v),
                        None => return Ok(None),
                    }
                }
                Ok(Some(Value::Tuple(Rc::new(out))))
            }
            Recurse::Map(func, inner, star) => match self.iter_next(&Value::Iter(inner))? {
                // A multi-iterable `map` zips its inputs: each item is one
                // tuple of arguments, spread over the callable.
                Some(Value::Tuple(items)) if star => {
                    Ok(Some(self.call_value(func, items.to_vec(), &[])?))
                }
                Some(v) => Ok(Some(self.call_value(func, vec![v], &[])?)),
                None => Ok(None),
            },
            Recurse::Filter(func, inner) => loop {
                match self.iter_next(&Value::Iter(inner.clone()))? {
                    Some(v) => {
                        // `filter(None, xs)` keeps the truthy elements.
                        let keep = if matches!(func, Value::None) {
                            self.is_truthy(&v)?
                        } else {
                            let kv = self.call_value(func.clone(), vec![v.clone()], &[])?;
                            self.is_truthy(&kv)?
                        };
                        if keep {
                            return Ok(Some(v));
                        }
                    }
                    None => return Ok(None),
                }
            },
            Recurse::Generator(g) => self.generator_resume(&g, None, None),
            Recurse::GenExpr(g) => self.genexp_next(&g),
            // A user iterator object: `__next__` until it raises StopIteration.
            Recurse::UserIter(obj) => match self.call_dunder0(&obj, "__next__") {
                Ok(Some(item)) => Ok(Some(item)),
                Ok(None) => Ok(None),
                Err(Unwind::Exception(e)) if e.kind == "StopIteration" => Ok(None),
                Err(e) => Err(e),
            },
            // `__anext__` returns an awaitable: force it, and treat
            // `StopAsyncIteration` as the end.
            Recurse::AsyncUserIter(obj) => {
                let step = match self.call_dunder0(&obj, "__anext__") {
                    // Only a real awaitable may come back (a sync `def
                    // __anext__` returning a plain value, a builtin type, a
                    // user instance without `__await__` ... is rejected).
                    Ok(Some(item)) if !self.is_awaitable(&item) => {
                        let ty = match &item {
                            Value::Native(n) if crate::builtins::is_builtin_type_name(n.name) => {
                                "type".to_owned()
                            }
                            Value::Native(_) => "builtin_function_or_method".to_owned(),
                            Value::Coroutine(_) => "async_generator".to_owned(),
                            other => other.type_display_name().to_string(),
                        };
                        Err(type_error(format!(
                            "'async for' received an invalid object from __anext__: {ty}"
                        )))
                    }
                    Ok(Some(coro)) => self.force_awaitable(coro),
                    Ok(None) => return Ok(None),
                    Err(e) => Err(e),
                };
                match step {
                    Ok(item) => Ok(Some(item)),
                    Err(Unwind::Exception(e)) if exc_is_a(&e, "StopAsyncIteration") => Ok(None),
                    Err(e) => Err(e),
                }
            }
            // Legacy sequence protocol: `obj[i]` until IndexError.
            Recurse::SeqIter(obj, i) => {
                match self.subscript(&obj, &Value::Int(VmInt::from(i as i64))) {
                    Ok(item) => Ok(Some(item)),
                    Err(Unwind::Exception(e))
                        if e.kind == "IndexError" || e.kind == "StopIteration" =>
                    {
                        Ok(None)
                    }
                    Err(e) => Err(e),
                }
            }
        }
    }

    /// Append every remaining item of `it` to `out`. An iterator that knows
    /// how much is left (CPython's `__length_hint__`: a range, list, tuple
    /// or string iterator) has the room reserved up front, and the buffer
    /// otherwise grows fallibly, so `list(range(10**12))` and an unbounded
    /// `list(itertools.count())` raise `MemoryError` as CPython does where a
    /// plain `Vec::push` aborts the process.
    pub fn drain_iter(&mut self, it: &Value, out: &mut Vec<Value>) -> Result<(), Unwind> {
        if let Some(n) = iter_len_hint(it) {
            let n = usize::try_from(n).map_err(|_| crate::limits::memory_error())?;
            crate::limits::try_reserve_items(out, n)?;
        }
        while let Some(x) = self.iter_next(it)? {
            crate::limits::try_push(out, x)?;
        }
        Ok(())
    }

    /// `next(it)` semantics: the next element, or a `StopIteration` carrying
    /// a finished generator's `return` value.
    pub fn iter_next_or_stop(&mut self, it: &Value) -> Result<Value, Unwind> {
        match self.iter_next(it)? {
            Some(v) => Ok(v),
            None => Err(stop_iteration_for(it)),
        }
    }

    // ── Comprehensions ─────────────────────────────────────────────────────

    /// Runs a comprehension and, after it finishes, copies
    /// any walrus (`:=`) target named in `leak_names` from the comprehension's
    /// private scope out into the enclosing `env` — Python leaks the LAST
    /// value of a comprehension walrus target into the containing scope.
    fn run_comprehension_leaking<F>(
        &mut self,
        generators: &[ast::Comprehension],
        leak_names: &[String],
        env: &EnvRef,
        emit: &mut F,
    ) -> Result<(), Unwind>
    where
        F: FnMut(&mut Self, &EnvRef) -> Result<(), Unwind>,
    {
        let scope = Env::new_child(env);
        let res = self.run_comp_recurse(generators, 0, &scope, emit);
        for name in leak_names {
            if let Some(v) = scope.get(name) {
                env.assign_or_create(name, v);
            }
        }
        res
    }

    fn run_comp_recurse<F>(
        &mut self,
        gens: &[ast::Comprehension],
        i: usize,
        env: &EnvRef,
        emit: &mut F,
    ) -> Result<(), Unwind>
    where
        F: FnMut(&mut Self, &EnvRef) -> Result<(), Unwind>,
    {
        if i == gens.len() {
            return emit(self, env);
        }
        let g = &gens[i];
        let iter_val = self.eval_expr(&g.iter, env)?;
        // `[x async for x in it]` follows the `async for` statement's protocol.
        if g.is_async {
            reject_sync_only_async_iterable(&iter_val)?;
        }
        self.async_iteration = g.is_async;
        let it = self.make_iter(iter_val);
        self.async_iteration = false;
        let it = it?;
        while let Some(v) = self.iter_next(&it)? {
            self.assign_target(&g.target, v, env, None)?;
            let mut ok = true;
            for cond in &g.ifs {
                let __ac = self.eval_expr(cond, env)?;
                if !self.is_truthy(&__ac)? {
                    ok = false;
                    break;
                }
            }
            if ok {
                self.run_comp_recurse(gens, i + 1, env, emit)?;
            }
        }
        Ok(())
    }

    fn eval_listcomp(&mut self, c: &ast::ExprListComp, env: &EnvRef) -> Result<Value, Unwind> {
        let out = Rc::new(RefCell::new(Vec::new()));
        let elt = c.elt.clone();
        let out_clone = out.clone();
        let leaks = comprehension_walrus_names(&[&c.elt], &c.generators);
        self.run_comprehension_leaking(&c.generators, &leaks, env, &mut move |this, scope| {
            // PEP 798: `[*x for ...]` spreads each `x` into the result.
            if let Expr::Starred(star) = elt.as_ref() {
                let spread = this.eval_expr(&star.value, scope)?;
                let it = this.make_iter(spread)?;
                while let Some(v) = this.iter_next(&it)? {
                    crate::limits::try_push(&mut out_clone.borrow_mut(), v)?;
                }
                return Ok(());
            }
            let v = this.eval_expr(&elt, scope)?;
            crate::limits::try_push(&mut out_clone.borrow_mut(), v)
        })?;
        let result = std::mem::take(&mut *out.borrow_mut());
        Ok(Value::List(Rc::new(RefCell::new(result))))
    }

    fn eval_setcomp(&mut self, c: &ast::ExprSetComp, env: &EnvRef) -> Result<Value, Unwind> {
        let out = Rc::new(crate::value::FrozenCell::new(crate::pyset::PySet::new()));
        let elt = c.elt.clone();
        let out_clone = out.clone();
        let leaks = comprehension_walrus_names(&[&c.elt], &c.generators);
        self.run_comprehension_leaking(&c.generators, &leaks, env, &mut move |this, scope| {
            // PEP 798: `{*x for ...}` spreads each `x` into the result.
            let items = if let Expr::Starred(star) = elt.as_ref() {
                let spread = this.eval_expr(&star.value, scope)?;
                let it = this.make_iter(spread)?;
                let mut items = Vec::new();
                this.drain_iter(&it, &mut items)?;
                items
            } else {
                vec![this.eval_expr(&elt, scope)?]
            };
            for v in items {
                let k = this.hash_key(&v)?;
                let k = this.settle_key_set(&out_clone, k)?;
                let mut out = out_clone.borrow_mut();
                crate::limits::set_room(&mut out)?;
                out.insert(k);
            }
            Ok(())
        })?;
        let result = std::mem::take(&mut *out.borrow_mut());
        Ok(Value::Set(Rc::new(crate::value::FrozenCell::new(result))))
    }

    fn eval_dictcomp(&mut self, c: &ast::ExprDictComp, env: &EnvRef) -> Result<Value, Unwind> {
        let out: Rc<crate::value::FrozenCell<DictMap>> =
            Rc::new(crate::value::FrozenCell::new(DictMap::new()));
        // No key means PEP 798's `{**d for ...}`: `value` is the mapping
        // to merge in.
        let key_expr = c.key.clone();
        let value_expr = c.value.clone();
        let out_clone = out.clone();
        let mut parts: Vec<&Expr> = vec![&c.value];
        if let Some(k) = c.key.as_deref() {
            parts.push(k);
        }
        let leaks = comprehension_walrus_names(&parts, &c.generators);
        self.run_comprehension_leaking(&c.generators, &leaks, env, &mut move |this, scope| {
            let Some(key_expr) = &key_expr else {
                let mapping = this.eval_expr(&value_expr, scope)?;
                let Some(pairs) = this.mapping_pairs(&mapping)? else {
                    return Err(type_error(format!(
                        "'{}' object is not a mapping",
                        mapping.type_name()
                    )));
                };
                for (k, v) in pairs {
                    let k = this.settle_key_dict(&out_clone, k)?;
                    out_clone.borrow_mut().insert(k, v);
                }
                return Ok(());
            };
            let key_value = this.eval_expr(key_expr, scope)?;
            let k = this.hash_key(&key_value)?;
            let k = this.settle_key_dict(&out_clone, k)?;
            let v = this.eval_expr(&value_expr, scope)?;
            let mut out = out_clone.borrow_mut();
            crate::limits::dict_room(&mut out)?;
            out.insert(k, v);
            Ok(())
        })?;
        let result = std::mem::take(&mut *out.borrow_mut());
        Ok(Value::Dict(Rc::new(crate::value::FrozenCell::new(result))))
    }

    // ── try/except ─────────────────────────────────────────────────────────

    fn exec_try(&mut self, t: &ast::StmtTry, env: &EnvRef) -> Result<(), Unwind> {
        // `try` / `try*` share one AST node, discriminated by `is_star`.
        // Their handler semantics have nothing in common, so they get
        // separate executors (F7: ignoring `is_star` bound the *bare*
        // exception where CPython binds an `ExceptionGroup`).
        if t.is_star {
            return self.exec_try_star(t, env);
        }
        // The statement is a small state machine over its four sections so a
        // generator suspended (`yield`) inside any of them can be re-entered
        // exactly where it stopped: a resume frame names the section, and the
        // `finally` frame carries the outcome it must re-deliver afterwards.
        enum Stage {
            Body,
            Else,
            Handler(usize, VmException),
            Finally(Result<(), Unwind>),
        }
        let mut stage = match self.pop_resume_frame() {
            None | Some(ResumeFrame::TryBody) => Stage::Body,
            Some(ResumeFrame::TryElse) => Stage::Else,
            Some(ResumeFrame::TryHandler { index, exc }) => Stage::Handler(index, *exc),
            Some(ResumeFrame::TryFinally { pending }) => Stage::Finally(match pending {
                None => Ok(()),
                Some(u) => Err(*u),
            }),
            Some(other) => return Err(resume_mismatch(&other)),
        };
        loop {
            stage = match stage {
                Stage::Body => match self.exec_block(&t.body, env) {
                    Ok(()) => Stage::Else,
                    Err(Unwind::Yield(v)) => {
                        self.record_suspend(ResumeFrame::TryBody);
                        return Err(Unwind::Yield(v));
                    }
                    Err(Unwind::Exception(exc)) => {
                        let mut matched = None;
                        for (index, handler) in t.handlers.iter().enumerate() {
                            let ExceptHandler::ExceptHandler(h) = handler;
                            let matches = match &h.type_ {
                                None => true,
                                Some(type_expr) => self.exception_matches(type_expr, &exc, env)?,
                            };
                            if matches {
                                matched = Some(index);
                                break;
                            }
                        }
                        match matched {
                            Some(index) => {
                                let mut exc = exc;
                                self.record_caught_traceback(&mut exc);
                                let ExceptHandler::ExceptHandler(h) = &t.handlers[index];
                                // If the raised exception carried a
                                // user-constructed Instance (typical for
                                // `raise HttpError(code=500, message="boom")`
                                // against a `class!` declaration), bind THAT
                                // instance to the handler name so that
                                // `e.code` / `e.message` work. Otherwise fall
                                // back to the bare `Value::Exception` summary.
                                let value = exception_binding_value(&exc);
                                if let Some(name) = &h.name {
                                    env.set(name.as_str(), value);
                                }
                                Stage::Handler(index, exc)
                            }
                            None => Stage::Finally(Err(Unwind::Exception(exc))),
                        }
                    }
                    Err(other) => Stage::Finally(Err(other)),
                },
                Stage::Else => match self.exec_block(&t.orelse, env) {
                    Err(Unwind::Yield(v)) => {
                        self.record_suspend(ResumeFrame::TryElse);
                        return Err(Unwind::Yield(v));
                    }
                    res => Stage::Finally(res),
                },
                Stage::Handler(index, exc) => {
                    let ExceptHandler::ExceptHandler(h) = &t.handlers[index];
                    // Make this exception the active one so a bare `raise`
                    // inside the handler re-raises it.
                    self.active_exceptions.push(exc.clone());
                    let result = self.exec_block(&h.body, env);
                    self.active_exceptions.pop();
                    let result = chain_context(result, &exc);
                    if let Err(Unwind::Yield(v)) = result {
                        // Suspended inside the handler: the bound name stays
                        // live for the resumed body.
                        self.record_suspend(ResumeFrame::TryHandler {
                            index,
                            exc: Box::new(exc),
                        });
                        return Err(Unwind::Yield(v));
                    }
                    if let Some(name) = &h.name {
                        env.delete(name.as_str());
                    }
                    // An error escaping the handler: finally still runs, and
                    // if finally itself raises, that wins (D5).
                    Stage::Finally(result)
                }
                Stage::Finally(mut pending) => {
                    // An exception on its way out becomes the `__context__`
                    // of anything the `finally` body raises; capture its
                    // traceback now, while the offset is still its raise site.
                    if let Err(Unwind::Exception(e)) = &mut pending {
                        if !t.finalbody.is_empty()
                            && !crate::value::has_exception_traceback(e.value.as_ref())
                        {
                            self.record_caught_traceback(e);
                        }
                    }
                    return match self.exec_block(&t.finalbody, env) {
                        Ok(()) => pending,
                        Err(Unwind::Yield(v)) => {
                            let pending = match pending {
                                Ok(()) => None,
                                Err(u) => Some(Box::new(u)),
                            };
                            self.record_suspend(ResumeFrame::TryFinally { pending });
                            Err(Unwind::Yield(v))
                        }
                        // `finally` raising while another exception was on
                        // its way out: the interrupted one becomes the new
                        // exception's `__context__`, and the new one wins.
                        Err(e) => match &pending {
                            Err(Unwind::Exception(interrupted)) => {
                                chain_context(Err(e), interrupted)
                            }
                            _ => Err(e),
                        },
                    };
                }
            };
        }
    }

    /// `try ... except* E:` — PEP 654 exception-group handling.
    ///
    /// CPython semantics, replicated here (each rule verified against
    /// CPython 3.13):
    ///
    /// 1. A raised exception that is not already a group is wrapped in an
    ///    implicit `ExceptionGroup('', (exc,))` for matching purposes.
    /// 2. Handlers are tried **in order and all of them run** (unlike plain
    ///    `except`, which stops at the first match). Each handler receives an
    ///    exception group containing only its matching members, splitting
    ///    recursively through nested groups and preserving their nesting.
    /// 3. Whatever is left unmatched after every handler is re-raised.
    /// 4. If the original exception was *not* a group and nothing matched, the
    ///    original bare exception propagates — not a wrapper.
    /// 5. Exceptions raised by handler bodies are collected and combined with
    ///    the unhandled remainder, distinguishing *re-raises* from new raises
    ///    the way `_PyExc_PrepReraiseStar` does: a naked `raise` of the bound
    ///    subgroup is merged back with the unhandled remainder into a
    ///    projection of the original group (same nesting, same messages), so
    ///    the canonical log-and-reraise handler propagates
    ///    `ExceptionGroup('g', [ValueError('v'), TypeError('t')])`, not a
    ///    `''`-wrapped pair of fragments. An explicit `raise e` of the bound
    ///    subgroup is a *new* raise (CPython keys on the exception's
    ///    metadata, which `raise e` refreshes). Newly raised exceptions come
    ///    first, the reconstituted projection last; exactly one survivor
    ///    propagates as itself, two or more are wrapped in a fresh
    ///    `ExceptionGroup('', [...])` (downcast rule applied).
    /// 6. `except* ExceptionGroup` / `except* BaseExceptionGroup` is a runtime
    ///    `TypeError`.
    ///
    /// Not modelled: `__context__` / `__cause__` chaining between the
    /// collected exceptions, and CPython's nested "Exception Group Traceback"
    /// rendering for an uncaught group.
    fn exec_try_star(&mut self, t: &ast::StmtTry, env: &EnvRef) -> Result<(), Unwind> {
        let body_res = self.exec_block(&t.body, env);
        let exc = match body_res {
            Ok(()) => {
                let orelse_res = self.exec_block(&t.orelse, env);
                self.exec_block(&t.finalbody, env)?;
                return orelse_res;
            }
            Err(Unwind::Exception(exc)) => exc,
            Err(other) => {
                self.exec_block(&t.finalbody, env)?;
                return Err(other);
            }
        };

        // Rule 1 — `remaining` holds whatever is still unhandled. It starts as
        // the raised group, or — when a *bare* exception was raised — as that
        // bare exception, which each handler tests directly and, on a match,
        // wraps in the implicit `ExceptionGroup('', (exc,))`. Keeping the bare
        // form here (rather than pre-wrapping) is what makes rule 4 work and
        // what gives the wrapper CPython's tuple-shaped `args[1]`; a *derived*
        // group from a split gets a list, as `BaseExceptionGroup.derive` does.
        let raised_value = match &exc.value {
            Some(v @ (Value::Instance(_) | Value::Exception { .. })) => v.clone(),
            _ => Value::Exception {
                kind: Rc::new(exc.kind.clone()),
                message: Rc::new(exc.message.clone()),
                args: Rc::new(exc_fallback_args(&exc.message)),
                chain: None,
            },
        };
        let was_group = crate::value::exception_group_subs(&raised_value).is_some();
        // Kept for the rule-5 projection: reraised subgroups and the
        // unhandled remainder are merged back into this group's shape.
        let orig_value = raised_value.clone();
        let mut remaining: Option<Value> = Some(raised_value);

        let mut any_matched = false;
        // Rule 5's two buckets: genuinely new exceptions raised by handler
        // bodies, and naked re-raises of the bound subgroup.
        let mut raised: Vec<Value> = Vec::new();
        let mut reraised: Vec<Value> = Vec::new();

        for handler in &t.handlers {
            let ExceptHandler::ExceptHandler(h) = handler;
            let Some(type_expr) = h.type_.as_deref() else {
                // The parser rejects a bare `except*:` before we get here;
                // treat it defensively as matching nothing.
                continue;
            };
            if let Some(banned) = self.except_star_names_group_type(type_expr) {
                self.exec_block(&t.finalbody, env)?;
                return Err(type_error(format!(
                    "catching {banned} with except* is not allowed. Use except instead."
                )));
            }
            let Some(current) = remaining.take() else {
                break;
            };
            let (matched, rest) = if crate::value::exception_group_subs(&current).is_some() {
                self.split_exception_group(&current, type_expr, env)?
            } else if self.exception_value_matches(type_expr, &current, env)? {
                let kind = if crate::value::is_base_only_exception(&current) {
                    "BaseExceptionGroup"
                } else {
                    "ExceptionGroup"
                };
                (
                    Some(crate::value::make_exception_group(
                        kind,
                        "",
                        vec![current.clone()],
                        true,
                    )),
                    None,
                )
            } else {
                (None, Some(current))
            };
            remaining = rest;
            let Some(matched) = matched else {
                continue;
            };
            any_matched = true;
            if let Some(name) = &h.name {
                env.set(name.as_str(), matched.clone());
            }
            let Unwind::Exception(mut active) = self.value_to_exception(matched.clone()) else {
                unreachable!("value_to_exception always yields Unwind::Exception")
            };
            // Mark the pushed active exception so a naked `raise` (which
            // clones it) is recognisable as a PEP 654 re-raise below.
            active.star_handler_reraise = true;
            self.active_exceptions.push(active);
            let result = self.exec_block(&h.body, env);
            self.active_exceptions.pop();
            if let Some(name) = &h.name {
                env.delete(name.as_str());
            }
            match result {
                Ok(()) => {}
                Err(Unwind::Exception(e)) => {
                    // Rule 5 — collect, keep running later handlers. A naked
                    // `raise` of the bound subgroup (marker + identity) is a
                    // re-raise CPython merges back into the original group;
                    // anything else — `raise e` included — is a new raise.
                    let value = e.value.clone().unwrap_or_else(|| Value::Exception {
                        kind: Rc::new(e.kind.clone()),
                        message: Rc::new(e.message.clone()),
                        args: Rc::new(exc_fallback_args(&e.message)),
                        chain: None,
                    });
                    if e.star_handler_reraise
                        && crate::value::exception_values_identical(&value, &matched)
                    {
                        reraised.push(value);
                    } else {
                        raised.push(value);
                    }
                }
                // `return` / `break` / `continue` out of an `except*` body is
                // a CPython *compile* error, reported at check time as
                // `tyc::return_in_except_star`. Should a program reach here
                // anyway, propagating is the least surprising behaviour.
                Err(other) => {
                    self.exec_block(&t.finalbody, env)?;
                    return Err(other);
                }
            }
        }

        self.exec_block(&t.finalbody, env)?;

        // Rule 4 — an unmatched bare exception propagates unwrapped, with its
        // original frames (so the traceback is unchanged).
        if !any_matched && !was_group && raised.is_empty() && reraised.is_empty() {
            return Err(Unwind::Exception(exc));
        }

        // Rule 5 — combine handler failures with the unhandled remainder.
        // New raises come first; the naked re-raises and the remainder are
        // both derived from the original group, so they merge back into a
        // single projection of it — appended last, as CPython does.
        let mut finals = raised;
        if was_group {
            let mut keep: Vec<Value> = Vec::new();
            for v in &reraised {
                crate::value::collect_exception_leaves(v, &mut keep);
            }
            if let Some(rest) = &remaining {
                crate::value::collect_exception_leaves(rest, &mut keep);
            }
            if let Some(projection) = crate::value::project_exception_group(&orig_value, &keep) {
                finals.push(projection);
            }
        } else {
            // A bare original: its naked re-raise propagates the implicit
            // wrapper unchanged — CPython 3.13 gives
            // `ExceptionGroup('', (ValueError('v'),))`, not the bare value.
            finals.extend(reraised);
            if let Some(rest) = remaining {
                finals.push(rest);
            }
        }
        match finals.len() {
            0 => Ok(()),
            1 => Err(self.value_to_exception(finals.remove(0))),
            _ => {
                let kind = crate::value::exception_group_kind_for(&finals);
                Err(self.value_to_exception(crate::value::make_exception_group(
                    kind, "", finals, false,
                )))
            }
        }
    }

    /// `except* ExceptionGroup` / `except* BaseExceptionGroup` is rejected by
    /// CPython at runtime (`TypeError`), because splitting a group by a group
    /// type is meaningless. Returns the offending name when `type_expr` — or
    /// any member of a tuple of types — is one of them.
    fn except_star_names_group_type(&self, type_expr: &Expr) -> Option<String> {
        fn walk(e: &Expr) -> Option<String> {
            match e {
                Expr::Tuple(t) => t.elts.iter().find_map(walk),
                Expr::Name(n) if crate::value::is_exception_group_kind(n.id.as_str()) => {
                    Some(n.id.as_str().to_owned())
                }
                _ => None,
            }
        }
        walk(type_expr)
    }

    /// Split `group` by `type_expr` into `(matched, rest)`, both exception
    /// groups derived from `group` (same kind and message) or `None` when the
    /// side is empty. Recurses through nested groups, preserving their
    /// nesting — CPython's `BaseExceptionGroup.split` behaviour.
    fn split_exception_group(
        &mut self,
        group: &Value,
        type_expr: &Expr,
        env: &EnvRef,
    ) -> Result<(Option<Value>, Option<Value>), Unwind> {
        // CPython tests the group itself first: `except* Exception` against an
        // `ExceptionGroup` matches the *whole* group rather than recursing.
        if self.exception_value_matches(type_expr, group, env)? {
            return Ok((Some(group.clone()), None));
        }
        let message = match group {
            Value::Exception { message, .. } => (**message).clone(),
            _ => return Ok((None, Some(group.clone()))),
        };
        let subs = crate::value::exception_group_subs(group).unwrap_or_default();
        let mut matched: Vec<Value> = Vec::new();
        let mut rest: Vec<Value> = Vec::new();
        for sub in subs {
            if crate::value::exception_group_subs(&sub).is_some() {
                let (m, r) = self.split_exception_group(&sub, type_expr, env)?;
                if let Some(m) = m {
                    matched.push(m);
                }
                if let Some(r) = r {
                    rest.push(r);
                }
            } else if self.exception_value_matches(type_expr, &sub, env)? {
                matched.push(sub);
            } else {
                rest.push(sub);
            }
        }
        // A derived side keeps the source group's cause, context and
        // traceback, as CPython's `split` copies them.
        let chain = crate::value::exception_chain(group);
        let build = |items: Vec<Value>| {
            if items.is_empty() {
                None
            } else {
                // Each derived side goes through `BaseExceptionGroup.__new__`
                // in CPython, so its kind is recomputed per side: splitting
                // `BaseExceptionGroup("g", [ValueError("v"), KeyboardInterrupt()])`
                // by `except* ValueError` binds an *ExceptionGroup* on the
                // matched side (verified on 3.13), not the parent's kind.
                let kind = crate::value::exception_group_kind_for(&items);
                Some(crate::value::with_exception_chain(
                    crate::value::make_exception_group(kind, &message, items, false),
                    chain.clone(),
                ))
            }
        };
        Ok((build(matched), build(rest)))
    }

    /// `BaseExceptionGroup.split` / `.subgroup` / `.derive` called as
    /// methods. The condition is an exception type, a tuple of them, or a
    /// predicate called with each exception (the group itself first).
    fn exception_group_method(
        &mut self,
        group: &Value,
        method: &str,
        args: Vec<Value>,
    ) -> Result<Value, Unwind> {
        let [arg] = <[Value; 1]>::try_from(args).map_err(|a| {
            type_error(format!(
                "{method}() takes exactly one argument ({} given)",
                a.len()
            ))
        })?;
        if method == "derive" {
            let message = match group {
                Value::Exception { message, .. } => (**message).clone(),
                _ => String::new(),
            };
            let items = match &arg {
                Value::List(l) => l.borrow().clone(),
                Value::Tuple(t) => (**t).clone(),
                other => {
                    return Err(type_error(format!(
                        "second argument (exceptions) must be a sequence, not {}",
                        other.type_display_name()
                    )))
                }
            };
            if items.is_empty() {
                return Err(Unwind::Exception(crate::error::VmException::new(
                    "ValueError",
                    "second argument (exceptions) must be a non-empty sequence",
                )));
            }
            if let Some(i) = items
                .iter()
                .position(|v| !crate::value::is_exception_value(v))
            {
                return Err(Unwind::Exception(crate::error::VmException::new(
                    "ValueError",
                    format!("Item {i} of second argument (exceptions) is not an exception"),
                )));
            }
            let kind = crate::value::exception_group_kind_for(&items);
            return Ok(crate::value::make_exception_group(
                kind,
                &message,
                items,
                matches!(arg, Value::Tuple(_)),
            ));
        }
        let is_type = |v: &Value| match v {
            Value::Class(c) => c.is_exception,
            Value::Native(n) => builtin_exc_mro(n.name).is_some(),
            _ => false,
        };
        let by_type = is_type(&arg) || matches!(&arg, Value::Tuple(t) if t.iter().all(is_type));
        let callable = match &arg {
            // A builtin type such as `bool` is a class, not a predicate.
            Value::Native(n) => !crate::builtins::is_builtin_type_name(n.name),
            Value::Function(_) | Value::BoundMethod { .. } => true,
            Value::Instance(inst) => self.find_method(&inst.class, "__call__").is_some(),
            _ => false,
        };
        if !by_type && !callable {
            return Err(type_error(
                "expected an exception type, a tuple of exception types, or a callable (other than a class)",
            ));
        }
        let isinstance = self.builtin_globals.get("isinstance").cloned();
        let mut matches = |interp: &mut Self, v: &Value| -> Result<bool, Unwind> {
            let r = if by_type {
                let f = isinstance.clone().unwrap_or(Value::None);
                interp.call_value(f, vec![v.clone(), arg.clone()], &[])?
            } else {
                interp.call_value(arg.clone(), vec![v.clone()], &[])?
            };
            interp.is_truthy(&r)
        };
        let (m, r) = self.split_group_by(group, &mut matches)?;
        Ok(match method {
            "subgroup" => m.unwrap_or(Value::None),
            _ => Value::Tuple(Rc::new(vec![
                m.unwrap_or(Value::None),
                r.unwrap_or(Value::None),
            ])),
        })
    }

    /// The splitting behind [`Self::split_exception_group`] with an
    /// arbitrary leaf test.
    fn split_group_by(
        &mut self,
        group: &Value,
        matches: &mut dyn FnMut(&mut Self, &Value) -> Result<bool, Unwind>,
    ) -> Result<(Option<Value>, Option<Value>), Unwind> {
        if matches(self, group)? {
            return Ok((Some(group.clone()), None));
        }
        let message = match group {
            Value::Exception { message, .. } => (**message).clone(),
            _ => return Ok((None, Some(group.clone()))),
        };
        let subs = crate::value::exception_group_subs(group).unwrap_or_default();
        let mut matched: Vec<Value> = Vec::new();
        let mut rest: Vec<Value> = Vec::new();
        for sub in subs {
            if crate::value::exception_group_subs(&sub).is_some() {
                let (m, r) = self.split_group_by(&sub, matches)?;
                matched.extend(m);
                rest.extend(r);
            } else if matches(self, &sub)? {
                matched.push(sub);
            } else {
                rest.push(sub);
            }
        }
        let chain = crate::value::exception_chain(group);
        let build = |items: Vec<Value>| {
            (!items.is_empty()).then(|| {
                let kind = crate::value::exception_group_kind_for(&items);
                crate::value::with_exception_chain(
                    crate::value::make_exception_group(kind, &message, items, false),
                    chain.clone(),
                )
            })
        };
        Ok((build(matched), build(rest)))
    }

    /// `exception_matches` for a raw exception *value* rather than an
    /// in-flight [`VmException`] — the leaf test used by group splitting.
    fn exception_value_matches(
        &mut self,
        type_expr: &Expr,
        value: &Value,
        env: &EnvRef,
    ) -> Result<bool, Unwind> {
        let Unwind::Exception(exc) = self.value_to_exception(value.clone()) else {
            return Ok(false);
        };
        self.exception_matches(type_expr, &exc, env)
    }

    fn exception_matches(
        &mut self,
        type_expr: &Expr,
        exc: &VmException,
        env: &EnvRef,
    ) -> Result<bool, Unwind> {
        // Allow tuple of types.
        if let Expr::Tuple(t) = type_expr {
            for e in &t.elts {
                if self.exception_matches(e, exc, env)? {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        // Try to resolve to a name (e.g. `ValueError`); if it isn't bound,
        // accept any name match against the exception's `kind`.
        if let Expr::Name(n) = type_expr {
            let name = n.id.as_str();
            // Direct name match, or a builtin-exception-hierarchy match
            // (e.g. `except ArithmeticError` catching `ZeroDivisionError`,
            // `except LookupError` catching `KeyError`/`IndexError`,
            // `except OSError` catching `FileNotFoundError`).
            if name == exc.kind || builtin_exc_is_a(&exc.kind, name) {
                return Ok(true);
            }
            // Class-hierarchy match: if the exception carries a user
            // Instance, walk its MRO against the named class.
            if let Some(Value::Instance(inst)) = &exc.value {
                if let Ok(Value::Class(target)) = self.eval_expr(type_expr, env) {
                    if class_is_subclass(&inst.class, &target) {
                        return Ok(true);
                    }
                }
                // `except KeyError` catching `class MyKeyError(KeyError):` —
                // the builtin base is recorded on the class (it has no
                // `Value::Class`), so consult it directly.
                if class_has_builtin_exc_base(&inst.class, name) {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        // An attribute-qualified class — `except json.JSONDecodeError`,
        // `except asyncio.CancelledError`, `except errors.AppError` — resolves
        // to whatever the module exports: a user (or VM-synthesised) class,
        // matched by identity / MRO / recorded builtin base, or a native
        // exception constructor, matched by the kind it constructs. Anything
        // that fails to evaluate does not match (CPython would raise at the
        // handler; the VM stays lenient).
        match self.eval_expr(type_expr, env) {
            Ok(Value::Class(target)) => {
                if target.name == exc.kind || builtin_exc_is_a(&exc.kind, &target.name) {
                    return Ok(true);
                }
                if let Some(Value::Instance(inst)) = &exc.value {
                    if class_is_subclass(&inst.class, &target)
                        || class_has_builtin_exc_base(&inst.class, &target.name)
                    {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Ok(Value::Native(nf)) => {
                Ok(nf.name == exc.kind || builtin_exc_is_a(&exc.kind, nf.name))
            }
            _ => Ok(false),
        }
    }

    pub(crate) fn value_to_exception(&self, v: Value) -> Unwind {
        match v {
            Value::Exception {
                ref kind,
                ref message,
                ..
            } => {
                // Keep the full value (carrying `args`) attached so the
                // handler can bind it and `e.args` survives.
                let k = (**kind).clone();
                // An exception group's traceback summary line is its `str()`
                // — `ExceptionGroup: g (2 sub-exceptions)` — not the bare
                // group message. (The VM prints that one line; it does not
                // reproduce CPython's nested "Exception Group Traceback"
                // rendering of each member.)
                let m = if crate::value::is_exception_group_kind(&k) {
                    v.py_str()
                } else {
                    (**message).clone()
                };
                Unwind::Exception(VmException::new(k, m).with_value(v))
            }
            Value::Instance(i) => {
                let cls_name = i.class.name.clone();
                // The displayed message follows `str(exc)` (single arg → that
                // arg, multi → the args tuple, KeyError repr-quoting) so an
                // uncaught `raise AppError("boom")` shows `AppError: boom`, not
                // `AppError: ('boom',)`. `py_str` on an exception instance
                // routes through that logic. Non-exception instances fall back
                // to the `args` / `message` field convention.
                let msg = if i.class.is_exception {
                    Value::Instance(i.clone()).py_str()
                } else {
                    let fields = i.fields.borrow();
                    fields
                        .get("args")
                        .or_else(|| fields.get("message"))
                        .map(|v| v.py_str())
                        .unwrap_or_default()
                };
                Unwind::Exception(VmException::new(cls_name, msg).with_value(Value::Instance(i)))
            }
            other => {
                Unwind::Exception(VmException::new("Exception", other.py_str()).with_value(other))
            }
        }
    }

    // ── with ───────────────────────────────────────────────────────────────

    fn exec_with(&mut self, w: &ast::StmtWith, env: &EnvRef) -> Result<(), Unwind> {
        // `async with` shares the sync path: `__aenter__` / `__aexit__` are
        // preferred when present, and awaitable results are forced (the VM
        // runs awaits sequentially).
        let is_async = w.is_async;
        // Each context-manager value must support .__enter__ / .__exit__.
        // Re-entering a generator suspended inside the body skips the
        // `__enter__` phase: the managers are already entered.
        let entered: Vec<Value> = match self.pop_resume_frame() {
            Some(ResumeFrame::WithBody { entered }) => entered,
            Some(other) => return Err(resume_mismatch(&other)),
            None => {
                let mut entered: Vec<Value> = Vec::with_capacity(w.items.len());
                for item in &w.items {
                    let cm = self.eval_expr(&item.context_expr, env)?;
                    // An `@asynccontextmanager` factory call arrives as a
                    // coroutine thunk; force it before probing the protocol.
                    let cm = if matches!(cm, Value::Coroutine(_)) {
                        self.force_awaitable(cm)?
                    } else {
                        cm
                    };
                    // Strict context-manager protocol: __enter__ must exist.
                    // The file shim in `ffi.rs` returns the file object itself
                    // from __enter__, so a `with open(...) as f:` block binds
                    // `f` to the file. A value without the protocol (a bare
                    // generator missing its `@contextmanager`, an int, …) is
                    // CPython's TypeError, not an AttributeError.
                    let enter = if is_async {
                        self.get_attr(&cm, "__aenter__")
                            .or_else(|_| self.get_attr(&cm, "__enter__"))
                    } else {
                        self.get_attr(&cm, "__enter__")
                    };
                    let enter = match enter {
                        Ok(e) => e,
                        Err(e) if crate::builtins::is_attribute_error_unwind(&e) => {
                            let tn = match &cm {
                                Value::Instance(i) => i.class.name.clone(),
                                other => other.type_name().to_owned(),
                            };
                            return Err(type_error(format!(
                                "'{tn}' object does not support the {}context manager protocol",
                                if is_async { "asynchronous " } else { "" }
                            )));
                        }
                        Err(e) => return Err(e),
                    };
                    let val = self.call_value(enter, vec![], &[])?;
                    let val = self.force_awaitable(val)?;
                    if let Some(t) = &item.optional_vars {
                        self.assign_target(t, val, env, None)?;
                    }
                    entered.push(cm);
                }
                entered
            }
        };
        let mut body_res = self.exec_block(&w.body, env);
        if let Err(Unwind::Yield(v)) = body_res {
            // Suspended inside the body: `__exit__` runs when the generator
            // resumes and the body completes (or is closed).
            self.record_suspend(ResumeFrame::WithBody { entered });
            return Err(Unwind::Yield(v));
        }
        // Call __exit__ on each, in reverse order. When the body raised, pass
        // the exception info `(exc_type, exc_value, None)` and honour a truthy
        // return value by SUPPRESSING the exception (CPython protocol).
        for cm in entered.into_iter().rev() {
            let exit_attr = if is_async {
                self.get_attr(&cm, "__aexit__")
                    .or_else(|_| self.get_attr(&cm, "__exit__"))
            } else {
                self.get_attr(&cm, "__exit__")
            };
            if let Ok(exit) = exit_attr {
                let (et, ev) = match &body_res {
                    Err(Unwind::Exception(exc)) => {
                        let value = match &exc.value {
                            Some(v) => v.clone(),
                            None => Value::Exception {
                                kind: Rc::new(exc.kind.clone()),
                                message: Rc::new(exc.message.clone()),
                                args: Rc::new(exc_fallback_args(&exc.message)),
                                chain: None,
                            },
                        };
                        let etype = match &exc.value {
                            Some(Value::Instance(i)) => Value::Class(i.class.clone()),
                            _ => crate::builtins::make_builtin_type(&exc.kind),
                        };
                        (etype, value)
                    }
                    _ => (Value::None, Value::None),
                };
                let raised = matches!(&body_res, Err(Unwind::Exception(_)));
                let suppressed = self.call_value(exit, vec![et, ev, Value::None], &[])?;
                let suppressed = self.force_awaitable(suppressed)?;
                if raised && self.is_truthy(&suppressed)? {
                    body_res = Ok(());
                }
            }
        }
        body_res
    }

    // ── match ──────────────────────────────────────────────────────────────

    fn exec_match(&mut self, m: &ast::StmtMatch, env: &EnvRef) -> Result<(), Unwind> {
        // Re-entering a generator suspended inside a case body: the captures
        // are already bound, so jump straight back into that body.
        match self.pop_resume_frame() {
            None => {}
            Some(ResumeFrame::MatchCase { index }) => {
                return self.exec_match_case_body(&m.cases[index].body, index, env);
            }
            Some(other) => return Err(resume_mismatch(&other)),
        }
        let subject = self.eval_expr(&m.subject, env)?;
        for (index, case) in m.cases.iter().enumerate() {
            // Pattern captures bind tentatively into a child scope so a
            // *failed* pattern can't leak partial captures into `env`.
            // Once the pattern (and its guard) accept, we lift those
            // captures into the surrounding scope and execute the body
            // there — Python's `match` doesn't introduce a new scope per
            // arm, so writes inside the body must reach the outer
            // function's bindings.
            let scope = Env::new_child(env);
            if self.pattern_matches(&case.pattern, &subject, &scope)? {
                let ok = match &case.guard {
                    Some(g) => {
                        let gv = self.eval_expr(g, &scope)?;
                        self.is_truthy(&gv)?
                    }
                    None => true,
                };
                if ok {
                    for (name, value) in scope.snapshot() {
                        env.assign_or_create(&name, value);
                    }
                    return self.exec_match_case_body(&case.body, index, env);
                }
            }
        }
        Ok(())
    }

    /// A `case` body, resumable across a `yield` inside it.
    fn exec_match_case_body(
        &mut self,
        body: &[Stmt],
        index: usize,
        env: &EnvRef,
    ) -> Result<(), Unwind> {
        match self.exec_block(body, env) {
            Err(Unwind::Yield(v)) => {
                self.record_suspend(ResumeFrame::MatchCase { index });
                Err(Unwind::Yield(v))
            }
            other => other,
        }
    }

    fn pattern_matches(
        &mut self,
        pat: &Pattern,
        subject: &Value,
        env: &EnvRef,
    ) -> Result<bool, Unwind> {
        use Pattern::*;
        match pat {
            MatchValue(v) => {
                let target = self.eval_expr(&v.value, env)?;
                Ok(subject.py_eq(&target))
            }
            MatchSingleton(s) => Ok(matches!(
                (&s.value, subject),
                (ast::Singleton::None, Value::None)
                    | (ast::Singleton::True, Value::Bool(true))
                    | (ast::Singleton::False, Value::Bool(false))
            )),
            MatchAs(a) => {
                let inner_ok = match &a.pattern {
                    Some(inner) => self.pattern_matches(inner, subject, env)?,
                    None => true,
                };
                if inner_ok {
                    if let Some(name) = &a.name {
                        env.set(name.as_str(), subject.clone());
                    }
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            MatchOr(o) => {
                for p in &o.patterns {
                    if self.pattern_matches(p, subject, env)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            MatchSequence(s) => match subject {
                Value::List(l) => self.pattern_match_seq(&s.patterns, &l.borrow(), env),
                Value::Tuple(t) => self.pattern_match_seq(&s.patterns, t, env),
                // A `range` is a `collections.abc.Sequence`, so CPython
                // matches it against a sequence pattern. The arity is
                // checked before materialising, so `case [x]` against
                // `range(10**9)` fails without building the list.
                Value::Range { start, stop, step } => {
                    let len = range_len(*start, *stop, *step);
                    let has_star = s
                        .patterns
                        .iter()
                        .any(|p| matches!(p, ast::Pattern::MatchStar(_)));
                    if !has_star && len != s.patterns.len() {
                        return Ok(false);
                    }
                    if has_star && len + 1 < s.patterns.len() {
                        return Ok(false);
                    }
                    let items: Vec<Value> = (0..len)
                        .map(|i| Value::Int(crate::value::VmInt::from(start + (i as i64) * step)))
                        .collect();
                    self.pattern_match_seq(&s.patterns, &items, env)
                }
                _ => Ok(false),
            },
            MatchClass(c) => self.pattern_match_class(c, subject, env),
            MatchMapping(m) => self.pattern_match_mapping(m, subject, env),
            // `MatchStar` only appears *inside* a sequence pattern (we
            // dispatch it there); seeing it here means a star pattern at
            // top level, which Python rejects with a SyntaxError. Treat
            // as a non-match rather than crashing.
            MatchStar(_) => Ok(false),
        }
    }

    /// FINDINGS #30 — mapping pattern (`case {"k": v, **rest}`). Matches
    /// against a dict subject, binds nested patterns for each named key,
    /// and (if present) captures the remaining keys into `rest`.
    fn pattern_match_mapping(
        &mut self,
        m: &ast::PatternMatchMapping,
        subject: &Value,
        env: &EnvRef,
    ) -> Result<bool, Unwind> {
        let Value::Dict(d) = subject else {
            return Ok(false);
        };
        // Evaluate the key expressions, then look each up in the dict.
        let mut matched_keys: Vec<HashKey> = Vec::with_capacity(m.keys.len());
        for (key_expr, pat) in m.keys.iter().zip(m.patterns.iter()) {
            let key_val = self.eval_expr(key_expr, env)?;
            let key = self.dict_probe_key(d, &key_val)?;
            let value = match d.borrow().get(&key) {
                Some(v) => v.clone(),
                None => return Ok(false),
            };
            if !self.pattern_matches(pat, &value, env)? {
                return Ok(false);
            }
            matched_keys.push(key);
        }
        if let Some(rest_name) = &m.rest {
            // Build a new dict of the keys we *didn't* consume.
            let mut rest_map: DictMap = DictMap::new();
            for (k, v) in d.borrow().iter() {
                if !matched_keys.iter().any(|seen| seen == k) {
                    rest_map.insert(k.clone(), v.clone());
                }
            }
            env.set(
                rest_name.as_str(),
                Value::Dict(Rc::new(crate::value::FrozenCell::new(rest_map))),
            );
        }
        Ok(true)
    }

    fn pattern_match_seq(
        &mut self,
        patterns: &[Pattern],
        items: &[Value],
        env: &EnvRef,
    ) -> Result<bool, Unwind> {
        let star_idx = patterns
            .iter()
            .position(|p| matches!(p, Pattern::MatchStar(_)));
        if let Some(s) = star_idx {
            let before = s;
            let after = patterns.len() - s - 1;
            if items.len() < before + after {
                return Ok(false);
            }
            for (p, v) in patterns[..before].iter().zip(items[..before].iter()) {
                if !self.pattern_matches(p, v, env)? {
                    return Ok(false);
                }
            }
            let mid = &items[before..items.len() - after];
            if let Pattern::MatchStar(star) = &patterns[s] {
                if let Some(name) = &star.name {
                    env.set(
                        name.as_str(),
                        Value::List(Rc::new(RefCell::new(mid.to_vec()))),
                    );
                }
            }
            for (p, v) in patterns[s + 1..]
                .iter()
                .zip(items[items.len() - after..].iter())
            {
                if !self.pattern_matches(p, v, env)? {
                    return Ok(false);
                }
            }
            Ok(true)
        } else {
            if patterns.len() != items.len() {
                return Ok(false);
            }
            for (p, v) in patterns.iter().zip(items.iter()) {
                if !self.pattern_matches(p, v, env)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
    }

    fn pattern_match_class(
        &mut self,
        c: &ast::PatternMatchClass,
        subject: &Value,
        env: &EnvRef,
    ) -> Result<bool, Unwind> {
        // Built-in type-class patterns: `case str(): ...`, `case int() as
        // n:`, etc. Match by Python type (PEP 634 §11.8.7). The single
        // positional argument is the "self" capture per PEP 634; multiple
        // positional args against a built-in type are not legal.
        if let Expr::Name(n) = c.cls.as_ref() {
            let head = n.id.as_str();
            let matched = matches!(
                (head, subject),
                ("str", Value::Str(_))
                    | ("int", Value::Int(_))
                    | ("int", Value::Bool(_))
                    | ("float", Value::FloatData(_))
                    | ("bool", Value::Bool(_))
                    | ("bytes", Value::Bytes(_))
                    | ("list", Value::List(_))
                    | ("tuple", Value::Tuple(_))
                    | ("dict", Value::Dict(_))
                    | ("set", Value::Set(_))
                    | ("frozenset", Value::Set(_))
            );
            if matched {
                // A single positional pattern means "bind whole subject" for
                // built-in types (PEP 634). Reject multi-positional which is
                // a class-arg-count mismatch.
                if c.arguments.patterns.len() > 1 {
                    return Ok(false);
                }
                if let Some(p) = c.arguments.patterns.first() {
                    if !self.pattern_matches(p, subject, env)? {
                        return Ok(false);
                    }
                }
                // No keyword patterns on built-ins.
                return Ok(c.arguments.keywords.is_empty());
            }
            // If we recognise the head name but didn't match, fall through —
            // the subject isn't of that built-in type.
            if matches!(
                head,
                "str"
                    | "int"
                    | "float"
                    | "bool"
                    | "bytes"
                    | "list"
                    | "tuple"
                    | "dict"
                    | "set"
                    | "frozenset"
            ) {
                return Ok(false);
            }
        }
        let cls = self.eval_expr(&c.cls, env)?;
        // Native ADTs first.
        match (&cls, subject) {
            (Value::Class(klass), Value::Instance(inst)) => {
                if !class_is_subclass(&inst.class, klass) {
                    return Ok(false);
                }
                // Positional patterns map to fields in declaration order
                // (`__match_args__`); more sub-patterns than fields is the
                // TypeError CPython raises.
                if c.arguments.patterns.len() > klass.fields.len() {
                    return Err(type_error(format!(
                        "{}() accepts {} positional sub-pattern{} ({} given)",
                        klass.name,
                        klass.fields.len(),
                        if klass.fields.len() == 1 { "" } else { "s" },
                        c.arguments.patterns.len()
                    )));
                }
                for (i, p) in c.arguments.patterns.iter().enumerate() {
                    let Some(field) = klass.fields.get(i) else {
                        return Ok(false);
                    };
                    let v = inst
                        .fields
                        .borrow()
                        .get(&field.name)
                        .cloned()
                        .unwrap_or(Value::None);
                    if !self.pattern_matches(p, &v, env)? {
                        return Ok(false);
                    }
                }
                // Keyword patterns.
                for kw in c.arguments.keywords.iter() {
                    let v = inst
                        .fields
                        .borrow()
                        .get(kw.attr.as_str())
                        .cloned()
                        .unwrap_or(Value::None);
                    if !self.pattern_matches(&kw.pattern, &v, env)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            // Match `Ok(x)` / `Err(e)` on the native ADT.
            (_, Value::ResultOk(v)) | (_, Value::ResultErr(v)) => {
                let want_ok = matches!(subject, Value::ResultOk(_));
                let name = if let Expr::Name(n) = c.cls.as_ref() {
                    Some(n.id.as_str())
                } else if let Expr::Attribute(a) = c.cls.as_ref() {
                    Some(a.attr.as_str())
                } else {
                    None
                };
                let pattern_matches =
                    matches!((name, want_ok), (Some("Ok"), true) | (Some("Err"), false));
                if !pattern_matches {
                    return Ok(false);
                }
                if let Some(p) = c.arguments.patterns.first() {
                    if !self.pattern_matches(p, v, env)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

// ── Helpers ────────────────────────────────────────────────────────────────

fn number_to_value(n: &Number) -> Value {
    match n {
        // Ruff exposes the source-spelled int via `as_str`, which is the
        // safe path for values too big for `i64` (FINDINGS #19). Fall back
        // to `as_i64` for the common small-literal case.
        Number::Int(i) => {
            if let Some(small) = i.as_i64() {
                // Common case: the literal fits `i64`, so build `Small` directly
                // without ever constructing a `BigInt`.
                Value::Int(VmInt::Small(small))
            } else {
                let s = format!("{i}");
                Value::Int(VmInt::from(
                    s.parse::<BigInt>().unwrap_or_else(|_| BigInt::from(0)),
                ))
            }
        }
        Number::Float(x) => Value::Float(*x),
        // Imaginary literal, e.g. `2j` → `Complex(0.0, 2.0)`, `3+4j` is parsed
        // as `Int(3) + Complex(0.0, 4.0)` so only the `imag` part is set here.
        Number::Complex { real, imag } => Value::Complex(*real, *imag),
    }
}

/// `type(v).__name__` as CPython spells it in the `await` error.
fn await_type_name(v: &Value) -> String {
    match v {
        Value::Instance(inst) => inst.class.name.clone(),
        Value::Class(_) => "type".to_owned(),
        Value::Exception { kind, .. } => (**kind).clone(),
        // Calling an `async def` holding a `yield` makes an async generator.
        Value::Coroutine(t)
            if !matches!(
                t.function.generator,
                crate::value::GeneratorKind::NotGenerator
            ) =>
        {
            "async_generator".to_owned()
        }
        other => other.type_name().to_owned(),
    }
}

/// The module object for a PEP 420 namespace package: no body to run, so
/// just the dunders CPython gives every module.
fn namespace_package(name: &str) -> Value {
    let mut members: HashMap<String, Value> = HashMap::new();
    members.insert("__name__".to_owned(), Value::Str(Rc::new(name.to_owned())));
    members.insert("__doc__".to_owned(), Value::None);
    Value::Module(Rc::new(crate::value::Module {
        name: name.to_owned(),
        members: RefCell::new(members),
        env: None,
    }))
}

fn decorator_simple_name(e: &Expr) -> Option<String> {
    match e {
        Expr::Name(n) => Some(n.id.as_str().to_owned()),
        Expr::Call(c) => decorator_simple_name(&c.func),
        Expr::Attribute(a) => Some(a.attr.as_str().to_owned()),
        _ => None,
    }
}

/// Internal enum bookkeeping class-attr names that must not be inherited by
/// subclasses or leak onto instances.
/// The error the `__setattr__` / `__delattr__` a `@dataclass(frozen=True)`
/// generates raises for `attr` on an instance of `class`, or `None` when the
/// operation falls through to `object`'s. Mirrors
/// `dataclasses._frozen_get_del_attr` on CPython 3.13:
///
/// ```text
/// if type(self) is cls or name in fields:
///     raise FrozenInstanceError(f"cannot assign to field {name!r}")
/// super(cls, self).__setattr__(name, value)
/// ```
///
/// With `slots=True` (Typhon's default lowering) the decorator returns a
/// *new* class, so `cls` names the pre-slots class: `type(self) is cls` never
/// holds, and for a non-field name the `super(cls, self)` call itself fails
/// with a TypeError — reproduced here because programs observe it.
/// `model_dump` is recursive: a nested model becomes a nested dict, and so
/// does one inside a list, tuple or dict, exactly as pydantic's does.
fn model_dump_value(v: &Value) -> Value {
    match v {
        Value::Instance(inner) if crate::value::class_is_pydantic_model(&inner.class) => {
            let mut map: DictMap = DictMap::new();
            let fields = inner.fields.borrow();
            for field in &inner.class.fields {
                if let Some(f) = fields.get(&field.name) {
                    map.insert(
                        HashKey::Str(Rc::new(field.name.clone())),
                        model_dump_value(f),
                    );
                }
            }
            Value::Dict(Rc::new(crate::value::FrozenCell::new(map)))
        }
        Value::List(items) => Value::List(Rc::new(RefCell::new(
            items.borrow().iter().map(model_dump_value).collect(),
        ))),
        Value::Tuple(items) => Value::Tuple(Rc::new(items.iter().map(model_dump_value).collect())),
        Value::Dict(d) => {
            let mut map: DictMap = DictMap::new();
            for (k, item) in d.borrow().iter() {
                map.insert(k.clone(), model_dump_value(item));
            }
            Value::Dict(Rc::new(crate::value::FrozenCell::new(map)))
        }
        other => other.clone(),
    }
}

pub(crate) fn frozen_dataclass_error(class: &Rc<Class>, attr: &str, verb: &str) -> Option<Unwind> {
    fn nearest_frozen(c: &Rc<Class>) -> Option<Rc<Class>> {
        if crate::value::class_is_dataclass(c)
            && crate::value::class_flag(c, "__typhon_dc_frozen__", false)
        {
            return Some(c.clone());
        }
        c.bases.iter().find_map(nearest_frozen)
    }
    let frozen = nearest_frozen(class)?;
    let is_field = frozen.fields.iter().any(|f| f.name == attr);
    let slots = crate::value::class_flag(&frozen, "__typhon_dc_slots__", false);
    if is_field || (!slots && Rc::ptr_eq(class, &frozen)) {
        return Some(Unwind::Exception(VmException::new(
            "FrozenInstanceError",
            format!("cannot {verb} field '{attr}'"),
        )));
    }
    if slots {
        return Some(type_error(format!(
            "super(type, obj): obj (instance of {}) is not an instance or subtype of type ({}).",
            class.name, frozen.name
        )));
    }
    None
}

/// `dataclasses` rejects a field default whose class is unhashable (a
/// list, dict, set, or an instance of a non-frozen dataclass) at class
/// creation: the `<class '…'>` text of the offending type, or `None`.
fn mutable_default_type(default: &Value) -> Option<String> {
    match default {
        Value::List(_) => Some("<class 'list'>".to_owned()),
        Value::Dict(_) => Some("<class 'dict'>".to_owned()),
        Value::Set(s) if !crate::builtins::set_is_frozen(s) => Some("<class 'set'>".to_owned()),
        Value::Instance(inst) => {
            if matches!(
                crate::value::instance_hash_mode(&inst.class),
                crate::value::HashMode::Unhashable
            ) {
                let module = match inst.class.class_attrs.borrow().get("__typhon_module__") {
                    Some(Value::Str(s)) => (**s).clone(),
                    _ => "__main__".to_owned(),
                };
                Some(format!(
                    "<class '{}.{}'>",
                    module,
                    inst.class.effective_qualname()
                ))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Member key under which a lazy-import proxy module records the module it
/// stands for until the first attribute access loads it.
pub(crate) const LAZY_MODULE_TARGET: &str = "__typhon_lazy_target__";

/// The unloaded proxy `lazy import ALIAS = MODULE` binds.
fn lazy_module_proxy(target: &str) -> Value {
    let mut members: HashMap<String, Value> = HashMap::new();
    members.insert(
        LAZY_MODULE_TARGET.to_owned(),
        Value::Str(Rc::new(target.to_owned())),
    );
    Value::Module(Rc::new(crate::value::Module {
        name: target.to_owned(),
        members: RefCell::new(members),
        env: None,
    }))
}

/// `slice.indices(n)`: the clamped `(start, stop, step)` CPython computes.
fn slice_indices(parts: &[Value], n: i64) -> Result<(i64, i64, i64), Unwind> {
    let step = match &parts[3] {
        Value::None => 1,
        v => slice_bound(v)?,
    };
    if step == 0 {
        return Err(crate::error::value_error("slice step cannot be zero"));
    }
    let (lower, upper) = if step < 0 { (-1, n - 1) } else { (0, n) };
    let clamp = |v: &Value, default: i64| -> Result<i64, Unwind> {
        match v {
            Value::None => Ok(default),
            v => {
                let mut i = slice_bound(v)?;
                if i < 0 {
                    i = i.saturating_add(n);
                    if i < lower {
                        i = lower;
                    }
                } else if i > upper {
                    i = upper;
                }
                Ok(i)
            }
        }
    };
    let start = clamp(&parts[1], if step < 0 { upper } else { lower })?;
    let stop = clamp(&parts[2], if step < 0 { lower } else { upper })?;
    Ok((start, stop, step))
}

/// Class-kind markers that describe one class body only and must not be
/// copied into subclasses by the attribute-inheritance flattening.
/// `cls.__abstractmethods__`: every name in the MRO whose binding, as the
/// class resolves it, is still marked `@abstractmethod`. Sorted, as
/// CPython's error message lists them.
fn abstract_methods(class: &Rc<Class>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for c in class_mro(class) {
        let own: Vec<String> = c
            .methods
            .borrow()
            .keys()
            .chain(c.class_attrs.borrow().keys())
            .cloned()
            .collect();
        for name in own {
            if names.contains(&name) {
                continue;
            }
            let abstract_ = match lookup_class_member(class, &name) {
                Some((_, ClassMember::Method(f)))
                | Some((_, ClassMember::Attr(Value::Function(f)))) => f
                    .attrs
                    .borrow()
                    .get("__isabstractmethod__")
                    .is_some_and(Value::truthy),
                Some((_, ClassMember::Attr(Value::Instance(i)))) => i
                    .fields
                    .borrow()
                    .get("__isabstractmethod__")
                    .is_some_and(Value::truthy),
                _ => false,
            };
            if abstract_ {
                names.push(name);
            }
        }
    }
    names.sort();
    names
}

/// The abstract-method names recorded on an ABC class when it was made
/// (or by `update_abstractmethods`), computed afresh for a class that
/// carries no record of its own.
pub(crate) fn abstract_set(class: &Rc<Class>) -> Vec<String> {
    match class.class_attrs.borrow().get("__typhon_abstract_set__") {
        Some(Value::Tuple(names)) => names.iter().map(Value::py_str).collect(),
        _ => abstract_methods(class),
    }
}

/// Recompute and record `class`'s abstract-method set.
pub(crate) fn update_abstract_set(class: &Rc<Class>) {
    let names: Vec<Value> = abstract_methods(class)
        .into_iter()
        .map(|n| Value::Str(Rc::new(n)))
        .collect();
    class.class_attrs.borrow_mut().insert(
        "__typhon_abstract_set__".to_owned(),
        Value::Tuple(Rc::new(names)),
    );
}

/// What a class namespace binds a name to: a `def` in the class body (or
/// merged from an `impl` block), or any other class attribute.
pub(crate) enum ClassMember {
    Method(Rc<Function>),
    Attr(Value),
}

/// `class` followed by its C3-linearised ancestors — `__mro__` without the
/// implicit `object`.
pub(crate) fn class_mro(class: &Rc<Class>) -> impl Iterator<Item = &Rc<Class>> {
    std::iter::once(class).chain(class.mro.iter())
}

/// Resolve `name` the way CPython's `type.__getattribute__` finds a class
/// attribute: the first class in the MRO whose own namespace binds it wins,
/// whether as a method or as a plain attribute. Returns that class with the
/// binding. The VM's internal `__typhon_*` records are never found on an
/// ancestor here (they are copied per class where they are inherited).
/// The classes a `super()` in `owner`'s method searches for `obj`: the
/// MRO of `obj`'s type after `owner`.
fn super_mro(owner: &Rc<Class>, obj: &Value) -> Vec<Rc<Class>> {
    let ty = match obj {
        Value::Instance(i) => i.class.clone(),
        Value::Class(c) => c.clone(),
        _ => owner.clone(),
    };
    if class_mro(&ty).any(|c| Rc::ptr_eq(c, owner)) {
        class_mro(&ty)
            .skip_while(|c| !Rc::ptr_eq(c, owner))
            .skip(1)
            .cloned()
            .collect()
    } else {
        owner.mro.clone()
    }
}

/// The dataclass whose generated `__init__` a `super().__init__(...)` from
/// `owner` reaches — one that sits before any hand-written `__init__` in
/// the rest of the MRO (and does not hide a stdlib shim's constructor).
fn super_generated(owner: &Rc<Class>, obj: &Value, name: &str) -> Option<Rc<Class>> {
    let flag = match name {
        "__init__" => "__typhon_dc_init__",
        "__repr__" => "__typhon_dc_repr__",
        "__eq__" => "__typhon_dc_eq__",
        _ => return None,
    };
    let mro = super_mro(owner, obj);
    let defines = |c: &Rc<Class>| {
        c.methods.borrow().contains_key(name) || c.class_attrs.borrow().contains_key(name)
    };
    let generated = mro.iter().find(|c| {
        defines(c)
            || (crate::value::generates_dataclass(c) && crate::value::class_flag(c, flag, true))
    })?;
    if defines(generated) {
        return None;
    }
    match mro.iter().find(|c| defines(c)) {
        Some(defined) if !dataclass_shadows_in(mro.iter(), defined, name) => None,
        _ => Some(generated.clone()),
    }
}

/// Whether a dataclass between `class` and `owner` in the MRO generates
/// `name` itself, so the inherited definition on `owner` is hidden: CPython's
/// `@dataclass` writes `__init__` / `__repr__` / `__eq__` into the class
/// namespace, over
/// whatever a non-dataclass base (`Counter`, a `plain class`) defines. The
/// VM renders that generated method natively, so the lookup reports none.
fn dataclass_shadows(class: &Rc<Class>, owner: &Rc<Class>, name: &str) -> bool {
    dataclass_shadows_in(class_mro(class), owner, name)
}

/// [`dataclass_shadows`] over an explicit MRO (a `super()` lookup's tail).
fn dataclass_shadows_in<'a>(
    mro: impl Iterator<Item = &'a Rc<Class>>,
    owner: &Rc<Class>,
    name: &str,
) -> bool {
    // A stdlib shim keeps its contents in Python-level storage that a C
    // base holds natively (`Counter._data`): skipping its constructor would
    // break the instance, and the generated `__eq__` would compare that
    // storage. Only its `__repr__` is hidden; `tyc run` sends such a
    // subclass to CPython anyway.
    let shim_owner = !matches!(
        owner.class_attrs.borrow().get("__typhon_module__"),
        Some(Value::Str(m)) if !m.is_empty()
    );
    let flag = match name {
        "__init__" | "__eq__" if shim_owner => return false,
        "__init__" => "__typhon_dc_init__",
        "__repr__" => "__typhon_dc_repr__",
        "__eq__" => "__typhon_dc_eq__",
        _ => return false,
    };
    mro.take_while(|c| !Rc::ptr_eq(c, owner))
        .any(|c| crate::value::generates_dataclass(c) && crate::value::class_flag(c, flag, true))
}

pub(crate) fn lookup_class_member(
    class: &Rc<Class>,
    name: &str,
) -> Option<(Rc<Class>, ClassMember)> {
    let internal = name.starts_with("__typhon_");
    for (depth, c) in class_mro(class).enumerate() {
        if let Some(m) = c.methods.borrow().get(name) {
            return Some((c.clone(), ClassMember::Method(m.clone())));
        }
        if depth > 0 && internal {
            continue;
        }
        if let Some(v) = c.class_attrs.borrow().get(name) {
            return Some((c.clone(), ClassMember::Attr(v.clone())));
        }
    }
    None
}

/// `Cls.attr = value`: one namespace per class, as in CPython — a `def`
/// the class body bound under `attr` is replaced, not shadowed by a
/// parallel class attribute. Method resolutions are memoised, so any change
/// that can alter one (a new name, or a function-valued binding replaced)
/// drops the cache; re-binding an existing plain attribute (a class-level
/// counter) does not.
pub(crate) fn set_class_attr(interp: &Interpreter, class: &Rc<Class>, attr: &str, value: Value) {
    let had_method = class.methods.borrow_mut().remove(attr).is_some();
    let previous = class
        .class_attrs
        .borrow_mut()
        .insert(attr.to_owned(), value.clone());
    let reshapes = had_method
        || matches!(previous, None | Some(Value::Function(_)))
        || matches!(value, Value::Function(_));
    if reshapes {
        interp.invalidate_method_cache();
    }
}

/// `del Cls.attr`: remove the class's own binding (an inherited one is not
/// the class's to delete — CPython raises `AttributeError`).
pub(crate) fn del_class_attr(
    interp: &Interpreter,
    class: &Rc<Class>,
    attr: &str,
) -> Result<(), Unwind> {
    let had_method = class.methods.borrow_mut().remove(attr).is_some();
    let had_attr = class.class_attrs.borrow_mut().remove(attr).is_some();
    if !(had_method || had_attr) {
        return Err(attribute_error(format!(
            "type object '{}' has no attribute '{attr}'",
            class.name
        )));
    }
    interp.invalidate_method_cache();
    Ok(())
}

/// The methods a Protocol requires: its own and those of the protocol
/// classes it extends.
pub(crate) fn protocol_members(class: &Rc<Class>) -> Vec<String> {
    // CPython's `__protocol_attrs__`: the methods *and* the annotated data
    // members of every protocol class in the MRO.
    let mut names: Vec<String> = Vec::new();
    for c in class_mro(class).filter(|c| class_is_protocol(c)) {
        let fields = c.fields.iter().map(|f| f.name.clone());
        let data: Vec<String> = match c.class_attrs.borrow().get("__typhon_protocol_data__") {
            Some(Value::Tuple(t)) => t.iter().map(Value::py_str).collect(),
            _ => Vec::new(),
        };
        for k in c.methods.borrow().keys().cloned().chain(fields).chain(data) {
            if !names.contains(&k) {
                names.push(k);
            }
        }
    }
    names
}

/// The value of a class attribute `name` resolved through the MRO, if the
/// first binding found is a plain attribute (not a method).
pub(crate) fn class_attr_via_mro(class: &Rc<Class>, name: &str) -> Option<Value> {
    match lookup_class_member(class, name) {
        Some((_, ClassMember::Attr(v))) => Some(v),
        _ => None,
    }
}

fn is_uninherited_marker(name: &str) -> bool {
    matches!(
        name,
        "__typhon_own_hash__"
            | "__typhon_own_eq__"
            | "__typhon_hash_none__"
            | "__typhon_module__"
            | "__typhon_shim_module__"
            | "__typhon_generated_init__"
            | "__typhon_doc__"
            | "__typhon_generic__"
            | "__typhon_abstract_set__"
    ) || name.starts_with("__typhon_dc_")
}

/// The literal `True` / `False` passed as `@dataclass(<option>=…)`.
fn dataclass_option(decorators: &[ast::Decorator], option: &str) -> Option<bool> {
    decorators.iter().find_map(|d| {
        let Expr::Call(call) = &d.expression else {
            return None;
        };
        let is_dataclass = match call.func.as_ref() {
            Expr::Name(n) => n.id.as_str() == "dataclass",
            Expr::Attribute(a) => a.attr.as_str() == "dataclass",
            _ => false,
        };
        if !is_dataclass {
            return None;
        }
        call.arguments.keywords.iter().find_map(|kw| {
            if kw.arg.as_ref().map(|a| a.as_str()) != Some(option) {
                return None;
            }
            match &kw.value {
                Expr::BooleanLiteral(b) => Some(b.value),
                _ => None,
            }
        })
    })
}

/// Whether instantiating `class` runs a constructor synthesised from the
/// annotated fields (a dataclass, a pydantic model, a `NamedTuple` /
/// `TypedDict` — anywhere in the MRO) rather than `object.__init__`.
fn class_has_generated_init(class: &Rc<Class>) -> bool {
    crate::value::class_is_dataclass(class)
        || crate::value::class_is_pydantic_model(class)
        || crate::value::class_flag(class, "__typhon_generated_init__", false)
        || class.bases.iter().any(class_has_generated_init)
}

/// CPython's message for too many positional arguments to a generated
/// dataclass `__init__` (counts include `self`).
fn dataclass_too_many_positional(
    class: &str,
    required: usize,
    total: usize,
    given: usize,
) -> String {
    let (min, max, given) = (required + 1, total + 1, given + 1);
    if min == max {
        format!(
            "{class}.__init__() takes {max} positional argument{} but {given} were given",
            if max == 1 { "" } else { "s" }
        )
    } else {
        format!(
            "{class}.__init__() takes from {min} to {max} positional arguments but {given} were given"
        )
    }
}

/// CPython's message for fields a generated dataclass `__init__` was not
/// given: `'x'`, `'x' and 'y'`, `'x', 'y', and 'z'`.
fn dataclass_missing_arguments(class: &str, missing: &[&str]) -> String {
    let quoted: Vec<String> = missing.iter().map(|m| format!("'{m}'")).collect();
    let names = match quoted.len() {
        1 => quoted[0].clone(),
        2 => format!("{} and {}", quoted[0], quoted[1]),
        n => format!("{}, and {}", quoted[..n - 1].join(", "), quoted[n - 1]),
    };
    format!(
        "{class}.__init__() missing {} required positional argument{}: {names}",
        missing.len(),
        if missing.len() == 1 { "" } else { "s" }
    )
}

/// `object.__setattr__` (or `__delattr__`) on an instance without a
/// `__dict__` (every class in its MRO is `@dataclass(slots=True)` or
/// declares `__slots__`): the AttributeError CPython raises for a name
/// outside the slots, or `None` when the store is allowed.
fn slots_violation(
    class: &Rc<Class>,
    attr: &str,
    fields: &crate::value::FieldMap,
) -> Option<String> {
    fn slotted(c: &Rc<Class>) -> bool {
        (crate::value::class_flag(c, "__typhon_dc_slots__", false)
            || c.class_attrs.borrow().contains_key("__slots__"))
            && c.bases.iter().all(slotted)
    }
    fn declares_slot(c: &Rc<Class>, attr: &str) -> bool {
        let names = c.class_attrs.borrow().get("__slots__").cloned();
        let declared = match names {
            Some(Value::Tuple(t)) => t.iter().any(|v| v.py_str() == attr),
            Some(Value::List(l)) => l.borrow().iter().any(|v| v.py_str() == attr),
            Some(Value::Str(s)) => s.as_str() == attr,
            _ => false,
        };
        declared || c.bases.iter().any(|b| declares_slot(b, attr))
    }
    if class.is_exception || !slotted(class) {
        return None;
    }
    if fields.contains_key(attr)
        || class.fields.iter().any(|f| f.name == attr)
        || declares_slot(class, attr)
    {
        return None;
    }
    // A name the class binds (a method, a class attribute) is there to be
    // found, just not writable through an instance with no `__dict__`.
    if lookup_class_member(class, attr).is_some() {
        return Some(format!(
            "'{}' object attribute '{}' is read-only",
            class.name, attr
        ));
    }
    Some(format!(
        "'{}' object has no attribute '{}' and no __dict__ for setting new attributes",
        class.name, attr
    ))
}

/// Every stored key of `map` carrying user hash `hash` (other than the
/// probe itself), found through the table's own probe sequence.
fn user_hash_candidates_in_map(
    map: &DictMap,
    hash: i64,
    probe: &Rc<Instance>,
) -> Vec<Rc<Instance>> {
    let mut out = Vec::new();
    let probe_key = HashKey::UserHashed {
        hash,
        instance: probe.clone(),
    };
    map.for_each_colliding_key(&probe_key, |k| {
        if let HashKey::UserHashed {
            hash: kh,
            instance: ki,
        } = k
        {
            if *kh == hash && !Rc::ptr_eq(ki, probe) {
                out.push(ki.clone());
            }
        }
    });
    out
}

fn user_hash_candidates_in_set(
    set: &crate::pyset::PySet,
    hash: i64,
    probe: &Rc<Instance>,
) -> Vec<Rc<Instance>> {
    set.iter()
        .filter_map(|k| match k {
            HashKey::UserHashed {
                hash: kh,
                instance: ki,
            } if *kh == hash && !Rc::ptr_eq(ki, probe) => Some(ki.clone()),
            _ => None,
        })
        .collect()
}

fn is_enum_sentinel(name: &str) -> bool {
    matches!(name, "__typhon_enum_base__" | "__typhon_enum_members__")
}

/// Whether a built-in value actually has the named attribute/method. Mirrors
/// the method tables in `builtins.rs` (which this crate may not edit). Any
/// dunder name passes through so internal probing paths keep working; only
/// plain unknown names are rejected, which is what makes `(5).foo` raise
/// `AttributeError` (H5b) instead of returning a bogus bound method.
/// Intern a builtin method name so it can be a `NativeFn`'s `&'static str`.
///
/// The set is bounded by the builtin method tables (a few hundred names at
/// most) and each name is allocated once, so repeated `str.upper` lookups
/// reuse the same string rather than leaking one per access.
/// [`intern_method_name`] for a builtin *type* name — the shared hash key
/// that makes `type(5)` and the `int` constructor one dict key.
pub(crate) fn intern_type_name(name: &str) -> &'static str {
    intern_method_name(name)
}

fn intern_method_name(name: &str) -> &'static str {
    thread_local! {
        static INTERNED: RefCell<std::collections::HashSet<&'static str>> =
            RefCell::new(std::collections::HashSet::new());
    }
    INTERNED.with(|set| {
        let mut set = set.borrow_mut();
        if let Some(existing) = set.get(name) {
            return *existing;
        }
        let leaked: &'static str = Box::leak(name.to_owned().into_boxed_str());
        set.insert(leaked);
        leaked
    })
}

/// `int.from_bytes` / `str.upper` / `dict.get` — the unbound form of a
/// builtin method, plus the handful of builtin classmethods. `None` when
/// `ty` is not a builtin type name or `attr` is not one of its methods, so
/// the caller falls through to the normal attribute error.
/// CPython's `float.fromhex` grammar: `[sign] ['0x'] hexdigits ['.' hexdigits]
/// ['p' [sign] decdigits]`, plus `inf` / `infinity` / `nan`. Returns `None`
/// for anything else, which the caller reports as CPython's `ValueError`.
fn parse_hex_float(text: &str) -> Option<f64> {
    let t = text.trim();
    let (sign, rest) = match t.strip_prefix('-') {
        Some(r) => (-1.0f64, r),
        None => (1.0f64, t.strip_prefix('+').unwrap_or(t)),
    };
    let lower = rest.to_ascii_lowercase();
    match lower.as_str() {
        "inf" | "infinity" => return Some(sign * f64::INFINITY),
        "nan" => return Some(f64::NAN),
        _ => {}
    }
    let body = lower.strip_prefix("0x").unwrap_or(&lower);
    // Split off the binary exponent, then the fractional part.
    let (digits, exp) = match body.split_once('p') {
        Some((d, e)) => (d, e.parse::<i32>().ok()?),
        None => (body, 0),
    };
    let (int_part, frac_part) = match digits.split_once('.') {
        Some((i, f)) => (i, f),
        None => (digits, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return None;
    }
    // Mantissa as an exact integer, with the fraction folded into the
    // exponent — `0x1.8p1` is `0x18 * 2^(1 - 4)`.
    let mut mantissa = num_bigint::BigInt::from(0);
    for c in int_part.chars().chain(frac_part.chars()) {
        mantissa = mantissa * 16 + num_bigint::BigInt::from(c.to_digit(16)?);
    }
    let shift = exp.checked_sub(4i32.checked_mul(i32::try_from(frac_part.len()).ok()?)?)?;
    use num_traits::ToPrimitive;
    Some(sign * scale_pow2(mantissa.to_f64()?, shift))
}

/// `m * 2^k`, stepped so a large `k` cannot overflow the intermediate
/// `2^k` for a result that is itself finite (and the mirror for underflow).
fn scale_pow2(mut m: f64, mut k: i32) -> f64 {
    while k > 512 && m.is_finite() && m != 0.0 {
        m *= 2f64.powi(512);
        k -= 512;
    }
    while k < -512 && m != 0.0 {
        m *= 2f64.powi(-512);
        k += 512;
    }
    m * 2f64.powi(k)
}

fn builtin_type_method(ty: &'static str, attr: &str) -> Option<Value> {
    let mut method = builtin_type_method_untagged(ty, attr)?;
    // The static / class methods (`str.maketrans`, `dict.fromkeys`) come
    // back untagged; they are bound to the type.
    if let Value::Native(n) = &mut method {
        if let Some(n) = Rc::get_mut(n) {
            if n.method.is_none() {
                let binding = crate::value::MethodBinding::OnType {
                    classmethod: attr != "maketrans",
                };
                n.method = Some(crate::value::NativeMethod {
                    owner: ty,
                    attr: Rc::from(attr),
                    binding,
                });
            }
        }
    }
    Some(method)
}

fn builtin_type_method_untagged(ty: &'static str, attr: &str) -> Option<Value> {
    // Static / class methods take their arguments as data, not as the
    // receiver the unbound-method form below would make of the first one.
    match (ty, attr) {
        ("dict", "fromkeys") => {
            return Some(Value::Native(Rc::new(NativeFn::new(
                "fromkeys",
                crate::builtins::dict_fromkeys,
            ))))
        }
        ("str", "maketrans") => {
            return Some(Value::Native(Rc::new(NativeFn::new(
                "maketrans",
                |_i, args| crate::builtins::str_maketrans(&args),
            ))))
        }
        ("bytes", "maketrans") => {
            return Some(Value::Native(Rc::new(NativeFn::new(
                "maketrans",
                |_i, args| crate::builtins::bytes_maketrans(&args),
            ))))
        }
        _ => {}
    }
    let probe = match ty {
        "str" => Value::Str(Rc::new(String::new())),
        "bytes" => Value::Bytes(Rc::new(Vec::new())),
        "list" => Value::List(Rc::new(RefCell::new(Vec::new()))),
        "dict" => Value::Dict(Rc::new(crate::value::FrozenCell::new(
            crate::value::DictMap::new(),
        ))),
        "set" | "frozenset" => {
            Value::Set(Rc::new(crate::value::FrozenCell::new(Default::default())))
        }
        "tuple" => Value::Tuple(Rc::new(Vec::new())),
        "int" | "bool" => Value::Int(crate::value::VmInt::from(0)),
        "float" => Value::Float(0.0),
        _ => return None,
    };
    // `bytes.fromhex("6162")` is a classmethod too — the unbound-method
    // form below would take the hex *string* as the receiver and dispatch
    // to `str`, which has no `fromhex`.
    if ty == "bytes" && attr == "fromhex" {
        return Some(Value::Native(Rc::new(NativeFn::new(
            "fromhex",
            |_i, args| {
                let text = match args.first() {
                    Some(Value::Str(s)) => (**s).clone(),
                    _ => return Err(type_error("fromhex() argument must be str")),
                };
                // CPython ignores ASCII whitespace between byte pairs.
                let digits: Vec<char> = text.chars().filter(|c| !c.is_ascii_whitespace()).collect();
                if !digits.len().is_multiple_of(2) {
                    return Err(value_error(
                        "non-hexadecimal number found in fromhex() arg at position 0",
                    ));
                }
                let mut out = Vec::with_capacity(digits.len() / 2);
                for pair in digits.chunks(2) {
                    let hi = pair[0].to_digit(16);
                    let lo = pair[1].to_digit(16);
                    match (hi, lo) {
                        (Some(h), Some(l)) => out.push(((h << 4) | l) as u8),
                        _ => {
                            return Err(value_error(
                                "non-hexadecimal number found in fromhex() arg",
                            ))
                        }
                    }
                }
                Ok(Value::Bytes(Rc::new(out)))
            },
        ))));
    }
    // `float.fromhex("0x1.8p1")` is a classmethod: the unbound-method form
    // below would take the hex *string* as the receiver and dispatch to
    // `str`, which has no `fromhex`.
    if ty == "float" && attr == "fromhex" {
        return Some(Value::Native(Rc::new(NativeFn::new(
            "fromhex",
            |_i, args| {
                let text = match args.first() {
                    Some(Value::Str(s)) => (**s).clone(),
                    _ => return Err(type_error("fromhex() argument must be str")),
                };
                parse_hex_float(&text)
                    .map(Value::Float)
                    .ok_or_else(|| value_error("invalid hexadecimal floating-point string"))
            },
        ))));
    }
    // `int.from_bytes(bytes, byteorder="big", *, signed=False)` is a
    // classmethod, so it has no receiver to probe for.
    if ty == "int" && attr == "from_bytes" {
        return Some(Value::Native(Rc::new(NativeFn::new(
            "from_bytes",
            |_i, args| {
                // `byteorder=` / `signed=` are keyword-capable in CPython.
                let (pos, kw) = crate::builtins::split_kwargs_pub(&args);
                let mut args: Vec<Value> = pos.to_vec();
                if let Some((_, v)) = kw.iter().find(|(k, _)| k == "byteorder") {
                    args.push(v.clone());
                }
                let signed = kw
                    .iter()
                    .find(|(k, _)| k == "signed")
                    .map(|(_, v)| v.truthy())
                    .unwrap_or(false);
                let raw = match args.first() {
                    Some(Value::Bytes(b)) => (**b).clone(),
                    Some(Value::List(l)) => l
                        .borrow()
                        .iter()
                        .map(|v| v.to_int().map(|n| n as u8))
                        .collect::<Result<Vec<u8>, _>>()?,
                    _ => {
                        return Err(type_error(
                            "cannot convert the argument to bytes for int.from_bytes()",
                        ))
                    }
                };
                let big_endian =
                    !matches!(args.get(1), Some(Value::Str(s)) if s.as_str() == "little");
                let mut raw = raw;
                if !big_endian {
                    raw.reverse();
                }
                let width = raw.len();
                let mut acc = num_bigint::BigInt::from(0);
                for byte in raw {
                    acc = (acc << 8) + num_bigint::BigInt::from(byte);
                }
                // `signed=True` reads the bytes as two's complement, so a
                // set top bit means `acc - 2^(8*len)`.
                if signed && width > 0 && acc >= (num_bigint::BigInt::from(1) << (8 * width - 1)) {
                    acc -= num_bigint::BigInt::from(1) << (8 * width);
                }
                Ok(Value::Int(crate::value::VmInt::from_bigint(acc)))
            },
        ))));
    }
    if !builtin_has_attr(&probe, attr) || (attr.starts_with("__") && attr.ends_with("__")) {
        return None;
    }
    let method = intern_method_name(attr);
    Some(Value::Native(Rc::new(
        NativeFn::new(method, move |i, args| {
            crate::builtins::dispatch_method(i, method, args)
        })
        // `bool.bit_count` is `int`'s descriptor.
        .with_method(
            if ty == "bool" { "int" } else { ty },
            Rc::from(attr),
            crate::value::MethodBinding::Unbound,
        ),
    )))
}

/// [`builtin_has_attr`] for the method dispatcher in `builtins`.
/// An empty value of the builtin container / text type `name`, for asking
/// [`builtin_has_attr`] what the type itself offers.
fn empty_builtin_value(name: &str) -> Value {
    match name {
        "str" => Value::Str(Rc::new(String::new())),
        "bytes" => Value::Bytes(Rc::new(Vec::new())),
        "list" => Value::List(Rc::new(RefCell::new(Vec::new()))),
        "tuple" => Value::Tuple(Rc::new(Vec::new())),
        "dict" => Value::Dict(Rc::new(crate::value::FrozenCell::new(DictMap::new()))),
        _ => Value::Set(Rc::new(crate::value::FrozenCell::new(
            crate::pyset::PySet::new(),
        ))),
    }
}

pub(crate) fn builtin_has_attr_pub(value: &Value, attr: &str) -> bool {
    builtin_has_attr(value, attr)
}

fn builtin_has_attr(value: &Value, attr: &str) -> bool {
    if attr.starts_with("__") && attr.ends_with("__") {
        // Dunders every builtin value carries.
        if matches!(
            attr,
            "__class__"
                | "__doc__"
                | "__str__"
                | "__repr__"
                | "__format__"
                | "__hash__"
                | "__eq__"
                | "__ne__"
                | "__lt__"
                | "__le__"
                | "__gt__"
                | "__ge__"
                | "__sizeof__"
                | "__reduce__"
                | "__init__"
                | "__new__"
                | "__dir__"
                | "__getattribute__"
                | "__setattr__"
                | "__delattr__"
                | "__subclasshook__"
                | "__init_subclass__"
        ) {
            return true;
        }
        // The rest are per-type in CPython — `hasattr(5, "__len__")` and
        // `hasattr('s', '__int__')` are both False — and a structural
        // `@runtime_checkable` Protocol check reads exactly this table.
        return match attr {
            "__floordiv__" | "__rfloordiv__" | "__divmod__" | "__int__" | "__float__"
            | "__round__" | "__trunc__" | "__floor__" | "__ceil__" => {
                matches!(value, Value::Int(_) | Value::Bool(_) | Value::FloatData(_))
            }
            "__radd__" | "__truediv__" | "__rtruediv__" | "__pow__" | "__rpow__" | "__neg__"
            | "__pos__" | "__abs__" => {
                matches!(
                    value,
                    Value::Int(_) | Value::Bool(_) | Value::FloatData(_) | Value::Complex(..)
                )
            }
            "__invert__" | "__lshift__" | "__rshift__" | "__index__" => {
                matches!(value, Value::Int(_) | Value::Bool(_))
            }
            "__add__" | "__mul__" | "__rmul__" => {
                matches!(
                    value,
                    Value::Str(_)
                        | Value::Bytes(_)
                        | Value::List(_)
                        | Value::Tuple(_)
                        | Value::Int(_)
                        | Value::Bool(_)
                        | Value::FloatData(_)
                        | Value::Complex(..)
                )
            }
            "__mod__" | "__rmod__" => {
                matches!(
                    value,
                    Value::Str(_)
                        | Value::Bytes(_)
                        | Value::Int(_)
                        | Value::Bool(_)
                        | Value::FloatData(_)
                )
            }
            "__sub__" | "__rsub__" => {
                matches!(
                    value,
                    Value::Set(_)
                        | Value::Int(_)
                        | Value::Bool(_)
                        | Value::FloatData(_)
                        | Value::Complex(..)
                        | Value::DictView { .. }
                )
            }
            "__and__" | "__xor__" => {
                matches!(
                    value,
                    Value::Set(_) | Value::Int(_) | Value::Bool(_) | Value::DictView { .. }
                )
            }
            "__len__" | "__contains__" => {
                matches!(
                    value,
                    Value::Str(_)
                        | Value::Bytes(_)
                        | Value::List(_)
                        | Value::Tuple(_)
                        | Value::Dict(_)
                        | Value::Set(_)
                        | Value::Range { .. }
                        | Value::DictView { .. }
                )
            }
            "__setitem__" | "__delitem__" => {
                matches!(value, Value::List(_) | Value::Dict(_))
            }
            "__iadd__" | "__imul__" => {
                matches!(value, Value::List(_))
            }
            "__getnewargs__" => {
                matches!(
                    value,
                    Value::Str(_)
                        | Value::Bytes(_)
                        | Value::Tuple(_)
                        | Value::Int(_)
                        | Value::Bool(_)
                        | Value::FloatData(_)
                        | Value::Complex(..)
                )
            }
            "__bool__" => {
                matches!(
                    value,
                    Value::Range { .. }
                        | Value::Int(_)
                        | Value::Bool(_)
                        | Value::FloatData(_)
                        | Value::Complex(..)
                        | Value::None
                )
            }
            "__or__" => {
                matches!(
                    value,
                    Value::Dict(_)
                        | Value::Set(_)
                        | Value::Int(_)
                        | Value::Bool(_)
                        | Value::DictView { .. }
                )
            }
            "__iter__" => {
                matches!(
                    value,
                    Value::Str(_)
                        | Value::Bytes(_)
                        | Value::List(_)
                        | Value::Tuple(_)
                        | Value::Dict(_)
                        | Value::Set(_)
                        | Value::Range { .. }
                        | Value::Iter(_)
                        | Value::DictView { .. }
                )
            }
            "__getitem__" => {
                matches!(
                    value,
                    Value::Str(_)
                        | Value::Bytes(_)
                        | Value::List(_)
                        | Value::Tuple(_)
                        | Value::Dict(_)
                        | Value::Range { .. }
                )
            }
            "__reversed__" => {
                matches!(
                    value,
                    Value::List(_) | Value::Dict(_) | Value::Range { .. } | Value::DictView { .. }
                )
            }
            "__next__" => {
                matches!(value, Value::Iter(_))
            }
            _ => false,
        };
    }
    match value {
        Value::Str(_) => matches!(
            attr,
            "capitalize"
                | "casefold"
                | "center"
                | "count"
                | "encode"
                | "endswith"
                | "expandtabs"
                | "find"
                | "format"
                | "format_map"
                | "index"
                | "isalnum"
                | "isalpha"
                | "isascii"
                | "isdecimal"
                | "isdigit"
                | "isidentifier"
                | "islower"
                | "isnumeric"
                | "isprintable"
                | "isspace"
                | "istitle"
                | "isupper"
                | "join"
                | "ljust"
                | "lower"
                | "lstrip"
                | "partition"
                | "removeprefix"
                | "removesuffix"
                | "replace"
                | "rfind"
                | "rindex"
                | "rjust"
                | "rpartition"
                | "rsplit"
                | "rstrip"
                | "split"
                | "splitlines"
                | "startswith"
                | "strip"
                | "swapcase"
                | "title"
                | "maketrans"
                | "translate"
                | "upper"
                | "zfill"
        ),
        Value::Bytes(_) => matches!(
            attr,
            "decode"
                | "hex"
                | "lower"
                | "upper"
                | "split"
                | "rsplit"
                | "strip"
                | "lstrip"
                | "rstrip"
                | "startswith"
                | "endswith"
                | "find"
                | "index"
                | "count"
                | "replace"
                | "join"
                | "splitlines"
                | "capitalize"
                | "center"
                | "expandtabs"
                | "isalnum"
                | "isalpha"
                | "isascii"
                | "isdigit"
                | "islower"
                | "isspace"
                | "istitle"
                | "isupper"
                | "ljust"
                | "partition"
                | "removeprefix"
                | "removesuffix"
                | "rfind"
                | "rindex"
                | "rjust"
                | "rpartition"
                | "swapcase"
                | "maketrans"
                | "translate"
                | "title"
                | "zfill"
        ),
        Value::List(_) => matches!(
            attr,
            "append"
                | "appendleft"
                | "clear"
                | "copy"
                | "count"
                | "extend"
                | "extendleft"
                | "index"
                | "insert"
                | "pop"
                | "popleft"
                | "remove"
                | "reverse"
                | "rotate"
                | "sort"
        ),
        Value::Dict(_) => matches!(
            attr,
            "clear"
                | "copy"
                | "elements"
                | "fromkeys"
                | "get"
                | "items"
                | "keys"
                | "most_common"
                | "move_to_end"
                | "pop"
                | "popitem"
                | "setdefault"
                | "update"
                | "values"
        ),
        Value::Set(_) => matches!(
            attr,
            "add"
                | "clear"
                | "copy"
                | "difference"
                | "discard"
                | "intersection"
                | "isdisjoint"
                | "issubset"
                | "issuperset"
                | "pop"
                | "remove"
                | "symmetric_difference"
                | "union"
                | "update"
                | "intersection_update"
                | "difference_update"
                | "symmetric_difference_update"
        ),
        Value::Tuple(_) => matches!(attr, "count" | "index"),
        Value::FloatData(_) => matches!(
            attr,
            "is_integer" | "conjugate" | "real" | "imag" | "hex" | "as_integer_ratio"
        ),
        Value::Int(_) | Value::Bool(_) => matches!(
            attr,
            "bit_length"
                | "bit_count"
                | "to_bytes"
                | "is_integer"
                | "conjugate"
                | "real"
                | "imag"
                | "numerator"
                | "denominator"
                | "as_integer_ratio"
        ),
        _ => false,
    }
}

/// printf-style `%` string formatting (`"%.2f and %s" % (3.14, "x")`).
/// Supports `%s %r %d %i %f %e %E %g %G %x %X %o %c %%` with optional
/// flags (`-`, `+`, ` `, `0`, `#`), width, and `.precision`. Enough to
/// cover the common cases; matches CPython for those conversions.
/// Rewrite the bytes-only PEP 461 `%b` conversion to `%s` so the shared
/// `printf_format` (which has no `b` conversion) can render it. The bytes
/// arguments are decoded to latin-1 strings before formatting, so `%s`
/// produces the same bytes. A `%(key)…` mapping key and `%%` literal are
/// passed through untouched.
pub(crate) fn translate_bytes_format(fmt: &str) -> String {
    let mut out = String::with_capacity(fmt.len());
    let mut chars = fmt.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        out.push('%');
        // Copy flags / width / precision / mapping-key until the conversion.
        while let Some(&nc) = chars.peek() {
            if nc == '%' {
                // `%%` literal — second `%` ends this spec.
                out.push('%');
                chars.next();
                break;
            }
            if nc == '(' {
                // Mapping key — copy verbatim through the matching `)`.
                out.push(nc);
                chars.next();
                while let Some(&kc) = chars.peek() {
                    out.push(kc);
                    chars.next();
                    if kc == ')' {
                        break;
                    }
                }
                continue;
            }
            if nc.is_ascii_alphabetic() {
                // The conversion letter. `%b` → `%s`; everything else as-is.
                chars.next();
                out.push(if nc == 'b' { 's' } else { nc });
                break;
            }
            out.push(nc);
            chars.next();
        }
    }
    out
}

fn printf_format(interp: &mut Interpreter, fmt: &str, values: &[Value]) -> Result<String, Unwind> {
    printf_format_with(interp, fmt, values, None)
}

/// [`printf_format`] with an optional mapping for `%(key)s` conversions.
fn printf_format_with(
    interp: &mut Interpreter,
    fmt: &str,
    values: &[Value],
    mapping: Option<&Value>,
) -> Result<String, Unwind> {
    let chars: Vec<char> = fmt.chars().collect();
    let mut out = String::new();
    let mut i = 0usize;
    let mut arg = 0usize;
    // A `%(key)s` conversion takes its value from the mapping instead of
    // the positional sequence, and consumes no positional argument.
    fn take_arg<'a>(
        keyed: &'a Option<Value>,
        values: &'a [Value],
        arg: &mut usize,
    ) -> Result<&'a Value, Unwind> {
        if let Some(v) = keyed {
            return Ok(v);
        }
        let v = values
            .get(*arg)
            .ok_or_else(|| type_error("not enough arguments for format string"))?;
        *arg += 1;
        Ok(v)
    }
    while i < chars.len() {
        if chars[i] != '%' {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        i += 1; // consume '%'
        if i >= chars.len() {
            return Err(value_error("incomplete format"));
        }
        if chars[i] == '%' {
            out.push('%');
            i += 1;
            continue;
        }
        // `%(key)s` — a mapping key. CPython requires the right operand to
        // be a mapping when any conversion names one, and the key can hold
        // anything but an unbalanced parenthesis.
        let mut keyed: Option<Value> = None;
        if chars[i] == '(' {
            let mut depth = 1usize;
            let mut j = i + 1;
            let mut key = String::new();
            while j < chars.len() && depth > 0 {
                match chars[j] {
                    '(' => {
                        depth += 1;
                        key.push('(');
                    }
                    ')' => {
                        depth -= 1;
                        if depth > 0 {
                            key.push(')');
                        }
                    }
                    c => key.push(c),
                }
                j += 1;
            }
            if depth != 0 {
                return Err(value_error("incomplete format key"));
            }
            let Some(map) = mapping else {
                return Err(type_error("format requires a mapping"));
            };
            keyed = Some(interp.subscript(map, &Value::Str(Rc::new(key)))?);
            i = j;
        }
        // Flags.
        let mut flag_minus = false;
        let mut flag_plus = false;
        let mut flag_space = false;
        let mut flag_zero = false;
        let mut flag_alt = false;
        loop {
            match chars.get(i) {
                Some('-') => flag_minus = true,
                Some('+') => flag_plus = true,
                Some(' ') => flag_space = true,
                Some('0') => flag_zero = true,
                Some('#') => flag_alt = true,
                _ => break,
            }
            i += 1;
        }
        // Width and precision: CPython refuses a width past `Py_ssize_t`
        // ("width too big") and a precision past `INT_MAX` ("precision too
        // big").
        let printf_number = |i: &mut usize, what: &str, max: usize| -> Result<usize, Unwind> {
            let mut n = 0usize;
            while let Some(d) = chars.get(*i).and_then(|c| c.to_digit(10)) {
                n = n.saturating_mul(10).saturating_add(d as usize);
                if n > max {
                    return Err(value_error(format!("{what} too big")));
                }
                *i += 1;
            }
            Ok(n)
        };
        let width: Option<usize> = if chars.get(i).is_some_and(|c| c.is_ascii_digit()) {
            let w = printf_number(&mut i, "width", isize::MAX as usize)?;
            crate::limits::ensure_alloc(w)?;
            Some(w)
        } else {
            None
        };
        let mut precision: Option<usize> = None;
        if chars.get(i) == Some(&'.') {
            i += 1;
            precision = Some(printf_number(&mut i, "precision", i32::MAX as usize)?);
        }
        let conv = *chars
            .get(i)
            .ok_or_else(|| value_error("incomplete format"))?;
        i += 1;

        let body: String = match conv {
            's' => {
                // Through the interpreter so a user `__str__` / `__repr__`
                // is honoured, as `str()` / f-strings already do.
                let v = take_arg(&keyed, values, &mut arg)?.clone();
                let mut s = interp.str_of(&v)?;
                if let Some(p) = precision {
                    s = s.chars().take(p).collect();
                }
                s
            }
            'r' | 'a' => {
                let v = take_arg(&keyed, values, &mut arg)?.clone();
                let mut s = interp.repr_of(&v)?;
                // `%a` is `%r` with every non-ASCII character escaped.
                if conv == 'a' {
                    s = crate::builtins::ascii_repr(&s);
                }
                if let Some(p) = precision {
                    s = s.chars().take(p).collect();
                }
                s
            }
            'c' => {
                let v = take_arg(&keyed, values, &mut arg)?;
                match v {
                    Value::Str(s) if s.chars().count() == 1 => (**s).clone(),
                    Value::Int(_) | Value::Bool(_) => {
                        let n = match v {
                            Value::Int(n) => n.to_i64().unwrap_or(i64::MAX),
                            other => other.to_int()?,
                        };
                        if !(0..0x110000).contains(&n) {
                            return Err(Unwind::Exception(VmException::new(
                                "OverflowError",
                                "%c arg not in range(0x110000)",
                            )));
                        }
                        // A lone surrogate has no Rust `char`; see docs/vm.md.
                        char::from_u32(n as u32)
                            .map(String::from)
                            .unwrap_or_else(|| char::REPLACEMENT_CHARACTER.to_string())
                    }
                    _ => return Err(type_error("%c requires int or char")),
                }
            }
            // `%u` is a deprecated alias for `%d`, still accepted.
            'd' | 'i' | 'u' => {
                let v = take_arg(&keyed, values, &mut arg)?;
                let iv = v.to_bigint()?;
                crate::limits::check_int_to_str(&VmInt::from(iv.clone()))?;
                printf_signed(
                    &pad_digits(&iv.abs().to_str_radix(10), precision),
                    iv.is_negative(),
                    flag_plus,
                    flag_space,
                )
            }
            'x' | 'X' | 'o' => {
                let v = take_arg(&keyed, values, &mut arg)?;
                let iv = v.to_bigint()?;
                let neg = iv.is_negative();
                let abs = iv.abs();
                let mut digits = pad_digits(
                    &match conv {
                        'x' => abs.to_str_radix(16),
                        'X' => abs.to_str_radix(16).to_uppercase(),
                        _ => abs.to_str_radix(8),
                    },
                    precision,
                );
                if flag_alt {
                    let prefix = match conv {
                        'x' => "0x",
                        'X' => "0X",
                        _ => "0o",
                    };
                    digits = format!("{prefix}{digits}");
                }
                printf_signed(&digits, neg, flag_plus, flag_space)
            }
            'f' | 'F' | 'e' | 'E' | 'g' | 'G' => {
                let v = take_arg(&keyed, values, &mut arg)?;
                let x = v.to_float()?;
                let p = precision.unwrap_or(6);
                let neg = x.is_sign_negative() && x != 0.0;
                let abs = x.abs();
                // CPython spells the non-finite values in lower case whatever
                // the conversion is; Rust writes `NaN` / `inf`.
                let digits = if abs.is_nan() {
                    "nan".to_owned()
                } else if abs.is_infinite() {
                    "inf".to_owned()
                } else {
                    let body = match conv {
                        'e' => normalise_exp_notation(crate::limits::scientific(abs, p), false),
                        'E' => normalise_exp_notation(crate::limits::scientific(abs, p), true),
                        'g' | 'G' => format_g(
                            abs,
                            if p == 0 { 1 } else { p },
                            conv == 'G',
                            false,
                            flag_alt,
                        ),
                        _ => crate::limits::fixed(abs, p),
                    };
                    if flag_alt {
                        ensure_decimal_point(&body)
                    } else {
                        body
                    }
                };
                printf_signed(&digits, neg, flag_plus, flag_space)
            }
            other => {
                return Err(value_error(format!(
                    "unsupported format character '{other}'"
                )))
            }
        };

        out.push_str(&pad_printf(&body, width, flag_minus, flag_zero, conv));
    }
    Ok(out)
}

/// On an integer conversion a precision is a *minimum digit count*, zero-filled
/// on the left: `"%.3d" % 5` is `005`. It applies before the sign and any
/// alternate-form prefix, so `"%#.5x" % 255` is `0x000ff`.
fn pad_digits(digits: &str, precision: Option<usize>) -> String {
    match precision {
        Some(p) if digits.len() < p => format!("{}{digits}", "0".repeat(p - digits.len())),
        _ => digits.to_owned(),
    }
}

fn printf_signed(magnitude: &str, neg: bool, plus: bool, space: bool) -> String {
    if neg {
        format!("-{magnitude}")
    } else if plus {
        format!("+{magnitude}")
    } else if space {
        format!(" {magnitude}")
    } else {
        magnitude.to_owned()
    }
}

fn pad_printf(body: &str, width: Option<usize>, left: bool, zero: bool, conv: char) -> String {
    let Some(w) = width else {
        return body.to_owned();
    };
    let len = body.chars().count();
    if len >= w {
        return body.to_owned();
    }
    let pad = w - len;
    if left {
        let p: String = std::iter::repeat_n(' ', pad).collect();
        format!("{body}{p}")
    } else if zero
        && matches!(
            conv,
            'd' | 'i' | 'f' | 'F' | 'e' | 'E' | 'g' | 'G' | 'x' | 'X' | 'o'
        )
    {
        // Zero-pad after an optional sign.
        let (sign, rest) = match body.strip_prefix(['-', '+', ' ']) {
            Some(r) => (&body[..1], r),
            None => ("", body),
        };
        let p: String = std::iter::repeat_n('0', pad).collect();
        format!("{sign}{p}{rest}")
    } else {
        let p: String = std::iter::repeat_n(' ', pad).collect();
        format!("{p}{body}")
    }
}

fn overflow() -> Unwind {
    Unwind::Exception(VmException::new("OverflowError", "int overflow"))
}

/// `a / b` for two ints, correctly rounded as CPython's `long_true_divide`:
/// the operands are not converted to floats first, so `10**400 / 10**399`
/// is `10.0` (not `inf / inf`), and a quotient too large for a float raises.
fn int_true_div(a: &VmInt, b: &VmInt) -> Result<f64, Unwind> {
    use num_integer::Integer;
    use num_traits::{ToPrimitive, Zero};
    let (a, b) = (a.to_bigint(), b.to_bigint());
    let negative = a.is_negative() != b.is_negative() && !a.is_zero();
    let (a, b) = (a.abs(), b.abs());
    let exact = |n: &BigInt| n.bits() <= 53;
    let magnitude = if exact(&a) && exact(&b) {
        // Both operands are exact doubles, so IEEE division rounds once.
        a.to_f64().unwrap_or(0.0) / b.to_f64().unwrap_or(1.0)
    } else if a.is_zero() {
        0.0
    } else {
        // Scale to a 55–56-bit quotient, fold the remainder into a sticky
        // bit, and let the single rounding to 53 bits happen in `to_f64`.
        let shift = 55 + b.bits() as i64 - a.bits() as i64;
        let (num, den) = if shift >= 0 {
            (a << shift as usize, b)
        } else {
            (a, b << (-shift) as usize)
        };
        let (mut q, r) = num.div_rem(&den);
        if !r.is_zero() {
            q |= BigInt::from(1);
        }
        let q = q.to_f64().unwrap_or(f64::INFINITY);
        let exp = i32::try_from(-shift).unwrap_or(if shift > 0 { i32::MIN } else { i32::MAX });
        scale_pow2(q, exp)
    };
    if magnitude.is_infinite() {
        return Err(Unwind::Exception(VmException::new(
            "OverflowError",
            "integer division result too large for a float",
        )));
    }
    Ok(if negative { -magnitude } else { magnitude })
}

/// CPython's `RecursionError` for a comparison nested past its C recursion
/// budget (`a == b` on two 10,000-deep lists).
fn comparison_recursion() -> Unwind {
    Unwind::Exception(VmException::new(
        "RecursionError",
        "maximum recursion depth exceeded in comparison",
    ))
}

/// Resolve a sequence-repetition count (`seq * n` / `n * seq`). CPython treats
/// a negative count as an empty result but raises `OverflowError` when the
/// count does not fit an index-sized integer — the VM previously mapped both to
/// `0`, silently returning an empty sequence for `"a" * (2 ** 64)`.
fn repeat_count(n: &VmInt) -> Result<usize, Unwind> {
    if n.is_negative() {
        return Ok(0);
    }
    // An index-sized integer is `Py_ssize_t`, i.e. `isize`, so `2 ** 63` is
    // already too big even though it fits a `usize`.
    n.to_usize()
        .filter(|count| *count <= isize::MAX as usize)
        .ok_or_else(|| {
            Unwind::Exception(VmException::new(
                "OverflowError",
                "cannot fit 'int' into an index-sized integer",
            ))
        })
}

/// `seq * n` for a `list` / `tuple`: the element vector repeated `n` times.
/// The total length is size-checked first (`MemoryError`, as CPython), and the
/// backing allocation goes through `try_reserve_exact` so a count that fits an
/// index but not the machine (`[1, 1] * (2 ** 40)`) also surfaces as a
/// catchable `MemoryError` instead of aborting the process.
/// `a ** b` for a non-negative `b`. The result has between
/// `(bits(a) - 1) * b` and `bits(a) * b` bits: one that cannot be allocated
/// is a `MemoryError` (CPython's, once its own multiplication runs out)
/// rather than an abort, and the bases whose powers never grow (0, 1, -1)
/// take any exponent.
fn int_pow(a: &VmInt, b: &VmInt) -> Result<VmInt, Unwind> {
    if b.is_zero() {
        return Ok(VmInt::from(1));
    }
    if let Some(small) = a.to_i64() {
        match small {
            0 | 1 => return Ok(VmInt::from(small)),
            -1 => {
                let odd = !b.mod_floor(&VmInt::from(2)).is_zero();
                return Ok(VmInt::from(if odd { -1 } else { 1 }));
            }
            _ => {}
        }
    }
    let exp = b.to_u32().ok_or_else(crate::limits::memory_error)?;
    let least_bits = (a.bits() as u128 - 1) * exp as u128;
    crate::limits::ensure_int_bits(least_bits, true)?;
    Ok(a.pow(exp))
}

/// How many items `it` has left, for the iterators that know exactly
/// (CPython's `__length_hint__`). A list can still change under its
/// iterator, so this sizes a buffer and nothing else.
pub(crate) fn iter_len_hint(it: &Value) -> Option<u128> {
    let Value::Iter(state) = it else {
        return None;
    };
    let state = state.try_borrow().ok()?;
    Some(match &*state {
        IterState::Range {
            current,
            stop,
            step,
        } => crate::limits::range_len(*current, *stop, *step),
        IterState::List { items, index } => {
            items.try_borrow().ok()?.len().saturating_sub(*index) as u128
        }
        IterState::Tuple { items, index } | IterState::Reversed { items, index } => {
            items.len().saturating_sub(*index) as u128
        }
        IterState::Str { chars, index } => chars.len().saturating_sub(*index) as u128,
        _ => return None,
    })
}

/// How many items a range iterator has left; `None` for anything else. A
/// range's items are distinct, so a set or dict built from one needs at
/// least that many slots.
pub(crate) fn range_iter_len(it: &Value) -> Option<u128> {
    let Value::Iter(state) = it else {
        return None;
    };
    match &*state.try_borrow().ok()? {
        IterState::Range {
            current,
            stop,
            step,
        } => Some(crate::limits::range_len(*current, *stop, *step)),
        _ => None,
    }
}

/// `MemoryError` up front when `it` is a range too long for a table of
/// `slot_bytes`-byte slots to hold — `set(range(10**12))` fails at once
/// rather than after filling memory.
pub(crate) fn ensure_range_fits(it: &Value, slot_bytes: usize) -> Result<(), Unwind> {
    if let Some(n) = range_iter_len(it) {
        let n = usize::try_from(n).map_err(|_| crate::limits::memory_error())?;
        crate::limits::ensure_alloc_items(n, slot_bytes)?;
    }
    Ok(())
}

fn repeat_elements(elems: &[Value], n: &VmInt) -> Result<Vec<Value>, Unwind> {
    let count = repeat_count_checked(elems.len(), n, repeated_out_of_memory())?;
    let total = elems.len().saturating_mul(count);
    let mut out: Vec<Value> = Vec::new();
    out.try_reserve_exact(total)
        .map_err(|_| repeated_out_of_memory())?;
    for _ in 0..count {
        out.extend(elems.iter().cloned());
    }
    Ok(out)
}

/// Like [`repeat_count`], but also rejects a repetition whose *total* size
/// (`elem_len * count`) would not fit an index-sized allocation. CPython raises
/// here before allocating — `OverflowError` for `str`/`bytes`, `MemoryError`
/// for `list`/`tuple` — whereas the subsequent `str::repeat` / `Vec::repeat` /
/// `Vec::with_capacity` panics with "capacity overflow" (a capacity above
/// `isize::MAX`), aborting `tyc run` with exit 101 instead of a catchable
/// exception. `too_long` is the exception to raise; the caller picks its kind.
fn repeat_count_checked(elem_len: usize, n: &VmInt, too_long: Unwind) -> Result<usize, Unwind> {
    let count = repeat_count(n)?;
    match elem_len.checked_mul(count) {
        Some(total) if total <= isize::MAX as usize => Ok(count),
        _ => Err(too_long),
    }
}

/// CPython's `OverflowError` for an over-long `str`/`bytes` repetition. The
/// message's verb differs by type ("string is" vs "bytes are"), so the caller
/// passes it verbatim.
fn repeated_too_long(message: &'static str) -> Unwind {
    Unwind::Exception(VmException::new("OverflowError", message))
}

/// CPython raises `MemoryError` (not `OverflowError`) for an over-long
/// `list`/`tuple` repetition.
fn repeated_out_of_memory() -> Unwind {
    Unwind::Exception(VmException::new("MemoryError", ""))
}

/// CPython's `float_divmod` (Objects/floatobject.c) — the exact basis for float
/// `//` and `%` and for `divmod(float, float)`. Returns `(floordiv, mod)`.
///
/// This is deliberately NOT `((a / b).floor(), a - b * (a / b).floor())`: the
/// intermediate `a / b` rounds, so `7.0 // 0.1` would come out 70.0 instead of
/// the correct 69.0. The fmod-based reconstruction below is what CPython does,
/// including the divisor-signed zero for `mod` and the round-half-correction on
/// `floordiv`. The caller guarantees `b != 0.0`.
pub(crate) fn float_divmod(a: f64, b: f64) -> (f64, f64) {
    let mut m = a % b; // C fmod: magnitude < |b|, sign of the dividend
    let mut d = (a - m) / b;
    if m != 0.0 {
        // Push the remainder onto the divisor's side of zero (Python's rule),
        // adjusting the quotient to match.
        if (b < 0.0) != (m < 0.0) {
            m += b;
            d -= 1.0;
        }
    } else {
        // Remainder is zero: its sign is the divisor's (`7.0 % -7.0 == -0.0`).
        m = 0.0_f64.copysign(b);
    }
    let floordiv = if d != 0.0 {
        let fl = d.floor();
        // `d` was formed by an exact subtraction then a divide, so it can land
        // just under an integer; snap up when it is within half a ULP-scale.
        if d - fl > 0.5 {
            fl + 1.0
        } else {
            fl
        }
    } else {
        // Quotient is zero: its sign is that of the true quotient `a / b`.
        0.0_f64.copysign(a / b)
    };
    (floordiv, m)
}

pub fn normalize_index(i: i64, len: usize) -> Option<usize> {
    let len_i = len as i64;
    let idx = if i < 0 { i + len_i } else { i };
    if idx < 0 || idx >= len_i {
        None
    } else {
        Some(idx as usize)
    }
}

/// Normalise a slice's `start`, `stop`, `step` for a sequence of length `len`
/// using CPython's algorithm (see `PySlice_AdjustIndices`). Returns signed
/// indices because negative-step slices need `stop` to be able to reach `-1`
/// (one before index 0). The caller iterates `idx += step` from `start` until
/// the appropriate boundary.
fn compute_slice(
    lower: &Value,
    upper: &Value,
    step: i64,
    len: usize,
) -> Result<(i64, i64, i64), Unwind> {
    let len_i = len as i64;
    let clamp_start = |x: i64| -> i64 {
        let x = if x < 0 { x.saturating_add(len_i) } else { x };
        if step > 0 {
            x.clamp(0, len_i)
        } else {
            x.clamp(-1, len_i - 1)
        }
    };
    let clamp_stop = |x: i64| -> i64 {
        let x = if x < 0 { x.saturating_add(len_i) } else { x };
        if step > 0 {
            x.clamp(0, len_i)
        } else {
            x.clamp(-1, len_i - 1)
        }
    };
    let start = match lower {
        Value::None => {
            if step > 0 {
                0
            } else {
                len_i - 1
            }
        }
        v => clamp_start(slice_bound(v)?),
    };
    let stop = match upper {
        Value::None => {
            if step > 0 {
                len_i
            } else {
                -1
            }
        }
        v => clamp_stop(slice_bound(v)?),
    };
    Ok((start, stop, step))
}

/// The strings CPython caches as singletons: `""` and one Latin-1 character.
fn is_str_singleton(s: &str) -> bool {
    let mut chars = s.chars();
    match (chars.next(), chars.next()) {
        (None, _) => true,
        (Some(c), None) => (c as u32) < 256,
        _ => false,
    }
}

fn values_identical(a: &Value, b: &Value) -> bool {
    use Value::*;
    match (a, b) {
        (None, None) => true,
        (Bool(x), Bool(y)) => x == y,
        (FloatData(x), FloatData(y)) => x.identity != 0 && x.identity == y.identity,
        (Int(x), Int(y)) => x == y,
        // CPython keeps one object per text only for constants, interned
        // names and the empty / one-Latin-1-character singletons; any other
        // freshly built string is its own object.
        (Str(x), Str(y)) => Rc::ptr_eq(x, y) || (x == y && is_str_singleton(x)),
        (List(x), List(y)) => Rc::ptr_eq(x, y),
        (Tuple(x), Tuple(y)) => Rc::ptr_eq(x, y),
        (Dict(x), Dict(y)) => Rc::ptr_eq(x, y),
        (Set(x), Set(y)) => Rc::ptr_eq(x, y),
        (Instance(x), Instance(y)) => Rc::ptr_eq(x, y),
        (Module(x), Module(y)) => Rc::ptr_eq(x, y),
        (Class(x), Class(y)) => Rc::ptr_eq(x, y),
        // `type([]) is list`: `type(x)` hands back the cached stand-in class
        // for a builtin, while the name `list` is its constructor native —
        // one type object in CPython.
        (Class(c), Native(n)) | (Native(n), Class(c)) => {
            c.name == n.name
                && (((crate::builtins::is_builtin_type_name(n.name)
                    || builtin_exc_mro(n.name).is_some())
                    && crate::builtins::is_builtin_type_class(c))
                    || crate::builtins::is_builtin_shim_class(c))
        }
        // A function object is one `Rc`, so `g is f` after `g = f` (and
        // `wrapper.__wrapped__ is f`) holds, as in CPython.
        (Function(x), Function(y)) => Rc::ptr_eq(x, y),
        (Native(x), Native(y)) => Rc::ptr_eq(x, y),
        (Coroutine(x), Coroutine(y)) => Rc::ptr_eq(x, y),
        // An iterator / generator is one shared state: `iter(g) is g`.
        (Iter(x), Iter(y)) => Rc::ptr_eq(x, y),
        // One raised exception keeps its payload `Rc` through every clone.
        (Exception { .. }, Exception { .. }) => crate::value::exception_values_identical(a, b),
        _ => false,
    }
}

/// Both operands are `int`, `float` or `bool` — the only pairs whose ordering
/// can fail for a reason other than their types (a NaN). `complex` is
/// deliberately excluded: CPython refuses to order it at all.
fn both_numeric(l: &Value, r: &Value) -> bool {
    let numeric = |v: &Value| matches!(v, Value::Int(_) | Value::FloatData(_) | Value::Bool(_));
    numeric(l) && numeric(r)
}

/// CPython's `TypeError` for an ordering comparison between unorderable types.
fn unorderable(l: &Value, op: &str, r: &Value) -> Unwind {
    type_error(format!(
        "'{op}' not supported between instances of '{}' and '{}'",
        l.type_display_name(),
        r.type_display_name()
    ))
}

/// A sequence subscript as an index: ints and bools only, with CPython's
/// `list indices must be integers or slices, not float` wording otherwise.
fn sequence_index(key: &Value, seq: &str) -> Result<i64, Unwind> {
    match key {
        Value::Int(_) | Value::Bool(_) => index_int(key),
        other => Err(type_error(format!(
            "{seq} indices must be integers or slices, not {}",
            other.type_name()
        ))),
    }
}

/// An integer subscript: CPython's `IndexError` for one that does not fit
/// `Py_ssize_t` (`[1][-(2**70)]`).
fn index_int(key: &Value) -> Result<i64, Unwind> {
    match key {
        Value::Int(n) => n
            .to_i64()
            .ok_or_else(|| index_error("cannot fit 'int' into an index-sized integer")),
        other => other.to_int(),
    }
}

/// A slice bound: CPython clips one outside `Py_ssize_t` to its range
/// (`'abc'[2**64:]` is `''`).
fn slice_bound(v: &Value) -> Result<i64, Unwind> {
    match v {
        Value::Int(n) => {
            Ok(n.to_i64()
                .unwrap_or(if n.is_negative() { i64::MIN } else { i64::MAX }))
        }
        other => other.to_int(),
    }
}

/// The diagnostic for a resume path that does not line up with the construct
/// being re-entered — a VM bug, never a user error.
fn resume_mismatch(frame: &ResumeFrame) -> Unwind {
    Unwind::Exception(VmException::new(
        "RuntimeError",
        format!("internal VM error: generator resume path mismatch at {frame:?}"),
    ))
}

/// The lazy generator behind an iterator value, if it is one.
/// `async for` over a builtin synchronous container is CPython's
/// `TypeError`: none of them defines `__aiter__`.
fn reject_sync_only_async_iterable(v: &Value) -> Result<(), Unwind> {
    // A synchronous iterator (`iter(xs)`, a sync generator) has no
    // `__aiter__` either; only an async generator's iterator does.
    let sync_iterator = match v {
        Value::Iter(it) => match &*it.borrow() {
            IterState::Generator(g) => !g.borrow().function.is_async,
            // `(x async for x in src)` is an async generator.
            IterState::GenExpr(g) => !crate::value::genexpr_is_async(&g.borrow()),
            IterState::AsyncUserIter(_) => false,
            _ => true,
        },
        _ => false,
    };
    // A plain coroutine has no `__aiter__` either (an async generator
    // call arrives as a coroutine thunk too, and is iterable).
    let coroutine = matches!(v, Value::Coroutine(t)
        if matches!(t.function.generator, crate::value::GeneratorKind::NotGenerator));
    // A class is iterated through its metaclass, and neither `type` nor
    // `EnumType` defines `__aiter__`.
    if let Value::Class(c) = v {
        let meta = if Interpreter::is_enum_class(c) {
            "EnumType"
        } else {
            "type"
        };
        return Err(type_error(format!(
            "'async for' requires an object with __aiter__ method, got {meta}"
        )));
    }
    if sync_iterator
        || coroutine
        || matches!(
            v,
            Value::List(_)
                | Value::Tuple(_)
                | Value::Str(_)
                | Value::Bytes(_)
                | Value::Dict(_)
                | Value::Set(_)
                | Value::Range { .. }
                | Value::DictView { .. }
        )
    {
        return Err(type_error(format!(
            "'async for' requires an object with __aiter__ method, got {}",
            v.type_display_name()
        )));
    }
    Ok(())
}

/// `it.__reduce__()` for a builtin iterator, shaped as CPython's: the
/// callable that rebuilds it, its arguments and (for a positioned
/// iterator) the index `__setstate__` restores. This is what lets `copy`
/// copy an iterator: a list iterator's copy shares the list and resumes
/// at the same place, a dict or set iterator's is a list iterator over
/// the entries still to come, and a generator cannot be copied at all.
fn iter_reduce(interp: &mut Interpreter, target: &Value) -> Result<Value, Unwind> {
    let Value::Iter(it) = target else {
        return Err(type_error("cannot pickle this object"));
    };
    enum Plan {
        Seq(&'static str, Value, Option<i64>),
        Remaining,
        Wrap(&'static str, Vec<Value>),
        Refuse(&'static str),
    }
    let plan = match &*it.borrow() {
        IterState::List { items, index } => {
            Plan::Seq("iter", Value::List(items.clone()), Some(*index as i64))
        }
        IterState::Tuple { items, index } => {
            Plan::Seq("iter", Value::Tuple(items.clone()), Some(*index as i64))
        }
        IterState::Str { chars, index } => Plan::Seq(
            "iter",
            Value::Str(Rc::new(chars.iter().collect())),
            Some(*index as i64),
        ),
        IterState::Range {
            current,
            stop,
            step,
        } => Plan::Seq(
            "iter",
            Value::Range {
                start: *current,
                stop: *stop,
                step: *step,
            },
            None,
        ),
        // CPython's state is the index of the next item to yield.
        IterState::ListRev { list, index } => Plan::Seq(
            "reversed",
            Value::List(list.clone()),
            Some(*index as i64 - 1),
        ),
        IterState::SeqIter { obj, index } => Plan::Seq("iter", obj.clone(), Some(*index as i64)),
        IterState::Dict { .. }
        | IterState::DictRev { .. }
        | IterState::Set { .. }
        | IterState::Reversed { .. } => Plan::Remaining,
        IterState::Enumerate { inner, index } => Plan::Wrap(
            "enumerate",
            vec![Value::Iter(inner.clone()), Value::Int(VmInt::from(*index))],
        ),
        IterState::Zip { inners } => {
            Plan::Wrap("zip", inners.iter().cloned().map(Value::Iter).collect())
        }
        IterState::Map { func, inner, star } => {
            let mut args = vec![func.clone()];
            if *star {
                match &*inner.borrow() {
                    IterState::Zip { inners } => {
                        args.extend(inners.iter().cloned().map(Value::Iter));
                    }
                    _ => args.push(Value::Iter(inner.clone())),
                }
            } else {
                args.push(Value::Iter(inner.clone()));
            }
            Plan::Wrap("map", args)
        }
        IterState::Filter { func, inner } => {
            Plan::Wrap("filter", vec![func.clone(), Value::Iter(inner.clone())])
        }
        IterState::Generator(_) | IterState::GenExpr(_) => Plan::Refuse("generator"),
        IterState::UserIter(_) | IterState::AsyncUserIter(_) => Plan::Refuse("iterator"),
    };
    let builtin = |interp: &Interpreter, name: &str| {
        interp
            .builtin_globals
            .get(name)
            .cloned()
            .ok_or_else(|| type_error(format!("cannot pickle '{name}' iterator")))
    };
    let parts = match plan {
        Plan::Seq(ctor, seq, state) => {
            let mut parts = vec![builtin(interp, ctor)?, Value::Tuple(Rc::new(vec![seq]))];
            if let Some(state) = state {
                parts.push(Value::Int(VmInt::from(state)));
            }
            parts
        }
        Plan::Remaining => {
            // Step a twin of the iterator over the same live container, so
            // the original keeps its place.
            let twin = {
                let state = it.borrow();
                match &*state {
                    IterState::Dict {
                        dict,
                        kind,
                        index,
                        used,
                        remaining,
                    } => IterState::Dict {
                        dict: dict.clone(),
                        kind: *kind,
                        index: *index,
                        used: *used,
                        remaining: *remaining,
                    },
                    IterState::DictRev {
                        dict,
                        kind,
                        index,
                        used,
                    } => IterState::DictRev {
                        dict: dict.clone(),
                        kind: *kind,
                        index: *index,
                        used: *used,
                    },
                    IterState::Set {
                        set,
                        pos,
                        used,
                        remaining,
                    } => IterState::Set {
                        set: set.clone(),
                        pos: *pos,
                        used: *used,
                        remaining: *remaining,
                    },
                    IterState::Reversed { items, index } => IterState::Reversed {
                        items: items.clone(),
                        index: *index,
                    },
                    _ => unreachable!("only the snapshot shapes reach here"),
                }
            };
            let twin = Value::Iter(Rc::new(RefCell::new(twin)));
            let mut rest = Vec::new();
            interp.drain_iter(&twin, &mut rest)?;
            vec![
                builtin(interp, "iter")?,
                Value::Tuple(Rc::new(vec![Value::List(Rc::new(RefCell::new(rest)))])),
            ]
        }
        Plan::Wrap(ctor, args) => vec![builtin(interp, ctor)?, Value::Tuple(Rc::new(args))],
        Plan::Refuse(kind) => {
            return Err(type_error(format!("cannot pickle '{kind}' object")));
        }
    };
    Ok(Value::Tuple(Rc::new(parts)))
}

/// The iterators CPython gives a `__setstate__`: the ones that resume at an
/// index into a sequence. Dict, set and generator iterators have none.
fn iter_is_positioned(target: &Value) -> bool {
    let Value::Iter(it) = target else {
        return false;
    };
    matches!(
        &*it.borrow(),
        IterState::List { .. }
            | IterState::Tuple { .. }
            | IterState::Str { .. }
            | IterState::SeqIter { .. }
            | IterState::ListRev { .. }
    )
}

/// `it.__setstate__(index)` for a positioned builtin iterator, clamped
/// as CPython clamps it.
fn iter_setstate(target: &Value, state: &Value) -> Result<Value, Unwind> {
    let Value::Iter(it) = target else {
        return Ok(Value::None);
    };
    let Value::Int(i) = state else {
        return Err(type_error("an integer is required"));
    };
    // CPython takes a `Py_ssize_t` here: a state that does not fit is an
    // `OverflowError`, never a wrapped or saturated index.
    let n: i64 = i.to_bigint().try_into().map_err(|_| {
        Unwind::Exception(VmException::new(
            "OverflowError",
            "Python int too large to convert to C ssize_t",
        ))
    })?;
    let n = n.max(-1);
    match &mut *it.borrow_mut() {
        IterState::List { items, index } => {
            *index = (n.max(0) as usize).min(items.borrow().len());
        }
        IterState::Tuple { items, index } => *index = (n.max(0) as usize).min(items.len()),
        IterState::Str { chars, index } => *index = (n.max(0) as usize).min(chars.len()),
        IterState::SeqIter { index, .. } => *index = n.max(0) as usize,
        IterState::ListRev { list, index } => {
            *index = ((n + 1) as usize).min(list.borrow().len());
        }
        _ => {}
    }
    Ok(Value::None)
}

pub(crate) fn as_generator(v: &Value) -> Option<Rc<RefCell<GeneratorState>>> {
    if let Value::Iter(it) = v {
        if let IterState::Generator(g) = &*it.borrow() {
            return Some(g.clone());
        }
    }
    None
}

/// A finished generator's `return` value (`StopIteration.value`).
fn generator_return_value(v: &Value) -> Option<Value> {
    as_generator(v).and_then(|g| g.borrow().return_value.clone())
}

/// The `StopIteration` a consumer sees when `it` is exhausted — carrying a
/// generator's `return` value as `.value` / `args[0]` when there is one.
pub(crate) fn stop_iteration_for(it: &Value) -> Unwind {
    match generator_return_value(it) {
        Some(v) if !matches!(v, Value::None) => {
            let message = v.py_str();
            Unwind::Exception(
                VmException::new("StopIteration", message.clone()).with_value(Value::Exception {
                    kind: Rc::new("StopIteration".to_owned()),
                    message: Rc::new(message),
                    args: Rc::new(vec![v]),
                    chain: None,
                }),
            )
        }
        _ => crate::error::stop_iteration(),
    }
}

/// Classify a function body: not a generator, a lazily-resumable generator,
/// or one that must run eagerly (see [`GeneratorKind`]).
pub(crate) fn generator_kind(is_async: bool, body: &[Stmt]) -> GeneratorKind {
    // An `async def` containing a `yield` is an async *generator*, and the
    // resumable tree-walk drives it exactly as it drives a sync one — the
    // VM forces every `await` inline, so nothing in the body needs a
    // different suspension mechanism. Treating it as eager instead ran the
    // whole body at the call, so the teardown after a `@asynccontextmanager`
    // generator's `yield` executed *before* the `async with` body. Bodies
    // whose yields sit in positions the tree-walk cannot suspend at still
    // fall back to eager, sync and async alike.
    let _ = is_async;
    if !body_is_generator(body) {
        GeneratorKind::NotGenerator
    } else if !body_lazy_ok(body) {
        GeneratorKind::Eager
    } else {
        GeneratorKind::Lazy
    }
}

/// Whether every `yield` in `body` sits in a position the resumable
/// tree-walk can suspend at. A `yield from` must be a statement of its own
/// or the whole right-hand side of a (possibly annotated) assignment. A plain
/// `yield` may additionally sit anywhere inside the value expression of an
/// expression / assignment / augmented-assignment / `return` statement, as
/// long as it is the *first effect* that statement evaluates — the statement
/// is re-run from its start on resume, so everything before the yield node
/// must be side-effect-free (names, literals, lambdas) and there must be only
/// one yield in it. Anything else (a yield in a loop test, a `with` item, a
/// call argument after another call, two yields in one expression, a
/// `try*`) forces the eager strategy.
fn body_lazy_ok(body: &[Stmt]) -> bool {
    body.iter().all(stmt_lazy_ok)
}

/// What a statement's value expression does first, in evaluation order.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FirstEffect {
    /// No side effect at all (and no yield).
    Pure,
    /// The first effectful thing evaluated is a `yield` expression.
    Yield,
    /// Something effectful (a call, an operator that may dispatch a dunder,
    /// an attribute load, …) runs before any yield — or a `yield from`.
    Effect,
}

/// Compose two sub-expressions evaluated in order.
fn then_effect(first: FirstEffect, second: impl FnOnce() -> FirstEffect) -> FirstEffect {
    match first {
        FirstEffect::Pure => second(),
        other => other,
    }
}

fn first_effect_all<'a>(exprs: impl Iterator<Item = &'a Expr>) -> FirstEffect {
    let mut acc = FirstEffect::Pure;
    for e in exprs {
        acc = then_effect(acc, || first_effect(e));
        if acc != FirstEffect::Pure {
            break;
        }
    }
    acc
}

fn first_effect(e: &Expr) -> FirstEffect {
    use FirstEffect::*;
    match e {
        Expr::Yield(y) => match y.value.as_deref() {
            // The operand is evaluated once, before the suspension, and never
            // again — any effect in it is fine; a nested yield is not.
            Some(v) if expr_has_yield(v) => Effect,
            _ => Yield,
        },
        Expr::YieldFrom(_) | Expr::Await(_) => Effect,
        Expr::Name(_)
        | Expr::NumberLiteral(_)
        | Expr::StringLiteral(_)
        | Expr::BytesLiteral(_)
        | Expr::BooleanLiteral(_)
        | Expr::NoneLiteral(_)
        | Expr::EllipsisLiteral(_) => Pure,
        // Creating a lambda evaluates its parameter defaults, and nothing
        // else.
        Expr::Lambda(l) => first_effect_all(lambda_defaults(l)),
        Expr::Tuple(t) => first_effect_all(t.elts.iter()),
        Expr::List(l) => first_effect_all(l.elts.iter()),
        Expr::Starred(s) => first_effect(&s.value),
        Expr::Named(n) => first_effect(&n.value),
        // A conditional evaluates its (pure) test, then exactly one branch:
        // a yield in either branch is still the first effect.
        Expr::If(t) => then_effect(first_effect(&t.test), || {
            let (b, o) = (first_effect(&t.body), first_effect(&t.orelse));
            match (b, o) {
                (Effect, _) | (_, Effect) => Effect,
                (Yield, _) | (_, Yield) => Yield,
                _ => Pure,
            }
        }),
        // Operands first; the operator application itself may dispatch a
        // dunder, so a fully-pure operation still counts as an effect.
        Expr::BinOp(b) => match then_effect(first_effect(&b.left), || first_effect(&b.right)) {
            Pure => Effect,
            other => other,
        },
        Expr::UnaryOp(u) => match first_effect(&u.operand) {
            Pure => Effect,
            other => other,
        },
        Expr::Compare(c) => {
            match then_effect(first_effect(&c.left), || {
                first_effect_all(c.comparators.iter())
            }) {
                Pure => Effect,
                other => other,
            }
        }
        Expr::BoolOp(b) => match first_effect_all(b.values.iter()) {
            Pure => Effect,
            other => other,
        },
        // Callee, then arguments in order, then the call itself.
        Expr::Call(c) => {
            let args = then_effect(first_effect(&c.func), || {
                then_effect(first_effect_all(c.arguments.args.iter()), || {
                    first_effect_all(c.arguments.keywords.iter().map(|k| &k.value))
                })
            });
            match args {
                Pure => Effect,
                other => other,
            }
        }
        Expr::Subscript(s) => {
            match then_effect(first_effect(&s.value), || first_effect(&s.slice)) {
                Pure => Effect,
                other => other,
            }
        }
        Expr::Slice(s) => {
            let parts = [s.lower.as_deref(), s.upper.as_deref(), s.step.as_deref()];
            first_effect_all(parts.iter().flatten().copied())
        }
        Expr::Attribute(a) => match first_effect(&a.value) {
            Pure => Effect,
            other => other,
        },
        Expr::FString(f) => {
            let mut acc = Pure;
            for part in f.value.iter() {
                if let FStringPart::FString(fs) = part {
                    for el in fs.elements.iter() {
                        if let InterpolatedStringElement::Interpolation(interp) = el {
                            acc = then_effect(acc, || first_effect(&interp.expression));
                            if acc != Pure {
                                return acc;
                            }
                        }
                    }
                }
            }
            match acc {
                Pure => Effect,
                other => other,
            }
        }
        // Set / dict literals hash their elements (a possible `__hash__`
        // call); the elements themselves are evaluated first.
        Expr::Set(s) => match first_effect_all(s.elts.iter()) {
            Pure => Effect,
            other => other,
        },
        Expr::Dict(d) => {
            let mut acc = Pure;
            for item in &d.items {
                if let Some(k) = &item.key {
                    acc = then_effect(acc, || first_effect(k));
                }
                acc = then_effect(acc, || first_effect(&item.value));
                if acc != Pure {
                    return acc;
                }
            }
            Effect
        }
        _ => Effect,
    }
}

/// A lambda's parameter defaults, which run when the lambda is created.
fn lambda_defaults(l: &ast::ExprLambda) -> impl Iterator<Item = &Expr> {
    l.parameters
        .iter()
        .flat_map(|p| p.iter_non_variadic_params())
        .filter_map(|p| p.default())
}

fn count_yields(e: &Expr) -> usize {
    use ruff_python_ast::Expr::*;
    match e {
        Yield(_) | YieldFrom(_) => 1,
        Lambda(l) => lambda_defaults(l).map(count_yields).sum(),
        BoolOp(x) => x.values.iter().map(count_yields).sum(),
        BinOp(x) => count_yields(&x.left) + count_yields(&x.right),
        UnaryOp(x) => count_yields(&x.operand),
        Compare(x) => count_yields(&x.left) + x.comparators.iter().map(count_yields).sum::<usize>(),
        Call(x) => {
            count_yields(&x.func)
                + x.arguments.args.iter().map(count_yields).sum::<usize>()
                + x.arguments
                    .keywords
                    .iter()
                    .map(|k| count_yields(&k.value))
                    .sum::<usize>()
        }
        Tuple(x) => x.elts.iter().map(count_yields).sum(),
        List(x) => x.elts.iter().map(count_yields).sum(),
        Set(x) => x.elts.iter().map(count_yields).sum(),
        Starred(x) => count_yields(&x.value),
        If(x) => count_yields(&x.test) + count_yields(&x.body) + count_yields(&x.orelse),
        Named(x) => count_yields(&x.value),
        Await(x) => count_yields(&x.value),
        Subscript(x) => count_yields(&x.value) + count_yields(&x.slice),
        Attribute(x) => count_yields(&x.value),
        Dict(x) => x
            .items
            .iter()
            .map(|i| i.key.as_ref().map(count_yields).unwrap_or(0) + count_yields(&i.value))
            .sum(),
        FString(x) => x
            .value
            .iter()
            .map(|part| match part {
                FStringPart::Literal(_) => 0,
                FStringPart::FString(fs) => fs
                    .elements
                    .iter()
                    .map(|el| match el {
                        InterpolatedStringElement::Literal(_) => 0,
                        InterpolatedStringElement::Interpolation(interp) => {
                            count_yields(&interp.expression)
                        }
                    })
                    .sum(),
            })
            .sum(),
        other => usize::from(expr_has_yield(other)),
    }
}

/// Whether a statement's value expression can host its yields lazily: either
/// it *is* a yield (`yield v` / `yield from it`, possibly with a yield-free
/// operand), or it contains exactly one plain `yield` that is the first
/// effect the expression evaluates.
fn value_lazy_ok(e: &Expr) -> bool {
    match e {
        Expr::Yield(y) => !y.value.as_deref().is_some_and(expr_has_yield),
        Expr::YieldFrom(y) => !expr_has_yield(&y.value),
        other => {
            !expr_has_yield(other)
                || (count_yields(other) == 1 && first_effect(other) == FirstEffect::Yield)
        }
    }
}

fn stmt_lazy_ok(s: &Stmt) -> bool {
    use ruff_python_ast::Stmt::*;
    match s {
        // A yield in a nested `def` / `class` header cannot be resumed.
        FunctionDef(_) | ClassDef(_) => !stmt_has_yield(s),
        Expr(e) => value_lazy_ok(&e.value),
        Assign(a) => !a.targets.iter().any(expr_has_yield) && value_lazy_ok(&a.value),
        AnnAssign(a) => !expr_has_yield(&a.target) && a.value.as_deref().is_none_or(value_lazy_ok),
        // The target place is resolved before the value; only a bare name
        // target is effect-free enough to re-evaluate on resume.
        AugAssign(a) => {
            !expr_has_yield(&a.target)
                && (!expr_has_yield(&a.value)
                    || (matches!(a.target.as_ref(), ast::Expr::Name(_)) && value_lazy_ok(&a.value)))
        }
        Return(r) => r.value.as_deref().is_none_or(value_lazy_ok),
        If(x) => {
            !expr_has_yield(&x.test)
                && body_lazy_ok(&x.body)
                && x.elif_else_clauses
                    .iter()
                    .all(|c| !c.test.as_ref().is_some_and(expr_has_yield) && body_lazy_ok(&c.body))
        }
        While(x) => !expr_has_yield(&x.test) && body_lazy_ok(&x.body) && body_lazy_ok(&x.orelse),
        For(x) => {
            !expr_has_yield(&x.iter)
                && !expr_has_yield(&x.target)
                && body_lazy_ok(&x.body)
                && body_lazy_ok(&x.orelse)
        }
        With(x) => {
            x.items.iter().all(|i| {
                !expr_has_yield(&i.context_expr)
                    && !i.optional_vars.as_deref().is_some_and(expr_has_yield)
            }) && body_lazy_ok(&x.body)
        }
        Match(x) => {
            !expr_has_yield(&x.subject)
                && x.cases.iter().all(|c| {
                    !c.guard.as_deref().is_some_and(expr_has_yield) && body_lazy_ok(&c.body)
                })
        }
        Try(x) => {
            !x.is_star
                && body_lazy_ok(&x.body)
                && x.handlers.iter().all(|h| {
                    let ruff_python_ast::ExceptHandler::ExceptHandler(h) = h;
                    !h.type_.as_deref().is_some_and(expr_has_yield) && body_lazy_ok(&h.body)
                })
                && body_lazy_ok(&x.orelse)
                && body_lazy_ok(&x.finalbody)
        }
        Raise(r) => {
            !r.exc.as_deref().is_some_and(expr_has_yield)
                && !r.cause.as_deref().is_some_and(expr_has_yield)
        }
        Assert(a) => !expr_has_yield(&a.test) && !a.msg.as_deref().is_some_and(expr_has_yield),
        Delete(d) => !d.targets.iter().any(expr_has_yield),
        _ => !stmt_has_yield(s),
    }
}

/// Whether a function body is a generator — i.e. contains a `yield` /
/// `yield from` reachable without crossing a nested function/lambda boundary.
fn body_is_generator(body: &[Stmt]) -> bool {
    body.iter().any(stmt_has_yield)
}

fn stmt_has_yield(s: &Stmt) -> bool {
    let mut finder = YieldFinder::default();
    ruff_python_ast::visitor::Visitor::visit_stmt(&mut finder, s);
    finder.found
}

fn expr_has_yield(e: &Expr) -> bool {
    let mut finder = YieldFinder::default();
    ruff_python_ast::visitor::Visitor::visit_expr(&mut finder, e);
    finder.found
}

/// Finds a `yield` / `yield from` belonging to the current function scope,
/// in any expression position of any statement (an `assert` test, a `del`
/// or assignment target, an `except` type, a `match` guard, ...). A nested
/// `def` / `class` / lambda owns the yields in its body; only its header
/// (decorators, defaults, annotations, bases), which runs in the enclosing
/// scope, is ours.
#[derive(Default)]
struct YieldFinder {
    found: bool,
}

impl<'a> ruff_python_ast::visitor::Visitor<'a> for YieldFinder {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        if self.found {
            return;
        }
        match stmt {
            Stmt::FunctionDef(f) => {
                for d in &f.decorator_list {
                    self.visit_expr(&d.expression);
                }
                // Defaults and annotations are evaluated when the `def` runs.
                for p in f.parameters.iter() {
                    if let Some(d) = p.default() {
                        self.visit_expr(d);
                    }
                    if let Some(a) = p.annotation() {
                        self.visit_expr(a);
                    }
                }
                if let Some(r) = &f.returns {
                    self.visit_expr(r);
                }
            }
            Stmt::ClassDef(c) => {
                for d in &c.decorator_list {
                    self.visit_expr(&d.expression);
                }
                if let Some(args) = &c.arguments {
                    self.visit_arguments(args);
                }
            }
            _ => ruff_python_ast::visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        if self.found {
            return;
        }
        match expr {
            Expr::Yield(_) | Expr::YieldFrom(_) => self.found = true,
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
}

/// Enforce that `__str__` / `__repr__` returned a `str` (CPython raises
/// `TypeError` otherwise) and unwrap it.
fn require_str_return(v: Value, dunder: &str) -> Result<String, Unwind> {
    match v {
        Value::Str(s) => Ok((*s).clone()),
        other => Err(Unwind::Exception(VmException::new(
            "TypeError",
            format!(
                "{} returned non-string (type {})",
                dunder,
                other.type_name()
            ),
        ))),
    }
}

/// The dunder method name a binary operator dispatches to on its left operand.
/// View a numeric `Value` as a complex `(real, imag)` pair, or `None` if it
/// isn't a number. `int` / `float` / `bool` map to a zero imaginary part.
fn value_as_complex(v: &Value) -> Option<(f64, f64)> {
    match v {
        Value::Complex(re, im) => Some((*re, *im)),
        Value::FloatData(crate::value::VmFloat { value: x, .. }) => Some((*x, 0.0)),
        Value::Int(i) => Some((i.to_f64(), 0.0)),
        Value::Bool(b) => Some((*b as i64 as f64, 0.0)),
        _ => None,
    }
}

/// Complex arithmetic for `+ - * /`. Other operators return the standard
/// "unsupported operand" error.
fn complex_binop(op: Operator, ar: f64, ai: f64, br: f64, bi: f64) -> Result<Value, Unwind> {
    use Operator::*;
    match op {
        Add => Ok(Value::Complex(ar + br, ai + bi)),
        Sub => Ok(Value::Complex(ar - br, ai - bi)),
        Mult => Ok(Value::Complex(ar * br - ai * bi, ar * bi + ai * br)),
        Div => {
            // (a / b) = (a * conj(b)) / |b|^2
            let denom = br * br + bi * bi;
            if denom == 0.0 {
                return Err(zero_division());
            }
            Ok(Value::Complex(
                (ar * br + ai * bi) / denom,
                (ai * br - ar * bi) / denom,
            ))
        }
        _ => Err(type_error(format!(
            "unsupported operand type(s) for {}: 'complex' and 'complex'",
            op.as_str()
        ))),
    }
}

/// `true` when `val` is the name-string fallback bound for a `type` alias
/// whose RHS couldn't be evaluated yet (a forward reference to a
/// later-defined class, or a bare type parameter). Used to decide whether
/// the alias still needs re-resolution / on-demand forcing.
fn alias_is_unresolved(name: &str, val: &Value) -> bool {
    matches!(val, Value::Str(s) if s.as_str() == name)
}

/// If `e` is a top-level `X | Y | …` union (a `|` chain of at least two
/// leaves), return the leaf expressions left-to-right; otherwise `None`.
/// Used to lower a sealed-union `type` alias to a tuple of its member
/// types in the VM (which has no first-class union value).
fn union_leaves(e: &Expr) -> Option<Vec<&Expr>> {
    fn walk<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
        if let Expr::BinOp(b) = e {
            if matches!(b.op, Operator::BitOr) {
                walk(&b.left, out);
                walk(&b.right, out);
                return;
            }
        }
        out.push(e);
    }
    let mut out = Vec::new();
    walk(e, &mut out);
    (out.len() >= 2).then_some(out)
}

fn binop_dunder(op: Operator) -> Option<&'static str> {
    Some(match op {
        Operator::Add => "__add__",
        Operator::Sub => "__sub__",
        Operator::Mult => "__mul__",
        Operator::MatMult => "__matmul__",
        Operator::Div => "__truediv__",
        Operator::FloorDiv => "__floordiv__",
        Operator::Mod => "__mod__",
        Operator::Pow => "__pow__",
        Operator::LShift => "__lshift__",
        Operator::RShift => "__rshift__",
        Operator::BitOr => "__or__",
        Operator::BitXor => "__xor__",
        Operator::BitAnd => "__and__",
    })
}

/// The reflected dunder dispatched to on the right operand when the left has none.
fn binop_reflected_dunder(op: Operator) -> Option<&'static str> {
    Some(match op {
        Operator::Add => "__radd__",
        Operator::Sub => "__rsub__",
        Operator::Mult => "__rmul__",
        Operator::MatMult => "__rmatmul__",
        Operator::Div => "__rtruediv__",
        Operator::FloorDiv => "__rfloordiv__",
        Operator::Mod => "__rmod__",
        Operator::Pow => "__rpow__",
        Operator::LShift => "__rlshift__",
        Operator::RShift => "__rrshift__",
        Operator::BitOr => "__ror__",
        Operator::BitXor => "__rxor__",
        Operator::BitAnd => "__rand__",
    })
}

/// Build a bound `NativeFn` that implements one of the four Result
/// combinators (`map`, `map_err`, `and_then`, `or_else`) over a captured
/// receiver. The four follow Rust's `Result` semantics:
///
/// * `Ok.map(f)` → `Ok(f(value))`; `Err.map(_)` → identity.
/// * `Ok.map_err(_)` → identity; `Err.map_err(g)` → `Err(g(error))`.
/// * `Ok.and_then(h)` → `h(value)` (which itself must return a `Result`);
///   `Err.and_then(_)` → identity.
/// * `Ok.or_else(_)` → identity; `Err.or_else(k)` → `k(error)`.
fn bind_result_combinator(receiver: Value, attr: &str) -> Value {
    let combinator = match attr {
        "map" => "map",
        "map_err" => "map_err",
        "and_then" => "and_then",
        "or_else" => "or_else",
        "unwrap" => "unwrap",
        "expect" => "expect",
        "unwrap_or" => "unwrap_or",
        "unwrap_or_else" => "unwrap_or_else",
        "ok" => "ok",
        "err" => "err",
        "is_ok" => "is_ok",
        "is_err" => "is_err",
        _ => unreachable!(),
    };
    let name: &'static str = match combinator {
        "map" => "Result.map",
        "map_err" => "Result.map_err",
        "and_then" => "Result.and_then",
        "or_else" => "Result.or_else",
        "unwrap" => "Result.unwrap",
        "expect" => "Result.expect",
        "unwrap_or" => "Result.unwrap_or",
        "unwrap_or_else" => "Result.unwrap_or_else",
        "ok" => "Result.ok",
        "err" => "Result.err",
        "is_ok" => "Result.is_ok",
        "is_err" => "Result.is_err",
        _ => unreachable!(),
    };
    let nf = NativeFn::new(name, move |interp, args| {
        // Zero-argument accessors first.
        match combinator {
            "unwrap" | "ok" | "err" | "is_ok" | "is_err" => {
                if !args.is_empty() {
                    return Err(type_error(format!(
                        "{}() takes no arguments ({} given)",
                        name,
                        args.len()
                    )));
                }
                return Ok(match (&receiver, combinator) {
                    (Value::ResultOk(v), "unwrap") => (**v).clone(),
                    (Value::ResultErr(e), "unwrap") => {
                        return Err(Unwind::Exception(crate::error::VmException::new(
                            "RuntimeError",
                            format!("called unwrap() on Err: {}", e.py_repr()),
                        )))
                    }
                    (Value::ResultOk(v), "ok") => (**v).clone(),
                    (Value::ResultErr(_), "ok") => Value::None,
                    (Value::ResultOk(_), "err") => Value::None,
                    (Value::ResultErr(e), "err") => (**e).clone(),
                    (Value::ResultOk(_), "is_ok") => Value::Bool(true),
                    (Value::ResultErr(_), "is_ok") => Value::Bool(false),
                    (Value::ResultOk(_), "is_err") => Value::Bool(false),
                    (Value::ResultErr(_), "is_err") => Value::Bool(true),
                    _ => unreachable!(),
                });
            }
            _ => {}
        }
        if args.len() != 1 {
            return Err(type_error(format!(
                "{}() takes exactly 1 argument ({} given)",
                name,
                args.len()
            )));
        }
        let f = args.into_iter().next().unwrap();
        match (&receiver, combinator) {
            // `expect(msg)` — unwrap with a caller-supplied panic message.
            (Value::ResultOk(v), "expect") => Ok((**v).clone()),
            (Value::ResultErr(e), "expect") => {
                Err(Unwind::Exception(crate::error::VmException::new(
                    "RuntimeError",
                    format!("{}: {}", f.py_str(), e.py_repr()),
                )))
            }
            // `unwrap_or(default)` — value or the default.
            (Value::ResultOk(v), "unwrap_or") => Ok((**v).clone()),
            (Value::ResultErr(_), "unwrap_or") => Ok(f),
            // `unwrap_or_else(f)` — value or `f(error)`.
            (Value::ResultOk(v), "unwrap_or_else") => Ok((**v).clone()),
            (Value::ResultErr(e), "unwrap_or_else") => {
                interp.call_value(f, vec![(**e).clone()], &[])
            }
            (Value::ResultOk(v), "map") => {
                let mapped = interp.call_value(f, vec![(**v).clone()], &[])?;
                Ok(Value::ResultOk(Box::new(mapped)))
            }
            (Value::ResultOk(_), "map_err") => Ok(receiver.clone()),
            (Value::ResultOk(v), "and_then") => {
                let next = interp.call_value(f, vec![(**v).clone()], &[])?;
                match next {
                    Value::ResultOk(_) | Value::ResultErr(_) => Ok(next),
                    other => Err(type_error(format!(
                        "and_then closure must return Ok(...) or Err(...); got {}",
                        other.type_name()
                    ))),
                }
            }
            (Value::ResultOk(_), "or_else") => Ok(receiver.clone()),
            (Value::ResultErr(_), "map") => Ok(receiver.clone()),
            (Value::ResultErr(e), "map_err") => {
                let mapped = interp.call_value(f, vec![(**e).clone()], &[])?;
                Ok(Value::ResultErr(Box::new(mapped)))
            }
            (Value::ResultErr(_), "and_then") => Ok(receiver.clone()),
            (Value::ResultErr(e), "or_else") => {
                let next = interp.call_value(f, vec![(**e).clone()], &[])?;
                match next {
                    Value::ResultOk(_) | Value::ResultErr(_) => Ok(next),
                    other => Err(type_error(format!(
                        "or_else closure must return Ok(...) or Err(...); got {}",
                        other.type_name()
                    ))),
                }
            }
            _ => unreachable!(),
        }
    });
    Value::Native(Rc::new(nf))
}

/// The `pub` names a module file (or a sub-package's `__init__.ty`) exports,
/// read via the preprocessor. Returns an empty vec for a file that has no
/// `pub` declarations (e.g. a sub-package whose `__init__.ty` is `pub *`).
fn read_pub_names(path: &std::path::Path) -> Vec<String> {
    use tyc_syntax::preprocess;
    let file = if path.is_dir() {
        path.join("__init__.ty")
    } else {
        path.to_path_buf()
    };
    let Ok(source) = std::fs::read_to_string(&file) else {
        return Vec::new();
    };
    preprocess::preprocess(&source).pub_names
}

/// The `args` tuple for an exception reconstructed from a `VmException` that
/// carries only a message string: a 1-tuple of the message, or empty.
/// Trailing identifier of a class base expression (`Exception` → `Exception`,
/// `app.errors.AppError` → `AppError`, `MyBase[int]` → `MyBase`). Returns
/// `None` for forms that can't name a class (calls, etc.).
fn base_trailing_name(base: &Expr) -> Option<&str> {
    match base {
        Expr::Name(n) => Some(n.id.as_str()),
        Expr::Attribute(a) => Some(a.attr.as_str()),
        Expr::Subscript(s) => base_trailing_name(&s.value),
        _ => None,
    }
}

/// Whether a base class *name* makes a subclass an exception — the same
/// name-based heuristic the desugar pass uses (`*Error` / `*Exception` /
/// `*Warning` suffixes, covering builtins like `ValueError`/`KeyError`/
/// `Warning` and user hierarchies like `AppError`), plus the handful of
/// builtin exception bases that don't follow the suffix convention.
pub(crate) fn name_is_exception_base(name: &str) -> bool {
    name.ends_with("Error")
        || name.ends_with("Exception")
        || name.ends_with("Warning")
        || matches!(
            name,
            "BaseException"
                | "KeyboardInterrupt"
                | "SystemExit"
                | "GeneratorExit"
                | "StopIteration"
                | "StopAsyncIteration"
        )
}

/// Whether a user exception class derives — directly or through its user
/// base chain — from a builtin exception named `target` (or a builtin
/// subclass of it). Reads the `__typhon_exc_bases__` record stamped on each
/// class by `build_class`, since builtin exception bases have no
/// `Value::Class` to walk.
/// Whether a raised exception is a builtin `target` or a subclass of it,
/// a user subclass included.
fn exc_is_a(e: &VmException, target: &str) -> bool {
    e.kind == target
        || builtin_exc_is_a(&e.kind, target)
        || matches!(&e.value, Some(Value::Instance(inst))
            if class_has_builtin_exc_base(&inst.class, target))
}

pub(crate) fn class_has_builtin_exc_base(class: &Rc<Class>, target: &str) -> bool {
    if let Some(Value::Tuple(names)) = class.class_attrs.borrow().get("__typhon_exc_bases__") {
        for nm in names.iter() {
            if let Value::Str(s) = nm {
                if s.as_str() == target || builtin_exc_is_a(s, target) {
                    return true;
                }
            }
        }
    }
    class
        .bases
        .iter()
        .any(|b| class_has_builtin_exc_base(b, target))
}

/// Elements of a set-algebra operand as a `HashSet<HashKey>`, for `set`s and
/// the set-like dict views (`dict.keys()` / `dict.items()`). Returns
/// `Ok(None)` for anything that isn't set-like (so the binop falls through to
/// the normal dunder / mismatch path), and propagates an unwind if a view
/// element isn't hashable. `dict.values()` is intentionally not set-like.
fn as_set_operand(v: &Value) -> Result<Option<crate::pyset::PySet>, Unwind> {
    use crate::value::DictViewKind;
    match v {
        Value::Set(s) => Ok(Some(s.borrow().clone())),
        // A view joins set algebra as `set(view)`: its items added in order.
        Value::DictView {
            kind: kind @ (DictViewKind::Keys | DictViewKind::Items),
            dict,
        } => {
            let mut out = crate::pyset::PySet::new();
            for item in crate::value::view_items(*kind, dict) {
                out.insert(item.to_hash_key()?);
            }
            Ok(Some(out))
        }
        _ => Ok(None),
    }
}

/// Whether CPython's AST optimiser folds `e` into a constant — what decides
/// that a set literal is built from a constant `frozenset`.
fn is_constant_expr(e: &Expr) -> bool {
    match e {
        Expr::NumberLiteral(_)
        | Expr::StringLiteral(_)
        | Expr::BytesLiteral(_)
        | Expr::BooleanLiteral(_)
        | Expr::NoneLiteral(_)
        | Expr::EllipsisLiteral(_) => true,
        Expr::UnaryOp(u) => {
            matches!(
                u.op,
                ast::UnaryOp::USub | ast::UnaryOp::UAdd | ast::UnaryOp::Invert
            ) && matches!(u.operand.as_ref(), Expr::NumberLiteral(_))
        }
        Expr::Tuple(t) => t.elts.iter().all(is_constant_expr),
        _ => false,
    }
}

/// The exception *value* an `except … as e` handler binds: the object the
/// raise carried, or a `Value::Exception` summary synthesised from a
/// VM-raised error that carries none.
fn exception_binding_value(exc: &VmException) -> Value {
    match &exc.value {
        Some(v @ (Value::Instance(_) | Value::Exception { .. })) => v.clone(),
        _ => Value::Exception {
            kind: Rc::new(exc.kind.clone()),
            message: Rc::new(exc.message.clone()),
            args: Rc::new(exc_fallback_args(&exc.message)),
            chain: None,
        },
    }
}

/// PEP 3134 implicit chaining: an exception that escapes an `except` handler
/// — or a `finally` that runs while another exception is propagating —
/// records the exception it interrupted as its `__context__`. CPython does
/// this at raise time; doing it as the exception leaves the handler covers
/// both an explicit `raise` and an error the handler body ran into.
fn chain_context(result: Result<(), Unwind>, interrupted: &VmException) -> Result<(), Unwind> {
    match result {
        Err(Unwind::Exception(mut exc)) => {
            let value = exc
                .value
                .take()
                .unwrap_or_else(|| exception_binding_value(&exc));
            exc.value = Some(crate::value::with_exception_context(
                value,
                exception_binding_value(interrupted),
            ));
            Err(Unwind::Exception(exc))
        }
        other => other,
    }
}

fn exc_fallback_args(message: &str) -> Vec<Value> {
    if message.is_empty() {
        Vec::new()
    } else {
        vec![Value::Str(Rc::new(message.to_owned()))]
    }
}

/// Render a type expression as annotation source text.
pub(crate) fn format_cast_type(tp: &Expr) -> String {
    match tp {
        Expr::NoneLiteral(_) => "None".to_owned(),
        Expr::Name(n) => n.id.as_str().to_owned(),
        // A quoted (forward-reference) annotation is its own text.
        Expr::StringLiteral(sl) => sl.value.to_str().to_owned(),
        Expr::Attribute(a) => format!("{}.{}", format_cast_type(&a.value), a.attr.as_str()),
        Expr::EllipsisLiteral(_) => "...".to_owned(),
        Expr::BinOp(b) if matches!(b.op, Operator::BitOr) => {
            format!(
                "{} | {}",
                format_cast_type(&b.left),
                format_cast_type(&b.right)
            )
        }
        Expr::Subscript(s) => {
            let inner = match s.slice.as_ref() {
                Expr::Tuple(t) => t
                    .elts
                    .iter()
                    .map(format_cast_type)
                    .collect::<Vec<_>>()
                    .join(", "),
                other => format_cast_type(other),
            };
            format!("{}[{}]", format_cast_type(&s.value), inner)
        }
        _ => "<type>".to_owned(),
    }
}

/// [`Interpreter::enum_members`] for the builtins agent — a `Flag` class's
/// canonical members only, as `len()` counts them.
pub(crate) fn enum_members_pub(class: &Rc<Class>) -> Option<Vec<Value>> {
    if crate::value::is_flag_class(class) {
        return Interpreter::enum_members(class)
            .map(|_| Interpreter::flag_canonical_members(class));
    }
    Interpreter::enum_members(class)
}

/// The non-optional core of an annotation's source text: `Address?`,
/// `Address | None`, `Optional[Address]` and `None | Address` all name
/// `Address`.
fn strip_optional_annotation(annotation: &str) -> &str {
    let ann = annotation.trim();
    if let Some(rest) = ann
        .strip_prefix("Optional[")
        .and_then(|r| r.strip_suffix(']'))
    {
        return rest.trim();
    }
    if let Some(rest) = ann.strip_suffix('?') {
        return rest.trim();
    }
    if let Some(rest) = ann.strip_suffix("| None") {
        return rest.trim();
    }
    if let Some(rest) = ann.strip_prefix("None |") {
        return rest.trim();
    }
    ann
}

/// `len(range(start, stop, step))`.
fn range_len(start: i64, stop: i64, step: i64) -> usize {
    if step > 0 {
        ((stop - start).max(0) as usize).div_ceil(step as usize)
    } else if step < 0 {
        ((start - stop).max(0) as usize).div_ceil((-step) as usize)
    } else {
        0
    }
}

pub fn builtin_exc_is_a(kind: &str, target: &str) -> bool {
    if target == "BaseException" {
        return true;
    }
    if target == "Exception" {
        // Everything except `BaseException` itself and its base-only
        // siblings — `except Exception` must NOT catch these, matching
        // CPython (where they derive from BaseException, not Exception).
        return !matches!(
            kind,
            "BaseException"
                | "KeyboardInterrupt"
                | "SystemExit"
                | "GeneratorExit"
                // `asyncio.CancelledError` derives from `BaseException` since
                // Python 3.8, so `except Exception` does not swallow a
                // cancellation.
                | "CancelledError"
                // PEP 654: `BaseExceptionGroup` derives from `BaseException`
                // only — `except Exception` must not catch it. Its
                // `ExceptionGroup` sibling *does* derive from `Exception` and
                // is deliberately absent from this list.
                | "BaseExceptionGroup"
        );
    }
    let mut cur = kind;
    while let Some(p) = builtin_exc_parent(cur) {
        if p == target {
            return true;
        }
        cur = p;
    }
    false
}

/// Direct parent of a builtin exception in the standard hierarchy below
/// `Exception` (the subset covering the intermediate bases programs
/// actually catch); `None` for a type whose parent is `Exception` or
/// `BaseException` itself.
fn builtin_exc_parent(name: &str) -> Option<&'static str> {
    {
        Some(match name {
            "ExceptionGroup" => "BaseExceptionGroup",
            "ZeroDivisionError" | "OverflowError" | "FloatingPointError" => "ArithmeticError",
            "IndexError" | "KeyError" => "LookupError",
            "ModuleNotFoundError" => "ImportError",
            "RecursionError" | "NotImplementedError" => "RuntimeError",
            "UnboundLocalError" => "NameError",
            // `dataclasses.FrozenInstanceError` derives from AttributeError.
            "FrozenInstanceError" => "AttributeError",
            "UnicodeError" | "JSONDecodeError" => "ValueError",
            "UnicodeDecodeError" | "UnicodeEncodeError" | "UnicodeTranslateError" => "UnicodeError",
            "FileNotFoundError" | "FileExistsError" | "PermissionError" | "IsADirectoryError"
            | "NotADirectoryError" | "InterruptedError" | "TimeoutError" | "BlockingIOError"
            | "ChildProcessError" | "ProcessLookupError" | "ConnectionError" => "OSError",
            "BrokenPipeError"
            | "ConnectionResetError"
            | "ConnectionRefusedError"
            | "ConnectionAbortedError" => "ConnectionError",
            "DeprecationWarning"
            | "UserWarning"
            | "RuntimeWarning"
            | "FutureWarning"
            | "PendingDeprecationWarning"
            | "SyntaxWarning"
            | "ImportWarning"
            | "ResourceWarning"
            | "EncodingWarning"
            | "UnicodeWarning"
            | "BytesWarning" => "Warning",
            "IndentationError" => "SyntaxError",
            "TabError" => "IndentationError",
            _ => return None,
        })
    }
}

/// The `__mro__` names of a builtin exception type, ending in
/// `BaseException` (the caller appends `object`): `KeyError` gives
/// `KeyError, LookupError, Exception, BaseException`. `None` when `name` is
/// not a builtin exception.
/// One entry of a class's full `__mro__`: a user class, or a builtin type
/// or exception the VM models as a native constructor rather than a
/// `Class`.
#[derive(Clone)]
enum MroNode {
    User(Rc<Class>),
    Builtin(String),
}

impl PartialEq for MroNode {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (MroNode::User(a), MroNode::User(b)) => Rc::ptr_eq(a, b),
            (MroNode::Builtin(a), MroNode::Builtin(b)) => a == b,
            _ => false,
        }
    }
}

/// A class's direct bases in header order, builtin types and exceptions
/// included — read from the `__typhon_header_bases__` record when the
/// header named one, else just its user bases.
fn header_mro_bases(class: &Rc<Class>) -> Vec<MroNode> {
    if let Some(Value::Tuple(t)) = class.class_attrs.borrow().get("__typhon_header_bases__") {
        return t
            .iter()
            .filter_map(|v| match v {
                Value::Class(c) if !crate::value::is_builtin_object(c) => {
                    Some(MroNode::User(c.clone()))
                }
                Value::Str(n) => Some(MroNode::Builtin(n.to_string())),
                _ => None,
            })
            .collect();
    }
    class
        .bases
        .iter()
        .filter(|c| !crate::value::is_builtin_object(c))
        .map(|c| MroNode::User(c.clone()))
        .collect()
}

/// The C3 linearisation of `class` over user classes, builtin types and
/// builtin exception chains, without the implicit `object`. `None` when the bases admit no
/// consistent order.
fn c3_linearise(class: &Rc<Class>) -> Option<Vec<MroNode>> {
    let heads = header_mro_bases(class);
    let mut seqs: Vec<Vec<MroNode>> = Vec::new();
    for head in &heads {
        seqs.push(match head {
            MroNode::User(c) => c3_linearise(c)?,
            MroNode::Builtin(n) => builtin_exc_mro(n)
                .unwrap_or_else(|| vec![n.as_str()])
                .into_iter()
                .map(|l| MroNode::Builtin(l.to_owned()))
                .collect(),
        });
    }
    seqs.push(heads);
    let mut out = vec![MroNode::User(class.clone())];
    loop {
        seqs.retain(|s| !s.is_empty());
        if seqs.is_empty() {
            return Some(out);
        }
        let next = seqs
            .iter()
            .map(|s| &s[0])
            .find(|cand| !seqs.iter().any(|s| s[1..].contains(cand)))?
            .clone();
        for s in seqs.iter_mut() {
            if s[0] == next {
                s.remove(0);
            }
        }
        out.push(next);
    }
}

pub(crate) fn builtin_exc_mro(name: &str) -> Option<Vec<&str>> {
    let base_only = matches!(
        name,
        "KeyboardInterrupt"
            | "SystemExit"
            | "GeneratorExit"
            | "BaseExceptionGroup"
            | "CancelledError"
    );
    let is_exception = base_only
        || matches!(
            name,
            "BaseException"
                | "Exception"
                | "StopIteration"
                | "StopAsyncIteration"
                | "ExceptionGroup"
        )
        || name.ends_with("Error")
        || name.ends_with("Warning");
    if !is_exception {
        return None;
    }
    // `IOError` / `EnvironmentError` are aliases of `OSError`.
    let name = match name {
        "IOError" | "EnvironmentError" => "OSError",
        other => other,
    };
    let mut out = vec![name];
    let mut cur = name;
    while let Some(p) = builtin_exc_parent(cur) {
        out.push(p);
        cur = p;
    }
    match cur {
        "BaseException" => {}
        // `class ExceptionGroup(BaseExceptionGroup, Exception)`.
        "BaseExceptionGroup" if name == "ExceptionGroup" => {
            out.extend(["Exception", "BaseException"])
        }
        "BaseExceptionGroup" | "KeyboardInterrupt" | "SystemExit" | "GeneratorExit"
        | "CancelledError" => out.push("BaseException"),
        "Exception" => out.push("BaseException"),
        _ => out.extend(["Exception", "BaseException"]),
    }
    Some(out)
}

/// Collect the names of walrus (`:=`) assignment targets appearing anywhere
/// in `e`. Used so a walrus inside a comprehension leaks its target into the
/// enclosing scope (Python semantics).
fn collect_walrus_names(e: &Expr, out: &mut Vec<String>) {
    match e {
        Expr::Named(n) => {
            if let Expr::Name(name) = n.target.as_ref() {
                out.push(name.id.as_str().to_owned());
            }
            collect_walrus_names(&n.value, out);
        }
        // `{k: (v := ...)}` — a dict literal can carry a walrus in its
        // keys/values (review: gemini).
        Expr::Dict(d) => {
            for item in &d.items {
                if let Some(k) = &item.key {
                    collect_walrus_names(k, out);
                }
                collect_walrus_names(&item.value, out);
            }
        }
        // `f"{(x := ...)}"` — walrus inside an f-string interpolation.
        Expr::FString(fs) => {
            for elem in fs.value.elements() {
                if let ast::InterpolatedStringElement::Interpolation(interp) = elem {
                    collect_walrus_names(&interp.expression, out);
                }
            }
        }
        Expr::BoolOp(b) => {
            for v in &b.values {
                collect_walrus_names(v, out);
            }
        }
        Expr::BinOp(b) => {
            collect_walrus_names(&b.left, out);
            collect_walrus_names(&b.right, out);
        }
        Expr::UnaryOp(u) => collect_walrus_names(&u.operand, out),
        Expr::Compare(c) => {
            collect_walrus_names(&c.left, out);
            for c2 in c.comparators.iter() {
                collect_walrus_names(c2, out);
            }
        }
        Expr::Call(c) => {
            collect_walrus_names(&c.func, out);
            for a in c.arguments.args.iter() {
                collect_walrus_names(a, out);
            }
            for kw in c.arguments.keywords.iter() {
                collect_walrus_names(&kw.value, out);
            }
        }
        Expr::If(t) => {
            collect_walrus_names(&t.test, out);
            collect_walrus_names(&t.body, out);
            collect_walrus_names(&t.orelse, out);
        }
        Expr::Subscript(s) => {
            collect_walrus_names(&s.value, out);
            collect_walrus_names(&s.slice, out);
        }
        Expr::Attribute(a) => collect_walrus_names(&a.value, out),
        Expr::Starred(s) => collect_walrus_names(&s.value, out),
        Expr::Tuple(t) => {
            for x in &t.elts {
                collect_walrus_names(x, out);
            }
        }
        Expr::List(l) => {
            for x in &l.elts {
                collect_walrus_names(x, out);
            }
        }
        Expr::Set(s) => {
            for x in &s.elts {
                collect_walrus_names(x, out);
            }
        }
        _ => {}
    }
}

/// Walrus target names from a comprehension's element expression(s) plus the
/// `if` filters on every generator (the bound-iterable expressions are
/// evaluated in the enclosing scope already, so their walruses leak anyway).
fn comprehension_walrus_names(parts: &[&Expr], generators: &[ast::Comprehension]) -> Vec<String> {
    let mut out = Vec::new();
    for p in parts {
        collect_walrus_names(p, &mut out);
    }
    for g in generators {
        for cond in &g.ifs {
            collect_walrus_names(cond, &mut out);
        }
    }
    out
}

fn class_is_subclass(c: &Rc<Class>, target: &Rc<Class>) -> bool {
    if Rc::ptr_eq(c, target) {
        return true;
    }
    c.bases.iter().any(|b| class_is_subclass(b, target))
}

/// Re-format Rust's `{:e}` exponent notation to match CPython's output:
/// - Exponent always has an explicit sign (`+` or `-`)
/// - Exponent is zero-padded to at least 2 digits
/// - If `upper` is true, convert `e` → `E`
///
/// Example: `"3.141590e0"` → `"3.141590e+00"`.
/// (FINDINGS: Rust's `{:.6e}` gives `e0`, CPython gives `e+00`.)
fn normalise_exp_notation(s: String, upper: bool) -> String {
    // Find the `e` marker (Rust always uses lowercase in `{:e}`).
    let e_pos = match s.find('e') {
        Some(p) => p,
        None => return s,
    };
    let mantissa = &s[..e_pos];
    let exp_str = &s[e_pos + 1..]; // may be `0`, `-4`, `+4`, `100`, ...
    let (sign, digits) = if let Some(rest) = exp_str.strip_prefix('-') {
        ("-", rest)
    } else if let Some(rest) = exp_str.strip_prefix('+') {
        ("+", rest)
    } else {
        ("+", exp_str)
    };
    // Zero-pad to at least 2 digits.
    let padded = if digits.len() < 2 {
        format!("{:0>2}", digits)
    } else {
        digits.to_owned()
    };
    let e_char = if upper { 'E' } else { 'e' };
    format!("{mantissa}{e_char}{sign}{padded}")
}

/// The alternate form (`#`) on a float always leaves a decimal point, even
/// where the precision asked for no digits after it (`f"{3:#.0e}"` →
/// `3.e+00`).
fn ensure_decimal_point(s: &str) -> String {
    let head = s.find(['e', 'E']).unwrap_or(s.len());
    if s[..head].contains('.') {
        s.to_owned()
    } else {
        format!("{}.{}", &s[..head], &s[head..])
    }
}

/// CPython-compatible `g`/`G` float formatting, in `sig` significant digits.
///
/// Rules (PEP 3101 / C printf `%g`):
/// 1. Use scientific notation when the exponent is < −4 or ≥ precision.
/// 2. Trailing zeros after the decimal point are removed.
/// 3. The decimal point is removed if there are no remaining digits after it.
/// 4. Exponent sign and 2-digit pad follow the same rules as `e`.
///
/// `dot_0` selects the *no-type* variant (`f"{x:.3}"`): its exponent
/// threshold is one lower than `g`'s, and an integral result keeps a `.0`.
/// `alt` is the alternate form, which holds on to the trailing zeros rule 2
/// would strip and always leaves a decimal point.
fn format_g(abs: f64, sig: usize, upper: bool, dot_0: bool, alt: bool) -> String {
    // Format in scientific notation to determine the exponent.
    let sci = crate::limits::scientific(abs, sig.saturating_sub(1));
    // Parse out the exponent.
    let exp: i32 = if let Some(pos) = sci.find('e') {
        sci[pos + 1..].parse().unwrap_or(0)
    } else {
        0
    };
    let threshold = if dot_0 { sig as i32 - 1 } else { sig as i32 };
    let mut result = if exp < -4 || exp >= threshold {
        // Scientific notation path.
        let raw = normalise_exp_notation(sci, upper);
        // Strip trailing zeros from mantissa part before `e`.
        let e_pos = raw.find(if upper { 'E' } else { 'e' }).unwrap_or(raw.len());
        let mantissa = if alt {
            ensure_decimal_point(&raw[..e_pos])
        } else {
            raw[..e_pos]
                .trim_end_matches('0')
                .trim_end_matches('.')
                .to_owned()
        };
        format!("{}{}", mantissa, &raw[e_pos..])
    } else {
        // Fixed notation: format with enough decimal places, then strip zeros.
        let decimal_places = (sig as i32 - 1 - exp).max(0) as usize;
        let fixed = crate::limits::fixed(abs, decimal_places);
        if alt {
            ensure_decimal_point(&fixed)
        } else if fixed.contains('.') {
            // Strip trailing zeros after decimal point.
            fixed.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            fixed
        }
    };
    if dot_0 && !result.contains(['.', 'e', 'E']) {
        result.push_str(".0");
    }
    result
}

/// A width or precision in a format spec. CPython parses it into a
/// `Py_ssize_t` and refuses one that overflows.
fn spec_number(raw: &[char], i: &mut usize) -> Result<usize, Unwind> {
    let mut n = 0usize;
    while let Some(k) = raw.get(*i).and_then(|c| c.to_digit(10)) {
        n = n
            .checked_mul(10)
            .and_then(|n| n.checked_add(k as usize))
            .filter(|n| *n <= isize::MAX as usize)
            .ok_or_else(|| {
                Unwind::Exception(VmException::new(
                    "ValueError",
                    "Too many decimal digits in format string",
                ))
            })?;
        *i += 1;
    }
    Ok(n)
}

fn format_with_spec(value: &Value, default: &str, spec: &str) -> Result<String, Unwind> {
    if spec.is_empty() {
        return Ok(default.to_owned());
    }
    // These types inherit `object.__format__`, which takes only the empty
    // spec (`f"{None:>6}"` is a `TypeError` in CPython).
    if matches!(
        value,
        Value::None
            | Value::List(_)
            | Value::Tuple(_)
            | Value::Dict(_)
            | Value::Set(_)
            | Value::Bytes(_)
            | Value::Range { .. }
            | Value::DictView { .. }
    ) {
        return Err(type_error(format!(
            "unsupported format string passed to {}.__format__",
            value.type_name()
        )));
    }
    // A complex formats its two components with the spec and joins them —
    // `format(1+2j, ".1f")` is `1.0+2.0j`, with no parentheses. The
    // imaginary part always carries a sign.
    if let Value::Complex(re, im) = value {
        let real = format_with_spec(&Value::Float(*re), &crate::value::float_str(*re), spec)?;
        let imag = format_with_spec(&Value::Float(*im), &crate::value::float_str(*im), spec)?;
        let joiner = if imag.starts_with('-') || imag.starts_with('+') {
            ""
        } else {
            "+"
        };
        return Ok(format!("{real}{joiner}{imag}j"));
    }
    // Implements a useful subset of Python's PEP 3101 format mini-language:
    //   [[fill]align][sign][#][0][width][,][.precision][type]
    // Notable for FINDINGS #20: zero-pad (`0`) and alternate-form (`#`,
    // adds `0x`/`0o`/`0b` for hex/oct/bin) are now handled. Anything not
    // recognised falls through to the default string repr.
    let raw: Vec<char> = spec.chars().collect();
    let mut i = 0usize;
    let mut fill: char = ' ';
    let mut align: Option<char> = None;
    let mut sign: Option<char> = None;
    let mut alternate = false;
    let mut zero_pad = false;
    let mut width: Option<usize> = None;
    let mut precision: Option<usize> = None;
    let mut typ: Option<char> = None;
    let mut comma = false;
    let mut underscore = false;

    // Optional `[fill]align` — fill is any char *immediately followed by*
    // an alignment specifier; otherwise the first char is treated as the
    // alignment itself.
    if raw.len() >= 2 && matches!(raw[1], '<' | '>' | '^' | '=') {
        fill = raw[0];
        align = Some(raw[1]);
        i = 2;
    } else if let Some(&c) = raw.first() {
        if matches!(c, '<' | '>' | '^' | '=') {
            align = Some(c);
            i = 1;
        }
    }

    while i < raw.len() {
        let c = raw[i];
        match c {
            '+' | '-' | ' ' if sign.is_none() => {
                sign = Some(c);
                i += 1;
            }
            '#' => {
                alternate = true;
                i += 1;
            }
            '0' if width.is_none() => {
                zero_pad = true;
                i += 1;
            }
            d if d.is_ascii_digit() => {
                width = Some(spec_number(&raw, &mut i)?);
            }
            ',' => {
                comma = true;
                i += 1;
            }
            '_' => {
                underscore = true;
                i += 1;
            }
            '.' => {
                i += 1;
                precision = Some(spec_number(&raw, &mut i)?);
            }
            _ => {
                typ = Some(c);
                i += 1;
            }
        }
    }

    if comma && underscore {
        return Err(value_error("Cannot specify both ',' and '_'."));
    }
    if let (Value::Int(n), None | Some('d' | 'n')) = (value, typ) {
        crate::limits::check_int_to_str(n)?;
    }
    // A width the result cannot be padded to is CPython's `MemoryError`,
    // and a float precision beyond a C `int` its "precision too big".
    if let Some(w) = width {
        crate::limits::ensure_alloc_items(w, fill.len_utf8())?;
    }
    if let (Some(p), Value::FloatData(_) | Value::Int(_) | Value::Bool(_)) = (precision, value) {
        if !matches!(typ, Some('d' | 'n' | 'x' | 'X' | 'o' | 'b' | 'c' | 's')) {
            crate::limits::check_float_precision(p)?;
        }
    }
    // The conversion type implies a *numeric* default alignment (right);
    // zero-pad implies fill='0' and align='=' (sign before pad). Strings
    // default to left-aligned. We approximate by tracking `is_numeric`.
    let is_numeric = matches!(value, Value::Int(_) | Value::FloatData(_) | Value::Bool(_));
    if zero_pad && align.is_none() {
        align = Some('=');
        fill = '0';
    }

    let buf: String;
    let mut prefix = String::new();
    let mut explicit_sign = String::new();

    // Percentage type `%` (M3): multiply by 100, format with the given
    // precision (default 6), append `%`. Works for any numeric value
    // (e.g. `f"{1:.2%}"` → `100.00%`).
    if typ == Some('%') && is_numeric {
        let x = value.to_float()?;
        let scaled = x * 100.0;
        let p = precision.unwrap_or(6);
        let (abs, neg) = (scaled.abs(), scaled.is_sign_negative());
        let body = if abs.is_nan() {
            "nan%".to_owned()
        } else if abs.is_infinite() {
            "inf%".to_owned()
        } else {
            let digits = crate::limits::fixed(abs, p);
            let digits = if alternate {
                ensure_decimal_point(&digits)
            } else {
                digits
            };
            format!("{digits}%")
        };
        if neg {
            explicit_sign.push('-');
        } else if let Some('+') = sign {
            explicit_sign.push('+');
        } else if let Some(' ') = sign {
            explicit_sign.push(' ');
        }
        if let Some(w) = width {
            let total_len = explicit_sign.chars().count() + body.chars().count();
            if total_len < w {
                let pad = w - total_len;
                let eff_align = align.unwrap_or('>');
                let p_str: String = std::iter::repeat_n(fill, pad).collect();
                return Ok(match eff_align {
                    '<' => format!("{explicit_sign}{body}{p_str}"),
                    '^' => {
                        let lo = pad / 2;
                        let hi = pad - lo;
                        let lo_s: String = std::iter::repeat_n(fill, lo).collect();
                        let hi_s: String = std::iter::repeat_n(fill, hi).collect();
                        format!("{lo_s}{explicit_sign}{body}{hi_s}")
                    }
                    '=' => format!("{explicit_sign}{p_str}{body}"),
                    _ => format!("{p_str}{explicit_sign}{body}"),
                });
            }
        }
        return Ok(format!("{explicit_sign}{body}"));
    }

    // Float-presentation types (`e`/`E`/`f`/`F`/`g`/`G`) coerce an int or
    // bool operand to float, matching CPython (`f"{42:.2f}"` → "42.00").
    let coerced;
    let value: &Value = if matches!(typ, Some('e' | 'E' | 'f' | 'F' | 'g' | 'G'))
        && matches!(value, Value::Int(_) | Value::Bool(_))
    {
        coerced = Value::Float(value.to_float()?);
        &coerced
    } else {
        value
    };

    match value {
        Value::FloatData(crate::value::VmFloat { value: x, .. }) => {
            let p = precision.unwrap_or(6);
            let (abs, neg) = (x.abs(), *x < 0.0 || x.is_sign_negative());
            // CPython formats NaN and inf with lowercase letters regardless of
            // type specifier (even `E` gives `nan`/`inf`). Rust emits `NaN`
            // which differs. Handle them specially before the general branch.
            let raw: String = if x.is_nan() {
                "nan".to_owned()
            } else if x.is_infinite() {
                "inf".to_owned()
            } else {
                match typ {
                    Some('e') | Some('E') => {
                        // Rust's {:e} produces e.g. `3.141590e0`; CPython requires
                        // at least 2 exponent digits with an explicit sign: `3.141590e+00`.
                        let upper = typ == Some('E');
                        let body = normalise_exp_notation(crate::limits::scientific(abs, p), upper);
                        if alternate {
                            ensure_decimal_point(&body)
                        } else {
                            body
                        }
                    }
                    Some('g') | Some('G') => {
                        // Python's `g` uses precision as significant digits.
                        // After computing the exponential form we apply CPython's
                        // `g` rules: strip trailing zeros in the mantissa, then
                        // decide whether to render as fixed or scientific notation.
                        let sig = if p == 0 { 1 } else { p };
                        let upper = matches!(typ, Some('G'));
                        format_g(abs, sig, upper, false, alternate)
                    }
                    // No presentation type: without a precision this is
                    // `repr(x)` (`f"{1.5:10}"` → `1.5`, not `1.500000`); with
                    // one it is `g`-style significant digits that always keep
                    // at least one digit after the point (`f"{3.0:.3}"` → `3.0`)
                    // and switch to an exponent one decade sooner than `g`
                    // does (`f"{100.0:.3}"` → `1e+02`, where `.3g` is `100`).
                    None if precision.is_none() => Value::Float(abs).py_repr(),
                    None => {
                        let sig = if p == 0 { 1 } else { p };
                        format_g(abs, sig, false, true, alternate)
                    }
                    _ if alternate => ensure_decimal_point(&crate::limits::fixed(abs, p)),
                    _ => crate::limits::fixed(abs, p),
                }
            };
            buf = if comma || underscore {
                let sep = if comma { ',' } else { '_' };
                insert_float_thousands(&raw, sep)
            } else {
                raw
            };
            if neg && !x.is_nan() {
                explicit_sign.push('-');
            } else if let Some('+') = sign {
                explicit_sign.push('+');
            } else if let Some(' ') = sign {
                explicit_sign.push(' ');
            }
        }
        Value::Int(i_val) => {
            let abs = i_val.abs();
            let neg = i_val.is_negative();
            match typ {
                Some('x') => {
                    buf = grouped_radix(&abs.to_str_radix(16), underscore);
                    if alternate {
                        prefix.push_str("0x");
                    }
                }
                Some('X') => {
                    buf = grouped_radix(&abs.to_str_radix(16).to_uppercase(), underscore);
                    if alternate {
                        prefix.push_str("0X");
                    }
                }
                Some('b') => {
                    buf = grouped_radix(&abs.to_str_radix(2), underscore);
                    if alternate {
                        prefix.push_str("0b");
                    }
                }
                Some('o') => {
                    buf = grouped_radix(&abs.to_str_radix(8), underscore);
                    if alternate {
                        prefix.push_str("0o");
                    }
                }
                Some('c') => {
                    // `{n:c}` → the Unicode character at codepoint n.
                    let cp = i_val
                        .to_u32()
                        .and_then(char::from_u32)
                        .ok_or_else(|| value_error("%c arg not in range(0x110000)"))?;
                    buf = cp.to_string();
                }
                _ => {
                    buf = if comma {
                        format_bigint_with_separator(&abs, ',')
                    } else if underscore {
                        format_bigint_with_separator(&abs, '_')
                    } else {
                        abs.to_str_radix(10)
                    };
                }
            }
            if neg {
                explicit_sign.push('-');
            } else if let Some('+') = sign {
                explicit_sign.push('+');
            } else if let Some(' ') = sign {
                explicit_sign.push(' ');
            }
        }
        Value::Bool(b) => {
            buf = (*b as i64).to_string();
        }
        _ => {
            // A precision on a string is a maximum length (`f"{'hello':.3}"`
            // → `hel`).
            buf = match (value, precision) {
                (Value::Str(_), Some(p)) => default.chars().take(p).collect(),
                _ => default.to_owned(),
            };
        }
    }

    // Apply width: combine sign + prefix + body, then pad.
    if let Some(w) = width {
        let total_len =
            explicit_sign.chars().count() + prefix.chars().count() + buf.chars().count();
        if total_len < w {
            let pad = w - total_len;
            // Default alignment: numeric → right, string → left.
            let eff_align = align.unwrap_or(if is_numeric { '>' } else { '<' });
            match eff_align {
                '<' => {
                    let core = format!("{explicit_sign}{prefix}{buf}");
                    let p: String = std::iter::repeat_n(fill, pad).collect();
                    return Ok(format!("{core}{p}"));
                }
                '^' => {
                    let lo = pad / 2;
                    let hi = pad - lo;
                    let lo_s: String = std::iter::repeat_n(fill, lo).collect();
                    let hi_s: String = std::iter::repeat_n(fill, hi).collect();
                    return Ok(format!("{lo_s}{explicit_sign}{prefix}{buf}{hi_s}"));
                }
                '=' => {
                    // Pad between sign/prefix and the digits — used by
                    // zero-pad on numbers.
                    let p: String = std::iter::repeat_n(fill, pad).collect();
                    return Ok(format!("{explicit_sign}{prefix}{p}{buf}"));
                }
                _ => {
                    // '>' (default for numbers)
                    let p: String = std::iter::repeat_n(fill, pad).collect();
                    return Ok(format!("{p}{explicit_sign}{prefix}{buf}"));
                }
            }
        }
    }
    Ok(format!("{explicit_sign}{prefix}{buf}"))
}

/// Public wrapper so `builtins.rs` can call the format-spec engine for
/// `str.format()` without needing to re-implement or duplicate the logic.
pub fn format_with_spec_pub(
    value: &crate::value::Value,
    default: &str,
    spec: &str,
) -> Result<String, crate::error::Unwind> {
    format_with_spec(value, default, spec)
}

/// Separator-group every third digit of a non-negative integer. Caller
/// is responsible for prepending the sign — the body is sign-free.
/// A binary/octal/hex integer body, grouped in fours when `_` was asked for.
fn grouped_radix(digits: &str, underscore: bool) -> String {
    if underscore {
        group_digits(digits, '_', 4)
    } else {
        digits.to_owned()
    }
}

fn format_bigint_with_separator(i: &VmInt, sep: char) -> String {
    group_digits(&i.to_str_radix(10), sep, 3)
}

/// Insert `sep` every `size` digits, counting from the right. Decimal groups
/// by three; `_` on a binary, octal or hex integer groups by four, which is
/// what CPython does (`f"{1234567:_x}"` → `12_d687`).
fn group_digits(s: &str, sep: char, size: usize) -> String {
    let mut out = String::with_capacity(s.len() + s.len() / size);
    for (k, c) in s.chars().rev().enumerate() {
        if k > 0 && k.is_multiple_of(size) {
            out.push(sep);
        }
        out.push(c);
    }
    out.chars().rev().collect()
}

/// Insert `sep` between every three integer-part digits of a formatted
/// float like `"3141.59"` → `"3_141.59"` (when sep='_') or `"3,141.59"`.
/// The fractional part and any exponent are passed through verbatim.
fn insert_float_thousands(raw: &str, sep: char) -> String {
    let (int_part, rest) = match raw.find(['.', 'e', 'E']) {
        Some(idx) => (&raw[..idx], &raw[idx..]),
        None => (raw, ""),
    };
    // Honour every Python format-spec sign prefix (`-`, `+`, and
    // space). Without this, an int formatted as `f"{42:+_d}"` would
    // group as `+_42` (separator landing between sign and first
    // digit) for any total digit count that's a multiple of three.
    // Review thread gemini-code-assist on PR #147.
    let (sign, body) = if let Some(stripped) = int_part.strip_prefix('-') {
        ("-", stripped)
    } else if let Some(stripped) = int_part.strip_prefix('+') {
        ("+", stripped)
    } else if let Some(stripped) = int_part.strip_prefix(' ') {
        (" ", stripped)
    } else {
        ("", int_part)
    };
    let mut grouped = String::with_capacity(body.len() + body.len() / 3);
    for (k, c) in body.chars().rev().enumerate() {
        if k > 0 && k % 3 == 0 {
            grouped.push(sep);
        }
        grouped.push(c);
    }
    let grouped: String = grouped.chars().rev().collect();
    format!("{sign}{grouped}{rest}")
}

/// Join a package path and a module name into a dotted absolute module name.
/// An empty package yields the bare name, so a relative import at the source
/// root resolves exactly as it did before packages were tracked.
fn join_module(package: &[String], name: &str) -> String {
    if package.is_empty() {
        name.to_owned()
    } else {
        format!("{}.{}", package.join("."), name)
    }
}

/// A class body's docstring — its leading string-literal expression
/// statement, exactly as CPython's `Cls.__doc__` reports it.
fn class_docstring(c: &ast::StmtClassDef) -> Option<String> {
    match c.body.first() {
        Some(Stmt::Expr(e)) => match e.value.as_ref() {
            Expr::StringLiteral(s) => Some(clean_doc(s.value.to_str())),
            _ => None,
        },
        _ => None,
    }
}

/// `str.expandtabs(tabsize)`: columns reset at `\n` / `\r`.
fn expand_tabs(s: &str, tabsize: usize) -> String {
    if !s.contains('\t') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut column = 0usize;
    for c in s.chars() {
        match c {
            '\t' => {
                let spaces = tabsize - column % tabsize;
                out.extend(std::iter::repeat_n(' ', spaces));
                column += spaces;
            }
            '\n' | '\r' => {
                out.push(c);
                column = 0;
            }
            _ => {
                out.push(c);
                column += 1;
            }
        }
    }
    out
}

/// CPython 3.13's compile-time docstring cleanup (`_PyCompile_CleanDoc`):
/// tabs expanded, the first line's leading spaces dropped, and the common
/// indentation of the later non-blank lines removed from every later line.
pub(crate) fn clean_doc(doc: &str) -> String {
    let expanded = expand_tabs(doc, 8);
    let mut lines = expanded.split('\n');
    let first = lines.next().unwrap_or("").trim_start_matches(' ');
    let rest: Vec<&str> = lines.collect();
    let margin = rest
        .iter()
        .filter(|l| !l.trim_start_matches(' ').is_empty())
        .map(|l| l.len() - l.trim_start_matches(' ').len())
        .min()
        .unwrap_or(0);
    let mut out = String::with_capacity(expanded.len());
    out.push_str(first);
    for line in rest {
        out.push('\n');
        let spaces = line.len() - line.trim_start_matches(' ').len();
        out.push_str(&line[spaces.min(margin)..]);
    }
    out
}

/// A module's docstring: the leading string-literal expression statement of
/// its body, exactly as CPython's `__doc__` reports it. Returns `None` when
/// the module doesn't open with one (CPython then binds `__doc__ = None`).
/// The docstring of a function body: a leading string-literal statement.
fn body_docstring(body: &[Stmt]) -> Option<String> {
    match body.first()? {
        Stmt::Expr(e) => match e.value.as_ref() {
            Expr::StringLiteral(s) => Some(clean_doc(s.value.to_str())),
            _ => None,
        },
        _ => None,
    }
}

pub(crate) fn module_docstring(module: &ModModule) -> Option<String> {
    match module.body.first() {
        Some(ruff_python_ast::Stmt::Expr(e)) => match e.value.as_ref() {
            ruff_python_ast::Expr::StringLiteral(s) => Some(clean_doc(s.value.to_str())),
            _ => None,
        },
        _ => None,
    }
}

/// The package segments a module body should execute under.
///
/// `is_package_init` distinguishes `pkg/__init__.ty` (whose package is
/// `pkg` itself) from `pkg/mod.ty` (whose package is `pkg`, i.e. its own
/// name dropped). Getting this wrong makes `from . import x` inside an
/// `__init__.ty` look one level too high.
fn package_of_module(name: &str, is_package_init: bool) -> Vec<String> {
    let mut segs: Vec<String> = name.split('.').map(|s| s.to_owned()).collect();
    if !is_package_init {
        segs.pop();
    }
    segs
}

/// True when `cls` is (or inherits) the `Protocol` marker the VM installs for
/// `interface` declarations.
/// [`class_is_protocol`] for the builtins agent's `isinstance`.
pub(crate) fn class_is_protocol_pub(cls: &Rc<crate::value::Class>) -> bool {
    class_is_protocol(cls)
}

fn class_is_protocol(cls: &Rc<crate::value::Class>) -> bool {
    cls.is_protocol || cls.name == "Protocol" || cls.bases.iter().any(class_is_protocol)
}

/// The C library's message for errno ERANGE, which CPython puts in a float
/// `OverflowError`: "Result too large" on macOS and Windows, "Numerical
/// result out of range" under glibc.
fn erange_message() -> String {
    #[cfg(unix)]
    {
        let full = std::io::Error::from_raw_os_error(libc::ERANGE).to_string();
        if let Some(msg) = full.strip_suffix(&format!(" (os error {})", libc::ERANGE)) {
            return msg.to_owned();
        }
    }
    "Result too large".to_owned()
}

/// The `str` CPython's AST optimiser folds `expr` into, when it is built
/// only from string literals by `+` and by `*` with an int literal (a
/// repeat whose result exceeds 4096 characters is left to run time).
fn folded_str(expr: &Expr) -> Option<String> {
    match expr {
        Expr::StringLiteral(s) => Some(s.value.to_str().to_owned()),
        Expr::BinOp(b) if matches!(b.op, Operator::Add) => {
            let mut left = folded_str(&b.left)?;
            left.push_str(&folded_str(&b.right)?);
            Some(left)
        }
        Expr::BinOp(b) if matches!(b.op, Operator::Mult) => {
            let count = folded_int;
            let (text, n) = match (folded_str(&b.left), count(&b.right)) {
                (Some(t), Some(n)) => (t, n),
                _ => (folded_str(&b.right)?, count(&b.left)?),
            };
            let n = usize::try_from(n.max(0)).ok()?;
            if text.chars().count().checked_mul(n)? > 4096 {
                return None;
            }
            Some(text.repeat(n))
        }
        _ => None,
    }
}

/// The `int` a literal-only arithmetic expression folds to (`1 + 1`,
/// `2 * 2`, `-3`), as CPython folds a repeat count before the repeat.
fn folded_int(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::NumberLiteral(n) => match &n.value {
            Number::Int(i) => i.as_i64(),
            _ => None,
        },
        Expr::UnaryOp(u) if matches!(u.op, UnaryOp::USub) => folded_int(&u.operand)?.checked_neg(),
        Expr::BinOp(b) => {
            let (l, r) = (folded_int(&b.left)?, folded_int(&b.right)?);
            match b.op {
                Operator::Add => l.checked_add(r),
                Operator::Sub => l.checked_sub(r),
                Operator::Mult => l.checked_mul(r),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Whether `expr` is made only of literals and `+` / `*`, so that
/// [`folded_str`] is worth trying (it allocates; this does not).
fn literal_only(expr: &Expr) -> bool {
    match expr {
        Expr::StringLiteral(_) | Expr::NumberLiteral(_) => true,
        Expr::UnaryOp(u) if matches!(u.op, UnaryOp::USub) => literal_only(&u.operand),
        Expr::BinOp(b) if matches!(b.op, Operator::Add | Operator::Sub | Operator::Mult) => {
            literal_only(&b.left) && literal_only(&b.right)
        }
        _ => false,
    }
}

#[cfg(test)]
mod vm_tests {
    use super::*;
    use ruff_python_ast::ModModule;
    use tyc_syntax::parse_module;

    fn parse_and_run(src: &str) -> (Interpreter, Result<(), Unwind>) {
        let parsed = parse_module(src).expect("parse ok");
        let module: ModModule = parsed.into_syntax();
        let mut interp = Interpreter::new();
        let res = interp.run_module(&module);
        (interp, res)
    }

    /// FINDINGS #19 — `2 ** 100` and other big-integer arithmetic must
    /// not overflow now that ints are `BigInt`-backed.
    #[test]
    fn bigint_pow_no_overflow() {
        let src = r#"
result = 2 ** 100
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        let v = interp.root.get("result").expect("defined");
        assert_eq!(v.py_str(), "1267650600228229401496703205376");
    }

    #[test]
    fn bigint_fib_99_no_overflow() {
        let src = r#"
def fib(n):
    if n < 2:
        return n
    a = 0
    b = 1
    for _ in range(n - 1):
        a, b = b, a + b
    return b

result = fib(99)
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        let v = interp.root.get("result").expect("defined");
        // fib(99) = 218922995834555169026
        assert_eq!(v.py_str(), "218922995834555169026");
    }

    #[test]
    fn float_floordiv_and_mod_match_cpython() {
        // `floor(a / b)` rounds the intermediate quotient; CPython's fmod
        // algorithm does not. `7.0 // 0.1` is 69.0, not 70.0.
        let src = r#"
a = 7.0 // 0.1
b = 1.0 // 0.1
c = 2.0 // 0.1
d = divmod(7.0, 0.1)[0]
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        assert_eq!(interp.root.get("a").unwrap().py_str(), "69.0");
        assert_eq!(interp.root.get("b").unwrap().py_str(), "9.0");
        assert_eq!(interp.root.get("c").unwrap().py_str(), "19.0");
        assert_eq!(interp.root.get("d").unwrap().py_str(), "69.0");
    }

    #[test]
    fn augassign_evaluates_a_subscript_index_once() {
        // CPython COPYs the container and key, so a side-effecting index runs
        // a single time. Reading then re-storing the target ran it twice.
        let src = r#"
calls = 0
def idx():
    global calls
    calls = calls + 1
    return 0
xs = [10]
xs[idx()] += 5
result = (calls, xs[0])
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        assert_eq!(interp.root.get("result").unwrap().py_str(), "(1, 15)");
    }

    #[test]
    fn string_repeat_by_huge_count_overflows() {
        // A count that does not fit an index-sized integer is an OverflowError,
        // not a silently-empty string.
        let (_i, res) = parse_and_run("r = \"a\" * (2 ** 64)");
        match res.expect_err("huge repeat must raise") {
            Unwind::Exception(e) => assert_eq!(e.kind, "OverflowError"),
            other => panic!("expected OverflowError, got {other:?}"),
        }
        // A negative count is still the empty string, not an error.
        let (interp, res) = parse_and_run("r = \"ab\" * -3");
        res.unwrap();
        assert_eq!(interp.root.get("r").unwrap().py_str(), "");
    }

    #[test]
    fn repeat_total_length_overflow_raises_not_panics() {
        // The count fits an index-sized integer but `len * count` does not, so
        // the allocation would panic with "capacity overflow" (exit 101). Match
        // CPython: `str`/`bytes` raise OverflowError before allocating, and
        // `list`/`tuple` raise MemoryError — never an uncatchable panic.
        for (src, kind, msg) in [
            (
                "r = \"aa\" * (2 ** 62)",
                "OverflowError",
                "repeated string is too long",
            ),
            (
                "r = b\"aa\" * (2 ** 62)",
                "OverflowError",
                "repeated bytes are too long",
            ),
            ("r = [1, 1] * (2 ** 62)", "MemoryError", ""),
            ("r = (1, 1) * (2 ** 62)", "MemoryError", ""),
        ] {
            let (_i, res) = parse_and_run(src);
            match res.expect_err("over-long repeat must raise, not panic") {
                Unwind::Exception(e) => {
                    assert_eq!(e.kind, kind, "src={src}");
                    assert_eq!(e.message, msg, "src={src}");
                }
                other => panic!("expected {kind} for {src}, got {other:?}"),
            }
        }
    }

    #[test]
    fn sequence_repetition_is_reflected_and_index_bounded() {
        // `n * seq` is the same as `seq * n`, and a bool count is an int.
        let src = "\
a = 3 * [0]
b = 2 * (1, 2)
c = True * [1]
d = [1] * True
e = 0 * [1, 2]
";
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        assert_eq!(interp.root.get("a").unwrap().py_repr(), "[0, 0, 0]");
        assert_eq!(interp.root.get("b").unwrap().py_repr(), "(1, 2, 1, 2)");
        assert_eq!(interp.root.get("c").unwrap().py_repr(), "[1]");
        assert_eq!(interp.root.get("d").unwrap().py_repr(), "[1]");
        assert_eq!(interp.root.get("e").unwrap().py_repr(), "[]");

        // A count that fits a `usize` but not a `Py_ssize_t` is an
        // OverflowError, as in CPython — not a MemoryError.
        let (_i, res) = parse_and_run("r = [1] * (2 ** 63)");
        match res.expect_err("count above isize::MAX must raise") {
            Unwind::Exception(e) => {
                assert_eq!(e.kind, "OverflowError");
                assert_eq!(e.message, "cannot fit 'int' into an index-sized integer");
            }
            other => panic!("expected OverflowError, got {other:?}"),
        }
    }

    #[test]
    fn zip_with_no_iterables_is_empty_and_strict_names_the_argument() {
        // `zip()` is exhausted immediately; the loop over zero inner iterators
        // used to be vacuously satisfied and yield `()` forever.
        let (interp, res) = parse_and_run("r = list(zip())");
        res.unwrap();
        assert_eq!(interp.root.get("r").unwrap().py_repr(), "[]");

        for (src, msg) in [
            (
                "r = list(zip([1, 2], \"abc\", strict=True))",
                "zip() argument 2 is longer than argument 1",
            ),
            (
                "r = list(zip([1, 2, 3], \"ab\", strict=True))",
                "zip() argument 2 is shorter than argument 1",
            ),
            (
                "r = list(zip([1], [1], [1, 2], strict=True))",
                "zip() argument 3 is longer than arguments 1-2",
            ),
            (
                "r = list(zip([1, 2], [1, 2], [1], strict=True))",
                "zip() argument 3 is shorter than arguments 1-2",
            ),
        ] {
            let (_i, res) = parse_and_run(src);
            match res.expect_err("strict zip over unequal lengths must raise") {
                Unwind::Exception(e) => {
                    assert_eq!(e.kind, "ValueError", "src={src}");
                    assert_eq!(e.message, msg, "src={src}");
                }
                other => panic!("expected ValueError for {src}, got {other:?}"),
            }
        }
    }

    #[test]
    fn splitlines_honours_boundaries_and_keepends() {
        let src = r#"
a = "a\rb".splitlines()
b = "a\nb".splitlines(True)
c = "x\vy\fz".splitlines()
# Keyword form must decode the kwargs sentinel — keepends=False must strip,
# keepends=True must keep, not both behave like True.
d = "a\nb".splitlines(keepends=False)
e = "a\nb".splitlines(keepends=True)
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        assert_eq!(interp.root.get("a").unwrap().py_str(), "['a', 'b']");
        assert_eq!(interp.root.get("b").unwrap().py_str(), "['a\\n', 'b']");
        assert_eq!(interp.root.get("c").unwrap().py_str(), "['x', 'y', 'z']");
        assert_eq!(interp.root.get("d").unwrap().py_str(), "['a', 'b']");
        assert_eq!(interp.root.get("e").unwrap().py_str(), "['a\\n', 'b']");
    }

    #[test]
    fn startswith_endswith_accept_a_tuple() {
        // CPython's `str.startswith` / `endswith` take a string OR a tuple of
        // strings; the VM only handled the single-string form.
        let src = r#"
a = "main.ty".endswith((".py", ".ty"))
b = "main.rs".endswith((".py", ".ty"))
c = "print(x)".startswith(("print", "log"))
d = "x.ty".endswith(".ty")
# A match found before an invalid tuple element returns True without ever
# examining the invalid element — CPython's lazy, in-order validation.
e = "print(x)".startswith(("print", 1))
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        assert_eq!(interp.root.get("a").unwrap().py_str(), "True");
        assert_eq!(interp.root.get("b").unwrap().py_str(), "False");
        assert_eq!(interp.root.get("c").unwrap().py_str(), "True");
        assert_eq!(interp.root.get("d").unwrap().py_str(), "True");
        assert_eq!(interp.root.get("e").unwrap().py_str(), "True");
    }

    #[test]
    fn startswith_endswith_reject_non_str() {
        // CPython raises `TypeError` for a non-`str` first arg and for a
        // non-`str` tuple element reached before any match — matching the exact
        // messages so `tyc run` is a drop-in for `python`.
        let cases = [
            (
                r#"r = "a".startswith(1)"#,
                "startswith first arg must be str or a tuple of str, not int",
            ),
            (
                r#"r = "a".endswith(None)"#,
                "endswith first arg must be str or a tuple of str, not NoneType",
            ),
            (
                r#"r = "a".startswith((1, "a"))"#,
                "tuple for startswith must only contain str, not int",
            ),
            (
                r#"r = "a".endswith((b"x",))"#,
                "tuple for endswith must only contain str, not bytes",
            ),
        ];
        for (src, want) in cases {
            let (_i, res) = parse_and_run(src);
            match res.expect_err("non-str prefix must raise") {
                Unwind::Exception(e) => {
                    assert_eq!(e.kind, "TypeError", "src={src}");
                    assert_eq!(e.message, want, "src={src}");
                }
                other => panic!("expected TypeError for {src}, got {other:?}"),
            }
        }
    }

    #[test]
    fn seeded_random_matches_cpython_byte_for_byte() {
        // Locks the alpha.8 parity contract: an explicit `random.seed(n)` must
        // reproduce CPython's Mersenne-Twister sequence exactly. The constants
        // below were captured from CPython 3.13 `random.seed(42)`.
        let src = r#"
import random
random.seed(42)
a = random.random()
b = random.randint(1, 100)
c = random.random()
xs = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
random.shuffle(xs)
d = random.sample(range(100), 5)
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        assert_eq!(interp.root.get("a").unwrap().py_str(), "0.6394267984578837");
        assert_eq!(interp.root.get("b").unwrap().py_str(), "4");
        assert_eq!(interp.root.get("c").unwrap().py_str(), "0.7415504997598329");
        assert_eq!(
            interp.root.get("xs").unwrap().py_str(),
            "[9, 2, 8, 7, 5, 1, 6, 3, 10, 4]"
        );
        assert_eq!(interp.root.get("d").unwrap().py_str(), "[4, 3, 11, 27, 29]");
    }

    #[test]
    fn casefold_folds_sharp_s_and_final_sigma() {
        let src = r#"
a = "ß".casefold()
b = "Σίσυφος".casefold()
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        assert_eq!(interp.root.get("a").unwrap().py_str(), "ss");
        assert_eq!(interp.root.get("b").unwrap().py_str(), "σίσυφοσ");
    }

    #[test]
    fn casefold_matches_cpython_on_tricky_scalars() {
        // Byte-exact parity with CPython's full case folding on the exact
        // scalars a `to_lowercase`/uppercase-round-trip approximation gets
        // wrong: dotless `ı` folds to itself (not `i`), Cherokee folds toward
        // its uppercase forms (not `to_lowercase`'s lowercase block), `İ`
        // expands to `i` + combining dot, and the micro sign folds to Greek mu.
        let src = "\
dotless = \"\u{131}\".casefold()
cherokee_upper = \"\u{13A0}\".casefold()
cherokee_lower = \"\u{AB70}\".casefold()
dotted_i = \"\u{130}\".casefold()
micro = \"\u{B5}\".casefold()
ligfi = \"\u{FB01}\".casefold()
";
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        // ı (U+0131) folds to itself.
        assert_eq!(interp.root.get("dotless").unwrap().py_str(), "\u{131}");
        // Ꭰ (U+13A0) folds to itself; ꭰ (U+AB70) folds up to U+13A0.
        assert_eq!(
            interp.root.get("cherokee_upper").unwrap().py_str(),
            "\u{13A0}"
        );
        assert_eq!(
            interp.root.get("cherokee_lower").unwrap().py_str(),
            "\u{13A0}"
        );
        // İ (U+0130) → "i" + U+0307 combining dot above.
        assert_eq!(interp.root.get("dotted_i").unwrap().py_str(), "i\u{307}");
        // µ (U+00B5 micro) → μ (U+03BC Greek small mu).
        assert_eq!(interp.root.get("micro").unwrap().py_str(), "\u{3BC}");
        // ﬁ ligature (U+FB01) → "fi".
        assert_eq!(interp.root.get("ligfi").unwrap().py_str(), "fi");
    }

    #[test]
    fn float_mod_carries_divisor_sign_of_zero() {
        // A zero remainder takes the divisor's sign in CPython.
        let src = r#"
a = -3.0 % 3.0
b = 7.0 % -7.0
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        assert_eq!(interp.root.get("a").unwrap().py_str(), "0.0");
        assert_eq!(interp.root.get("b").unwrap().py_str(), "-0.0");
    }

    #[test]
    fn zero_to_negative_power_raises() {
        for src in ["r = 0 ** -1", "r = 0.0 ** -2.0"] {
            let (_i, res) = parse_and_run(src);
            let err = res.expect_err("0 ** -n must raise");
            match err {
                Unwind::Exception(e) => assert_eq!(e.kind, "ZeroDivisionError"),
                other => panic!("expected ZeroDivisionError, got {other:?}"),
            }
        }
    }

    #[test]
    fn hex_bin_oct_of_negatives_and_bigints() {
        // Negatives must print `-0x..`, not the i64 two's-complement pattern,
        // and the argument may exceed i64.
        let src = r#"
a = hex(-42)
b = bin(-5)
c = oct(-8)
d = hex(2 ** 64)
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        assert_eq!(interp.root.get("a").unwrap().py_str(), "-0x2a");
        assert_eq!(interp.root.get("b").unwrap().py_str(), "-0b101");
        assert_eq!(interp.root.get("c").unwrap().py_str(), "-0o10");
        assert_eq!(
            interp.root.get("d").unwrap().py_str(),
            "0x10000000000000000"
        );
    }

    /// The flattened method cache must not survive a runtime impl-block merge:
    /// after a `class __typhon_impl_Foo` is merged into `Foo` (the shape the
    /// preprocessor produces for `impl Foo:`), a method resolved and cached
    /// before the merge must be re-resolved to the merged/overriding version.
    /// Driven end-to-end through the public run path (`run_module`).
    #[test]
    fn method_cache_invalidated_after_runtime_impl_merge() {
        let src = r#"
class Foo:
    pass

class __typhon_impl_Foo(object):
    def val(self):
        return 1

f = Foo()
first = f.val()

class __typhon_impl_Foo(object):
    def val(self):
        return 2

second = f.val()
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        // First call cached `val` → 1; the second impl merge cleared the cache
        // so the overriding `val` → 2 is observed.
        assert_eq!(interp.root.get("first").unwrap().py_str(), "1");
        assert_eq!(interp.root.get("second").unwrap().py_str(), "2");
    }

    /// Task 3 fast path: `obj.method(args)` on a user instance is invoked
    /// directly (no intermediate `BoundMethod`), with `self` and args bound
    /// correctly. A same-named callable *field* must still shadow the method.
    #[test]
    fn direct_method_call_binds_self_and_args() {
        let src = r#"
class Point:
    x = 0
    y = 0

class __typhon_impl_Point(object):
    def sum2(self, k):
        return self.x + self.y + k

p = Point()
p.x = 3
p.y = 4
result = p.sum2(5)
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        assert_eq!(interp.root.get("result").unwrap().py_str(), "12");
    }

    #[test]
    fn field_shadows_method_on_call() {
        // A callable instance field of the same name as a method takes
        // precedence (matches `get_attr` order); the fast path must fall back.
        let src = r#"
class Box:
    pass

class __typhon_impl_Box(object):
    def act(self):
        return 1

b = Box()
b.act = lambda: 99
result = b.act()
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        assert_eq!(interp.root.get("result").unwrap().py_str(), "99");
    }

    /// FINDINGS #20 — zero-pad, alternate-form, and width+precision for
    /// f-string format specs must match Python.
    #[test]
    fn fstring_zero_pad_and_alternate_form() {
        let v = Value::Int(VmInt::from(42));
        assert_eq!(format_with_spec(&v, "42", "04d").unwrap(), "0042");
        assert_eq!(format_with_spec(&v, "42", "06").unwrap(), "000042");
        assert_eq!(format_with_spec(&v, "42", "#x").unwrap(), "0x2a");
        assert_eq!(format_with_spec(&v, "42", "#o").unwrap(), "0o52");
        assert_eq!(format_with_spec(&v, "42", "#b").unwrap(), "0b101010");
        // The findings note used `0003.142`, but CPython actually rounds
        // `3.14` at precision 3 to `3.140`; matching Python's true output.
        // Use literals that aren't approximations of well-known math
        // constants — clippy::approx_constant fires on `3.14` / `2.71828`
        // even in test code. The format-spec parser doesn't care about
        // the value's identity, only its digits.
        let approx_pi = Value::Float(3.140_001);
        assert_eq!(
            format_with_spec(&approx_pi, "3.14", "08.3f").unwrap(),
            "0003.140"
        );
        // Test a value where the third decimal is meaningful.
        let approx_e = Value::Float(2.718_25);
        assert_eq!(
            format_with_spec(&approx_e, "2.71828", "08.3f").unwrap(),
            "0002.718"
        );
        // Combined: alternate-form hex with zero-pad and width.
        assert_eq!(format_with_spec(&v, "42", "#06x").unwrap(), "0x002a");
        // Negative numbers respect sign position with zero-pad.
        let n = Value::Int(VmInt::from(-7));
        assert_eq!(format_with_spec(&n, "-7", "04d").unwrap(), "-007");
        // Default formatting still works.
        assert_eq!(format_with_spec(&v, "42", "5").unwrap(), "   42");
        assert_eq!(format_with_spec(&v, "42", "<5").unwrap(), "42   ");
    }

    /// FINDINGS #30 — mapping patterns `case {"k": v}` must match
    /// against dicts and bind nested patterns.
    #[test]
    fn match_mapping_pattern_binds_value() {
        let src = r#"
shape = {"type": "circle", "radius": 7}
def kind(s):
    match s:
        case {"type": "circle", "radius": r}:
            return ("circle", r)
        case {"type": t}:
            return ("other", t)
        case _:
            return ("unknown", 0)
result = kind(shape)
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        let v = interp.root.get("result").expect("defined");
        assert_eq!(v.py_str(), "('circle', 7)");
    }

    #[test]
    fn match_mapping_pattern_with_rest() {
        let src = r#"
d = {"a": 1, "b": 2, "c": 3}
def f(x):
    match x:
        case {"a": a, **rest}:
            return (a, rest)
        case _:
            return (0, {})
result = f(d)
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        let v = interp.root.get("result").expect("defined");
        // The remaining dict should include "b" and "c" in insertion order.
        assert_eq!(v.py_str(), "(1, {'b': 2, 'c': 3})");
    }

    /// FINDINGS #30 — sequence pattern with star: `case [x, *rest, y]`.
    /// Already worked in v1; this is a regression-guard test.
    #[test]
    fn match_sequence_pattern_with_star() {
        let src = r#"
xs = [1, 2, 3, 4, 5]
def f(s):
    match s:
        case [first, *middle, last]:
            return (first, middle, last)
        case _:
            return (0, [], 0)
result = f(xs)
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        let v = interp.root.get("result").expect("defined");
        assert_eq!(v.py_str(), "(1, [2, 3, 4], 5)");
    }

    /// FINDINGS #31 — recursion limit raised to match Python's default
    /// of 1000.
    #[test]
    fn recursion_limit_matches_python_default() {
        let interp = Interpreter::new();
        assert!(
            interp.max_stack_depth >= 1000,
            "max_stack_depth should be >= 1000 (Python default), got {}",
            interp.max_stack_depth
        );
    }

    /// FINDINGS #28 / #29 — VM doesn't support generators or async, but
    /// the error message must point users at the `tyc build && python`
    /// workaround.
    #[test]
    fn generator_eager_collection_runs() {
        // Generators are materialised eagerly: iterating one yields its values,
        // including `yield from`.
        let src = r#"
def gen():
    for i in range(3):
        yield i * i

def flat():
    yield from [1, 2]
    yield 3

squares = list(gen())
flattened = list(flat())
"#;
        let (interp, res) = parse_and_run(src);
        res.expect("generator should run");
        assert_eq!(interp.root.get("squares").unwrap().py_str(), "[0, 1, 4]");
        assert_eq!(interp.root.get("flattened").unwrap().py_str(), "[1, 2, 3]");
    }

    #[test]
    fn async_def_call_produces_coroutine_thunk_and_await_forces_it() {
        // Calling an `async def` defers the body (CPython: coroutines run
        // when driven); awaiting forces it under the VM's sequential
        // cooperative scheduler.
        let src = r#"
import asyncio

async def fetch():
    return 41

async def main():
    x = await fetch()
    return x + 1

result = asyncio.run(main())
"#;
        let (interp, res) = parse_and_run(src);
        res.expect("cooperative async should run");
        let v = interp.root.get("result").expect("result bound");
        assert_eq!(format!("{v:?}"), "42");
    }

    #[test]
    fn unawaited_coroutine_is_a_value_not_an_error() {
        let src = r#"
async def fetch():
    return 1
c = fetch()
"#;
        let (interp, res) = parse_and_run(src);
        res.expect("creating a coroutine must not run or fail");
        let v = interp.root.get("c").expect("c bound");
        assert!(
            format!("{v:?}").contains("coroutine"),
            "calling an async def must produce a coroutine thunk, got: {v:?}"
        );
    }

    /// FINDINGS #18 — `IndexMap` preserves insertion order so `tyc run`
    /// and `tyc build && python` produce identical output for any
    /// dict-printing program.
    #[test]
    fn dict_preserves_insertion_order() {
        let src = r#"
d = {"a": 1, "b": 2, "c": 3, "d": 4, "e": 5}
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        let v = interp.root.get("d").expect("d defined");
        let Value::Dict(d) = v else {
            panic!("expected dict, got {:?}", v);
        };
        let keys: Vec<String> = d
            .borrow()
            .keys()
            .map(|k| k.clone().into_value().py_str())
            .collect();
        assert_eq!(keys, vec!["a", "b", "c", "d", "e"]);
        // py_str on the dict must match Python's output.
        assert_eq!(
            Value::Dict(d).py_str(),
            "{'a': 1, 'b': 2, 'c': 3, 'd': 4, 'e': 5}"
        );
    }

    /// Mechanism #1 — instance operator-overload dispatch: `a + b` on two
    /// `Vec2` instances must invoke `__add__` and walk the MRO / bind self.
    #[test]
    fn instance_add_dunder_dispatch() {
        let src = r#"
class Vec2:
    def __init__(self, x, y):
        self.x = x
        self.y = y
    def __add__(self, other):
        return Vec2(self.x + other.x, self.y + other.y)

a = Vec2(1, 2)
b = Vec2(3, 4)
c = a + b
rx = c.x
ry = c.y
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        assert_eq!(interp.root.get("rx").unwrap().py_str(), "4");
        assert_eq!(interp.root.get("ry").unwrap().py_str(), "6");
    }

    /// Mechanism #1 (reflected) — `2 * v` with no `__mul__` on int falls back
    /// to the right operand's `__rmul__`.
    #[test]
    fn instance_reflected_dunder_dispatch() {
        let src = r#"
class Scalar:
    def __init__(self, v):
        self.v = v
    def __rmul__(self, other):
        return Scalar(self.v * other)

s = 3 * Scalar(4)
r = s.v
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        assert_eq!(interp.root.get("r").unwrap().py_str(), "12");
    }

    /// Mechanism #2 — `__missing__` is invoked on a missing key and the
    /// returned default is stored under the key.
    #[test]
    fn subscript_missing_hook_stores_default() {
        let src = r#"
class DefaultMap:
    def __init__(self):
        self.store = {}
    def __getitem__(self, key):
        if key in self.store:
            return self.store[key]
        raise KeyError(key)
    def __setitem__(self, key, value):
        self.store[key] = value
    def __missing__(self, key):
        return 99

d = DefaultMap()
first = d["absent"]
again = d["absent"]
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        assert_eq!(interp.root.get("first").unwrap().py_str(), "99");
        // Second read hits the stored value, not __missing__ again.
        assert_eq!(interp.root.get("again").unwrap().py_str(), "99");
    }

    /// Mechanism #3 — complex arithmetic and CPython-exact repr.
    #[test]
    fn complex_arithmetic_and_repr() {
        // repr forms
        assert_eq!(Value::Complex(3.0, 4.0).py_str(), "(3+4j)");
        assert_eq!(Value::Complex(0.0, 4.0).py_str(), "4j");
        assert_eq!(Value::Complex(1.0, -2.0).py_str(), "(1-2j)");
        assert_eq!(Value::Complex(3.0, 0.0).py_str(), "(3+0j)");
        assert_eq!(Value::Complex(1.5, 2.5).py_str(), "(1.5+2.5j)");
        assert_eq!(Value::Complex(0.0, -1.0).py_str(), "-1j");

        let src = r#"
a = 1 + 2j
b = (1+2j) * (3+4j)
c = 4j
d = 10j / 2j
e = (1+2j) - (3+1j)
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        assert_eq!(interp.root.get("a").unwrap().py_str(), "(1+2j)");
        assert_eq!(interp.root.get("b").unwrap().py_str(), "(-5+10j)");
        assert_eq!(interp.root.get("c").unwrap().py_str(), "4j");
        assert_eq!(interp.root.get("d").unwrap().py_str(), "(5+0j)");
        assert_eq!(interp.root.get("e").unwrap().py_str(), "(-2+1j)");
    }

    /// Mechanism #3 — complex equality across int/float when imag == 0.
    #[test]
    fn complex_equality() {
        assert!(Value::Complex(3.0, 0.0).py_eq(&Value::Int(VmInt::from(3))));
        assert!(Value::Complex(3.0, 0.0).py_eq(&Value::Float(3.0)));
        assert!(!Value::Complex(3.0, 1.0).py_eq(&Value::Int(VmInt::from(3))));
        assert!(Value::Complex(1.0, 2.0).py_eq(&Value::Complex(1.0, 2.0)));
    }

    /// Mechanism #4 — dict-view repr, len, iteration, and membership.
    #[test]
    fn dict_view_repr_iter_len_contains() {
        use crate::value::DictViewKind;
        let mut map: DictMap = DictMap::new();
        map.insert(
            HashKey::Str(Rc::new("a".into())),
            Value::Int(VmInt::from(1)),
        );
        map.insert(
            HashKey::Str(Rc::new("b".into())),
            Value::Int(VmInt::from(2)),
        );
        let dict = Rc::new(crate::value::FrozenCell::new(map));
        let keys = Value::DictView {
            kind: DictViewKind::Keys,
            dict: dict.clone(),
        };
        assert_eq!(keys.py_str(), "dict_keys(['a', 'b'])");
        assert_eq!(keys.type_name(), "dict_keys");

        let values = Value::DictView {
            kind: DictViewKind::Values,
            dict: dict.clone(),
        };
        assert_eq!(values.py_str(), "dict_values([1, 2])");

        let items = Value::DictView {
            kind: DictViewKind::Items,
            dict,
        };
        assert_eq!(items.py_str(), "dict_items([('a', 1), ('b', 2)])");

        // Iteration via make_iter / iter_next.
        let mut interp = Interpreter::new();
        let it = interp.make_iter(keys.clone()).unwrap();
        let mut out = Vec::new();
        while let Some(v) = interp.iter_next(&it).unwrap() {
            out.push(v.py_str());
        }
        assert_eq!(out, vec!["a", "b"]);

        // Membership.
        assert!(interp
            .contains(&keys, &Value::Str(Rc::new("a".into())))
            .unwrap());
        assert!(!interp
            .contains(&keys, &Value::Str(Rc::new("z".into())))
            .unwrap());
    }

    // ── builtins agent: stdlib shims ───────────────────────────────────────

    /// M5 — `defaultdict(list)` auto-creates a default for a missing key via
    /// the `__missing__` hook, and `dict(dd)` materialises the mapping.
    #[test]
    fn defaultdict_factory_auto_default() {
        let src = r#"
from collections import defaultdict
groups = defaultdict(list)
groups["even"].append(2)
groups["even"].append(4)
out = dict(groups)
n = len(groups)
present = "even" in groups
keys = list(groups)
ic = defaultdict(int)
ic["x"] += 5
iv = ic["x"]
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        assert_eq!(interp.root.get("out").unwrap().py_str(), "{'even': [2, 4]}");
        assert_eq!(interp.root.get("n").unwrap().py_str(), "1");
        assert_eq!(interp.root.get("present").unwrap().py_str(), "True");
        assert_eq!(interp.root.get("keys").unwrap().py_str(), "['even']");
        assert_eq!(interp.root.get("iv").unwrap().py_str(), "5");
    }

    /// M15 — `datetime` arithmetic: `datetime + timedelta` and `date - date`.
    #[test]
    fn datetime_arithmetic() {
        let src = r#"
from datetime import datetime, timedelta, date
d = date(2026, 6, 3)
iso = d.isoformat()
dt = datetime(2026, 1, 1, 12, 30)
later = dt + timedelta(days=10)
day = later.day
delta = (date(2026, 6, 3) - date(2026, 1, 1)).days
hh = dt.hour
mm = dt.minute
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        assert_eq!(interp.root.get("iso").unwrap().py_str(), "2026-06-03");
        assert_eq!(interp.root.get("day").unwrap().py_str(), "11");
        assert_eq!(interp.root.get("delta").unwrap().py_str(), "153");
        assert_eq!(interp.root.get("hh").unwrap().py_str(), "12");
        assert_eq!(interp.root.get("mm").unwrap().py_str(), "30");
    }

    /// M16 — `pathlib.Path` `/` join + `.suffixes`.
    #[test]
    fn pathlib_join_and_suffixes() {
        let src = r#"
from pathlib import Path
joined = (Path("/a") / "b" / "c.txt").name
sfx = Path("file.tar.gz").suffixes
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        assert_eq!(interp.root.get("joined").unwrap().py_str(), "c.txt");
        assert_eq!(interp.root.get("sfx").unwrap().py_str(), "['.tar', '.gz']");
    }

    /// M17 — `complex()` constructor, `abs(complex)`, and `.real` / `.imag`.
    #[test]
    fn complex_constructor_and_attrs() {
        let src = r#"
c = complex(3, 4)
mag = abs(c)
re = c.real
im = c.imag
z = complex()
one = complex(7)
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        assert_eq!(interp.root.get("mag").unwrap().py_str(), "5.0");
        assert_eq!(interp.root.get("re").unwrap().py_str(), "3.0");
        assert_eq!(interp.root.get("im").unwrap().py_str(), "4.0");
        assert_eq!(interp.root.get("z").unwrap().py_str(), "0j");
        assert_eq!(interp.root.get("one").unwrap().py_str(), "(7+0j)");
    }

    /// L3 — `dict.keys()/.values()/.items()` return dict-views (not lists).
    #[test]
    fn dict_methods_return_dict_views() {
        let src = r#"
d = {"a": 1, "b": 2}
k = d.keys()
v = d.values()
it = d.items()
"#;
        let (interp, res) = parse_and_run(src);
        res.unwrap();
        assert!(matches!(
            interp.root.get("k").unwrap(),
            Value::DictView {
                kind: crate::value::DictViewKind::Keys,
                ..
            }
        ));
        assert_eq!(
            interp.root.get("k").unwrap().py_str(),
            "dict_keys(['a', 'b'])"
        );
        assert_eq!(
            interp.root.get("v").unwrap().py_str(),
            "dict_values([1, 2])"
        );
        assert_eq!(
            interp.root.get("it").unwrap().py_str(),
            "dict_items([('a', 1), ('b', 2)])"
        );
    }
}
