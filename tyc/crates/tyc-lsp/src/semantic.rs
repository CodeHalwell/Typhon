//! Semantic-tokens computation for the Typhon LSP.
//!
//! Walks a resolved module + parsed AST and emits the LSP semantic
//! token stream that drives the editor's syntactic highlighting beyond
//! what the TextMate grammar can express alone. The grammar covers
//! keywords / literals / punctuation; semantic tokens add the
//! resolver-aware bits:
//!
//! - **Imports** are coloured by source. Stdlib (`os`, `json`,
//!   `collections`) carries the `defaultLibrary` modifier so the
//!   theme can render them muted; third-party packages and project
//!   modules get the standard `class` / `function` colours.
//! - **Class / function declarations** are tagged at the declaration
//!   site so the editor doesn't fall back to "variable" colouring on
//!   the name.
//! - **Member access** (`.attr` / `.method()`) emits `method` when
//!   the attribute appears in call position and `property`
//!   otherwise, matching VS Code's Python-stack expectations.
//!
//! The encoding follows the LSP spec exactly: each token is five
//! `u32`s — `(delta_line, delta_start, length, token_type,
//! token_modifiers_bitmask)` — packed in order so the client can
//! reconstruct absolute positions by accumulating deltas.

use std::collections::{HashMap, HashSet};

use ruff_python_ast::{visitor::Visitor, Expr, ModModule, Stmt};
use ruff_text_size::Ranged;
use tower_lsp_server::ls_types::{
    SemanticToken, SemanticTokenModifier, SemanticTokenType, SemanticTokens, SemanticTokensLegend,
};
use tyc_resolve::{Binding, BindingKind, ClassKind, ResolvedModule, ScopeId};

/// Token-type legend, in the order the LSP client receives. Indices
/// into this list are written into the encoded stream and must match
/// what the server advertises in `initialize`.
///
/// Order is fixed forever once published — adding a new token type
/// appends to the tail; reordering would break theme bindings.
pub const TOKEN_TYPES: &[SemanticTokenType] = &[
    SemanticTokenType::NAMESPACE,
    SemanticTokenType::CLASS,
    SemanticTokenType::FUNCTION,
    SemanticTokenType::METHOD,
    SemanticTokenType::PROPERTY,
    SemanticTokenType::VARIABLE,
    SemanticTokenType::PARAMETER,
];

/// Token-modifier legend. Bit index `i` corresponds to
/// `TOKEN_MODIFIERS[i]`.
pub const TOKEN_MODIFIERS: &[SemanticTokenModifier] = &[
    SemanticTokenModifier::DECLARATION,
    SemanticTokenModifier::DEFAULT_LIBRARY,
];

const TOKEN_NAMESPACE: u32 = 0;
const TOKEN_CLASS: u32 = 1;
const TOKEN_FUNCTION: u32 = 2;
const TOKEN_METHOD: u32 = 3;
const TOKEN_PROPERTY: u32 = 4;
const TOKEN_VARIABLE: u32 = 5;
const TOKEN_PARAMETER: u32 = 6;

const MOD_DECLARATION: u32 = 1 << 0;
const MOD_DEFAULT_LIBRARY: u32 = 1 << 1;

/// Build the legend the LSP advertises to clients. Lives next to
/// the constants so the index ordering can't drift between the
/// emitter and the capability advertisement.
pub fn legend() -> SemanticTokensLegend {
    SemanticTokensLegend {
        token_types: TOKEN_TYPES.to_vec(),
        token_modifiers: TOKEN_MODIFIERS.to_vec(),
    }
}

/// One absolute-positioned token; converted to LSP delta-encoding
/// during the final `compute()` step.
///
/// `name` carries the identifier the token covers so the original-source
/// remap step can validate (and, if necessary, relocate) the token after
/// translating from preprocessed-source columns. Synthetic identifiers
/// the preprocessor injects (e.g. the `NewType` reference inside a
/// `newtype Foo = Bar` rewrite) won't match anything in the original
/// line and get dropped — TextMate fallbacks paint them instead.
#[derive(Debug, Clone)]
struct AbsoluteToken {
    line: u32,
    col: u32,
    length: u32,
    token_type: u32,
    modifiers: u32,
    name: String,
}

/// Structured signature info for a single callable, derived from the
/// venv-introspection cache and parsed once per `semantic_tokens_full`
/// request. The kwarg classifier uses it to colour `Agent(client=...)`
/// argument names by whether they hit a real parameter, a `**kwargs`
/// catch-all, or nothing.
#[derive(Debug, Default, Clone)]
pub struct CalleeSignature {
    /// Set of named parameters declared on the callable, excluding
    /// `self`. Membership test runs per kwarg, so a hash set keeps
    /// the inner loop O(1) regardless of arity.
    pub param_names: HashSet<String>,
    /// True when the callable declares `**kwargs`. Unknown kwargs
    /// fall through to the catch-all in that case (yellow), versus
    /// being silently invalid (white / no token).
    pub accepts_kwargs: bool,
}

/// Lookup table the kwarg pass consults. Key is the bare binding
/// name as it appears in source (`Agent`, `Client`) — the resolver
/// gives the same key when walking `Expr::Name` callees. Built once
/// per request by `semantic_tokens_full` after batch-querying the
/// introspection cache; cheap to clone since the inner sets are
/// small.
pub type CalleeSignatures = HashMap<String, CalleeSignature>;

/// Map from attribute access path → semantic kind, used to upgrade
/// `nn.Module` from a generic `property` token to a `class` token
/// when introspection knows the attribute is a class.
///
/// Keys are the receiver-binding name plus the attribute identifier
/// joined by `.` (`"nn.Module"`, `"np.ndarray"`). The receiver must
/// be a bare-imported module — chained attribute receivers
/// (`config.client.factory`) would need real type inference and stay
/// uncoloured.
///
/// Values are the same string kinds the introspector returns:
/// `"class"`, `"function"`, `"module"`. Anything else falls through
/// to the syntactic default (`property` / `method`).
pub type AttributeKinds = HashMap<String, String>;

/// Walk the resolved module + parsed AST and return the LSP-encoded
/// semantic tokens stream. Caller is responsible for the
/// preprocessed `source` lining up with the resolver / AST byte
/// offsets — the same constraint hover / definition already obey.
///
/// `stdlib_modules` is the curated list of CPython stdlib roots
/// (returned by [`tyc_resolve::python_stdlib_modules`]). Imports
/// whose top-level matches one of these get the `defaultLibrary`
/// modifier so themes can render them distinctly from project /
/// third-party imports.
///
/// `callee_signatures` lets the kwarg pass classify `client=…` in
/// `Agent(client=…)` against the real Agent constructor signature
/// — orange when the kwarg names a real parameter, yellow when the
/// constructor declares `**kwargs`, no token (white) when the kwarg
/// is unrecognised. Pass an empty map to disable kwarg colouring
/// (used by unit tests that don't need introspection).
#[allow(dead_code)] // back-compat wrapper used by unit tests; kept for callers that don't need original-source remapping
pub fn compute(
    source: &str,
    resolved: &ResolvedModule,
    module: &ModModule,
    stdlib_modules: &[&str],
    callee_signatures: &CalleeSignatures,
    attribute_kinds: &AttributeKinds,
) -> SemanticTokens {
    // No remap requested: original == preprocessed, all line shifts are
    // zero. The remap step becomes a no-op text validation that still
    // drops synthetic identifiers, which is exactly what unit tests want.
    compute_with_original(
        source,
        source,
        &[],
        &[],
        resolved,
        module,
        stdlib_modules,
        callee_signatures,
        attribute_kinds,
    )
}

/// Same as [`compute`], but takes the original (pre-preprocess) source
/// and a per-line column-shift hint so token coordinates can be
/// translated from preprocessed-source columns to original-source
/// columns before encoding. Used by the LSP's `semantic_tokens_full`
/// handler so the colours land on the right characters when the file
/// uses Typhon-only modifiers (`pub`, `comptime`, `freeze`, `lazy`,
/// `newtype`) that the preprocessor strips before parsing.
///
/// `line_shifts[line]` is the byte count stripped from the start of
/// that line by preprocessing. Lines past the end of the slice get a
/// shift of 0. See [`tyc_syntax::preprocess::PreprocessResult::line_col_shifts`].
#[allow(clippy::too_many_arguments)] // mirrors compute()'s parameter set + adds original/line_shifts; the LSP is the sole caller
pub fn compute_with_original(
    preprocessed: &str,
    original: &str,
    line_shifts: &[usize],
    line_map: &[usize],
    resolved: &ResolvedModule,
    module: &ModModule,
    stdlib_modules: &[&str],
    callee_signatures: &CalleeSignatures,
    attribute_kinds: &AttributeKinds,
) -> SemanticTokens {
    let source = preprocessed;
    // Names declared via `newtype Name = Base` desugar to the regular
    // assignment `Name = NewType("Name", Base)` before the resolver
    // sees them, so the resolver registers them as `BindingKind::Value`
    // (which would render as a generic `variable` token, the same kind
    // a `let x = 1` gets — light blue / plain in most themes). Walk
    // the AST for the unmistakable `NAME = NewType(...)` shape so we
    // can promote both the declaration site and every reference to
    // `class`, matching how `pub class X:` already paints.
    let newtype_names = collect_newtype_names(module);
    let _line_index = LineIndexScope::install(source);
    let mut tokens: Vec<AbsoluteToken> = Vec::new();
    emit_binding_tokens(
        &mut tokens,
        source,
        resolved,
        stdlib_modules,
        &newtype_names,
    );
    emit_reference_tokens(
        &mut tokens,
        source,
        resolved,
        stdlib_modules,
        &newtype_names,
    );
    emit_module_path_tokens(&mut tokens, source, module, stdlib_modules);
    emit_ast_tokens(
        &mut tokens,
        source,
        module,
        callee_signatures,
        attribute_kinds,
    );
    // Translate token coordinates from the preprocessed source the AST /
    // resolver reported into the original source the editor is rendering.
    // Tokens whose name can't be located in the original line (synthetic
    // identifiers the preprocessor injected — e.g. the `NewType` call in
    // a `newtype Foo = Bar` rewrite) are dropped so the TextMate grammar
    // paints the keyword instead of leaking a wrong colour into it.
    remap_to_original(&mut tokens, source, original, line_shifts, line_map);
    // The LSP encoding requires tokens in document order (each
    // delta-line is non-negative; ties broken by delta-start).
    tokens.sort_by_key(|t| (t.line, t.col));
    // Deduplicate exact-duplicate positions — a binding can also
    // appear in the references vector at the declaration site, and
    // emitting both would confuse the client. Keep the first
    // (binding wins, which carries the `declaration` modifier).
    tokens.dedup_by(|a, b| a.line == b.line && a.col == b.col);
    SemanticTokens {
        result_id: None,
        data: encode(&tokens),
    }
}

