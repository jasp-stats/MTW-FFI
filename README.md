# MTW-FFI

A self-contained reader library for classic **Minitab** data files, with a
plain **C ABI** for non-Rust consumers (JASP's `MinitabOldImporter`).

Reads, without Minitab or any other third-party runtime:

- `.MTW` worksheets and `.MPJ` projects — **modern era** (Minitab 14.2 – 21):
  OLE2/CFBF container + LZH-compressed inner worksheet streams;
- `.MTW` — **legacy era** (MTB12/MTB13, pre-1995 bare-OLE worksheets) built in
  through the same uniform surface;
- `.MTP` portable worksheets (text format, cp1252).

The C surface is 30 `mtw_*` symbols declared in [`crates/mtw-ffi/mtw.h`](crates/mtw-ffi/mtw.h)
(ABI version 1, `mtw_abi_version()`); the implementation is Rust (crates
`mtw`, `mtw-ffi`) with `Result`-based internals and no panics across the FFI
boundary. Consumed by JASP as a git submodule (`Libraries/MTW-FFI`) that is
built from source with cargo as part of the JASP build.

## How it works

A `.MTW` or `.MPJ` file is an OLE2/CFBF compound file. The worksheet data
lives in a `Compressed`/`Data` stream framed as `[u32 4][u32 payload_len]`
followed by an **LZH** stream (LHA-new-style): a 16-bit token count per block,
a 19-symbol temporary tree, 9-bit literals with escapes, a 5-bit distance
count, symbol 510 = END; the final padded word's trailing bits (≤ 15) are
ignored. Decompressing yields a second, **inner OLE2 container** whose streams
form a record forest: a `Shared`/`Key` graph resolves named objects; each
column is a `CmColumnVar` record pointing at a `CmWorksheetVarBody`; values
are numeric blocks (f64 arrays, `1.23456e30` = missing sentinel; a legacy v1
variant stores only the first N rows and treats the rest as missing) or text
blocks (length-prefixed cp1252 strings). Format records carry display
metadata (decimals, cached extrema; a text width for text columns). `.MTP`
files are plain cp1252 text (P1.1 object model) parsed directly, and legacy
MTB12/13 `.MTW` files keep an uncompressed `Worksheet` stream handled by the
built-in legacy decoder.

Missing values have no per-file code: numerics read as NaN (sentinel, sparse
trailing rows, or empty columns), text cells are `""` where blank.

## Crates

| crate | what |
|---|---|
| `mtw` | the library: `lzh`, `container` (CFBF), `records` (inner grammar), `data` (`Document`/worksheets/columns), `mtp`, `legacy`, `csvw`, `meta` |
| `mtw-ffi` | the C ABI: 30 `mtw_*` symbols, opaque handles, `Result` codes, no-unwind guarantee; committed header `mtw.h` |
| `mtw-convert` | demo CLI: converts worksheets to CSV, one file per worksheet, optional metadata JSON |

## Build & test

```sh
cargo build --release -p mtw-ffi     # the library: target/release/libmtw_ffi.{a,so} (mtw_ffi.lib on MSVC)
cargo test --workspace               # unit tests + header_sync drift-guard + C++ smoke test
```

`cargo test --workspace` passes standalone on a fresh clone:

- `fixtures/*.mtw` — four tiny oracle worksheets (~4.6 KB each) used by the
  unit and smoke tests;
- two **corpus-optional** tests (MTP open, legacy open) skip quietly unless an
  optional corpus is placed under `fixtures/corpus/` —
  `fixtures/corpus/extracted_french/*.MTP` and `fixtures/corpus/hanke_mtw/*.MTW`
  (real-world samples, not distributed here);
- `header_sync` regenerates `mtw.h` with cbindgen and fails on drift from the
  committed copy (`MTW_WRITE_HEADER=1 cargo test -p mtw-ffi --test header_sync`
  rewrites it after an intentional API change);
- `cpp_smoke` compiles `crates/mtw-ffi/smoke/smoke.cpp` with g++ against the
  committed header + staticlib and runs it on an oracle (Unix only).

## Demo CLI

`mtw-convert` converts worksheets to CSV (one file per worksheet,
`repr(float)`-compatible numbers) and can dump metadata JSON:

```sh
cargo run --release -p mtw-convert -- file.mtw file.mpj file.mtp --out outdir
# options: --out DIR, --metadata, --stdout, --sheet N, --format csv, --dump-inner, -v
```

## API

The Rust API is documented in-code (`cargo doc --open`); the C surface is
[`crates/mtw-ffi/mtw.h`](crates/mtw-ffi/mtw.h) with per-symbol doc comments
(missing-value table and error conventions included).

## ABI policy

- The header `crates/mtw-ffi/mtw.h` is **committed** and drift-guarded by the
  `header_sync` test (in-repo sync is enforced automatically).
- Consumers pin MTW-FFI by submodule commit: JASP vendors this repository as
  `Libraries/MTW-FFI` and builds it with `cargo build --release -p mtw-ffi`
  during its own build (see `Tools/CMake/MtwFFI.cmake` in jasp-desktop, and
  `MTW_IMPORT_NOTES.md` there). Bumping the submodule is all it takes to adopt
  a new commit — there are no prebuilt release artifacts to publish or fetch.

## Origin

MTW-FFI is a clean-room implementation: the Minitab file formats were
reverse-engineered exclusively from freely shared sample files and public
documentation. No Minitab software, source code, or proprietary material was
used or consulted in producing it.

## License

MTW-FFI is free software; you can redistribute it and/or modify it under the
terms of the **GNU Affero General Public License v3.0 or later** — see
[LICENSE](LICENSE).
