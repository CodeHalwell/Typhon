//! Members of a project class, for `obj.<member>` completion, hover and
//! go-to-definition when `obj` is an instance of (or names) a class the
//! project declares.
//!
//! The receiver's class is read from the syntax alone: a parameter or `let`
//! annotation (`p: Point`, `n: Node?`, `"Node"`), a constructor call on the
//! right-hand side (`let p = Point(1, 2)`), the first parameter of a method
//! (`self`), or the class name itself (`Color.`). Its members are the
//! fields and methods of the class body, the methods of its `impl` /
//! `extend` blocks (preprocessed to `class __typhon_impl_<Name>`), and the
//! members of base classes declared in the same module. Anything else —
//! inferred types, third-party classes, attribute chains — yields `None`, so
//! the caller keeps its previous behaviour.

use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{Expr, ModModule, Operator, Stmt};
use ruff_text_size::Ranged;
use tyc_resolve::{BindingKind, ResolvedModule};

/// Prefix the preprocessor gives the pseudo class an `impl` block becomes.
const IMPL_PREFIX: &str = "__typhon_impl_";

/// How many base classes deep [`class_members`] follows.
const MAX_BASE_DEPTH: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MemberKind {
    Field,
    Method,
    Property,
}

/// One field or method of a class.
#[derive(Debug, Clone)]
pub(crate) struct ClassMember {
    pub name: String,
    pub kind: MemberKind,
    /// Byte range of the member's name in the preprocessed source it was
    /// read from.
    pub span: (usize, usize),
    /// `int` for a field, `def norm(self) -> int` for a method.
    pub detail: String,
}

/// Where the class a receiver refers to is declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClassOrigin {
    /// In the module being edited.
    Local(String),
    /// `from <module> import <name>` (`level` leading dots).
    Imported {
        module: String,
        name: String,
        level: u32,
    },
}

/// The class `receiver` (a bare identifier) refers to at `offset`.
pub(crate) fn receiver_class(
    module: &ModModule,
    resolved: &ResolvedModule,
    receiver: &str,
    offset: usize,
) -> Option<ClassOrigin> {
    if receiver.is_empty() || receiver.contains('.') {
        return None;
    }
    let scope = resolved.scope_at_offset(offset);
    let (binding, _) = resolved.lookup(scope, receiver)?;
    let class_name = match binding.kind {
        // `Point.` / `Color.` — the class itself.
        BindingKind::Class => return class_origin(resolved, scope, receiver),
        BindingKind::Import => {
            let info = binding.import_info.as_ref()?;
            let name = info.member.clone()?;
            return Some(ClassOrigin::Imported {
                module: info.module.clone(),
                name,
                level: info.level,
            });
        }
        BindingKind::Parameter | BindingKind::Value => {
            let mut finder = DeclFinder {
                name: receiver,
                target: binding.span.0,
                cursor: offset,
                classes: Vec::new(),
                found: None,
                method_receiver: None,
            };
            finder.visit_body(&module.body);
            // The resolver gives a method's implicit receiver no declaration
            // site; it is the first parameter of the method around the cursor.
            finder.found.or(finder.method_receiver)?
        }
        _ => return None,
    };
    class_origin(resolved, scope, &class_name)
}

/// Where the class named `name` (as seen from `scope`) is declared.
fn class_origin(
    resolved: &ResolvedModule,
    scope: tyc_resolve::ScopeId,
    name: &str,
) -> Option<ClassOrigin> {
    let (binding, _) = resolved.lookup(scope, name)?;
    match binding.kind {
        BindingKind::Class => Some(ClassOrigin::Local(name.to_owned())),
        BindingKind::Import => {
            let info = binding.import_info.as_ref()?;
            Some(ClassOrigin::Imported {
                module: info.module.clone(),
                name: info.member.clone()?,
                level: info.level,
            })
        }
        _ => None,
    }
}

