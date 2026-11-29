//! Diagnostic infrastructure for the Typhon compiler.
//!
//! Every compiler error or warning is represented as a [`TycError`] that
//! implements [`miette::Diagnostic`], giving rich source-span rendering in
//! the terminal.

use miette::{Diagnostic, NamedSource, SourceOffset, SourceSpan};
use thiserror::Error;

/// A Typhon compiler error with source-location information.
#[derive(Debug, Clone, Error, Diagnostic)]
pub enum TycError {
    /// The source file could not be read.
    #[error("could not read file '{path}': {cause}")]
    #[diagnostic(
        code(tyc::io),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/io.md"),
        help("check that the file exists and is readable")
    )]
    Io { path: String, cause: String },

    /// The source file could not be parsed as a valid Typhon/Python program.
    ///
    /// The optional `suggestion` field is populated by [`TycError::parse`]
    /// when the underlying Python parser message matches a known
    /// Typhon-specific construct (multi-line `|>` chain without parens,
    /// `freeze let` inside a function, …). Those constructs go through
    /// the preprocess pipeline before the parser sees them, so the raw
    /// parser message ("Unexpected indentation", "Simple statements must
    /// be separated by newlines or semicolons") is meaningless to a
    /// Typhon user. The hint redirects them to the correct form.
    /// FINDINGS #34, #35.
    #[error("parse error in '{path}'")]
    #[diagnostic(
        code(tyc::parse),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/parse.md")
    )]
    Parse {
        path: String,
        message: String,
        #[help]
        suggestion: Option<String>,
        #[source_code]
        src: NamedSource<String>,
        #[label("{message}")]
        span: SourceSpan,
    },

    /// A `let` binding was re-assigned after its declaration.
    #[error("cannot assign to immutable binding '{name}'")]
    #[diagnostic(
        code(tyc::immutable_assign),
        url(
            "https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/immutable_assign.md"
        ),
        help("change `let` to `mut` if you need a mutable binding")
    )]
    ImmutableAssign {
        name: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("first declared here")]
        declaration: SourceSpan,
        #[label("illegal re-assignment here")]
        assignment: SourceSpan,
    },

    /// A `case Foo(name):` pattern binds a name that already exists as
    /// an immutable `let` in an enclosing scope. Python semantics make
    /// the pattern binding a real rebinding (visible after the `match`),
    /// so under Rule 2 it would trip `tyc::immutable_assign` — but
    /// Rust/OCaml/Scala programmers reach for pattern captures
    /// reflexively and `change \`let\` to \`mut\`` is the wrong advice
    /// (the user wants a fresh binding, not a mutation site). This
    /// diagnostic surfaces the same shape with rename-the-capture as
    /// the actionable hint. FINDINGS O10.
    #[error("pattern capture `{name}` shadows an outer immutable `let {name}`")]
    #[diagnostic(
        code(tyc::pattern_shadows_outer),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/pattern_shadows_outer.md"),
        help("rename the pattern capture (e.g. `case Wrap({name}_inner):`) — pattern bindings are real rebindings under Python's `match` semantics, so reusing an outer immutable name is rejected. If you genuinely want to overwrite the outer binding, change its declaration to `mut`.")
    )]
    PatternShadowsOuter {
        name: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("outer `let` declared here")]
        declaration: SourceSpan,
        #[label("pattern capture here")]
        capture: SourceSpan,
    },

    /// A field on a `frozen` class was assigned outside the constructor.
    #[error("cannot assign to field '{field}' on frozen class `{class}`")]
    #[diagnostic(
        code(tyc::frozen_assign),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/frozen_assign.md"),
        help("`frozen` classes are immutable. Construct a new `{class}` with the desired values instead of mutating in place.")
    )]
    FrozenAssign {
        class: String,
        field: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("assignment to frozen field")]
        span: SourceSpan,
    },

    /// An instance constructed via `X.__new__(X)` or
    /// `object.__new__(X)` (bypassing the auto-generated `__init__`)
    /// escapes — returned, passed as an argument — without every
    /// required field having been assigned. Without this check, the
    /// emitted Python would crash with `AttributeError` the first
    /// time the missing field is read.
    #[error("instance of `{class}` escapes without all required fields set; missing: {missing}")]
    #[diagnostic(
        code(tyc::missing_field_init),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/missing_field_init.md"),
        help("either assign every required field (`{first_missing} = …`) before this point, or use the normal `{class}(...)` constructor which enforces field initialisation at compile time.")
    )]
    MissingFieldInit {
        class: String,
        missing: String,
        first_missing: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("instance escapes here with uninitialised field(s)")]
        span: SourceSpan,
    },

    /// A name is used but never declared in any enclosing scope.
    #[error("cannot find '{name}' in scope")]
    #[diagnostic(
        code(tyc::unknown_name),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/unknown_name.md"),
        help("declare '{name}' with `let` or `mut`, or import it from a module")
    )]
    UnknownName {
        name: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("not found in scope")]
        span: SourceSpan,
    },

    /// `self` was referenced outside an `impl ClassName:` method body.
    /// Distinct from the generic `tyc::unknown_name` so the help text can
    /// point users at the right shape (per Typhon Rule 4: methods take
    /// explicit `self`, free functions cannot).
    #[error("cannot find 'self' in scope")]
    #[diagnostic(
        code(tyc::self_outside_impl),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/self_outside_impl.md"),
        help("`self` is only available inside `impl ClassName:` method bodies. Move this function under an `impl` block, or replace `self` with an explicit parameter.")
    )]
    SelfOutsideImpl {
        #[source_code]
        src: NamedSource<String>,
        #[label("`self` is only valid inside an `impl` method body")]
        span: SourceSpan,
    },

    /// `from typing import TypeVar` is rejected — Typhon uses PEP 695
    /// type-parameter syntax (`def f[T](x: T) -> T:`) and the
    /// `TypeVar(...)` constructor is not a supported value.
    #[error("`from typing import TypeVar` is not supported in Typhon")]
    #[diagnostic(
        code(tyc::typevar_import_rejected),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/typevar_import_rejected.md"),
        help("Use PEP 695 syntax instead: `def f[T](x: T) -> T:` and `class Box[T]:` declare type parameters directly, no `TypeVar(...)` call needed.")
    )]
    TypeVarImportRejected {
        #[source_code]
        src: NamedSource<String>,
        #[label("remove this import and use `[T]` parameter syntax instead")]
        span: SourceSpan,
    },

    /// Importing a deprecated capitalised collection alias from `typing`
    /// (`List`, `Dict`, `Tuple`, `Set`, `FrozenSet`, `Type`) — Typhon prefers
    /// the built-in lowercase forms (PEP 585) for consistency with the rest
    /// of the language.
    /// Always reported as a warning: `typing.List` still works at runtime.
    #[error("`from typing import {name}` is deprecated in Typhon")]
    #[diagnostic(
        severity(Warning),
        code(tyc::typing_alias_deprecated),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/typing_alias_deprecated.md"),
        help("Use the built-in lowercase `{lower}` instead — `{lower}[T]` works directly without importing anything.")
    )]
    TypingAliasDeprecated {
        name: String,
        lower: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("prefer `{lower}` over `typing.{name}`")]
        span: SourceSpan,
    },

    /// A call to (or, for a property, a read of) an API marked deprecated
    /// with PEP 702's `@deprecated("...")` — `warnings.deprecated` or
    /// `typing_extensions.deprecated` — in a dependency (seen through venv
    /// introspection) or in `.ty` source. Always a warning: the API still
    /// works, and CPython only emits a `DeprecationWarning` at runtime.
    #[error("`{what}` is deprecated: {message}")]
    #[diagnostic(
        severity(Warning),
        code(tyc::deprecated),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/deprecated.md"),
        help(
            "The API's own deprecation message is quoted above; it usually names the replacement."
        )
    )]
    Deprecated {
        what: String,
        message: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("deprecated")]
        span: SourceSpan,
    },

    /// A call site passed a keyword argument whose name doesn't match
    /// any of the callee's parameters (positional or keyword-only) and
    /// the callee has no `**kwargs`. Distinct from `tyc::arg_count`
    /// because the user's mistake is a typo, not a count error.
    #[error("unknown keyword argument '{kwarg}' to `{fn_name}`")]
    #[diagnostic(
        code(tyc::unknown_kwarg),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/unknown_kwarg.md")
    )]
    UnknownKwarg {
        fn_name: String,
        kwarg: String,
        /// Pre-formatted help string. When a similar parameter name was
        /// found this reads "did you mean `<candidate>`?"; otherwise it
        /// lists every accepted parameter name.
        #[help]
        suggestion: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("not a parameter of `{fn_name}`")]
        span: SourceSpan,
    },

    /// A function declared with a non-`None` return type has at least
    /// one execution path that reaches the end of the body without
    /// `return` / `raise`. Equivalent to mypy's `missing-return`.
    #[error("function `{fn_name}` is missing a return on some paths (declared `-> {ret_type}`)")]
    #[diagnostic(
        code(tyc::missing_return),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/missing_return.md"),
        help("Add an explicit `return <{ret_type}>` (or `raise`) on every path, or widen the return type to `{ret_type} | None` / `None` if the function intentionally returns nothing.")
    )]
    MissingReturn {
        fn_name: String,
        ret_type: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("this function may fall off the end without a return value")]
        span: SourceSpan,
    },

    /// `let NAME: T` (or `mut NAME: T`) was written without an
    /// initialiser. Typhon requires every binding to have a value at
    /// declaration — the Rust-style "declare-then-assign-later" shape
    /// produces a confusing `tyc::immutable_assign` on the next
    /// assignment, so this dedicated diagnostic fires earlier.
    #[error("`{keyword} {name}: {annotation}` is missing an initialiser")]
    #[diagnostic(
        code(tyc::missing_initialiser),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/missing_initialiser.md"),
        help("Typhon bindings must be initialised at the point of declaration. Write `{keyword} {name}: {annotation} = <expr>` instead.")
    )]
    MissingInitialiser {
        keyword: String,
        name: String,
        annotation: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("missing `= <expr>` here")]
        span: SourceSpan,
    },

    /// A bare collection annotation (`list`, `dict`, `tuple`, `set`,
    /// `frozenset`) appears without element-type parameters. Per
    /// Typhon Rule 1 / `[strictness] no-implicit-any = true` (the
    /// default), every container annotation should spell out its
    /// element types.
    #[error("bare `{kind}` annotation has implicit `Any` element type")]
    #[diagnostic(
        code(tyc::implicit_any),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/implicit_any.md"),
        help("Spell out the element type so readers can see what the collection holds: `{kind}[<element-type>]`. For dicts use `dict[K, V]`; for tuples use `tuple[A, B, ...]` or `tuple[T, ...]` for a homogeneous tuple.")
    )]
    ImplicitAny {
        kind: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("missing `[<element type>]`")]
        span: SourceSpan,
    },

    /// A second `let`/`mut` binding tries to shadow an outer binding
    /// of the same name in the same function. Python's name scoping
    /// is function-level, so what looks like block-scoped shadowing
    /// actually rebinds the outer name — Typhon rejects this rather
    /// than silently accepting a confusing capture.
    #[error("cannot shadow `{name}` — Typhon names are function-scoped")]
    #[diagnostic(
        code(tyc::no_block_shadow),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/no_block_shadow.md"),
        help("Python doesn't have block scope, so a `let {name}: ...` inside a nested block would still rebind the outer `{name}`. Pick a different name, or remove the keyword to reuse the outer binding (if it's `mut`).")
    )]
    NoBlockShadow {
        name: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("first declared here")]
        decl_span: SourceSpan,
        #[label("re-declaration would shadow the outer binding")]
        span: SourceSpan,
    },

    /// A value of one type was used where another type was expected.
    ///
    /// The `#[help]` slot carries the suggestion, computed at construction
    /// time so it can adapt to the concrete shape of `expected` /
    /// `actual`. The default phrasing ("change the value or widen the
    /// annotation to `T | U`") is sound but unhelpful for the common
    /// invariant-collection case — `list[Dog]` flowing into a
    /// `list[Animal]` parameter shouldn't suggest `list[Animal] |
    /// list[Dog]`, it should suggest `Sequence[Animal]` (the covariant
    /// read-only view) or rebinding the source as `list[Animal]`.
    /// FINDINGS #37.
    #[error("type mismatch: expected `{expected}`, found `{actual}`")]
    #[diagnostic(
        code(tyc::type_mismatch),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/type_mismatch.md")
    )]
    TypeMismatch {
        expected: String,
        actual: String,
        #[help]
        suggestion: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("expected `{expected}`")]
        span: SourceSpan,
    },

    /// A reassignment supplied a value whose type doesn't match the
    /// binding's declared type. Distinct from [`TycError::TypeMismatch`]
    /// so the diagnostic can point at the original declaration site and
    /// explain `mut`'s semantics — `mut` allows new *values* of the same
    /// type, not a re-declaration with a new type. Without this variant
    /// users routinely interpret the bare "type mismatch" as a bug,
    /// since they wrote a literal `mut name = …` and (reasonably)
    /// expected that to behave like a fresh declaration.
    ///
    /// The labels are kept terse on purpose: miette renders one
    /// connector per labelled span, and verbose label text quickly
    /// turns a two-site diagnostic into a wall of branches on narrow
    /// terminals. The redundant information (binding name, declared
    /// type) lives in the headline message; the labels only carry
    /// what's unique to each anchor.
    #[error("cannot assign `{actual}` to `{name}: {expected}`")]
    #[diagnostic(
        code(tyc::type_mismatch),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/type_mismatch.md"),
        help("`mut` only permits new values of the declared type. Use a different name to bind type `{actual}`.")
    )]
    TypeReassignMismatch {
        name: String,
        expected: String,
        actual: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("`{actual}`")]
        span: SourceSpan,
        #[label("declared here")]
        decl_span: SourceSpan,
    },

    /// A binary operator was applied to operands whose types are
    /// incompatible per Python's runtime semantics — e.g. `str + int`
    /// or `list + dict`. The check is conservative: it fires only on
    /// clearly-wrong pairs whose operand types are both fully known and
    /// neither side is a user-defined `class` (which might define a
    /// custom `__add__` / `__mul__` / etc.).
    #[error("unsupported operand types for `{op}`: `{lhs}` and `{rhs}`")]
    #[diagnostic(
        code(tyc::operator_type_mismatch),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/operator_type_mismatch.md"),
        help("use operands supported by this operator; for class ordering, define the comparison methods or enable dataclass order=True")
    )]
    OperatorTypeMismatch {
        op: String,
        lhs: String,
        rhs: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("operator `{op}` does not apply to `{lhs}` and `{rhs}`")]
        span: SourceSpan,
    },

    /// A class statement whose base list CPython rejects when the class is
    /// created: a base not defined yet at that point (the class itself, or
    /// a class further down the module), a base listed twice, bases with no
    /// consistent method resolution order, or a literal in place of a class.
    #[error("class `{class}` cannot be created: {reason}")]
    #[diagnostic(
        code(tyc::invalid_class_bases),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/invalid_class_bases.md"),
        help("{help}")
    )]
    InvalidClassBases {
        class: String,
        reason: String,
        help: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("here")]
        span: SourceSpan,
    },

    /// A tuple of known length unpacked into a different number of
    /// targets: `let (a, b) = (1, 2, 3)`, or `for a, b in triples:`.
    /// CPython raises `ValueError` on the unpack whenever it runs.
    #[error("cannot unpack a tuple of {arity} element(s) into {targets}")]
    #[diagnostic(
        code(tyc::unpack_arity),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/unpack_arity.md"),
        help("give one target per element, or collect the rest with a starred target (`a, *rest = ...`)")
    )]
    UnpackArity {
        arity: usize,
        targets: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("{targets} here")]
        span: SourceSpan,
    },

    /// A constant integer index into a fixed-arity tuple is out of
    /// range — the tuple type carries its element count statically so
    /// the lookup can be flagged at type-check time. FINDINGS R3.10.
    #[error("tuple has {arity} element(s); index {index} is out of range")]
    #[diagnostic(
        code(tyc::tuple_index_out_of_range),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/tuple_index_out_of_range.md"),
        help("use an index in `0..{arity}` (or `-{arity}..0` for negative indexing)")
    )]
    TupleIndexOutOfRange {
        arity: usize,
        index: i64,
        #[source_code]
        src: NamedSource<String>,
        #[label("index `{index}` is out of range for `tuple` of arity {arity}")]
        span: SourceSpan,
    },

    /// A nullable value (`T | None`) was used in a position requiring `T`.
    ///
    /// The three rendered strings are precomputed by the constructors so the
    /// same code covers both shapes: the ordinary `T | None` value (guard it
    /// and narrow) and a value that is *always* `None` — `None.attr`, or the
    /// result of a `-> None` function used as a receiver — for which "guard
    /// it" would be misleading advice.
    #[error("{headline}")]
    #[diagnostic(
        code(tyc::nullable_use),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/nullable_use.md"),
        help("{advice}")
    )]
    NullableUse {
        headline: String,
        advice: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("{note}")]
        span: SourceSpan,
        note: String,
    },

    /// A returned or propagated Err value does not match the enclosing
    /// Result error type. This covers plain returns and `?` boundaries.
    #[error("`Err[{actual_err}]` does not match declared `Result[_, {expected_err}]`")]
    #[diagnostic(
        code(tyc::result_error_mismatch),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/result_error_mismatch.md"),
        help("return or propagate an `Err` with the declared error type; convert the value with a `match` or change the result signature")
    )]
    ResultErrorMismatch {
        expected_err: String,
        actual_err: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("error type does not match the enclosing function's `Result`")]
        span: SourceSpan,
    },

    /// A function was called with the wrong number of positional arguments.
    ///
    /// Special-case: when `expected == actual` the literal "expected N,
    /// got N" reads as a self-contradiction. This shape appears when the
    /// upstream type-checker bumps `expected` to include keyword-only
    /// parameters (so the count comparison passes if you sum
    /// positional + kw-only) but the user passed every argument
    /// positionally. The diagnostic rephrases for that case via the
    /// `#[help]` slot so the user sees "pass them by name" instead of
    /// "expected 2, got 2". FINDINGS #36.
    #[error("wrong number of arguments to `{name}`: expected {expected}, got {actual}")]
    #[diagnostic(
        code(tyc::arg_count),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/arg_count.md")
    )]
    WrongArgCount {
        name: String,
        expected: usize,
        actual: usize,
        /// Optional help string populated by the constructor when the
        /// count-equal case fires. `Some("function `f` declares some
        /// parameters as keyword-only; pass them by name (e.g.
        /// `f(a=1, b=2)`)")` for kw-only mismatch; `None` otherwise so
        /// miette skips the help block.
        #[help]
        suggestion: Option<String>,
        #[source_code]
        src: NamedSource<String>,
        #[label("called with {actual} argument(s) here")]
        span: SourceSpan,
    },

    /// A function or constructor was called without filling a required
    /// parameter — the caller can name *which* argument is missing,
    /// unlike [`WrongArgCount`] which only reports counts. Surfaces
    /// the field name in the error message so the fix is immediate
    /// ("add `client=...`" rather than "expected 1, got 4 — but the
    /// 4 you gave are all fine, you just missed the one required
    /// one").
    #[error("missing required argument{plural} to `{name}`: {missing_list}")]
    #[diagnostic(
        code(tyc::missing_argument),
        url(
            "https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/missing_argument.md"
        ),
        help("supply {missing_list} when calling `{name}`")
    )]
    MissingArgument {
        name: String,
        /// Names of the required parameters that weren't supplied,
        /// in declaration order. Always non-empty when this variant
        /// fires.
        missing: Vec<String>,
        /// Pre-rendered comma-separated list (with backticks) for
        /// inclusion in `#[error]` / `#[help]`. Built once at
        /// construction so the `Display` impl stays straightforward.
        missing_list: String,
        /// `""` for one missing name, `"s"` for many — drops the
        /// plural conditional out of the format string.
        plural: &'static str,
        #[source_code]
        src: NamedSource<String>,
        #[label("missing here")]
        span: SourceSpan,
    },

    /// Something that is not callable was called.
    #[error("`{typ}` is not callable")]
    #[diagnostic(
        code(tyc::not_callable),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/not_callable.md")
    )]
    NotCallable {
        typ: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("this value is not a function")]
        span: SourceSpan,
    },

    /// A function uses `yield` (or `yield from`) but its declared
    /// return type isn't iterator-shaped. Calling it returns a
    /// generator object at runtime, not the declared type. FINDINGS #51.
    #[error("`{fn_name}` contains `yield` so it returns a generator, not `{returned}`")]
    #[diagnostic(
        code(tyc::generator_return_type),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/generator_return_type.md"),
        help(
            "annotate the return type as `Iterator[T]` / `Generator[T, S, R]` (or `AsyncIterator[T]` / `AsyncGenerator[T, S]` for `async def`)"
        )
    )]
    GeneratorReturnType {
        fn_name: String,
        returned: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("declared return type here")]
        span: SourceSpan,
    },

    /// A `class` body declared `__init__` directly. Typhon generates
    /// the constructor from the field annotations, so writing one
    /// manually conflicts with the emitted dataclass / model. Use
    /// field defaults or a free factory function instead. FINDINGS #50.
    #[error("`{class_name}.__init__` cannot be defined — the constructor is generated from the class fields")]
    #[diagnostic(
        code(tyc::manual_init),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/manual_init.md"),
        help(
            "remove `__init__`; set per-field defaults on the class or write a free factory function"
        )
    )]
    ManualInit {
        class_name: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("declared __init__ here")]
        span: SourceSpan,
    },

    /// A `class` body declared a field without a default value after
    /// one that has a default. The emitted `@dataclass(slots=True)`
    /// generates `__init__` in declaration order, and Python's
    /// signature rules forbid a positional parameter without a
    /// default following one with a default — without this check, the
    /// class definition would blow up at *import* time with a
    /// `TypeError: non-default argument 'X' follows default argument
    /// 'Y'`. Mirrors how the parser already rejects the same shape on
    /// free functions, so the rule is consistent across both surface
    /// forms (R3-11).
    #[error("class `{class_name}` field `{non_default}` (no default) is declared after `{prior_default}` (has a default)")]
    #[diagnostic(
        code(tyc::field_default_ordering),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/field_default_ordering.md"),
        help("move every field without a default above every field with one — the generated `__init__` follows Python's rule that non-default parameters precede default ones, otherwise the class fails to construct at import time")
    )]
    FieldDefaultOrdering {
        class_name: String,
        non_default: String,
        prior_default: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("non-default field declared after a defaulted field")]
        span: SourceSpan,
    },

    /// A sync function called an `async def` without awaiting it. The
    /// expression's value is a coroutine, not the function's declared
    /// return type — and Python's runtime emits "coroutine was never
    /// awaited" warnings for these. FINDINGS #49.
    #[error("missing `await` on async call to `{callee}`")]
    #[diagnostic(
        code(tyc::missing_await),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/missing_await.md"),
        help(
            "wrap the call in `await` (and make the caller `async`), or call `asyncio.run(...)` if you are at the top level"
        )
    )]
    MissingAwait {
        callee: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("this call returns a coroutine — `await` it")]
        span: SourceSpan,
    },

    /// A `match` on a closed subject — a sealed union, an enum, `Result`,
    /// `T?`, `bool` or a literal union — does not cover every value and has
    /// no wildcard arm. `subject` is already phrased ("sealed union
    /// `Shape`", "enum `Color`", "`bool`"): only a real sealed union is
    /// called one.
    #[error("non-exhaustive `match` on {subject}: missing {noun} {missing}")]
    #[diagnostic(
        code(tyc::non_exhaustive_match),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/non_exhaustive_match.md")
    )]
    NonExhaustiveMatch {
        subject: String,
        noun: &'static str,
        missing: String,
        #[help]
        help: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("match is not exhaustive")]
        span: SourceSpan,
    },

    /// A `type` alias used where Python needs a class: a `match` class
    /// pattern (`case Poly():`) or `isinstance`'s second argument. A PEP 695
    /// alias is a `TypeAliasType`, so both raise `TypeError` at runtime.
    #[error("`{alias}` is a type alias, not a class: {form} raises `TypeError` at runtime")]
    #[diagnostic(
        code(tyc::alias_not_a_class),
        url(
            "https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/alias_not_a_class.md"
        ),
        help("{fix}")
    )]
    AliasNotAClass {
        alias: String,
        form: String,
        fix: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("a type alias, not a class")]
        span: SourceSpan,
    },

    /// A `comptime` binding could not be evaluated at build time.
    #[error("comptime evaluation failed for '{name}': {message}")]
    #[diagnostic(
        code(tyc::comptime),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/comptime.md"),
        help("comptime expressions support: int/float/str/bool literals, list/tuple/dict literals, arithmetic, comparisons, boolean ops (and/or/not), ternaries (`x if c else y`), env(\"NAME\"[, \"default\"]), int()/str()/float()/len(), pure str methods (upper, lower, strip, lstrip, rstrip, replace, startswith, endswith, split), and calls to user-defined `comptime def` functions")
    )]
    Comptime { name: String, message: String },

    /// [`TycError::Comptime`] anchored at the binding whose initialiser
    /// failed (or, for a missing initialiser, the binding itself).
    #[error("comptime evaluation failed for '{name}': {message}")]
    #[diagnostic(
        code(tyc::comptime),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/comptime.md"),
        help("comptime expressions support: int/float/str/bool literals, list/tuple/dict literals, arithmetic, comparisons, boolean ops (and/or/not), ternaries (`x if c else y`), env(\"NAME\"[, \"default\"]), int()/str()/float()/len(), pure str methods (upper, lower, strip, lstrip, rstrip, replace, startswith, endswith, split), and calls to user-defined `comptime def` functions")
    )]
    ComptimeAt {
        name: String,
        message: String,
        label: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("{label}")]
        span: SourceSpan,
    },

    /// Generic error with a human-readable message (used during early phases).
    #[error("{message}")]
    #[diagnostic(
        code(tyc::generic),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/generic.md")
    )]
    Generic { message: String },

    /// [`TycError::Generic`] at a source location (same code). Used where a
    /// check has no dedicated diagnostic but does know where the problem is
    /// — an item assignment into an immutable container — so the report is
    /// not filed under "(no location)".
    #[error("{message}")]
    #[diagnostic(
        code(tyc::generic),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/generic.md")
    )]
    GenericAt {
        message: String,
        label: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("{label}")]
        span: SourceSpan,
    },

    /// The `?` error-propagation operator was used in a position where
    /// it cannot lower correctly. Two common reasons: (a) the enclosing
    /// function doesn't return `Result[T, E]`, or (b) the `?` sits
    /// inside a comprehension (the lowering can't hoist a short-circuit
    /// out of a comprehension's local scope). The error `message` is
    /// case-specific; the static help text below covers both.
    #[error("{message}")]
    #[diagnostic(
        code(tyc::invalid_question_op),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/invalid_question_op.md"),
        help("the `?` operator must appear inside a function whose return type is `Result[T, E]`, AND it must not appear inside a comprehension. Rewrite a comprehension as an explicit `for`-loop, or move the `?` call out into a `let` binding before the comprehension.")
    )]
    InvalidQuestionOp {
        message: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("invalid use of `?` here")]
        span: SourceSpan,
    },

    /// An imported name is never used in the module.
    ///
    /// Default severity is **warn** — almost every linter treats unused
    /// imports as a stylistic nit rather than a hard error, and bare
    /// `tyc check` should match that expectation. Codebases that want to
    /// keep their imports rigorously pruned can flip `[strictness]
    /// unused-import = "error"` in `typhon.toml` to promote the
    /// diagnostic back into an error via
    /// [`crate::commands::util::apply_strictness`]. FINDINGS #41.
    #[error("imported name '{name}' is never used")]
    #[diagnostic(
        severity(Warning),
        code(tyc::unused_import),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/unused_import.md"),
        help("remove the import, or prefix it with `_` if it is intentionally unused")
    )]
    UnusedImport {
        name: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("imported here but never used")]
        span: SourceSpan,
    },

    /// A `lazy` construct was used in an unsupported form.
    #[error("{message}")]
    #[diagnostic(
        code(tyc::lazy_usage),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/lazy_usage.md"),
        help("`lazy` supports `lazy import name = module` and `lazy let NAME: T = expr` only")
    )]
    LazyUsage {
        message: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("unsupported lazy form here")]
        span: SourceSpan,
    },

    /// Syntax the project's `[python] target` cannot parse, such as a
    /// 3.15-only unpacking comprehension on a 3.13 target. The emitted `.py`
    /// would fail to compile on that interpreter.
    #[error("{message}")]
    #[diagnostic(
        code(tyc::requires_newer_python),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/requires_newer_python.md"),
        help("raise `[python] target` in typhon.toml to a version that has it, or rewrite the code without it")
    )]
    RequiresNewerPython {
        message: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("needs a newer Python than the project targets")]
        span: SourceSpan,
    },

    /// A user name in the compiler's own `__typhon_` namespace.
    #[error("`{name}` is in the `__typhon_` namespace, which is reserved for names the compiler generates")]
    #[diagnostic(
        code(tyc::reserved_name),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/reserved_name.md"),
        help("rename it — the compiler emits helpers and temporaries under this prefix (`__typhon_checked_cast__`, `__typhon_freeze__`, …), and a user binding of the same name silently replaces them")
    )]
    ReservedName {
        name: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("reserved prefix")]
        span: SourceSpan,
    },

    /// A character that makes source read differently from how it compiles.
    #[error("{what}")]
    #[diagnostic(
        severity(Warning),
        code(tyc::hidden_source_character),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/hidden_source_character.md"),
        help("delete the character; if a string genuinely needs it, write it as an escape (`\\u202e`, `\\r`) so it is visible in the source")
    )]
    HiddenSourceCharacter {
        what: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("here")]
        span: SourceSpan,
    },

    /// A `freeze let` value is (or holds) an instance of a `frozen` class
    /// with a field of a mutable container type. `deep_freeze` keeps such
    /// an instance as it is, so that field's list / dict / set is still
    /// mutable through the frozen binding.
    #[error("`freeze let {name}` does not freeze `{field}`: field `{field}: {ty}` of frozen class `{class}` stays mutable")]
    #[diagnostic(
        severity(Warning),
        code(tyc::freeze_shallow_field),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/freeze_shallow_field.md"),
        help("`freeze let` keeps an instance of a `frozen` class as it is, so the list, dict or set in `{field}` can still be changed; declare the field with an immutable type (`tuple[T, ...]`, `frozenset[T]`, `Mapping[K, V]`) and build it from one")
    )]
    FreezeShallowField {
        name: String,
        field: String,
        ty: String,
        class: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("this value's `{field}` stays mutable")]
        span: SourceSpan,
    },

    /// An `extend` declaration named a Python built-in type.
    #[error("{message}")]
    #[diagnostic(
        code(tyc::extend_builtin),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/extend_builtin.md"),
        help("Python's built-in types cannot be modified at runtime; wrap the value in a user-defined class or expose a free function")
    )]
    ExtendBuiltin {
        message: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("cannot extend a built-in type")]
        span: SourceSpan,
    },

    /// A project `.ty` module's filename matches a Python stdlib module name
    /// (`types`, `ast`, `string`, `io`, `json`, …). When the build output
    /// directory is on `sys.path` (as it is for the default `python
    /// build/main.py` entry point), a transitive stdlib import will resolve
    /// to the project module instead of the standard library and the user
    /// will see a baffling `ImportError` or `AttributeError` blamed on an
    /// innocent stdlib package. R2-4 in apps-feedback.
    ///
    /// Default severity is **warn** — the file still compiles; the user
    /// just needs to know that running the emitted Python may break. Rename
    /// the file (e.g. `lang_types.ty`, `lang_ast.ty`) to silence.
    #[error("module name `{name}` shadows the Python stdlib module of the same name")]
    #[diagnostic(
        severity(Warning),
        code(tyc::stdlib_module_shadow),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/stdlib_module_shadow.md"),
        help(
            "the emitted `build/{name}.py` will be on `sys.path` and \
             intercept transitive `import {name}` from other stdlib modules, \
             producing surprising `ImportError`s — rename the file to \
             something stdlib-disjoint (e.g. `lang_{name}.ty`)"
        )
    )]
    StdlibModuleShadow {
        name: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("module name shadows the stdlib")]
        span: SourceSpan,
    },

    /// A binding declared inside an `unsafe:` block flows into a
    /// concretely-typed `return` site without being re-asserted (cast
    /// or re-annotated). Rule 5 in the Typhon language spec: an unsafe
    /// value carries `Unknown` and must cross the safety boundary
    /// via a deliberate re-typing.  O14 / FINDINGS #107.
    #[error(
        "`{name}` was introduced inside `unsafe:` and escapes into a concrete `{return_ty}` return"
    )]
    #[diagnostic(
        code(tyc::unsafe_value_leak),
        url(
            "https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/unsafe_value_leak.md"
        )
    )]
    UnsafeValueLeak {
        name: String,
        return_ty: String,
        #[help]
        help: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("unsafe value crosses into safe-typed return")]
        span: SourceSpan,
    },

    /// `tyc check --stubs` found a mismatch between a `.dty` stub and its
    /// implementation module.
    #[error("{message}")]
    #[diagnostic(
        code(tyc::stub_mismatch),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/stub_mismatch.md"),
        help("synchronise the stub with the implementation, or hide private names with a leading underscore")
    )]
    StubMismatch {
        message: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("stub mismatch reported here")]
        span: SourceSpan,
    },

    /// A function decorated `@pure` violates one of the six purity conditions.
    #[error("`@pure` function '{name}' is not pure: {reason}")]
    #[diagnostic(
        code(tyc::impure_pure_fn),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/impure_pure_fn.md"),
        help("pure functions must be sync, take hashable args, perform no I/O, no entropy/clocks, no mutable module state, and not raise — return Result[T, E] for failure")
    )]
    ImpurePureFn {
        name: String,
        reason: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("declared `@pure` here")]
        span: SourceSpan,
    },

    /// `isinstance(x, Interface)` was used without an opt-in.
    #[error("`isinstance(x, {interface})` is rejected: structural interfaces only validate attribute presence at runtime")]
    #[diagnostic(
        code(tyc::interface_isinstance),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/interface_isinstance.md"),
        help("opt in by decorating the interface with `@runtime_checkable` (attribute-only check) or rely on static structural typing instead")
    )]
    InterfaceIsinstance {
        interface: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("runtime check against interface")]
        span: SourceSpan,
    },

    /// A value of type `T` doesn't structurally conform to an `interface Iface`.
    #[error("`{actual}` does not structurally conform to interface `{interface}`: missing or incompatible member(s) {missing}")]
    #[diagnostic(
        code(tyc::interface_not_conforming),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/interface_not_conforming.md"),
        help(
            "add the missing member(s) to `{actual}` with matching parameter types and return type"
        )
    )]
    InterfaceNotConforming {
        interface: String,
        actual: String,
        missing: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("not a `{interface}`")]
        span: SourceSpan,
    },

    /// A type argument at a call site doesn't satisfy the TypeVar's declared bound.
    #[error("type argument `{actual}` for `{typevar}` does not satisfy bound `{bound}`")]
    #[diagnostic(
        code(tyc::typevar_bound),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/typevar_bound.md"),
        help("pass a value whose type is a subtype of `{bound}`")
    )]
    TypeVarBoundViolation {
        typevar: String,
        actual: String,
        bound: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("inferred `{actual}` for `{typevar}`, which must satisfy `{bound}`")]
        span: SourceSpan,
    },

    /// A higher-kinded type constructor was applied ill-kindedly at a call
    /// site — either to the wrong number of type arguments, or bound to two
    /// different concrete constructors within the same call. The human-
    /// readable `message` and `help` are composed by the type checker
    /// (which knows the constructor name and arities); this variant just
    /// carries them through with a stable diagnostic code so the unifier
    /// reports the kind error instead of silently producing `Unknown`.
    #[error("{message}")]
    #[diagnostic(
        code(tyc::kind_mismatch),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/kind_mismatch.md"),
        help("{help}")
    )]
    KindMismatch {
        message: String,
        help: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("ill-kinded type-constructor application")]
        span: SourceSpan,
    },

    /// An attribute is accessed on a value whose type doesn't expose it.
    #[error("attribute `{attr}` is not defined on `{recv_type}`")]
    #[diagnostic(
        code(tyc::attribute_not_found),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/attribute_not_found.md"),
        help("check the definition of `{recv_type}` for its available attributes")
    )]
    AttributeNotFound {
        attr: String,
        recv_type: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("no attribute `{attr}` on `{recv_type}`")]
        span: SourceSpan,
    },

    /// A method is defined inside a `class NAME:` body instead of a
    /// matching `impl NAME:` block. Today the type checker still accepts
    /// the method (Python allows it), so this is surfaced as a warning to
    /// nudge users toward the recommended `impl` form without breaking
    /// existing code. Promotion to error is a separate v0.2 decision.
    #[error(
        "method `{method}` defined inside `class {class}:` body — methods live in `impl {class}:`"
    )]
    #[diagnostic(
        code(tyc::method_in_class_body),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/method_in_class_body.md"),
        help("move the method into an `impl {class}:` block at the same scope (multiple `impl` blocks for one class are merged at desugar)")
    )]
    MethodInClassBody {
        class: String,
        method: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("`def` here belongs in `impl {class}:`")]
        span: SourceSpan,
    },

    /// A `class NAME:` body contains only annotated assignments with
    /// defaults (`NAME: T = literal`) and no methods or per-instance
    /// fields, so it reads like a namespace of constants. The class will
    /// emit as `@dataclass(slots=True)`, which turns each name into a
    /// slot descriptor: `Klass.NAME` at runtime returns the descriptor
    /// rather than the literal. Surfaced as a warning so the existing
    /// pattern keeps building; the recommended fix is annotating each
    /// field as `ClassVar[T]` (which `@dataclass` excludes from slots).
    /// Promotion to error is a v0.2 follow-up.
    #[error(
        "class `{class}` has only defaulted fields — `{class}.{field}` will be a slot descriptor at runtime, not `{field_value_hint}`"
    )]
    #[diagnostic(
        code(tyc::class_attr_shadows_slot),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/class_attr_shadows_slot.md"),
        help(
            "annotate each field as `ClassVar[T]` (from `typing`) so \
             `@dataclass(slots=True)` excludes them from `__slots__`, OR \
             — if this class is a nullary variant of a sealed union — drop \
             the placeholder field entirely and use `class {class} frozen: \
             pass` (R2-2)"
        )
    )]
    ClassAttrShadowsSlot {
        class: String,
        field: String,
        field_value_hint: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("class `{class}` reads like a namespace of constants")]
        span: SourceSpan,
    },

    /// A function parameter or return type is missing its annotation. Rule 1
    /// of the Typhon language: every parameter and return type is annotated.
    /// Defaults on (`[strictness] no-implicit-any = true`) — turning it off
    /// is supported but almost never what you want.
    #[error("{what} on `{function}` is missing a type annotation")]
    #[diagnostic(
        code(tyc::missing_annotation),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/missing_annotation.md"),
        help("Typhon's Rule 1: annotate every parameter and return type. For a function that returns nothing, write `-> None`.")
    )]
    MissingAnnotation {
        function: String,
        what: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("annotation required here")]
        span: SourceSpan,
    },

    /// A local assignment inside a function body did not declare `let`
    /// or `mut`. Rule 2 of the Typhon language: local bindings always
    /// carry a binding-kind keyword so readers can tell at a glance
    /// whether a name is rebound later. Module-level bindings still
    /// default to `let`, so this only fires at function/method scope.
    #[error("local binding '{name}' is missing `let` or `mut`")]
    #[diagnostic(
        code(tyc::missing_binding_kind),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/missing_binding_kind.md"),
        help("write `let {name} = …` for an immutable binding, or `mut {name} = …` if you intend to rebind it later")
    )]
    MissingBindingKind {
        name: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("declare with `let` or `mut`")]
        span: SourceSpan,
    },

    /// Two or more adjacent `await CALLEE(...)` statements look
    /// independent enough to fold into an `asyncio.TaskGroup` block,
    /// but at least one callee is a same-module `async def` that
    /// lacks the `@gatherable` decorator. The auto-gather pass only
    /// rewrites runs where every callee carries `@gatherable` (the
    /// decorator is the user's attestation that the function is safe
    /// to run concurrently with peers); without it, the awaits stay
    /// sequential silently. This advice-level diagnostic surfaces the
    /// missed opportunity so users can decide whether to decorate.
    #[error(
        "two or more adjacent awaits look gather-able but `{missing}` is not decorated `@gatherable`"
    )]
    #[diagnostic(
        severity(Advice),
        code(tyc::auto_gather_missed),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/auto_gather_missed.md"),
        help("decorate `{missing}` (and any other same-module async callees in the run) with `@gatherable` to fold the awaits into an `asyncio.TaskGroup` automatically")
    )]
    AutoGatherMissed {
        missing: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("auto-gather skipped this run")]
        span: SourceSpan,
    },

    /// Two or more adjacent `NAME = await CALL(...)` statements inside an
    /// `async def` are independent by data flow (no later await consumes
    /// an earlier binding), so they run sequentially when they could run
    /// concurrently. Unlike [`TycError::AutoGatherMissed`], this is
    /// callee-agnostic — it fires for awaited method calls on imported
    /// clients (`await client.get_user(id)` then
    /// `await client.get_posts(id)`), the most common real
    /// missed-concurrency shape — and suggests the explicit `gather:`
    /// block, which works for any awaitable without a `@gatherable`
    /// decorator. Advice-level: concurrency is a behaviour change the
    /// author opts into (data-flow independence doesn't rule out ordering
    /// side effects), so this never rewrites and never blocks a build.
    #[error("{count} adjacent awaits run sequentially but look independent")]
    #[diagnostic(
        severity(Advice),
        code(tyc::gather_opportunity),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/gather_opportunity.md"),
        help("if these awaits have no ordering dependency, wrap them in a `gather:` block so they run concurrently in an `asyncio.TaskGroup` instead of one after another")
    )]
    GatherOpportunity {
        count: usize,
        #[source_code]
        src: NamedSource<String>,
        #[label("these {count} awaits could run concurrently")]
        span: SourceSpan,
    },

    /// A `NAME2 in NAME` / `NAME2 not in NAME` membership test where
    /// `NAME` is a `list`-annotated (or list-literal) binding runs a
    /// linear O(n) scan, and it sits inside a loop that never mutates
    /// `NAME` — so the same scan repeats every iteration. Building a
    /// `set` once outside the loop turns each test into an O(1) lookup.
    /// Advice-level: this never changes behaviour, so it never blocks a
    /// build. Part of the `tyc::perf_*` family gated by
    /// `[strictness] suggest-perf`.
    #[error("linear membership scan of list `{name}` repeats on every loop iteration")]
    #[diagnostic(
        severity(Advice),
        code(tyc::perf_membership_in_loop),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/perf_membership_in_loop.md"),
        help("build a `set` from `{name}` once before the loop and test against it — set membership is O(1) versus the list's O(n) scan")
    )]
    PerfMembershipInLoop {
        name: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("linear `in` scan, repeated each iteration")]
        span: SourceSpan,
    },

    /// A `list.insert(0, …)` or `list.pop(0)` on a `list`-annotated
    /// binding inside a loop shifts every element (O(n)) on each call.
    /// A `collections.deque` gives O(1) `appendleft` / `popleft`.
    /// Advice-level; part of the `tyc::perf_*` family gated by
    /// `[strictness] suggest-perf`.
    #[error("`{op}` shifts every list element (O(n)) on each loop iteration")]
    #[diagnostic(
        severity(Advice),
        code(tyc::perf_list_shift_in_loop),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/perf_list_shift_in_loop.md"),
        help("front insert/remove on a `list` is O(n); a `collections.deque` gives O(1) `appendleft` / `popleft`")
    )]
    PerfListShiftInLoop {
        op: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("O(n) front shift, repeated each iteration")]
        span: SourceSpan,
    },

    /// A `str`-annotated (or `mut NAME: str`) binding accumulated with
    /// `NAME += …` inside a loop is quadratic — CPython copies the whole
    /// string on every `+=`. Collecting the parts in a `list[str]` and
    /// `"".join(...)`-ing once after the loop is linear. Advice-level;
    /// part of the `tyc::perf_*` family gated by
    /// `[strictness] suggest-perf`.
    #[error("string `{name}` grown by `+=` in a loop is quadratic")]
    #[diagnostic(
        severity(Advice),
        code(tyc::perf_str_concat_in_loop),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/perf_str_concat_in_loop.md"),
        help("append each piece to a `list[str]` in the loop and `\"\".join(parts)` once after it — repeated `+=` copies the whole string each time")
    )]
    PerfStrConcatInLoop {
        name: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("quadratic string build here")]
        span: SourceSpan,
    },

    /// A `sorted(...)` / `NAME.sort(...)` call inside a loop whose
    /// argument (or receiver) is provably loop-invariant re-sorts the
    /// same data on every iteration. Sort once before the loop, or use
    /// `heapq` for running extremes. Advice-level; part of the
    /// `tyc::perf_*` family gated by `[strictness] suggest-perf`.
    #[error("a loop-invariant collection is sorted on every iteration")]
    #[diagnostic(
        severity(Advice),
        code(tyc::perf_sort_in_loop),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/perf_sort_in_loop.md"),
        help("hoist the sort out of the loop (the input doesn't change inside it), or use `heapq` (`nlargest` / `nsmallest`) for running extremes")
    )]
    PerfSortInLoop {
        #[source_code]
        src: NamedSource<String>,
        #[label("repeated sort of unchanging data")]
        span: SourceSpan,
    },

    /// `sorted(...)[0]` / `sorted(...)[-1]` sorts the entire sequence
    /// (O(n log n)) just to read one element. `min(...)` / `max(...)`
    /// finds it in O(n). Advice-level; part of the `tyc::perf_*` family
    /// gated by `[strictness] suggest-perf`.
    #[error("`sorted(...){which}` sorts the whole sequence to take one element")]
    #[diagnostic(
        severity(Advice),
        code(tyc::perf_sorted_first),
        url(
            "https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/perf_sorted_first.md"
        ),
        help("`{builtin}(...)` returns the same element in O(n) without the O(n log n) sort")
    )]
    PerfSortedFirst {
        which: String,
        builtin: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("O(n log n) sort to read one element")]
        span: SourceSpan,
    },

    /// `EXPR in NAME.keys()` / `not in NAME.keys()` allocates a keys
    /// view for a test that works directly on the dict. `EXPR in NAME`
    /// is equivalent and skips the view. Advice-level (safe anywhere,
    /// not just loops); part of the `tyc::perf_*` family gated by
    /// `[strictness] suggest-perf`.
    #[error("membership test against `.keys()` allocates a view")]
    #[diagnostic(
        severity(Advice),
        code(tyc::perf_keys_membership),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/perf_keys_membership.md"),
        help("drop `.keys()` — `key in d` tests the dict directly, without materialising a keys view")
    )]
    PerfKeysMembership {
        #[source_code]
        src: NamedSource<String>,
        #[label("redundant `.keys()` view")]
        span: SourceSpan,
    },

    /// A module-level `import MODULE` whose bound name is referenced
    /// only inside function/method bodies (never at module scope, in an
    /// annotation, a decorator, or a re-export). Declaring it
    /// `lazy import` defers the import cost from process startup until
    /// the first call that needs it. Advice-level; part of the
    /// `tyc::perf_*` family gated by `[strictness] suggest-perf`.
    #[error("`{module}` is imported at module scope but used only inside function bodies")]
    #[diagnostic(
        severity(Advice),
        code(tyc::lazy_import_opportunity),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/lazy_import_opportunity.md"),
        help("declare it `lazy import <alias> = {module}` to defer the import cost from startup (on Python 3.15 targets Typhon lowers this to a native PEP 810 lazy import)")
    )]
    LazyImportOpportunity {
        module: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("only used inside function bodies")]
        span: SourceSpan,
    },

    /// A comprehension or integer accumulator loop that qualifies for the
    /// `auto-parallel` / `auto-parallel-reductions` rewrite, on a project that
    /// targets free-threaded Python (`[python] free-threaded = true`), but the
    /// relevant knob is off — or a `float` accumulator loop that matches every
    /// reduction condition except the required `int` annotation (float addition
    /// can only be parallelised by reordering, which changes the result).
    /// Advice-level; never blocks a build. Gated by
    /// `[strictness] suggest-parallel` and only fires when free-threaded.
    #[error("this {shape} could run in parallel on the free-threaded target")]
    #[diagnostic(
        severity(Advice),
        code(tyc::parallel_opportunity),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/parallel_opportunity.md"),
        help("{hint}")
    )]
    ParallelOpportunity {
        shape: String,
        hint: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("parallelisable on a free-threaded build")]
        span: SourceSpan,
    },

    /// A `go`-spawned same-module function writes module-level mutable state
    /// (a `global` assignment, or an assignment / augmented-assignment to a
    /// module-level `mut` binding). Under free-threaded Python the spawned
    /// task runs concurrently with the spawner, so the unguarded write is a
    /// data race. Advice-level; never blocks a build. Gated by
    /// `[strictness] suggest-parallel` and only fires when free-threaded.
    #[error("`go {callee}(...)` runs concurrently but `{callee}` writes shared mutable state")]
    #[diagnostic(
        severity(Advice),
        code(tyc::shared_mut_across_tasks),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/shared_mut_across_tasks.md"),
        help("under free-threaded Python this task runs concurrently with the spawner; guard the shared mutable state with a lock or queue, or restructure so the task returns its result instead of writing a global")
    )]
    SharedMutAcrossTasks {
        callee: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("concurrent write to shared mutable state")]
        span: SourceSpan,
    },

    /// A top-level `def main()` is defined but is never called from
    /// the module. Common newcomer mistake — the script's `main`
    /// function never runs, leaving the build apparently successful
    /// but producing no output. Surfaced as advice (not an error) so
    /// existing library-style modules with a `main` symbol that's
    /// imported elsewhere aren't broken.
    #[error("`main` is defined but never called in this module")]
    #[diagnostic(
        severity(Advice),
        code(tyc::main_not_called),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/main_not_called.md"),
        help("Add `if __name__ == \"__main__\":\\n    main()` at the end of the module (the standard Python script-entry pattern) so the script runs when invoked directly.")
    )]
    MainNotCalled {
        #[source_code]
        src: NamedSource<String>,
        #[label("`main()` is never invoked")]
        span: SourceSpan,
    },

    /// An import references a module that isn't in the Python stdlib,
    /// not the project tree, not the bundled `typhon_runtime`, and not
    /// listed in `typhon.toml`'s dependencies. The build would later
    /// fail at import time with `ModuleNotFoundError`; surface the
    /// typo / missing dep at check time instead. FINDINGS #79.
    /// Always reported as a warning: the module may still be installed in
    /// the environment the program runs in.
    #[error("module `{module}` is not in the stdlib, the project, or `typhon.toml` dependencies")]
    #[diagnostic(
        severity(Warning),
        code(tyc::unknown_module),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/unknown_module.md"),
        help("Either fix the import name, add `{module}` to the `[dependencies]` table in `typhon.toml` (then run `tyc sync`), or create a sibling `.ty` file with the right name.")
    )]
    UnknownModule {
        module: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("not resolvable at check time")]
        span: SourceSpan,
    },

    /// A `class NAME:` statement re-uses a name that has already been
    /// declared at the same scope. Python silently lets the second
    /// definition shadow the first; Typhon flags it so the user can
    /// either rename one of them or merge the body into `impl NAME:`.
    /// FINDINGS #77.
    #[error("class `{name}` is declared more than once in this module")]
    #[diagnostic(
        code(tyc::duplicate_class),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/duplicate_class.md"),
        help("rename one of the declarations, or merge the second body into `impl {name}:` / `extend {name}:`")
    )]
    DuplicateClass {
        name: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("redeclaration here")]
        span: SourceSpan,
    },

    /// Two `impl` / `extend` blocks (or one of each) on the same class
    /// both define a method with the same name. The desugar pass would
    /// silently emit both `def`s in the merged class body, Python takes
    /// the last one, and one definition is lost without any warning.
    /// N8 (2026-05-22).
    #[error("method `{method}` is defined more than once on `{class_name}`")]
    #[diagnostic(
        code(tyc::duplicate_method),
        url(
            "https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/duplicate_method.md"
        ),
        help(
            "rename one of the methods, or merge the body of the second \
              `impl {class_name}:` / `extend {class_name}:` block into the first"
        )
    )]
    DuplicateMethod {
        class_name: String,
        method: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("redefined here")]
        span: SourceSpan,
    },

    /// An `impl NAME:` block targets a class that does not exist in the
    /// current module. The methods otherwise lower into a free-floating
    /// `__typhon_impl_NAME` pseudo-class that the merge pass silently
    /// drops, producing dead code. FINDINGS #78.
    #[error("`impl {name}:` targets an unknown class")]
    #[diagnostic(
        code(tyc::impl_unknown_class),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/impl_unknown_class.md"),
        help("declare `class {name}:` first, or fix the name to match an existing class in this module")
    )]
    ImplUnknownClass {
        name: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("no such class in scope")]
        span: SourceSpan,
    },

    /// A `type` alias chain forms a cycle (`type A = B; type B = A`).
    /// The runtime never crashes because Python evaluates aliases
    /// lazily, but no caller can ever resolve the type. FINDINGS #81,
    /// O4.
    ///
    /// Self-referential aliases through generic containers — the
    /// canonical recursive-JSON / AST / tree shape
    /// `type JSON = None | bool | int | str | list[JSON] | dict[str, JSON]`
    /// — are not yet supported and trigger this diagnostic for the
    /// same reason: `unwrap_alias` is bounded to eight hops and a
    /// chain that re-enters itself never resolves to a concrete type.
    /// Today's workaround is to use `dict[str, object]` /
    /// `list[object]` at the recursion boundary; full recursive-type
    /// support is tracked in `docs/findings.md`.
    #[error("type alias `{name}` is part of a cycle")]
    #[diagnostic(
        code(tyc::cyclic_type_alias),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/cyclic_type_alias.md"),
        help("recursive type aliases are not yet supported (including the canonical `list[Self]` / `dict[str, Self]` shape). Break the cycle by pointing at a concrete type, splitting the alias into named classes, or falling back to `object` at the recursion boundary.")
    )]
    CyclicTypeAlias {
        name: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("alias here is in a cycle")]
        span: SourceSpan,
    },

    /// A direct call to a known-blocking stdlib function (`time.sleep`,
    /// `requests.get`, `socket.recv`, `subprocess.run`, …) appears
    /// inside an `async def` body. The call halts the entire event
    /// loop until it returns, defeating the point of `async`. Wrap
    /// the call in `await asyncio.to_thread(...)` (or
    /// `loop.run_in_executor(...)`) to run it on a worker thread
    /// without blocking the loop. Default severity is **warn**;
    /// promote to error via `[strictness] blocking-in-async =
    /// "error"` in `typhon.toml`.
    #[error("`{name}(...)` blocks the event loop when called from an `async def`")]
    #[diagnostic(
        severity(Warning),
        code(tyc::blocking_in_async),
        url(
            "https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/blocking_in_async.md"
        ),
        help("wrap the call: `await asyncio.to_thread({name}, ...)`")
    )]
    BlockingInAsync {
        name: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("blocking call inside `async def`")]
        span: SourceSpan,
    },

    /// A call to a known resource-returning function (`open`,
    /// `socket.socket`, `sqlite3.connect`, …) was bound to a
    /// variable without a surrounding `with` statement. Without
    /// `with`, the handle is only released when the GC collects
    /// the binding — at best non-deterministically, at worst not
    /// at all if the function raises mid-way. Default severity is
    /// **warn**; promote to error via `[strictness] require-with
    /// = "error"` in `typhon.toml` for CI enforcement.
    #[error("`{name}(...)` returns a resource that should be managed by `with`")]
    #[diagnostic(
        severity(Warning),
        code(tyc::resource_not_managed),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/resource_not_managed.md"),
        help("wrap the call in a `with` block: `with {name}(...) as handle: ...`")
    )]
    ResourceNotManaged {
        name: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("not consumed by a `with` statement")]
        span: SourceSpan,
    },

    /// A division-style operator (`/`, `//`, `%`) has a literal zero
    /// on the right-hand side. The runtime will raise
    /// `ZeroDivisionError` unconditionally; catching it at compile
    /// time is a free win because the expression has no other
    /// behaviour. The check is constant-fold only — runtime values
    /// that *could* be zero are not flagged.
    #[error("division by literal zero — `x {op} 0` always raises `ZeroDivisionError`")]
    #[diagnostic(
        code(tyc::div_by_zero_literal),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/div_by_zero_literal.md"),
        help("change the divisor to a non-zero value, or guard the expression behind an `if d != 0:` check")
    )]
    DivByZeroLiteral {
        op: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("literal zero divisor")]
        span: SourceSpan,
    },

    /// A bare value of the base type was passed where a `newtype` is
    /// expected, without going through the explicit constructor.
    /// `newtype UserId = int` makes `UserId` nominally distinct: a
    /// `UserId` flows into an `int` slot freely (the runtime values
    /// are identical), but the reverse requires `UserId(x)` so the
    /// boundary is explicit at the call site.
    ///
    /// Two emit sites:
    ///
    /// - Constructor-arg mismatch: `UserId("seven")` against
    ///   `newtype UserId = int` — argument fails to satisfy the base.
    ///   `arg_type` is the wrong-typed argument; the label reads
    ///   "type `str` is not a `int`".
    /// - Boundary-passing mismatch: `fetch_user(42)` against
    ///   `def fetch_user(uid: UserId): …` — a bare base-typed value
    ///   flowing into a newtype slot. The label reads "wrap with
    ///   `UserId(42)`".
    #[error("expected `{name}`, found bare `{arg_type}`")]
    #[diagnostic(
        code(tyc::newtype_violation),
        url(
            "https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/newtype_violation.md"
        ),
        help(
            "wrap with `{name}({arg_type_short})` to satisfy the nominal newtype, \
              or change the annotation to `{base}` if the nominal type isn't needed here"
        )
    )]
    NewtypeViolation {
        name: String,
        base: String,
        arg_type: String,
        arg_type_short: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("wrap with `{name}(...)`")]
        span: SourceSpan,
    },

    /// A `freeze let X = <expr>` whose RHS would fail
    /// `typhon_runtime.freeze.deep_freeze` at startup. Deep-freezing
    /// recursively converts list → tuple, dict → MappingProxy, set →
    /// frozenset; any reachable type without an immutable equivalent
    /// (open file handles, generators, non-`frozen` dataclasses) makes
    /// the call raise `TypeError` at import time. We catch the common
    /// shape (constructing a non-frozen class) at check time so the
    /// failure surfaces in the user's editor instead of as a crash
    /// during the first `python build/main.py` invocation.
    #[error("`freeze let {name}` cannot be deep-frozen: `{kind}` is not freezable")]
    #[diagnostic(
        code(tyc::freeze_not_freezable),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/freeze_not_freezable.md"),
        help(
            "deep_freeze can only recurse into immutable shapes (frozen \
             classes, tuples, frozensets, mapping proxies) and primitive \
             values (int/float/str/bool/bytes/None). Mark `{kind}` as \
             `class {kind} frozen:` to make it freezable, or move this \
             binding off `freeze let` so the value stays a plain mutable \
             reference."
        )
    )]
    FreezeNotFreezable {
        name: String,
        kind: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("non-freezable value here")]
        span: SourceSpan,
    },

    /// A `newtype Foo = <expr>` whose RHS isn't a recognised type
    /// expression (it's a string literal, number, function call, …).
    /// `newtype` is a nominal alias of an existing type, so the RHS
    /// must name a type — not a value. FINDINGS v0.7.1 #14.
    #[error("`newtype {name}` base must be a type, not `{base_kind}`")]
    #[diagnostic(
        code(tyc::newtype_invalid_base),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/newtype_invalid_base.md"),
        help(
            "the right-hand side of `newtype {name} = …` must be a type \
             (e.g. `int`, `str`, `list[int]`, `MyClass`); replace the \
             literal/expression with an actual type name"
        )
    )]
    NewtypeInvalidBase {
        name: String,
        base_kind: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("not a valid type")]
        span: SourceSpan,
    },

    /// A `let NAME: T` binding declared without an initialiser is
    /// read on a control-flow path where no preceding statement
    /// assigned it. R3-8's definite-assignment pass surfaces the
    /// use-before-init bug before runtime — without the check, a
    /// declare-then-assign-in-arms idiom that forgets the `Err` arm
    /// would silently return whatever Python's `NameError` produces.
    #[error("`{name}` may be used before it is initialised")]
    #[diagnostic(
        code(tyc::use_of_uninitialised),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/use_of_uninitialised.md"),
        help(
            "ensure every branch that reaches this point assigns to `{name}` \
             first, or initialise it at the declaration site (`let {name}: T = …`)"
        )
    )]
    UseOfUninitialised {
        name: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("`{name}` is not assigned on every path that reaches here")]
        span: SourceSpan,
        #[label("declared here without an initialiser")]
        decl_span: SourceSpan,
    },

    /// `go f(x)` spawns a task on the *running* event loop. Module-level
    /// code runs at import with none — so a `go` there, or a module-level
    /// call to a sync function that spawns, raised `RuntimeError: no
    /// running event loop` at the call and left the coroutine never
    /// awaited.
    #[error("`go` needs a running event loop — `{callee}` is spawned from module-level code, where none is running")]
    #[diagnostic(
        code(tyc::go_outside_async),
        url(
            "https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/go_outside_async.md"
        ),
        help(
            "move the `go` into an `async def` (and drive it with `asyncio.run(...)`), \
             or call `asyncio.run({callee}(...))` to run the coroutine to completion here"
        )
    )]
    GoOutsideAsync {
        callee: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("runs at import time, with no event loop")]
        span: SourceSpan,
    },

    /// An ordinary function-local name is read where the
    /// definite-assignment pass cannot see an assignment on every path
    /// that reaches it — or can see that *no* assignment does (a read
    /// before the first assignment, after `del`, or after the
    /// `except ... as` handler that bound it). CPython raises
    /// `UnboundLocalError` / `NameError` on the path in question; the
    /// warning names the read so the branch that forgot to assign can be
    /// fixed. Advice-level: a program whose runtime never takes that path
    /// keeps building.
    #[error("`{name}` {reason}")]
    #[diagnostic(
        code(tyc::possibly_unbound),
        url(
            "https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/possibly_unbound.md"
        ),
        help(
            "assign `{name}` on every path before this read (an `else` branch, a default \
             before the loop or `try`), or restructure so the read sits where the \
             assignment is certain"
        )
    )]
    PossiblyUnbound {
        name: String,
        reason: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("read here")]
        span: SourceSpan,
    },

    /// A `match` pattern the Python grammar accepts but the CPython
    /// *compiler* rejects: two `*rest` captures in one sequence pattern,
    /// or the same capture name bound twice in one pattern. The emitted
    /// `.py` is then not valid Python at all — `tyc build` reported
    /// success and wrote a file that fails to import — so this is an
    /// error even though nothing about it is type-related.
    #[error("invalid `match` pattern: {reason}")]
    #[diagnostic(
        code(tyc::invalid_pattern),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/invalid_pattern.md"),
        help("{fix}")
    )]
    InvalidPattern {
        reason: String,
        fix: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("rejected by the Python compiler")]
        span: SourceSpan,
    },

    /// Two sibling modules aggregated by a `pub *` re-export in
    /// `__init__.ty` both expose the same name. The synthesised
    /// `from .a import X` + `from .b import X` would silently shadow
    /// one with the other depending on import order — almost certainly
    /// a refactoring slip, not the intended behaviour. The diagnostic
    /// names both sibling files so the user can decide which one to
    /// rename (or drop from the re-export).
    #[error("`pub *` collision: `{name}` is exported by both `{first}` and `{second}`")]
    #[diagnostic(
        code(tyc::pub_name_collision),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/pub_name_collision.md"),
        help(
            "rename one of the conflicting `pub` declarations, or replace `pub *` \
             with an explicit `from .module import name` list that resolves the \
             ambiguity"
        )
    )]
    PubNameCollision {
        name: String,
        first: String,
        second: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("`pub *` re-export here")]
        span: SourceSpan,
    },

    /// A `pub *` statement appears in a regular `.ty` module rather
    /// than the package's `__init__.ty`. The wildcard re-export only
    /// has meaning at a package boundary — anywhere else it's a no-op
    /// with confusing intent. Surfaced as advice so the user can move
    /// it (or drop it) without the build failing.
    #[error("`pub *` is only meaningful inside `__init__.ty`")]
    #[diagnostic(
        severity(Advice),
        code(tyc::pub_star_outside_init),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/pub_star_outside_init.md"),
        help(
            "move the `pub *` statement to the package's `__init__.ty`, or remove \
             it if the module isn't acting as a package facade"
        )
    )]
    PubStarOutsideInit {
        #[source_code]
        src: NamedSource<String>,
        #[label("`pub *` outside `__init__.ty`")]
        span: SourceSpan,
    },

    /// An `async def` function body never `await`s. The function still
    /// returns a coroutine, but the `async` keyword is functionally a
    /// no-op — usually a sign of a half-finished refactor or a missing
    /// `await` on an internal call. FINDINGS #83.
    #[error("`async def {name}` has no `await` expression")]
    #[diagnostic(
        severity(Warning),
        code(tyc::async_without_await),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/async_without_await.md"),
        help("drop `async` if the function is synchronous, or `await` the call(s) that should run concurrently")
    )]
    AsyncWithoutAwait {
        name: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("no `await` inside this body")]
        span: SourceSpan,
    },

    /// `typhon.toml` declared a value that isn't in the allowed enumeration for
    /// that key (e.g. `[emit] class-default = "plain"`). Rejected at config-
    /// load time so the build never silently does the wrong thing.
    #[error("invalid value `{value}` for `{key}` in `{path}`: expected one of {allowed}")]
    #[diagnostic(
        code(tyc::invalid_config_value),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/invalid_config_value.md"),
        help("Pick one of the listed values in your typhon.toml.")
    )]
    InvalidConfigValue {
        key: String,
        value: String,
        allowed: String,
        path: String,
    },

    /// A `from .NAME import …` references a sibling `.py` file that lives
    /// outside the project's `src/` tree, so `tyc build` won't copy it into
    /// the output. The emitted Python would crash at import time.
    #[error("relative import `{import_path}` resolves outside `src/` and will not be copied to the build output")]
    #[diagnostic(
        severity(Warning),
        code(tyc::orphan_py_import),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/orphan_py_import.md"),
        help("Move the `.py` file under `src/`, or rewrite the import as a project-relative absolute import.")
    )]
    OrphanPyImport {
        import_path: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("relative import resolves outside src/")]
        span: SourceSpan,
    },

    /// Typhon's type checker rejects an expression that CPython would
    /// happily evaluate. Used as a regression signal during the Phase 5
    /// Python-semantic-alignment audit. Surfaces as a warning so existing
    /// builds keep working while the underlying rule is corrected.
    #[error("Typhon rejected `{expression}` but CPython accepts it: {detail}")]
    #[diagnostic(
        severity(Warning),
        code(tyc::python_semantic_drift),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/python_semantic_drift.md"),
        help("Open an issue with the offending snippet so the type-checker rule can be relaxed.")
    )]
    PythonSemanticDrift {
        expression: String,
        detail: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("Typhon and CPython disagree here")]
        span: SourceSpan,
    },

    /// A `comptime let` binding whose name matches the shared secret-keyword
    /// table (`tyc_analyse::SECRET_NAME_KEYWORDS`, longest-first with word
    /// boundaries) inlines its env value at build time, so the emitted
    /// Python contains the raw secret as a string literal. Read the env var
    /// at runtime instead.
    #[error("comptime binding `{name}` inlines a secret-shaped value at build time")]
    #[diagnostic(
        severity(Warning),
        code(tyc::contains_secret_literal),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/contains_secret_literal.md"),
        help("Replace `comptime let {name} = env(...)` with a runtime lookup such as `os.environ[\"{env_key}\"]`.")
    )]
    ContainsSecretLiteral { name: String, env_key: String },

    /// A plain `let` / module-level binding whose name matches the shared
    /// secret-keyword table (`tyc_analyse::SECRET_NAME_KEYWORDS`,
    /// longest-first with word boundaries) is initialised from a raw string
    /// literal instead of an environment lookup. Committing such a literal
    /// hard-codes a credential into the source tree.
    #[error("binding `{name}` looks like a credential but is initialised from a string literal")]
    #[diagnostic(
        severity(Warning),
        code(tyc::contains_secret_literal),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/contains_secret_literal.md"),
        help("Read the value at runtime via `os.environ[\"{name}\"]` or `os.getenv(\"{name}\")` instead of hard-coding a literal.")
    )]
    SecretLiteralInline {
        name: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("hard-coded secret-shaped value")]
        span: SourceSpan,
    },

    /// A `let` or `mut` binding whose RHS is an empty collection literal
    /// (`[]`, `{}`, `set()`) has no type annotation, so its element type
    /// defaults to `Unknown` (effectively `Any`) and silences any later
    /// element-type mismatch.
    #[error("empty {literal} without a type annotation defaults to `Unknown` and disables element-type checking")]
    #[diagnostic(
        severity(Warning),
        code(tyc::empty_collection_no_annotation),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/empty_collection_no_annotation.md"),
        help("Add an explicit annotation, e.g. `let {name}: list[int] = []`, so the element type is checked.")
    )]
    EmptyCollectionNoAnnotation {
        name: String,
        /// Human-readable name of the literal: "list literal `[]`",
        /// "dict literal `{}`", or "set literal `set()`". Used in the
        /// error message so users immediately recognise the offending form.
        literal: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("annotate this binding to fix")]
        span: SourceSpan,
    },

    /// A type annotation references a deprecated `typing.<Name>` alias by
    /// name (`List[int]`, `Dict[str, int]`, `Optional[int]`,
    /// `Union[int, str]`, …) even though the import is rejected. The
    /// reference is silently accepted as a forward-reference name; this
    /// warning surfaces the inconsistency so users migrate to the
    /// built-in lowercase forms (`list`, `dict`, `T?`, `A | B`).
    #[error("`{name}` in an annotation is the deprecated `typing.{name}` alias")]
    #[diagnostic(
        severity(Warning),
        code(tyc::typing_alias_in_annotation),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/typing_alias_in_annotation.md"),
        help("Use `{suggestion}` instead — the deprecated `typing.{name}` alias is rejected on import and should not be used in annotations either.")
    )]
    TypingAliasInAnnotation {
        name: String,
        suggestion: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("prefer `{suggestion}` here")]
        span: SourceSpan,
    },

    /// A function parameter's default value is a mutable literal
    /// (`def f(xs: list[int] = [])`). Python evaluates the default ONCE at
    /// definition time, so every call that omits the argument shares the
    /// same object — the classic shared-state footgun. Typhon already
    /// rewrites the identical pattern on class fields to a per-instance
    /// factory; function parameters get this warning instead (rewriting
    /// them would change the signature visible to runtime introspection).
    #[error("mutable default for parameter `{name}` is shared across calls")]
    #[diagnostic(
        severity(Warning),
        code(tyc::mutable_default_param),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/mutable_default_param.md"),
        help("Python evaluates the {literal} once, at `def` time — every call that omits `{name}` mutates the same object. Use `{name}: T? = None` and create the value inside the body (`if {name} is None: ...`), or pass the argument explicitly.")
    )]
    MutableDefaultParam {
        name: String,
        /// Human-readable description of the literal: "list literal `[]`",
        /// "dict literal `{{}}`", or "set constructor `set()`".
        literal: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("this default is created once and shared")]
        span: SourceSpan,
    },

    /// An `is` / `is not` comparison against a literal (`s is "hello"`,
    /// `n is 5`). `is` compares object *identity*, not value — whether two
    /// equal literals are the same object is an interpreter implementation
    /// detail (small-int caching, string interning), so the result is
    /// arbitrary. CPython itself emits a SyntaxWarning for this shape.
    #[error("`is` compares identity, not value — comparing against a literal is unreliable")]
    #[diagnostic(
        severity(Warning),
        code(tyc::is_literal_comparison),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/is_literal_comparison.md"),
        help(
            "Use `==` / `!=` for value comparison. Reserve `is` for `None` and sentinel objects."
        )
    )]
    IsLiteralComparison {
        #[source_code]
        src: NamedSource<String>,
        #[label("literal operand — use `==` instead")]
        span: SourceSpan,
    },

    /// A subclass method overrides a base-class method with an
    /// incompatible signature (different arity, a parameter type narrower
    /// than the base's, or a return type not assignable to the base's).
    /// Calls dispatched through the base type can then break at runtime —
    /// the Liskov substitution principle violation mypy / pyright flag.
    #[error("`{class_name}.{method}` overrides `{base}.{method}` incompatibly: {reason}")]
    #[diagnostic(
        severity(Warning),
        code(tyc::incompatible_override),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/incompatible_override.md"),
        help("Code holding a `{base}` may call `{method}` with the base signature and dispatch to this override at runtime. Match the base signature (parameters may widen, returns may narrow), or rename the method.")
    )]
    IncompatibleOverride {
        class_name: String,
        method: String,
        base: String,
        reason: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("overriding class declared here")]
        span: SourceSpan,
    },

    /// A closure (lambda or nested `def`) created inside a loop references
    /// the loop variable. Python closures capture *variables*, not values
    /// — every closure sees the final iteration's value once the loop
    /// ends (`[lambda: i for i in range(3)]` → all return 2).
    #[error("closure captures loop variable `{name}` by reference, not value")]
    #[diagnostic(
        severity(Warning),
        code(tyc::loop_closure_capture),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/loop_closure_capture.md"),
        help("Each closure shares the single `{name}` binding and will observe its value at *call* time — after the loop, that's the last iteration. Bind the current value per closure with a default (`lambda {name}={name}: ...`) or build values eagerly instead of deferring.")
    )]
    LoopClosureCapture {
        name: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("captured by reference here")]
        span: SourceSpan,
    },

    /// A `frozen` dataclass and its in-module dataclass base disagree on
    /// frozen-ness. CPython refuses to build either combination — a frozen
    /// dataclass cannot inherit a non-frozen one, nor a non-frozen a frozen
    /// one — and raises `TypeError` at class-definition (import) time. Typhon
    /// accepted it and emitted Python that crashed on import, so reject it at
    /// check time instead.
    #[error("class `{child}` is {child_kind} but its base `{parent}` is {parent_kind}: a dataclass and its base must agree on frozen-ness")]
    #[diagnostic(
        severity(Error),
        code(tyc::frozen_inheritance_conflict),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/frozen_inheritance_conflict.md"),
        help("CPython forbids a frozen dataclass inheriting from a non-frozen one (and vice-versa); the generated module would raise `TypeError` on import. Make both `frozen` or neither.")
    )]
    FrozenInheritanceConflict {
        child: String,
        parent: String,
        child_kind: String,
        parent_kind: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("frozen-ness conflicts with base here")]
        span: SourceSpan,
    },

    /// A `raise` whose operand is provably not a `BaseException` — a literal
    /// (`raise 42`), another primitive, or an instance of a user class that
    /// does not derive from `BaseException` (`raise Problem(...)` where
    /// `Problem` is a plain dataclass). CPython raises
    /// `TypeError: exceptions must derive from BaseException` at runtime, so
    /// reject it at check time. Only fired when the operand's type is fully
    /// resolved and certainly non-exception; builtin/imported/unknown-base
    /// classes stay permissive.
    #[error(
        "cannot raise `{value}`: only exceptions (subclasses of `BaseException`) can be raised"
    )]
    #[diagnostic(
        severity(Error),
        code(tyc::raise_non_exception),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/raise_non_exception.md"),
        help("`raise` requires a `BaseException` (sub)class or instance. If `{value}` is meant to signal an error, make it subclass `Exception`; for a recoverable error value, return `Err(...)` instead of raising.")
    )]
    RaiseNonException {
        value: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("not an exception")]
        span: SourceSpan,
    },

    /// A `with` / `async with` subject is a locally-defined class that does
    /// not implement the context-manager protocol — `__enter__`/`__exit__`
    /// for `with`, `__aenter__`/`__aexit__` for `async with`. CPython raises
    /// `TypeError` at the `with` statement; reject it at check time. Only
    /// fired for a fully-local class with definitely-absent methods, so
    /// stdlib/third-party CMs and `@contextmanager` factories stay permissive.
    #[error("`{ty}` is not {desc}: it has no `{method}` method")]
    #[diagnostic(
        severity(Error),
        code(tyc::not_a_context_manager),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/not_a_context_manager.md"),
        help("a `{with_kw}` subject must implement the context-manager protocol. Add `{method}` (and its partner) to `{ty}`, or wrap the resource in a `@contextmanager` / `@asynccontextmanager` factory.")
    )]
    NotAContextManager {
        ty: String,
        desc: String,
        method: String,
        with_kw: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("not a context manager")]
        span: SourceSpan,
    },

    /// `return` / `break` / `continue` inside an `except*` handler body.
    /// CPython rejects this at *compile* time
    /// (`SyntaxError: 'break', 'continue' and 'return' cannot appear in an
    /// except* block`), because an `except*` handler may run more than once
    /// — one pass per matching subgroup — so there is no coherent meaning
    /// for a jump out of it. Without this diagnostic, `tyc check` and
    /// `tyc build` both report success and the emitted `.py` fails to even
    /// import. Only fires on statements CPython would reject: a jump bound
    /// to a loop declared *inside* the handler is legal and never flagged,
    /// and nothing inside a nested `def` / `class` is inspected.
    #[error("`{keyword}` cannot appear in an `except*` block")]
    #[diagnostic(
        severity(Error),
        code(tyc::return_in_except_star),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/return_in_except_star.md"),
        help("CPython rejects this at compile time — an `except*` handler can run once per matching subgroup, so a jump out of it has no defined meaning. Set a flag in the handler and act on it after the `try` statement, or use a plain `except` if the code does not need exception-group splitting.")
    )]
    ReturnInExceptStar {
        keyword: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("not allowed inside an `except*` handler")]
        span: SourceSpan,
    },

    /// An `impl` method that is merged into its class body reads, in a
    /// decorator or a parameter default, a name bound only after the class.
    /// Those expressions run when the `class` statement runs, before the
    /// name exists, so importing the module raises `NameError` on both
    /// execution surfaces. Methods that can be attached at their `impl`
    /// block instead are moved there (W7-06); this reports the rest — a
    /// special method, a private-name method, a `@property` /
    /// `@classmethod` / `@cached_property` / `@abstractmethod`, a method a
    /// base may define, or a class subclassed before the block.
    #[error(
        "`{name}` is not bound yet when class `{class}` is created, but `{method}` reads it there"
    )]
    #[diagnostic(
        severity(Error),
        code(tyc::impl_forward_reference),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/impl_forward_reference.md")
    )]
    ImplForwardReference {
        name: String,
        class: String,
        method: String,
        #[help]
        help: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("read when `class {class}` runs — raises `NameError` on import")]
        span: SourceSpan,
    },

    /// `go f(…)` where `f(…)` is not a coroutine: `go` schedules an
    /// awaitable as a task, and a plain value makes `create_task` raise
    /// `TypeError`. Same code as any other type mismatch (W2-11), worded for
    /// the `go` form.
    #[error("`go` needs a coroutine, but `{call}` returns `{actual}`")]
    #[diagnostic(
        code(tyc::type_mismatch),
        url("https://github.com/CodeHalwell/Typhon/blob/main/docs/diagnostics/type_mismatch.md"),
        help("make the callee `async def` (then `go` runs it as a task), or call it directly without `go`")
    )]
    GoNeedsCoroutine {
        call: String,
        actual: String,
        #[source_code]
        src: NamedSource<String>,
        #[label("not a coroutine")]
        span: SourceSpan,
    },
}

