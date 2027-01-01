# Third-Party Notices

Greppy source is Apache-2.0-licensed. Embedded model weights, Rust dependencies, and
vendored accelerator kernels retain their own licenses and notices. Release
archives must include this file and the complete `licenses/` directory.

## Embedded model assets

The Apache-2.0 license does not apply to the embedded model weight files. Their
binding terms are collected in `licenses/EMBEDDED-MODEL-TERMS.md`, which is a
condition of using and redistributing greppy binaries and archives.

### EmbeddingGemma-300M Q4_K

- Purpose: code-query and source-span embeddings.
- Upstream model: `google/embeddinggemma-300m`.
- Bundled GGUF source: pinned
  `cduk/embeddinggemma-300m-GGUF-with-dense-modules` snapshot, byte-identical.
- Bundled files: `embeddinggemma-300M-Q4_K.gguf`, `tokenizer.json`.
- Terms: Gemma Terms of Use plus the incorporated Gemma Prohibited Use Policy.
- Notice: `licenses/EMBEDDINGGEMMA-NOTICE.txt`.

The Gemma terms require a copy of the agreement and a specific Notice for
redistribution. They are not replaced by Greppy's Apache-2.0 license; the binding
use-restriction provision is `licenses/EMBEDDED-MODEL-TERMS.md`. The packaged
copies were compared with the current official terms on 2026-07-13 (Gemma
Terms of Use last modified 2026-04-01; Prohibited Use Policy last modified
2024-02-21), and the redistribution review is recorded in the provenance
record. The bundled Q4_K_M bytes
have been independently reproduced from the pinned public F32 GGUF; the exact
source digest, llama.cpp revision, x86_64 command, and output digest are in the
provenance record.

See `licenses/EMBEDDINGGEMMA-MODIFICATIONS.txt` and
`licenses/EMBEDDINGGEMMA-PROVENANCE.json`. The release workflow verifies these
records and refuses to publish while their release lock remains unresolved.

### Qwen3.5-0.8B MTP Q4_K_M

- Purpose: short function-purpose navigation hints.
- Base model/tokenizer: pinned `Qwen/Qwen3.5-0.8B` revision.
- Finetune: Greppy full-parameter function-purpose SFT with an MTP draft layer.
- Quantization: merged BF16 checkpoint converted and quantized to Q4_K_M with
  pinned llama.cpp; the bundled GGUF contains target and MTP weights.
- Bundled files: `Qwen3.5-0.8B-MTP-Q4_K_M.gguf`, `tokenizer.json`.
- License: Apache License 2.0; see `licenses/QWEN3.5-APACHE-2.0.txt`.
  Qwen3.5-0.8B © 2026 Alibaba Cloud, licensed under Apache-2.0; the finetuned
  GGUF is likewise distributed under Apache-2.0.

This is a modified model, not an unchanged Unsloth artifact. See
`licenses/QWEN3.5-MODIFICATIONS.txt`, `licenses/QWEN3.5-PROVENANCE.json`, and
`licenses/QWEN3.5-TRAINING-DATA-MANIFEST.json`. Release readiness for the
shipped checkpoint is recorded in `licenses/MODEL-REDISTRIBUTION.lock.json`
and the provenance records above. Greppy voluntarily honors training-data
takedown and opt-out requests propagated through The Stack / The Vault by
applying them on the next scheduled retraining cycle.

Model outputs are non-authoritative navigation hints. Source spans, signatures,
and graph evidence remain deterministic even when summary inference fails.

## ggml (vendored GPU kernels)

