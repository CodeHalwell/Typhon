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
  - Diagnostics on save and change
  - Hover (binding kind + mutability)
  - Go-to-definition
  - Completion (Typhon keywords + visible bindings)
- **Editor configuration**: 4-space indent, `#` comments, bracket matching, indentation rules for `def`, `class`, `match`, `impl`, `gather`, etc.

## Install

This extension is not yet on the VS Code Marketplace. Install it from a
packaged `.vsix`. Use VS Code 1.138 or later and Node.js 22 or later for packaging. The package script fetches the same pinned `vsce` as CI.

```bash
cd editors/vscode
npm ci
npm run package        # produces typhon-<version>.vsix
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
| `typhon.server.arguments` | `["lsp"]` | Arguments passed to `tyc`. |
| `typhon.server.enable` | `true` | Disable to use grammar-only highlighting. |
| `typhon.trace.server` | `off` | LSP trace level for debugging. |

## Commands

- **Typhon: Restart Language Server** — reload after rebuilding `tyc`.

## Development

```bash
cd editors/vscode
npm ci
npm run compile
# Press F5 in VS Code to launch an Extension Development Host
```

The Linux integration test uses a temporary VS Code profile and project. It
checks diagnostics, completion and go-to-definition against an unsaved file,
then repeats those checks after restarting the language server. Set
`VSCODE_EXECUTABLE` to the desktop application binary and `TYC` to a built
compiler. On a headless machine use Xvfb.

```bash
VSCODE_EXECUTABLE=/usr/share/code/code TYC=../../tyc/target/release/tyc \
  xvfb-run -a npm run test:host
```

To package a `.vsix`:

```bash
npm run package
```

## License

MIT — see the [repository root](https://github.com/codehalwell/typhon).