impl TycError {
    /// The source text and span a diagnostic is anchored to, when it carries
    /// one, for callers that relocate diagnostics from the preprocessed
    /// buffer back onto the `.ty` text the user wrote.
    /// The text a diagnostic's span indexes into, when it carries one.
    pub fn source_text(&self) -> Option<&str> {
        match self {
            Self::Parse { src, span, .. }
            | Self::FrozenAssign { src, span, .. }
            | Self::MissingFieldInit { src, span, .. }
            | Self::UnknownName { src, span, .. }
            | Self::SelfOutsideImpl { src, span, .. }
            | Self::TypeVarImportRejected { src, span, .. }
            | Self::TypingAliasDeprecated { src, span, .. }
            | Self::Deprecated { src, span, .. }
            | Self::UnknownKwarg { src, span, .. }
            | Self::MissingReturn { src, span, .. }
            | Self::MissingInitialiser { src, span, .. }
            | Self::ImplicitAny { src, span, .. }
            | Self::NoBlockShadow { src, span, .. }
            | Self::TypeMismatch { src, span, .. }
            | Self::TypeReassignMismatch { src, span, .. }
            | Self::OperatorTypeMismatch { src, span, .. }
            | Self::TupleIndexOutOfRange { src, span, .. }
            | Self::UnpackArity { src, span, .. }
            | Self::InvalidClassBases { src, span, .. }
            | Self::NullableUse { src, span, .. }
            | Self::ResultErrorMismatch { src, span, .. }
            | Self::WrongArgCount { src, span, .. }
            | Self::MissingArgument { src, span, .. }
            | Self::NotCallable { src, span, .. }
            | Self::GeneratorReturnType { src, span, .. }
            | Self::ManualInit { src, span, .. }
            | Self::FieldDefaultOrdering { src, span, .. }
            | Self::MissingAwait { src, span, .. }
            | Self::NonExhaustiveMatch { src, span, .. }
            | Self::AliasNotAClass { src, span, .. }
            | Self::InvalidQuestionOp { src, span, .. }
            | Self::UnusedImport { src, span, .. }
            | Self::LazyUsage { src, span, .. }
            | Self::ExtendBuiltin { src, span, .. }
            | Self::ReservedName { src, span, .. }
            | Self::HiddenSourceCharacter { src, span, .. }
            | Self::FreezeShallowField { src, span, .. }
            | Self::RequiresNewerPython { src, span, .. }
            | Self::StdlibModuleShadow { src, span, .. }
            | Self::UnsafeValueLeak { src, span, .. }
            | Self::StubMismatch { src, span, .. }
            | Self::ImpurePureFn { src, span, .. }
            | Self::InterfaceIsinstance { src, span, .. }
            | Self::InterfaceNotConforming { src, span, .. }
            | Self::TypeVarBoundViolation { src, span, .. }
            | Self::KindMismatch { src, span, .. }
            | Self::AttributeNotFound { src, span, .. }
            | Self::MethodInClassBody { src, span, .. }
            | Self::ClassAttrShadowsSlot { src, span, .. }
            | Self::MissingAnnotation { src, span, .. }
            | Self::MissingBindingKind { src, span, .. }
            | Self::AutoGatherMissed { src, span, .. }
            | Self::GatherOpportunity { src, span, .. }
            | Self::PerfMembershipInLoop { src, span, .. }
            | Self::PerfListShiftInLoop { src, span, .. }
            | Self::PerfStrConcatInLoop { src, span, .. }
            | Self::PerfSortInLoop { src, span, .. }
            | Self::PerfSortedFirst { src, span, .. }
            | Self::PerfKeysMembership { src, span, .. }
            | Self::LazyImportOpportunity { src, span, .. }
            | Self::ParallelOpportunity { src, span, .. }
            | Self::SharedMutAcrossTasks { src, span, .. }
            | Self::MainNotCalled { src, span, .. }
            | Self::UnknownModule { src, span, .. }
            | Self::DuplicateClass { src, span, .. }
            | Self::DuplicateMethod { src, span, .. }
            | Self::ImplUnknownClass { src, span, .. }
            | Self::CyclicTypeAlias { src, span, .. }
            | Self::BlockingInAsync { src, span, .. }
            | Self::ResourceNotManaged { src, span, .. }
            | Self::DivByZeroLiteral { src, span, .. }
            | Self::NewtypeViolation { src, span, .. }
            | Self::FreezeNotFreezable { src, span, .. }
            | Self::NewtypeInvalidBase { src, span, .. }
            | Self::UseOfUninitialised { src, span, .. }
            | Self::PossiblyUnbound { src, span, .. }
            | Self::InvalidPattern { src, span, .. }
            | Self::GoOutsideAsync { src, span, .. }
            | Self::PubNameCollision { src, span, .. }
            | Self::PubStarOutsideInit { src, span, .. }
            | Self::AsyncWithoutAwait { src, span, .. }
            | Self::OrphanPyImport { src, span, .. }
            | Self::PythonSemanticDrift { src, span, .. }
            | Self::SecretLiteralInline { src, span, .. }
            | Self::ComptimeAt { src, span, .. }
            | Self::EmptyCollectionNoAnnotation { src, span, .. }
            | Self::TypingAliasInAnnotation { src, span, .. }
            | Self::MutableDefaultParam { src, span, .. }
            | Self::IsLiteralComparison { src, span, .. }
            | Self::IncompatibleOverride { src, span, .. }
            | Self::LoopClosureCapture { src, span, .. }
            | Self::FrozenInheritanceConflict { src, span, .. }
            | Self::RaiseNonException { src, span, .. }
            | Self::NotAContextManager { src, span, .. }
            | Self::ReturnInExceptStar { src, span, .. }
            | Self::ImplForwardReference { src, span, .. }
            | Self::GoNeedsCoroutine { src, span, .. }
            | Self::GenericAt { src, span, .. } => {
                let _ = span;
                Some(src.inner().as_str())
            }
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }

    /// The source text and *every* labelled span of this diagnostic, the
    /// primary span first. A rewrite of the source (`remap_lines`) must move
    /// each label, not only the primary one: a secondary label left at its
    /// expanded-text offset points past the end of the original file, and
    /// miette then refuses to render the snippet at all ("Failed to read
    /// contents for label `first declared here` … OutOfBounds").
    pub fn source_and_spans_mut(
        &mut self,
    ) -> Option<(&mut NamedSource<String>, Vec<&mut SourceSpan>)> {
        match self {
            Self::NoBlockShadow {
                src,
                span,
                decl_span,
                ..
            }
            | Self::TypeReassignMismatch {
                src,
                span,
                decl_span,
                ..
            }
            | Self::UseOfUninitialised {
                src,
                span,
                decl_span,
                ..
            } => Some((src, vec![span, decl_span])),
            Self::ImmutableAssign {
                src,
                declaration,
                assignment,
                ..
            } => Some((src, vec![assignment, declaration])),
            Self::PatternShadowsOuter {
                src,
                declaration,
                capture,
                ..
            } => Some((src, vec![capture, declaration])),
            other => other
                .source_and_span_mut()
                .map(|(src, span)| (src, vec![span])),
        }
    }

    pub fn source_and_span_mut(&mut self) -> Option<(&mut NamedSource<String>, &mut SourceSpan)> {
        match self {
            Self::Parse { src, span, .. }
            | Self::FrozenAssign { src, span, .. }
            | Self::MissingFieldInit { src, span, .. }
            | Self::UnknownName { src, span, .. }
            | Self::SelfOutsideImpl { src, span, .. }
            | Self::TypeVarImportRejected { src, span, .. }
            | Self::TypingAliasDeprecated { src, span, .. }
            | Self::Deprecated { src, span, .. }
            | Self::UnknownKwarg { src, span, .. }
            | Self::MissingReturn { src, span, .. }
            | Self::MissingInitialiser { src, span, .. }
            | Self::ImplicitAny { src, span, .. }
            | Self::NoBlockShadow { src, span, .. }
            | Self::TypeMismatch { src, span, .. }
            | Self::TypeReassignMismatch { src, span, .. }
            | Self::OperatorTypeMismatch { src, span, .. }
            | Self::TupleIndexOutOfRange { src, span, .. }
            | Self::UnpackArity { src, span, .. }
            | Self::InvalidClassBases { src, span, .. }
            | Self::NullableUse { src, span, .. }
            | Self::ResultErrorMismatch { src, span, .. }
            | Self::WrongArgCount { src, span, .. }
            | Self::MissingArgument { src, span, .. }
            | Self::NotCallable { src, span, .. }
            | Self::GeneratorReturnType { src, span, .. }
            | Self::ManualInit { src, span, .. }
            | Self::FieldDefaultOrdering { src, span, .. }
            | Self::MissingAwait { src, span, .. }
            | Self::NonExhaustiveMatch { src, span, .. }
            | Self::AliasNotAClass { src, span, .. }
            | Self::InvalidQuestionOp { src, span, .. }
            | Self::UnusedImport { src, span, .. }
            | Self::LazyUsage { src, span, .. }
            | Self::ExtendBuiltin { src, span, .. }
            | Self::ReservedName { src, span, .. }
            | Self::HiddenSourceCharacter { src, span, .. }
            | Self::FreezeShallowField { src, span, .. }
            | Self::RequiresNewerPython { src, span, .. }
            | Self::StdlibModuleShadow { src, span, .. }
            | Self::UnsafeValueLeak { src, span, .. }
            | Self::StubMismatch { src, span, .. }
            | Self::ImpurePureFn { src, span, .. }
            | Self::InterfaceIsinstance { src, span, .. }
            | Self::InterfaceNotConforming { src, span, .. }
            | Self::TypeVarBoundViolation { src, span, .. }
            | Self::KindMismatch { src, span, .. }
            | Self::AttributeNotFound { src, span, .. }
            | Self::MethodInClassBody { src, span, .. }
            | Self::ClassAttrShadowsSlot { src, span, .. }
            | Self::MissingAnnotation { src, span, .. }
            | Self::MissingBindingKind { src, span, .. }
            | Self::AutoGatherMissed { src, span, .. }
            | Self::GatherOpportunity { src, span, .. }
            | Self::PerfMembershipInLoop { src, span, .. }
            | Self::PerfListShiftInLoop { src, span, .. }
            | Self::PerfStrConcatInLoop { src, span, .. }
            | Self::PerfSortInLoop { src, span, .. }
            | Self::PerfSortedFirst { src, span, .. }
            | Self::PerfKeysMembership { src, span, .. }
            | Self::LazyImportOpportunity { src, span, .. }
            | Self::ParallelOpportunity { src, span, .. }
            | Self::SharedMutAcrossTasks { src, span, .. }
            | Self::MainNotCalled { src, span, .. }
            | Self::UnknownModule { src, span, .. }
            | Self::DuplicateClass { src, span, .. }
            | Self::DuplicateMethod { src, span, .. }
            | Self::ImplUnknownClass { src, span, .. }
            | Self::CyclicTypeAlias { src, span, .. }
            | Self::BlockingInAsync { src, span, .. }
            | Self::ResourceNotManaged { src, span, .. }
            | Self::DivByZeroLiteral { src, span, .. }
            | Self::NewtypeViolation { src, span, .. }
            | Self::FreezeNotFreezable { src, span, .. }
            | Self::NewtypeInvalidBase { src, span, .. }
            | Self::UseOfUninitialised { src, span, .. }
            | Self::PossiblyUnbound { src, span, .. }
            | Self::InvalidPattern { src, span, .. }
            | Self::GoOutsideAsync { src, span, .. }
            | Self::PubNameCollision { src, span, .. }
            | Self::PubStarOutsideInit { src, span, .. }
            | Self::AsyncWithoutAwait { src, span, .. }
            | Self::OrphanPyImport { src, span, .. }
            | Self::PythonSemanticDrift { src, span, .. }
            | Self::SecretLiteralInline { src, span, .. }
            | Self::ComptimeAt { src, span, .. }
            | Self::EmptyCollectionNoAnnotation { src, span, .. }
            | Self::TypingAliasInAnnotation { src, span, .. }
            | Self::MutableDefaultParam { src, span, .. }
            | Self::IsLiteralComparison { src, span, .. }
            | Self::IncompatibleOverride { src, span, .. }
            | Self::LoopClosureCapture { src, span, .. }
            | Self::FrozenInheritanceConflict { src, span, .. }
            | Self::RaiseNonException { src, span, .. }
            | Self::NotAContextManager { src, span, .. }
            | Self::ReturnInExceptStar { src, span, .. }
            | Self::ImplForwardReference { src, span, .. }
            | Self::GoNeedsCoroutine { src, span, .. }
            | Self::GenericAt { src, span, .. } => Some((src, span)),
            #[allow(unreachable_patterns)]
            _ => None,
        }
    }
}

impl TycError {
    /// Construct a [`TycError::Io`] from a [`std::io::Error`].
    pub fn io(path: impl Into<String>, cause: &dyn std::error::Error) -> Self {
        Self::Io {
            path: path.into(),
            cause: cause.to_string(),
        }
    }