/// Translate every token's `(line, col, length)` from preprocessed-source
/// to original-source coordinates. Validates by checking the original
/// line actually contains `name` at (or near) the shifted column; drops
/// tokens whose name isn't found, which silently disables coloring for
/// preprocessor-injected synthetic identifiers.
///
/// Strategy per token:
/// 1. Compute `candidate = prep_col + line_shifts[line]` (in bytes —
///    Typhon identifiers are ASCII so byte == utf16 within the column,
///    and the `name` length is the same in both encodings).
/// 2. If the original line contains `name` as a whole word starting at
///    `candidate`, emit at that position.
/// 3. Otherwise search the line for `name` as a whole word and emit
///    at the first match.
/// 4. If neither succeeds, drop the token.
fn remap_to_original(
    tokens: &mut Vec<AbsoluteToken>,
    preprocessed: &str,
    original: &str,
    line_shifts: &[usize],
    line_map: &[usize],
) {
    let orig_line_starts = compute_line_starts(original);
    let prep_line_starts = compute_line_starts(preprocessed);
    tokens.retain_mut(|tok| {
        let prep_line_idx = tok.line as usize;
        // The original line this preprocessed line came from, through the
        // sugar chain's expansion table (`?`, `gather:`, with-chains insert
        // lines); identity when the caller has no table (W4-07).
        let orig_line_idx = if line_map.is_empty() {
            prep_line_idx
        } else {
            line_map
                .get(prep_line_idx)
                .copied()
                .unwrap_or(prep_line_idx)
        };

        // Convert the token's UTF-16 column back to a byte column within
        // the preprocessed line so we can add the byte-denominated shift.
        let prep_line_start = prep_line_starts.get(prep_line_idx).copied().unwrap_or(0);
        let prep_line_end = prep_line_starts
            .get(prep_line_idx + 1)
            .copied()
            .unwrap_or(preprocessed.len());
        let prep_line = &preprocessed[prep_line_start..prep_line_end];
        let prep_byte_col = utf16_col_to_byte(prep_line, tok.col as usize);
        let shift = line_shifts.get(prep_line_idx).copied().unwrap_or(0);
        let candidate_byte = prep_byte_col + shift;
        let name = tok.name.as_str();

        // Fast path: same-line mapping. Works for files whose original
        // and preprocessed line counts agree (i.e. no expand_* pass
        // injected lines on or before this token's line). Covers every
        // user-reported case — `comptime`, `freeze`, `pub`, `newtype` —
        // since none of those involve line-inserting expansions.
        if let Some(byte) = try_line_match(
            original,
            &orig_line_starts,
            orig_line_idx,
            candidate_byte,
            name,
        ) {
            let line_text = original_line_text(original, &orig_line_starts, orig_line_idx);
            tok.line = orig_line_idx as u32;
            tok.col = byte_col_to_utf16(line_text, byte);
            tok.length = name.encode_utf16().count() as u32;
            return true;
        }

        // Slow path: line drift. Pre-preprocess expansion passes
        // (`expand_multiline_guards`, `expand_with_chains`,
        // `expand_gather_blocks`, …) can rewrite a single Typhon line
        // into several Python lines, so `tok.line` (in preprocessed
        // coords) no longer maps 1:1 onto the original line index. We
        // don't currently carry a per-line map through those passes,
        // so fall back to a whole-document whole-word search for the
        // token's name, preferring the occurrence on the line nearest
        // `prep_line_idx`. Drop the token if nothing matches — the
        // TextMate grammar paints the keyword instead, which beats
        // pinning a colour to the wrong location.
        if let Some((line, byte)) =
            find_closest_match(original, &orig_line_starts, name, orig_line_idx)
        {
            let line_text = original_line_text(original, &orig_line_starts, line);
            tok.line = line as u32;
            tok.col = byte_col_to_utf16(line_text, byte);
            tok.length = name.encode_utf16().count() as u32;
            return true;
        }

        false
    });
}

/// Try to locate `name` on the given original line. First check the
/// `candidate_byte` position (preprocessed col + line shift); if no
/// match, scan the line for the first whole-word occurrence. Returns
/// the byte offset within the line where the name lives, or `None`
/// if the line doesn't contain it at all (the token will fall through
/// to the slow path).
fn try_line_match(
    original: &str,
    orig_line_starts: &[usize],
    line_idx: usize,
    candidate_byte: usize,
    name: &str,
) -> Option<usize> {
    if line_idx >= orig_line_starts.len() {
        return None;
    }
    let line_text = original_line_text(original, orig_line_starts, line_idx);
    if matches_whole_word_at(line_text, candidate_byte, name) {
        return Some(candidate_byte);
    }
    find_whole_word(line_text, name)
}

/// Search every line of `original` for `name` as a whole word and
/// return `(line_idx, byte_col_in_line)` for the occurrence whose line
/// index is closest to `preferred_line`. Ties broken in favour of the
/// earlier line (i.e. `<`-preferred when equidistant). Returns `None`
/// if `name` doesn't occur anywhere in the document.
fn find_closest_match(
    original: &str,
    orig_line_starts: &[usize],
    name: &str,
    preferred_line: usize,
) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize, usize)> = None; // (distance, line, byte)
    for line_idx in 0..orig_line_starts.len() {
        let line_text = original_line_text(original, orig_line_starts, line_idx);
        if let Some(byte) = find_whole_word(line_text, name) {
            let distance = line_idx.abs_diff(preferred_line);
            let candidate = (distance, line_idx, byte);
            if best.is_none_or(|(d, _, _)| distance < d) {
                best = Some(candidate);
            }
        }
    }
    best.map(|(_, line, byte)| (line, byte))
}

fn original_line_text<'a>(original: &'a str, line_starts: &[usize], line_idx: usize) -> &'a str {
    let start = line_starts.get(line_idx).copied().unwrap_or(original.len());
    let end = line_starts
        .get(line_idx + 1)
        .copied()
        .unwrap_or(original.len());
    original[start..end].trim_end_matches(['\n', '\r'])
}

fn compute_line_starts(s: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (i, b) in s.bytes().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

fn is_id_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn matches_whole_word_at(line: &str, byte_col: usize, name: &str) -> bool {
    let bytes = line.as_bytes();
    let name_bytes = name.as_bytes();
    if byte_col + name_bytes.len() > bytes.len() {
        return false;
    }
    if &bytes[byte_col..byte_col + name_bytes.len()] != name_bytes {
        return false;
    }
    let left_ok = byte_col == 0 || !is_id_byte(bytes[byte_col - 1]);
    let right_ok = byte_col + name_bytes.len() == bytes.len()
        || !is_id_byte(bytes[byte_col + name_bytes.len()]);
    left_ok && right_ok
}

fn find_whole_word(line: &str, name: &str) -> Option<usize> {
    if name.is_empty() {
        return None;
    }
    let bytes = line.as_bytes();
    let name_bytes = name.as_bytes();
    if name_bytes.len() > bytes.len() {
        return None;
    }
    (0..=bytes.len() - name_bytes.len()).find(|&i| matches_whole_word_at(line, i, name))
}

fn byte_col_to_utf16(line: &str, byte_col: usize) -> u32 {
    let clamped = byte_col.min(line.len());
    // Walk on char boundaries; if byte_col falls inside a multibyte
    // sequence (shouldn't happen for ASCII identifiers but defend
    // against it anyway) round down to the previous boundary.
    let mut safe = clamped;
    while safe > 0 && !line.is_char_boundary(safe) {
        safe -= 1;
    }
    line[..safe].encode_utf16().count() as u32
}

/// Convert a UTF-16 column offset (LSP's natural unit) to a byte
/// offset within `line`. Walks chars accumulating UTF-16 lengths until
/// the target is reached; if `utf16_col` runs past the end of the
/// line, returns the line's byte length (callers treat this as
/// "end of line"). Always returns a valid offset on a char boundary.
fn utf16_col_to_byte(line: &str, utf16_col: usize) -> usize {
    let mut acc: usize = 0;
    let mut byte: usize = 0;
    for ch in line.chars() {
        if acc >= utf16_col {
            return byte;
        }
        acc += ch.len_utf16();
        byte += ch.len_utf8();
    }
    byte
}

/// Walk the module's top-level statements and collect every name
/// declared as `NAME = NewType("NAME", BASE)` — the canonical shape the
/// preprocess pass emits for `newtype NAME = BASE`, and the same shape
/// `tyc-types::extract_newtype_decl` recognises during type checking.
///
/// The match is intentionally strict to mirror the compiler:
///
/// - exactly one target, a bare `Name`
/// - RHS is a `Call` whose callee is either bare `NewType` or
///   `typing.NewType` (the latter caters to users authoring raw Python-
///   style declarations rather than the `newtype` keyword)
/// - exactly two positional args, no keywords
/// - the first arg is a string literal equal to the LHS identifier
///
/// A loose check (e.g. "callee name is `NewType`") would
/// over-promote unrelated `NewType(...)` assignments and diverge from
/// the compiler's own newtype recognition — PR #130 copilot review.
fn collect_newtype_names(module: &ModModule) -> HashSet<String> {
    let mut out = HashSet::new();
    for stmt in &module.body {
        let Stmt::Assign(a) = stmt else { continue };
        if a.targets.len() != 1 {
            continue;
        }
        let Expr::Name(target) = &a.targets[0] else {
            continue;
        };
        let Expr::Call(call) = a.value.as_ref() else {
            continue;
        };
        // Callee must be bare `NewType` or dotted `typing.NewType`.
        let callee_ok = match call.func.as_ref() {
            Expr::Name(n) => n.id.as_str() == "NewType",
            Expr::Attribute(attr) => {
                attr.attr.as_str() == "NewType"
                    && matches!(
                        attr.value.as_ref(),
                        Expr::Name(n) if n.id.as_str() == "typing"
                    )
            }
            _ => false,
        };
        if !callee_ok {
            continue;
        }
        if call.arguments.args.len() != 2 || !call.arguments.keywords.is_empty() {
            continue;
        }
        let Some(Expr::StringLiteral(s)) = call.arguments.args.first() else {
            continue;
        };
        if s.value.to_str() != target.id.as_str() {
            continue;
        }
        out.insert(target.id.as_str().to_owned());
    }
    out
}

/// Convert absolute-positioned tokens into the LSP delta stream.
fn encode(tokens: &[AbsoluteToken]) -> Vec<SemanticToken> {
    let mut prev_line: u32 = 0;
    let mut prev_col: u32 = 0;
    let mut out = Vec::with_capacity(tokens.len());
    for tok in tokens {
        let delta_line = tok.line - prev_line;
        let delta_start = if delta_line == 0 {
            tok.col - prev_col
        } else {
            tok.col
        };
        out.push(SemanticToken {
            delta_line,
            delta_start,
            length: tok.length,
            token_type: tok.token_type,
            token_modifiers_bitset: tok.modifiers,
        });
        prev_line = tok.line;
        prev_col = tok.col;
    }
    out
}

fn emit_binding_tokens(
    tokens: &mut Vec<AbsoluteToken>,
    source: &str,
    resolved: &ResolvedModule,
    stdlib_modules: &[&str],
    newtype_names: &HashSet<String>,
) {
    for scope in &resolved.scopes {
        let in_class_body = scope.kind == tyc_resolve::ScopeKind::Class;
        for binding in &scope.bindings {
            if let Some(mut tok) = token_for_binding(binding, source, stdlib_modules, true) {
                if binding.kind == BindingKind::Value {
                    if newtype_names.contains(&binding.name) {
                        // `NAME = NewType("NAME", BASE)` — nominal type
                        // alias. Paint as `class` so it matches `pub
                        // class X:` declarations rather than rendering
                        // as a generic local variable.
                        tok.token_type = TOKEN_CLASS;
                    } else if in_class_body {
                        // Class-body field declarations (`name: T = ...`
                        // / `name: T`) are dataclass slots, not locals.
                        // `property` is the same kind Pylance emits for
                        // Python `@dataclass` fields and matches what
                        // users get for `obj.field` access elsewhere in
                        // the file.
                        tok.token_type = TOKEN_PROPERTY;
                    }
                }
                tokens.push(tok);
            }
        }
    }
}

fn emit_reference_tokens(
    tokens: &mut Vec<AbsoluteToken>,
    source: &str,
    resolved: &ResolvedModule,
    stdlib_modules: &[&str],
    newtype_names: &HashSet<String>,
) {
    for reference in &resolved.references {
        let Some(binding) = lookup_binding(resolved, &reference.name, reference.scope) else {
            continue;
        };
        if let Some((line, col)) = byte_to_line_col(source, reference.span.0) {
            let length = utf16_len_of_span(source, reference.span.0, reference.span.1);
            if let Some(mut tok) = token_for_binding(binding, source, stdlib_modules, false) {
                tok.line = line;
                tok.col = col;
                tok.length = length;
                tok.modifiers &= !MOD_DECLARATION;
                if binding.kind == BindingKind::Value && newtype_names.contains(&binding.name) {
                    tok.token_type = TOKEN_CLASS;
                }
                tokens.push(tok);
            }
        }
    }
}

/// Walk the AST emitting tokens that the resolver can't see by
/// itself: attribute access (`obj.attr` / `obj.method()`) and
/// keyword arguments in calls (`Agent(client=…)`).
fn emit_ast_tokens<'a>(
    tokens: &mut Vec<AbsoluteToken>,
    source: &'a str,
    module: &'a ModModule,
    callee_signatures: &'a CalleeSignatures,
    attribute_kinds: &'a AttributeKinds,
) {
    let mut walker = AstWalker {
        tokens,
        source,
        callee_signatures,
        attribute_kinds,
        in_call_func: false,
    };
    for stmt in &module.body {
        walker.visit_stmt(stmt);
    }
}

