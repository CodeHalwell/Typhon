//! Names the resolver accepts without a binding, but that the lowered module
//! still reads at runtime without defining.
//!
//! The resolver's prelude lists a few names the compiler itself makes
//! available — `asyncio` and `typhon_runtime` for `gather:` and `go`,
//! `Protocol` for `interface`, `pure` / `memo` / `gatherable` for decorators
//! the lowering drops, `env` for `comptime`, typing names for annotations
//! (which the emitted module never evaluates). The lowering adds the import
//! wherever its own output needs one. A name the *program* reads outside
//! those positions gets no import, and the emitted module raised
//! `NameError` the first time it ran that line. This scan finds those reads
//! in the lowered module, where every injected import already exists.

use std::collections::HashSet;

use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{self as ast, Expr, ExprContext, ModModule, Stmt};
use ruff_text_size::{Ranged, TextRange};

/// Prelude names that are only defined at runtime when the lowering
/// imports them. Python builtins and names the lowering always handles
/// (`Ok`, `Err`, `Result`, `try_result`, `BaseModel`, `enum`, …) are not
/// listed.
const INJECTED_ONLY: &[&str] = &[
    "AsyncIterable",
    "AsyncIterator",
    "Awaitable",
    "Callable",
    "ConfigDict",
    "Coroutine",
    "Generator",
    "Iterable",
    "Iterator",
    "Mapping",
    "MutableMapping",
    "Protocol",
    "Sequence",
    "asyncio",
    "contravariant",
    "covariant",
    "dataclass",
    "env",
    "gatherable",
    "memo",
    "pure",
    "runtime_checkable",
    "typhon_runtime",
];

/// Reads of [`INJECTED_ONLY`] names in `module` that the lowered module
/// evaluates at runtime and never binds, with their source ranges. Function
/// bodies named in `skip_functions` (the module's `comptime def`s, whose
/// `env(...)` runs at build time) are not scanned. A star import makes the
/// answer unknowable, so it yields nothing.
pub fn unbound_injected_names(
    module: &ModModule,
    skip_functions: &HashSet<String>,
) -> Vec<(String, TextRange)> {
    let lowered = crate::desugar_module(module).module;
    let mut bound = Bound::default();
    bound.visit_body(&lowered.body);
    if bound.star {
        return Vec::new();
    }
    let mut reads = Reads {
        skip_functions,
        found: Vec::new(),
    };
    reads.visit_body(&lowered.body);
    let mut out: Vec<(String, TextRange)> = reads
        .found
        .into_iter()
        .filter(|(name, range)| !range.is_empty() && !bound.names.contains(name))
        .collect();
    out.sort_by_key(|(_, r)| r.start());
    out.dedup();
    out
}

/// Every name bound anywhere in the module, in any scope. Coarser than
/// Python's scoping on purpose: a name bound somewhere is not reported, so
/// the scan can only miss a crash, never invent one.
#[derive(Default)]
struct Bound {
    names: HashSet<String>,
    star: bool,
}

impl Bound {
    fn target(&mut self, expr: &Expr) {
        match expr {
            Expr::Name(n) => {
                self.names.insert(n.id.to_string());
            }
            Expr::Tuple(t) => t.elts.iter().for_each(|e| self.target(e)),
            Expr::List(l) => l.elts.iter().for_each(|e| self.target(e)),
            Expr::Starred(s) => self.target(&s.value),
            _ => {}
        }
    }
}

impl<'a> Visitor<'a> for Bound {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        match stmt {
            Stmt::Import(imp) => {
                for alias in &imp.names {
                    let name = alias.asname.as_ref().map_or_else(
                        || alias.name.split('.').next().unwrap_or("").to_owned(),
                        |a| a.to_string(),
                    );
                    self.names.insert(name);
                }
            }
            Stmt::ImportFrom(imp) => {
                for alias in &imp.names {
                    if alias.name.as_str() == "*" {
                        self.star = true;
                    }
                    let name = alias.asname.as_ref().unwrap_or(&alias.name);
                    self.names.insert(name.to_string());
                }
            }
            Stmt::FunctionDef(f) => {
                self.names.insert(f.name.to_string());
                for p in f.parameters.iter() {
                    self.names.insert(p.name().to_string());
                }
            }
            Stmt::ClassDef(c) => {
                self.names.insert(c.name.to_string());
            }
            Stmt::Assign(a) => a.targets.iter().for_each(|t| self.target(t)),
            Stmt::AnnAssign(a) => self.target(&a.target),
            Stmt::AugAssign(a) => self.target(&a.target),
            Stmt::For(f) => self.target(&f.target),
            Stmt::With(w) => {
                for item in &w.items {
                    if let Some(v) = &item.optional_vars {
                        self.target(v);
                    }
                }
            }
            Stmt::Global(g) => g.names.iter().for_each(|n| {
                self.names.insert(n.to_string());
            }),
            Stmt::Nonlocal(g) => g.names.iter().for_each(|n| {
                self.names.insert(n.to_string());
            }),
            Stmt::TypeAlias(t) => self.target(&t.name),
            Stmt::Try(t) => {
                for handler in &t.handlers {
                    let ast::ExceptHandler::ExceptHandler(h) = handler;
                    if let Some(name) = &h.name {
                        self.names.insert(name.to_string());
                    }
                }
            }
            _ => {}
        }
        visitor::walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Named(n) => self.target(&n.target),
            Expr::Lambda(l) => {
                if let Some(params) = &l.parameters {
                    for p in params.iter() {
                        self.names.insert(p.name().to_string());
                    }
                }
            }
            Expr::ListComp(_) | Expr::SetComp(_) | Expr::DictComp(_) | Expr::Generator(_) => {
                let generators = match expr {
                    Expr::ListComp(c) => &c.generators,
                    Expr::SetComp(c) => &c.generators,
                    Expr::DictComp(c) => &c.generators,
                    Expr::Generator(c) => &c.generators,
                    _ => unreachable!(),
                };
                for g in generators {
                    self.target(&g.target);
                }
            }
            _ => {}
        }
        visitor::walk_expr(self, expr);
    }

    fn visit_pattern(&mut self, pattern: &'a ast::Pattern) {
        match pattern {
            ast::Pattern::MatchAs(p) => {
                if let Some(n) = &p.name {
                    self.names.insert(n.to_string());
                }
            }
            ast::Pattern::MatchStar(p) => {
                if let Some(n) = &p.name {
                    self.names.insert(n.to_string());
                }
            }
            ast::Pattern::MatchMapping(p) => {
                if let Some(n) = &p.rest {
                    self.names.insert(n.to_string());
                }
            }
            _ => {}
        }
        visitor::walk_pattern(self, pattern);
    }

    fn visit_type_param(&mut self, tp: &'a ast::TypeParam) {
        self.names.insert(tp.name().to_string());
        visitor::walk_type_param(self, tp);
    }
}