    /// Construct a [`TycError::Generic`] from any string-like message.
    pub fn generic(message: impl Into<String>) -> Self {
        Self::Generic {
            message: message.into(),
        }
    }

    /// Construct a [`TycError::Parse`] from a parser error.
    ///
    /// The raw `message` from the Python parser is fed verbatim into
    /// the label, but [`parse_error_hint`] inspects it (plus the
    /// surrounding source) to recover a Typhon-specific suggestion
    /// for known shapes: multi-line `|>` chains without parens
    /// (FINDINGS #34) and `freeze let` inside a function
    /// (FINDINGS #35). Anything unrecognised falls through with
    /// `suggestion = None` so miette omits the help block.
    pub fn parse(
        path: impl Into<String>,
        source: impl Into<String>,
        message: impl Into<String>,
        offset: usize,
    ) -> Self {
        let path = path.into();
        let source = source.into();
        let message = message.into();
        let suggestion = parse_error_hint(&message, &source, offset);
        let span = SourceSpan::new(SourceOffset::from(offset), 0usize);
        Self::Parse {
            src: NamedSource::new(path.clone(), source),
            path,
            message,
            suggestion,
            span,
        }
    }

    /// Construct an [`TycError::UnknownName`] diagnostic.
    pub fn unknown_name(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::UnknownName {
            name: name.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct an [`TycError::SelfOutsideImpl`] diagnostic.
    pub fn self_outside_impl(
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::SelfOutsideImpl {
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::TypeVarImportRejected`] diagnostic.
    pub fn typevar_import_rejected(
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::TypeVarImportRejected {
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::TypingAliasDeprecated`] diagnostic for a
    /// capitalised `typing.<Name>` alias of a lowercase built-in.
    pub fn typing_alias_deprecated(
        name: impl Into<String>,
        lower: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::TypingAliasDeprecated {
            name: name.into(),
            lower: lower.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::Deprecated`] diagnostic. `what` names the
    /// API as written at the use site; `message` is its PEP 702 message.
    pub fn deprecated(
        what: impl Into<String>,
        message: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::Deprecated {
            what: what.into(),
            message: message.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::UnknownKwarg`] diagnostic. `suggestion`
    /// should be a complete help message — typically either "did you
    /// mean `<candidate>`?" (when a close match exists) or a listing
    /// of every accepted parameter name.
    pub fn unknown_kwarg(
        fn_name: impl Into<String>,
        kwarg: impl Into<String>,
        suggestion: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::UnknownKwarg {
            fn_name: fn_name.into(),
            kwarg: kwarg.into(),
            suggestion: suggestion.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::MissingReturn`] diagnostic.
    pub fn missing_return(
        fn_name: impl Into<String>,
        ret_type: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::MissingReturn {
            fn_name: fn_name.into(),
            ret_type: ret_type.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::MissingInitialiser`] diagnostic.
    pub fn missing_initialiser(
        keyword: impl Into<String>,
        name: impl Into<String>,
        annotation: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::MissingInitialiser {
            keyword: keyword.into(),
            name: name.into(),
            annotation: annotation.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::ImplicitAny`] diagnostic.
    pub fn implicit_any(
        kind: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::ImplicitAny {
            kind: kind.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::NoBlockShadow`] diagnostic.
    #[allow(clippy::too_many_arguments)]
    pub fn no_block_shadow(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        decl_offset: usize,
        decl_length: usize,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::NoBlockShadow {
            name: name.into(),
            src: NamedSource::new(path.into(), source.into()),
            decl_span: SourceSpan::new(SourceOffset::from(decl_offset), decl_length),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::TypeMismatch`] diagnostic.
    ///
    /// The help text is computed at construction time. For the common
    /// invariant-collection case (`list[Sub]` flowing into `list[Super]`,
    /// likewise `dict`/`set`) the suggestion points at the covariant
    /// read-only view (`Sequence[Super]` / `Mapping[K, V]`) instead of
    /// the unhelpful "widen to `list[Super] | list[Sub]`" union which is
    /// never what the user wants. FINDINGS #37.
    pub fn type_mismatch(
        expected: impl Into<String>,
        actual: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        let expected: String = expected.into();
        let actual: String = actual.into();
        let suggestion = type_mismatch_help(&expected, &actual);
        Self::TypeMismatch {
            expected,
            actual,
            suggestion,
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::TypeReassignMismatch`] diagnostic that
    /// points at both the offending assignment and the original
    /// declaration site, with help text explaining what `mut` permits.
    #[allow(clippy::too_many_arguments)]
    pub fn type_reassign_mismatch(
        name: impl Into<String>,
        expected: impl Into<String>,
        actual: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
        decl_offset: usize,
        decl_length: usize,
    ) -> Self {
        Self::TypeReassignMismatch {
            name: name.into(),
            expected: expected.into(),
            actual: actual.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
            decl_span: SourceSpan::new(SourceOffset::from(decl_offset), decl_length.max(1)),
        }
    }

    /// Construct a [`TycError::OperatorTypeMismatch`] diagnostic.
    pub fn operator_type_mismatch(
        op: impl Into<String>,
        lhs: impl Into<String>,
        rhs: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::OperatorTypeMismatch {
            op: op.into(),
            lhs: lhs.into(),
            rhs: rhs.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    pub fn invalid_class_bases(
        class: impl Into<String>,
        reason: impl Into<String>,
        help: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::InvalidClassBases {
            class: class.into(),
            reason: reason.into(),
            help: help.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    pub fn unpack_arity(
        arity: usize,
        targets: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::UnpackArity {
            arity,
            targets: targets.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    /// Construct a [`TycError::TupleIndexOutOfRange`] diagnostic.
    pub fn tuple_index_out_of_range(
        arity: usize,
        index: i64,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::TupleIndexOutOfRange {
            arity,
            index,
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    /// Construct a [`TycError::NullableUse`] diagnostic for a `T | None`
    /// value used where `T` is required.
    pub fn nullable_use(
        name: impl Into<String>,
        expected: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        let name = name.into();
        let expected = expected.into();
        Self::NullableUse {
            headline: format!("possibly-None value used where `{expected}` is required"),
            advice: format!(
                "guard the value with `if {name} is not None:` to narrow it to `{expected}`"
            ),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
            note: format!("value is `{expected} | None` here"),
        }
    }

    /// The rendered `help:` text, for callers (and tests) that do not depend
    /// on miette themselves.
    pub fn help_text(&self) -> Option<String> {
        Diagnostic::help(self).map(|h| h.to_string())
    }

    /// Re-word a [`TycError::NullableUse`] whose value the function already
    /// checks for `None` (`guard` is that check's line, as written) in a
    /// way the checker could not carry to this use. "Add a guard" is wrong
    /// advice when the guard is three lines up (review 2026-10-03 §4.2,
    /// W1-03); say why the narrowing may have been lost and how to keep it.
    /// Any other diagnostic is returned unchanged.
    #[must_use]
    pub fn with_existing_guard(mut self, name: &str, guard: &str) -> Self {
        if let Self::NullableUse { advice, .. } = &mut self {
            let guard = guard.trim();
            *advice = match name.rsplit_once('.') {
                // A field path: the usual cause is a call or assignment in
                // between that may rebind the field (or another alias of
                // the object). A local copy cannot be rebound behind the
                // checker's back.
                Some((_, field)) => format!(
                    "`{name}` is already checked above (`{guard}`), but that narrowing does not \
                     reach this use: a call, assignment, `await` or `yield` in between may have \
                     changed the field, or the check is on another path. Copy it into a local \
                     and guard that instead (`let {field} = {name}`, then `if {field} is not \
                     None:` and use `{field}`), or repeat the check right before this use"
                ),
                // A local: it was reassigned in between, the check is on
                // another path, or this use is in a closure that may run
                // after a later reassignment.
                None => format!(
                    "`{name}` is already checked above (`{guard}`), but that narrowing does not \
                     reach this use: `{name}` may be reassigned in between, the check may be on \
                     another path, or this use is inside a closure that can run after a later \
                     reassignment. Repeat the check right before this use, or bind the checked \
                     value to a new `let` name and use that"
                ),
            };
        }
        self
    }

    /// Construct a [`TycError::NullableUse`] diagnostic for a value whose
    /// type is exactly `None` — `None.attr`, `None[0]`, or the result of a
    /// `-> None` function used as a receiver or operand. Same code, since it
    /// is the same runtime failure (an operation on `None`), but the wording
    /// must not suggest a narrowing guard: there is no non-None case to
    /// narrow to.
    pub fn nullable_use_always_none(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        let name = name.into();
        Self::NullableUse {
            headline: "`None` used where a non-None value is required".to_owned(),
            advice: format!(
                "`{name}` has type `None`, not `T | None`, so no `is not None` guard \
                 can narrow it — give it a non-None value, or remove this use"
            ),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
            note: format!("`{name}` is always `None` here"),
        }
    }

    /// Construct a [`TycError::ResultErrorMismatch`] diagnostic.
    pub fn result_error_mismatch(
        expected_err: impl Into<String>,
        actual_err: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::ResultErrorMismatch {
            expected_err: expected_err.into(),
            actual_err: actual_err.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::WrongArgCount`] diagnostic.
    ///
    /// When `expected == actual` the rendered message reads "expected N,
    /// got N", which is self-contradictory at the headline level. The
    /// upstream checker produces this shape when the call site passed
    /// every argument positionally but some of the parameters are
    /// keyword-only — the count comparison sums positional + kw-only,
    /// so it passes if you ignore the calling-convention mismatch.
    /// In that case the constructor populates the `#[help]` field with
    /// "pass them by name" so the user gets actionable advice. FINDINGS #36.
    pub fn wrong_arg_count(
        name: impl Into<String>,
        expected: usize,
        actual: usize,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        let name_s: String = name.into();
        let suggestion = if expected == actual {
            Some(format!(
                "`{name_s}` declares some parameters as keyword-only; \
                 pass them by name (e.g. `{name_s}(a=1, b=2)`)"
            ))
        } else {
            None
        };
        Self::WrongArgCount {
            name: name_s,
            expected,
            actual,
            suggestion,
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::MissingArgument`] diagnostic. `missing`
    /// must be non-empty — callers that can't identify a specific
    /// missing name should use [`TycError::wrong_arg_count`] instead.
    pub fn missing_argument(
        name: impl Into<String>,
        missing: Vec<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        let plural = if missing.len() == 1 { "" } else { "s" };
        let missing_list = missing
            .iter()
            .map(|n| format!("`{n}`"))
            .collect::<Vec<_>>()
            .join(", ");
        Self::MissingArgument {
            name: name.into(),
            missing,
            missing_list,
            plural,
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::NotCallable`] diagnostic.
    pub fn not_callable(
        typ: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::NotCallable {
            typ: typ.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::GeneratorReturnType`] diagnostic.
    pub fn generator_return_type(
        fn_name: impl Into<String>,
        returned: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::GeneratorReturnType {
            fn_name: fn_name.into(),
            returned: returned.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::ManualInit`] diagnostic.
    pub fn manual_init(
        class_name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::ManualInit {
            class_name: class_name.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::FieldDefaultOrdering`] diagnostic (R3-11).
    pub fn field_default_ordering(
        class_name: impl Into<String>,
        non_default: impl Into<String>,
        prior_default: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::FieldDefaultOrdering {
            class_name: class_name.into(),
            non_default: non_default.into(),
            prior_default: prior_default.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::MissingAwait`] diagnostic.
    pub fn missing_await(
        callee: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::MissingAwait {
            callee: callee.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::NonExhaustiveMatch`] diagnostic.
    pub fn non_exhaustive_match(
        union_name: impl Into<String>,
        missing: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::NonExhaustiveMatch {
            subject: format!("sealed union `{}`", union_name.into()),
            noun: "variant(s)",
            missing: missing.into(),
            help: "add a `case <Variant>():` arm for each missing variant, or add a `case _:` wildcard arm".into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// [`TycError::NonExhaustiveMatch`] over an `enum`: the missing values
    /// are its members.
    pub fn non_exhaustive_enum_match(
        enum_name: impl Into<String>,
        missing: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        let enum_name = enum_name.into();
        Self::NonExhaustiveMatch {
            help: format!(
                "add a `case {enum_name}.<MEMBER>:` arm for each missing member, or add a `case _:` wildcard arm"
            ),
            subject: format!("enum `{enum_name}`"),
            noun: "member(s)",
            missing: missing.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// [`TycError::NonExhaustiveMatch`] over any other closed subject —
    /// `Result[T, E]`, `T?`, `bool` or a literal union — named by its type
    /// (`on \`bool\``), since it is not a sealed union.
    pub fn non_exhaustive_closed_match(
        subject_type: impl Into<String>,
        missing: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        let missing = missing.into();
        let example = missing.split(", ").next().unwrap_or("_").to_owned();
        Self::NonExhaustiveMatch {
            subject: format!("`{}`", subject_type.into()),
            noun: "case(s)",
            help: format!(
                "add an arm for each missing case (e.g. `case {example}:`), or add a `case _:` wildcard arm"
            ),
            missing,
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::AliasNotAClass`] diagnostic.
    pub fn alias_not_a_class(
        alias: impl Into<String>,
        form: impl Into<String>,
        fix: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::AliasNotAClass {
            alias: alias.into(),
            form: form.into(),
            fix: fix.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::Comptime`] diagnostic.
    pub fn comptime(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Comptime {
            name: name.into(),
            message: message.into(),
        }
    }

    /// Construct a [`TycError::ComptimeAt`] diagnostic anchored at
    /// `offset..offset+length` of `source`, with `label` under the span.
    pub fn comptime_at(
        name: impl Into<String>,
        message: impl Into<String>,
        label: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::ComptimeAt {
            name: name.into(),
            message: message.into(),
            label: label.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::InvalidQuestionOp`] diagnostic.
    pub fn invalid_question_op(
        message: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::InvalidQuestionOp {
            message: message.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::UnusedImport`] diagnostic.
    pub fn unused_import(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::UnusedImport {
            name: name.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::LazyUsage`] diagnostic.
    pub fn lazy_usage(
        message: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::LazyUsage {
            message: message.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::StubMismatch`] diagnostic.
    pub fn stub_mismatch(
        message: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::StubMismatch {
            message: message.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::ReservedName`] error.
    pub fn reserved_name(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::ReservedName {
            name: name.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::FreezeShallowField`] warning.
    #[allow(clippy::too_many_arguments)]
    pub fn freeze_shallow_field(
        name: impl Into<String>,
        field: impl Into<String>,
        ty: impl Into<String>,
        class: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::FreezeShallowField {
            name: name.into(),
            field: field.into(),
            ty: ty.into(),
            class: class.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::HiddenSourceCharacter`] warning.
    pub fn hidden_source_character(
        what: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::HiddenSourceCharacter {
            what: what.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::StdlibModuleShadow`] warning. R2-4.
    pub fn stdlib_module_shadow(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::StdlibModuleShadow {
            name: name.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::RequiresNewerPython`] diagnostic.
    pub fn requires_newer_python(
        message: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::RequiresNewerPython {
            message: message.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::ExtendBuiltin`] diagnostic.
    pub fn extend_builtin(
        message: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::ExtendBuiltin {
            message: message.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::UnsafeValueLeak`] diagnostic. O14 / FINDINGS #107.
    ///
    /// `cast` is the checked cast to suggest (`data as! int`), or `None`
    /// when the target has no runtime check `as!` could perform (a
    /// `Callable`, a bare type parameter, …). An annotated re-bind outside
    /// the block (`let typed: T = name`) is never suggested: it is itself a
    /// concrete boundary and is reported the same way.
    pub fn unsafe_value_leak(
        name: impl Into<String>,
        return_ty: impl Into<String>,
        cast: Option<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        let name = name.into();
        let return_ty = return_ty.into();
        let annotate = format!(
            "annotate the binding inside `unsafe:` (`let {name}: {return_ty} = …`) so the compiler can verify the crossing"
        );
        let help = match cast {
            Some(cast) => format!("check the type at the boundary with `{cast}`, or {annotate}"),
            None => format!("{annotate}; `as!` cannot check `{return_ty}` at runtime"),
        };
        Self::UnsafeValueLeak {
            help,
            name,
            return_ty,
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::ImpurePureFn`] diagnostic.
    pub fn impure_pure_fn(
        name: impl Into<String>,
        reason: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::ImpurePureFn {
            name: name.into(),
            reason: reason.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::InterfaceIsinstance`] diagnostic.
    pub fn interface_isinstance(
        interface: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::InterfaceIsinstance {
            interface: interface.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::InterfaceNotConforming`] diagnostic.
    pub fn interface_not_conforming(
        interface: impl Into<String>,
        actual: impl Into<String>,
        missing: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::InterfaceNotConforming {
            interface: interface.into(),
            actual: actual.into(),
            missing: missing.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::TypeVarBoundViolation`] diagnostic.
    pub fn typevar_bound_violation(
        typevar: impl Into<String>,
        actual: impl Into<String>,
        bound: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::TypeVarBoundViolation {
            typevar: typevar.into(),
            actual: actual.into(),
            bound: bound.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    /// Construct a [`TycError::KindMismatch`] diagnostic. `message` and
    /// `help` are fully composed by the caller (the type checker), which
    /// has the constructor name and arities in hand.
    pub fn kind_mismatch(
        message: impl Into<String>,
        help: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::KindMismatch {
            message: message.into(),
            help: help.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    /// Construct a [`TycError::AttributeNotFound`] diagnostic.
    pub fn attribute_not_found(
        attr: impl Into<String>,
        recv_type: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::AttributeNotFound {
            attr: attr.into(),
            recv_type: recv_type.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::MethodInClassBody`] diagnostic.
    pub fn method_in_class_body(
        class: impl Into<String>,
        method: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::MethodInClassBody {
            class: class.into(),
            method: method.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::ClassAttrShadowsSlot`] diagnostic.
    pub fn class_attr_shadows_slot(
        class: impl Into<String>,
        field: impl Into<String>,
        field_value_hint: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::ClassAttrShadowsSlot {
            class: class.into(),
            field: field.into(),
            field_value_hint: field_value_hint.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::MissingAnnotation`] diagnostic. `what` is the
    /// human-readable description of what's unannotated (e.g. `parameter
    /// `name`` or `return type`).
    pub fn missing_annotation(
        function: impl Into<String>,
        what: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::MissingAnnotation {
            function: function.into(),
            what: what.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::MissingBindingKind`] diagnostic.
    pub fn missing_binding_kind(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::MissingBindingKind {
            name: name.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::AutoGatherMissed`] advice diagnostic.
    pub fn auto_gather_missed(
        missing: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::AutoGatherMissed {
            missing: missing.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::GatherOpportunity`] advice diagnostic.
    pub fn gather_opportunity(
        count: usize,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::GatherOpportunity {
            count,
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::PerfMembershipInLoop`] advice diagnostic.
    pub fn perf_membership_in_loop(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::PerfMembershipInLoop {
            name: name.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::PerfListShiftInLoop`] advice diagnostic.
    /// `op` is the human-readable operation (e.g. `insert(0, …)`).
    pub fn perf_list_shift_in_loop(
        op: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::PerfListShiftInLoop {
            op: op.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::PerfStrConcatInLoop`] advice diagnostic.
    pub fn perf_str_concat_in_loop(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::PerfStrConcatInLoop {
            name: name.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::PerfSortInLoop`] advice diagnostic.
    pub fn perf_sort_in_loop(
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::PerfSortInLoop {
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::PerfSortedFirst`] advice diagnostic.
    /// `which` is the subscript form (`[0]` / `[-1]`) and `builtin` the
    /// suggested replacement (`min` / `max`).
    pub fn perf_sorted_first(
        which: impl Into<String>,
        builtin: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::PerfSortedFirst {
            which: which.into(),
            builtin: builtin.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::PerfKeysMembership`] advice diagnostic.
    pub fn perf_keys_membership(
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::PerfKeysMembership {
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::LazyImportOpportunity`] advice diagnostic.
    pub fn lazy_import_opportunity(
        module: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::LazyImportOpportunity {
            module: module.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::ParallelOpportunity`] advice diagnostic.
    /// `shape` names the parallelisable form (e.g. `"comprehension"`,
    /// `"int accumulator loop"`); `hint` is the actionable advice (which knob
    /// to flip, or the float-reordering refactor note).
    pub fn parallel_opportunity(
        shape: impl Into<String>,
        hint: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::ParallelOpportunity {
            shape: shape.into(),
            hint: hint.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::SharedMutAcrossTasks`] advice diagnostic.
    pub fn shared_mut_across_tasks(
        callee: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::SharedMutAcrossTasks {
            callee: callee.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::MainNotCalled`] advice diagnostic.
    pub fn main_not_called(
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::MainNotCalled {
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::UnknownModule`] diagnostic.
    pub fn unknown_module(
        module: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::UnknownModule {
            module: module.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::FrozenAssign`] diagnostic.
    pub fn frozen_assign(
        class: impl Into<String>,
        field: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::FrozenAssign {
            class: class.into(),
            field: field.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::MissingFieldInit`] diagnostic. `missing`
    /// is the comma-separated list of unassigned required field
    /// names; `first_missing` is the first one (also surfaced in the
    /// help text so the user sees an actionable fix).
    pub fn missing_field_init(
        class: impl Into<String>,
        missing: impl Into<String>,
        first_missing: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::MissingFieldInit {
            class: class.into(),
            missing: missing.into(),
            first_missing: first_missing.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::DuplicateClass`] diagnostic.
    pub fn duplicate_class(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::DuplicateClass {
            name: name.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::DuplicateMethod`] diagnostic.
    pub fn duplicate_method(
        class_name: impl Into<String>,
        method: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::DuplicateMethod {
            class_name: class_name.into(),
            method: method.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::ImplUnknownClass`] diagnostic.
    pub fn impl_unknown_class(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::ImplUnknownClass {
            name: name.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::CyclicTypeAlias`] diagnostic.
    pub fn cyclic_type_alias(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::CyclicTypeAlias {
            name: name.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::BlockingInAsync`] diagnostic.
    pub fn blocking_in_async(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::BlockingInAsync {
            name: name.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::ResourceNotManaged`] diagnostic.
    pub fn resource_not_managed(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::ResourceNotManaged {
            name: name.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::DivByZeroLiteral`] diagnostic.
    pub fn div_by_zero_literal(
        op: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::DivByZeroLiteral {
            op: op.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::NewtypeViolation`] diagnostic.
    pub fn newtype_violation(
        name: impl Into<String>,
        base: impl Into<String>,
        arg_type: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        let arg_type = arg_type.into();
        // Help text shows `{name}({arg_type_short})` — when the actual
        // is the same name as the base (e.g. `int` against an `int`-
        // newtype, the boundary case), drop the verbose type and just
        // suggest the bare wrap call so the help reads cleanly.
        let arg_type_short = if arg_type.contains(['[', '|', '<']) {
            // Compound type — keep as-is so the hint is at least
            // unambiguous, even if verbose.
            arg_type.clone()
        } else {
            // Primitive / single-identifier — use a placeholder so the
            // help doesn't read `UserId(int)` as if `int` were a value.
            "value".to_owned()
        };
        Self::NewtypeViolation {
            name: name.into(),
            base: base.into(),
            arg_type,
            arg_type_short,
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::FreezeNotFreezable`] diagnostic.
    pub fn freeze_not_freezable(
        name: impl Into<String>,
        kind: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::FreezeNotFreezable {
            name: name.into(),
            kind: kind.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::NewtypeInvalidBase`] diagnostic.
    /// FINDINGS v0.7.1 #14.
    pub fn newtype_invalid_base(
        name: impl Into<String>,
        base_kind: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::NewtypeInvalidBase {
            name: name.into(),
            base_kind: base_kind.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::AsyncWithoutAwait`] diagnostic.
    pub fn async_without_await(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::AsyncWithoutAwait {
            name: name.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::UseOfUninitialised`] diagnostic for a
    /// read of a declare-only `let NAME: T` binding on a path where
    /// no preceding statement assigned it.
    pub fn use_of_uninitialised(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        use_offset: usize,
        use_length: usize,
        decl_offset: usize,
        decl_length: usize,
    ) -> Self {
        Self::UseOfUninitialised {
            name: name.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(use_offset), use_length),
            decl_span: SourceSpan::new(SourceOffset::from(decl_offset), decl_length),
        }
    }

    /// Construct a [`TycError::GoOutsideAsync`] error for a `go` spawn that
    /// sits outside any `async def`.
    pub fn go_outside_async(
        callee: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::GoOutsideAsync {
            callee: callee.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::PossiblyUnbound`] warning for a read of a
    /// function-local name that may not (or certainly does not) have a
    /// binding on the path that reaches it.
    pub fn possibly_unbound(
        name: impl Into<String>,
        reason: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::PossiblyUnbound {
            name: name.into(),
            reason: reason.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::InvalidPattern`] error for a `match`
    /// pattern the CPython compiler rejects.
    pub fn invalid_pattern(
        reason: impl Into<String>,
        fix: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::InvalidPattern {
            reason: reason.into(),
            fix: fix.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::PubNameCollision`] diagnostic for a
    /// name aggregated by `pub *` and exported by two distinct
    /// sibling modules.
    pub fn pub_name_collision(
        name: impl Into<String>,
        first: impl Into<String>,
        second: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::PubNameCollision {
            name: name.into(),
            first: first.into(),
            second: second.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct a [`TycError::PubStarOutsideInit`] advice for a
    /// `pub *` line in a non-`__init__.ty` module.
    pub fn pub_star_outside_init(
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::PubStarOutsideInit {
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length),
        }
    }

    /// Construct an [`TycError::ImmutableAssign`] diagnostic.
    pub fn immutable_assign(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        declaration_offset: usize,
        declaration_len: usize,
        assignment_offset: usize,
        assignment_len: usize,
    ) -> Self {
        let path = path.into();
        let source = source.into();
        Self::ImmutableAssign {
            name: name.into(),
            src: NamedSource::new(path, source),
            declaration: SourceSpan::new(SourceOffset::from(declaration_offset), declaration_len),
            assignment: SourceSpan::new(SourceOffset::from(assignment_offset), assignment_len),
        }
    }

    /// Construct a [`TycError::PatternShadowsOuter`] diagnostic.
    pub fn pattern_shadows_outer(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        declaration_offset: usize,
        declaration_len: usize,
        capture_offset: usize,
        capture_len: usize,
    ) -> Self {
        let path = path.into();
        let source = source.into();
        Self::PatternShadowsOuter {
            name: name.into(),
            src: NamedSource::new(path, source),
            declaration: SourceSpan::new(SourceOffset::from(declaration_offset), declaration_len),
            capture: SourceSpan::new(SourceOffset::from(capture_offset), capture_len),
        }
    }

    /// Construct a [`TycError::InvalidConfigValue`] diagnostic for a
    /// `typhon.toml` value that's not in the allowed set for its key.
    pub fn invalid_config_value(
        key: impl Into<String>,
        value: impl Into<String>,
        allowed: impl Into<String>,
        path: impl Into<String>,
    ) -> Self {
        Self::InvalidConfigValue {
            key: key.into(),
            value: value.into(),
            allowed: allowed.into(),
            path: path.into(),
        }
    }

    /// Construct a [`TycError::OrphanPyImport`] warning for a relative `.py`
    /// import that resolves outside the project's `src/` tree.
    pub fn orphan_py_import(
        import_path: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::OrphanPyImport {
            import_path: import_path.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    /// Construct a [`TycError::PythonSemanticDrift`] warning surfaced by the
    /// Phase 5 Python-semantic-alignment regression sweep.
    pub fn python_semantic_drift(
        expression: impl Into<String>,
        detail: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::PythonSemanticDrift {
            expression: expression.into(),
            detail: detail.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    /// Construct a [`TycError::ContainsSecretLiteral`] warning for a
    /// `comptime` binding whose name matches the secret-suffix heuristic.
    pub fn contains_secret_literal(name: impl Into<String>, env_key: impl Into<String>) -> Self {
        Self::ContainsSecretLiteral {
            name: name.into(),
            env_key: env_key.into(),
        }
    }

    /// Construct a [`TycError::SecretLiteralInline`] warning for a plain
    /// `let` / `mut` / module-level binding whose name matches the secret
    /// suffix heuristic AND whose RHS is a raw string literal.
    pub fn secret_literal_inline(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::SecretLiteralInline {
            name: name.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    /// Construct a [`TycError::EmptyCollectionNoAnnotation`] warning for
    /// an empty collection literal bound without an explicit annotation.
    pub fn empty_collection_no_annotation(
        name: impl Into<String>,
        literal: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::EmptyCollectionNoAnnotation {
            name: name.into(),
            literal: literal.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    /// Construct a [`TycError::LoopClosureCapture`] warning.
    pub fn loop_closure_capture(
        name: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::LoopClosureCapture {
            name: name.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    /// Construct a [`TycError::IncompatibleOverride`] warning.
    #[allow(clippy::too_many_arguments)]
    pub fn incompatible_override(
        class_name: impl Into<String>,
        method: impl Into<String>,
        base: impl Into<String>,
        reason: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::IncompatibleOverride {
            class_name: class_name.into(),
            method: method.into(),
            base: base.into(),
            reason: reason.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    /// Construct a [`TycError::FrozenInheritanceConflict`] diagnostic.
    /// `child_frozen` is the child's frozen-ness; the base has the opposite.
    #[allow(clippy::too_many_arguments)]
    pub fn frozen_inheritance_conflict(
        child: impl Into<String>,
        parent: impl Into<String>,
        child_frozen: bool,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        let (child_kind, parent_kind) = if child_frozen {
            ("frozen", "not frozen")
        } else {
            ("not frozen", "frozen")
        };
        Self::FrozenInheritanceConflict {
            child: child.into(),
            parent: parent.into(),
            child_kind: child_kind.to_owned(),
            parent_kind: parent_kind.to_owned(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    /// Construct a [`TycError::RaiseNonException`] diagnostic. `value` is a
    /// short rendering of the offending operand's type (e.g. `int`, `Problem`).
    pub fn raise_non_exception(
        value: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::RaiseNonException {
            value: value.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    /// Construct a [`TycError::NotAContextManager`] diagnostic. `is_async`
    /// selects the `async with` wording and the `__aenter__`/`__aexit__`
    /// protocol; `method` is the specific missing dunder.
    #[allow(clippy::too_many_arguments)]
    pub fn not_a_context_manager(
        ty: impl Into<String>,
        method: impl Into<String>,
        is_async: bool,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        let (desc, with_kw) = if is_async {
            ("an async context manager", "async with")
        } else {
            ("a context manager", "with")
        };
        Self::NotAContextManager {
            ty: ty.into(),
            desc: desc.to_owned(),
            method: method.into(),
            with_kw: with_kw.to_owned(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    /// Construct a [`TycError::ReturnInExceptStar`] error. `keyword` is the
    /// offending statement keyword — `return`, `break`, or `continue`.
    pub fn return_in_except_star(
        keyword: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::ReturnInExceptStar {
            keyword: keyword.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    /// Construct a [`TycError::GenericAt`]: a free-form message at a
    /// location, with `label` under the span.
    pub fn generic_at(
        message: impl Into<String>,
        label: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::GenericAt {
            message: message.into(),
            label: label.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    /// Construct a [`TycError::GoNeedsCoroutine`]. `call` is the spawned
    /// expression as written (`work(1)`), `actual` its type.
    pub fn go_needs_coroutine(
        call: impl Into<String>,
        actual: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::GoNeedsCoroutine {
            call: call.into(),
            actual: actual.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    /// Construct a [`TycError::ImplForwardReference`] error. `why` says what
    /// keeps `method` in the class body instead of at its `impl` block.
    #[allow(clippy::too_many_arguments)]
    pub fn impl_forward_reference(
        name: impl Into<String>,
        class: impl Into<String>,
        method: impl Into<String>,
        why: &str,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        let name = name.into();
        let class = class.into();
        let method = method.into();
        let help = format!(
            "`{method}` must stay in the body of `class {class}` ({why}), and a method's \
             decorators and parameter defaults run when its class is created. Bind `{name}` \
             above `class {class}`, or default the parameter to `None` and read `{name}` inside \
             the method body"
        );
        Self::ImplForwardReference {
            name,
            class,
            method,
            help,
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    /// Construct a [`TycError::IsLiteralComparison`] warning.
    pub fn is_literal_comparison(
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::IsLiteralComparison {
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    /// Construct a [`TycError::MutableDefaultParam`] warning.
    pub fn mutable_default_param(
        name: impl Into<String>,
        literal: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::MutableDefaultParam {
            name: name.into(),
            literal: literal.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }

    /// Construct a [`TycError::TypingAliasInAnnotation`] warning for a
    /// deprecated `typing.<Name>` alias referenced from an annotation.
    pub fn typing_alias_in_annotation(
        name: impl Into<String>,
        suggestion: impl Into<String>,
        path: impl Into<String>,
        source: impl Into<String>,
        offset: usize,
        length: usize,
    ) -> Self {
        Self::TypingAliasInAnnotation {
            name: name.into(),
            suggestion: suggestion.into(),
            src: NamedSource::new(path.into(), source.into()),
            span: SourceSpan::new(SourceOffset::from(offset), length.max(1)),
        }
    }
}

/// Compute a dedup key for `e`: `(code, rendered message)`. Stable
/// across copies of the same diagnostic produced by per-variant impl
/// distribution (B24).
fn diag_dedupe_key(e: &TycError) -> (String, String) {
    use miette::Diagnostic;
    let code = e
        .code()
        .map(|c| c.to_string())
        .unwrap_or_else(|| "<no-code>".to_owned());
    let message = format!("{}", e);
    (code, message)
}

/// Compute the label-span key for `e` — every label's `offset:len`,
/// joined in order — remapping an offset that falls inside a synthetic
/// distributed `impl` copy back onto the first (real-source-aligned)
/// block when a [`BlockRemap`] is available. All labels participate:
/// a multi-label diagnostic like `immutable_assign` (declaration +
/// assignment) reports two different assignment sites as two distinct
/// errors even though the declaration label is shared. Diagnostics
/// with no labels yield an empty key (they dedupe on code + message
/// alone, as before).
fn diag_span_key(e: &TycError, remap: Option<&BlockRemap>) -> String {
    use miette::Diagnostic;
    let mut key = String::new();
    if let Some(labels) = e.labels() {
        for l in labels {
            let offset = match remap {
                Some(r) => r.remap_offset(l.inner().offset()),
                None => l.inner().offset(),
            };
            use std::fmt::Write;
            let _ = write!(key, "{}:{};", offset, l.inner().len());
        }
    }
    key
}

/// A list of diagnostics collected during a compiler phase.
#[derive(Debug, Default, Clone)]
pub struct Diagnostics {
    errors: Vec<TycError>,
    warnings: Vec<TycError>,
}

/// Byte offset of the start of every line in `text` (always at least one
/// entry, for the first line).
fn line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0];
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' && i + 1 < text.len() {
            starts.push(i + 1);
        }
    }
    starts
}

impl Diagnostics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_error(&mut self, e: TycError) {
        self.errors.push(e);
    }

    pub fn push_warning(&mut self, w: TycError) {
        self.warnings.push(w);
    }

    pub fn extend(&mut self, other: Diagnostics) {
        self.errors.extend(other.errors);
        self.warnings.extend(other.warnings);
    }

    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }

    pub fn errors(&self) -> &[TycError] {
        &self.errors
    }

    /// Relocate every diagnostic anchored to `expanded` (the preprocessed
    /// buffer the parser and checker saw) onto `original` (the `.ty` text the
    /// user wrote), through `line_map[expanded_line] = original_line`.
    ///
    /// Sugar expansion inserts and removes lines, so a byte offset into the
    /// expanded buffer names the wrong line of the file — every diagnostic
    /// below a `?`, `gather:` or `with`-chain expansion reported the
    /// preprocessed buffer's line number, and the LSP could publish a range
    /// past the end of the document. The column is carried across unchanged
    /// (rewritten lines shift by at most a keyword) and clamped to the target
    /// line; a span that would run past the end of its line is shortened.
    /// Diagnostics already anchored to a different text (the `?` validator
    /// reports against the original source) are left alone.
    pub fn remap_lines(
        &mut self,
        expanded: &str,
        line_map: &[usize],
        original_name: &str,
        original: &str,
    ) {
        if line_map.is_empty() || expanded == original {
            return;
        }
        let expanded_starts = line_starts(expanded);
        let original_starts = line_starts(original);
        let original_line_len = |line: usize| -> usize {
            let start = original_starts[line];
            let end = original_starts
                .get(line + 1)
                .copied()
                .unwrap_or(original.len());
            original[start..end].trim_end_matches(['\n', '\r']).len()
        };
        let remap = |span: &mut SourceSpan| {
            let offset = span.offset().min(expanded.len());
            let line = match expanded_starts.binary_search(&offset) {
                Ok(l) => l,
                Err(l) => l.saturating_sub(1),
            };
            let col = offset - expanded_starts[line];
            let target = line_map
                .get(line)
                .copied()
                .unwrap_or(line)
                .min(original_starts.len().saturating_sub(1));
            let width = original_line_len(target);
            // A rewritten line (`go f(x)` → `…spawn(f(x))`) shifts columns,
            // so the carried column can land past the expression. When the
            // spanned text appears on the original line, anchor to the
            // occurrence nearest the carried column instead.
            let snippet = expanded
                .get(offset..(offset + span.len()).min(expanded.len()))
                .filter(|t| !t.is_empty() && !t.contains('\n'));
            let original_line = &original[original_starts[target]..original_starts[target] + width];
            let found = snippet.and_then(|t| {
                original_line
                    .match_indices(t)
                    .map(|(at, _)| at)
                    .min_by_key(|at| at.abs_diff(col))
            });
            if let (Some(at), Some(t)) = (found, snippet) {
                *span = SourceSpan::new(SourceOffset::from(original_starts[target] + at), t.len());
                return;
            }
            let new_col = col.min(width);
            let new_len = span.len().clamp(1, (width - new_col).max(1));
            *span = SourceSpan::new(
                SourceOffset::from(original_starts[target] + new_col),
                new_len,
            );
        };
        for err in self.errors.iter_mut().chain(self.warnings.iter_mut()) {
            let Some((src, spans)) = err.source_and_spans_mut() else {
                continue;
            };
            if src.inner().as_str() != expanded {
                continue;
            }
            *src = NamedSource::new(original_name, original.to_owned());
            // Every label moves, not only the primary one.
            for span in spans {
                remap(span);
            }
        }
    }

    /// Report every diagnostic under `name` instead of the file it was
    /// produced from. `tyc run --compile <file>` stages the script into a
    /// temp scaffold, so without this the user is pointed at
    /// `/tmp/tyc-script-…/src/main.ty` rather than their own file.
    pub fn rename_source(&mut self, name: &str) {
        for err in self.errors.iter_mut().chain(self.warnings.iter_mut()) {
            let Some((src, _)) = err.source_and_spans_mut() else {
                continue;
            };
            *src = NamedSource::new(name, src.inner().clone());
        }
    }

    pub fn warnings(&self) -> &[TycError] {
        &self.warnings
    }

    /// Drop diagnostics that duplicate an earlier one in the same list.
    ///
    /// The dedup key is `(diagnostic code, rendered top-line message,
    /// every label span)` — span-aware, so two genuinely distinct
    /// occurrences of the same mistake on different source lines are BOTH
    /// reported (previously a `(code, message)`-only key silently swallowed
    /// every repeat of an identical error at a different location).
    ///
    /// The one place identical messages at *different* offsets must still
    /// collapse is B24: sealed-union `impl Alias:` distribution
    /// byte-duplicates the user's method body once per variant, so a
    /// method-level diagnostic (`missing_return`,
    /// `non_exhaustive_match`, …) fires once per synthetic copy. Callers
    /// pass the checked buffer plus the preprocessor's recorded
    /// `impl_distributed_lines`; spans inside a synthetic copy are
    /// remapped onto the first (real-source-aligned) block before keying,
    /// so per-copy duplicates share a key and collapse, while diagnostics
    /// in real source keep their own span. Pass an empty
    /// `distributed_lines` for a buffer with no distribution — the dedupe
    /// is then purely span-aware.
    pub fn dedupe_distributed(&mut self, source: &str, distributed_lines: &[usize]) {
        let remap = BlockRemap::from_sanitised(source, distributed_lines);
        let mut seen: std::collections::HashSet<(String, String, String)> =
            std::collections::HashSet::new();
        self.errors.retain(|e| {
            let (code, message) = diag_dedupe_key(e);
            let span = diag_span_key(e, remap.as_ref());
            seen.insert((code, message, span))
        });
        let mut seen_warn: std::collections::HashSet<(String, String, String)> =
            std::collections::HashSet::new();
        self.warnings.retain(|e| {
            let (code, message) = diag_dedupe_key(e);
            let span = diag_span_key(e, remap.as_ref());
            seen_warn.insert((code, message, span))
        });
    }

    pub fn error_count(&self) -> usize {
        self.errors.len()
    }

    pub fn warning_count(&self) -> usize {
        self.warnings.len()
    }

    /// Consume the `Diagnostics` and return `(errors, warnings)` as owned vectors,
    /// allowing callers to move diagnostics without cloning.
    pub fn into_parts(self) -> (Vec<TycError>, Vec<TycError>) {
        (self.errors, self.warnings)
    }

    /// Remove duplicate diagnostics — entries with the same `Display` text
    /// and diagnostic code are considered identical.  Deduplication preserves
    /// the first occurrence and drops subsequent ones.
    pub fn dedup(&mut self) {
        dedup_vec(&mut self.errors);
        dedup_vec(&mut self.warnings);
    }
}

/// Compute the user-facing help suggestion for a [`TycError::TypeMismatch`]
/// diagnostic. The default phrasing is the "widen to `expected | actual`"
/// hint that was previously baked into the `#[diagnostic(help(...))]`
/// attribute; this helper now sits in front of it so collection-shape
/// mismatches get a targeted suggestion instead.
///
/// Detection is purely textual (the diagnostics layer only sees the
/// already-rendered type display strings, not a `Type` enum); it keys on
/// the `list[`, `dict[`, `set[` head and only suggests covariant
/// alternatives when both sides share the same head. Anything else
/// falls back to the original "widen the annotation to `T | U`" hint.
/// FINDINGS #37.
fn type_mismatch_help(expected: &str, actual: &str) -> String {
    if let Some(hint) = collection_variance_hint(expected, actual) {
        return hint;
    }
    if let Some(hint) = dict_literal_to_model_hint(expected, actual) {
        return hint;
    }
    format!(
        "change the value so it produces `{expected}`, or widen the annotation to \
         `{expected} | {actual}` if both are intended"
    )
}

/// When a dict literal flows into a `model` / `class` / `class!` binding,
/// the headline ("expected `UserCreate`, found `dict[str, str]`") gives
/// the user no clue that the fix is to use the constructor call form
/// (`UserCreate(name=…, age=…, email=…)`). FINDINGS #38.
///
/// TODO(#38): this textual hint cannot enumerate the *specific* fields
/// that are missing from the literal — the diagnostics layer only sees
/// the rendered display strings of `expected` / `actual`, not the
/// underlying `Type`s or `ModuleShapes`. To produce "missing fields:
/// age, email", the call site in `tyc-types` that builds the
/// dict-literal-vs-model mismatch needs to:
///
///   1. detect the shape (expected is a model/plain/class!, actual is a
///      `dict` literal whose key set is a strict subset of the model's
///      field names),
///   2. compute the missing-field list from the model's `InterfaceShape`,
///   3. emit a dedicated `TycError::ModelLiteralMissingFields` variant
///      (or thread the list into `type_mismatch` via a new constructor)
///      so this layer can render it verbatim.
///
/// Until that plumbing lands, the textual hint below at least redirects
/// the user to the constructor form, which is the right escape hatch.
fn dict_literal_to_model_hint(expected: &str, actual: &str) -> Option<String> {
    // Cheap recogniser: actual is a `dict[..]` generic, expected is a
    // bare identifier (no generic brackets, no union pipes). Anything
    // else is some other shape of mismatch.
    if !actual.starts_with("dict[") {
        return None;
    }
    if expected.contains('[') || expected.contains('|') {
        return None;
    }
    let first = expected.chars().next()?;
    if !first.is_ascii_uppercase() {
        return None;
    }
    Some(format!(
        "dict literals don't auto-coerce to `{expected}`. Construct the value via \
         `{expected}(field1=…, field2=…, …)` so every required field is named and \
         type-checked. (Run `tyc explain type_mismatch` for the full list of fields \
         the model declares — naming the specific missing keys is tracked in \
         FINDINGS #38.)"
    ))
}

/// Inspect the rendered expected/actual type display strings and, when
/// both name the same invariant generic head (`list`, `dict`, `set`)
/// with different parameters, return a covariant-alternative
/// suggestion. Returns `None` for any other shape so the caller can
/// fall back to the default "widen to T | U" hint.
fn collection_variance_hint(expected: &str, actual: &str) -> Option<String> {
    // Helper: split `head[args]` into `(head, args)`. Returns `None`
    // when the input doesn't end in `]` so non-generic display strings
    // (`int`, `str`, …) take the default branch above.
    fn split_generic(s: &str) -> Option<(&str, &str)> {
        let stripped = s.strip_suffix(']')?;
        let open = stripped.find('[')?;
        Some((&stripped[..open], &stripped[open + 1..]))
    }
    let (exp_head, exp_args) = split_generic(expected)?;
    let (act_head, _act_args) = split_generic(actual)?;
    if exp_head != act_head || exp_args.is_empty() {
        return None;
    }
    match exp_head {
        "list" => Some(format!(
            "`list[T]` is invariant — `{actual}` is not assignable to `{expected}`. \
             Use `Sequence[{exp_args}]` (covariant, read-only) on the parameter, or rebind \
             the source as `{expected}` so the element type matches."
        )),
        "set" => Some(format!(
            "`set[T]` is invariant — `{actual}` is not assignable to `{expected}`. \
             Use `frozenset[{exp_args}]` (immutable) or `AbstractSet[{exp_args}]` \
             (covariant, read-only) on the parameter, or rebind the source as `{expected}`."
        )),
        "dict" => Some(format!(
            "`dict[K, V]` is invariant — `{actual}` is not assignable to `{expected}`. \
             Use `Mapping[{exp_args}]` (covariant in V, read-only) on the parameter, or \
             rebind the source as `{expected}`."
        )),
        _ => None,
    }
}

/// FINDINGS #32: rewrite known preprocess-synthesised lines in `source`
/// back to their original Typhon form so the rendered source listing
/// in a miette diagnostic doesn't leak compiler internals. The output
/// has the SAME byte length as the input — each substitution is
/// padded with trailing spaces inside the line — so every `SourceSpan`
/// constructed against the preprocessed source still indexes correctly.
///
/// Currently recognises:
///   - `class __typhon_impl_X(...)(object):` → `impl X(...):`
///   - `class __typhon_builtin_ext_X(...)(object):` → `extend X(...):`
///   - `if True:  # __typhon_unsafe__` → `unsafe:`
///   - `__typhon_freeze__(EXPR)` wrappers (RHS-only) → `EXPR`
///   - synthesised `if isinstance(__typhon_q_N__, __typhon_Err__):` etc.
///     `?`-operator scaffolding lines are replaced with all-spaces so
///     the listing skips past them without confusing the user.
///   - synthesised `from typhon_runtime import …` headers are blanked.
///
/// Anything that doesn't match is returned verbatim. The pass is
/// purely textual, line-oriented, and runs in O(source.len()).
///
/// **MVP scope**: this is the "hide synthetic line" minimum described
/// in FINDINGS #32. The longer-term fix is a full source map produced
/// by `preprocess` and consulted at diagnostic construction time —
/// see the `TODO(#32)` block in [`sanitize_synthetic_source`].
pub fn sanitize_synthetic_source(source: &str) -> String {
    if !source.contains("__typhon_") && !source.contains("typhon_runtime") {
        return source.to_owned();
    }
    // TODO(#32): the current pass is length-preserving but lossy — a
    // span that originally pointed at the `__typhon_q_0__` variable on
    // a synthesised `if isinstance(...)` line now lands on padding
    // spaces, which still surprises the user (the source listing
    // shows a blank line with the span underline at a column that
    // doesn't correspond to anything they wrote). The proper fix is:
    //
    //   1. extend [`tyc_syntax::preprocess::PreprocessResult`] with a
    //      `source_map: Vec<SpanMap>` field that records, for every
    //      synthesised byte range, the `(original_offset, original_length)`
    //      it should re-map to (or `None` if the synthesis is purely
    //      compiler-internal and should be hidden);
    //   2. plumb that map through `tyc_db::check_*` to the diagnostic
    //      construction sites in `tyc-types` / `tyc-resolve` /
    //      `tyc-analyse`. The map travels in `ExternalShapes` /
    //      a new analogue so no signature on tyc-types is widened
    //      gratuitously;
    //   3. at every `TycError::*` constructor call, look up the
    //      synthesised span and substitute the original span before
    //      `NamedSource::new(path, source).span()` builds the label.
    //
    // That plumbing is invasive enough to want its own dedicated PR;
    // until then the MVP below at least removes the worst of the
    // confusion (no `class __typhon_impl_Foo(object):` in user-facing
    // diagnostics, no `from typhon_runtime import Err as __typhon_Err__`).
    let mut out = String::with_capacity(source.len());
    for line in source.split_inclusive('\n') {
        let raw = line.trim_end_matches(['\r', '\n']);
        let terminator = &line[raw.len()..];
        if let Some(restored) = restore_synthetic_line(raw) {
            out.push_str(&restored);
        } else {
            out.push_str(raw);
        }
        out.push_str(terminator);
    }
    debug_assert_eq!(
        out.len(),
        source.len(),
        "sanitize_synthetic_source must preserve byte length so spans stay aligned"
    );
    out
}

/// Per-line worker for [`sanitize_synthetic_source`]. Returns `Some`
/// when the line matched a known synthetic pattern (the result has the
/// same byte length as the input, padded with trailing spaces inside
/// the line), `None` to leave the line untouched. Splitting this out
/// makes the pattern table easy to extend per future findings.
fn restore_synthetic_line(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let indent_len = line.len() - trimmed.len();
    let indent = &line[..indent_len];

    // Helper: build a result string of the same byte length as `line`,
    // with `replacement` substituted into the body. Pad with trailing
    // spaces (inside the line) so downstream byte offsets stay valid.
    let pad_to_length = |replacement: &str| -> String {
        let total = line.len();
        let body_len = total.saturating_sub(indent_len);
        let mut s = String::with_capacity(total);
        s.push_str(indent);
        let take = replacement.len().min(body_len);
        s.push_str(&replacement[..take]);
        // Pad with spaces to match original line length.
        for _ in s.len()..total {
            s.push(' ');
        }
        s
    };

    // 1. `class __typhon_impl_X(...)(object):` → `impl X(...):`
    if let Some(tail) = trimmed.strip_prefix("class __typhon_impl_") {
        // tail looks like `Name(object):` or `Name(Base)(object):`.
        let restored = tail.replacen("(object)", "", 1);
        return Some(pad_to_length(&format!("impl {}", restored)));
    }

    // 2. `class __typhon_builtin_ext_X(...)(object):` → `extend X(...):`
    if let Some(tail) = trimmed.strip_prefix("class __typhon_builtin_ext_") {
        let restored = tail.replacen("(object)", "", 1);
        return Some(pad_to_length(&format!("extend {}", restored)));
    }

    // 3. `if True:  # __typhon_unsafe__` → `unsafe:`
    if trimmed.starts_with("if True:") && trimmed.contains("__typhon_unsafe__") {
        return Some(pad_to_length("unsafe:"));
    }

    // 4. Synthesised `?`-operator scaffolding: blanks out the entire
    //    `if isinstance(__typhon_q_N__, __typhon_Err__):` line plus its
    //    paired `return __typhon_q_N__` / `let X = __typhon_q_N__.value`
    //    lines. The user wrote `let x = f()?`; the listing should not
    //    show the desugaring.
    if trimmed.contains("__typhon_q_") || trimmed.contains("__typhon_Err__") {
        return Some(pad_to_length(""));
    }

    // 5. `from typhon_runtime import …` and the bare `import
    //    typhon_runtime` are compiler-emitted and never present in the
    //    user's `.ty` source. Blank them out.
    if trimmed.starts_with("from typhon_runtime") || trimmed.starts_with("import typhon_runtime") {
        return Some(pad_to_length(""));
    }

    // 6. `__typhon_freeze__(EXPR)` wrappers — replace the wrapper with
    //    spaces, leaving the inner EXPR intact. Conservative scan: we
    //    only touch lines that contain the literal call form.
    if trimmed.contains("__typhon_freeze__(") {
        // Rewrite by replacing `__typhon_freeze__(` with the same
        // number of spaces; the matching `)` is harder to locate
        // unambiguously, so leave it (it renders as a stray paren but
        // is far less alarming than the synthetic call name).
        let needle = "__typhon_freeze__(";
        let space = " ".repeat(needle.len());
        let restored = line.replacen(needle, &space, 1);
        // The above replacement preserves byte length already.
        debug_assert_eq!(restored.len(), line.len());
        return Some(restored);
    }

    None
}

/// FINDINGS #34, #35: inspect a raw Python-parser error message and the
/// surrounding source to recover a Typhon-specific hint. Returns
/// `None` when the message doesn't match a known shape so callers can
/// pass through with no help block.
///
/// Cases handled:
///   - **#34** Multi-line `|>` chain without parens: the previous
///     non-blank line ends with `|>` and the parser bailed with an
///     indentation message. The fix is to wrap the entire chain in
///     parentheses so Python treats the continuation as part of the
///     same expression.
///   - **#35** `freeze let` inside a function body: `freeze let` is a
///     module-level-only declaration that the preprocessor leaves
///     unmodified at non-zero indent, so the Python parser sees two
///     statements on one line and complains about statement
///     separators. The hint says so explicitly.
pub(crate) fn parse_error_hint(message: &str, source: &str, offset: usize) -> Option<String> {
    let line_starts = line_start_offsets(source);
    let line_idx = line_for_offset(&line_starts, offset);

    // #35: `freeze let` at non-module scope. The preprocessor strips the
    // `freeze` keyword only at indent 0, so an indented `freeze let`
    // confuses the parser. Detect this by scanning the offending line
    // for a leading `freeze let` after some whitespace.
    if let Some(line) = source_line(source, &line_starts, line_idx) {
        let trimmed = line.trim_start();
        let indent_len = line.len() - trimmed.len();
        if indent_len > 0 && trimmed.starts_with("freeze let ") {
            return Some(
                "`freeze let` is a module-level-only declaration (it wraps the RHS in \
                 `__typhon_freeze__(...)` so the value is deep-immutable at runtime). \
                 Move the binding to the top level, or use a plain `let` if the binding \
                 only needs to be lexically immutable."
                    .to_owned(),
            );
        }
        // `pub` on an indented declaration: a method or field in a
        // `class` / `impl` / `model` body, a nested `def`, or a binding
        // under a module-level `if` / `try`. The preprocessor strips
        // `pub` only at indent 0, because `pub` means "list this name in
        // the module's `__all__`" and only module-level names can be
        // there. Class members are always reachable as `obj.name` in
        // Python, so there is no visibility for `pub` to grant.
        if indent_len > 0 && is_indented_pub_decl(trimmed) {
            return Some(
                "`pub` only marks unindented module-level declarations: it adds the \
                 name to the module's `__all__`. Methods and fields are always public \
                 in the emitted Python, so drop `pub` here. To mark a helper as \
                 internal, the Python convention is a leading underscore \
                 (`def _helper(self)`); avoid that on `model` fields, where pydantic \
                 treats `_name` as a private attribute rather than a field."
                    .to_owned(),
            );
        }
    }

    // `pub` on a method / nested declaration. `pub` feeds the module's
    // `__all__`, which only lists module-level names; Python has no member
    // visibility, so a method is public already and the parser just sees a
    // stray `pub` before `def`.
    // `?` error-propagation inside an f-string expression part. The
    // preprocessor's `?` expansion can't reach into string literals, so
    // the raw `?` hits the Python parser and dies with an opaque parse
    // error. Detect `{...?...}` inside an f-string on the offending line
    // and point at the rebind idiom.
    if let Some(line) = source_line(source, &line_starts, line_idx) {
        let has_fstring = line.contains("f\"") || line.contains("f'");
        if has_fstring {
            let mut depth = 0usize;
            let mut question_in_braces = false;
            for ch in line.chars() {
                match ch {
                    '{' => depth += 1,
                    '}' => depth = depth.saturating_sub(1),
                    '?' if depth > 0 => {
                        question_in_braces = true;
                        break;
                    }
                    _ => {}
                }
            }
            if question_in_braces {
                return Some(
                    "the `?` error-propagation operator cannot be used inside an \
                     f-string expression — the preprocessor cannot rewrite inside \
                     string literals. Bind the result first: \
                     `let v: T = fallible()?` then interpolate `{v}`."
                        .to_owned(),
                );
            }
        }
    }

    // #34: previous non-blank line ends with `|>` and current message
    // mentions indentation. Wrapping the chain in parens flips the
    // continuation from a statement boundary into a sub-expression.
    let lower = message.to_ascii_lowercase();
    let mentions_indent = lower.contains("indentation")
        || lower.contains("indent")
        || lower.contains("unexpected indent");
    if mentions_indent {
        // Walk back from the current line looking for the closest
        // non-blank/non-comment line — that's where the chain
        // started.
        let mut probe = line_idx;
        while probe > 0 {
            probe -= 1;
            let prev = source_line(source, &line_starts, probe);
            let Some(prev) = prev else { break };
            let trimmed = prev.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            // Strip a trailing inline comment then check for the `|>`
            // suffix.
            let code = trimmed.split('#').next().unwrap_or(trimmed).trim_end();
            if code.ends_with("|>") {
                return Some(
                    "multi-line pipe chains (`|>`) must be wrapped in parentheses, \
                     otherwise Python's indentation rules treat the continuation as a \
                     new statement. Wrap the whole chain: `let result = (value |> f \
                     |> g |> h)`."
                        .to_owned(),
                );
            }
            break;
        }
    }

    None
}

/// Whether `trimmed` (a line with its indentation removed) starts with
/// `pub` followed by a declaration keyword or a `name:` field
/// annotation — the shapes an indented `pub` takes when a user tries to
/// mark a method, field, or nested declaration public. A bare
/// expression such as `pub(x)` or `pub = 1` is a call or assignment to
/// a variable named `pub` and must not match.
fn is_indented_pub_decl(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix("pub ") else {
        return false;
    };
    let rest = rest.trim_start();
    const KEYWORDS: &[&str] = &[
        "def ",
        "async ",
        "class ",
        "class!",
        "plain ",
        "model ",
        "enum ",
        "interface ",
        "newtype ",
        "type ",
        "let ",
        "mut ",
        "freeze ",
        "comptime ",
        "lazy ",
    ];
    if KEYWORDS.iter().any(|kw| rest.starts_with(kw)) {
        return true;
    }
    // `pub name: T` — a field annotation in a class / model body.
    let ident_end = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    ident_end > 0 && rest[ident_end..].trim_start().starts_with(':')
}

/// Cached newline offsets for [`source_line`] / [`line_for_offset`].
/// Walks the source once; downstream lookups are O(log n) binary
/// search.
fn line_start_offsets(source: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (i, b) in source.bytes().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

fn line_for_offset(starts: &[usize], offset: usize) -> usize {
    match starts.binary_search(&offset) {
        Ok(i) => i,
        Err(i) => i.saturating_sub(1),
    }
}

fn source_line<'a>(source: &'a str, starts: &[usize], line_idx: usize) -> Option<&'a str> {
    let begin = *starts.get(line_idx)?;
    let end = starts.get(line_idx + 1).copied().unwrap_or(source.len());
    let slice = source.get(begin..end)?;
    Some(slice.trim_end_matches(['\r', '\n']))
}

/// The longest source line a diagnostic is rendered with an excerpt of (see
/// `SanitisedDiagnostic::unrenderable_location`). Far beyond any line a
/// person writes or reads.
const MAX_RENDERED_LINE: usize = 8 * 1024;

/// FINDINGS #32: an owning wrapper around a [`TycError`] that overrides
/// `Diagnostic::source_code` to return a sanitised view (synthetic
/// `__typhon_*` lines blanked out / restored). Every other trait
/// method delegates straight through, so codes, labels, help, severity
/// and so on read identically to the inner diagnostic.
///
/// Construct via [`SanitisedDiagnostic::wrap`]; render with miette as
/// usual:
/// ```ignore
/// eprintln!(
///     "{:?}",
///     miette::Report::new_boxed(Box::new(SanitisedDiagnostic::wrap(err.clone())))
/// );
/// ```
#[derive(Clone)]
pub struct SanitisedDiagnostic {
    inner: TycError,
    sanitised: Option<NamedSource<String>>,
    /// B15 remap table for `impl Alias:`-over-sealed-union distribution.
    /// `preprocess` duplicates the impl body once per union variant, so
    /// the 2nd…Nth synthesised blocks occupy line numbers *past the end
    /// of the user's real source*. A label landing in one of those
    /// duplicated blocks is redirected back to the byte-equivalent
    /// position in the first (real-source-aligned) block, so the
    /// rendered line number never exceeds the file's real line count.
    block_remap: Option<BlockRemap>,
    /// The severity to render with, when the caller knows it better than
    /// the variant's static one: a diagnostic pushed as a warning (a
    /// strictness knob at `"warn"`, a mutation caught by its handler) is
    /// still a variant whose derive says `Error`, and rendered with the
    /// error marker under a "warnings" heading.
    severity: Option<miette::Severity>,
}

impl SanitisedDiagnostic {
    /// `(line, column)` of the first label, 1-based, when that label sits
    /// on a line too long to print — otherwise `None`.
    ///
    /// Two things go wrong on a machine-generated megabyte line, which is
    /// exactly where the limits that reject hostile input report from. The
    /// graphical renderer formats a label's column as a padding width and
    /// panics ("Formatting argument out of range") once it passes
    /// `u16::MAX`; and every diagnostic on the line prints the whole line,
    /// so N of them cost N × its length — 10,000 took over a minute and
    /// produced hundreds of megabytes. Such a diagnostic keeps its message,
    /// code and help, and names its position in words instead.
    fn unrenderable_location(&self) -> Option<(usize, usize)> {
        let labels = self.inner.labels()?;
        let text = named_source_text(self.sanitised.as_ref()?);
        let bytes = text.as_bytes();
        for label in labels {
            let offset = label.inner().offset().min(bytes.len());
            let line_start = bytes[..offset]
                .iter()
                .rposition(|b| *b == b'\n')
                .map_or(0, |newline| newline + 1);
            let line_end = bytes[offset..]
                .iter()
                .position(|b| *b == b'\n')
                .map_or(bytes.len(), |newline| offset + newline);
            if line_end - line_start > MAX_RENDERED_LINE {
                let line = bytes[..line_start].iter().filter(|b| **b == b'\n').count() + 1;
                return Some((line, offset - line_start + 1));
            }
        }
        None
    }

    /// Render with `severity` instead of the variant's own. Renderers pass
    /// the bucket the diagnostic was reported in (`Diagnostics::warnings()`
    /// → `Severity::Warning`).
    #[must_use]
    pub fn with_severity(mut self, severity: miette::Severity) -> Self {
        self.severity = Some(severity);
        self
    }

    /// Build a wrapper that masks synthetic preprocess output from the
    /// rendered source listing. When the inner diagnostic doesn't carry
    /// a `NamedSource` (e.g. `TycError::Io`) the wrapper is a no-op
    /// pass-through.
    pub fn wrap(inner: TycError) -> Self {
        let sanitised = inner.embedded_source().map(|src| {
            let cleaned = sanitize_synthetic_source(src.inner());
            NamedSource::new(src.name(), cleaned)
        });
        let block_remap = sanitised.as_ref().and_then(|s| {
            let text = named_source_text(s);
            let distributed = distributed_impl_lines(&text);
            BlockRemap::from_sanitised(&text, &distributed)
        });
        Self {
            inner,
            sanitised,
            block_remap,
            severity: None,
        }
    }

    /// Build a wrapper that reuses a pre-sanitised `NamedSource`. Callers
    /// rendering many diagnostics for the same file should sanitise once
    /// and pass the result here to avoid the O(n_diags × file_size)
    /// rework that [`wrap`](Self::wrap) does on a hot loop.
    pub fn wrap_with_source(inner: TycError, sanitised: NamedSource<String>) -> Self {
        let text = named_source_text(&sanitised);
        let distributed = distributed_impl_lines(&text);
        let block_remap = BlockRemap::from_sanitised(&text, &distributed);
        Self {
            inner,
            sanitised: Some(sanitised),
            block_remap,
            severity: None,
        }
    }

    /// Like [`wrap_with_source`](Self::wrap_with_source) but uses the
    /// `impl_distributed_lines` the preprocessor *recorded* at expansion
    /// time, instead of re-deriving the distributed set from the source
    /// text.
    ///
    /// Re-derivation (`distributed_impl_lines`) reconstructs the set by
    /// matching `impl` runs against the source's own `type X = A | B`
    /// aliases. That is sound for buffers the preprocessor produced, but
    /// it cannot tell a synthetic distribution apart from a genuinely
    /// user-authored pair of adjacent `impl A:` / `impl B:` blocks that
    /// happen to share an identical body *and* whose names match such an
    /// alias's variants in order — it would wrongly remap a diagnostic in
    /// the user's `impl B` onto `impl A`. The recorded indices carry the
    /// real/synthetic distinction directly, closing that edge.
    ///
    /// Callers that hold the originating [`tyc_syntax::PreprocessResult`]
    /// (the primary `tyc check` render path) should prefer this
    /// constructor; paths without the metadata keep using
    /// [`wrap_with_source`](Self::wrap_with_source), whose re-derivation
    /// remains a sound fallback.
    pub fn wrap_with_source_and_distributed(
        inner: TycError,
        sanitised: NamedSource<String>,
        distributed_lines: &[usize],
    ) -> Self {
        let text = named_source_text(&sanitised);
        let block_remap = BlockRemap::from_sanitised(&text, distributed_lines);
        Self {
            inner,
            sanitised: Some(sanitised),
            block_remap,
            severity: None,
        }
    }
}

/// Read the full text out of a `NamedSource<String>`. miette doesn't
/// expose the inner string directly, so we round-trip through the
/// `SourceCode` interface (a 1-byte span at offset 0 with an unbounded
/// trailing-context request returns the whole document — see
/// [`TycError::embedded_source`] for the same trick).
fn named_source_text(src: &NamedSource<String>) -> String {
    use miette::SourceCode;
    let span = miette::SourceSpan::new(miette::SourceOffset::from(0), 1);
    match src.read_span(&span, 0, usize::MAX) {
        Ok(contents) => std::str::from_utf8(contents.data())
            .map(|s| s.to_owned())
            .unwrap_or_default(),
        Err(_) => String::new(),
    }
}

/// B15 byte-offset remap for `impl Alias:`-over-sealed-union distribution.
///
/// The preprocessor expands one `impl Alias:` block (where `Alias` is a
/// sealed union `A | B | …`) into one `impl A:` / `impl B:` / … block
/// per variant, byte-duplicating the user's method bodies. The first
/// block keeps the original source's line numbers; every later block is
/// *synthetic*, sitting past the end of the real `.ty` file. A
/// diagnostic that fires inside a later block therefore reports a line
/// number greater than the file's real line count (B15).
///
/// This table records, for each synthetic (2nd…Nth) block, the byte
/// range it occupies in the rendered source and the offset `delta` that
/// maps a position inside it back to the byte-equivalent position in the
/// first block (which is real-source-aligned). Because the blocks are
/// byte-for-byte duplicates of one another, subtracting `delta` lands on
/// the matching column of the matching real line — the diagnostic points
/// at honest source, never past EOF.
#[derive(Clone, Debug)]
struct BlockRemap {
    /// `(start, end, delta)` — a label offset in `start..end` is remapped
    /// to `offset - delta`. Sorted by `start`, non-overlapping.
    ranges: Vec<(usize, usize, usize)>,
}

impl BlockRemap {
    /// Build a remap table from the *sanitised* source text (the form
    /// `sanitize_synthetic_source` produces, where each distributed
    /// `class __typhon_impl_<Variant>(object):` header has already been
    /// restored to `impl <Variant>:`) — or from the *preprocessed*
    /// buffer itself, whose headers still carry the `__typhon_impl_`
    /// form (the buffer `Diagnostics::dedupe_distributed` keys spans
    /// against). Returns `None` when the source contains no distributed
    /// impl group (the overwhelmingly common case), so normal
    /// diagnostics pay only a cheap scan.
    ///
    /// Detection: a *group* is a maximal run of two or more `impl <Name>:`
    /// header lines at the same indent whose bodies (every more-indented
    /// line up to the next dedent) are byte-for-byte identical AND whose
    /// header lines are all in `distributed_lines` — the 0-based line
    /// indices the preprocessor recorded for blocks it synthesised by
    /// distributing one `impl Alias:` over a sealed union.
    ///
    /// B15 robustness: a byte-identical body is NOT sufficient to treat a
    /// run as synthetic — two genuinely-real, adjacent `impl A:` /
    /// `impl B:` blocks the user authored can share an identical body and
    /// are indistinguishable from a distribution by text alone. Gating on
    /// `distributed_lines` (the only place the real/synthetic distinction
    /// is recorded) ensures a real block is never grouped or remapped.
    /// When `distributed_lines` is empty the function returns `None`
    /// (no remap) — safer than wrongly collapsing a real block.
    fn from_sanitised(source: &str, distributed_lines: &[usize]) -> Option<Self> {
        // Cheap reject: the restoration step only emits `impl ` / `impl[…] `
        // headers for files that carried an `impl`/`extend` block. Bail
        // early when there isn't one — or when nothing was distributed, in
        // which case there is nothing to remap. The scan recognises BOTH
        // the non-generic `impl <Name>:` form and the generic
        // `impl[T,…] <Name>[…]:` form (mirroring `expand_impl_sealed_unions`
        // in tyc-syntax) so an all-generic distributed buffer isn't dropped.
        if distributed_lines.is_empty()
            || !(source_has_impl_header(source) || source.contains("class __typhon_impl_"))
        {
            return None;
        }
        let is_distributed = |line: usize| distributed_lines.contains(&line);
        let lines: Vec<&str> = source.split_inclusive('\n').collect();
        // Byte offset at the start of each line.
        let mut starts = Vec::with_capacity(lines.len() + 1);
        let mut acc = 0usize;
        for l in &lines {
            starts.push(acc);
            acc += l.len();
        }
        starts.push(acc);

        let impl_header_indent = |raw: &str| -> Option<usize> {
            let indent = raw.len() - raw.trim_start().len();
            // Recognise both the non-generic `impl <Name…>:` form and the
            // generic `impl[T,…] <Name…>:` form (matching
            // `expand_impl_sealed_unions` in tyc-syntax). `impl_header_name`
            // strips any `impl[…]` type-param prefix and the trailing `:`,
            // so a successful parse means this *is* an impl header line, not
            // a method body line that merely starts with the word.
            //
            // Additionally recognise the *preprocessed* header form
            // (`class __typhon_impl_<Name>…(object):`) so the same remap
            // works on the checker's buffer, where `make_impl_class_line`
            // has already rewritten every impl header — that's the buffer
            // `Diagnostics::dedupe_distributed` keys spans against.
            if impl_header_name(raw).is_some() {
                return Some(indent);
            }
            let trimmed = raw.trim_start();
            if trimmed.starts_with("class __typhon_impl_") && trimmed.trim_end().ends_with(':') {
                return Some(indent);
            }
            None
        };

        // The (header_line, body_start_line, body_end_line) of each impl
        // block, in source order. `body_end_line` is exclusive.
        let mut blocks: Vec<(usize, usize, usize)> = Vec::new();
        let mut i = 0;
        while i < lines.len() {
            let raw = lines[i].trim_end_matches(['\r', '\n']);
            if let Some(indent) = impl_header_indent(raw) {
                let header = i;
                let mut j = i + 1;
                let mut last_body = header;
                while j < lines.len() {
                    let cand = lines[j].trim_end_matches(['\r', '\n']);
                    if cand.trim().is_empty() {
                        j += 1;
                        continue;
                    }
                    let cand_indent = cand.len() - cand.trim_start().len();
                    if cand_indent <= indent {
                        break;
                    }
                    last_body = j;
                    j += 1;
                }
                blocks.push((header, header + 1, last_body + 1));
                i = last_body + 1;
            } else {
                i += 1;
            }
        }

        if blocks.len() < 2 {
            return None;
        }

        // Concatenated body text of a block, for the duplicate check.
        let body_text = |b: &(usize, usize, usize)| -> String { lines[b.1..b.2].concat() };

        let mut ranges: Vec<(usize, usize, usize)> = Vec::new();
        // Walk consecutive blocks; group runs with identical bodies whose
        // header lines are all flagged as distributed.
        let mut g = 0;
        while g < blocks.len() {
            let first = blocks[g];
            // A real (non-distributed) block anchors no group: skip it so
            // a genuine `impl A:` immediately before a distribution can't
            // absorb the synthetic blocks that follow.
            if !is_distributed(first.0) {
                g += 1;
                continue;
            }
            let first_body = body_text(&first);
            let mut k = g + 1;
            // Only group blocks with a non-empty body, a byte-identical
            // body, AND a distributed header. Genuinely empty (or
            // whitespace/comment-only) `impl` blocks all share the empty
            // body string and would otherwise be mis-grouped as a synthetic
            // distribution and remapped to a wrong location.
            if !first_body.trim().is_empty() {
                while k < blocks.len()
                    && is_distributed(blocks[k].0)
                    && body_text(&blocks[k]) == first_body
                {
                    k += 1;
                }
            }
            // blocks[g..k] form a distributed group of size (k - g).
            if k - g >= 2 {
                for dup in &blocks[g + 1..k] {
                    // Map the duplicate block back onto the first block
                    // *per line*, not per block: the synthesised headers
                    // differ in length (`impl Circle:` vs `impl Triangle:`),
                    // so a single block-level byte delta would skew the
                    // column on body lines. Each body line is byte-identical
                    // to the first block's matching body line, so we emit
                    // one range per line with its own delta — preserving
                    // the exact column.
                    //
                    // The header line itself is redirected to the first
                    // block's header (the real `impl Alias:` source line);
                    // a span there can't preserve a meaningful column
                    // across differing variant names, so it clamps to the
                    // header line start. Body lines keep their column.
                    let header_delta = starts[dup.0] - starts[first.0];
                    ranges.push((starts[dup.0], starts[dup.1], header_delta));
                    // Body lines: dup body line i ↔ first body line i.
                    let dup_body_lines = dup.2 - dup.1;
                    for off in 0..dup_body_lines {
                        let dup_line = dup.1 + off;
                        let first_line = first.1 + off;
                        let dline_start = starts[dup_line];
                        let dline_end = starts[dup_line + 1];
                        let fline_start = starts[first_line];
                        ranges.push((dline_start, dline_end, dline_start - fline_start));
                    }
                }
            }
            g = k;
        }
        ranges.sort_by_key(|r| r.0);

        if ranges.is_empty() {
            None
        } else {
            Some(Self { ranges })
        }
    }

    /// Remap a single byte offset out of a synthetic duplicate block back
    /// onto the first (real-source-aligned) block. Offsets outside every
    /// synthetic range are returned unchanged.
    fn remap_offset(&self, offset: usize) -> usize {
        for &(start, end, delta) in &self.ranges {
            if offset >= start && offset < end {
                return offset - delta;
            }
        }
        offset
    }
}

/// Recover the set of distributed `impl <Variant>:` header line indices
/// (0-based) from a *sanitised* source buffer.
///
/// The driver that renders a diagnostic only holds the diagnostic's
/// embedded source — not the [`tyc_syntax::PreprocessResult`] that
/// recorded `impl_distributed_lines` at preprocess time. Re-deriving the
/// set here, from structure that survives into the sanitised buffer,
/// keeps the B15 remap correct without threading the metadata through
/// every analysis crate.
///
/// The signal is real, not a textual-prefix heuristic: the preprocessor
/// only distributes an `impl Alias:` block when `Alias` is a sealed-union
/// `type Alias = V1 | V2 | …` declared in the same module. So a run of
/// consecutive `impl <Name>:` blocks is synthetic iff the run's header
/// names equal, *in order*, the full variant list of such an alias and
/// the bodies are byte-identical. Two genuinely-real adjacent
/// `impl A:` / `impl B:` blocks with no matching alias never match and
/// are therefore never flagged — exactly the case B15 must protect.
///
/// This mirrors the `expand_impl_sealed_unions` rule in `tyc-syntax`, so
/// the recovered set equals the recorded `impl_distributed_lines` for any
/// buffer the preprocessor produced.
fn distributed_impl_lines(source: &str) -> Vec<usize> {
    if !source_has_impl_header(source) {
        return Vec::new();
    }
    let aliases = sealed_union_aliases(source);
    if aliases.is_empty() {
        return Vec::new();
    }
    let lines: Vec<&str> = source.split_inclusive('\n').collect();

    // Header line + name + (body_start, body_end exclusive) for each
    // `impl <Name>:` block, in source order.
    struct ImplBlock {
        header: usize,
        name: String,
        body_start: usize,
        body_end: usize,
    }
    let mut blocks: Vec<ImplBlock> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let raw = lines[i].trim_end_matches(['\r', '\n']);
        if let Some(name) = impl_header_name(raw) {
            let indent = raw.len() - raw.trim_start().len();
            let header = i;
            let mut j = i + 1;
            let mut last_body = header;
            while j < lines.len() {
                let cand = lines[j].trim_end_matches(['\r', '\n']);
                if cand.trim().is_empty() {
                    j += 1;
                    continue;
                }
                let cand_indent = cand.len() - cand.trim_start().len();
                if cand_indent <= indent {
                    break;
                }
                last_body = j;
                j += 1;
            }
            blocks.push(ImplBlock {
                header,
                name,
                body_start: header + 1,
                body_end: last_body + 1,
            });
            i = last_body + 1;
        } else {
            i += 1;
        }
    }

    let body_text = |b: &ImplBlock| -> String { lines[b.body_start..b.body_end].concat() };

    let mut out: Vec<usize> = Vec::new();
    let mut g = 0;
    while g < blocks.len() {
        // A distribution group is `run` consecutive blocks whose names
        // equal some alias's variant list in order, with identical
        // non-empty bodies. Match greedily against each alias.
        let first_body = body_text(&blocks[g]);
        let mut matched = false;
        if !first_body.trim().is_empty() {
            for variants in aliases.values() {
                let run = variants.len();
                if run < 2 || g + run > blocks.len() {
                    continue;
                }
                let names_match = blocks[g..g + run]
                    .iter()
                    .zip(variants.iter())
                    .all(|(b, v)| &b.name == v);
                if !names_match {
                    continue;
                }
                let bodies_match = blocks[g + 1..g + run]
                    .iter()
                    .all(|b| body_text(b) == first_body);
                if !bodies_match {
                    continue;
                }
                for b in &blocks[g..g + run] {
                    out.push(b.header);
                }
                g += run;
                matched = true;
                break;
            }
        }
        if !matched {
            g += 1;
        }
    }
    out.sort_unstable();
    out
}

/// Cheap reject for buffers that carry no `impl` header at all. Returns
/// `true` if any line, once leading whitespace is stripped, begins an impl
/// header in either the non-generic `impl <Name…>:` form or the generic
/// `impl[T,…] <Name…>:` form. Mirrors `expand_impl_sealed_unions` in
/// tyc-syntax, which accepts both `impl ` and `impl[`. A bare
/// `source.contains("impl ")` would wrongly drop a buffer whose impl
/// headers are *all* generic (`impl[T] ` has no `impl ` with a trailing
/// space), so the B15 remap must scan for the prefix structurally.
fn source_has_impl_header(source: &str) -> bool {
    source.lines().any(|line| {
        let trimmed = line.trim_start();
        trimmed.starts_with("impl ") || trimmed.starts_with("impl[")
    })
}

/// Extract the bare class/alias name from an `impl <Name…>:` header line
/// in a sanitised buffer. Returns `None` when the line isn't an impl
/// header. Strips any `impl[T,…]` type-param prefix and any `[args]` /
/// `(bases)` suffix on the name so generic and based forms collapse to
/// their head name — matching `tyc-syntax`'s distribution rule.
fn impl_header_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim_start();
    let after = if let Some(s) = trimmed.strip_prefix("impl ") {
        s
    } else {
        let s = trimmed.strip_prefix("impl[")?;
        // Skip the `[T, …]` impl type-param list.
        let mut depth = 1i32;
        let mut end = None;
        for (i, c) in s.char_indices() {
            match c {
                '[' => depth += 1,
                ']' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(i + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        s[end?..].trim_start()
    };
    let header = after.trim_end();
    let body = header.strip_suffix(':')?;
    let head_end = body
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(body.len());
    let name = &body[..head_end];
    if name.is_empty() {
        None
    } else {
        Some(name.to_owned())
    }
}

/// Collect sealed-union aliases (`type NAME[…]? = V1 | V2 | …`, two or
/// more variants) from a source buffer at indent zero, mapping each alias
/// name to its ordered list of variant head-names. Mirrors
/// `tyc_syntax::preprocess::collect_sealed_union_aliases_from_text`,
/// reimplemented here so `tyc-diagnostics` needn't depend on the
/// preprocessor internals.
fn sealed_union_aliases(source: &str) -> std::collections::HashMap<String, Vec<String>> {
    let mut out = std::collections::HashMap::new();
    for line in source.lines() {
        // Indent zero only — nested `type` aliases aren't legal targets.
        if line.starts_with(char::is_whitespace) {
            continue;
        }
        let after = match line.trim_end().strip_prefix("type ") {
            Some(s) => s,
            None => continue,
        };
        let name_end = after
            .find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(after.len());
        if name_end == 0 {
            continue;
        }
        let name = &after[..name_end];
        let rest = &after[name_end..];
        // Skip an optional `[T, …]` type-param list on the alias name.
        let after_tps = if rest.starts_with('[') {
            let mut depth = 0i32;
            let mut close = None;
            for (i, c) in rest.char_indices() {
                match c {
                    '[' => depth += 1,
                    ']' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(i + 1);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            match close {
                Some(p) => &rest[p..],
                None => continue,
            }
        } else {
            rest
        };
        let rhs = match after_tps.trim_start().strip_prefix('=') {
            Some(s) => s.trim(),
            None => continue,
        };
        // Strip a trailing `# comment`.
        let rhs = rhs.split('#').next().unwrap_or(rhs).trim();
        if rhs.is_empty() {
            continue;
        }
        let variants: Vec<String> = split_top_level_pipes(rhs)
            .into_iter()
            .map(|p| {
                let p = p.trim();
                let head_end = p
                    .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .unwrap_or(p.len());
                p[..head_end].to_owned()
            })
            .filter(|p| !p.is_empty())
            .collect();
        if variants.len() >= 2 {
            out.insert(name.to_owned(), variants);
        }
    }
    out
}

/// Split `s` on top-level `|` characters, respecting `[]` / `()` / `{}`
/// nesting and `'`/`"` string literals. Operands are returned in source
/// order (untrimmed; callers trim).
fn split_top_level_pipes(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut depth: i32 = 0;
    let mut start = 0usize;
    let mut in_str: Option<u8> = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_str {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                in_str = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' | b'"' => in_str = Some(b),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b'|' if depth == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    out.push(&s[start..]);
    out
}

/// Compute the sanitised `NamedSource` for a single diagnostic. Returns
/// `None` for variants that don't carry source text (`TycError::Io`).
/// Renderers grouping diagnostics by file should call this once per
/// file and reuse the result via [`SanitisedDiagnostic::wrap_with_source`].
pub fn sanitised_named_source_for(err: &TycError) -> Option<NamedSource<String>> {
    let src = err.embedded_source()?;
    let cleaned = sanitize_synthetic_source(src.inner());
    Some(NamedSource::new(src.name(), cleaned))
}

/// A sanitised-source cache for one render pass.
///
/// Sanitising is O(file), so a renderer that calls it per diagnostic is
/// O(n_diags × file_size). The obvious fix — sanitise the first diagnostic
/// of a file and reuse it for the rest — is wrong: diagnostics grouped by
/// file do NOT all carry the same buffer. Most are remapped onto the
/// original `.ty` text, but any that isn't still carries the preprocessed
/// one, and lending that buffer to a remapped diagnostic renders its
/// (original-coordinate) span against preprocessed text. In `stress/…/
/// 07-sdk-client` that put a `tyc::type_mismatch` two lines off, inside a
/// comment, under a line showing `dict[str, object] | None` where the
/// source says `?`.
///
/// So the cache is keyed by the buffer a diagnostic actually carries. In
/// the common case (every diagnostic remapped onto the same source) that
/// is still one sanitise per file.
#[derive(Default)]
pub struct SanitisedSourceCache {
    entries: Vec<(String, NamedSource<String>)>,
}

impl SanitisedSourceCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// The sanitised source for `err`'s own buffer, or `None` when the
    /// diagnostic embeds no source at all.
    pub fn get(&mut self, err: &TycError) -> Option<NamedSource<String>> {
        let src = err.embedded_source()?;
        if let Some((_, cached)) = self.entries.iter().find(|(raw, _)| raw == src.inner()) {
            return Some(cached.clone());
        }
        let cleaned = NamedSource::new(src.name(), sanitize_synthetic_source(src.inner()));
        self.entries.push((src.inner().to_owned(), cleaned.clone()));
        Some(cleaned)
    }
}

impl std::fmt::Debug for SanitisedDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&self.inner, f)
    }
}

impl std::fmt::Display for SanitisedDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.inner, f)
    }
}

impl std::error::Error for SanitisedDiagnostic {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.inner.source()
    }
}

impl miette::Diagnostic for SanitisedDiagnostic {
    fn code<'b>(&'b self) -> Option<Box<dyn std::fmt::Display + 'b>> {
        self.inner.code()
    }
    fn severity(&self) -> Option<miette::Severity> {
        self.severity.or_else(|| self.inner.severity())
    }
    fn help<'b>(&'b self) -> Option<Box<dyn std::fmt::Display + 'b>> {
        let Some((line, column)) = self.unrenderable_location() else {
            return self.inner.help();
        };
        let place = format!("at line {line}, column {column} (the line is too long to show here)");
        Some(match self.inner.help() {
            Some(help) => Box::new(format!("{help}\n{place}")),
            None => Box::new(place),
        })
    }
    fn url<'b>(&'b self) -> Option<Box<dyn std::fmt::Display + 'b>> {
        self.inner.url()
    }
    fn labels(&self) -> Option<Box<dyn Iterator<Item = miette::LabeledSpan> + '_>> {
        let labels = self.inner.labels()?;
        // A label on a very long line is rendered without its source
        // excerpt (see `unrenderable_location`); `help` says where it was.
        if self.unrenderable_location().is_some() {
            return None;
        }
        let labels: Vec<miette::LabeledSpan> = labels.collect();
        let labels = labels.into_iter();
        // B15: redirect any label that landed in a synthetic duplicated
        // `impl Variant:` block (past the real source's EOF) back onto the
        // first, real-source-aligned block. No-op when the file carries
        // no distributed impl group.
        let Some(remap) = self.block_remap.clone() else {
            return Some(Box::new(labels));
        };
        let remapped = labels.map(move |label| {
            let span = label.inner();
            let new_offset = remap.remap_offset(span.offset());
            if new_offset == span.offset() {
                return label;
            }
            let new_span = miette::SourceSpan::new(new_offset.into(), span.len());
            miette::LabeledSpan::new_with_span(label.label().map(|s| s.to_owned()), new_span)
        });
        Some(Box::new(remapped))
    }
    fn related<'b>(&'b self) -> Option<Box<dyn Iterator<Item = &'b dyn miette::Diagnostic> + 'b>> {
        self.inner.related()
    }
    fn diagnostic_source(&self) -> Option<&dyn miette::Diagnostic> {
        self.inner.diagnostic_source()
    }
    fn source_code(&self) -> Option<&dyn miette::SourceCode> {
        if let Some(src) = &self.sanitised {
            return Some(src);
        }
        self.inner.source_code()
    }
}

impl TycError {
    /// FINDINGS #32: best-effort accessor that returns the `NamedSource`
    /// embedded in the variant, if any, so the renderer wrapper can
    /// substitute a sanitised copy. Only the labels read from the same
    /// source; the diagnostic message itself doesn't include the
    /// preprocessed text.
    ///
    /// Implemented via Debug + miette's `SourceCode` indirection so we
    /// don't have to enumerate every variant by hand — `source_code()`
    /// is part of the `Diagnostic` trait and downcasts cleanly to
    /// `NamedSource<String>` for every variant that uses one.
    fn embedded_source(&self) -> Option<NamedSourceView<'_>> {
        use miette::Diagnostic;
        let any = self.source_code()?;
        // miette's `SourceCode` trait doesn't expose a `len()`, but
        // [`SourceCode::read_span`] returns the document slice that
        // covers `span` plus `context_lines_before` / `_after` of
        // context. Asking for a 1-byte span at offset 0 with a
        // ridiculously large `context_lines_after` returns the full
        // document because miette walks the source until it has that
        // many trailing newlines (which exhausts the iterator long
        // before it reaches the cap).
        let span = miette::SourceSpan::new(miette::SourceOffset::from(0), 1);
        let full = any.read_span(&span, 0, usize::MAX).ok()?;
        let bytes = full.data();
        let text = std::str::from_utf8(bytes).ok()?;
        let name = full.name().map(|s| s.to_owned()).unwrap_or_default();
        Some(NamedSourceView {
            name,
            text: text.to_owned(),
            _marker: std::marker::PhantomData,
        })
    }
}

/// Owned snapshot of a [`miette::NamedSource`] view extracted from a
/// [`TycError`]'s `source_code()`. Holds owned strings so the caller
/// can rewrite the text without aliasing the diagnostic's interior.
struct NamedSourceView<'a> {
    name: String,
    text: String,
    _marker: std::marker::PhantomData<&'a ()>,
}

impl<'a> NamedSourceView<'a> {
    fn name(&self) -> String {
        self.name.clone()
    }
    fn inner(&self) -> &str {
        &self.text
    }
}

fn dedup_vec(v: &mut Vec<TycError>) {
    use miette::Diagnostic;
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    v.retain(|e| {
        let code = e.code().map(|c| c.to_string()).unwrap_or_default();
        // Key on EVERY label span, not just the first. A multi-label
        // diagnostic like `immutable_assign` shares its first label (the
        // declaration) across every offending site; keying on the first
        // label alone collapsed `x = 2` and `x = 3` against one `let x`
        // into a single reported error, hiding the second site.
        let span = diag_span_key(e, None);
        seen.insert(format!("{}\x00{}\x00{}", e, code, span))
    });
}

// ── tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {

    #[test]
    fn w2_09_operator_help_covers_class_comparisons() {
        let d = TycError::operator_type_mismatch("<", "Point", "Point", "<test>", "a < b", 0, 5);
        let help = miette::Diagnostic::help(&d).unwrap().to_string();
        assert!(!help.contains("str(n)"), "{help}");
        assert!(help.contains("operator"), "{help}");
    }
    #[test]
    fn remap_lines_moves_a_diagnostic_onto_the_original_line() {
        // The expanded buffer has two synthesised lines (a temp binding and
        // its guard) before the user's statement; the map says every expanded
        // line 1..=3 came from original line 1.
        let original = "def f() -> int:\n    let x: int = g()?\n    return x\n";
        let expanded = "def f() -> int:\n    __q = g()\n    if isinstance(__q, Err):\n        return __q\n    x: int = __q.value\n    return x\n";
        let line_map = vec![0, 1, 1, 1, 1, 2];
        // `return x` sits on expanded line 5 (offset of its `x`).
        let offset = expanded.rfind("return x").unwrap() + "return ".len();
        let mut diags = super::Diagnostics::new();
        diags.push_error(super::TycError::nullable_use(
            "x", "int", "f.ty", expanded, offset, 1,
        ));
        // Anchored to the original text already: must be left alone.
        diags.push_warning(super::TycError::nullable_use(
            "y", "int", "f.ty", original, 4, 1,
        ));
        diags.remap_lines(expanded, &line_map, "f.ty", original);
        let e = &diags.errors()[0];
        assert_eq!(e.source_text(), Some(original));
        let (_, span) = e
            .clone()
            .source_and_span_mut()
            .map(|(s, sp)| (s.clone(), *sp))
            .unwrap();
        // Original line 2 is `    return x`; the column (11) is carried across.
        let line2 = original.find("    return x").unwrap();
        assert_eq!(span.offset(), line2 + "    return ".len());
        assert_eq!(span.len(), 1);
        let w = &diags.warnings()[0];
        let (_, wspan) = w
            .clone()
            .source_and_span_mut()
            .map(|(s, sp)| (s.clone(), *sp))
            .unwrap();
        assert_eq!(wspan.offset(), 4);
    }

    #[test]
    fn remap_lines_moves_secondary_labels_too() {
        // A `let m` re-declared after a `?` expansion: the "first declared
        // here" label used to keep its expanded-text offset, which lies past
        // the end of the shorter original file.
        let original = "def f() -> int:\n    let m: int = g()?\n    if m:\n        let m: int = 3\n    return m\n";
        let expanded = "def f() -> int:\n    __q = g()\n    if isinstance(__q, Err):\n        return __q\n    m: int = __q.value\n    if m:\n        m: int = 3\n    return m\n";
        let line_map = vec![0, 1, 1, 1, 1, 2, 3, 4];
        let decl = expanded.find("m: int = __q").unwrap();
        let redecl = expanded.find("m: int = 3").unwrap();
        let mut diags = super::Diagnostics::new();
        diags.push_error(super::TycError::no_block_shadow(
            "m", "f.ty", expanded, decl, 1, redecl, 1,
        ));
        diags.push_error(super::TycError::immutable_assign(
            "m", "f.ty", expanded, decl, 1, redecl, 1,
        ));
        diags.remap_lines(expanded, &line_map, "f.ty", original);
        let first = original.find("m: int = g").unwrap();
        let second = original.find("m: int = 3").unwrap();
        let line_of = |o: usize| original[..o].matches('\n').count();
        for err in diags.errors() {
            let mut err = err.clone();
            let (src, spans) = err.source_and_spans_mut().unwrap();
            assert_eq!(src.inner().as_str(), original);
            let mut offsets: Vec<usize> = spans.iter().map(|s| s.offset()).collect();
            offsets.sort_unstable();
            assert!(offsets.iter().all(|o| *o < original.len()), "{offsets:?}");
            assert_eq!(
                offsets.iter().map(|o| line_of(*o)).collect::<Vec<_>>(),
                vec![line_of(first), line_of(second)],
            );
        }
    }

    use super::*;

    // ── TycError constructor correctness ─────────────────────────────────────

    #[test]
    fn io_error_contains_path_and_cause() {
        let e = TycError::io("foo.ty", &std::io::Error::other("disk full"));
        let msg = e.to_string();
        assert!(msg.contains("foo.ty"), "path should appear in message");
        assert!(msg.contains("disk full"), "cause should appear in message");
        assert!(matches!(e, TycError::Io { .. }));
    }

    #[test]
    fn generic_error_round_trips_message() {
        let e = TycError::generic("something went wrong");
        assert_eq!(e.to_string(), "something went wrong");
        assert!(matches!(e, TycError::Generic { .. }));
    }

    #[test]
    fn parse_error_is_correct_variant() {
        let e = TycError::parse("a.ty", "val x = 1", "unexpected token", 4);
        assert!(matches!(e, TycError::Parse { .. }));
        let msg = e.to_string();
        assert!(msg.contains("a.ty"));
    }

    #[test]
    fn unknown_name_contains_name() {
        let e = TycError::unknown_name("foo", "a.ty", "foo", 0, 3);
        assert!(matches!(e, TycError::UnknownName { .. }));
        assert!(e.to_string().contains("foo"));
    }

    #[test]
    fn type_mismatch_contains_expected_and_actual() {
        let e = TycError::type_mismatch("int", "str", "a.ty", "val x: int = \"hi\"", 0, 5);
        assert!(matches!(e, TycError::TypeMismatch { .. }));
        let msg = e.to_string();
        assert!(msg.contains("int"), "expected type should appear");
        assert!(msg.contains("str"), "actual type should appear");
    }

    #[test]
    fn type_mismatch_list_variance_suggests_sequence() {
        // FINDINGS #37: invariant collection mismatch should point at
        // the covariant read-only view, not "widen to T | U".
        let e = TycError::type_mismatch(
            "list[Animal]",
            "list[Dog]",
            "a.ty",
            "let xs: list[Animal] = dogs",
            0,
            3,
        );
        let TycError::TypeMismatch { suggestion, .. } = &e else {
            panic!("expected TypeMismatch variant");
        };
        assert!(
            suggestion.contains("Sequence[Animal]"),
            "list-variance hint must mention Sequence, got: {suggestion}"
        );
        assert!(
            !suggestion.contains("list[Animal] | list[Dog]"),
            "should not suggest a union widening: {suggestion}"
        );
    }

    #[test]
    fn type_mismatch_dict_variance_suggests_mapping() {
        let e = TycError::type_mismatch(
            "dict[str, Animal]",
            "dict[str, Dog]",
            "a.ty",
            "let xs: dict[str, Animal] = dogs",
            0,
            3,
        );
        let TycError::TypeMismatch { suggestion, .. } = &e else {
            panic!("expected TypeMismatch variant");
        };
        assert!(
            suggestion.contains("Mapping[str, Animal]"),
            "dict-variance hint must mention Mapping, got: {suggestion}"
        );
    }

    #[test]
    fn parse_error_hint_pipe_chain_without_parens() {
        // FINDINGS #34: multi-line `|>` without parens should redirect
        // the user at parenthesising the chain rather than the raw
        // "Unexpected indentation" message from the Python parser.
        let source = "let result = value |>\n    f()\n";
        let hint = parse_error_hint(
            "Unexpected indentation",
            source,
            source.find("    f").unwrap(),
        );
        let hint = hint.expect("pipe-chain hint must fire when prev line ends with |>");
        assert!(
            hint.contains("pipe chain") && hint.contains("parentheses"),
            "hint should mention pipe and parens, got: {hint}"
        );
    }

    #[test]
    fn parse_error_hint_freeze_let_inside_function() {
        // FINDINGS #35: `freeze let` at non-zero indent is module-level
        // only — fire a dedicated hint instead of the generic
        // "Simple statements must be separated …".
        let source = "def f() -> None:\n    freeze let x: int = 1\n";
        let offset = source.find("    freeze").unwrap();
        let hint = parse_error_hint(
            "Simple statements must be separated by newlines or semicolons",
            source,
            offset,
        );
        let hint = hint.expect("freeze-let hint must fire when the offending line is indented");
        assert!(
            hint.contains("module-level"),
            "hint should mention module-level only, got: {hint}"
        );
    }

    #[test]
    fn parse_error_hint_pub_on_impl_method() {
        // `pub` on a method inside `impl` (or any indented declaration)
        // is not stripped by the preprocessor, so the Python parser
        // fails on it. The hint explains that `pub` is module-level
        // only and points at the underscore convention.
        let source = "impl Workspace:\n    pub def inside(self) -> bool:\n        return True\n";
        let offset = source.find("    pub").unwrap();
        let hint = parse_error_hint(
            "Simple statements must be separated by newlines or semicolons",
            source,
            offset,
        )
        .expect("pub-on-method hint must fire");
        assert!(hint.contains("module-level"), "got: {hint}");
        assert!(hint.contains("__all__"), "got: {hint}");
    }

    #[test]
    fn parse_error_hint_pub_on_field_and_async_method() {
        for line in [
            "    pub name: str",
            "    pub async def run(self) -> None:",
            "    pub let x: int = 1",
        ] {
            let source = format!("model User:\n{line}\n");
            let offset = source.find("    pub").unwrap();
            assert!(
                parse_error_hint("unexpected token", &source, offset).is_some(),
                "hint must fire for {line:?}"
            );
        }
    }

    #[test]
    fn parse_error_hint_ignores_variable_named_pub() {
        for line in [
            "    pub(x)",
            "    pub = 1",
            "    pub.attr = 2",
            "    pub: int = 3",
        ] {
            let source = format!("def f() -> None:\n{line}\n");
            let offset = source.find("    pub").unwrap();
            assert!(
                parse_error_hint("unexpected token", &source, offset).is_none(),
                "hint must not fire for {line:?}"
            );
        }
    }

    #[test]
    fn sanitize_synthetic_source_strips_impl_class_wrapper() {
        // FINDINGS #32 MVP: the rendered source listing for a span
        // pointing at `class __typhon_impl_Foo(object):` should show
        // `impl Foo:` instead, with the rest of the line padded to
        // preserve byte offsets for the label.
        let raw = "class __typhon_impl_Foo(object):\n    def m(self) -> int:\n";
        let out = sanitize_synthetic_source(raw);
        assert_eq!(out.len(), raw.len(), "must preserve byte length");
        assert!(
            out.starts_with("impl Foo:"),
            "first line should be restored to `impl Foo:`, got: {out}"
        );
        assert!(
            !out.contains("__typhon_impl_"),
            "synthetic wrapper must be hidden, got: {out}"
        );
    }

    #[test]
    fn block_remap_redirects_duplicate_impl_blocks() {
        // B15: the sanitised buffer for an `impl Alias:` distributed over
        // a two-variant union has two consecutive `impl <Variant>:` blocks
        // with byte-identical bodies. A label offset inside the *second*
        // (synthetic, past-EOF) block must remap onto the byte-equivalent
        // position in the first (real-source-aligned) block.
        let sanitised = "impl Leaf:\n\
                         \x20\x20\x20\x20def total(self) -> int:\n\
                         \x20\x20\x20\x20\x20\x20\x20\x20return self.x\n\
                         \n\
                         impl Node:\n\
                         \x20\x20\x20\x20def total(self) -> int:\n\
                         \x20\x20\x20\x20\x20\x20\x20\x20return self.x\n";
        // Headers `impl Leaf:` (line 0) and `impl Node:` (line 4) are the
        // synthetic distribution; both are flagged as distributed.
        let remap = BlockRemap::from_sanitised(sanitised, &[0, 4])
            .expect("two duplicate impl blocks should produce a remap");

        // Offset of `self.x` inside the SECOND block.
        let second_block = sanitised.find("impl Node:").unwrap();
        let dup_self = second_block + sanitised[second_block..].find("self.x").unwrap();
        // Offset of `self.x` inside the FIRST block.
        let first_self = sanitised.find("self.x").unwrap();

        assert_eq!(
            remap.remap_offset(dup_self),
            first_self,
            "a label in the duplicated block must redirect onto the first block"
        );
        // An offset in the first block is left untouched.
        assert_eq!(remap.remap_offset(first_self), first_self);
    }

    #[test]
    fn block_remap_redirects_generic_distributed_impl_blocks() {
        // B15 generic case: an `impl[T] Tree[T]:` over `type Tree[T] =
        // Leaf[T] | Branch[T]` distributes into two blocks whose SANITISED
        // headers carry the `[T]` arg on the name (`impl Leaf[T]:` /
        // `impl Branch[T]:`). The remap must still group and redirect them
        // exactly as for the non-generic `impl Leaf:` / `impl Branch:` form.
        let sanitised = "impl Leaf[T]:\n\
                         \x20\x20\x20\x20def total(self) -> int:\n\
                         \x20\x20\x20\x20\x20\x20\x20\x20return self.x\n\
                         \n\
                         impl Branch[T]:\n\
                         \x20\x20\x20\x20def total(self) -> int:\n\
                         \x20\x20\x20\x20\x20\x20\x20\x20return self.x\n";
        let remap = BlockRemap::from_sanitised(sanitised, &[0, 4])
            .expect("two generic distributed impl blocks should produce a remap");
        let second_block = sanitised.find("impl Branch[T]:").unwrap();
        let dup_self = second_block + sanitised[second_block..].find("self.x").unwrap();
        let first_self = sanitised.find("self.x").unwrap();
        assert_eq!(
            remap.remap_offset(dup_self),
            first_self,
            "a label in the generic duplicated block must redirect onto the first block"
        );
        assert_eq!(remap.remap_offset(first_self), first_self);
    }

    #[test]
    fn block_remap_ignores_single_impl_block() {
        // A lone `impl Foo:` (no union distribution) must NOT be remapped —
        // its line numbers are already real, so the table is `None`.
        let sanitised = "impl Foo:\n\
                         \x20\x20\x20\x20def m(self) -> int:\n\
                         \x20\x20\x20\x20\x20\x20\x20\x20return self.x\n";
        assert!(
            BlockRemap::from_sanitised(sanitised, &[0]).is_none(),
            "a single impl block has no synthetic duplicates to remap"
        );
    }

    #[test]
    fn block_remap_preserves_columns_across_uneven_variant_names() {
        // Variant headers differ in length (`impl Circle:` vs
        // `impl Triangle:`), so the per-line delta — not a single
        // block-level delta — is what preserves the body column. A label
        // in the longer-named block's body must map to the SAME column in
        // the first block's body.
        let sanitised = "impl Circle:\n\
                         \x20\x20\x20\x20def area(self) -> int:\n\
                         \x20\x20\x20\x20\x20\x20\x20\x20return self.q\n\
                         \n\
                         impl Triangle:\n\
                         \x20\x20\x20\x20def area(self) -> int:\n\
                         \x20\x20\x20\x20\x20\x20\x20\x20return self.q\n";
        // `impl Circle:` (line 0) and `impl Triangle:` (line 4) are the
        // synthetic distribution.
        let remap = BlockRemap::from_sanitised(sanitised, &[0, 4]).unwrap();
        let first_q = sanitised.find("self.q").unwrap();
        let tri = sanitised.find("impl Triangle:").unwrap();
        let dup_q = tri + sanitised[tri..].find("self.q").unwrap();
        assert_eq!(
            remap.remap_offset(dup_q),
            first_q,
            "uneven variant-name lengths must not skew the remapped column"
        );
    }

    #[test]
    fn block_remap_skips_real_adjacent_duplicate_impls() {
        // B15 fix: two genuinely-real, adjacent `impl A:` / `impl B:`
        // blocks with byte-identical bodies must NOT be remapped when no
        // block is flagged as distributed — a label in the SECOND block
        // stays put instead of collapsing onto the first.
        let sanitised = "impl A:\n\
                         \x20\x20\x20\x20def total(self) -> int:\n\
                         \x20\x20\x20\x20\x20\x20\x20\x20return self.missing\n\
                         \n\
                         impl B:\n\
                         \x20\x20\x20\x20def total(self) -> int:\n\
                         \x20\x20\x20\x20\x20\x20\x20\x20return self.missing\n";
        // Empty distributed set → no remap at all.
        assert!(
            BlockRemap::from_sanitised(sanitised, &[]).is_none(),
            "real adjacent impls with no distributed flag must not remap"
        );
    }

    #[test]
    fn distributed_impl_lines_flags_only_alias_distributions() {
        // The render-time recovery must flag the synthetic
        // `impl Leaf:` / `impl Node:` run produced from a sealed-union
        // alias, but leave a real, non-alias `impl Other:` block alone.
        let sanitised = "type Tree = Leaf | Node\n\
                         impl Leaf:\n\
                         \x20\x20\x20\x20def total(self) -> int:\n\
                         \x20\x20\x20\x20\x20\x20\x20\x20return self.x\n\
                         impl Node:\n\
                         \x20\x20\x20\x20def total(self) -> int:\n\
                         \x20\x20\x20\x20\x20\x20\x20\x20return self.x\n\
                         impl Other:\n\
                         \x20\x20\x20\x20def total(self) -> int:\n\
                         \x20\x20\x20\x20\x20\x20\x20\x20return self.x\n";
        let flagged = distributed_impl_lines(sanitised);
        // `impl Leaf:` is line 1, `impl Node:` is line 4.
        assert_eq!(flagged, vec![1, 4], "only the Leaf/Node distribution");
    }

    #[test]
    fn distributed_impl_lines_empty_for_real_adjacent_impls() {
        // No `type _ = A | B` alias declared → no distribution → nothing
        // flagged, even though the two blocks are byte-identical.
        let sanitised = "impl A:\n\
                         \x20\x20\x20\x20def total(self) -> int:\n\
                         \x20\x20\x20\x20\x20\x20\x20\x20return self.missing\n\
                         impl B:\n\
                         \x20\x20\x20\x20def total(self) -> int:\n\
                         \x20\x20\x20\x20\x20\x20\x20\x20return self.missing\n";
        assert!(
            distributed_impl_lines(sanitised).is_empty(),
            "no alias → no synthetic distribution flagged"
        );
    }

    #[test]
    fn sanitize_synthetic_source_blanks_q_scaffolding() {
        // Synthesised `?`-operator scaffolding becomes whitespace so
        // the user sees a clean listing — better than the compiler
        // internals leaking into a `result_error_mismatch` error.
        let raw =
            "def f() -> Result[int, str]:\n    if isinstance(__typhon_q_0__, __typhon_Err__):\n        return __typhon_q_0__\n";
        let out = sanitize_synthetic_source(raw);
        assert_eq!(out.len(), raw.len(), "byte length preserved");
        assert!(
            !out.contains("__typhon_q_"),
            "`?` scaffolding must be hidden, got:\n{out}"
        );
        assert!(
            out.contains("def f() -> Result[int, str]:"),
            "user-authored lines must survive, got:\n{out}"
        );
    }

    #[test]
    fn sanitize_synthetic_source_short_circuits_clean_text() {
        // A source with no `__typhon_*` markers is returned unchanged
        // (the function early-exits on the substring probe so we don't
        // pay a per-line walk on every diagnostic in clean projects).
        let raw = "let x: int = 1\nprint(x)\n";
        assert_eq!(sanitize_synthetic_source(raw), raw);
    }

    #[test]
    fn parse_error_hint_returns_none_for_unrelated_message() {
        // Unrecognised messages must leave the help slot empty so
        // miette skips the help block instead of printing nonsense.
        let source = "let x: int = \n";
        let hint = parse_error_hint("unexpected token", source, 0);
        assert!(
            hint.is_none(),
            "unrelated message should not produce a hint"
        );
    }

    #[test]
    fn type_mismatch_dict_literal_to_model_suggests_constructor() {
        // FINDINGS #38: assigning a dict literal to a model-typed binding
        // should redirect the user to the constructor form. The full
        // "missing fields: age, email" enumeration requires plumbing
        // from tyc-types and is tracked as a TODO in dict_literal_to_model_hint.
        let e = TycError::type_mismatch(
            "UserCreate",
            "dict[str, str]",
            "a.ty",
            "let u: UserCreate = {\"name\": \"Bob\"}",
            0,
            3,
        );
        let TycError::TypeMismatch { suggestion, .. } = &e else {
            panic!("expected TypeMismatch variant");
        };
        assert!(
            suggestion.contains("UserCreate(field1"),
            "model-literal hint must point at the constructor form, got: {suggestion}"
        );
    }

    #[test]
    fn type_mismatch_scalar_keeps_default_hint() {
        // Non-collection mismatches retain the original "widen to T | U"
        // help so we don't regress the documented suggestion for the
        // bulk of TypeMismatch sites.
        let e = TycError::type_mismatch("int", "str", "a.ty", "x", 0, 1);
        let TycError::TypeMismatch { suggestion, .. } = &e else {
            panic!("expected TypeMismatch variant");
        };
        assert!(
            suggestion.contains("int | str"),
            "default help should keep the union-widening suggestion, got: {suggestion}"
        );
    }

    #[test]
    fn nullable_use_contains_expected_type() {
        let e = TycError::nullable_use("x", "str", "a.ty", "val x: str? = None", 0, 1);
        assert!(matches!(e, TycError::NullableUse { .. }));
        // The diagnostic message embeds `expected`; the variable name appears
        // only in the source-span label rendered by miette, not in to_string().
        assert!(e.to_string().contains("str"));
    }

    #[test]
    fn nullable_use_always_none_does_not_suggest_a_guard() {
        let e = TycError::nullable_use_always_none("f(...)", "a.ty", "f().attr", 0, 3);
        assert!(matches!(e, TycError::NullableUse { .. }));
        let headline = e.to_string();
        assert!(headline.contains("`None` used"), "got: {headline}");
        assert!(!headline.contains("possibly"), "got: {headline}");
        let help = e.help().map(|h| h.to_string()).unwrap_or_default();
        assert!(!help.contains("is not None:"), "got: {help}");
        assert!(help.contains("`f(...)` has type `None`"), "got: {help}");
    }

    #[test]
    fn wrong_arg_count_contains_name_and_counts() {
        let e = TycError::wrong_arg_count("f", 2, 3, "a.ty", "f(1, 2, 3)", 0, 9);
        assert!(matches!(e, TycError::WrongArgCount { .. }));
        let msg = e.to_string();
        assert!(msg.contains("f"));
        assert!(msg.contains('2'), "expected count should appear");
        assert!(msg.contains('3'), "actual count should appear");
    }

    #[test]
    fn wrong_arg_count_equal_counts_gets_kw_only_help() {
        // FINDINGS #36: when expected == actual, the headline alone is
        // self-contradictory ("expected 2, got 2"). The constructor
        // populates the help slot with a kw-only nudge so the message
        // makes sense.
        let e = TycError::wrong_arg_count("f", 2, 2, "a.ty", "f(1, 2)", 0, 7);
        let TycError::WrongArgCount { suggestion, .. } = &e else {
            panic!("expected WrongArgCount variant");
        };
        let help = suggestion
            .as_deref()
            .expect("equal-counts case must populate the help slot");
        assert!(
            help.contains("keyword-only"),
            "help should mention keyword-only, got: {help}"
        );
        assert!(help.contains("pass them by name"));
    }

    #[test]
    fn wrong_arg_count_unequal_counts_no_help() {
        // The kw-only hint must NOT fire on a genuine count mismatch
        // (otherwise users would see "pass them by name" for the
        // unrelated forgot-an-argument case).
        let e = TycError::wrong_arg_count("f", 2, 3, "a.ty", "f(1, 2, 3)", 0, 9);
        let TycError::WrongArgCount { suggestion, .. } = &e else {
            panic!("expected WrongArgCount variant");
        };
        assert!(
            suggestion.is_none(),
            "unequal-counts must NOT carry the kw-only hint; got: {suggestion:?}"
        );
    }

    #[test]
    fn not_callable_contains_type() {
        let e = TycError::not_callable("int", "a.ty", "1()", 0, 3);
        assert!(matches!(e, TycError::NotCallable { .. }));
        assert!(e.to_string().contains("int"));
    }

    #[test]
    fn non_exhaustive_match_contains_union_and_missing() {
        let e = TycError::non_exhaustive_match("Shape", "Circle", "a.ty", "match s:", 0, 7);
        assert!(matches!(e, TycError::NonExhaustiveMatch { .. }));
        let msg = e.to_string();
        assert!(msg.contains("sealed union `Shape`"), "{msg}");
        assert!(msg.contains("Circle"));
    }

    #[test]
    fn warning_only_codes_render_as_warnings() {
        use miette::{Diagnostic, Severity};
        let src = "import flask\nfrom typing import List\n";
        let m = TycError::unknown_module("flask", "a.ty", src, 7, 5);
        let t = TycError::typing_alias_deprecated("List", "list", "a.ty", src, 32, 4);
        assert_eq!(m.severity(), Some(Severity::Warning));
        assert_eq!(t.severity(), Some(Severity::Warning));
        // A variant that is an error by default renders with the severity of
        // the bucket it was reported in.
        let caught = TycError::generic_at(
            "`Mapping[str, int]` does not support item assignment",
            "here",
            "a.ty",
            src,
            0,
            6,
        );
        let wrapped = SanitisedDiagnostic::wrap(caught.clone()).with_severity(Severity::Warning);
        assert_eq!(wrapped.severity(), Some(Severity::Warning));
        assert_eq!(SanitisedDiagnostic::wrap(caught.clone()).severity(), None);
        // ...and carries its location.
        let mut caught = caught;
        assert!(caught.source_and_span_mut().is_some());
    }

    #[test]
    fn go_on_a_plain_value_reads_as_a_sentence() {
        let e = TycError::go_needs_coroutine("work(1)", "int", "a.ty", "go work(1)", 3, 7);
        assert_eq!(
            e.to_string(),
            "`go` needs a coroutine, but `work(1)` returns `int`"
        );
    }

    #[test]
    fn non_exhaustive_match_names_a_closed_subject_by_its_type() {
        let e = TycError::non_exhaustive_closed_match("bool", "False", "a.ty", "match b:", 0, 7);
        let msg = e.to_string();
        assert_eq!(
            msg,
            "non-exhaustive `match` on `bool`: missing case(s) False"
        );
        let help = miette::Diagnostic::help(&e).unwrap().to_string();
        assert!(help.contains("`case False:`"), "{help}");
        let e = TycError::non_exhaustive_enum_match("Color", "BLUE", "a.ty", "match c:", 0, 7);
        assert_eq!(
            e.to_string(),
            "non-exhaustive `match` on enum `Color`: missing member(s) BLUE"
        );
    }

    #[test]
    fn comptime_contains_name_and_message() {
        let e = TycError::comptime("PORT", "env var missing");
        assert!(matches!(e, TycError::Comptime { .. }));
        let msg = e.to_string();
        assert!(msg.contains("PORT"));
        assert!(msg.contains("env var missing"));
    }

    #[test]
    fn invalid_question_op_is_correct_variant() {
        let e = TycError::invalid_question_op("bad use", "a.ty", "x?", 0, 2);
        assert!(matches!(e, TycError::InvalidQuestionOp { .. }));
        assert!(e.to_string().contains("bad use"));
    }

    #[test]
    fn unused_import_contains_name() {
        let e = TycError::unused_import("os", "a.ty", "import os", 0, 9);
        assert!(matches!(e, TycError::UnusedImport { .. }));
        assert!(e.to_string().contains("os"));
    }

    #[test]
    fn lazy_usage_contains_message() {
        let e = TycError::lazy_usage("unsupported form", "a.ty", "lazy from x import y", 0, 20);
        assert!(matches!(e, TycError::LazyUsage { .. }));
        assert!(e.to_string().contains("unsupported form"));
    }

    #[test]
    fn impure_pure_fn_contains_name_and_reason() {
        let e = TycError::impure_pure_fn(
            "compute",
            "calls I/O",
            "a.ty",
            "@pure\ndef compute(): pass",
            0,
            5,
        );
        assert!(matches!(e, TycError::ImpurePureFn { .. }));
        let msg = e.to_string();
        assert!(msg.contains("compute"));
        assert!(msg.contains("calls I/O"));
    }

    #[test]
    fn interface_isinstance_contains_interface_name() {
        let e = TycError::interface_isinstance(
            "Serialisable",
            "a.ty",
            "isinstance(x, Serialisable)",
            0,
            26,
        );
        assert!(matches!(e, TycError::InterfaceIsinstance { .. }));
        assert!(e.to_string().contains("Serialisable"));
    }

    #[test]
    fn interface_not_conforming_contains_key_fields() {
        let e = TycError::interface_not_conforming(
            "Writer",
            "MyClass",
            "write",
            "a.ty",
            "x: Writer = MyClass()",
            0,
            20,
        );
        assert!(matches!(e, TycError::InterfaceNotConforming { .. }));
        let msg = e.to_string();
        assert!(msg.contains("Writer"));
        assert!(msg.contains("MyClass"));
        assert!(msg.contains("write"));
    }

    #[test]
    fn immutable_assign_contains_name() {
        let e = TycError::immutable_assign("x", "a.ty", "val x: int = 1\nx = 2", 4, 1, 15, 1);
        assert!(matches!(e, TycError::ImmutableAssign { .. }));
        assert!(e.to_string().contains("x"));
    }

    #[test]
    fn frozen_assign_contains_class_and_field() {
        let e = TycError::frozen_assign("Identity", "name", "a.ty", "i.name = \"Bob\"", 0, 6);
        assert!(matches!(e, TycError::FrozenAssign { .. }));
        let msg = e.to_string();
        assert!(msg.contains("Identity"));
        assert!(msg.contains("name"));
    }

    // ── Diagnostics collection API ────────────────────────────────────────────

    #[test]
    fn new_diagnostics_is_empty() {
        let d = Diagnostics::new();
        assert!(!d.has_errors());
        assert_eq!(d.error_count(), 0);
        assert_eq!(d.warning_count(), 0);
    }

    #[test]
    fn push_error_increments_error_count() {
        let mut d = Diagnostics::new();
        d.push_error(TycError::generic("e1"));
        assert!(d.has_errors());
        assert_eq!(d.error_count(), 1);
        assert_eq!(d.warning_count(), 0);
    }

    /// The `[strictness] nullable-use` knob the docs promise: it governs the
    /// warn-emitted attribute-rooted form and leaves the error-emitted
    /// bare-name form alone.
    #[test]
    fn nullable_use_knob_promotes_demotes_and_drops_the_warn_form_only() {
        let field_form = || TycError::nullable_use("self.db", "Db", "t.ty", "x = 1", 0, 1);
        let bare_form = || TycError::nullable_use("x", "str", "t.ty", "x = 1", 0, 1);
        let build = || {
            let mut d = Diagnostics::new();
            d.push_warning(field_form());
            d.push_error(bare_form());
            d
        };
        let with = |value: &str| SeverityOverrides {
            nullable_use: value.to_owned(),
            ..SeverityOverrides::default()
        };

        let promoted = apply_severity_overrides(build(), &with("error"));
        assert_eq!(
            (promoted.error_count(), promoted.warning_count()),
            (2, 0),
            "\"error\" promotes the field form alongside the bare-name error"
        );

        let dropped = apply_severity_overrides(build(), &with("off"));
        assert_eq!(
            (dropped.error_count(), dropped.warning_count()),
            (1, 0),
            "\"off\" drops the field form; the bare-name error is not governed"
        );

        let relaxed = apply_severity_overrides(build(), &with("warn"));
        assert_eq!(
            (relaxed.error_count(), relaxed.warning_count()),
            (1, 1),
            "\"warn\" leaves both forms at their emitted severity"
        );

        let unset = apply_severity_overrides(build(), &with(""));
        assert_eq!(
            (unset.error_count(), unset.warning_count()),
            (2, 0),
            "unset promotes the field form: \"error\" is the default"
        );
    }

    #[test]
    fn push_warning_increments_warning_count_not_error_count() {
        let mut d = Diagnostics::new();
        d.push_warning(TycError::generic("w1"));
        assert!(!d.has_errors());
        assert_eq!(d.error_count(), 0);
        assert_eq!(d.warning_count(), 1);
    }

    #[test]
    fn extend_merges_both_error_and_warning_lists() {
        let mut a = Diagnostics::new();
        a.push_error(TycError::generic("e1"));
        a.push_warning(TycError::generic("w1"));

        let mut b = Diagnostics::new();
        b.push_error(TycError::generic("e2"));
        b.push_warning(TycError::generic("w2"));

        a.extend(b);
        assert_eq!(a.error_count(), 2);
        assert_eq!(a.warning_count(), 2);
    }

    #[test]
    fn into_parts_separates_errors_and_warnings() {
        let mut d = Diagnostics::new();
        d.push_error(TycError::generic("err"));
        d.push_warning(TycError::generic("warn"));

        let (errors, warnings) = d.into_parts();
        assert_eq!(errors.len(), 1);
        assert_eq!(warnings.len(), 1);
        assert!(errors[0].to_string().contains("err"));
        assert!(warnings[0].to_string().contains("warn"));
    }

    #[test]
    fn errors_and_warnings_slices_are_consistent_with_counts() {
        let mut d = Diagnostics::new();
        d.push_error(TycError::generic("e1"));
        d.push_error(TycError::generic("e2"));
        d.push_warning(TycError::generic("w1"));

        assert_eq!(d.errors().len(), d.error_count());
        assert_eq!(d.warnings().len(), d.warning_count());
    }

    // ── Diagnostic codes are stable ───────────────────────────────────────────

    #[test]
    fn error_codes_are_stable() {
        use miette::Diagnostic;

        let cases: &[(&str, TycError)] = &[
            ("tyc::generic", TycError::generic("x")),
            ("tyc::io", TycError::io("p", &std::io::Error::other("e"))),
            (
                "tyc::type_mismatch",
                TycError::type_mismatch("int", "str", "f.ty", "x", 0, 1),
            ),
            (
                "tyc::unknown_name",
                TycError::unknown_name("x", "f.ty", "x", 0, 1),
            ),
            (
                "tyc::arg_count",
                TycError::wrong_arg_count("f", 1, 2, "f.ty", "f(1,2)", 0, 1),
            ),
            ("tyc::comptime", TycError::comptime("X", "bad")),
        ];

        for (expected_code, err) in cases {
            let code = err
                .code()
                .expect("diagnostic should have a code")
                .to_string();
            assert_eq!(
                &code, expected_code,
                "code mismatch for {expected_code}: got {code}"
            );
        }
    }

    #[test]
    fn typevar_bound_violation_contains_all_three_names() {
        let e = TycError::typevar_bound_violation("T", "int", "Comparable", "f.ty", "f(1)", 0, 4);
        assert!(matches!(e, TycError::TypeVarBoundViolation { .. }));
        let msg = e.to_string();
        assert!(msg.contains('T'), "typevar name should appear");
        assert!(msg.contains("int"), "actual type should appear");
        assert!(msg.contains("Comparable"), "bound should appear");
    }

    #[test]
    fn typevar_bound_violation_code_is_stable() {
        use miette::Diagnostic;
        let e = TycError::typevar_bound_violation("T", "int", "C", "f.ty", "src", 0, 1);
        let code = e.code().unwrap().to_string();
        assert_eq!(code, "tyc::typevar_bound");
    }

    #[test]
    fn dedup_removes_identical_errors() {
        let mut d = Diagnostics::new();
        d.push_error(TycError::generic("same error"));
        d.push_error(TycError::generic("same error"));
        d.push_error(TycError::generic("different error"));
        d.dedup();
        assert_eq!(d.error_count(), 2, "dedup should remove the duplicate");
    }

    #[test]
    fn dedup_preserves_distinct_warnings() {
        let mut d = Diagnostics::new();
        d.push_warning(TycError::generic("warn a"));
        d.push_warning(TycError::generic("warn b"));
        d.dedup();
        assert_eq!(
            d.warning_count(),
            2,
            "distinct warnings should both survive dedup"
        );
    }

    #[test]
    fn dedup_keeps_shared_first_label_distinct_second_label() {
        // Regression: `dedup_vec` keyed on the FIRST label only. A
        // multi-label diagnostic like `immutable_assign` shares its first
        // label (the declaration) across every offending assignment, so
        // `x = 2` and `x = 3` against one `let x` collapsed into a single
        // reported error — the second site stayed hidden until the user
        // fixed the first and re-ran.
        let src = "let x = 1\nx = 2\nx = 3\n";
        let mut d = Diagnostics::new();
        d.push_error(TycError::immutable_assign("x", "a.ty", src, 4, 1, 10, 1));
        d.push_error(TycError::immutable_assign("x", "a.ty", src, 4, 1, 16, 1));
        d.dedup();
        assert_eq!(
            d.error_count(),
            2,
            "each offending assignment site must be reported"
        );
    }

    #[test]
    fn dedupe_distributed_keeps_same_message_at_distinct_spans() {
        // Two occurrences of the *same* mistake on *different* source
        // lines render the same (code, message) but different spans.
        // Both must survive — a span-blind key used to swallow the
        // second occurrence, hiding a real error from the user.
        let src = "let x = 1\nx = 2\nx = 3\n";
        let mut d = Diagnostics::new();
        d.push_error(TycError::immutable_assign("x", "a.ty", src, 4, 1, 10, 1));
        d.push_error(TycError::immutable_assign("x", "a.ty", src, 4, 1, 16, 1));
        d.dedupe_distributed(src, &[]);
        assert_eq!(
            d.error_count(),
            2,
            "identical errors at distinct spans must both be reported"
        );
    }

    #[test]
    fn dedupe_distributed_collapses_identical_span_duplicates() {
        // Exact duplicates (same code, message, AND span) still collapse.
        let src = "let x = 1\nx = 2\n";
        let mut d = Diagnostics::new();
        d.push_error(TycError::immutable_assign("x", "a.ty", src, 4, 1, 10, 1));
        d.push_error(TycError::immutable_assign("x", "a.ty", src, 4, 1, 10, 1));
        d.dedupe_distributed(src, &[]);
        assert_eq!(d.error_count(), 1, "exact duplicates must collapse");
    }

    // ── Doc URLs are wired to every variant ───────────────────────────────────

    #[test]
    fn immutable_assign_has_doc_url() {
        use miette::Diagnostic;
        let e = TycError::immutable_assign("x", "a.ty", "let x = 1\nx = 2", 4, 1, 10, 1);
        let url = e.url().expect("expected a documentation URL").to_string();
        assert!(url.contains("immutable_assign"), "got {url}");
        assert!(url.starts_with("https://"), "got {url}");
    }

    // ── New Phase 5 variants ──────────────────────────────────────────────────

    #[test]
    fn invalid_config_value_contains_key_value_and_allowed() {
        let e = TycError::invalid_config_value(
            "emit.class-default",
            "plain",
            "`dataclass` | `frozen`",
            "typhon.toml",
        );
        assert!(matches!(e, TycError::InvalidConfigValue { .. }));
        let msg = e.to_string();
        assert!(msg.contains("plain"), "value should appear");
        assert!(msg.contains("emit.class-default"), "key should appear");
        assert!(msg.contains("typhon.toml"), "path should appear");
        assert!(msg.contains("dataclass"), "allowed list should appear");
    }

    #[test]
    fn orphan_py_import_contains_import_path() {
        let e =
            TycError::orphan_py_import(".helper", "src/main.ty", "from .helper import foo", 0, 17);
        assert!(matches!(e, TycError::OrphanPyImport { .. }));
        assert!(e.to_string().contains(".helper"));
    }

    #[test]
    fn python_semantic_drift_contains_expression_and_detail() {
        let e = TycError::python_semantic_drift(
            "1 + True",
            "bool is a subtype of int in CPython",
            "a.ty",
            "1 + True",
            0,
            8,
        );
        assert!(matches!(e, TycError::PythonSemanticDrift { .. }));
        let msg = e.to_string();
        assert!(msg.contains("1 + True"));
        assert!(msg.contains("bool is a subtype"));
    }

    #[test]
    fn contains_secret_literal_contains_name_and_env_key() {
        let e = TycError::contains_secret_literal("API_KEY", "MY_API_KEY");
        assert!(matches!(e, TycError::ContainsSecretLiteral { .. }));
        let msg = e.to_string();
        assert!(msg.contains("API_KEY"), "binding name should appear");
    }

    #[test]
    fn sanitised_cache_gives_each_diagnostic_its_own_source() {
        // The cache must be keyed by the buffer a diagnostic actually
        // carries, not by the file it belongs to: two diagnostics in one
        // file can hold different buffers (one remapped onto the `.ty`
        // text, one still on the preprocessed one), and lending the first's
        // buffer to the second renders its span against the wrong text.
        let original = "impl SDK:\n    def req(self, b: int?) -> int:\n        return b\n";
        let preprocessed = concat!(
            "class __typhon_impl_SDK(object):\n",
            "    def req(self, b: int | None) -> int:\n",
            "        return b\n",
        );
        let a = TycError::parse("k.ty", original, "boom", 0);
        let b = TycError::parse("k.ty", preprocessed, "boom", 0);

        let mut cache = SanitisedSourceCache::new();
        let sa = cache.get(&a).expect("source a");
        let sb = cache.get(&b).expect("source b");
        assert_eq!(
            sa.inner().as_str(),
            original,
            "a diagnostic on the original source keeps it verbatim"
        );
        assert!(
            !sb.inner().contains("__typhon_impl_"),
            "the preprocessed one is still sanitised: {}",
            sb.inner()
        );
        assert_ne!(
            sa.inner(),
            sb.inner(),
            "the two must not be given the same buffer"
        );
        // Asking again for the same buffer reuses the cached entry rather
        // than sanitising a second time.
        let again = cache.get(&b).expect("source b again");
        assert_eq!(again.inner(), sb.inner());
    }

    #[test]
    fn new_variant_codes_are_stable() {
        use miette::Diagnostic;
        let cases: &[(&str, TycError)] = &[
            (
                "tyc::invalid_config_value",
                TycError::invalid_config_value("k", "v", "a|b", "typhon.toml"),
            ),
            (
                "tyc::orphan_py_import",
                TycError::orphan_py_import(".x", "a.ty", "from .x import y", 0, 1),
            ),
            (
                "tyc::python_semantic_drift",
                TycError::python_semantic_drift("e", "d", "a.ty", "e", 0, 1),
            ),
            (
                "tyc::contains_secret_literal",
                TycError::contains_secret_literal("API_KEY", "API_KEY"),
            ),
        ];
        for (expected_code, err) in cases {
            let code = err.code().unwrap().to_string();
            assert_eq!(&code, expected_code, "code mismatch: got {code}");
        }
    }
}

// ── severity overrides ────────────────────────────────────────────────────────

/// The `[strictness]` severity knobs, as plain strings.
///
/// This exists so the reclassification rules live in exactly one place. They
/// used to live in the `tyc` binary crate, keyed off `TyphonConfig` — which
/// the language server cannot reach, so `tyc lsp` ignored every severity knob
/// and squiggled diagnostics a project had explicitly turned off in its
/// `typhon.toml`. Editor and CI disagreeing about what is an error erodes
/// trust in the whole diagnostic surface, so the rules are stated once, here,
/// in a crate both surfaces already depend on.
///
/// An empty string means "not configured" and takes the diagnostic's default.
/// The `[strictness]` severity values `tyc check` / `tyc build` accept. A
/// value outside this set is a hard config error on the CLI, so no surface
/// may quietly honour one: shared here so the language server applies the
/// same rule instead of passing an unrecognised string through.
pub const ALLOWED_SEVERITIES: [&str; 3] = ["off", "warn", "error"];

/// True when `value` is a severity the CLI would accept, or the empty
/// string that means "not configured".
pub fn is_valid_severity(value: &str) -> bool {
    let v = value.trim();
    v.is_empty() || ALLOWED_SEVERITIES.contains(&v)
}

#[derive(Debug, Clone, Default)]
pub struct SeverityOverrides {
    /// `"warn"` (default) | `"error"` | `"off"`.
    pub unused_import: String,
    /// `"warn"` (default) | `"error"` | `"off"`.
    pub methods_in_class_body: String,
    /// `"error"` (default) | `"warn"` | `"off"`. Governs only the
    /// warn-emitted *attribute-rooted* form of `tyc::nullable_use`; the
    /// error-emitted bare-name form is not reclassified by this knob.
    pub nullable_use: String,
    /// `"warn"` (default) | `"error"` | `"off"`.
    pub require_with: String,
    /// `"warn"` (default) | `"error"` | `"off"`.
    pub blocking_in_async: String,
    /// `"error"` (default) | `"warn"` | `"off"`.
    pub stub_check: String,
    /// `"error"` (default) | `"warn"` | `"off"`.
    pub exhaustive_match: String,
}

impl SeverityOverrides {
    /// True when no knob asks for a change of classification, so the caller
    /// can hand back the input untouched.
    ///
    /// Note this is *not* "every knob is at its documented default": it is
    /// "every knob agrees with the severity the diagnostic was emitted at".
    /// `stub-check` defaults to `"error"` while `StubMismatch` is emitted as
    /// a warning, so the default is a promotion and therefore real work;
    /// `exhaustive-match` defaults to `"error"` and `NonExhaustiveMatch` is
    /// already an error, so that one genuinely is a no-op.
    pub fn is_noop(&self) -> bool {
        let stays_warning = |s: &str| s.is_empty() || s == "warn";
        stays_warning(&self.unused_import)
            && stays_warning(&self.methods_in_class_body)
            && (self.nullable_use == "warn")
            && stays_warning(&self.require_with)
            && stays_warning(&self.blocking_in_async)
            && (self.stub_check == "warn")
            && (self.exhaustive_match.is_empty() || self.exhaustive_match == "error")
    }
}

/// Reclassify `diags` according to `overrides`.
///
/// `"off"` drops the diagnostic entirely, `"warn"` demotes it, `"error"`
/// promotes it. Diagnostics with no configured knob pass through unchanged.
pub fn apply_severity_overrides(diags: Diagnostics, overrides: &SeverityOverrides) -> Diagnostics {
    if overrides.is_noop() {
        return diags;
    }
    let (errors, warnings) = diags.into_parts();
    let mut out = Diagnostics::new();

    // `NonExhaustiveMatch` is emitted as an error, so honouring "warn"/"off"
    // means reclassifying it out of the errors bucket.
    for err in errors {
        if matches!(err, TycError::NonExhaustiveMatch { .. }) {
            match overrides.exhaustive_match.as_str() {
                "off" => {}
                "warn" => out.push_warning(err),
                _ => out.push_error(err),
            }
        } else {
            out.push_error(err);
        }
    }

    for warn in warnings {
        // (matcher, knob, promote-by-default)
        let knob = if matches!(warn, TycError::UnusedImport { .. }) {
            Some((overrides.unused_import.as_str(), false))
        } else if matches!(warn, TycError::MethodInClassBody { .. }) {
            Some((overrides.methods_in_class_body.as_str(), false))
        } else if matches!(warn, TycError::NullableUse { .. }) {
            // Only the warn-emitted (attribute-rooted) form reaches this
            // loop; the bare-name form is emitted as an error and stays one.
            // Promoted to an error unless explicitly relaxed (`"warn"`):
            // `self.conn.execute()` on a `conn: Conn?` is the headline
            // Rule-3 crash, and since the 2026-09-30 review it fails the
            // build by default like the bare-name form.
            Some((overrides.nullable_use.as_str(), true))
        } else if matches!(warn, TycError::ResourceNotManaged { .. }) {
            Some((overrides.require_with.as_str(), false))
        } else if matches!(warn, TycError::BlockingInAsync { .. }) {
            Some((overrides.blocking_in_async.as_str(), false))
        } else if matches!(warn, TycError::StubMismatch { .. }) {
            // Stub drift is promoted to an error unless explicitly relaxed.
            Some((overrides.stub_check.as_str(), true))
        } else {
            None
        };
        match knob {
            Some(("off", _)) => {}
            Some(("error", _)) => out.push_error(warn),
            Some(("warn", _)) => out.push_warning(warn),
            // Unset / unrecognised: keep the diagnostic's own default.
            Some((_, true)) => out.push_error(warn),
            Some((_, false)) | None => out.push_warning(warn),
        }
    }
    out
}