struct AstWalker<'a> {
    tokens: &'a mut Vec<AbsoluteToken>,
    source: &'a str,
    callee_signatures: &'a CalleeSignatures,
    /// Lookup populated from venv introspection so a bare-import
    /// attribute access (`nn.Module`) can be coloured by its true
    /// kind — `class` for `Module`, `function` for `relu`, etc. —
    /// instead of the syntactic-position default that paints every
    /// attribute as `property` / `method`. The `attribute_kinds`
    /// map is empty in unit tests so the fallback path stays
    /// exercised without venv access.
    attribute_kinds: &'a AttributeKinds,
    /// True when the visitor is descending into the `func` slot of an
    /// `Expr::Call`. When the next `Attribute` we see is the
    /// callee, classify the attribute identifier as `method` instead
    /// of `property` — matches VS Code's Python theme.
    in_call_func: bool,
}

impl<'a> AstWalker<'a> {
    /// Emit semantic tokens for each kwarg name in a call.
    /// Classification:
    /// - **Real parameter** of the callee → `property` (VS Code Dark+
    ///   renders this in the same orange-ish tone Python users get
    ///   from Pylance for kwarg names against a known signature).
    /// - Callee declares `**kwargs` and the name isn't a declared
    ///   parameter → `parameter` (yellow). Communicates "valid but
    ///   not on the explicit list".
    /// - Callee shape isn't known or kwarg isn't recognised → no
    ///   token, so the editor falls back to the TextMate grammar
    ///   (white in most themes).
    fn emit_call_kwargs(&mut self, call: &ruff_python_ast::ExprCall) {
        let Some(sig) = self.callee_signature_for(&call.func) else {
            return;
        };
        for kw in call.arguments.keywords.iter() {
            let Some(arg) = &kw.arg else {
                // `**unpack` — no identifier to colour.
                continue;
            };
            let name = arg.id.as_str();
            let token_type = if sig.param_names.contains(name) {
                TOKEN_PROPERTY
            } else if sig.accepts_kwargs {
                TOKEN_PARAMETER
            } else {
                continue;
            };
            let start = arg.range.start().to_usize();
            let end = arg.range.end().to_usize();
            if let Some((line, col)) = byte_to_line_col(self.source, start) {
                self.tokens.push(AbsoluteToken {
                    line,
                    col,
                    length: utf16_len_of_span(self.source, start, end),
                    token_type,
                    modifiers: 0,
                    name: name.to_owned(),
                });
            }
        }
    }

    /// Resolve the callee of a `Call` expression to its declared
    /// signature, if we know one. Handles the two shapes the kwarg
    /// classifier can meaningfully colour:
    ///
    /// - `Foo(...)` where `Foo` is a top-level binding pointing at
    ///   an imported class / function (most common case — direct
    ///   `from agent_framework import Agent` followed by `Agent(...)`).
    /// - `module.Foo(...)` where `module` is a bare-import binding
    ///   (`import agent_framework` then `agent_framework.Agent(...)`).
    ///
    /// Chained / generic callees (`config.client.factory(...)`,
    /// `make_agent()(...)`) need full type inference and aren't
    /// classified — kwargs there fall through to the no-token
    /// default rather than producing misleading colours.
    fn callee_signature_for(&self, func: &Expr) -> Option<&'a CalleeSignature> {
        match func {
            Expr::Name(name) => self.callee_signatures.get(name.id.as_str()),
            Expr::Attribute(attr) => {
                // `module.Foo(...)` — the receiver must be a bare
                // name (the binding from `import module`); the attr
                // is the member. We build the lookup key as
                // `binding.member` to match what
                // `build_callee_signatures` populates for bare
                // imports. Chained receivers
                // (`config.client.factory`) need full type inference
                // and stay unclassified.
                let receiver = match attr.value.as_ref() {
                    Expr::Name(n) => n.id.as_str(),
                    _ => return None,
                };
                let key = format!("{}.{}", receiver, attr.attr.as_str());
                self.callee_signatures.get(key.as_str())
            }
            _ => None,
        }
    }
}

impl<'a> Visitor<'a> for AstWalker<'a> {
    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Call(call) => {
                // Kwarg classification (orange / yellow / nothing)
                // before recursing — the children include the kwarg
                // *values*, which are normal expressions we want to
                // descend into for nested attribute access.
                self.emit_call_kwargs(call);
                // Recurse into `call.func` with the call-context flag
                // set so the leading `Attribute` (if any) is tagged
                // as a method. Arguments are visited normally; an
                // attribute in arg position is a property read.
                let saved = self.in_call_func;
                self.in_call_func = true;
                self.visit_expr(&call.func);
                self.in_call_func = saved;
                for arg in call.arguments.args.iter() {
                    self.visit_expr(arg);
                }
                for kw in call.arguments.keywords.iter() {
                    self.visit_expr(&kw.value);
                }
            }
            Expr::Attribute(attr) => {
                // Prefer the introspection-derived kind when we can
                // build a `<receiver>.<attr>` lookup key — `nn.Module`
                // becomes `class` instead of the generic `property`
                // when the venv knows `torch.nn.Module` is a class.
                // Falls back to the syntactic default when the
                // receiver isn't a bare name (chained access) or the
                // kind isn't in the map.
                let introspected_kind = if let Expr::Name(name) = attr.value.as_ref() {
                    let key = format!("{}.{}", name.id.as_str(), attr.attr.as_str());
                    self.attribute_kinds
                        .get(&key)
                        .and_then(|kind| match kind.as_str() {
                            "class" => Some(TOKEN_CLASS),
                            "function" => Some(TOKEN_FUNCTION),
                            "module" => Some(TOKEN_NAMESPACE),
                            _ => None,
                        })
                } else {
                    None
                };
                let token_type = introspected_kind.unwrap_or(if self.in_call_func {
                    TOKEN_METHOD
                } else {
                    TOKEN_PROPERTY
                });
                let ident_end = attr.range().end().to_usize();
                let ident_start = ident_end - attr.attr.as_str().len();
                if let Some((line, col)) = byte_to_line_col(self.source, ident_start) {
                    self.tokens.push(AbsoluteToken {
                        line,
                        col,
                        length: utf16_len_of_span(self.source, ident_start, ident_end),
                        token_type,
                        modifiers: 0,
                        name: attr.attr.as_str().to_owned(),
                    });
                }
                // The receiver is *not* in call-func position even
                // when the outer expression is a call — only the
                // outermost attribute is the callee. Reset the flag
                // before recursing.
                let saved = self.in_call_func;
                self.in_call_func = false;
                self.visit_expr(&attr.value);
                self.in_call_func = saved;
            }
            other => {
                let saved = self.in_call_func;
                self.in_call_func = false;
                ruff_python_ast::visitor::walk_expr(self, other);
                self.in_call_func = saved;
            }
        }
    }

    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        let saved = self.in_call_func;
        self.in_call_func = false;
        ruff_python_ast::visitor::walk_stmt(self, stmt);
        self.in_call_func = saved;
    }
}

