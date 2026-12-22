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
    settings: {}               # optional: for workspace/configuration
  checker:                     # or a server run beside it, for its diagnostics only
    title: linter (Ruff)
    command: ruff server
    languages: [python]
  needs: kiln.grammar          # or neither: a plugin starts it, one of plugins/ or Kiln's own
```

Most tools need nothing else. A plugin is for one that needs code: a preview, settings
made from the user's...

## plugin.kiln

A signed Forge package (`forge.toml`, the `.wasm`, `forge.sig`), zipped. It must be
signed by a key in `keys/`; the secret key never goes in this repository.

## Commands

```sh
cargo registry add <package>...             # copy packages from Mason; then write their kiln section
cargo registry sync                         # Mason's current versions; kiln sections are kept
cargo registry pack <folder> <file.kiln>    # a signed plugin folder (Kiln's build/plugin/<id>) as a .kiln
cargo registry check                        # everything, signatures included
cargo registry build                        # dist/: registry.json, plugins.json, the .kiln files
```

`registry.json` is a list in Mason's format. Each push to `main` publishes `dist/` as a
release, which Kiln downloads once a day:
https://github.com/majvax/kiln-registry/releases/latest/download/registry.json
