# Typhon for Visual Studio Code

Language support for [Typhon](https://github.com/codehalwell/typhon) — a statically-typed, stricter superset of Python that compiles to clean CPython 3.13+.

## Features

- **Syntax highlighting** for `.ty` and `.dty` files, including Typhon-specific keywords:
  - Bindings: `let`, `mut`
  - Modifiers: `pub`, `comptime`, `lazy`, `unsafe`, `pure`, `memo`, `freeze`, `frozen`, `plain`
  - Constructs: `impl`, `interface`, `model`, `extend`, `gather`, `go`, `guard`, `newtype`, `rescue`, `with`-chains
  - Visibility: `pub` on `let` / `def` / `class` / `model` / `class!`, plus `pub *` wildcard re-export in `__init__.ty`
  - Sugar: `T?` nullable, `?` try operator, `|>` pipe, `as!` checked cast, `rescue` exception boundary
  - Result types: `Result`, `Ok`, `Err`
- **Language server integration** via `tyc lsp`:
  - Diagnostics on open and change
  - Hover (binding kind + mutability; fields and methods of project classes)
  - Go-to-definition (in-file, cross-file, and `obj.method` on project classes)
  - Completion (Typhon keywords + visible bindings; module members after `import`; fields and methods after `obj.` when `obj` is an instance of a project class)
  - Semantic highlighting and the "Remove unused import" quick fix
- **Editor configuration**: 4-space indent, `#` comments, bracket matching, indentation rules for `def`, `class`, `match`, `impl`, `gather`, etc.

## Install

This extension is not yet on the VS Code Marketplace. Install it from a
packaged `.vsix`:

```bash
cd editors/vscode
npm install
npm run package                 # produces typhon-<version>.vsix
code --install-extension typhon-*.vsix
```

Then make sure the `tyc` binary is on your `PATH` (see Requirements below) so
the language-server features activate; without it the extension still provides
grammar-only syntax highlighting.

## Requirements

The extension assumes the `tyc` binary is on your `PATH`. To build it:

```bash
cd tyc
cargo build --release
# then add tyc/target/release to PATH, or set `typhon.server.path`
```

If `tyc` is not found the extension falls back to grammar-only highlighting.

## Settings

| Setting | Default | Description |
|---|---|---|
| `typhon.server.path` | `tyc` | Path to the `tyc` binary: a bare name looked up on PATH, or an absolute path (relative paths are rejected). |
| `typhon.server.arguments` | `["lsp"]` | Arguments passed to `tyc`, e.g. `["lsp", "--log-level", "debug"]` (`error`, `warn`, `info`, `debug`). |
| `typhon.server.enable` | `true` | Disable to use grammar-only highlighting. |
| `typhon.trace.server` | `off` | LSP trace level for debugging. |

## Commands

- **Typhon: Restart Language Server** — reload after rebuilding `tyc`.

## Development

```bash
cd editors/vscode
npm install
npm run compile
# Press F5 in VS Code to launch an Extension Development Host
```

To package a `.vsix` (uses the same pinned `@vscode/vsce` as CI):

```bash
npm run package
```

## License

MIT — see the [repository root](https://github.com/codehalwell/typhon).