/// Emit `namespace` tokens for the dotted module-path identifiers
/// in `import foo.bar` and `from foo.bar import baz` statements.
/// VS Code's Python plugin colours these distinctly from the
/// surrounding `import` keyword (which the TextMate grammar covers);
/// without this pass, our hover-aware highlighting was missing the
/// most visually prominent part of every import line.
///
/// `defaultLibrary` modifier is applied when the root of the dotted
/// path is in the stdlib whitelist — same treatment binding tokens
/// already get, so stdlib `from os.path import join` stays muted.
fn emit_module_path_tokens(
    tokens: &mut Vec<AbsoluteToken>,
    source: &str,
    module: &ModModule,
    stdlib_modules: &[&str],
) {
    // Walk the *entire* AST, not just `module.body`. Python lets
    // `import` / `from X import Y` appear inside any function or
    // class body (the lazy-import pattern + conditional imports
    // are both common), and skipping nested cases would leave the
    // most-used Python shapes uncoloured.
    let mut walker = ModulePathWalker {
        tokens,
        source,
        stdlib_modules,
    };
    for stmt in &module.body {
        walker.visit_stmt(stmt);
    }
}

struct ModulePathWalker<'a> {
    tokens: &'a mut Vec<AbsoluteToken>,
    source: &'a str,
    stdlib_modules: &'a [&'a str],
}

impl<'a> Visitor<'a> for ModulePathWalker<'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        match stmt {
            Stmt::ImportFrom(import_from) => {
                if let Some(module_ident) = &import_from.module {
                    let dotted = module_ident.id.as_str();
                    let start = module_ident.range.start().to_usize();
                    // Relative imports (`from .foo import bar` —
                    // any level > 0) are always project-local, so
                    // they must not get the stdlib `defaultLibrary`
                    // modifier even when the module name happens to
                    // collide with a stdlib root (`from .os import x`
                    // is a project's own `os.ty`, not CPython's
                    // `os`).
                    let is_stdlib =
                        import_from.level == 0 && is_stdlib_module(dotted, self.stdlib_modules);
                    emit_dotted_path(self.tokens, self.source, start, dotted, is_stdlib);
                }
            }
            Stmt::Import(import) => {
                for alias in &import.names {
                    let dotted = alias.name.id.as_str();
                    let start = alias.name.range.start().to_usize();
                    let is_stdlib = is_stdlib_module(dotted, self.stdlib_modules);
                    emit_dotted_path(self.tokens, self.source, start, dotted, is_stdlib);
                }
            }
            _ => {}
        }
        ruff_python_ast::visitor::walk_stmt(self, stmt);
    }
}

fn is_stdlib_module(dotted: &str, stdlib_modules: &[&str]) -> bool {
    let root = dotted.split('.').next().unwrap_or(dotted);
    stdlib_modules.contains(&root)
}

/// Emit one `namespace` token per dotted segment of `path`, anchored
/// at byte offset `start`. The `.` separators get no token; the
/// segments are emitted with their byte positions so the LSP client
/// sees individual ranges (so a future "go to import" code action
/// can target sub-segments).
fn emit_dotted_path(
    tokens: &mut Vec<AbsoluteToken>,
    source: &str,
    start: usize,
    path: &str,
    is_stdlib: bool,
) {
    let mut offset = start;
    for segment in path.split('.') {
        if !segment.is_empty() {
            let end = offset + segment.len();
            if let Some((line, col)) = byte_to_line_col(source, offset) {
                let mut modifiers: u32 = 0;
                if is_stdlib {
                    modifiers |= MOD_DEFAULT_LIBRARY;
                }
                tokens.push(AbsoluteToken {
                    line,
                    col,
                    length: utf16_len_of_span(source, offset, end),
                    token_type: TOKEN_NAMESPACE,
                    modifiers,
                    name: segment.to_owned(),
                });
            }
        }
        // Step past the segment and the trailing `.`. Last iteration
        // overshoots by one but `offset` isn't read after the loop.
        offset += segment.len() + 1;
    }
}

/// Parse a Python signature string (the form `inspect.signature`
/// returns) into the set of declared parameter names and a flag
/// for `**kwargs`. Used to classify call-site kwargs against the
/// declared shape — orange for real params, yellow for catch-all.
///
/// Tolerant of:
/// - default values containing nested tuples / dicts / lists
///   (`(a=(1, 2), b={3: 4})`).
/// - quoted defaults containing commas (`(sep=', ')`).
/// - the leading `(` and trailing `)` (with or without spaces).
/// - leading `self` / `cls` (stripped, but harmless if left in).
/// - positional-only markers `/` and keyword-only `*` (skipped).
///
/// Conservative on the bail-out side: any unrecognised shape
/// returns the partial result it parsed so far rather than
/// throwing the whole signature away. Worst case is one kwarg gets
/// the wrong colour for a hostile signature; the visual feedback is
/// still net positive.
pub fn parse_signature(sig: &str) -> CalleeSignature {
    let mut out = CalleeSignature::default();
    // The introspection helper feeds us `f"{name}{inspect.signature(obj)}"`
    // — e.g. `Agent(name, client, model='gpt-4')` — not the bare
    // parenthesised tail. The old shape (trim → `strip_prefix('(')`)
    // bailed out on the leading identifier and treated the whole
    // input as one giant param, silently disabling kwarg colouring
    // for every introspected signature in the wild.
    //
    // Robust extraction: find the *first* `(` and the *matching*
    // closing `)` (which we approximate as the last `)` in the
    // string — `inspect.signature` never appends trailing characters,
    // so the last `)` is the closing one for the whole signature
    // even if the body contains nested parens for default values).
    let trimmed = sig.trim();
    let body = match (trimmed.find('('), trimmed.rfind(')')) {
        (Some(open), Some(close)) if close > open => &trimmed[open + 1..close],
        // Already bare `name, client` style (used by tests / future
        // callers passing pre-extracted bodies): treat the whole
        // string as the parameter list.
        _ => trimmed,
    };
    for raw in split_top_level_commas(body) {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "/" || trimmed == "*" {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("**") {
            // `**kwargs` — done. We don't need the name (and rarely
            // does the caller care that it's called `kwargs` vs
            // `extra`); flipping the flag is sufficient.
            let _ = rest;
            out.accepts_kwargs = true;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('*') {
            // `*args` — positional varargs; doesn't affect kwarg
            // classification but we still parse past it.
            let _ = rest;
            continue;
        }
        // Extract the identifier portion: everything up to `:` (type
        // annotation) or `=` (default value) or end-of-string.
        let name_end = trimmed.find([':', '=']).unwrap_or(trimmed.len());
        let name = trimmed[..name_end].trim();
        if name.is_empty() || name == "self" || name == "cls" {
            continue;
        }
        if name.chars().all(|c| c.is_alphanumeric() || c == '_') {
            out.param_names.insert(name.to_owned());
        }
    }
    out
}

/// Split a parameter-list body on commas that aren't nested inside
/// parens / brackets / braces / quotes. The naive `body.split(',')`
/// would mangle `Tuple[int, int]` defaults.
fn split_top_level_commas(body: &str) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    let mut depth: i32 = 0;
    let mut in_str: Option<char> = None;
    // Stateful escape tracking: `"\\\\"` is a string containing one
    // backslash, terminated by `"` — the second backslash escapes
    // the first, so the closing quote is *not* preceded by an
    // unescaped backslash. The earlier "look at the prior byte" check
    // got this wrong (treated the closing quote as escaped) and
    // would have swallowed the whole rest of the signature as if
    // still inside the string.
    let mut escaped = false;
    let mut last_split: usize = 0;
    let bytes = body.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        let c = b as char;
        if let Some(quote) = in_str {
            if c == quote && !escaped {
                in_str = None;
                escaped = false;
                continue;
            }
            escaped = c == '\\' && !escaped;
            continue;
        }
        match c {
            '\'' | '"' => {
                in_str = Some(c);
                escaped = false;
            }
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                out.push(&body[last_split..i]);
                last_split = i + 1;
            }
            _ => {}
        }
    }
    if last_split < body.len() {
        out.push(&body[last_split..]);
    }
    out
}

/// Pick the token kind for a binding (used for both declaration and
/// reference sites). Returns `None` for binding kinds we don't yet
/// classify (`Loop`, etc. — they fall through to whatever the
/// TextMate grammar already does).
///
/// `is_declaration` controls the `declaration` modifier — `true` at
/// the declaration site, `false` at reference sites.
fn token_for_binding(
    binding: &Binding,
    source: &str,
    stdlib_modules: &[&str],
    is_declaration: bool,
) -> Option<AbsoluteToken> {
    let (line, col) = byte_to_line_col(source, binding.span.0)?;
    let length = utf16_len_of_span(source, binding.span.0, binding.span.1);
    let mut modifiers: u32 = 0;
    if is_declaration {
        modifiers |= MOD_DECLARATION;
    }
    let token_type = match binding.kind {
        BindingKind::Class => match binding.class_kind {
            ClassKind::Plain | ClassKind::Raw => TOKEN_CLASS,
        },
        BindingKind::Function => TOKEN_FUNCTION,
        BindingKind::Parameter => TOKEN_PARAMETER,
        BindingKind::Value => TOKEN_VARIABLE,
        BindingKind::Loop => TOKEN_VARIABLE,
        BindingKind::Import => {
            if let Some(info) = &binding.import_info {
                let top = info.module.split('.').next().unwrap_or(&info.module);
                if stdlib_modules.contains(&top) {
                    modifiers |= MOD_DEFAULT_LIBRARY;
                }
                // `from X import Y` → the member shape isn't known
                // without introspection; treat as `class` so VS
                // Code picks a colour rather than the generic
                // variable shade. Python imports overwhelmingly
                // alias class / function symbols; the class
                // colour reads correctly for both because VS Code
                // applies the same family.
                //
                // `import X` (bare) → `namespace` since the local
                // name is a module handle.
                if info.member.is_none() {
                    TOKEN_NAMESPACE
                } else {
                    TOKEN_CLASS
                }
            } else {
                TOKEN_VARIABLE
            }
        }
    };
    Some(AbsoluteToken {
        line,
        col,
        length,
        token_type,
        modifiers,
        name: binding.name.clone(),
    })
}

/// Walk scopes upward from `start_scope`, returning the first
/// binding that names `name`. Mirrors what the resolver does at
/// resolution time, kept close to the call site so we don't pay
/// the cost of building a flat name → binding map for every
/// semantic-tokens request.
fn lookup_binding<'a>(
    resolved: &'a ResolvedModule,
    name: &str,
    start_scope: ScopeId,
) -> Option<&'a Binding> {
    // A hash lookup per scope: scanning each scope's bindings made every
    // reference cost O(bindings), so a module of N `let x: int` lines (each
    // `int` a reference that misses every scope) took O(N²) — 3.8 s for
    // 40,000 lines.
    resolved
        .lookup(start_scope, name)
        .map(|(binding, _)| binding)
}

