//! Build-time embedding of the EmbeddingGemma-300M and Qwen3.5-0.8B Q4_K models.
//!
//! Owner rule: greppy works OUT OF THE BOX — semantic search must ALWAYS
//! work, so the **shipped release binary** contains the models. The asset
//! BYTES are hosted as GitHub release assets (free and unlimited for public
//! repos; Git LFS storage and bandwidth were the org's dominant cost). WHAT
//! ships stays pinned in this repo: `crates/cli/assets/MODEL_ASSETS.json`
//! plus `*.sha256` sidecars, materialized and digest-verified by
//! `tools/fetch_model_assets.sh` before any build.
//!
//! Profile split (must not be collapsed into one claim):
//! - **Release** (`cargo build --release`): `include_bytes!` of the digest-
//!   verified repo GGUF/tokenizer files. Self-contained: no download, extra
//!   runtime path, feature switch, or environment variable. A release
//!   binary without either product model is not buildable.
//! - **Debug** (default `cargo test` / `cargo build`): does **not** bake the
//!   ~730MiB GGUF blobs into `__TEXT`. `lib.rs` copies digest-verified files
//!   from the compile-time `GREPPY_EMBEDDED_*_PATH` repo locations. This is a
//!   dev/test profile optimization only. It is not a production one-binary
//!   cold-start claim; signed/notarized release first-exec remains a separate
//!   OPEN gate until measured.
//! - **`ci-test-assets`**: tiny sentinel files for non-inference CI. Debug
//!   plus `CI=true` only; `build.rs` and `lib.rs` refuse it in release.
//!
//! A plain build verifies the in-repo assets before exporting their absolute
//! paths. Release then embeds those files; debug keeps the paths for a
//! digest-checked copy at first inference. The compiler does not create
//! another ~1 GiB copy per Cargo build fingerprint.
//!
//! Digest verification is never skipped. Debug GGUF hashing is sped up by
//! workspace `[profile.dev.package.sha2] opt-level = 3` (the `sha2` crate
//! only, including this build script). Other debug crates, build scripts,
//! and all release profiles are unchanged.

use std::path::{Path, PathBuf};

#[path = "src/build_policy.rs"]
mod build_policy;

const GGUF_NAME: &str = "embeddinggemma-300M-Q4_K.gguf";
const GGUF_SHA: &str = "53f7d1c0d5c84a81e46f3bea8e0f17c94f459ffbaa8b06f7f52f1f09e58996f2";
const TOK_NAME: &str = "tokenizer.json";
const TOK_SHA: &str = "6852f8d561078cc0cebe70ca03c5bfdd0d60a45f9d2e0e1e4cc05b68e9ec329e";
const QWEN_GGUF_NAME: &str = "Qwen3.5-0.8B-MTP-Q4_K_M.gguf";
const QWEN_TOK_NAME: &str = "tokenizer.json";

const CI_EMBED_GGUF_SHA: &str = "5d653fbbddef916720120b139d5647b921e48007eb86e3b1eb3e182025bc6b13";
const CI_EMBED_TOK_SHA: &str = "91350500ab5af78f0b0027547d4a40b96bf81432b63b06da7b36bb1d87fa4999";
const CI_QWEN_GGUF_SHA: &str = "b14c40dfa0c3e2428232027344341fe7cb1b4495b5086d983835cea46b7267d8";
const CI_QWEN_TOK_SHA: &str = "8a3b4f437b9ee58c2190c1e409e24c5b31c0b697041f22925705fca5365db5ca";

#[path = "../../assets/prompts/contract.rs"]
mod prompt_contract;

fn git_commit() -> String {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output();
    match output {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if text.is_empty() {
                "unknown".to_string()
            } else {
                text
            }
        }
        // A build from a copy without `.git`, as the release build has it.
        _ => std::env::var("GITHUB_SHA")
            .ok()
            .filter(|sha| sha.len() >= 12 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
            .map_or_else(|| "unknown".to_string(), |sha| sha[..12].to_string()),
    }
}

fn export_git_commit() {
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");
    println!("cargo:rustc-env=GREPPY_GIT_COMMIT={}", git_commit());
    let Ok(out) = std::process::Command::new("git")
        .args(["rev-parse", "--absolute-git-dir"])
        .output()
    else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let dir = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !dir.is_empty() {
        println!("cargo:rerun-if-changed={dir}/HEAD");
    }
}

