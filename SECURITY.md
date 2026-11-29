# Security Policy

Typhon is pre-1.0 (currently the `v1.0.0-beta.x` series). We take security reports
seriously and will respond as quickly as we can.

## Reporting a vulnerability

Please **do not** open a public issue for a security vulnerability.

Instead, use GitHub's private vulnerability reporting:
**[Report a vulnerability](https://github.com/CodeHalwell/Typhon/security/advisories/new)**
(Security → Advisories → Report a vulnerability on the repository).

Include, where you can: the affected component (compiler crate, VM, LSP,
installer, generated runtime), a minimal reproduction, and the impact you
observed. We aim to acknowledge reports within a few days.

## Trust model — please read

Typhon is a compiler and language runtime, so several ordinary commands
**execute code from the project you run them on**. Treat a cloned Typhon
project the same way you would treat any other untrusted source tree —
i.e. as code you are about to run:

- **`tyc build` runs `uv sync` by default**, installing the dependencies
  declared in `typhon.toml`. Installing a package can execute arbitrary code
  (build backends, `setup.py`, wheel hooks). Use `--no-sync` / `TYC_NO_SYNC=1`
  to skip it.
- **`tyc check`, `tyc build`, and the LSP introspect installed dependencies**
  by importing them in a subprocess to recover their type signatures.
  Importing a package runs its top-level module code. Introspection prefers a
  project-local `.venv` interpreter if one is present.
- **`tyc run` and the emitted Python execute your program** with full process
  privileges, exactly like running `python` yourself.
- **`comptime` evaluates expressions at build time** and can read environment
  variables via `env(...)`, inlining the resolved values into the build
  artifact. A variable whose name marks it as a credential (`GITHUB_TOKEN`,
  `AWS_SECRET_ACCESS_KEY`, …) is refused unless the project's `typhon.toml`
  lists it under `[env] allow` / `[env] required`, so a cloned project cannot
  inline your credentials without saying so in a file you can read. That
  check is a name heuristic, not a guarantee: any other variable (`HOME`,
  `USER`, an oddly named secret) is still readable — unless the project sets
  `[env] strict = true`, which limits build-time reads to exactly the
  variables it lists. Do not place secrets in
  `comptime let`; read them at runtime via `os.environ[...]`.

None of this is unusual for a language toolchain (it mirrors `pip install` and
running the code), but it is worth stating plainly: **opening or building an
untrusted Typhon project can run that project's code.**

To inspect an untrusted project without executing any of its dependencies:

- **`TYC_NO_INTROSPECT=1`** disables venv dependency introspection entirely, in
  both the CLI and the language server. Third-party calls fall back to being
  type-checked leniently, but no project package is imported.
  (Before v1.0.0-alpha.7 the language server had its own introspection path
  that did not read this variable, so the kill-switch only covered the CLI. The
  editor now shares the CLI's interpreter discovery, so the guarantee holds on
  both surfaces.)
- **`--no-sync` / `TYC_NO_SYNC=1`** on `tyc build` skips `uv sync`, so no
  dependency is installed. If the build changes the dependency list and a
  `uv.lock` is present, it is refreshed with `uv lock --no-build`: uv resolves
  from wheels and static metadata only and never runs a package's build
  backend, so a path, git or sdist dependency named in the project's
  `pyproject.toml` is not executed (the lockfile is left stale and a warning
  says so instead). `uv` does contact the package index for that step; remove
  `uv.lock`, or take `uv` off `PATH`, to stay offline.

Set both when working with code you don't trust, and avoid attaching the
language server until you do.

Three more things are worth knowing about what gets executed:

- **A `.venv` committed to a repository is not used for introspection.**
  The allow-list below limits which *modules* are imported, but the
  interpreter that imports them is the project's own `.venv/bin/python` when
  one exists — and in a committed environment that file is whatever the
  repository's author put there. Since v1.0.0-beta.9 `tyc check`, `tyc build`
  and the language server skip an environment that git tracks any file in
  (they read the repository's index file directly; they do not run `git`,
  whose configuration an untrusted repository controls) and say so on stderr.
  The check covers git only, and a copy of the project without its `.git`
  directory (a tarball, for instance) cannot be told apart from a local
  environment; `TYC_NO_INTROSPECT=1` remains the switch that stops any
  interpreter being run.
- **A `.venv` in a parent directory is only used when it belongs to you.**
  Interpreter discovery walks up from the project to find a workspace-level
  environment. On Unix an environment found that way is ignored unless it is
  owned by the user running `tyc` (or by root), so a project
  kept under a shared directory such as `/tmp` does not run an interpreter
  another local user left above it.
- **`[python] target` must be a plain version** (`3.13`, `3.14t`, `3.15rc1`).
  It is passed to `uv --python`, which treats anything else as a path to an
  interpreter.

`tyc check` (without `--with-ty`), `tyc explain`, `tyc trace` and
`tyc build --check` do not write into the project, run `uv`, or execute
project code beyond the dependency introspection described above. `tyc fmt`
rewrites the `.ty` files it is pointed at and nothing else.
`tyc check --with-ty` builds into a throwaway directory and leaves the
project's `pyproject.toml` and `uv.lock` untouched.

Independently of those switches, introspection is limited to an allow-list:
the Python standard library plus the packages the project declares in
`[dependencies]` / `[dev-dependencies]`. A module that is merely *named* by a
`.ty` file — including one sitting next to it in the repository — is never
imported. Both introspection subprocesses (the signature introspection behind
`tyc check` / `tyc build` / editor diagnostics, and the editor's completion
introspection) also run in an empty scratch directory rather than the project
root, so a file named after a stdlib module cannot shadow it on `sys.path`.
That scratch directory is created fresh per process with an unpredictable
name (never adopting a pre-existing directory, and mode `0700` on Unix), so
another local user cannot pre-plant a shadowing file under the shared system
temp directory either; it is removed again when the process is done with it.
If no such private directory can be created, introspection is disabled
rather than run somewhere shared.

## Supported versions

During the beta series, only the latest released version receives fixes.