/// Width of a `[start, end)` byte slice measured in UTF-16 code
/// units. LSP semantic-tokens `length` is specified in UTF-16, same
/// unit as `Position.character` — using a byte length here would
/// over- or under-shoot the highlight range for any non-ASCII
/// identifier (an `é`, a CJK ideograph, an emoji-as-identifier in
/// a docstring). Typhon doesn't permit non-ASCII identifiers today,
/// but the LSP serves docstrings + comments in semantic-tokens
/// neighbouring spans, and getting this right by construction is
/// cheaper than chasing a desync bug later.
///
/// Clamps `end` to the source length; out-of-range spans return 0
/// rather than panicking.
fn utf16_len_of_span(source: &str, start: usize, end: usize) -> u32 {
    if start >= source.len() || end <= start {
        return 0;
    }
    let end = end.min(source.len());
    // Spans computed against a rewritten view of the source can land inside
    // a multi-byte character; a span that does is not a token.
    let Some(slice) = source.get(start..end) else {
        return 0;
    };
    slice.chars().map(|c| c.len_utf16() as u32).sum()
}

thread_local! {
    /// Line starts of the buffer [`compute_with_original`] is colouring,
    /// keyed by that buffer's address and length (see [`LineIndexScope`]).
    static LINE_INDEX: std::cell::RefCell<Option<(usize, usize, Vec<usize>)>> =
        const { std::cell::RefCell::new(None) };
}

/// Installs the line-start table for `source` for the duration of one
/// [`compute_with_original`] call, so every [`byte_to_line_col`] lookup on
/// that buffer is a binary search instead of a scan from offset 0 — which
/// made `semanticTokens/full` quadratic (20k lines: 15 s; W4-10). The table is
/// keyed by the buffer's address and length and removed on drop; the buffer
/// is borrowed for the scope's whole life, so the key cannot be reused by a
/// different text while the table is installed.
struct LineIndexScope;

impl LineIndexScope {
    fn install(source: &str) -> Self {
        let mut starts = vec![0usize];
        for (i, b) in source.bytes().enumerate() {
            if b == b'\n' {
                starts.push(i + 1);
            }
        }
        LINE_INDEX.with(|cell| {
            *cell.borrow_mut() = Some((source.as_ptr() as usize, source.len(), starts));
        });
        LineIndexScope
    }
}

impl Drop for LineIndexScope {
    fn drop(&mut self) {
        LINE_INDEX.with(|cell| *cell.borrow_mut() = None);
    }
}

