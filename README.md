# rustynail

A Lua 5.5 and 5.4 implementation in Rust with an x86-64 JIT compiler. It provides the full language and standard
libraries, `lua`/`luac`-compatible CLI binaries (`rnlua` and `rnluac`), a C API ABI-compatible with PUC-Rio Lua's
headers, and a safe Rust embedding API.

Executables use an `rn` prefix (`rnlua`, `rnluac`) to avoid colliding with a system Lua installation. The JIT is
enabled by default on x86-64 Linux; other targets build the interpreter only.

## Highlights

- **Lua 5.5.1 by default**, Lua 5.4.9 at build time with `--cfg rustynail_lua54`.
- **PUC-compatible bytecode & binary chunks**, incremental and generational GC, weak tables, finalizers, to-be-closed
  variables, coroutines, and the full `debug` library.
- **High compatibility**: error messages, number formatting, patterns, `string.format`/`pack`, and table iteration
  order (with a fixed hash seed) match reference Lua in differential tests.
- **x86-64 multi-tier JIT**: template compiler for hot functions/loops, typed regions for loop nests, and a tracing
  compiler across function calls.
- **Sandboxing**: memory limits, uncatchable instruction budgets, text-only loading, and library selection.
- **Data-oriented LuaJIT extensions** (no FFI): `table.new`, `table.clear`, `string.buffer`, and a `jit` table.

## Download

