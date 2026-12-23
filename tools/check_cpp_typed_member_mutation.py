#!/usr/bin/env python3
"""Actual pre-fix CLI warm upgrades and restored-source caller counterproofs.

Run only in an isolated source checkout through the existing Linux build lane.
Synthetic cache vectors do not qualify a product inference backend.
"""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess

ROOT = Path(__file__).resolve().parents[1]
LEGACY_BASE = "fd8d076ac1913a18e8270826022a6be6c8f3eb6c"
SPEC = ROOT / "crates/parser/src/spec.rs"
RECEIVERS = ROOT / "crates/parser/src/receivers.rs"
POLICY = ROOT / "crates/parser/src/lib.rs"
INDEXER = ROOT / "crates/indexer/src/lib.rs"
COLD = "cpp_typed_members_keep_owner_and_reject_shadowed_or_unknown_receivers"
AMBIGUOUS = "cpp_ambiguous_field_or_payload_owner_is_not_guessed"
WARM = ["cpp_member_warm_private_repair_preserves_vectors", "cpp_member_warm_base_repair_preserves_content_reuse"]
ENV = os.environ.copy()
ENV["RUST_MIN_STACK"] = "8388608"
FEATURES = ENV.get("GREPPY_CPP_CONTRACT_FEATURES", "ci-test-assets")


def command(args):
    return subprocess.run(args, cwd=ROOT, env=ENV, text=True,
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=600)


def checked(args):
    result = command(args)
    assert result.returncode == 0, result.stdout
    return result.stdout


def read_sources(paths):
    return {path: path.read_bytes() if path.exists() else None for path in paths}


def write_sources(sources):
    for path, data in sources.items():
        if data is None:
            path.unlink(missing_ok=True)
        else:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)


def legacy_sources(paths):
    tracked = set(checked(["git", "ls-tree", "-r", "--name-only", LEGACY_BASE, "--", "crates"]).splitlines())
    return {path: subprocess.check_output(
        ["git", "show", f"{LEGACY_BASE}:{path.relative_to(ROOT)}"], cwd=ROOT)
        if path.relative_to(ROOT).as_posix() in tracked else None for path in paths}


def run(warm=False, red=None, needle=None):
    names = WARM if warm else [COLD, AMBIGUOUS]
    result = command(["cargo", "test", "--locked", "--jobs", "2", "-p", "greppy", "--features", FEATURES,
                      "--test", "cpp_typed_member_callers", *(["cpp_member_warm_"] if warm else []),
                      "--", "--test-threads=1", *(["--ignored"] if warm else [])])
    expected = " ... FAILED" if red else " ... ok"
    assert result.returncode == (101 if red else 0) and all(name + expected in result.stdout for name in names), result.stdout
    if red:
        assert red in result.stdout and (not needle or needle in result.stdout), result.stdout