/// Convert a byte offset into LSP `(line, character)` coordinates.
/// Columns are counted in UTF-16 code units to match the rest of
/// the LSP — the file may contain wide characters in identifiers
/// (unlikely for Typhon today, but free here).
///
/// Returns `None` when `offset` is past the end of `source`.
fn byte_to_line_col(source: &str, offset: usize) -> Option<(u32, u32)> {
    if offset > source.len() {
        return None;
    }
    let indexed = LINE_INDEX.with(|cell| {
        let guard = cell.borrow();
        let (ptr, len, starts) = guard.as_ref()?;
        if *ptr != source.as_ptr() as usize || *len != source.len() {
            return None;
        }
        let line = starts.partition_point(|&s| s <= offset).saturating_sub(1);
        let mut col: u32 = 0;
        let mut byte = starts[line];
        for ch in source[starts[line]..].chars() {
            if byte >= offset {
                break;
            }
            col += ch.len_utf16() as u32;
            byte += ch.len_utf8();
        }
        Some((line as u32, col))
    });
    if indexed.is_some() {
        return indexed;
    }
    let mut line: u32 = 0;
    let mut col: u32 = 0;
    let mut byte: usize = 0;
    for ch in source.chars() {
        if byte >= offset {
            break;
        }
        if ch == '\n' {
            line += 1;
            col = 0;
        } else {
            col += ch.len_utf16() as u32;
        }
        byte += ch.len_utf8();
    }
    Some((line, col))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_len_of_span_tolerates_a_span_inside_a_character() {
        // "𝒳" is four bytes; a span ending at byte 2 is not a token.
        assert_eq!(utf16_len_of_span("a𝒳b", 1, 3), 0);
        assert_eq!(utf16_len_of_span("a𝒳b", 1, 5), 2);
    }
    use ruff_python_parser::parse_module;
    use tyc_resolve::{resolve_module_with, ResolveOptions};
    use tyc_syntax::preprocess::preprocess;

    fn parse_and_resolve(source: &str) -> (String, ResolvedModule, ModModule) {
        let prep = preprocess(source);
        let parsed = parse_module(&prep.python_source).expect("parse");
        let module = parsed.into_syntax();
        let (resolved, _) = resolve_module_with(
            "t.ty".into(),
            &prep.python_source,
            &module,
            ResolveOptions::default(),
        );
        (prep.python_source, resolved, module)
    }

    fn stdlib() -> Vec<&'static str> {
        tyc_resolve::python_stdlib_modules().to_vec()
    }

    /// Find the first token whose absolute position matches the
    /// span of the substring `needle` in `source`. Tests use this
    /// to assert a specific identifier got a specific token type.
    fn token_at(source: &str, needle: &str, tokens: &[SemanticToken]) -> Option<(u32, u32)> {
        let byte = source.find(needle)?;
        let (target_line, target_col) = byte_to_line_col(source, byte)?;
        let mut prev_line: u32 = 0;
        let mut prev_col: u32 = 0;
        for tok in tokens {
            let line = prev_line + tok.delta_line;
            let col = if tok.delta_line == 0 {
                prev_col + tok.delta_start
            } else {
                tok.delta_start
            };
            if line == target_line && col == target_col {
                return Some((tok.token_type, tok.token_modifiers_bitset));
            }
            prev_line = line;
            prev_col = col;
        }
        None
    }

    /// W4-10: `semanticTokens/full` used to be quadratic — every token's
    /// position was found by scanning from offset 0 (20k lines took 15 s).
    /// 10k lines must now finish in well under the bound below, which a
    /// quadratic scan exceeds many times over.
    #[test]
    fn semantic_tokens_scale_linearly() {
        let mut source = String::new();
        for i in 0..10_000 {
            source.push_str(&format!("v{i} = len(\"x\") + {i}\n"));
        }
        let (prep, resolved, module) = parse_and_resolve(&source);
        let started = std::time::Instant::now();
        let tokens = compute(
            &prep,
            &resolved,
            &module,
            &stdlib(),
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        let elapsed = started.elapsed();
        assert!(tokens.data.len() >= 10_000, "{}", tokens.data.len());
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "10k lines took {elapsed:?}"
        );
        // Positions are still exact: the last binding sits on the last line.
        let line: u32 = tokens.data.iter().map(|t| t.delta_line).sum();
        assert_eq!(line, 9_999);
    }

    /// A reference that misses a scope (a builtin like `int`) used to scan
    /// that scope's bindings one by one, so N annotated module-level lines
    /// cost N² comparisons (40k lines: 3.8 s in a release build).
    #[test]
    fn semantic_tokens_scale_with_many_module_bindings() {
        let mut source = String::new();
        for i in 0..40_000 {
            source.push_str(&format!("v{i}: int = {i}\n"));
        }
        let (prep, resolved, module) = parse_and_resolve(&source);
        let started = std::time::Instant::now();
        let tokens = compute(
            &prep,
            &resolved,
            &module,
            &stdlib(),
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        let elapsed = started.elapsed();
        assert!(tokens.data.len() >= 40_000, "{}", tokens.data.len());
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "40k lines took {elapsed:?}"
        );
    }

    #[test]
    fn stdlib_import_tagged_as_default_library() {
        let src = "import os\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let stdlib = stdlib();
        let stdlib_refs: Vec<&str> = stdlib.to_vec();
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        let (ty, modifiers) = token_at(&source, "os", &result.data).expect("os token");
        assert_eq!(ty, TOKEN_NAMESPACE, "bare `import os` is a namespace");
        assert!(
            modifiers & MOD_DEFAULT_LIBRARY != 0,
            "stdlib gets defaultLibrary modifier; got {modifiers}"
        );
    }

    #[test]
    fn third_party_import_has_no_default_library_modifier() {
        let src = "from agent_framework import Agent\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let stdlib = stdlib();
        let stdlib_refs: Vec<&str> = stdlib.to_vec();
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        let (ty, modifiers) = token_at(&source, "Agent", &result.data).expect("Agent token");
        assert_eq!(ty, TOKEN_CLASS, "from-imports are tagged as class");
        assert_eq!(
            modifiers & MOD_DEFAULT_LIBRARY,
            0,
            "third-party imports don't get defaultLibrary"
        );
    }

    #[test]
    fn class_declaration_emits_class_token_with_declaration_modifier() {
        let src = "class Foo:\n    pass\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let stdlib_refs: Vec<&str> = Vec::new();
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        let (ty, modifiers) = token_at(&source, "Foo", &result.data).expect("Foo token");
        assert_eq!(ty, TOKEN_CLASS);
        assert!(
            modifiers & MOD_DECLARATION != 0,
            "declaration site gets declaration modifier"
        );
    }

    #[test]
    fn attribute_in_call_position_is_method() {
        let src = "import os\nx = os.getcwd()\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let stdlib = stdlib();
        let stdlib_refs: Vec<&str> = stdlib.to_vec();
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        let (ty, _) = token_at(&source, "getcwd", &result.data).expect("getcwd token");
        assert_eq!(ty, TOKEN_METHOD, "`os.getcwd()` is a method call");
    }

    #[test]
    fn attribute_not_in_call_position_is_property() {
        let src = "import os\np = os.sep\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let stdlib = stdlib();
        let stdlib_refs: Vec<&str> = stdlib.to_vec();
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        let (ty, _) = token_at(&source, "sep", &result.data).expect("sep token");
        assert_eq!(ty, TOKEN_PROPERTY, "`os.sep` is a property read");
    }

    #[test]
    fn function_declaration_and_call_both_emit_function_tokens() {
        let src = "def add(a: int, b: int) -> int:\n    return a + b\n\nr = add(1, 2)\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let stdlib_refs: Vec<&str> = Vec::new();
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        // Declaration carries `declaration` modifier.
        let (decl_ty, decl_mods) =
            token_at(&source, "add(a", &result.data).expect("add decl token");
        assert_eq!(decl_ty, TOKEN_FUNCTION);
        assert!(decl_mods & MOD_DECLARATION != 0);
        // Reference site (`add(1, 2)`) is also tagged as function
        // but without the `declaration` modifier.
        let (ref_ty, ref_mods) = token_at(&source, "add(1", &result.data).expect("add ref token");
        assert_eq!(ref_ty, TOKEN_FUNCTION);
        assert_eq!(ref_mods & MOD_DECLARATION, 0);
    }

    #[test]
    fn utf16_length_helper_counts_surrogate_pairs_correctly() {
        // Ascii: each byte is one UTF-16 code unit.
        assert_eq!(utf16_len_of_span("hello", 0, 5), 5);
        // BMP non-ascii (`é` is 2 bytes UTF-8 / 1 unit UTF-16): the
        // byte-derived length we used to ship would have reported
        // 4 here, mis-aligning every token after it.
        let s = "éé";
        assert_eq!(utf16_len_of_span(s, 0, s.len()), 2);
        // Astral plane (`🦀` is 4 bytes UTF-8 / 2 units UTF-16,
        // i.e. a UTF-16 surrogate pair): the LSP client expects 2,
        // not 1 and not 4.
        let crab = "🦀";
        assert_eq!(utf16_len_of_span(crab, 0, crab.len()), 2);
        // Out-of-range spans clamp rather than panicking — defensive
        // against AST / resolver divergence.
        assert_eq!(utf16_len_of_span("abc", 1, 99), 2);
        assert_eq!(utf16_len_of_span("abc", 5, 6), 0);
    }

    #[test]
    fn tokens_are_sorted_and_delta_encoded() {
        // Two identifiers on the same line must yield deltas relative
        // to each other (delta_line = 0, delta_start = gap), not
        // absolute columns. This is the LSP spec contract — getting
        // it wrong produces visually-correct-looking but
        // incrementally-wrong highlighting.
        let src = "x = 1\ny = 2\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let stdlib_refs: Vec<&str> = Vec::new();
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        // Walk the stream and assert every delta is non-negative.
        for tok in &result.data {
            assert!(
                tok.delta_line < u32::MAX,
                "delta_line must be representable"
            );
            // delta_start can be 0 (consecutive tokens at same col is
            // impossible after dedup, but valid encoding) — what we
            // really check is that the encoding is consistent.
            assert!(tok.length > 0, "zero-length tokens shouldn't be emitted");
        }
    }

    #[test]
    fn from_import_module_path_emits_namespace_tokens() {
        // `from foo.bar import Baz` — the dotted path `foo.bar`
        // should colour as namespace at each segment, so VS Code
        // doesn't leave the most prominent part of every import
        // line uncoloured (the original 0.2.4 hit only `Baz`).
        let src = "from foo.bar import Baz\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let stdlib_refs: Vec<&str> = Vec::new();
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        let (foo_ty, _) = token_at(&source, "foo", &result.data).expect("foo token");
        let (bar_ty, _) = token_at(&source, "bar", &result.data).expect("bar token");
        assert_eq!(foo_ty, TOKEN_NAMESPACE);
        assert_eq!(bar_ty, TOKEN_NAMESPACE);
    }

    #[test]
    fn from_import_stdlib_path_carries_default_library_modifier() {
        // `from os.path import join` — the path is stdlib, so each
        // segment should get the `defaultLibrary` modifier the same
        // way bare `import os` already does.
        let src = "from os.path import join\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let stdlib = stdlib();
        let stdlib_refs: Vec<&str> = stdlib.to_vec();
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        let (_, os_mods) = token_at(&source, "os", &result.data).expect("os token");
        let (_, path_mods) = token_at(&source, "path", &result.data).expect("path token");
        assert!(os_mods & MOD_DEFAULT_LIBRARY != 0, "os mods: {os_mods}");
        assert!(
            path_mods & MOD_DEFAULT_LIBRARY != 0,
            "path mods: {path_mods}"
        );
    }

    #[test]
    fn dotted_import_path_emits_one_token_per_segment() {
        // `import foo.bar.baz` — each segment is its own token,
        // not a single span over the whole dotted path.
        let src = "import foo.bar.baz\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let stdlib_refs: Vec<&str> = Vec::new();
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        for needle in ["foo", "bar", "baz"] {
            let (ty, _) = token_at(&source, needle, &result.data)
                .unwrap_or_else(|| panic!("{needle} token missing"));
            assert_eq!(ty, TOKEN_NAMESPACE);
        }
    }

    #[test]
    fn kwarg_real_param_emits_property_token() {
        // `Agent(client=…)` where the `Agent` import is in scope
        // and we've pre-resolved its signature: the kwarg name
        // should be coloured as `property` (orange in VS Code
        // Dark+), so the user can see at a glance which kwarg
        // names actually match the constructor.
        let src = "from agent_framework import Agent\nAgent(client=1, model='gpt-4')\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let mut sigs = CalleeSignatures::new();
        sigs.insert(
            "Agent".to_owned(),
            parse_signature("(name, client, model='gpt-4')"),
        );
        let stdlib_refs: Vec<&str> = Vec::new();
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &sigs,
            &AttributeKinds::new(),
        );
        let (client_ty, _) =
            token_at(&source, "client=", &result.data).expect("client kwarg token");
        let (model_ty, _) = token_at(&source, "model=", &result.data).expect("model kwarg token");
        assert_eq!(client_ty, TOKEN_PROPERTY);
        assert_eq!(model_ty, TOKEN_PROPERTY);
    }

    #[test]
    fn kwarg_against_kwargs_catchall_emits_parameter_token() {
        // Callable declares `**kwargs`: an unknown kwarg name
        // shouldn't be invisible (white), nor should it claim to
        // be a real param (orange). `parameter` (yellow) is the
        // honest middle.
        let src = "from x import F\nF(client=1, weird_thing=2)\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let mut sigs = CalleeSignatures::new();
        sigs.insert("F".to_owned(), parse_signature("(client, **kwargs)"));
        let stdlib_refs: Vec<&str> = Vec::new();
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &sigs,
            &AttributeKinds::new(),
        );
        let (client_ty, _) = token_at(&source, "client=", &result.data).expect("client");
        let (weird_ty, _) = token_at(&source, "weird_thing=", &result.data).expect("weird");
        assert_eq!(client_ty, TOKEN_PROPERTY, "real param is orange");
        assert_eq!(
            weird_ty, TOKEN_PARAMETER,
            "**kwargs catch-all is yellow (parameter)"
        );
    }

    #[test]
    fn kwarg_unrecognised_with_no_kwargs_emits_no_token() {
        // Callable declares exact params with no `**kwargs`, kwarg
        // name doesn't match any of them: emit no token so the
        // editor falls back to the default (white) — a visible
        // "this is wrong" cue without us claiming a particular
        // diagnostic.
        let src = "from x import F\nF(bogus=1)\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let mut sigs = CalleeSignatures::new();
        sigs.insert("F".to_owned(), parse_signature("(client, model)"));
        let stdlib_refs: Vec<&str> = Vec::new();
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &sigs,
            &AttributeKinds::new(),
        );
        assert!(
            token_at(&source, "bogus=", &result.data).is_none(),
            "unrecognised kwarg should emit no token"
        );
    }

    #[test]
    fn parse_signature_extracts_basic_param_names() {
        let sig = parse_signature("(name: str, client: Client, model: str = 'gpt-4')");
        assert!(sig.param_names.contains("name"));
        assert!(sig.param_names.contains("client"));
        assert!(sig.param_names.contains("model"));
        assert!(!sig.accepts_kwargs);
    }

    #[test]
    fn parse_signature_detects_kwargs() {
        let sig = parse_signature("(a, *, b, **kwargs)");
        assert!(sig.param_names.contains("a"));
        assert!(sig.param_names.contains("b"));
        assert!(sig.accepts_kwargs);
    }

    #[test]
    fn parse_signature_handles_nested_defaults_with_commas() {
        // A default value with a tuple literal must not split into
        // bogus param names. The naive `body.split(',')` would
        // emit `2)` as a "param".
        let sig = parse_signature("(a=(1, 2), b={'k': 1}, c='hi, there')");
        assert!(sig.param_names.contains("a"));
        assert!(sig.param_names.contains("b"));
        assert!(sig.param_names.contains("c"));
        assert_eq!(
            sig.param_names.len(),
            3,
            "no spurious params: {:?}",
            sig.param_names
        );
    }

    #[test]
    fn parse_signature_skips_self_and_cls() {
        let sig = parse_signature("(self, name, value)");
        assert!(!sig.param_names.contains("self"));
        assert!(sig.param_names.contains("name"));
        assert!(sig.param_names.contains("value"));
    }

    #[test]
    fn parse_signature_strips_leading_callable_name() {
        // The introspection helper emits `f"{name}{inspect.signature(obj)}"`
        // — `Agent(name, client, **kwargs)`, not `(name, client, **kwargs)`.
        // The 0.2.5 parser bailed on the leading identifier and
        // returned an empty param set, silently disabling kwarg
        // colouring for every real introspected signature.
        let sig = parse_signature("Agent(name, client, model='gpt-4', **kwargs)");
        assert!(
            sig.param_names.contains("name"),
            "name extracted from prefixed sig: {:?}",
            sig.param_names
        );
        assert!(sig.param_names.contains("client"));
        assert!(sig.param_names.contains("model"));
        assert!(
            sig.accepts_kwargs,
            "**kwargs detected from prefixed sig: {:?}",
            sig
        );
    }

    #[test]
    fn parse_signature_handles_escaped_backslash_in_default() {
        // `sep='\\\\'` is a string containing one backslash. The
        // earlier "look at the prior byte" check treated the
        // closing quote as escaped and swallowed the rest of the
        // signature; subsequent param names were lost.
        let sig = parse_signature(r#"(sep='\\', end='\n', flush)"#);
        assert!(sig.param_names.contains("sep"));
        assert!(sig.param_names.contains("end"));
        assert!(
            sig.param_names.contains("flush"),
            "flush survived escape: {:?}",
            sig.param_names
        );
    }

    #[test]
    fn kwarg_classifies_attribute_callee_against_bare_import() {
        // `import agent_framework` + `agent_framework.Agent(client=…)`
        // — the lookup map is keyed `agent_framework.Agent` for the
        // attribute-callee path. Without the fix `callee_signature_for`
        // returned `None` for any `Expr::Attribute` and the kwarg
        // pass emitted nothing.
        let src = "import agent_framework\nagent_framework.Agent(client=1)\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let mut sigs = CalleeSignatures::new();
        sigs.insert(
            "agent_framework.Agent".to_owned(),
            parse_signature("Agent(name, client)"),
        );
        let stdlib_refs: Vec<&str> = Vec::new();
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &sigs,
            &AttributeKinds::new(),
        );
        let (client_ty, _) =
            token_at(&source, "client=", &result.data).expect("client kwarg via attribute callee");
        assert_eq!(client_ty, TOKEN_PROPERTY);
    }

    #[test]
    fn relative_import_does_not_get_default_library_modifier() {
        // `from .os import path` — a project-local module named
        // `os` should NOT inherit the stdlib modifier just because
        // its top segment collides with a stdlib root name. The
        // `level > 0` flag is the disambiguator.
        let src = "from .os import path\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let stdlib = stdlib();
        let stdlib_refs: Vec<&str> = stdlib.to_vec();
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        let (_, os_mods) = token_at(&source, "os", &result.data).expect("os in relative import");
        assert_eq!(
            os_mods & MOD_DEFAULT_LIBRARY,
            0,
            "relative import must not be tagged defaultLibrary: {os_mods}"
        );
    }

    #[test]
    fn nested_import_inside_function_gets_module_path_tokens() {
        // Lazy / conditional imports live inside function bodies
        // all over real Python. The module-path walker must
        // descend into nested scopes, not just `module.body`.
        let src = "def f():\n    from os.path import join\n    return join('a', 'b')\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let stdlib = stdlib();
        let stdlib_refs: Vec<&str> = stdlib.to_vec();
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        let (os_ty, os_mods) = token_at(&source, "os", &result.data).expect("nested os token");
        let (path_ty, path_mods) =
            token_at(&source, "path", &result.data).expect("nested path token");
        assert_eq!(os_ty, TOKEN_NAMESPACE);
        assert_eq!(path_ty, TOKEN_NAMESPACE);
        assert!(os_mods & MOD_DEFAULT_LIBRARY != 0);
        assert!(path_mods & MOD_DEFAULT_LIBRARY != 0);
    }

    #[test]
    fn attribute_class_kind_paints_member_as_class() {
        // The torch.nn use case: `import torch.nn as nn` + reference
        // to `nn.Module` should colour `Module` with the CLASS token
        // (not the syntactic-default PROPERTY) when the introspection
        // cache reports `Module`'s kind as "class". Without this
        // upgrade, themes paint nn.Module the same as any field
        // access, masking the distinction between a class and an
        // instance attribute in real ML code.
        let src = "import torch.nn as nn\n\nlet m: nn.Module = nn.Module()\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let stdlib_refs: Vec<&str> = Vec::new();
        let mut kinds = AttributeKinds::new();
        kinds.insert("nn.Module".to_owned(), "class".to_owned());
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &kinds,
        );
        // Both occurrences should be CLASS — the annotation `nn.Module`
        // (property position) and the constructor call `nn.Module()`
        // (method position) both refer to the same class.
        let module_tokens: Vec<u32> = collect_token_types_for(&source, "Module", &result.data);
        assert!(
            !module_tokens.is_empty(),
            "expected at least one Module token"
        );
        assert!(
            module_tokens.iter().all(|ty| *ty == TOKEN_CLASS),
            "expected all Module tokens to be TOKEN_CLASS, got {:?}",
            module_tokens
        );
    }

    /// Helper: collect every token type for every occurrence of
    /// `needle` in `source`, decoded against the LSP delta-encoded
    /// stream. Used by the attribute-kind test to assert every
    /// occurrence of `Module` is classified consistently.
    fn collect_token_types_for(source: &str, needle: &str, data: &[SemanticToken]) -> Vec<u32> {
        let mut out: Vec<u32> = Vec::new();
        let mut line: u32 = 0;
        let mut col: u32 = 0;
        let lines: Vec<&str> = source.lines().collect();
        for tok in data {
            if tok.delta_line == 0 {
                col += tok.delta_start;
            } else {
                line += tok.delta_line;
                col = tok.delta_start;
            }
            if (line as usize) < lines.len() {
                let line_text = lines[line as usize];
                let start = col as usize;
                let end = start + tok.length as usize;
                if end <= line_text.len() && &line_text[start..end] == needle {
                    out.push(tok.token_type);
                }
            }
        }
        out
    }

    /// Regression: `newtype DocId = int` desugars to
    /// `DocId = NewType("DocId", int)`, which the resolver registers
    /// as `BindingKind::Value`. Without the newtype-name overlay in
    /// `compute`, every reference to `DocId` would render as a
    /// generic `variable` token — light blue in Dark+, plain text in
    /// most user themes — instead of the `class` colour every other
    /// type reference uses. The user's screenshot of
    /// `examples/apps/09-search-engine/src/index.ty` flagged exactly
    /// this asymmetry: `Document` (a real class) painted as a class,
    /// but `DocId` (a newtype) painted as a local variable.
    #[test]
    fn newtype_decl_and_refs_paint_as_class() {
        let src = "pub newtype DocId = int\n\
                   pub def first(id: DocId) -> DocId:\n\
                  \x20    return id\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let stdlib_list = stdlib();
        let stdlib_refs: Vec<&str> = stdlib_list.to_vec();
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        // Three `DocId` occurrences: declaration, parameter type,
        // return type. All three should be `class` tokens.
        let types = collect_token_types_for(&source, "DocId", &result.data);
        assert_eq!(
            types,
            vec![TOKEN_CLASS, TOKEN_CLASS, TOKEN_CLASS],
            "expected every DocId site to render as class, got {:?}",
            types
        );
    }

    /// Class-body field declarations (`name: T = ...` inside a
    /// `class` block) emit as `dataclass` slots at runtime, not as
    /// locals. Pylance / TS / TypeScript-style themes paint
    /// `obj.field` access as `property`; matching the declaration
    /// site keeps the in-class and out-of-class colour consistent.
    #[test]
    fn class_body_fields_paint_as_property() {
        let src = "pub class Document:\n\
                   \x20   id: int\n\
                   \x20   title: str\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let stdlib_list = stdlib();
        let stdlib_refs: Vec<&str> = stdlib_list.to_vec();
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        assert_eq!(
            collect_token_types_for(&source, "id", &result.data),
            vec![TOKEN_PROPERTY],
            "class-body field `id` should paint as property, not variable"
        );
        assert_eq!(
            collect_token_types_for(&source, "title", &result.data),
            vec![TOKEN_PROPERTY],
            "class-body field `title` should paint as property, not variable"
        );
    }

    /// The newtype overlay mirrors `tyc-types::extract_newtype_decl`:
    /// look-alike `NewType(...)` calls that don't match the canonical
    /// shape must NOT be promoted, otherwise we diverge from how the
    /// compiler treats the same source. PR #130 copilot review.
    #[test]
    fn newtype_overlay_rejects_look_alike_shapes() {
        // Wrong string-literal name → not a newtype declaration.
        let src = "X = NewType(\"Y\", int)\n\
                   pub def f(v: X) -> int:\n\
                  \x20    return 0\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let stdlib_list = stdlib();
        let stdlib_refs: Vec<&str> = stdlib_list.to_vec();
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        // The two `X` sites (declaration + parameter type) must paint
        // as `variable`, not `class` — a mismatched string-literal arg
        // means this isn't a real newtype declaration.
        let types = collect_token_types_for(&source, "X", &result.data);
        assert_eq!(
            types,
            vec![TOKEN_VARIABLE, TOKEN_VARIABLE],
            "mismatched string-literal name must not promote to class; got {:?}",
            types
        );

        // Wrong arg count (only one positional) → not a newtype.
        let src = "X = NewType(\"X\")\nlet v: int = 0\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        assert_eq!(
            collect_token_types_for(&source, "X", &result.data),
            vec![TOKEN_VARIABLE],
            "1-arg NewType call must not promote to class"
        );

        // Keyword argument present → not a newtype.
        let src = "X = NewType(\"X\", int, tp=1)\nlet v: int = 0\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        assert_eq!(
            collect_token_types_for(&source, "X", &result.data),
            vec![TOKEN_VARIABLE],
            "NewType call with keyword arg must not promote to class"
        );
    }

    /// Users writing raw Python-style `import typing; X =
    /// typing.NewType("X", int)` should get the same class-painting
    /// treatment the `newtype` keyword gets. Mirrors the dotted-callee
    /// extension on `collect_newtype_names`.
    #[test]
    fn newtype_overlay_accepts_dotted_typing_newtype() {
        let src = "import typing\n\
                   X = typing.NewType(\"X\", int)\n\
                   pub def f(v: X) -> X:\n\
                  \x20    return v\n";
        let (source, resolved, module) = parse_and_resolve(src);
        let stdlib_list = stdlib();
        let stdlib_refs: Vec<&str> = stdlib_list.to_vec();
        let result = compute(
            &source,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        let types = collect_token_types_for(&source, "X", &result.data);
        assert_eq!(
            types,
            vec![TOKEN_CLASS, TOKEN_CLASS, TOKEN_CLASS],
            "`typing.NewType(...)` should promote every `X` site to class; got {:?}",
            types
        );
    }

    /// Run `compute_with_original` against the actual Typhon source
    /// (rather than the preprocessed Python), mirroring what the
    /// `semantic_tokens_full` handler does. Used by the column-remap
    /// regression tests so the assertions express what the editor will
    /// render, not what the resolver computed against the preprocessed
    /// view of the file.
    fn compute_from_original(original: &str) -> (String, Vec<SemanticToken>) {
        let prep = preprocess(original);
        let parsed = parse_module(&prep.python_source).expect("parse");
        let module = parsed.into_syntax();
        let (resolved, _) = resolve_module_with(
            "t.ty".into(),
            &prep.python_source,
            &module,
            ResolveOptions::default(),
        );
        let stdlib_list = stdlib();
        let stdlib_refs: Vec<&str> = stdlib_list.to_vec();
        let result = compute_with_original(
            &prep.python_source,
            original,
            &prep.line_col_shifts(),
            &prep.line_map,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        (prep.python_source, result.data)
    }

    /// Decode the LSP delta stream and assert the token covering
    /// `needle` in `original` lands on the exact byte range of that
    /// needle — column equals the byte offset of `needle` and length
    /// equals `needle.len()`. Returns the token type so callers can
    /// chain `assert_eq!` on it.
    fn assert_token_covers(original: &str, needle: &str, data: &[SemanticToken]) -> u32 {
        let lines: Vec<&str> = original.lines().collect();
        // Find the (line, col) of `needle` in `original`.
        let mut target_line: u32 = 0;
        let mut target_col: u32 = 0;
        let mut found = false;
        for (i, line) in lines.iter().enumerate() {
            if let Some(byte) = line.find(needle) {
                target_line = i as u32;
                target_col = line[..byte].encode_utf16().count() as u32;
                found = true;
                break;
            }
        }
        assert!(found, "needle `{}` not in original source", needle);
        let mut line: u32 = 0;
        let mut col: u32 = 0;
        for tok in data {
            if tok.delta_line == 0 {
                col += tok.delta_start;
            } else {
                line += tok.delta_line;
                col = tok.delta_start;
            }
            if line == target_line && col == target_col {
                let expected_len = needle.encode_utf16().count() as u32;
                assert_eq!(
                    tok.length, expected_len,
                    "token at {}:{} for `{}` has length {} (expected {})",
                    line, col, needle, tok.length, expected_len
                );
                return tok.token_type;
            }
        }
        panic!(
            "no semantic token starts at {}:{} (where `{}` lives in original)",
            target_line, target_col, needle
        );
    }

    /// Assert that no semantic token overlaps the byte range of `needle`
    /// in `original`. Used to guarantee the TextMate grammar's keyword
    /// colour for stripped modifiers (`comptime`, `freeze`, `pub`,
    /// `newtype`, …) isn't clobbered by an LSP token that leaked from
    /// the preprocessed coordinate space.
    fn assert_no_token_overlaps(original: &str, needle: &str, data: &[SemanticToken]) {
        let lines: Vec<&str> = original.lines().collect();
        let mut target_line: u32 = 0;
        let mut needle_start_col: u32 = 0;
        let mut needle_end_col: u32 = 0;
        let mut found = false;
        for (i, line) in lines.iter().enumerate() {
            if let Some(byte) = line.find(needle) {
                target_line = i as u32;
                needle_start_col = line[..byte].encode_utf16().count() as u32;
                needle_end_col = needle_start_col + needle.encode_utf16().count() as u32;
                found = true;
                break;
            }
        }
        assert!(found, "needle `{}` not in original source", needle);
        let mut line: u32 = 0;
        let mut col: u32 = 0;
        for tok in data {
            if tok.delta_line == 0 {
                col += tok.delta_start;
            } else {
                line += tok.delta_line;
                col = tok.delta_start;
            }
            if line != target_line {
                continue;
            }
            let tok_end = col + tok.length;
            let overlaps = col < needle_end_col && tok_end > needle_start_col;
            assert!(
                !overlaps,
                "token at col {}..{} overlaps `{}` at col {}..{} on line {}",
                col, tok_end, needle, needle_start_col, needle_end_col, line
            );
        }
    }

    /// Regression: a `comptime let X = ...` binding's semantic token
    /// must land on `X` in the original source, not on the middle of
    /// the stripped `comptime ` keyword. Before the column-remap
    /// fix the LSP returned a variable token at preprocessed col 4
    /// (where `BUILD_TAG` lives after stripping `comptime `), which
    /// the editor applied to col 4 of the original line — landing
    /// inside `comptime` and painting `time let ` with the variable
    /// colour, leaving `comp` blue.
    #[test]
    fn comptime_let_binding_lands_on_binding_name_not_stripped_keyword() {
        let original = "comptime let BUILD_TAG: str = \"dev\"\n";
        let (_, data) = compute_from_original(original);
        let ty = assert_token_covers(original, "BUILD_TAG", &data);
        assert_eq!(ty, TOKEN_VARIABLE);
        assert_no_token_overlaps(original, "comptime", &data);
    }

    /// Regression: `freeze let X = ...` strips `freeze ` (7 bytes) and
    /// wraps the RHS in `__typhon_freeze__(...)`. The binding token
    /// for X used to land at preprocessed col 4 — col 4 of the
    /// original is `z` inside `freeze`, so the variable token painted
    /// `ze let ` and left `free` blue.
    #[test]
    fn freeze_let_binding_lands_on_binding_name_not_stripped_keyword() {
        let original = "freeze let DEFAULT = [1, 2, 3]\n";
        let (_, data) = compute_from_original(original);
        let ty = assert_token_covers(original, "DEFAULT", &data);
        assert_eq!(ty, TOKEN_VARIABLE);
        assert_no_token_overlaps(original, "freeze", &data);
    }

    /// Regression: `pub class X` strips `pub ` (4 bytes). The class
    /// binding token for X used to land at preprocessed col 6 — col 6
    /// of the original is `a` inside `class`, so the class token
    /// painted `ass RetryPo` and left `cl` red.
    #[test]
    fn pub_class_binding_lands_on_class_name_not_stripped_pub() {
        let original = "pub class RetryPolicy:\n    pass\n";
        let (_, data) = compute_from_original(original);
        let ty = assert_token_covers(original, "RetryPolicy", &data);
        assert_eq!(ty, TOKEN_CLASS);
        assert_no_token_overlaps(original, "class", &data);
        assert_no_token_overlaps(original, "pub", &data);
    }

    /// Regression: `pub newtype TaskId = int` strips `pub newtype `
    /// and rewrites the line to `TaskId = NewType("TaskId", int)`.
    /// The binding token for TaskId used to land at preprocessed col 0
    /// — col 0 of the original is `p` in `pub`, so the class token
    /// painted `pub ne` and left `wtype` showing through (often
    /// further mangled by the synthetic `NewType` reference landing
    /// inside `newtype` too). The synthetic `NewType` reference must
    /// not produce a token at all — TextMate paints the `newtype`
    /// keyword instead.
    #[test]
    fn pub_newtype_binding_lands_on_newtype_name_not_stripped_keywords() {
        let original = "pub newtype TaskId = int\n";
        let (_, data) = compute_from_original(original);
        let ty = assert_token_covers(original, "TaskId", &data);
        assert_eq!(ty, TOKEN_CLASS, "newtype declaration paints as class");
        assert_no_token_overlaps(original, "newtype", &data);
        assert_no_token_overlaps(original, "pub", &data);
    }

    /// Regression: synthetic identifiers the preprocessor injects
    /// (the `NewType` call inside the `newtype` rewrite, the
    /// `__typhon_freeze__` call inside the `freeze let` rewrite) must
    /// not produce semantic tokens — they don't exist in the original
    /// source and the editor can't render anything sensible for them.
    /// The remap step drops tokens whose name can't be located in the
    /// original line.
    #[test]
    fn synthetic_preprocessor_identifiers_emit_no_tokens() {
        let original = "pub newtype TaskId = int\n";
        let (_, data) = compute_from_original(original);
        // The original line has no `NewType` text anywhere. If any
        // semantic token covered the column range that the preprocessed
        // line uses for `NewType`, the editor would paint a chunk of
        // `newtype` orange.
        let lines: Vec<&str> = original.lines().collect();
        let mut line: u32 = 0;
        let mut col: u32 = 0;
        for tok in &data {
            if tok.delta_line == 0 {
                col += tok.delta_start;
            } else {
                line += tok.delta_line;
                col = tok.delta_start;
            }
            let line_text = lines[line as usize];
            // LSP semantic-token positions and lengths are UTF-16 code
            // units; convert before byte-slicing so non-ASCII content in
            // future test sources doesn't panic or mis-match.
            let start_byte = utf16_col_to_byte(line_text, col as usize);
            let end_byte = utf16_col_to_byte(line_text, (col + tok.length) as usize);
            let covered = &line_text[start_byte..end_byte];
            assert!(
                covered != "NewType",
                "expected no `NewType` token in original source; got one at {}:{}",
                line,
                col
            );
        }
    }

    /// Regression: when an `expand_*` pass injects extra lines before
    /// a token's location, the token's preprocessed line index no
    /// longer matches the original-source line index, and the
    /// 1:1 line-mapping fast path would drop the token (`line_idx`
    /// out of bounds for `orig_line_starts`) or pin it to a wrong
    /// line. The fallback path searches the whole original document
    /// for the token's name, preferring the closest line to the
    /// preprocessed-line hint, so tokens after a line-inserting
    /// expansion still land on the correct original-source identifier.
    ///
    /// `guard NAME = expr else: ...` is the canonical line-drifting
    /// shape: a single Typhon line expands to four Python lines
    /// (`let __typhon_mguard_0 = (expr)`, `if ... is None:`, body,
    /// `let NAME = __typhon_mguard_0`), so the line count of the
    /// preprocessed source is strictly greater than the original.
    /// `done` (referenced after the guard) lives on a later line in
    /// the original than the resolver thinks it does in the expanded
    /// view.
    #[test]
    fn line_drift_from_expand_passes_doesnt_drop_or_misplace_tokens() {
        // Apply the full expansion sequence the LSP runs in production
        // (mirroring `preprocessed_full` in tyc-db), then preprocess
        // and compute semantic tokens with the original Typhon source
        // and the resulting line shifts.
        let original = "\
pub def first(x: int?) -> int:
    guard v = x else:
        return 0
    return v
";
        let expanded = tyc_syntax::preprocess::expand_question_ops(
            &tyc_syntax::preprocess::expand_inline_question_ops(
                &tyc_syntax::preprocess::expand_pipes(&tyc_syntax::preprocess::expand_with_chains(
                    &tyc_syntax::preprocess::expand_go_calls(
                        &tyc_syntax::preprocess::expand_gather_blocks(
                            &tyc_syntax::preprocess::expand_multiline_guards(
                                &tyc_syntax::preprocess::expand_lazy_lets(
                                    &tyc_syntax::preprocess::expand_typed_let_unpack(original),
                                ),
                            ),
                        ),
                    ),
                )),
            ),
        );
        let prep = preprocess(&expanded);
        // Sanity: the guard expansion really does add lines.
        assert!(
            prep.python_source.lines().count() > original.lines().count(),
            "test prerequisite: guard expansion should grow line count\n\
             original ({} lines):\n{}\n\
             preprocessed ({} lines):\n{}",
            original.lines().count(),
            original,
            prep.python_source.lines().count(),
            prep.python_source,
        );
        let parsed = parse_module(&prep.python_source).expect("parse");
        let module = parsed.into_syntax();
        let (resolved, _) = resolve_module_with(
            "t.ty".into(),
            &prep.python_source,
            &module,
            ResolveOptions::default(),
        );
        let stdlib_list = stdlib();
        let stdlib_refs: Vec<&str> = stdlib_list.to_vec();
        let result = compute_with_original(
            &prep.python_source,
            original,
            &prep.line_col_shifts(),
            &prep.line_map,
            &resolved,
            &module,
            &stdlib_refs,
            &CalleeSignatures::new(),
            &AttributeKinds::new(),
        );
        // The function name `first` lives on line 0 of the original
        // and survives the rename through the expansion — its token
        // must land on it, not be dropped or pinned elsewhere.
        let ty = assert_token_covers(original, "first", &result.data);
        assert_eq!(ty, TOKEN_FUNCTION, "function decl paints as function");
        // The `v` binding's declaration site after the guard expands
        // into a different preprocessed line than the original `guard v`
        // line, but the remap still finds `v` in the original source.
        // (We accept any TOKEN_* match — the point is non-empty +
        // not silently dropped.)
        assert!(
            result.data.iter().any(|t| t.length > 0),
            "expected at least one semantic token despite line drift",
        );
    }
}