The embedding engine (`crates/embed-native`) is a native Rust
EmbeddingGemma implementation. Its CPU path is 100% Rust. For the **opt-in**
GPU backends (built only with `--features cuda` or `--features metal`) it
vendors a small slice of quantized-matmul and quantization kernels from
[`ggml-org/ggml`](https://github.com/ggml-org/ggml), compiled from source by
`nvcc` / the Metal toolchain.

The ggml project is **MIT-licensed**:

> Copyright (c) 2023-2026 The ggml authors
> Licensed under the MIT License.

The vendored sources live under `crates/embed-native/vendor/`. The MIT license
text is preserved there at `crates/embed-native/vendor/LICENSE-ggml`, and
per-file provenance (upstream-derived versus Greppy-authored wrappers) is
documented in `crates/embed-native/vendor/README.md`. Every build embeds both
models; the `metal` and `cuda` features control only accelerator kernels.

## Qwen3.5 native summarizer kernels

The Qwen3.5 summarizer crate (`crates/qwen35-native`) is original Rust source.
Its opt-in CUDA and Metal backends reuse the same MIT-compatible vendored ggml
kernel slice documented above under `crates/embed-native/vendor/`; no separate
Qwen3.5 runtime dependency on llama.cpp, libggml/libllama, Candle, ONNX,
Python, or an external server is introduced.

## Rust dependencies and release SBOM

Rust crate licenses are declared by their packages and resolved in
`Cargo.lock`. The release workflow must generate an SPDX SBOM from the exact
packaged source and attach it to the release. A tag is not publishable when the
SBOM, model notices, checksums, signatures, or build provenance are missing.

## SQLite storage compatibility patches

The native web runtime retains Servo 0.5.0 and vendors its `servo-storage`
0.5.0 (MPL-2.0) plus `sea-query-rusqlite` 0.8.0 (MIT OR Apache-2.0) to update
their rusqlite requirement to 0.41. The source archive checksums, upstream
revisions, retained license texts, exact manifest changes, and removal condition
are in `crates/web-runtime/vendor/sqlite-security-patches.md`. No upstream Rust
source is modified. Both resolved workspaces use the patched bundled SQLite
3.54.1 through libsqlite3-sys 0.39.1; SQLCipher is not enabled.

It also vendors `webdriver` 0.53.0 (MPL-2.0) without its dependency on `cookie`
0.16, which the crate names in `src/lib.rs` but never uses: no release of it
accepts the version that closes RUSTSEC-2026-0594. Remove the copy once one does.

## Native filesystem adapters

### WinFsp 2.1 (Windows filesystem transport)

- Purpose: signed Windows kernel and user-mode transport for Greppy's Rust
  portable workspace provider. WinFsp contains no Greppy namespace, Chunk-CoW,
  Git, proposal, or policy logic.
- Upstream: [`winfsp/winfsp`](https://github.com/winfsp/winfsp), release `v2.1`,
  source commit `ddca7bd5481857a65ba552f643b8776fd070836f` and tag object
  `bcc52225ec7e6a9f5c889b5cdb8051adf41c4b91`.
- Distributed artifact: Greppy's minimal fork under the private product and
  service identity `GreppyWorkspaceFsp`. Patch 1 adds only the required
  hardlink transport; patch 2 assigns private file names and device-class
  GUIDs. Exact patch hashes and modified files are pinned in
  `third_party/winfsp-greppy/upstream.json`.
- License: GPL-3.0 with WinFsp's FLOSS exception. Greppy is Apache-2.0 FLOSS;
  the exception permits linking to the platform DLL. Because the driver and
  DLL are modified, the release also ships `greppy-winfsp-source.tar.gz` with
  the complete patched upstream source, build/verification scripts, exact
  patches, manifest, checksums and provenance. Greppy does not use or
  redistribute the separately GPL-3.0-licensed `winfsp-rs` crates.

Required notice: WinFsp - Windows File System Proxy, Copyright (C) Bill
Zissimopoulos. Source: <https://github.com/winfsp/winfsp>. The complete pinned
license and FLOSS exception are shipped in
[`licenses/WINFSP-GPL-3.0-WITH-FLOSS-EXCEPTION.txt`](licenses/WINFSP-GPL-3.0-WITH-FLOSS-EXCEPTION.txt).

The source archive also binds WinFsp's test-only `ext/test` submodule
[`billziss-gh/secfs.test`](https://github.com/billziss-gh/secfs.test) at commit
`6ac65cda46abc2be39c7b137debf9521052edbaf`. Its component-specific license
files and public-domain porting notice are preserved inside the corresponding-
source archive; none of those test programs is installed as a Greppy runtime
component.

The Windows provider's small C ABI bridge is original Greppy Apache-2.0 source;
all namespace, Chunk-CAS, recovery, dirty-baseline and Git logic remains Rust.

### WiX Toolset 5.0.2 (Windows installer build tool)

- Purpose: build and ICE-validate Greppy's per-machine MSI. WiX is used only at
  build time and is not installed as a Greppy runtime component.
- Package: NuGet `wix` 5.0.2, source commit
  `aa65968c419420d32e3e1b647aea0082f5ca5b78`, package SHA-256
  `f30ef0c74e2a986126539c5780be93ac24e8136eaf723b1937b26272703ae173`.
- License: Microsoft Reciprocal License (MS-RL); see
  `licenses/WIX-MS-RL.txt`. The MSI authoring in `platform/windows/Greppy.wxs`
  is original Greppy source and contains no copied WiX source code.

## Linked third-party crates

### libgit2 (built-in Git)

`crates/git` links libgit2 through the `git2` and `libgit2-sys` crates (MIT or
Apache-2.0). libgit2 is licensed under the GNU General Public License, version
2, with this exception: "In addition to the permissions in the GNU General
Public License, the authors give you unlimited permission to link the compiled
version of this library into combinations with other programs, and to distribute
those combinations without any restriction coming from the use of this file."
greppy links it unmodified. Source: https://github.com/libgit2/libgit2

### SWGL and Servo fonts (browser on Linux)

The web runtime links `swgl`, the software renderer of WebRender (Mozilla Public
License 2.0, unmodified, from crates.io), and carries a modified copy of
`servo-fonts` in `crates/web-runtime/vendor/servo-fonts` (MPL-2.0; the change is
in `platform/freetype/font_list.rs`).
`servo-layout-api` in `crates/web-runtime/vendor/servo-layout-api` (MPL-2.0) has
two more queries; the changed places in it carry the word `greppy`.

### DejaVu fonts

`DejaVu Sans`, `DejaVu Sans Bold`, `DejaVu Serif` and `DejaVu Sans Mono` are
part of the web runtime on Linux, unmodified. Their license, that of Bitstream
Vera, is in `crates/web-runtime/vendor/servo-fonts/platform/freetype/fonts/LICENSE`.

### agent-desktop (accessibility computer use)

- Purpose: platform accessibility adapters used by `greppy desktop` (macOS AX,
  Windows UIA, Linux AT-SPI). Greppy links the crates. It does not copy their
  source into greppy files.
- Upstream: [vercel-labs/agent-desktop](https://github.com/vercel-labs/agent-desktop),
  immutable revision `947b051fb7a03a797ad12b9bb942d4ffc6f91735` (v1.3.0 plus
  its merged Rustix security fix). The old v1.1.0 Linux adapter required
  Rustix exactly 1.1.5; this revision moves that pin to the patched 1.1.6
  for [RUSTSEC-2026-0486](https://rustsec.org/advisories/RUSTSEC-2026-0486.html).
- Pin: `crates/desktop/Cargo.toml` is the only place that selects the revision
  (`package.metadata.greppy` plus four git dependencies, all on the same
  revision). `Cargo.lock` records that exact source for the core and all
  three adapters. No fork of it or additional audit ignore is used.
- License: Apache-2.0. The upstream license text is
  `licenses/agent-desktop-LICENSE`. Greppy is also Apache-2.0. Keep that
  license file, this notice, and the pin with any redistribution that includes
  the desktop adapter. Do not present agent-desktop's output schema as
  greppy's; the stable document is `greppy.desktop.v1`.
- Adapter: `crates/desktop` is the only crate that calls agent-desktop. Its
  public types are greppy's. Upstream types do not appear in `greppy` or
  `greppy-agent`.
- Per-OS compile: `agent-desktop-linux`, `agent-desktop-macos`, and
  `agent-desktop-windows` are `[target.'cfg(target_os = ...)'.dependencies]`.
  A macOS build compiles only the macOS adapter, a Linux build only the Linux
  adapter, a Windows build only the Windows adapter. `zbus` and `x11rb` are
  Linux-only transitive dependencies; they are not in the macOS or Windows
  graph. `Cargo.lock` still lists all three adapters so the pin is the same
  on every machine; those crates are not compiled into the other OS binary.
  `agent-desktop-core` is shared and does not link a platform bus. Check with
  `cargo tree -p greppy-desktop --target <triple>`. The test
  `platform_adapters_are_target_cfg_dependencies_only` refuses an
  unconditional platform dependency.
- Audit: Linux AT-SPI brings `zvariant` (RUSTSEC-2026-0370), `zbus_names`
  (RUSTSEC-2026-0371), and `zvariant_derive` (RUSTSEC-2026-0372). RustSec
  marks those crates unmaintained. They are not vulnerabilities. The audit
  workflow ignores those three IDs; the removal condition is in SECURITY.md.
  Re-check the list when this pin moves.
- libc: `Cargo.lock` keeps workspace `libc` at 0.2.189 or newer, matching
  the lock in agent-desktop v1.1.0. `agent-desktop-macos` calls
  `proc_bsdshortinfo` and `PROC_PIDT_SHORTBSDINFO`, which libc 0.2.186 does
  not define. The requirement stays `libc = "0.2"`. The test
  `locked_libc_defines_macos_proc_bsdshortinfo` fails if the lock drops below
  0.2.189.

- zbus: agent-desktop asks for exactly 5.19.0, which has RUSTSEC-2026-0724,
  0740 and 0752. `third_party/zbus` is the corrected release 5.19.3 (MIT) under
  that version number. `third_party/zbus/GREPPY.md` names the source, every change
  and when to remove it. The test `dbus_unknown_header` of `greppy-desktop` checks
  the corrections.
  `cargo audit` does not see the copy: when this pin moves and before a release,
  look for new advisories on `zbus` by hand.

#### Updating the pin

1. Read the upstream changelog and diff between the pinned and new revisions.
2. In `crates/desktop/Cargo.toml`, set `agent-desktop-revision` to the full
   commit and every `rev = "..."` on an agent-desktop git dependency to that
   revision. `upstream_pin_is_single_revision` checks all four declarations
   and all four resolved sources in `Cargo.lock`.
3. Resolve the new sources together with any shared exact upstream pin. For
   this update, run `cargo update -p rustix@1.1.5 --precise 1.1.6` from the
   workspace root. `cargo update --workspace` alone retains the old registry
   version and cannot satisfy the new Linux adapter. Keep unrelated package
   versions unchanged and review the generated lock diff.
4. `cargo test -p greppy-desktop`. A compile error in `crates/desktop/src/upstream.rs`
   means a used `commands::*::execute` signature changed. A `schema_mismatch`
   or a changed fixture in the unit tests means a mapped output field moved.
   Update the mapping in that one file, then update the fixture on purpose.
5. Re-run `cargo test -p greppy-agent` so prompt assembly still passes.
   macOS and Windows adapters are `cfg`-gated; a Linux run does not compile
   them. Before a release that ships desktop, also build `greppy-desktop` on
   macOS and Windows.
6. The ignored test `linux_status_against_the_real_adapter_is_still_greppy_json`
   needs Xvfb and at-spi2-core. It is not part of the default unit run.

## Ported third-party code

### pi (agent loop semantics)

- Purpose: multi-turn agent loop semantics (turn sequencing, tool-call
  dispatch, message threading, error/abort behavior) ported into
  `crates/agent` (`agent_loop`, `env`, `model`).
- Upstream: [earendil-works/pi](https://github.com/earendil-works/pi) v0.80.2
  (`packages/agent`).
- License: MIT; see `licenses/PI-LICENSE.txt`.
- Scope: semantics only — the Rust modules are idiomatic rewrites, not a
  line-for-line TypeScript transcription. Attribution is required by MIT and
  is also recorded in module-level doc comments
  (`//! Ported from pi v0.80.2 ...`).