Prebuilt x86-64 Linux binaries for Lua 5.5 and 5.4 (`rnlua`, `rnluac`, and the C API library with its headers) are
attached to each [release](https://github.com/kpatvt/rustynail/releases). Check them against `SHA256SUMS`. Other targets
build from source (see [Building](#building)).

## What's new in 0.1.2

- **Fixed:** a use-after-free in the trace recorder on the Lua 5.4 build, and two JIT crashes
  in compiled code (one on the inline `string.sub` path).
- **More library calls compile** instead of interrupting the surrounding trace: `table.concat(t)`, `string.gsub` with a
  replacement string, `string.match` with several captures, and more `string.format` and `string.char` forms.
- **Faster Lua 5.4:** table appends, `#t`, generic `for` loops, float loops, table constructors and some returns now use
  fast paths that only the 5.5 build had. 5.4 still runs more instructions than 5.5 on some programs.

## Performance

The tables below were measured before the 0.1.2 changes and have not been re-run; on the 323-program set 0.1.2 executes
about the same number of instructions on 5.5, with gains mainly in string-heavy programs.

Wall-time ratios measured on `x86-64` Linux against
**PUC-Rio Lua 5.5.1** and **LuaJIT 2.1.1795877850** (5-run interleaved, CPU-pinned medians). Lower ratios mean
`rnlua` is faster (`< 1.00x` beats the baseline).

### Full 323-program benchmark slate (PGO, Lua 5.5)

| Comparison | Wall-time ratio (geomean) | Wins |
|---|---:|---:|
| `rnlua` (PGO) vs LuaJIT 2.1 (`n=284` exact output) | **0.72x** (1.40x faster) | **194/284 (68.3%)** |
| `rnlua` (PGO) vs LuaJIT 2.1 (`n=296` exact/numeric match) | **0.72x** (1.39x faster) | 201/296 (67.9%) |
| `rnlua` (PGO) vs LuaJIT 2.1 (`n=303` all passing) | **0.72x** (1.39x faster) | 205/303 (67.7%) |
| `rnlua` (PGO) vs PUC-Rio Lua 5.5 (`n=323`) | **0.13x** (7.57x faster) | **317/323 (98.1%)** |

Distribution across the 284 exact-output programs vs LuaJIT 2.1:
`< 1.00x`: **194**, `1.00–1.10x`: **33**, `1.10–1.25x`: **31**, `1.25–1.50x`: **20**, `>= 1.50x`: **6**.
Five of the six programs `>= 1.50x` are tiny `1–3 ms` scripts (`lib/fmt_s` `2.06x`, `micro/tower_moves` `2.02x`,
`startup/ten_ms` `1.87x`, `lib_const/fmt_q_const` `1.58x`, `startup/hello` `1.52x`); the other is `apps/raytrace`
(`1.98x`, `26.3 ms` vs `13.3 ms`). All 323 programs match their expected outputs (`0` mismatches vs PUC Lua 5.5).

#### By benchmark set (PGO, wall-time geomean)

| Set | vs LuaJIT 2.1 (exact output) | vs PUC Lua 5.5 |
|---|---:|---:|
| `apps` | 0.88x (`n=5`) | 0.39x (2.55x faster, `n=5`) |
| `awfy` | 0.80x (`n=14`) | 0.20x (4.92x faster, `n=14`) |
| `corpus` | 0.69x (`n=16`) | 0.28x (3.53x faster, `n=18`) |
| `corpus2/dev` | 0.81x (`n=18`) | 0.30x (3.29x faster, `n=19`) |
| `corpus2/heldout` | 0.90x (`n=13`) | 0.31x (3.21x faster, `n=13`) |
| `jit-oracle` | 0.99x (`n=5`) | 0.16x (6.08x faster, `n=17`) |
| `jit-trace` | 0.74x (`n=27`) | 0.06x (16.62x faster, `n=29`) |
| `lib` | 0.60x (`n=91`) | 0.15x (6.59x faster, `n=95`) |
| `lib_const` | 0.80x (`n=26`) | 0.03x (31.17x faster, `n=28`) |
| `micro` | 0.96x (`n=31`) | 0.06x (16.31x faster, `n=39`) |
| `po` | 0.23x (`n=5`) | 0.20x (5.04x faster, `n=6`) |
| `programs` | 0.58x (`n=22`) | 0.15x (6.80x faster, `n=25`) |
| `real` | 0.84x (`n=5`) | 0.33x (3.04x faster, `n=5`) |
| `startup` | 1.23x (`n=5`) | 1.12x (`n=5`) |
| `train` | 0.96x (`n=1`) | 0.24x (4.26x faster, `n=5`) |

### `bench/clx` suite (23 programs, exact output match 23/23)

| Build | vs LuaJIT 2.1 (geomean) | Wins vs LJ | vs PUC Lua 5.5 (geomean) |
|---|---:|---:|---:|
| `rnlua` (PGO, JIT on) | **0.62x** (1.61x faster) | 21/23 | **0.16x** (6.19x faster) |
| `rnlua` (plain release, JIT on) | **0.66x** (1.51x faster) | 20/23 | **0.17x** (5.83x faster) |
| `rnlua` (interpreter only, JIT off) | 3.22x | 4/23 | **0.83x** (1.20x faster) |

- Enabling the JIT delivers a **5.18x** wall-time speedup over the interpreter on `bench/clx`.
- Only two programs are slower than LuaJIT 2.1 by wall time: `ray` (`1.19x`, strict IEEE-754) and `knucleotide`
  (`1.03x`).

### Per-program wall-time ratios (`bench/clx`, PGO)

| Program | `rnlua` (ms) | `rnlua` / LuaJIT 2.1 | PUC Lua 5.5 / `rnlua` |
|---|---:|---:|---:|
| `3ddist` | 21.23 | 0.74x | 10.48x |
| `ackermann` | 16.62 | 0.71x | 5.93x |
| `arraysum` | 22.33 | 0.79x | 4.93x |
| `binarytrees` | 60.41 | 0.72x | 3.59x |
| `bubble` | 4.85 | 0.73x | 32.52x |
| `canada` | 32.44 | 0.63x | 3.64x |
| `coro` | 67.68 | 0.84x | 5.10x |
| `fannkuchredux` | 229.74 | 0.70x | 5.48x |
| `fasta` | 41.99 | 0.99x | 3.56x |
| `fib` | 20.76 | 0.83x | 9.50x |
| `hashtable` | 119.52 | 0.76x | 3.71x |
| `json` | 87.26 | 0.11x | 1.81x |
| `knucleotide` | 36.71 | 1.03x | 1.54x |
| `life` | 12.40 | 0.33x | 14.88x |
| `mandelbrot` | 9.11 | 0.45x | 13.18x |
| `nbody` | 9.53 | 0.91x | 11.67x |
| `pi` | 11.56 | 0.12x | 17.87x |
| `ray` | 15.76 | 1.19x | 15.44x |
| `realworld` | 162.64 | 0.79x | 2.59x |
| `regexdna` | 15.57 | 0.51x | 2.23x |
| `sieve` | 24.02 | 0.48x | 5.96x |
| `skynet` | 80.55 | 0.85x | 2.89x |
| `spectralnorm` | 10.94 | 0.98x | 20.13x |

### Startup time (empty script, 5-run median)

| Engine | Wall time |
|---|---:|
| `rnlua` (PGO) | 1.25 ms |
| `rnlua` (plain) | 1.22 ms |
| `rnlua` (JIT off) | 1.21 ms |
| LuaJIT 2.1 | 1.13 ms |
| PUC-Rio Lua 5.5 | 1.04 ms |

## Status & Correctness

| Check | Lua 5.5 | Lua 5.4 |
|---|---|---|
| Official test suite (`cargo xtask official`) | 31/31 (reference 31/31) | 30/30 (reference 30/30) |
| Incremental & generational GC modes | pass | pass |
| C API differential tests vs reference `liblua.a` | identical | identical |
| ASan, fuzzing (6 targets), Miri subset | clean | clean |

Known deviations and design notes live in `docs/STATUS.md`, `docs/ARCH.md`, `docs/PORT_MAP.md`,
`docs/VERSION_DIFF.md`, and `PLAN.md`.

## Building

Requirements: stable Rust (pinned in `rust-toolchain.toml`, MSRV 1.90) and `gcc` (for the small variadic shim in
`rn-capi`). Running tests also requires `make` to build the vendored reference Lua. `scripts/setup.sh` installs
dependencies on Arch Linux.

```sh
cargo build --release -p rn-cli                       # target/release/rnlua and rnluac (JIT on)
cargo build --release -p rn-cli --no-default-features # interpreter only
RUSTFLAGS="--cfg rustynail_lua54" CARGO_TARGET_DIR=target-54 \
  cargo build --release -p rn-cli                     # Lua 5.4
cargo install --path crates/rn-cli                    # install rnlua and rnluac
./scripts/pgo-build.sh                                # PGO JIT build -> target/pgo-jit/pgo/release/rnlua
./scripts/release-build.sh [--no-pgo] [--lua54] [--out dist]
```

`scripts/release-build.sh` builds with PGO (fat LTO, single codegen unit, `panic = "unwind"` for C API error
unwinding), strips the binaries, remaps build paths, checks for builder home/host strings, and writes `dist/` with
`LICENSE`, `LICENSE-LUA`, `NOTICE`, and `SHA256SUMS`. See `docs/BUILDING.md`, `docs/RELEASE.md`, and
`docs/REPRODUCIBLE.md` for details.

## Running `rnlua` and `rnluac`

`rnlua` matches `lua`: `rnlua [options] [script [args]]` supporting `-e`, `-l`, `-i`, `-v`, `-E`, `-W`, `LUA_INIT`,
`LUA_PATH`, `LUA_CPATH`, and the REPL. `rnluac` matches `luac`. The collector defaults to generational mode.
`--version` prints the rustynail version and JIT state (`JIT: on|off|not built`); `--license` prints license texts.

| Environment variable | Effect |
|---|---|
| `RUSTYNAIL_JIT=off\|on\|always\|verify` | Unset = `on`. `off` runs interpreter only; `always` compiles immediately; `verify` adds checks. |
| `RUSTYNAIL_JIT_TRACE=off\|on\|always` | Controls the trace compiler (unset = `on`). |
| `RUSTYNAIL_JIT_TRACE_LIMITS=k=v,...` | Trace tuning knobs (see `docs/JIT_TRACE_REF.md`). |
| `RUSTYNAIL_JIT_VERBOSE=1` | Print compile and exit statistics on exit. |
| `RUSTYNAIL_SEED=n` | Fix string hash seed for reproducible table order (unset = random). |
| `RUSTYNAIL_GC_MODE=inc` | Use incremental GC instead of generational GC. |
| `RUSTYNAIL_GC_STRESS=1\|2`, `RUSTYNAIL_GC_VERIFY=1` | Testing aids: collect at safepoints / verify heap after steps. |

Additional `RUSTYNAIL_JIT_*` knobs are documented in `docs/JIT.md`.

### Extensions

`rnlua` includes data-oriented LuaJIT 2.1 library extensions (no FFI/cdata):

- `table.new(narray, nhash)` and `table.clear(t)` (also via `require("table.new")` / `require("table.clear")`).
- `require("string.buffer")`, supporting LuaJIT's serialization format in `buffer.encode` / `buffer.decode`.
- Global `jit` table: `jit.version`, `jit.os`, `jit.arch`, `jit.status()`, `jit.on()`, `jit.off()`, `jit.flush()`.

`reserve`, `commit`, `putcdata`, and `ref` raise errors because cdata is absent, and `jit.opt` / `jit.util` are not
implemented. Embedders enable these with `StdLib::EXT` and `StdLib::JIT`. See `docs/EXTENSIONS.md`.

### JIT Security & Compatibility

Machine code pages are mapped writable and then flipped executable — never W+X simultaneously. If the host forbids
executable mappings (e.g. SELinux `execmem`, `MemoryDenyWriteExecute`, seccomp), `rnlua` transparently falls back to
the interpreter. Disable at runtime with `RUSTYNAIL_JIT=off` or remove at build time with `--no-default-features`.

## Embedding

### C API & C Modules

`crates/rn-capi` builds `librn_capi.a`, exporting `lua.h`, `lauxlib.h`, and `lualib.h`. Lua errors unwind through C
frames like `longjmp`. Compile against the matching headers in `vendor/`.

```sh
cargo build --release -p rn-capi
cc -Ivendor/lua-5.5/src prog.c target/release/librn_capi.a -lm -ldl -lpthread
```

`rnlua` exports the C API symbols directly, so standard C modules load via `require`.

### Rust API

The `rustynail` crate wraps the VM in a safe API with C-API-style stack semantics, Rust closures, typed userdata,
registry references, coroutines, GC controls, and typed errors. The `jit` feature is opt-in for embedders and starts
disabled until `Lua::set_jit_mode(JitMode::On)` is called.

```rust
use rustynail::{Error, Lua};

fn main() -> rustynail::Result<()> {
    let mut lua = Lua::new()?;
    lua.push_function(|s| {
        let n = s.to_integer(1).ok_or_else(|| Error::runtime("integer expected"))?;
        s.push_integer(n * n)?;
        Ok(1)
    })?;
    lua.set_global("square")?;
    lua.do_string("print(square(12))")?; // 144
    Ok(())
}
```

Sandboxed execution for untrusted code:

```rust
let mut lua = rustynail::Lua::builder()
    .sandbox()                     // safe libs only, text-only `load`, no dofile/loadfile
    .memory_limit(16 << 20)        // bytes
    .instruction_limit(10_000_000) // uncatchable by `pcall`
    .build()?;
```

See `crates/rustynail/examples/` (`cargo run -p rustynail --example userdata`) and `cargo doc -p rustynail --open`.

## Repository Layout

| Path | Contents |
|---|---|
| `crates/rn-core` | Values, strings, tables, GC, state, coroutines, interpreter |
| `crates/rn-compiler` | Lexer, parser, code generator, dump/undump |
| `crates/rn-std` | Standard libraries and extensions |
| `crates/rn-capi` | C API (`librn_capi.a`) |
| `crates/rn-cli` | `rnlua` and `rnluac` binaries |
| `crates/rn-jit` | x86-64 template, typed-region, and trace JIT (`docs/JIT.md`) |
| `crates/rustynail` | Safe Rust embedding API and `rnvmrun` dev tool |
| `xtask` | Reference builds, test matrix, official suite runner |
| `vendor/` | Unmodified Lua 5.5.1 and 5.4.9 sources and official test suites |
| `tests/`, `fuzz/`, `bench/`, `scripts/` | Differential tests, fuzz targets, benchmarks, build/CI scripts |

## Testing

Tests compare behavior directly against the reference C Lua built from `vendor/`:

```sh
cargo xtask ref-build --all                        # build ref/55 and ref/54 once
cargo test --workspace                             # Lua 5.5
cargo xtask test --lua-version 5.4                 # Lua 5.4 (requires cargo-nextest)
cargo xtask official --release                     # official Lua 5.5 suite
cargo xtask official --release --lua-version 5.4   # official Lua 5.4 suite
scripts/ci-local.sh [--full]                       # local CI gate
```

Some tests intentionally allocate heavily; run long suites under a memory limit (e.g.
`systemd-run --user --scope -p MemoryMax=8G -p MemorySwapMax=0 cargo test ...`). `scripts/ci-local.sh --full` also
runs ASan, a Miri subset, fuzz smoke tests and release builds. GitHub Actions is turned off for this repository.

## Safety

- `unsafe` is confined to an allowlisted set of modules (values, heap/GC, stack, interpreter hot paths, tables, JIT
  runtime, C API). Every block carries a `// SAFETY:` comment (`unsafe_op_in_unsafe_fn = "deny"`,
  `clippy::undocumented_unsafe_blocks = "warn"`). See `docs/UNSAFE.md`.
- Verification combines differential testing, official suites under GC stress, ASan (`scripts/asan.sh`,
  `scripts/asan-jit.sh`), Miri over core data structures, and 6 fuzz targets (parser, undump, sandboxed execution,
  strings, tables, C API).
- Precompiled binary chunks are trusted input (as in PUC-Rio Lua) because there is no bytecode verifier. Load untrusted
  scripts as text only (`Builder::sandbox`, or `load(s, name, "t")`).

## License

Copyright (c) 2026 Kiran Pashikanti <kpatvt@gmail.com>. MIT licensed (`LICENSE`).

rustynail is a port of Lua 5.5.1 and 5.4.9 (Copyright (C) 1994-2026 Lua.org, PUC-Rio), also MIT licensed
(`LICENSE-LUA` must accompany copies). Vendored Lua sources and tests are unmodified (`vendor/VENDOR.md`). Some
programs under `bench/` derive from other MIT projects; see `THIRD_PARTY.md`.

`NOTICE` documents linked Rust crates (only `libc`); `scripts/gen-notice.py --check` and `cargo deny` enforce it.
`rnlua --license` and `rnluac --license` print `LICENSE`, `LICENSE-LUA`, and `NOTICE`.

Repository: <https://github.com/kpatvt/rustynail>