fn main() {
    export_git_commit();
    let prompt_root =
        PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
            .join("../..");
    let prompt_out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    // Both build paths verify the signed manuals and all sixteen start variants.
    prompt_contract::write_snapshots(&prompt_root, &prompt_out).unwrap_or_else(|e| panic!("{e}"));
    let profile = std::env::var("PROFILE").expect("PROFILE");
    println!("cargo:rustc-check-cfg=cfg(greppy_debug_profile)");
    if profile == "debug" {
        println!("cargo:rustc-cfg=greppy_debug_profile");
    }
    // `cpu` / `cpu-only` are release features. A host without nvcc builds the
    // CPU product with `cargo build --release` or `--features cpu`.
    if (std::env::var_os("CARGO_FEATURE_CPU").is_some()
        || std::env::var_os("CARGO_FEATURE_CPU_ONLY").is_some())
        && !build_policy::cpu_feature_allowed(&profile)
    {
        panic!(
            "the cpu feature is supported in the debug, release, and release-cpu profiles; \
             profile {profile} is not one of them"
        );
    }

    // clap's complete command tree is intentionally large. The default MSVC
    // PE stack can overflow while parsing nested commands such as
    // `greppy cache status`, so stamp a product/test stack that matches the
    // other supported desktop platforms instead of special-casing tests.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        println!("cargo:rustc-link-arg=/STACK:8388608");
    }

    pack_web_runtime(&prompt_out);

    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    if std::env::var_os("CARGO_FEATURE_CI_TEST_ASSETS").is_some() {
        assert_ne!(
            std::env::var("PROFILE").as_deref(),
            Ok("release"),
            "ci-test-assets is forbidden in release builds"
        );
        assert!(
            std::env::var("CI").is_ok_and(|value| matches!(value.as_str(), "true" | "1")),
            "ci-test-assets is an internal CI fixture mode, not a product build option"
        );
        configure_ci_test_assets(&manifest);
        return;
    }

    println!("cargo:rustc-env=GREPPY_EMBEDDED_GGUF_SHA={GGUF_SHA}");
    println!("cargo:rustc-env=GREPPY_EMBEDDED_TOK_SHA={TOK_SHA}");
    let assets = manifest.join("assets").join("embeddinggemma-300m-q4k");
    let embedding_gguf = assets.join(GGUF_NAME);
    let embedding_tokenizer = assets.join(TOK_NAME);
    verify(&embedding_gguf, GGUF_NAME, GGUF_SHA);
    verify(&embedding_tokenizer, TOK_NAME, TOK_SHA);
    export_path("GREPPY_EMBEDDED_GGUF_PATH", &embedding_gguf);
    export_path("GREPPY_EMBEDDED_TOK_PATH", &embedding_tokenizer);
    let qwen_assets = manifest.join("assets").join("qwen35-0.8b-mtp-q4km");
    let qwen_gguf_sha = read_sha256_sidecar(&qwen_assets.join(format!("{QWEN_GGUF_NAME}.sha256")));
    let qwen_tok_sha = read_sha256_sidecar(&qwen_assets.join(format!("{QWEN_TOK_NAME}.sha256")));
    println!("cargo:rustc-env=GREPPY_EMBEDDED_QWEN35_GGUF_SHA={qwen_gguf_sha}");
    println!("cargo:rustc-env=GREPPY_EMBEDDED_QWEN35_TOK_SHA={qwen_tok_sha}");
    let qwen_gguf = qwen_assets.join(QWEN_GGUF_NAME);
    let qwen_tokenizer = qwen_assets.join(QWEN_TOK_NAME);
    verify(&qwen_gguf, QWEN_GGUF_NAME, &qwen_gguf_sha);
    verify(&qwen_tokenizer, QWEN_TOK_NAME, &qwen_tok_sha);
    export_path("GREPPY_EMBEDDED_QWEN35_GGUF_PATH", &qwen_gguf);
    export_qwen35_gguf_size(&qwen_gguf);
    export_path("GREPPY_EMBEDDED_QWEN35_TOK_PATH", &qwen_tokenizer);
}

/// `GREPPY_EMBED_WEB_RUNTIME` names a web-runtime executable to carry along, so
/// that one file is a complete installation. Packages that install the browser
/// beside greppy leave it unset.
fn pack_web_runtime(out: &Path) {
    use std::io::Write;

    println!("cargo:rerun-if-env-changed=GREPPY_EMBED_WEB_RUNTIME");
    let source = std::env::var_os("GREPPY_EMBED_WEB_RUNTIME").filter(|path| !path.is_empty());
    let code = match source.map(PathBuf::from) {
        None => "static PACKED: Option<Packed> = None;".to_owned(),
        Some(source) => {
            println!("cargo:rerun-if-changed={}", source.display());
            let bytes = std::fs::read(&source)
                .unwrap_or_else(|error| panic!("read web runtime {}: {error}", source.display()));
            let packed = out.join("web-runtime.gz");
            let file = std::fs::File::create(&packed).expect("create packed web runtime");
            let mut gzip = flate2::write::GzEncoder::new(file, flate2::Compression::new(7));
            gzip.write_all(&bytes)
                .and_then(|()| gzip.finish()?.sync_all())
                .expect("pack web runtime");
            format!(
                "static PACKED: Option<Packed> = Some(Packed {{ gzip: include_bytes!({:?}), \
                 sha256: {:?}, length: {} }});",
                packed,
                sha256_file(&source),
                bytes.len()
            )
        }
    };
    std::fs::write(out.join("web_runtime.rs"), code).expect("write packed web runtime");
}