if subprocess.run(["git", "cat-file", "-e", LEGACY_BASE + "^{commit}"], cwd=ROOT,
                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode:
    checked(["git", "fetch", "--no-tags", "--depth=1", "origin", LEGACY_BASE])
# Every changed production source goes back: three of them alone no longer build.
changed = checked(["git", "diff", "--no-renames", "--name-only", LEGACY_BASE, "--", "crates"]).splitlines()
# Cargo.toml and build.rs stay current, so what they need stays current too: the
# policy that build.rs includes and the crate that the manifests name.
BUILD_ONLY = ("crates/cli/src/build_policy.rs", "crates/git/")
production = [ROOT / name for name in changed
              if "/src/" in name and name.endswith(".rs") and not name.startswith(BUILD_ONLY)]
assert {SPEC, POLICY, INDEXER} <= set(production)
original = read_sources(production)
old = legacy_sources(production)
metadata = json.loads(checked(["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]))
target = Path(metadata["target_directory"])
legacy = target / "tmp" / "greppy-pre-cpp-member"
legacy.parent.mkdir(parents=True, exist_ok=True)
try:
    try:
        write_sources(old)
        assert read_sources(production) == old, "legacy production source snapshot mismatch"
        # The old source refuses a build without a GPU backend unless it is named.
        checked(["cargo", "build", "--locked", "--jobs", "2", "-p", "greppy", "--features", FEATURES + ",cpu-only", "--bin", "greppy"])
        shutil.copy2(target / "debug" / "greppy", legacy)
        print(f"mutation: actual immutable legacy CLI from {LEGACY_BASE}; binary SHA256={hashlib.sha256(legacy.read_bytes()).hexdigest()}; spec SHA256={hashlib.sha256(old[SPEC]).hexdigest()}", flush=True)
    finally:
        write_sources(original)
    run()
    run(warm=True)
    print("mutation: real parser/Store/public callers plus ambiguous/shadow negatives green; unchanged-source legacy private/Base normal reads repaired; stable nodes/vectors and actual content-key reuse green; no inference acceptance", flush=True)

    # The pass that types the receivers of all languages gives each of the three
    # guarantees below for C++ as well, so each mutant goes without it.
    receivers = original[RECEIVERS].decode()
    typed = "    let Some(lang) = Lang::of(language) else {"
    assert receivers.count(typed) == 1
    without_receivers = receivers.replace(
        typed, "    let Some(lang) = Lang::of(language).filter(|_| language != Language::Cpp) else {", 1)

    text = original[SPEC].decode()
    anchor = "if matches!(spec.imports, ImportStrategy::Cpp)"
    assert text.count(anchor) == 1
    try:
        RECEIVERS.write_text(without_receivers)
        SPEC.write_text(text.replace(anchor, "if false && matches!(spec.imports, ImportStrategy::Cpp)", 1))
        run(red="typed C++ member caller missing or falsely assigned", needle='"hits":[]')
        print("mutation: disabling C++ receiver provenance restores the original fresh, found-target empty caller result through the real stored public graph", flush=True)
    finally:
        SPEC.write_bytes(original[SPEC])
        RECEIVERS.write_bytes(original[RECEIVERS])

    text = original[SPEC].decode()
    anchor = "if names.contains(field) {"
    assert text.count(anchor) == 1
    try:
        RECEIVERS.write_text(without_receivers)
        SPEC.write_text(text.replace(anchor, "if false && names.contains(field) {", 1))
        run(red="typed C++ member caller missing or falsely assigned", needle="Pipeline::shadow")
        print("mutation: disabling local/parameter shadow rejection creates a false caller; real graph negative contract red", flush=True)
    finally:
        SPEC.write_bytes(original[SPEC])
        RECEIVERS.write_bytes(original[RECEIVERS])

    text = original[SPEC].decode()
    anchor = '| "for_range_loop"'
    assert text.count(anchor) == 1
    try:
        RECEIVERS.write_text(without_receivers)
        SPEC.write_text(text.replace(anchor, "", 1))
        run(red="typed C++ member caller missing or falsely assigned", needle="Pipeline::range_shadow")
        print("mutation: removing range-for binding recognition creates the false member caller; real stored public graph negative contract red", flush=True)
    finally:
        SPEC.write_bytes(original[SPEC])
        RECEIVERS.write_bytes(original[RECEIVERS])

    text = original[POLICY].decode()
    anchor = "    expected == LEGACY_EXTRACTION_REVISION || revision == expected"
    assert text.count(anchor) == 1
    try:
        POLICY.write_text(text.replace(anchor, "    let _ = (expected, revision);\n    true", 1))
        run(warm=True, red="typed C++ member caller missing or falsely assigned", needle='"hits":[]')
        print("mutation: bypassing only the existing per-file revision comparison makes BOTH actual legacy private/Base normal reads retain the missing caller without source/HEAD changes", flush=True)
    finally:
        POLICY.write_bytes(original[POLICY])

    run()
    run(warm=True)
    assert read_sources(production) == original
    print("mutation: all production sources restored byte-for-byte; cold/negative and both warm cache-reuse contracts green again", flush=True)
finally:
    write_sources(original)
    legacy.unlink(missing_ok=True)
