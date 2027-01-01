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

## What's new in 0.1.3

- **More library calls compile:** `table.unpack` with a range, `string.find` with captures, and `table.concat` with a
  separator on tables of up to four elements.
- **Faster small loops** that allocate, append to a table or read its length.
- **Fixed:** natively run numeric loops were left out of the executed-instruction count in `jit` statistics. Instruction
  limits set by an embedder were not affected.

## Performance

Wall-time ratios of the 0.1.3 release binaries on `x86-64` Linux against **PUC-Rio Lua 5.5.1** and
**LuaJIT 2.1.1795877850**, measured on 2027-01-01 (5 interleaved runs, pinned to one CPU). Lower ratios mean `rnlua` is
faster (`< 1.00x` beats the baseline). These are from one desktop machine; programs that run for a few milliseconds are
the noisiest.

### Full 323-program benchmark slate (PGO, Lua 5.5, medians)

| Comparison | Wall-time ratio (geomean) | Wins |
|---|---:|---:|
| `rnlua` (PGO) vs LuaJIT 2.1 (`n=284` exact output) | **0.72x** (1.40x faster) | **193/284 (68.0%)** |
| `rnlua` (PGO) vs LuaJIT 2.1 (`n=296` exact/numeric match) | **0.72x** (1.39x faster) | 200/296 (67.6%) |
| `rnlua` (PGO) vs LuaJIT 2.1 (`n=303` all passing) | **0.72x** (1.39x faster) | 204/303 (67.3%) |
| `rnlua` (PGO) vs PUC-Rio Lua 5.5 (`n=323`) | **0.14x** (7.25x faster) | **317/323 (98.1%)** |

Distribution across the 284 exact-output programs vs LuaJIT 2.1:
`< 1.00x`: **193**, `1.00-1.10x`: **33**, `1.10-1.25x`: **33**, `1.25-1.50x`: **19**, `>= 1.50x`: **6**.
All six programs `>= 1.50x` run for 2-6 ms (`lib_const/reverse_const` `1.96x`, `micro/tower_moves` `1.84x`,
`lib_const/rep_sep_const` `1.78x`, `lib/fmt_s` `1.68x`, `lib_const/upper_const` `1.68x`, `lib_const/rep_const`
`1.67x`), where timing noise is largest; the largest among programs of 10 ms or more are `lib/byte` (`1.47x`) and
`apps/raytrace` (`1.42x`, `14.5 ms` vs `10.2 ms`). All 323 programs print the same output as PUC Lua 5.5.

#### By benchmark set (PGO, wall-time geomean)

| Set | vs LuaJIT 2.1 (exact output) | vs PUC Lua 5.5 |
|---|---:|---:|
| `apps` | 0.82x (`n=5`) | 0.39x (2.56x faster, `n=5`) |
| `awfy` | 0.84x (`n=14`) | 0.22x (4.55x faster, `n=14`) |
| `corpus` | 0.70x (`n=16`) | 0.29x (3.45x faster, `n=18`) |
| `corpus2/dev` | 0.80x (`n=18`) | 0.30x (3.33x faster, `n=19`) |
| `corpus2/heldout` | 0.86x (`n=13`) | 0.30x (3.33x faster, `n=13`) |
| `jit-oracle` | 0.93x (`n=5`) | 0.16x (6.25x faster, `n=17`) |
| `jit-trace` | 0.74x (`n=27`) | 0.06x (16.67x faster, `n=29`) |
| `lib` | 0.60x (`n=91`) | 0.15x (6.67x faster, `n=95`) |
| `lib_const` | 0.88x (`n=26`) | 0.04x (25.00x faster, `n=28`) |
| `micro` | 0.97x (`n=31`) | 0.07x (14.29x faster, `n=39`) |
| `po` | 0.23x (`n=5`) | 0.20x (5.00x faster, `n=6`) |
| `programs` | 0.56x (`n=22`) | 0.14x (7.14x faster, `n=25`) |
| `real` | 0.84x (`n=5`) | 0.35x (2.86x faster, `n=5`) |
| `startup` | 1.10x (`n=5`) | 1.07x (`n=5`) |
| `train` | 1.18x (`n=1`) | 0.29x (3.45x faster, `n=5`) |

### `bench/clx` suite (23 programs, fastest of 5 runs)

| Build | vs LuaJIT 2.1 (geomean) | Wins vs LJ | vs PUC Lua 5.5 (geomean) |
|---|---:|---:|---:|
| `rnlua` (PGO, JIT on) | **0.62x** (1.61x faster) | 20/23 | **0.15x** (6.54x faster) |
| `rnlua` (plain release, JIT on) | **0.66x** (1.53x faster) | 20/23 | **0.16x** (6.21x faster) |
| `rnlua` (interpreter only, JIT off) | 3.35x | 3/23 | **0.82x** (1.22x faster) |

- Enabling the JIT delivers a **5.11x** wall-time speedup over the interpreter on `bench/clx` (plain release).
- Slower than LuaJIT 2.1 with the PGO build: `arraysum` (`1.19x`), `ray` (`1.17x`, strict IEEE-754) and
  `knucleotide` (`1.08x`). Run-to-run variation on this machine is large enough to move `arraysum` either side of `1.00x`.
- LuaJIT's own time on `life` varies widely between runs (about 18-39 ms); the fastest run is used.

### Per-program wall-time ratios (`bench/clx`, PGO)

| Program | `rnlua` (ms) | `rnlua` / LuaJIT 2.1 | PUC Lua 5.5 / `rnlua` |
|---|---:|---:|---:|
| `3ddist` | 19.86 | 0.70x | 11.28x |
| `ackermann` | 15.27 | 0.67x | 6.53x |
| `arraysum` | 49.59 | 1.19x | 3.43x |
| `binarytrees` | 59.50 | 0.64x | 3.77x |
| `bubble` | 3.34 | 0.56x | 47.71x |
| `canada` | 33.29 | 0.66x | 3.58x |
| `coro` | 67.09 | 0.84x | 5.07x |
| `fannkuchredux` | 227.38 | 0.70x | 5.51x |
| `fasta` | 41.59 | 0.98x | 3.62x |
| `fib` | 19.61 | 0.81x | 10.11x |
| `hashtable` | 118.18 | 0.79x | 3.66x |
| `json` | 95.25 | 0.10x | 1.74x |
| `knucleotide` | 34.78 | 1.08x | 1.56x |
| `life` | 11.35 | 0.65x | 16.64x |
| `mandelbrot` | 8.20 | 0.41x | 14.75x |
| `nbody` | 7.79 | 0.78x | 14.38x |
| `pi` | 10.75 | 0.11x | 19.40x |
| `ray` | 14.34 | 1.17x | 16.88x |
| `realworld` | 160.48 | 0.78x | 2.64x |
| `regexdna` | 13.47 | 0.46x | 2.56x |
| `sieve` | 22.48 | 0.47x | 6.38x |
| `skynet` | 80.74 | 0.86x | 2.86x |
| `spectralnorm` | 8.88 | 0.85x | 24.57x |

### Startup time (empty script, median of 101 runs)

| Engine | Wall time |
|---|---:|
| `rnlua` (PGO) | 0.97 ms |
| `rnlua` (plain) | 0.96 ms |
| `rnlua` (JIT off) | 1.17 ms (includes `env`) |
| LuaJIT 2.1 | 0.85 ms |
| PUC-Rio Lua 5.5 | 0.77 ms |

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
