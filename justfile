default:
    @just --list

# `build` is the dev profile; `--release` is thin LTO. The shipped binary needs
# `--profile release-lto` (fat LTO, codegen-units=1); see the `install` recipe.
build *ARGS:
    cargo build {{ARGS}}

# Types only, no codegen, no lints. Add `-p <crate>` to make it cheaper still.
check *ARGS:
    cargo check --workspace --all-targets {{ARGS}}

run *ARGS:
    cargo run {{ARGS}}

# Install the shipped binary: fat LTO (release-lto profile). `cargo install`
# cannot select a custom profile, so build with --profile release-lto and
# install target/release-lto/maki to ${MAKI_INSTALL_DIR:-~/.local/bin}/maki.
install:
    cargo build --profile release-lto
    install -m 755 target/release-lto/maki "${MAKI_INSTALL_DIR:-${HOME}/.local/bin}/maki"

# nextest runs every test in its own process. The maki-lua integration suite
# talks to a process-global provider/model registry, so plain parallel
# `cargo test -p maki-lua` races across tests in one binary; this is the only
# supported full-suite path. (The lib tests are serialized and do pass under
# plain `cargo test -p maki-lua --lib`.)
test *ARGS:
    cargo nextest run --workspace {{ARGS}}

lint *ARGS:
    cargo clippy --all --all-targets {{ARGS}} -- -D warnings

# Narrow it down, e.g. `just bench -p maki-ui --bench input`.
bench *ARGS:
    cargo bench {{ARGS}}

# Dev profile: builds fast, to see a bench run. Its numbers mean little.
bench-quick *ARGS:
    cargo bench --profile dev {{ARGS}}

lint-fix:
    cargo clippy --all --tests --fix

fmt-check:
    cargo fmt --all -- --check
    stylua --check plugins/

fmt:
    cargo fmt --all
    stylua plugins/

# The files the Lua checks run on, from `plugins/`. Definition files are left out, since lute's lint
# parser rejects their `declare` syntax.
lua_files := "$(find . \\( -name '*.lua' -o -name '*.luau' \\) ! -name '*.d.luau')"

# CI runs the Lua checks through these recipes. lute reads `plugins/.config.luau` from the working directory.
# Not part of `ci` yet: they need the lute nightly pinned in `.github/workflows/rust.yml`.
check-lua:
    cd plugins && lute check {{lua_files}}

# lute's default rules plus maki's own in `plugins/lint`. Prefix a deliberately unused variable with `_`.
# `--sequential`: the default parallel mode (one `vm.create` worker per core) races in lute's
# cross-VM runtime and crashes ~10% of runs (SIGSEGV, or "Cannot resume a non-thread reference").
lint-lua:
    cd plugins && lute lint --sequential {{lua_files}}

# Luau's built-in lints, which `lute check` doesn't run. luau-analyze can't load `maki.d.luau`,
# so its type errors are left to `lute check`, and it exits 0 on findings.
analyze-lua:
    cd plugins && ! luau-analyze --formatter=plain {{lua_files}} | grep -vE ': \([EW][0-9]+\) TypeError:'

pylint:
    ruff check scripts/
    ty check scripts/

# Stock-Lua specs for fork-added modules that the Luau PluginHost loader can't
# run as-is (luajit-only harness, CWD-sensitive relative slurp).
# The interpreter is resolved at run time: a dev box may have `lua`, the CI
# runner has no Lua at all, so the fallback chain keeps one recipe working
# everywhere.
lua_bin := `command -v lua 2>/dev/null || command -v luajit 2>/dev/null || command -v lua5.4 2>/dev/null`

test-lua:
    {{lua_bin}} plugins/lib/tests/tool_view_test.lua
    {{lua_bin}} plugins/bash/tests/retention_test.lua
    {{lua_bin}} plugins/task/tests/timer_test.lua

gen-docs:
    cargo run -p maki-docgen

gen-docs-check:
    cargo run -p maki-docgen -- --check

machete:
    cargo machete

# Rebuild the committed Wasm grammar fixtures in `maki-lua/tests/fixtures/wasm`. Needs node and network.
wasm-fixtures:
    maki-lua/tests/fixtures/grammar/build.sh

# Rebuild the built-in languages plugin's grammars. Needs node and network.
languages-wasm:
    plugins/languages/build.sh

# Full CI check
ci: fmt-check lint pylint test gen-docs-check machete