/// Runtime reads of [`INJECTED_ONLY`] names. Annotations, type-alias values
/// and type-parameter bounds are skipped: the emitted module never
/// evaluates them eagerly.
struct Reads<'s> {
    skip_functions: &'s HashSet<String>,
    found: Vec<(String, TextRange)>,
}

impl<'a> Visitor<'a> for Reads<'_> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        match stmt {
            Stmt::FunctionDef(f) => {
                for d in &f.decorator_list {
                    self.visit_decorator(d);
                }
                for p in f.parameters.iter_non_variadic_params() {
                    if let Some(default) = &p.default {
                        self.visit_expr(default);
                    }
                }
                if !self.skip_functions.contains(f.name.as_str()) {
                    self.visit_body(&f.body);
                }
            }
            Stmt::AnnAssign(a) => {
                self.visit_expr(&a.target);
                if let Some(value) = &a.value {
                    self.visit_expr(value);
                }
            }
            Stmt::TypeAlias(_) => {}
            Stmt::ClassDef(c) => {
                for d in &c.decorator_list {
                    self.visit_decorator(d);
                }
                if let Some(args) = &c.arguments {
                    for a in args.args.iter() {
                        self.visit_expr(a);
                    }
                    for k in args.keywords.iter() {
                        self.visit_expr(&k.value);
                    }
                }
                self.visit_body(&c.body);
            }
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Name(n) if n.ctx == ExprContext::Load => {
                if INJECTED_ONLY.contains(&n.id.as_str()) {
                    self.found.push((n.id.to_string(), n.range()));
                }
            }
            Expr::Lambda(l) => self.visit_expr(&l.body),
            _ => visitor::walk_expr(self, expr),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(src: &str) -> Vec<String> {
        let module = tyc_syntax::parse_module(src).unwrap().into_syntax();
        unbound_injected_names(&module, &HashSet::new())
            .into_iter()
            .map(|(n, _)| n)
            .collect()
    }

    #[test]
    fn reports_runtime_reads_without_an_import() {
        assert_eq!(scan("print(asyncio)\n"), vec!["asyncio"]);
        // `asyncio.run(...)` gets its import from the lowering.
        assert!(scan("asyncio.run(main())\n").is_empty());
        assert_eq!(
            scan("def f(x: object) -> bool:\n    return isinstance(x, Iterable)\n"),
            vec!["Iterable"]
        );
        // A `Protocol` base gets its import from the lowering.
        assert!(scan("class P(Protocol):\n    pass\n").is_empty());
        assert_eq!(scan("print(Sequence, pure)\n"), vec!["Sequence", "pure"]);
        assert_eq!(scan("x = env('A', 'b')\n"), vec!["env"]);
    }

    #[test]
    fn annotations_imports_and_bindings_are_fine() {
        assert!(
            scan("def f(cb: Callable[[int], int]) -> Iterator[int]:\n    return iter([])\n")
                .is_empty()
        );
        assert!(scan("import asyncio\nasyncio.run(f())\n").is_empty());
        assert!(scan("from collections.abc import Iterable\nprint(Iterable)\n").is_empty());
        assert!(scan("x: Mapping[str, int] = {}\n").is_empty());
        assert!(scan("from typing import *\nprint(Callable)\n").is_empty());
        assert!(scan("def pure(x: int) -> int:\n    return x\nprint(pure(1))\n").is_empty());
    }

    #[test]
    fn comptime_functions_are_skipped() {
        let module =
            tyc_syntax::parse_module("def feature() -> bool:\n    return env('F', '0') == '1'\n")
                .unwrap()
                .into_syntax();
        let skip: HashSet<String> = ["feature".to_owned()].into();
        assert!(unbound_injected_names(&module, &skip).is_empty());
    }
}