/// Finds the declaration of `name` that starts at `target` and records the
/// class name its annotation, constructor call or method context gives.
struct DeclFinder<'n> {
    name: &'n str,
    target: usize,
    /// The offset the request is about.
    cursor: usize,
    /// Enclosing class names (impl pseudo classes already unwrapped);
    /// `None` for a function frame.
    classes: Vec<Option<String>>,
    found: Option<String>,
    /// The class of the innermost method around `cursor` whose unannotated
    /// first parameter is `name`.
    method_receiver: Option<String>,
}

impl<'a> Visitor<'a> for DeclFinder<'_> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        if self.found.is_some() {
            return;
        }
        match stmt {
            Stmt::ClassDef(class) => {
                let name = class.name.as_str();
                let name = name.strip_prefix(IMPL_PREFIX).unwrap_or(name);
                self.classes.push(Some(name.to_owned()));
                visitor::walk_body(self, &class.body);
                self.classes.pop();
            }
            Stmt::FunctionDef(func) => {
                let enclosing = self.classes.last().cloned().flatten();
                let positional = func.parameters.posonlyargs.len() + func.parameters.args.len() > 0;
                if let (Some(class), Some(first)) = (&enclosing, func.parameters.iter().next()) {
                    let first = first.as_parameter();
                    let range = func.range();
                    if positional
                        && first.annotation.is_none()
                        && first.name.as_str() == self.name
                        && range.start().to_usize() <= self.cursor
                        && self.cursor <= range.end().to_usize()
                    {
                        self.method_receiver = Some(class.clone());
                    }
                }
                for (i, param) in func.parameters.iter().enumerate() {
                    let param = param.as_parameter();
                    if param.name.as_str() != self.name
                        || param.name.range().start().to_usize() != self.target
                    {
                        continue;
                    }
                    self.found = match &param.annotation {
                        Some(ann) => annotation_class(ann),
                        // The first parameter of a method is the instance.
                        None if i == 0 && positional => enclosing.clone(),
                        None => None,
                    };
                    // Matched the binding: stop whatever the outcome.
                    self.found.get_or_insert_with(String::new);
                    return;
                }
                self.classes.push(None);
                visitor::walk_body(self, &func.body);
                self.classes.pop();
            }
            Stmt::AnnAssign(assign) => {
                if declares(&assign.target, self.name, self.target) {
                    self.found = Some(annotation_class(&assign.annotation).unwrap_or_default());
                    return;
                }
                visitor::walk_stmt(self, stmt);
            }
            Stmt::Assign(assign) => {
                if assign
                    .targets
                    .iter()
                    .any(|t| declares(t, self.name, self.target))
                {
                    let called = match assign.value.as_ref() {
                        Expr::Call(call) => match call.func.as_ref() {
                            Expr::Name(name) => Some(name.id.to_string()),
                            _ => None,
                        },
                        _ => None,
                    };
                    self.found = Some(called.unwrap_or_default());
                    return;
                }
                visitor::walk_stmt(self, stmt);
            }
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    // Declarations live in statements; skipping expressions keeps the walk
    // cheap on large modules.
    fn visit_expr(&mut self, _: &'a Expr) {}
}

/// Whether `target` is the name `name` starting at `offset`.
fn declares(target: &Expr, name: &str, offset: usize) -> bool {
    matches!(target, Expr::Name(n) if n.id.as_str() == name && n.range().start().to_usize() == offset)
}

/// The class an annotation names: `Point`, `Point?` (`Point | None`),
/// `Optional[Point]`, or the string form `"Point"`.
fn annotation_class(ann: &Expr) -> Option<String> {
    match ann {
        Expr::Name(name) => Some(name.id.to_string()),
        Expr::StringLiteral(s) => {
            let text = s.value.to_str().trim();
            let text = text.strip_suffix('?').unwrap_or(text).trim_end();
            let is_ident = !text.is_empty()
                && !text.starts_with(|c: char| c.is_ascii_digit())
                && text.chars().all(|c| c.is_alphanumeric() || c == '_');
            is_ident.then(|| text.to_owned())
        }
        Expr::BinOp(bin) if bin.op == Operator::BitOr => {
            let is_none = |e: &Expr| matches!(e, Expr::NoneLiteral(_));
            match (is_none(&bin.left), is_none(&bin.right)) {
                (false, true) => annotation_class(&bin.left),
                (true, false) => annotation_class(&bin.right),
                _ => None,
            }
        }
        Expr::Subscript(sub) => match sub.value.as_ref() {
            Expr::Name(name) if name.id.as_str() == "Optional" => annotation_class(&sub.slice),
            _ => None,
        },
        _ => None,
    }
}

/// Fields and methods of the top-level class `class` in `module`, its `impl`
/// blocks, and its same-module base classes (nearest first, each name once).
pub(crate) fn class_members(module: &ModModule, source: &str, class: &str) -> Vec<ClassMember> {
    let mut out = Vec::new();
    let mut visited = Vec::new();
    collect(module, source, class, 0, &mut visited, &mut out);
    out
}

fn collect(
    module: &ModModule,
    source: &str,
    class: &str,
    depth: usize,
    visited: &mut Vec<String>,
    out: &mut Vec<ClassMember>,
) {
    if depth > MAX_BASE_DEPTH || visited.iter().any(|v| v == class) {
        return;
    }
    visited.push(class.to_owned());
    let impl_name = format!("{IMPL_PREFIX}{class}");
    let mut bases: Vec<String> = Vec::new();
    for stmt in &module.body {
        let Stmt::ClassDef(def) = stmt else {
            continue;
        };
        let name = def.name.as_str();
        if name == class {
            for base in def.bases() {
                if let Expr::Name(b) = base {
                    bases.push(b.id.to_string());
                }
            }
            body_members(&def.body, source, true, out);
        } else if name == impl_name {
            body_members(&def.body, source, false, out);
        }
    }
    for base in bases {
        collect(module, source, &base, depth + 1, visited, out);
    }
}

fn body_members(body: &[Stmt], source: &str, fields: bool, out: &mut Vec<ClassMember>) {
    let text = |r: ruff_text_size::TextRange| source.get(r.start().to_usize()..r.end().to_usize());
    for stmt in body {
        let (name, range, kind, detail) = match stmt {
            Stmt::AnnAssign(a) if fields => {
                let Expr::Name(n) = a.target.as_ref() else {
                    continue;
                };
                let detail = text(a.annotation.range()).unwrap_or_default().to_owned();
                (n.id.as_str(), n.range(), MemberKind::Field, detail)
            }
            Stmt::Assign(a) if fields => {
                // Enum members and class constants: `RED = enum.auto()`.
                for t in &a.targets {
                    if let Expr::Name(n) = t {
                        push(
                            out,
                            n.id.as_str(),
                            n.range(),
                            MemberKind::Field,
                            String::new(),
                        );
                    }
                }
                continue;
            }
            Stmt::FunctionDef(f) => {
                let property = f.decorator_list.iter().any(|d| {
                    let name = match &d.expression {
                        Expr::Name(n) => n.id.as_str(),
                        Expr::Attribute(a) => a.attr.as_str(),
                        _ => "",
                    };
                    name == "property" || name == "cached_property"
                });
                let returns = f.returns.as_ref().and_then(|r| text(r.range()));
                let detail = if property {
                    returns.unwrap_or_default().to_owned()
                } else {
                    let params = text(f.parameters.range()).unwrap_or("()");
                    match returns {
                        Some(r) => format!("def {}{params} -> {r}", f.name.as_str()),
                        None => format!("def {}{params}", f.name.as_str()),
                    }
                };
                let kind = if property {
                    MemberKind::Property
                } else {
                    MemberKind::Method
                };
                (f.name.as_str(), f.name.range(), kind, detail)
            }
            _ => continue,
        };
        push(out, name, range, kind, detail);
    }
}

fn push(
    out: &mut Vec<ClassMember>,
    name: &str,
    range: ruff_text_size::TextRange,
    kind: MemberKind,
    detail: String,
) {
    if name.starts_with("__") || out.iter().any(|m| m.name == name) {
        return;
    }
    out.push(ClassMember {
        name: name.to_owned(),
        kind,
        span: (range.start().to_usize(), range.end().to_usize()),
        detail,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(src: &str) -> (String, ModModule, ResolvedModule) {
        let prep = tyc_syntax::preprocess::expand_and_preprocess_mapped(src, false);
        let text = prep.python_source;
        let module = tyc_syntax::parse_module(&text).unwrap().into_syntax();
        let (resolved, _) = tyc_resolve::resolve_module("<t>".to_owned(), &text, &module);
        (text, module, resolved)
    }

    fn names(members: &[ClassMember]) -> Vec<&str> {
        members.iter().map(|m| m.name.as_str()).collect()
    }

    const SRC: &str = "class Base:\n    id: int\n\nimpl Base:\n    def ident(self) -> int:\n        return self.id\n\nclass Point(Base):\n    x: int\n    y: int\n\nimpl Point:\n    def norm(self) -> int:\n        return self.x\n\n    @property\n    def sum(self) -> int:\n        return self.x + self.y\n\ndef f(p: Point, q: Point?, r: \"Point\") -> int:\n    let a: Point = Point(1, 2, 3)\n    let b = Point(1, 2, 3)\n    return p.x + q.y + r.x + a.x + b.x\n";

    #[test]
    fn receivers_resolve_to_their_class() {
        let (text, module, resolved) = setup(SRC);
        let at = |needle: &str| text.rfind(needle).unwrap();
        let offset = at("return p.x") + "return p.".len();
        for recv in ["p", "q", "r", "a", "b"] {
            assert_eq!(
                receiver_class(&module, &resolved, recv, offset),
                Some(ClassOrigin::Local("Point".into())),
                "receiver {recv}"
            );
        }
        let in_impl = at("self.x") + 5;
        assert_eq!(
            receiver_class(&module, &resolved, "self", in_impl),
            Some(ClassOrigin::Local("Point".into()))
        );
        assert_eq!(
            receiver_class(&module, &resolved, "Point", in_impl),
            Some(ClassOrigin::Local("Point".into()))
        );
    }

    #[test]
    fn members_cover_fields_impl_methods_and_bases() {
        let (text, module, _) = setup(SRC);
        let members = class_members(&module, &text, "Point");
        assert_eq!(names(&members), ["x", "y", "norm", "sum", "id", "ident"]);
        let norm = members.iter().find(|m| m.name == "norm").unwrap();
        assert_eq!(norm.kind, MemberKind::Method);
        assert_eq!(norm.detail, "def norm(self) -> int");
        assert_eq!(&text[norm.span.0..norm.span.1], "norm");
        let sum = members.iter().find(|m| m.name == "sum").unwrap();
        assert_eq!(sum.kind, MemberKind::Property);
        assert_eq!(members[0].detail, "int");
    }

    #[test]
    fn unknown_receivers_yield_none() {
        let src = "def f(n: int, m) -> int:\n    let k = compute()\n    return n.x + m.x + k.x\n\ndef compute() -> int:\n    return 1\n";
        let (text, module, resolved) = setup(src);
        let off = text.rfind("k.x").unwrap() + 2;
        for recv in ["n", "m", "k", "missing"] {
            assert_eq!(
                receiver_class(&module, &resolved, recv, off),
                None,
                "{recv}"
            );
        }
    }

    #[test]
    fn enum_members_and_imported_classes() {
        let src = "from shapes import Shape\n\nenum Color:\n    RED\n    GREEN\n\ndef f(s: Shape) -> None:\n    print(Color.RED, s)\n";
        let (text, module, resolved) = setup(src);
        let off = text.rfind("Color.RED").unwrap() + 6;
        assert_eq!(
            receiver_class(&module, &resolved, "Color", off),
            Some(ClassOrigin::Local("Color".into()))
        );
        assert_eq!(
            names(&class_members(&module, &text, "Color")),
            ["RED", "GREEN"]
        );
        assert_eq!(
            receiver_class(&module, &resolved, "s", off),
            Some(ClassOrigin::Imported {
                module: "shapes".into(),
                name: "Shape".into(),
                level: 0
            })
        );
    }
}
