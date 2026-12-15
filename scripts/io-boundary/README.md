# Checking the server I/O boundary

Run `python3 scripts/io-boundary/check.py` from the repository root inside
the Nix development shell. The I/O boundary workflow runs this check on
pull requests, including stacked branches. Use the pinned Rust toolchain
when reviewing the snapshot. Clippy versions can differ in how they count
type imports.

- Register new handlers in `server/src/engine/hooks/inventory.rs`. Raw
  `deno_core::extension!` expansions outside the registry fail the check.
- Keep host effects in reviewed backends. The checker runs Clippy on the
  production server library, including new modules. It uses resolved Rust
  item names, so renaming an import preserves its identity. The negative
  fixture must fail to compile for the expected method, type and macro
  diagnostics. The check never executes the fixture. It also requires a
  diagnostic for the real Deno macro inside the registry.
- Review new runtime dependencies by package name and alias. Add approved
  entries to `runtime-dependencies.txt`. The check includes optional and
  target-specific entries and excludes development dependencies.

## Reviewing a change

`reviewed.txt` records the existing I/O sites.
The file lists the resolved items and counts for each source file.
A digest covers the source lines Clippy highlights and the resolved item
names. Edits outside those lines, such as changing arguments on a separate
line, can leave the digest unchanged. Moving a line within the same file
or changing its indentation also preserves the digest.

When a check fails, inspect the reported locations. A new adapter usually
needs to route work through the registry. If a backend intentionally adds,
moves or removes I/O, inspect the candidate changes before updating the
snapshot. Include the reason for any new authority in the PR.

```sh
python3 scripts/io-boundary/check.py --print-baseline > /tmp/io-review.txt
diff -u scripts/io-boundary/reviewed.txt /tmp/io-review.txt
```

## Scope

Clippy examines the APIs listed in `clippy.toml` on the build target.
The workflow targets Linux. It cannot prove the absence of arbitrary I/O
inside third-party dependencies, native code, APIs outside this list or
inactive conditional compilation branches. Review changes to dependency
features, lint configuration, backends and the snapshot together.
Runtime policy checks still decide each operation independently.
