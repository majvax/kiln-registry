# kiln-registry

The tools Kiln supports, and its official plugins.

```
packages/<name>/package.yaml   a tool from Mason's registry, and how Kiln uses it
packages/<name>/plugin.kiln    its plugin, only when it needs one
plugins/<name>/plugin.kiln     the marketplace: official plugins
keys/*.pub                     the keys official plugins are signed with
```

A package is here only if Kiln can both install it and use it.

## package.yaml

Mason's entry as it is, and a `kiln` section:

```yaml
kiln:
  server:                      # a language server
    command: basedpyright-langserver --stdio
    languages: [python]        # protocol language ids
    project: [pyproject.toml]  # optional: files marking a project's folder
    rank: 1                    # optional: the lowest is the language's default
  checker:                     # or a server run beside it, for its diagnostics only
    title: linter (Ruff)
    command: ruff server
    languages: [python]
    settings: {}               # optional: for workspace/configuration
  debugger:                    # or a debug adapter (Debug Adapter Protocol)
    command: dlv dap --listen=127.0.0.1:{port}
    languages: [go]            # whose programs it debugs
    types: [go]                # its names in launch.json ("type"); the first is its adapterID
  needs: kiln.grammar          # or none of these: a plugin starts it, one of plugins/ or Kiln's own
  source: {}                   # optional: instead of Mason's, when its own does not install
```

The languages are the ids Kiln gives its files. `check` refuses the others: write a syntax in
Kiln's `plugin/languages` first, then add its id to `LANGUAGES` in `tool/src/main.rs`. Of the
servers for a language, Kiln runs the first by `rank` that is installed, and offers to install
the first that can be: two cannot share a rank. A checker runs only once it is installed.

A debugger talks on its stdin and stdout. With `{port}` in its command, it listens there
instead: Kiln puts a free port, and connects to 127.0.0.1. A Kiln without a debugger ignores
this section.

Most tools need nothing else. A plugin is for one that needs code: a preview, settings
made from the user's...

## plugin.kiln

A signed Forge package (`forge.toml`, the `.wasm`, `forge.sig`), zipped. It must be
signed by a key in `keys/`; the secret key never goes in this repository.

## Commands

```sh
cargo registry add <package>...             # copy packages from Mason; then write their kiln section
cargo registry sync                         # Mason's current versions; kiln sections are kept
cargo registry try [<package>...]           # install each in a folder of its own, say hello to it, delete it
cargo registry pack <folder> <file.kiln>    # a signed plugin folder (Kiln's build/plugin/<id>) as a .kiln
cargo registry check                        # everything, signatures included
cargo registry build                        # dist/: registry.json, plugins.json, the .kiln files
```

## Trying a package

`cargo registry try` installs as Kiln does (the same steps), in `target/try`, starts the command
and waits for its answer to `initialize`, LSP's or the debugger's. Then it unpacks the files for
the other system, Linux or Windows, and looks for the programs in them. It says which need a tool
that is not installed here. Without a name, it tries them all: some 5 minutes.

An answer is not everything. To see what a server says of a file, as Kiln would send it:

```sh
cargo registry try --open terraform=/some/project/main.tf tflint
```

Kiln shows the diagnostics a server sends, and does not ask for them: a checker that sends none
is of no use.

## The published registry

`registry.json` is a list in Mason's format. Each push to `main` publishes `dist/` as a
release, which Kiln downloads once a day:
https://github.com/majvax/kiln-registry/releases/latest/download/registry.json

Kiln also comes with a copy, used until then. To refresh it, before a release of Kiln:

```sh
cargo registry build && cp dist/registry.json ../kiln/plugin/registry.json
```