fn configure_ci_test_assets(manifest: &Path) {
    let assets = manifest.join("tests").join("assets").join("ci-test");
    let embedding_gguf = assets.join("embedding-model.bin");
    let embedding_tokenizer = assets.join("embedding-tokenizer.json");
    let qwen_gguf = assets.join("qwen-model.bin");
    let qwen_tokenizer = assets.join("qwen-tokenizer.json");

    verify(&embedding_gguf, "CI embedding sentinel", CI_EMBED_GGUF_SHA);
    verify(
        &embedding_tokenizer,
        "CI embedding tokenizer sentinel",
        CI_EMBED_TOK_SHA,
    );
    verify(&qwen_gguf, "CI Qwen sentinel", CI_QWEN_GGUF_SHA);
    verify(
        &qwen_tokenizer,
        "CI Qwen tokenizer sentinel",
        CI_QWEN_TOK_SHA,
    );

    println!("cargo:rustc-env=GREPPY_EMBEDDED_GGUF_SHA={CI_EMBED_GGUF_SHA}");
    println!("cargo:rustc-env=GREPPY_EMBEDDED_TOK_SHA={CI_EMBED_TOK_SHA}");
    println!("cargo:rustc-env=GREPPY_EMBEDDED_QWEN35_GGUF_SHA={CI_QWEN_GGUF_SHA}");
    println!("cargo:rustc-env=GREPPY_EMBEDDED_QWEN35_TOK_SHA={CI_QWEN_TOK_SHA}");
    export_path("GREPPY_EMBEDDED_GGUF_PATH", &embedding_gguf);
    export_path("GREPPY_EMBEDDED_TOK_PATH", &embedding_tokenizer);
    export_path("GREPPY_EMBEDDED_QWEN35_GGUF_PATH", &qwen_gguf);
    export_qwen35_gguf_size(&qwen_gguf);
    export_path("GREPPY_EMBEDDED_QWEN35_TOK_PATH", &qwen_tokenizer);
}

/// Verify the exact repo file that rustc embeds. Panics with a precise error
/// instead of allowing a missing, LFS-pointer, or modified model into a build.
fn verify(repo_asset: &Path, name: &str, want_sha: &str) {
    println!("cargo:rerun-if-changed={}", repo_asset.display());
    let src = repo_asset.to_path_buf();
    assert!(
        src.exists(),
        "embedded model asset `{name}` not found at {}.\n\
         Fetch the release-hosted model assets first: run `./tools/fetch_model_assets.sh`.\n\
         Refusing to build a binary without its repo-owned model.",
        src.display(),
    );
    // A Git-LFS pointer file (a few hundred bytes) is not the real asset —
    // catch the common "asset not fetched" case with a clear message.
    let got = sha256_file(&src);
    assert_eq!(
        got,
        want_sha,
        "embedded model `{name}` at {} has the wrong SHA256 (got {got}).\n\
         If this is a ~130-byte Git-LFS pointer, run `git lfs pull`. Refusing to bake an unverified model.",
        src.display(),
    );
}

fn export_path(name: &str, path: &Path) {
    let canonical = path
        .canonicalize()
        .unwrap_or_else(|error| panic!("canonicalize embedded asset {}: {error}", path.display()));
    println!("cargo:rustc-env={name}={}", canonical.display());
}

// Both callers have already verified the payload digest. Export only its size:
// include_bytes!(...).len() also serializes the payload into debug Rust metadata.
fn export_qwen35_gguf_size(path: &Path) {
    let bytes = std::fs::metadata(path)
        .unwrap_or_else(|error| panic!("read verified Qwen asset size {}: {error}", path.display()))
        .len();
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    std::fs::write(out.join("qwen35_gguf_size.rs"), format!("{bytes}u64\n"))
        .expect("write verified Qwen asset size");
}

fn sha256_file(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut f = std::fs::File::open(path).expect("open model file for hashing");
    std::io::copy(&mut f, &mut hasher).expect("hash model file");
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn read_sha256_sidecar(path: &Path) -> String {
    println!("cargo:rerun-if-changed={}", path.display());
    let raw = std::fs::read_to_string(path).unwrap_or_else(|e| {
        panic!(
            "embedded Qwen3.5 sidecar {} is required for every greppy build: {e}",
            path.display()
        )
    });
    let sha = raw.trim();
    assert!(
        sha.len() == 64
            && sha
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
        "embedded Qwen3.5 sidecar {} must contain a 64-byte lowercase SHA256",
        path.display()
    );
    sha.to_string()
}
